//! Disk probes are performed on a detached set. Apply a complete result only
//! to the original document/session with the same attachments.
use super::{
    AiState, CachedMountMeta, MountHintStats,
    pasted_paths::{self, PastedPathIngest},
};
use crate::ai_sandbox::{MountSpec, fs_guard::mount_specs_with_types};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

#[derive(Clone)]
pub(super) struct Identified {
    key: PathBuf,
    meta: CachedMountMeta,
    counts: (usize, usize),
}
#[derive(Default)]
pub(super) struct MountBatch {
    paths: Vec<PathBuf>,
    records: HashMap<PathBuf, Identified>,
    keys: HashMap<PathBuf, usize>,
    indices: HashMap<PathBuf, usize>,
    previous: usize,
    rechecked: std::collections::HashSet<usize>,
    pub(super) issue: Option<&'static str>,
}

impl MountBatch {
    pub(super) fn new(ai: &AiState) -> Self {
        let mut this = Self {
            previous: ai.sandbox_mounts.len(),
            ..Default::default()
        };
        for path in &ai.sandbox_mounts {
            this.indices.insert(path.clone(), this.paths.len());
            if let Some(old) = ai.mount_info.get(path) {
                this.keys.insert(old.key.clone(), this.paths.len());
                this.records.insert(path.clone(), old.clone());
                this.paths.push(path.clone());
            } else {
                // Session restoration can supply paths before metadata is ready.
                this.paths.push(path.clone());
            }
        }
        this
    }

    fn identify(path: &Path) -> Identified {
        let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        let meta = super::probe_mount_meta(path);
        let counts = super::scan_mount_hint_stats(&[path.to_path_buf()]);
        Identified {
            key,
            meta,
            counts: (counts.image_count, counts.table_count),
        }
    }

    pub(super) fn add(&mut self, path: PathBuf) -> usize {
        if let Some(&index) = self.indices.get(&path)
            && let Some(record) = self.records.get(&path)
        {
            // Recheck just the paths the user explicitly reselected. A stale
            // single-file attachment must never silently become a directory.
            if index < self.previous && self.rechecked.insert(index) {
                let meta = super::probe_mount_meta(&path);
                if !meta.exists
                    || meta.is_file != record.meta.is_file
                    || std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone()) != record.key
                {
                    self.issue = Some("附件已变化或不可用，请移除后重新选择");
                }
            }
            return index;
        }
        let info = Self::identify(&path);
        if let Some(&idx) = self.keys.get(&info.key) {
            return idx;
        }
        if let Some(&idx) = self.indices.get(&path) {
            self.keys.insert(info.key.clone(), idx);
            self.records.insert(path, info);
            return idx;
        }
        let idx = self.paths.len();
        self.indices.insert(path.clone(), idx);
        self.keys.insert(info.key.clone(), idx);
        self.records.insert(path.clone(), info);
        self.paths.push(path);
        idx
    }

    pub(super) fn specs(&self) -> Vec<MountSpec> {
        mount_specs_with_types(&self.paths, |path| {
            self.records.get(path).is_some_and(|r| r.meta.is_file)
        })
    }

    fn hydrate(&mut self, cancel: &AtomicBool) {
        for idx in 0..self.paths.len() {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let path = self.paths[idx].clone();
            if !self.records.contains_key(&path) {
                let info = Self::identify(&path);
                self.keys.insert(info.key.clone(), idx);
                self.records.insert(path, info);
            }
        }
    }

    pub(super) fn apply(self, ai: &mut AiState, uid: u64) {
        if self.paths != ai.sandbox_mounts {
            ai.invalidate_mount_retry();
            ai.sandbox_drop_epoch = ai.sandbox_drop_epoch.wrapping_add(1);
        }
        ai.sandbox_mount_meta = self
            .records
            .iter()
            .map(|(p, x)| (p.clone(), x.meta))
            .collect();
        ai.mount_info = self.records;
        ai.sandbox_mounts = self.paths;
        if !ai.sandbox_mounts.is_empty() {
            ai.sandbox_mounts_doc_uid = Some(uid);
        }
        ai.refresh_mount_hint_stats();
    }
}

