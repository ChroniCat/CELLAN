//! A single confirmed run_python call can iterate over independent, zero-based
//! slices. Only the parent has a wire ID. A receipt is authoritative, a launch isn't.
use super::super::checkpoint;
use super::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Mode {
    #[default]
    Workbook,
    Export,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Spec {
    total: usize,
    batch_size: usize,
    #[serde(default)]
    mode: Mode,
    #[serde(default)]
    unit: Option<String>,
    #[serde(default)]
    bytes_per_item: usize,
}

impl Spec {
    pub(super) fn parse(args: &JsonValue) -> Result<Self, String> {
        let s: Self = serde_json::from_value(args["repeat"].clone())
            .map_err(|_| "连续计划需要 total、batch_size，模式为 workbook 或 export")?;
        if !(1..=1_000_000).contains(&s.total)
            || !(1..=10_000).contains(&s.batch_size)
            || s.total.div_ceil(s.cap()) > 5000
            || s.bytes_per_item > 128 * 1024 * 1024
            || !matches!(
                s.unit.as_deref(),
                None | Some("files" | "rows" | "items" | "images")
            )
        {
            return Err("计划最多 100 万项、每批 1 到 10000 项、预计最多 5000 批，单位可用 items、files、images、rows".into());
        }
        if ["batch_id", "batch_count", "batch_index"]
            .iter()
            .any(|k| args.get(k).is_some())
        {
            return Err("连续计划不能同时指定手动批号".into());
        }
        let code = args["code"].as_str().unwrap_or("");
        let references = |key: &str| {
            code.lines().any(|line| {
                line.split('#')
                    .next()
                    .unwrap_or("")
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|v| v == key)
            })
        };
        if code.len() > 255 * 1024 || !references("batch_start") || !references("batch_end") {
            return Err(
                "连续计划须以 batch_start、batch_end 指定独立切片，脚本最多 255 KiB".into(),
            );
        }
        Ok(s)
    }
    fn unit(&self) -> &'static str {
        match self.unit.as_deref() {
            Some("files") => "个文件",
            Some("rows") => "行",
            Some("images") => "张图片",
            _ => "项",
        }
    }
    fn cap(&self) -> usize {
        let cap = if self.unit.as_deref() == Some("images") {
            self.batch_size.min(500)
        } else {
            self.batch_size
        };
        cap.min((112 * 1024 * 1024 / self.bytes_per_item.max(1)).max(1))
    }
    pub(super) fn describe(&self) -> String {
        format!(
            "{}{}，每批至多 {}，{}，逐批执行直至完成或停止",
            self.total,
            self.unit(),
            self.cap(),
            if self.mode == Mode::Export {
                "仅新建导出"
            } else {
                "工作簿操作，禁止导出"
            }
        )
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Cursor {
    items: usize,
    batches: usize,
    reads: u64,
    images: u64,
    exports: u64,
    cells: u64,
    #[serde(default)]
    business: crate::ai_agent::business::Receipt,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Journal {
    spec: Spec,
    code: String,
    summary: String,
    target: String,
    mounts: Vec<PathBuf>,
    output: Option<PathBuf>,
    // Saved file and exact source manifest are checked again after restart.
    disk_hash: String,
    source_hash: String,
    exports: Vec<(PathBuf, String)>,
    done: Cursor,
    durable: Cursor,
    uncertain_export: bool,
    next: usize,
}

impl Journal {
    fn name(&self) -> String {
        format!("{} · {}", self.target, self.spec.describe())
    }
    pub(super) fn args(&self) -> JsonValue {
        json!({"summary":self.summary,"code":self.code,"repeat":self.spec})
    }
    pub(super) fn resume_note(&self) -> String {
        format!(
            " · 已执行 {} 项，文件已保存 {} 项，将从第 {} 项恢复",
            self.done.items,
            self.durable.items,
            self.durable.items + 1
        )
    }
    pub(super) fn target(&self) -> &str {
        &self.target
    }
    pub(super) fn ready(
        &self,
        mounts: &[PathBuf],
        output: Option<&Path>,
        dirty: bool,
    ) -> Result<(), String> {
        if self.uncertain_export {
            return Err("导出中断，可能已有文件落盘。请先核对输出目录，不能整批重放".into());
        }
        if dirty {
            return Err("请先保存工作簿或重新打开原文件，再核对进度".into());
        }
        if mounts != self.mounts {
            return Err("请按原顺序重新附加输入文件或目录".into());
        }
        if self.spec.mode == Mode::Export && self.output.as_deref() != output {
            return Err("请先重新选择原导出目录".into());
        }
        Ok(())
    }
}

#[derive(Default, Clone)]
pub(crate) struct Progress {
    pub(super) stage: String,
    pub(super) unit: String,
    pub(super) done: usize,
    pub(super) total: usize,
    pub(super) batches: usize,
    pub(super) planned: usize,
    pub(super) detail: String,
    failure_count: usize,
    pub(super) failures: Vec<String>,
}
impl Progress {
    pub(super) fn fail(&mut self, reason: String) {
        self.failure_count += 1;
        if self.failures.len() == 6 {
            self.failures.remove(0);
        }
        self.failures.push(bounded(reason, 320));
    }
}

enum IoOp {
    Save {
        path_epoch: u64,
        generation: u64,
        path: PathBuf,
        journal: Box<Journal>,
        wake: Option<egui::Context>,
    },
    Load {
        generation: u64,
        path: PathBuf,
        wake: Option<egui::Context>,
    },
    Remove {
        path_epoch: u64,
        path: PathBuf,
        wake: Option<egui::Context>,
    },
}

enum IoResult {
    Loaded {
        generation: u64,
        path: PathBuf,
        result: Result<Option<Journal>, String>,
    },
    Saved {
        path_epoch: u64,
        generation: u64,
        result: Result<(), String>,
    },
    Removed {
        path_epoch: u64,
        result: Result<(), String>,
    },
}

#[derive(Default)]
struct IoQueueState {
    ops: VecDeque<IoOp>,
    active: bool,
    closed: bool,
    #[cfg(test)]
    paused: bool,
}

/// Dedicated single-thread ordered I/O worker for checkpoint persistence.
/// Guarantees FIFO save/remove/load ordering, coalesces back-to-back saves to the same
/// workbook path, and flushes all queued writes cleanly on drop.
struct CheckpointIoWorker {
    shared: Arc<(Mutex<IoQueueState>, Condvar)>,
    tx_fallback: mpsc::Sender<IoResult>,
    rx: mpsc::Receiver<IoResult>,
    handle: Option<std::thread::JoinHandle<()>>,
    #[cfg(test)]
    executed_saves: Arc<std::sync::atomic::AtomicUsize>,
}

impl CheckpointIoWorker {
    fn spawn() -> Self {
        let shared = Arc::new((Mutex::new(IoQueueState::default()), Condvar::new()));
        let worker_shared = shared.clone();
        let (tx, rx) = mpsc::channel();
        let tx_fallback = tx.clone();
        #[cfg(test)]
        let executed_saves = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        #[cfg(test)]
        let worker_saves = executed_saves.clone();
        let handle = std::thread::Builder::new()
            .name("ai-checkpoint-io".into())
            .spawn(move || {
                loop {
                    let op = {
                        let (lock, cvar) = &*worker_shared;
                        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            #[cfg(test)]
                            if state.paused && !state.closed {
                                state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
                                continue;
                            }
                            if state.ops.is_empty() && !state.closed {
                                state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
                                continue;
                            }
                            break;
                        }
                        match state.ops.pop_front() {
                            Some(op) => {
                                if state.closed && matches!(op, IoOp::Load { .. }) {
                                    if state.ops.is_empty() {
                                        cvar.notify_all();
                                    }
                                    continue;
                                }
                                state.active = true;
                                op
                            }
                            None => break,
                        }
                    };
                    match op {
                        IoOp::Save {
                            path_epoch,
                            generation,
                            path,
                            journal,
                            wake,
                        } => {
                            let result = checkpoint::save(&path, journal.as_ref());
                            #[cfg(test)]
                            worker_saves.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let _ = tx.send(IoResult::Saved {
                                path_epoch,
                                generation,
                                result,
                            });
                            if let Some(ctx) = wake {
                                ctx.request_repaint();
                            }
                        }
                        IoOp::Load {
                            generation,
                            path,
                            wake,
                        } => {
                            let result = checkpoint::load::<Journal>(&path);
                            let _ = tx.send(IoResult::Loaded {
                                generation,
                                path,
                                result,
                            });
                            if let Some(ctx) = wake {
                                ctx.request_repaint();
                            }
                        }
                        IoOp::Remove {
                            path_epoch,
                            path,
                            wake,
                        } => {
                            let result = checkpoint::remove(&path);
                            let _ = tx.send(IoResult::Removed { path_epoch, result });
                            if let Some(ctx) = wake {
                                ctx.request_repaint();
                            }
                        }
                    }
                    let (lock, cvar) = &*worker_shared;
                    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                    state.active = false;
                    if state.ops.is_empty() {
                        cvar.notify_all();
                    }
                }
            })
            .ok();
        Self {
            shared,
            tx_fallback,
            rx,
            handle,
            #[cfg(test)]
            executed_saves,
        }
    }

    /// Returns `true` if a new op was enqueued, or `false` if coalesced into a queued save
    /// for the same path and path epoch.
    fn enqueue_save(
        &self,
        path_epoch: u64,
        generation: u64,
        path: PathBuf,
        journal: Box<Journal>,
        wake: Option<egui::Context>,
    ) -> bool {
        if self.handle.is_none() {
            let result = checkpoint::save(&path, journal.as_ref());
            #[cfg(test)]
            self.executed_saves
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let _ = self.tx_fallback.send(IoResult::Saved {
                path_epoch,
                generation,
                result,
            });
            if let Some(ctx) = wake {
                ctx.request_repaint();
            }
            return true;
        }
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(IoOp::Save {
            path_epoch: prev_epoch,
            generation: prev_gen,
            path: prev_path,
            journal: prev_journal,
            wake: prev_wake,
        }) = state.ops.back_mut()
            && *prev_path == path
            && *prev_epoch == path_epoch
        {
            *prev_gen = generation;
            *prev_journal = journal;
            if wake.is_some() {
                *prev_wake = wake;
            }
            return false;
        }
        state.ops.push_back(IoOp::Save {
            path_epoch,
            generation,
            path,
            journal,
            wake,
        });
        cvar.notify_one();
        true
    }

    /// Returns `true` if a new write op was added, or `false` if it replaced a queued save
    /// for the same path.
    fn enqueue_remove(
        &self,
        path_epoch: u64,
        path: PathBuf,
        wake: Option<egui::Context>,
    ) -> bool {
        if self.handle.is_none() {
            let result = checkpoint::remove(&path);
            let _ = self
                .tx_fallback
                .send(IoResult::Removed { path_epoch, result });
            if let Some(ctx) = wake {
                ctx.request_repaint();
            }
            return true;
        }
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        let replaced_save = matches!(
            state.ops.back(),
            Some(IoOp::Save { path: prev_path, .. }) if *prev_path == path
        );
        if replaced_save {
            state.ops.pop_back();
        }
        state.ops.push_back(IoOp::Remove {
            path_epoch,
            path,
            wake,
        });
        cvar.notify_one();
        !replaced_save
    }

    fn enqueue_load(&self, generation: u64, path: PathBuf, wake: Option<egui::Context>) {
        if self.handle.is_none() {
            let result = checkpoint::load::<Journal>(&path);
            let _ = self.tx_fallback.send(IoResult::Loaded {
                generation,
                path,
                result,
            });
            if let Some(ctx) = wake {
                ctx.request_repaint();
            }
            return;
        }
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(IoOp::Load {
            generation: prev_gen,
            path: prev_path,
            wake: prev_wake,
        }) = state.ops.back_mut()
        {
            *prev_gen = generation;
            *prev_path = path;
            if wake.is_some() {
                *prev_wake = wake;
            }
            return;
        }
        state.ops.push_back(IoOp::Load {
            generation,
            path,
            wake,
        });
        cvar.notify_one();
    }

    #[cfg(test)]
    fn set_paused(&self, paused: bool) {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.paused = paused;
        cvar.notify_all();
    }

    #[cfg(test)]
    fn wait_idle(&self) {
        if self.handle.is_none() {
            return;
        }
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !state.ops.is_empty() || state.active {
            state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for CheckpointIoWorker {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            #[cfg(test)]
            {
                state.paused = false;
            }
            state.closed = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Default)]
pub(crate) struct Board {
    pub(crate) progress: Option<Progress>,
    pub(super) resume: Option<Journal>,
    path: Option<PathBuf>,
    saved_at: Option<(u64, u64, u64)>,
    digest: Option<mpsc::Receiver<Result<String, String>>>,
    pub(super) notice: String,
    pub(super) discard: bool,
    path_epoch: u64,
    generation: u64,
    last_completed_save_gen: u64,
    last_write_error: Option<String>,
    loading_gen: Option<u64>,
    pending_write_ops: usize,
    wake: Option<egui::Context>,
    io: Option<CheckpointIoWorker>,
}

impl Board {
    fn io_worker(&mut self) -> &CheckpointIoWorker {
        self.io.get_or_insert_with(CheckpointIoWorker::spawn)
    }

    fn poll_results(&mut self) {
        let mut drained = Vec::new();
        if let Some(io) = &self.io {
            while let Ok(msg) = io.rx.try_recv() {
                drained.push(msg);
            }
        }
        for msg in drained {
            match msg {
                IoResult::Loaded {
                    generation,
                    path,
                    result,
                } => {
                    if self.loading_gen == Some(generation)
                        && generation == self.generation
                        && self.path.as_deref() == Some(path.as_path())
                    {
                        self.loading_gen = None;
                        match result {
                            Ok(task) => self.resume = task,
                            Err(e) => self.notice = e,
                        }
                    }
                }
                IoResult::Saved {
                    path_epoch,
                    generation,
                    result,
                } => {
                    self.pending_write_ops = self.pending_write_ops.saturating_sub(1);
                    if path_epoch == self.path_epoch {
                        match result {
                            Ok(()) => {
                                self.last_completed_save_gen =
                                    self.last_completed_save_gen.max(generation);
                            }
                            Err(e) => {
                                self.notice = e.clone();
                                self.last_write_error = Some(e);
                            }
                        }
                    }
                }
                IoResult::Removed { path_epoch, result } => {
                    self.pending_write_ops = self.pending_write_ops.saturating_sub(1);
                    if path_epoch == self.path_epoch
                        && let Err(e) = result
                    {
                        self.notice = e.clone();
                        self.last_write_error = Some(e);
                    }
                }
            }
        }
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context) {
        self.wake = Some(ctx.clone());
        self.poll_results();
    }

    pub(super) fn take_write_error(&mut self) -> Option<String> {
        self.poll_results();
        self.last_write_error.take()
    }

    pub(super) fn write_pending(&self) -> bool {
        self.pending_write_ops > 0
    }

    fn is_save_durable(&self, save_gen: u64) -> bool {
        self.last_completed_save_gen >= save_gen
            && self.pending_write_ops == 0
            && self.digest.is_none()
            && self.last_write_error.is_none()
    }

    pub(crate) fn reload(&mut self, path: Option<&Path>) {
        self.poll_results();
        if self.path.as_deref() == path {
            return;
        }
        self.path_epoch = self.path_epoch.wrapping_add(1);
        self.generation = self.generation.wrapping_add(1);
        self.last_completed_save_gen = 0;
        self.last_write_error = None;
        self.progress = None;
        self.resume = None;
        self.saved_at = None;
        self.digest = None;
        self.notice.clear();
        self.discard = false;
        self.path = path.map(Path::to_owned);
        if let Some(p) = path {
            let generation = self.generation;
            self.loading_gen = Some(generation);
            let wake = self.wake.clone();
            self.io_worker().enqueue_load(generation, p.to_owned(), wake);
        } else {
            self.loading_gen = None;
        }
    }

    pub(super) fn reload_with_ctx(&mut self, path: Option<&Path>, ctx: &egui::Context) {
        self.wake = Some(ctx.clone());
        self.reload(path);
        self.poll_results();
    }

    pub(super) fn loading(&self) -> bool {
        self.loading_gen.is_some()
    }

    #[cfg(test)]
    pub(super) fn set_io_paused(&mut self, paused: bool) {
        self.io_worker().set_paused(paused);
    }

    #[cfg(test)]
    pub(super) fn flush_io(&mut self) {
        if let Some(io) = &self.io {
            io.wait_idle();
        }
        self.poll_results();
    }

    #[cfg(test)]
    pub(super) fn enqueue_dummy_save_for_test(
        &mut self,
        path: &Path,
        rev: (u64, u64, u64),
    ) -> Result<u64, String> {
        let journal = Journal {
            spec: Spec {
                total: 2,
                batch_size: 1,
                mode: Mode::Workbook,
                unit: Some("rows".into()),
                bytes_per_item: 0,
            },
            code: "for i in range(batch_start, batch_end): pass".into(),
            summary: "test".into(),
            target: "Sheet1".into(),
            mounts: Vec::new(),
            output: None,
            disk_hash: "disk".into(),
            source_hash: "src".into(),
            exports: Vec::new(),
            done: Cursor::default(),
            durable: Cursor::default(),
            uncertain_export: false,
            next: 1,
        };
        self.store(path, &journal, rev)
    }

    pub(super) fn forget(&mut self) {
        self.path_epoch = self.path_epoch.wrapping_add(1);
        self.generation = self.generation.wrapping_add(1);
        self.last_completed_save_gen = 0;
        self.last_write_error = None;
        let path_epoch = self.path_epoch;
        self.loading_gen = None;
        self.resume = None;
        self.saved_at = None;
        self.digest = None;
        self.discard = false;
        self.notice.clear();
        if let Some(path) = self.path.clone() {
            let wake = self.wake.clone();
            let added = self.io_worker().enqueue_remove(path_epoch, path, wake);
            if added {
                self.pending_write_ops += 1;
            }
        }
    }

    fn store(
        &mut self,
        path: &Path,
        journal: &Journal,
        rev: (u64, u64, u64),
    ) -> Result<u64, String> {
        self.poll_results();
        if self.path.as_deref() != Some(path) {
            self.path_epoch = self.path_epoch.wrapping_add(1);
            self.last_completed_save_gen = 0;
            self.last_write_error = None;
        } else if let Some(err) = self.last_write_error.take() {
            return Err(err);
        }
        self.generation = self.generation.wrapping_add(1);
        let path_epoch = self.path_epoch;
        let generation = self.generation;
        self.loading_gen = None;
        self.path = Some(path.to_owned());
        self.resume = Some(journal.clone());
        self.saved_at = Some(rev);
        self.digest = None;
        self.discard = false;
        self.notice.clear();
        let wake = self.wake.clone();
        let added = self.io_worker().enqueue_save(
            path_epoch,
            generation,
            path.to_owned(),
            Box::new(journal.clone()),
            wake,
        );
        if added {
            self.pending_write_ops += 1;
        }
        Ok(generation)
    }

    // Only the same unmodified live version going from dirty to saved can
    // advance the durable cursor. Never infer a save just from a path or time.
    pub(super) fn advance_saved_revision(&mut self, old: (u64, u64, u64), new: (u64, u64, u64)) {
        if self.saved_at == Some(old) {
            self.saved_at = Some(new);
        }
    }

    pub(super) fn saving(&self) -> bool {
        self.digest.is_some() || self.pending_write_ops > 0
    }

    pub(super) fn observe_save(
        &mut self,
        rev: (u64, u64, u64),
        receipt: Option<(u64, u64)>,
        ctx: &egui::Context,
    ) {
        self.poll(ctx);
        let Some((start, end)) = receipt else { return };
        if self.saved_at != Some((rev.0, start, rev.2)) || end != rev.1 {
            self.digest = None;
            return;
        }
        let Some(path) = self.path.clone() else {
            return;
        };
        let Some((done_items, durable_items, total_items, mode, old_hash)) =
            self.resume.as_ref().map(|t| {
                (
                    t.done.items,
                    t.durable.items,
                    t.spec.total,
                    t.spec.mode,
                    t.disk_hash.clone(),
                )
            })
        else {
            return;
        };
        if durable_items == done_items || mode == Mode::Export {
            return;
        }
        if let Some(rx) = &self.digest {
            let result = match rx.try_recv() {
                Err(TryRecvError::Empty) => return,
                Err(_) => Err("保存后的工作簿核对中断".into()),
                Ok(result) => result,
            };
            self.digest = None;
            self.saved_at = None;
            match result {
                Ok(hash) if hash != old_hash => {
                    if done_items == total_items {
                        self.forget();
                        return;
                    }
                    let Some(task) = self.resume.as_mut() else {
                        return;
                    };
                    task.disk_hash = hash;
                    task.durable = task.done.clone();
                    let next = task.clone();
                    self.generation = self.generation.wrapping_add(1);
                    let path_epoch = self.path_epoch;
                    let generation = self.generation;
                    let wake = self.wake.clone();
                    let added = self.io_worker().enqueue_save(
                        path_epoch,
                        generation,
                        path,
                        Box::new(next),
                        wake,
                    );
                    if added {
                        self.pending_write_ops += 1;
                    }
                }
                Ok(_) => {}
                Err(e) => self.notice = e,
            }
            return;
        }
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.digest = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(checkpoint::fingerprint(&path));
            wake.request_repaint();
        });
    }
}

pub(super) struct Plan {
    pub(super) id: String,
    task: Journal,
    pub(super) path: Option<PathBuf>,
    pub(super) rev: (u64, u64, u64),
    pub(super) sheet: u64,
    pub(super) paused: bool,
    pub(super) pause_requested: bool,
    pub(super) end: usize,
    pub(super) running: bool,
    checking: Option<mpsc::Receiver<Result<Proof, String>>>,
    staged_launch: Option<(u64, WireToolCall)>,
    cancel: crate::ai_sandbox::SandboxCancel,
    source_meta: Option<String>,
    elapsed: u64,
    peak: usize,
    payload: usize,
    pub(super) retry: usize,
    pub(super) peak_seen: usize,
    pub(super) elapsed_total: u64,
    failure_count: usize,
    pub(super) failures: Vec<String>,
}

pub(super) struct Location {
    pub(super) path: Option<PathBuf>,
    pub(super) rev: (u64, u64, u64),
    pub(super) sheet: u64,
    pub(super) target: String,
    pub(super) mounts: Vec<PathBuf>,
    pub(super) output: Option<PathBuf>,
}

struct Proof {
    disk: String,
    source: String,
    meta: String,
}

impl Drop for Plan {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn manifest(
    paths: &[PathBuf],
    deep: bool,
    cancel: &crate::ai_sandbox::SandboxCancel,
) -> Result<(String, String), String> {
    use crate::ai_sandbox::fs_guard::{ReadOnlyMounts, mount_specs_from_paths};
    let specs = mount_specs_from_paths(paths);
    let mut mounts = ReadOnlyMounts::from_specs(&specs).map_err(|_| "无法核对附件")?;
    let mut meta = Sha256::new();
    let mut content = Sha256::new();
    let mut buffer = vec![0; 128 * 1024];
    let mut seen = 0usize;
    for (spec, path) in specs.iter().zip(paths) {
        let mut offset = 0;
        loop {
            let (entries, more) = if path.is_file() {
                (
                    vec![
                        mounts
                            .stat(&spec.virtual_path)
                            .map_err(|_| "无法核对输入文件")?,
                    ],
                    false,
                )
            } else {
                let page = mounts
                    .list_files_page(
                        &spec.virtual_path,
                        true,
                        None,
                        5000,
                        false,
                        offset,
                        None,
                        Some(cancel),
                    )
                    .map_err(|_| "无法核对输入目录")?;
                if page.incomplete || (page.has_more && page.entries.is_empty()) {
                    return Err("输入目录未能完整扫描".into());
                }
                (page.entries, page.has_more)
            };
            offset += entries.len();
            seen += entries.len();
            if seen > 50_000 {
                return Err("连续计划一次最多核对 5 万个源文件，请缩小附件目录".into());
            }
            for f in entries {
                if cancel.is_cancelled() {
                    return Err("已取消来源核对".into());
                }
                meta.update((f.path.len() as u64).to_le_bytes());
                meta.update(f.path.as_bytes());
                meta.update(f.size.to_le_bytes());
                meta.update(f.mtime_ms.to_le_bytes());
                if deep {
                    let (mut handle, size) = mounts
                        .open_confined_file(&f.path, usize::MAX)
                        .map_err(|_| "输入文件无法核对")?;
                    let mut hash = Sha256::new();
                    let mut total = 0u64;
                    let before = handle.metadata().ok().and_then(|m| m.modified().ok());
                    loop {
                        if cancel.is_cancelled() {
                            return Err("已取消来源核对".into());
                        }
                        let n = std::io::Read::read(&mut handle, &mut buffer)
                            .map_err(|_| "读取输入文件失败")?;
                        if n == 0 {
                            break;
                        }
                        total += n as u64;
                        hash.update(&buffer[..n]);
                    }
                    if total != size
                        || size != f.size
                        || before != handle.metadata().ok().and_then(|m| m.modified().ok())
                    {
                        return Err("读取过程中附件发生变化".into());
                    }
                    content.update((f.path.len() as u64).to_le_bytes());
                    content.update(f.path.as_bytes());
                    content.update(hash.finalize());
                }
            }
            if !more {
                break;
            }
        }
    }
    Ok((
        hex::encode(meta.finalize()),
        hex::encode(content.finalize()),
    ))
}

impl Plan {
    pub(super) fn new(
        call: &WireToolCall,
        loc: Location,
        resume: Option<Journal>,
    ) -> Result<Self, String> {
        let spec = Spec::parse(&call.spec.arguments)?;
        if spec.mode == Mode::Export {
            let output = loc.output.as_deref().ok_or("请先选择导出目录")?;
            if loc
                .mounts
                .iter()
                .any(|p| p.is_dir() && crate::ai_sandbox::fs_guard::path_is_within(output, p))
            {
                return Err("连续导出目录不能位于输入目录内，请先选择独立输出目录".into());
            }
        }
        let recovery = resume.is_some();
        let mut task = resume.unwrap_or_else(|| Journal {
            next: spec.cap(),
            spec,
            code: call.spec.arguments["code"].as_str().unwrap().to_owned(),
            summary: bounded(
                call.spec.arguments["summary"]
                    .as_str()
                    .unwrap_or("连续执行")
                    .to_owned(),
                600,
            ),
            target: loc.target,
            mounts: loc.mounts,
            output: loc.output,
            disk_hash: String::new(),
            source_hash: String::new(),
            exports: vec![],
            done: Default::default(),
            durable: Default::default(),
            uncertain_export: false,
        });
        if recovery {
            task.done = task.durable.clone();
        }
        Ok(Self {
            id: call.id.clone(),
            task,
            path: loc.path,
            rev: loc.rev,
            sheet: loc.sheet,
            paused: false,
            pause_requested: false,
            end: 0,
            running: false,
            checking: None,
            staged_launch: None,
            cancel: Default::default(),
            source_meta: None,
            elapsed: 0,
            peak: 0,
            payload: 0,
            retry: 0,
            peak_seen: 0,
            elapsed_total: 0,
            failure_count: 0,
            failures: vec![],
        })
    }
    pub(super) fn matches(
        &self,
        mounts: &[PathBuf],
        output: Option<&Path>,
        path: Option<&Path>,
    ) -> bool {
        self.task.mounts == mounts
            && (self.mode() != Mode::Export || self.task.output.as_deref() == output)
            && self.path.as_deref().is_none_or(|p| Some(p) == path)
    }
    pub(super) fn mode(&self) -> Mode {
        self.task.spec.mode
    }

    pub(super) fn progress(&self, stage: &str) -> Progress {
        let t = &self.task;
        Progress {
            stage: stage.into(),
            unit: t.spec.unit().into(),
            done: t.done.items,
            total: t.spec.total,
            batches: t.done.batches,
            planned: t.done.batches + (t.spec.total - t.done.items).div_ceil(t.next),
            detail: format!(
                "读取 {} 文件次 · 插图 {} 张 · 导出 {} 份 · 写入 {} 格 · 每批 {}{} · 上批 {} ms · 峰值 {:.1} MiB",
                t.done.reads,
                t.done.images,
                t.done.exports,
                t.done.cells,
                t.next,
                t.spec.unit(),
                self.elapsed,
                self.peak as f64 / 1048576.
            ),
            failure_count: self.failure_count,
            failures: self.failures.clone(),
        }
    }
    pub(super) fn telemetry(&mut self, elapsed: u64, peak: usize, payload: usize) {
        self.elapsed = elapsed;
        self.elapsed_total += elapsed;
        self.peak = peak;
        self.peak_seen = self.peak_seen.max(peak);
        self.payload = payload;
    }
    pub(super) fn sync_saved_prefix(&mut self, board: &Board) {
        if self.path.is_some()
            && let Some(saved) = &board.resume
        {
            self.task.disk_hash.clone_from(&saved.disk_hash);
            self.task.durable = saved.durable.clone();
        }
    }
    pub(super) fn resume_after_pause(&mut self, board: &Board) {
        self.sync_saved_prefix(board);
        self.source_meta = None;
        self.paused = false;
    }
    pub(super) fn begin_check(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        self.checking = Some(rx);
        let deep = self.source_meta.is_none();
        let cancel = self.cancel.clone();
        let paths = self.task.mounts.clone();
        let path = self.path.clone();
        let exports = if deep {
            self.task.exports.clone()
        } else {
            vec![]
        };
        let wake = ctx.clone();
        std::thread::spawn(move || {
            let verify = || -> Result<Proof, String> {
                let disk = if deep {
                    path.as_deref()
                        .map(checkpoint::fingerprint)
                        .transpose()?
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                for (p, hash) in exports {
                    if cancel.is_cancelled() {
                        return Err("已取消来源核对".into());
                    }
                    if checkpoint::fingerprint(&p)? != hash {
                        return Err("已导出文件发生变化，请先核对".into());
                    }
                }
                let (meta, source) = manifest(&paths, deep, &cancel)?;
                Ok(Proof { disk, source, meta })
            };
            let _ = tx.send(verify());
            wake.request_repaint();
        });
    }
    pub(super) fn checking(&self) -> bool {
        self.checking.is_some() || self.staged_launch.is_some()
    }
    pub(super) fn waiting_prelaunch_checkpoint(&self) -> bool {
        self.staged_launch.is_some()
    }
    pub(super) fn poll_check(&mut self, board: &mut Board) -> Result<Option<WireToolCall>, String> {
        board.poll_results();
        if let Some((save_gen, _)) = self.staged_launch.as_ref() {
            if let Some(err) = board.take_write_error() {
                self.staged_launch = None;
                return Err(err);
            }
            if board.is_save_durable(*save_gen) {
                let (_, call) = self.staged_launch.take().unwrap();
                self.running = true;
                return Ok(Some(call));
            }
            return Ok(None);
        }
        if self.path.is_some()
            && let Some(err) = board.take_write_error()
        {
            self.checking = None;
            return Err(err);
        }
        let Some(rx) = &self.checking else {
            return Ok(None);
        };
        let proof = match rx.try_recv() {
            Ok(p) => p?,
            Err(TryRecvError::Empty) => return Ok(None),
            Err(_) => return Err("连续任务来源核对中断".into()),
        };
        self.checking = None;
        let t = &mut self.task;
        if let Some(meta) = &self.source_meta {
            if *meta != proof.meta {
                return Err("输入文件清单、大小或修改时间已变化，已暂停".into());
            }
        } else {
            if !t.source_hash.is_empty()
                && (t.disk_hash != proof.disk || t.source_hash != proof.source)
            {
                return Err("工作簿或输入文件已改变，不能沿用旧进度".into());
            }
            t.disk_hash = proof.disk;
            t.source_hash = proof.source;
            self.source_meta = Some(proof.meta);
        }
        if t.done.batches >= 5000 {
            return Err("实际执行达到 5000 批，请核对已完成区间并拆分任务".into());
        }
        self.end = (t.done.items + t.next).min(t.spec.total);
        let code = format!(
            "batch_start = {}\nbatch_end = {}\n{}",
            t.done.items, self.end, t.code
        );
        let summary = format!(
            "第 {} 批 · {}–{}{} · {}",
            t.done.batches + 1,
            t.done.items + 1,
            self.end,
            t.spec.unit(),
            t.summary
        );
        let call = WireToolCall {
            id: self.id.clone(),
            spec: ToolCallSpec {
                name: "run_python".into(),
                arguments: json!({"code":code,"summary":summary}),
            },
        };
        if let Some(path) = &self.path {
            // M10 pre-launch durability barrier: persist `uncertain_export` (and cursor)
            // on the background I/O worker before returning `Some(call)` to launch the sandbox.
            t.uncertain_export = t.spec.mode == Mode::Export;
            let save_gen = board.store(path, t, self.rev)?;
            board.poll_results();
            if let Some(err) = board.take_write_error() {
                return Err(err);
            }
            if board.is_save_durable(save_gen) {
                self.running = true;
                return Ok(Some(call));
            }
            self.staged_launch = Some((save_gen, call));
            return Ok(None);
        }
        self.running = true;
        Ok(Some(call))
    }

    pub(super) fn record(
        &mut self,
        board: &mut Board,
        result: &mut JsonValue,
        rev: (u64, u64, u64),
        dirty: bool,
    ) -> bool {
        self.running = false;
        self.rev = rev;
        let t = &mut self.task;
        let chunk = self.end - t.done.items;
        let files = result["exported_files"].as_array().map_or(0, Vec::len);
        let issue = result["file_check"]["matched"] == false;
        let ok = result["ok"] == true && !issue;
        let code = result["error_code"].as_str().unwrap_or("");
        let pressure = matches!(code, "image_limit" | "memory_limit" | "timeout");
        let retry = !ok
            && pressure
            && chunk > 1
            && files == 0
            && result["mutated_workbook"] != true
            && self.retry < 4;
        if !ok {
            self.failure_count += 1;
            if self.failures.len() >= 6 {
                self.failures.remove(0);
            }
            let reason = result["error"].as_str().unwrap_or("文件核对存在差异");
            let mut reason = reason.to_owned();
            for key in ["reads", "images"] {
                let check = &result["file_check"][key];
                if check["matched"] == false {
                    reason.push_str(&format!(
                        " · 缺少 {}，多出 {}，示例 {}",
                        check["missing_count"], check["extra_count"], check["missing"]
                    ));
                }
            }
            self.failures.push(format!(
                "第 {} 批（{}–{}）{}",
                t.done.batches + 1,
                t.done.items + 1,
                self.end,
                bounded(reason, 320)
            ));
        }
        if ok {
            t.done.business.accumulate(&result["business_check"]);
            t.done.items = self.end;
            t.done.batches += 1;
            t.done.reads += result["stats"]["files_read"].as_u64().unwrap_or(0);
            t.done.images += result["stats"]["images_inserted"].as_u64().unwrap_or(0);
            t.done.cells += result["stats"]["cells_written"].as_u64().unwrap_or(0);
            t.done.exports += files as u64;
            self.retry = 0;
            t.next = next_size(t.spec.cap(), chunk, self.elapsed, self.peak, self.payload);
            if t.spec.mode == Mode::Export {
                t.durable = t.done.clone();
                t.uncertain_export = false;
            }
        } else if retry {
            t.next = (chunk / 2).max(1);
            self.retry += 1;
            t.uncertain_export = false;
        } else {
            t.uncertain_export = files > 0
                || (issue && result["mutated_workbook"] == true)
                || (t.spec.mode == Mode::Export && matches!(code, "worker_lost" | "cancelled"));
            if issue {
                result["ok"] = json!(false);
                result["error_code"] = json!("file_mismatch");
                result["error"] = json!("核对有差异，已停止后续批次，先核查已提交内容");
            }
        }
        let mut more = (ok || retry) && t.done.items < t.spec.total;
        if let Some(path) = &self.path {
            board.poll_results();
            if let Some(err) = board.take_write_error() {
                result["ok"] = json!(false);
                result["error"] = json!(err);
                more = false;
            } else if ok && !more && (t.spec.mode == Mode::Export || !dirty) {
                board.forget();
            } else if let Err(e) = board.store(path, t, rev) {
                result["ok"] = json!(false);
                result["error"] = json!(e);
                more = false;
            }
        }
        result["session_restored"] = json!(false);
        result["session_reset"] = json!(true);
        result["schedule"] = json!({"completed":t.done.items,"total":t.spec.total,"batches":t.done.batches,"next_start":t.done.items,
            "elapsed_ms":self.elapsed_total,"peak_memory_bytes":self.peak_seen,"failed_attempts":self.failure_count,
            "exports":t.done.exports,"files_read":t.done.reads,"images_inserted":t.done.images,
            "cells_written":t.done.cells,"unit":t.spec.unit,"counts_are_scheduled_intervals":true});
        if !more {
            let mut report = t.done.business.clone();
            if !ok {
                report.accumulate(&result["business_check"]);
            }
            if let Some(check) = report.summary() {
                result["business_check"] = check;
            }
        }
        if !more && result["ok"] != true {
            result["schedule"]["check_partial_effects"] = json!(true);
        }
        board.progress = Some(self.progress(if more {
            "分批执行"
        } else if result["ok"] == true {
            "区间执行完毕，待核对"
        } else {
            "已暂停，需核对"
        }));
        more
    }
    pub(super) fn add_exports(&mut self, proofs: Vec<(PathBuf, String)>) {
        self.task.exports.extend(proofs);
    }
}

fn next_size(cap: usize, n: usize, ms: u64, peak: usize, payload: usize) -> usize {
    const MIB: usize = 1024 * 1024;
    let memory = crate::ai_sandbox::SandboxLimits::default().max_process_memory_bytes;
    let mut next = if ms > 4000 || (memory > 0 && peak > memory / 4 * 3) || payload > 100 * MIB {
        n / 2
    } else if ms < 1500 && (peak == 0 || peak < memory / 2) {
        n + n.div_ceil(4)
    } else {
        n
    };
    if payload > 0 {
        next = next.min((96 * MIB).saturating_mul(n) / payload);
    }
    next.clamp(1, cap)
}

pub(crate) enum Action {
    Pause,
    Continue,
    Recover,
    Discard,
}

impl Board {
    pub(crate) fn render(
        &mut self,
        ui: &mut egui::Ui,
        busy: bool,
        pause: Option<(bool, bool)>,
    ) -> Option<Action> {
        self.poll(ui.ctx());
        let pal = crate::theme::palette();
        let mut action = None;
        if let Some(p) = self
            .progress
            .as_ref()
            .filter(|_| busy || self.resume.is_none())
        {
            ui.horizontal(|ui| {
                ui.strong(&p.stage);
                if let Some((paused, requested)) = pause {
                    if paused && crate::ui_kit::small_action(ui, "继续").clicked() {
                        action = Some(Action::Continue);
                    }
                    if !paused
                        && ui.add_enabled_ui(!requested, |ui| {
                            crate::ui_kit::small_action(ui, if requested { "本批后暂停" } else { "暂停" })
                        }).inner
                            .clicked()
                    {
                        action = Some(Action::Pause);
                    }
                }
                if !p.failures.is_empty() {
                    ui.colored_label(pal.err_fg, format!("异常 {}", p.failure_count))
                        .on_hover_text(p.failures.join("\n"));
                }
            });
            let suffix = if p.unit == "批" {
                String::new()
            } else {
                format!(" · {} / 约 {} 批", p.batches, p.planned)
            };
            let progress = format!(
                "已运行 {} / {} {} · 剩余 {}{}",
                p.done, p.total, p.unit, p.total.saturating_sub(p.done), suffix
            );
            crate::ui_kit::progress_bar(ui, p.done as f32 / p.total.max(1) as f32, &progress);
            if !p.detail.is_empty() {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&p.detail)
                            .size(11.)
                            .color(pal.text_weak),
                    )
                    .truncate(),
                )
                .on_hover_text(&p.detail);
            }
            if let Some(f) = p.failures.last() {
                ui.add(
                    egui::Label::new(egui::RichText::new(f).size(11.).color(pal.err_fg)).truncate(),
                )
                .on_hover_text(p.failures.join("\n"));
            }
            ui.add_space(4.);
        }
        let can_recover_io = !self.saving() && !self.loading();
        if !busy && let Some(t) = &self.resume {
            let info = format!(
                "已运行 {} / {} {}，可恢复进度 {}",
                t.done.items,
                t.spec.total,
                t.spec.unit(),
                t.durable.items
            );
            ui.add(egui::Label::new(egui::RichText::new(info).strong()).truncate())
                .on_hover_text(format!(
                    "{}\n{}\n需重新附加 {} 个输入，并核对文件内容",
                    t.summary,
                    t.name(),
                    t.mounts.len()
                ));
            if t.done.items == t.spec.total
                && t.done.items > t.durable.items
                && self.saved_at.is_some()
            {
                ui.small("保存工作簿后即可结束记录。");
            }
            if t.uncertain_export {
                ui.colored_label(pal.err_fg, "上批提交结果待核实，请先检查文件及工作簿");
            }
            ui.horizontal(|ui| {
                if self.discard {
                    if crate::ui_kit::small_action(ui, "确认移除进度").clicked() {
                        action = Some(Action::Discard);
                    }
                    if crate::ui_kit::small_action(ui, "返回").clicked() {
                        self.discard = false;
                    }
                } else {
                    if ui.add_enabled_ui(!t.uncertain_export && can_recover_io, |ui| {
                        crate::ui_kit::small_action(ui, "核对并恢复…")
                    }).inner
                        .clicked()
                    {
                        action = Some(Action::Recover);
                    }
                    if crate::ui_kit::small_action(ui, "移除进度…")
                        .on_hover_text("仅移除本机记录，保留工作簿和所有导出文件")
                        .clicked()
                    {
                        self.discard = true;
                    }
                }
            });
        }
        if !self.notice.is_empty() {
            ui.add(
                egui::Label::new(egui::RichText::new(&self.notice).color(pal.warn_fg)).truncate(),
            )
            .on_hover_text(&self.notice);
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ai_business_recovery_carries_only_confirmed_prefix_issues() {
        let _env = crate::test_env::TestEnv::new("business-cursor");
        let call = WireToolCall {
            id: "task".into(),
            spec: ToolCallSpec {
                name: "run_python".into(),
                arguments: json!({"code":"range(batch_start,batch_end)","repeat":{"total":4,"batch_size":2}}),
            },
        };
        let make = |saved| {
            Plan::new(
                &call,
                Location {
                    path: None,
                    rev: (0, 0, 0),
                    sheet: 1,
                    target: "S".into(),
                    mounts: vec![],
                    output: None,
                },
                saved,
            )
            .unwrap()
        };
        let mut board = Board::default();
        let mut plan = make(None);
        plan.end = 2;
        let mut failed =
            json!({"ok":false,"error_code":"timeout","business_check":{"calls":1,"issues":99}});
        assert!(plan.record(&mut board, &mut failed, (0, 0, 0), false));
        let mut ok = json!({"ok":true,"business_check":{"calls":1,"compared":1,"issues":3}});
        assert!(plan.record(&mut board, &mut ok, (0, 0, 0), false));
        plan.task.durable = plan.task.done.clone();
        plan.task
            .done
            .business
            .accumulate(&json!({"calls":1,"issues":50}));
        let journal = serde_json::to_string(&plan.task).unwrap();
        let mut resumed = make(Some(serde_json::from_str(&journal).unwrap()));
        resumed.end = 4;
        let mut last = json!({"ok":true,"business_check":{"calls":1,"compared":1,"issues":2}});
        assert!(!resumed.record(&mut board, &mut last, (0, 0, 0), false));
        assert_eq!(last["business_check"]["issues"], 5);
        assert_eq!(last["business_check"]["compared"], 2);
        let mut legacy = serde_json::to_value(&resumed.task.durable).unwrap();
        legacy.as_object_mut().unwrap().remove("business");
        assert!(
            serde_json::from_value::<Cursor>(legacy)
                .unwrap()
                .business
                .summary()
                .is_none()
        );
    }

    #[test]
    fn progress_counts_every_failure_but_bounds_details() {
        let mut progress = super::Progress::default();
        for i in 0..10 {
            progress.fail(i.to_string());
        }
        assert_eq!(progress.failure_count, 10);
        assert_eq!(progress.failures, ["4", "5", "6", "7", "8", "9"]);
    }

    #[test]
    fn adaptive_sizes_obey_elapsed_memory_and_image_budgets() {
        let mib = 1024 * 1024;
        assert_eq!(next_size(100, 100, 20, 10 * mib, 10 * mib), 100);
        assert_eq!(next_size(100, 40, 20, 10 * mib, 10 * mib), 50);
        assert_eq!(next_size(100, 40, 5000, 0, 0), 20);
        assert_eq!(next_size(100, 40, 20, 180 * mib, 0), 20);
        assert_eq!(next_size(100, 40, 20, 0, 120 * mib), 20);
        assert_eq!(next_size(100, 1, 8000, 180 * mib, 125 * mib), 1);
        let mut args = json!({"code":"range(batch_start,batch_end)","repeat":{"total":1000000,"batch_size":10000,"bytes_per_item":128*mib}});
        assert!(Spec::parse(&args).is_err());
        args["repeat"] = json!({"total":1000,"batch_size":1000,"unit":"images"});
        assert_eq!(Spec::parse(&args).unwrap().cap(), 500);
        args["code"] = json!("# batch_start batch_end\n42");
        assert!(Spec::parse(&args).is_err());
    }

    #[test]
    #[cfg(windows)]
    fn board_async_checkpoint_io_orders_coalesces_drops_stale_loads_and_flushes_on_drop() {
        let env = crate::test_env::TestEnv::new("schedule-async-io");
        let book_a = env.path("a.xlsx");
        let book_b = env.path("b.xlsx");
        std::fs::write(&book_a, b"book-a").unwrap();
        std::fs::write(&book_b, b"book-b").unwrap();

        let make_journal = |target: &str, done_items: usize| Journal {
            spec: Spec {
                total: 10,
                batch_size: 2,
                mode: Mode::Workbook,
                unit: Some("rows".into()),
                bytes_per_item: 0,
            },
            code: "for i in range(batch_start, batch_end): pass".into(),
            summary: format!("task-{done_items}"),
            target: target.into(),
            mounts: vec![],
            output: None,
            disk_hash: "h".into(),
            source_hash: "s".into(),
            exports: vec![],
            done: Cursor {
                items: done_items,
                ..Default::default()
            },
            durable: Cursor::default(),
            uncertain_export: false,
            next: 2,
        };

        // 1) Coalescing & durability on Drop: rapid saves to book_a finish with the latest cursor
        //    on disk even if Board drops immediately without calling flush_io().
        {
            let mut board = Board::default();
            for step in 1..=8 {
                board
                    .store(&book_a, &make_journal("SheetA", step), (1, step as u64, 0))
                    .unwrap();
                assert_eq!(board.resume.as_ref().unwrap().done.items, step);
            }
            // Drop immediately without flush_io(): Drop must drain remaining writes cleanly.
        }
        let persisted = checkpoint::load::<Journal>(&book_a).unwrap().unwrap();
        assert_eq!(
            persisted.done.items, 8,
            "Drop must durably flush the latest coalesced checkpoint to disk"
        );

        // 2) Stale-generation drop on reload: start async reload(book_a) then immediately switch to
        //    book_b (which has a different checkpoint); book_a's late load must never overwrite book_b.
        checkpoint::save(&book_b, &make_journal("SheetB", 4)).unwrap();
        let mut board = Board::default();
        board.reload(Some(&book_a));
        board.reload(Some(&book_b));
        board.flush_io();
        assert!(!board.loading());
        assert_eq!(
            board.resume.as_ref().map(|j| (j.target.as_str(), j.done.items)),
            Some(("SheetB", 4)),
            "stale reload for book_a must be dropped after switching to book_b"
        );

        // 3) Strict save-then-remove ordering: store followed immediately by forget must leave no file.
        board
            .store(&book_b, &make_journal("SheetB", 6), (2, 1, 0))
            .unwrap();
        board.forget();
        assert!(board.resume.is_none());
        board.flush_io();
        assert!(!board.saving());
        assert!(
            checkpoint::load::<Journal>(&book_b).unwrap().is_none(),
            "ordered remove after store must delete the checkpoint on disk"
        );
    }

    #[test]
    #[cfg(windows)]
    fn plan_poll_check_gates_export_launch_on_prelaunch_checkpoint_durability() {
        let env = crate::test_env::TestEnv::new("schedule-prelaunch-barrier");
        let book = env.path("book.xlsx");
        let out = env.path("out");
        std::fs::write(&book, b"book-content").unwrap();
        std::fs::create_dir_all(&out).unwrap();

        let call = WireToolCall {
            id: "export-job".into(),
            spec: ToolCallSpec {
                name: "run_python".into(),
                arguments: json!({
                    "code": "for i in range(batch_start, batch_end): pass",
                    "repeat": {"mode": "export", "total": 4, "batch_size": 2, "unit": "files"}
                }),
            },
        };
        let mut plan = Plan::new(
            &call,
            Location {
                path: Some(book.clone()),
                rev: (1, 1, 0),
                sheet: 1,
                target: "Sheet1".into(),
                mounts: vec![],
                output: Some(out),
            },
            None,
        )
        .unwrap();

        let mut board = Board::default();
        board.set_io_paused(true);

        // Inject a completed source-verification proof into plan.checking.
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(Proof {
            disk: "disk-hash".into(),
            source: "src-hash".into(),
            meta: "meta-hash".into(),
        }))
        .unwrap();
        plan.checking = Some(rx);

        // First poll_check consumes Proof and stages the pre-launch uncertain_export save,
        // but MUST NOT launch the sandbox while the checkpoint write is still pending.
        let first = plan.poll_check(&mut board).unwrap();
        assert!(first.is_none(), "must gate launch until pre-launch checkpoint is durable");
        assert!(!plan.running);
        assert!(plan.waiting_prelaunch_checkpoint());
        assert!(plan.checking());
        assert!(board.saving());
        assert!(
            checkpoint::load::<Journal>(&book).unwrap().is_none(),
            "checkpoint is still paused in worker queue, not yet on disk"
        );

        // Polling again while I/O is still in-flight still must not launch.
        assert!(plan.poll_check(&mut board).unwrap().is_none());
        assert!(!plan.running);

        // Release the worker and wait for the pre-launch checkpoint save to finish.
        board.set_io_paused(false);
        board.flush_io();

        let persisted = checkpoint::load::<Journal>(&book)
            .unwrap()
            .expect("pre-launch checkpoint must now exist on disk");
        assert!(
            persisted.uncertain_export,
            "Mode::Export must durably record uncertain_export=true before launch"
        );

        // Now poll_check releases the staged sandbox call.
        let launched = plan
            .poll_check(&mut board)
            .unwrap()
            .expect("launch should proceed once pre-launch save is durable");
        assert_eq!(launched.id, "export-job");
        assert!(plan.running);
        assert!(!plan.waiting_prelaunch_checkpoint());
        assert!(!plan.checking());
    }

    #[test]
    #[cfg(windows)]
    fn board_retains_checkpoint_write_error_across_generation_bumps_and_halts_schedule() {
        let env = crate::test_env::TestEnv::new("schedule-write-err");
        let book = env.path("book.xlsx");
        let out = env.path("out");
        std::fs::write(&book, b"book-content").unwrap();
        std::fs::create_dir_all(&out).unwrap();

        // Force checkpoint::save to fail cleanly inside TestEnv by placing a file where
        // %LOCALAPPDATA%\CELLAN\ai_checkpoints directory would be created.
        let local_app = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap());
        let cellan_dir = local_app.join("CELLAN");
        std::fs::create_dir_all(&cellan_dir).unwrap();
        let blocker = cellan_dir.join("ai_checkpoints");
        std::fs::write(&blocker, b"not-a-directory").unwrap();

        let make_plan = || {
            let call = WireToolCall {
                id: "export-err".into(),
                spec: ToolCallSpec {
                    name: "run_python".into(),
                    arguments: json!({
                        "code": "for i in range(batch_start, batch_end): pass",
                        "repeat": {"mode": "export", "total": 4, "batch_size": 2, "unit": "files"}
                    }),
                },
            };
            Plan::new(
                &call,
                Location {
                    path: Some(book.clone()),
                    rev: (1, 1, 0),
                    sheet: 1,
                    target: "Sheet1".into(),
                    mounts: vec![],
                    output: Some(out.clone()),
                },
                None,
            )
            .unwrap()
        };

        // 1) Pre-launch save failure must abort poll_check with Err and never launch sandbox.
        let mut board = Board::default();
        board.set_io_paused(true);
        let mut plan = make_plan();
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(Proof {
            disk: "disk-hash".into(),
            source: "src-hash".into(),
            meta: "meta-hash".into(),
        }))
        .unwrap();
        plan.checking = Some(rx);
        assert!(plan.poll_check(&mut board).unwrap().is_none());
        assert!(plan.waiting_prelaunch_checkpoint());

        board.set_io_paused(false);
        board.flush_io();
        let err = plan
            .poll_check(&mut board)
            .expect_err("failed pre-launch checkpoint write must abort launch");
        assert!(!err.is_empty());
        assert!(!plan.running);
        assert!(!plan.waiting_prelaunch_checkpoint());
        assert!(!board.notice.is_empty());

        // 2) A failed write on an earlier generation in the same path_epoch must NOT be
        //    silently dropped when a later generation bumps self.generation, and must halt
        //    Plan::record (setting ok=false and more=false).
        let mut board = Board::default();
        let mut plan = make_plan();
        plan.end = 2;
        let gen1 = board.store(&book, &plan.task, (1, 1, 0)).unwrap();
        // Wait for gen1 to fail on the worker WITHOUT polling results yet.
        board.io.as_ref().unwrap().wait_idle();
        // Simulate a subsequent generation bump (e.g. another save/observe_save on same book)
        // after removing the blocker so the second save would succeed.
        std::fs::remove_file(&blocker).unwrap();
        board.generation = gen1.wrapping_add(1);
        board.poll_results();
        assert!(
            board.last_write_error.is_some(),
            "write error must be retained even after self.generation advances on the same path_epoch"
        );

        let mut res = json!({"ok": true});
        let more = plan.record(&mut board, &mut res, (1, 2, 0), true);
        assert!(
            !more,
            "Plan::record must halt schedule when a prior checkpoint write failed"
        );
        assert_eq!(res["ok"], json!(false));
        assert!(res["error"].as_str().is_some_and(|s| !s.is_empty()));

        // Once consumed by halting the schedule, a fresh save on the now-healthy disk succeeds.
        assert!(board.store(&book, &plan.task, (1, 3, 0)).is_ok());
        board.flush_io();
        assert!(board.take_write_error().is_none());
        assert!(checkpoint::load::<Journal>(&book).unwrap().is_some());
    }
}