pub(super) enum Purpose {
    Attach(Vec<PathBuf>),
    Send(bool),
    Steer,
}
pub(super) struct Pending {
    binding: (u64, u64, u64),
    generation: u64,
    turn: Option<u64>,
    attempt: Option<u64>,
    epoch: u64,
    output: Option<PathBuf>,
    // Keep image contents in the composer only, including large base64 payloads.
    image_epoch: u64,
    view: super::turn::AiView,
    config: super::AiConfig,
    draft: String,
    pub(super) display: String,
    pub(super) purpose: Purpose,
    pub(super) rx: mpsc::Receiver<(MountBatch, PastedPathIngest)>,
    cancel: Arc<AtomicBool>,
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}
impl Pending {
    pub(super) fn same_session(&self, binding: (u64, u64, u64)) -> bool {
        self.binding == binding
    }
    pub(super) fn matches(
        &self,
        ai: &AiState,
        binding: (u64, u64, u64),
        generation: u64,
        view: super::turn::AiView,
        ready: bool,
        session_matches: bool,
    ) -> bool {
        self.binding == binding
            && self.turn == ai.runtime_active_turn_id
            && self.epoch == ai.sandbox_drop_epoch
            && self.output == ai.sandbox_output_dir
            && match self.purpose {
                Purpose::Attach(_) => !ai.busy,
                Purpose::Send(use_images) => {
                    !ai.busy
                        && self.generation == generation
                        && self.view == view
                        && self.config == ai.cfg
                        && ready
                        && self.draft == ai.draft
                        && (!use_images
                            || (self.image_epoch == ai.pending_image_epoch
                                && ai.pending_image_load.is_none()))
                }
                Purpose::Steer => {
                    ai.busy
                        && ai.runtime_session.as_ref().is_some_and(|session| {
                            let active = session.current_attempt();
                            self.attempt == Some(active.attempt()) && !active.is_cancelled()
                        })
                        && session_matches
                        && self.config == ai.cfg
                        && self.draft == ai.draft
                }
            }
    }
}
impl AiState {
    pub(super) fn cached_specs(&self) -> Vec<MountSpec> {
        mount_specs_with_types(&self.sandbox_mounts, |path| {
            self.sandbox_mount_meta.get(path).is_some_and(|m| m.is_file)
        })
    }
    pub(super) fn refresh_mount_hint_stats(&mut self) {
        let mut stats = MountHintStats::default();
        for spec in self.cached_specs() {
            if let Some(r) = self.mount_info.get(&spec.host_path) {
                let (images, tables) = r.counts;
                stats.image_count += images;
                stats.table_count += tables;
                if images != 0 {
                    stats.image_paths.push(spec.virtual_path.clone())
                }
                if tables != 0 {
                    stats.table_paths.push(spec.virtual_path)
                }
            }
        }
        self.mount_hint_stats = stats;
    }
}

impl Pending {
    pub(super) fn start(
        ai: &AiState,
        binding: (u64, u64, u64),
        generation: u64,
        view: super::turn::AiView,
        purpose: Purpose,
        display: String,
    ) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let mut batch = MountBatch::new(ai);
        let mut pending = Pending {
            binding,
            generation,
            turn: ai.runtime_active_turn_id,
            attempt: ai
                .runtime_session
                .as_ref()
                .map(|s| s.current_attempt().attempt()),
            epoch: ai.sandbox_drop_epoch,
            output: ai.sandbox_output_dir.clone(),
            draft: ai.draft.clone(),
            image_epoch: ai.pending_image_epoch,
            view,
            config: ai.cfg.clone(),
            display: display.clone(),
            purpose,
            rx,
            cancel: Arc::clone(&cancel),
        };
        let paths = match &mut pending.purpose {
            Purpose::Attach(paths) => Some(std::mem::take(paths)),
            _ => None,
        };
        let ctx = ai.ui_ctx.clone();
        crate::bg_gate::spawn_named("cellan-ai-attachments", move || {
            batch.hydrate(&cancel);
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let plan = if let Some(paths) = paths {
                for path in paths {
                    if cancel.load(Ordering::Acquire) {
                        return;
                    }
                    batch.add(path);
                }
                PastedPathIngest {
                    error: batch.issue,
                    ..Default::default()
                }
            } else {
                pasted_paths::prepare(&mut batch, &display, &cancel)
            };
            if !cancel.load(Ordering::Acquire) && tx.send((batch, plan)).is_ok() {
                if let Some(ctx) = ctx {
                    ctx.request_repaint();
                }
            }
        });
        pending
    }
}
