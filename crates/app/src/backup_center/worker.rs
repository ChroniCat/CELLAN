//! 本地备份中心专用后台线程（`cellan-backup`）。
//!
//! 职责：
//! - 串行化访问本地加密去重备份库（`sheetcore::backup::vault::Vault`），避免磁盘 I/O 与大工作簿序列化阻塞 UI 线程；
//! - 支持手动备份、定时增量备份、保存后入库与未命名工作簿 `rekey_untitled` 谱系迁移；
//! - 支持快照内联 6×5 表格预览（经 `format_cell_display` 预格式化）、新标签副本加载、恢复前强制保护快照与原地替换、另存导出、收藏/删除、配额清理与索引校验重建；
//! - 只读桥接旧版 `%LOCALAPPDATA%\CELLAN\versions\*.clv` 历史版本，确保升级后旧版本仍可预览、打开与导出。

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui;
use sheetcore::Workbook;
use sheetcore::backup::timeline;
use sheetcore::crypto::OpenDenied;
use sheetcore::backup::vault::{
    BackupTrigger, CaptureFileRequest, CaptureOutcome, CaptureWorkbookRequest, DocCatalogEntry,
    DocKey, LocalPackageSource, RetentionPolicy, RetentionReport, SnapshotMeta, SnapshotPreview,
    SnapshotHold, Vault, VaultError, VaultStats,
};

use super::RestoreVersion;
use super::types::{
    BackupDocItem, BackupSnapshotItem, PreviewGridData, SnapshotTriggerKind, VaultUsageView,
};

/// Coalesced background autosave `PostSave` payload (at most 1 pending per `doc_id`).
pub(crate) struct AutosavePostSaveJob {
    pub(crate) doc_uid: u64,
    pub(crate) doc_id: String,
    pub(crate) new_path: PathBuf,
    pub(crate) title: String,
    pub(crate) capture_on_save: bool,
    pub(crate) local_source: Option<LocalPackageSource>,
    pub(crate) saved_fingerprint: Option<u64>,
    pub(crate) policy: RetentionPolicy,
}

impl AutosavePostSaveJob {
    fn into_command(self) -> BackupWorkerCmd {
        BackupWorkerCmd::RekeyAndCaptureSaved {
            doc_uid: self.doc_uid,
            doc_id: self.doc_id,
            untitled_key: None,
            new_path: self.new_path,
            title: self.title,
            capture_on_save: self.capture_on_save,
            is_autosave: true,
            path_moved: false,
            local_source: self.local_source,
            saved_fingerprint: self.saved_fingerprint,
            policy: self.policy,
        }
    }
}

/// Result of enqueueing a coalesced autosave `PostSave` onto [`BackupWorker`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CoalesceEnqueue {
    Enqueued,
    Coalesced,
    Disconnected,
}

/// 后台线程接收的工作指令。
pub(crate) enum BackupWorkerCmd {
    CaptureWorkbook {
        doc_uid: u64,
        capture_id: u64,
        fingerprint: (u64, Option<u64>),
        book: Box<Workbook>,
        req: CaptureWorkbookRequest,
        policy: Option<RetentionPolicy>,
        manual: bool,
        pre_slim: bool,
    },
    RekeyAndCaptureSaved {
        doc_uid: u64,
        doc_id: String,
        untitled_key: Option<String>,
        new_path: PathBuf,
        title: String,
        capture_on_save: bool,
        is_autosave: bool,
        path_moved: bool,
        local_source: Option<LocalPackageSource>,
        saved_fingerprint: Option<u64>,
        policy: RetentionPolicy,
    },
    RekeyPath {
        old_path: PathBuf,
        new_path: PathBuf,
        title: String,
    },
    RefreshCatalog {
        generation: u64,
        active_doc_id: Option<String>,
        active_path: Option<PathBuf>,
        selected_doc_id: Option<String>,
        policy: RetentionPolicy,
    },
    LoadDocSnapshots {
        doc_id: String,
        original_path: Option<PathBuf>,
    },
    PreviewSnapshot {
        doc_id: String,
        snap_id: String,
        password: Option<String>,
        legacy: Option<(PathBuf, timeline::Version)>,
    },
    OpenAsNewTab {
        doc_id: String,
        snap_id: String,
        title: String,
        password: Option<String>,
        legacy: Option<(PathBuf, timeline::Version)>,
    },
    RestoreToCurrentDoc {
        version: RestoreVersion,
        draft_id: u128,
        save_target: Option<Box<sheetcore::xlsx::SaveTarget>>,
        current_title: String,
        current_book: Box<Workbook>,
        target_doc_id: String,
        target_snap_id: String,
        password: Option<String>,
    },
    ExportSnapshot {
        doc_id: String,
        snap_id: String,
        dest: PathBuf,
        legacy: Option<(PathBuf, timeline::Version)>,
    },
    ExportCrashDraft {
        source_path: PathBuf,
        dest: PathBuf,
    },
    SetPinned {
        doc_id: String,
        snap_id: String,
        pinned: bool,
    },
    DeleteSnapshot {
        doc_id: String,
        snap_id: String,
    },
    CleanupExpired {
        policy: RetentionPolicy,
    },
    VerifyAndRebuildCatalog,
}

/// 恢复至当前文档的后台完成载荷。
pub(crate) enum RestorePayload {
    /// 原文件已通过原子替换写回磁盘，由宿主通过标准打开管线重新加载。
    ReloadOnDisk {
        path: PathBuf,
        #[allow(dead_code)]
        pre_restore_snap_id: String,
        password: Option<String>,
    },
    /// 未命名文档：已验证并脱离临时路径，由宿主原地安装。
    ReplaceInMemory {
        book: Box<Workbook>,
        hold: SnapshotHold,
        #[allow(dead_code)]
        pre_restore_snap_id: String,
    },
    /// 历史快照格式与当前已绑定路径的文档（如含宏/原包对象的 `.xls`）无法无损互写：
    /// 保持原标签页路径绑定不被切断，并在新独立副本标签页中打开历史快照。
    OpenDetachedCopy {
        path: PathBuf,
        title: String,
        book: Box<Workbook>,
        #[allow(dead_code)]
        pre_restore_snap_id: String,
        status_msg: String,
    },
}

/// 加载历史快照时的结构化错误（区分密码缺失/错误与普通 I/O 错误）。
pub(crate) enum LoadSnapError {
    NeedsPassword,
    WrongPassword(String),
    Other(String),
}

/// 后台线程回传给 UI 的结构化结果。
pub(crate) enum BackupWorkerResult {
    CapturedWorkbook {
        doc_uid: u64,
        capture_id: u64,
        fingerprint: (u64, Option<u64>),
        manual: bool,
        pre_slim: bool,
        outcome: Result<CaptureOutcome, String>,
        hold: Option<SnapshotHold>,
    },
    SavedDocCaptured {
        doc_uid: u64,
        doc_id: String,
        saved_fingerprint: Option<u64>,
        rekeyed_doc_id: Option<String>,
        outcome: Result<Option<CaptureOutcome>, String>,
    },
    CatalogLoaded {
        generation: u64,
        docs: Vec<BackupDocItem>,
        current_doc_id: Option<String>,
        current_snaps: Vec<BackupSnapshotItem>,
        current_legacy: Vec<(String, PathBuf, timeline::Version)>,
        selected_doc_id: Option<String>,
        selected_snaps: Vec<BackupSnapshotItem>,
        selected_legacy: Vec<(String, PathBuf, timeline::Version)>,
        usage: VaultUsageView,
        pinned_stored_bytes: Option<u64>,
        error: Option<String>,
    },
    DocSnapshotsLoaded {
        doc_id: String,
        snaps: Vec<BackupSnapshotItem>,
        legacy: Vec<(String, PathBuf, timeline::Version)>,
        error: Option<String>,
    },
    PreviewLoaded(PreviewGridData),
    OpenAsNewTabReady {
        doc_id: String,
        snap_id: String,
        title: String,
        result: Result<Box<Workbook>, LoadSnapError>,
    },
    CheckRestoreWrite {
        version: RestoreVersion,
        path: PathBuf,
        approve: Sender<()>,
    },
    RestoreToCurrentReady {
        version: RestoreVersion,
        doc_id: String,
        snap_id: String,
        result: Result<RestorePayload, LoadSnapError>,
    },
    ExportDone {
        dest: PathBuf,
        result: Result<(), String>,
    },
    PinUpdated {
        result: Result<SnapshotMeta, String>,
    },
    Deleted {
        doc_id: String,
        snap_id: String,
        result: Result<(), String>,
    },
    CleanupDone {
        result: Result<RetentionReport, String>,
    },
    VerifyRebuildDone {
        result: Result<(VaultStats, usize, Vec<(String, String)>), String>,
    },
    WorkerPanicked {
        restoring: bool,
        capture_doc_uid: Option<u64>,
        capture_id: Option<u64>,
        post_save_doc_id: Option<String>,
        message: String,
    },
}

struct QueueInner {
    cmds: VecDeque<BackupWorkerCmd>,
    coalesced_autosaves: HashMap<String, AutosavePostSaveJob>,
    coalesced_order: VecDeque<String>,
    /// Superseded autosave jobs moved here so `LocalPackageSource` (`Arc<BasePackage>`) drops on
    /// `cellan-backup` rather than blocking the UI thread.
    retired: Vec<AutosavePostSaveJob>,
    closed: bool,
    #[cfg(test)]
    paused: bool,
}

struct SharedQueue {
    inner: Mutex<QueueInner>,
    wake: Condvar,
}

/// Automatic retention GC throttle inside `BackupWorker` so hitting `max_versions_per_doc`
/// or storage quota never rescans tens of thousands of `.chk` files on every single autosave.
pub(crate) struct AutoRetentionTracker {
    last_retention_at: Option<Instant>,
    last_age_check_at: Instant,
    writes_since_retention: usize,
    added_bytes_since_retention: u64,
}

impl AutoRetentionTracker {
    pub(crate) const MIN_COOLDOWN: Duration = Duration::from_secs(300);
    pub(crate) const SEVERE_COOLDOWN: Duration = Duration::from_secs(60);
    pub(crate) const WRITE_THRESHOLD: usize = 5;
    pub(crate) const ADDED_BYTES_THRESHOLD: u64 = 32 * 1024 * 1024;
    pub(crate) const AGE_INTERVAL: Duration = Duration::from_secs(600);

    pub(crate) fn new_at(now: Instant) -> Self {
        Self {
            last_retention_at: None,
            last_age_check_at: now,
            writes_since_retention: 0,
            added_bytes_since_retention: 0,
        }
    }

    pub(crate) fn record_capture(&mut self, added_bytes: u64) {
        self.writes_since_retention = self.writes_since_retention.saturating_add(1);
        self.added_bytes_since_retention =
            self.added_bytes_since_retention.saturating_add(added_bytes);
    }

    pub(crate) fn age_check_due(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_age_check_at) >= Self::AGE_INTERVAL
    }

    pub(crate) fn should_run_at(
        &self,
        now: Instant,
        needs_retention: bool,
        policy: &RetentionPolicy,
    ) -> bool {
        if !needs_retention {
            return false;
        }
        let Some(last) = self.last_retention_at else {
            return true;
        };
        let elapsed = now.saturating_duration_since(last);
        let severe_bytes = if policy.max_total_bytes > 0 {
            (policy.max_total_bytes / 4).max(Self::ADDED_BYTES_THRESHOLD)
        } else {
            u64::MAX
        };
        if self.added_bytes_since_retention >= severe_bytes {
            return elapsed >= Self::SEVERE_COOLDOWN;
        }
        elapsed >= Self::MIN_COOLDOWN
            && (self.writes_since_retention >= Self::WRITE_THRESHOLD
                || self.added_bytes_since_retention >= Self::ADDED_BYTES_THRESHOLD
                || self.age_check_due(now))
    }

    pub(crate) fn record_ran(&mut self, now: Instant) {
        self.last_retention_at = Some(now);
        self.last_age_check_at = now;
        self.writes_since_retention = 0;
        self.added_bytes_since_retention = 0;
    }
}

/// 本地备份中心后台工作线程句柄。
pub(crate) struct BackupWorker {
    queue: Arc<SharedQueue>,
    rx: Receiver<BackupWorkerResult>,
    wake_slot: Arc<Mutex<Option<egui::Context>>>,
}

impl Drop for BackupWorker {
    fn drop(&mut self) {
        let mut q = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        self.queue.wake.notify_all();
        #[cfg(test)]
        {
            // Release the queue lock and reject pending restores while the worker
            // finishes using this test profile. Production shutdown stays async.
            drop(q);
            loop {
                match self.rx.recv_timeout(Duration::from_secs(30)) {
                    Ok(message) => drop(message),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        assert!(std::thread::panicking(), "backup worker did not finish");
                        break;
                    }
                }
            }
        }
    }
}

impl BackupWorker {
    pub(crate) fn spawn(root: PathBuf, wake: Option<egui::Context>) -> Self {
        let queue = Arc::new(SharedQueue {
            inner: Mutex::new(QueueInner {
                cmds: VecDeque::new(),
                coalesced_autosaves: HashMap::new(),
                coalesced_order: VecDeque::new(),
                retired: Vec::new(),
                closed: false,
                #[cfg(test)]
                paused: false,
            }),
            wake: Condvar::new(),
        });
        let (res_tx, res_rx) = mpsc::channel::<BackupWorkerResult>();
        let wake_slot = Arc::new(Mutex::new(wake));
        let wake_bg = wake_slot.clone();
        let queue_bg = Arc::clone(&queue);
        let builder = std::thread::Builder::new().name("cellan-backup".into());
        let spawned = builder.spawn(move || {
            worker_loop(root, queue_bg, res_tx, wake_bg);
        });
        if let Err(err) = spawned {
            eprintln!("[backup_center] failed to spawn worker thread: {err}");
            let mut q = queue.inner.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
        }
        Self {
            queue,
            rx: res_rx,
            wake_slot,
        }
    }

    pub(crate) fn bind_wake(&self, ctx: &egui::Context) {
        if let Ok(mut guard) = self.wake_slot.lock() {
            if guard.is_none() {
                *guard = Some(ctx.clone());
            }
        }
    }

    pub(crate) fn send(&self, cmd: BackupWorkerCmd) -> bool {
        let mut q = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return false;
        }
        if let BackupWorkerCmd::RekeyPath { old_path, new_path, .. } = &cmd {
            let old_id = sheetcore::backup::vault::saved_doc_id_for_path(old_path);
            if let Some(job) = q.coalesced_autosaves.remove(&old_id) {
                q.coalesced_order.retain(|id| *id != old_id);
                q.cmds.push_back(job.into_command());
            }
            if old_id != sheetcore::backup::vault::saved_doc_id_for_path(new_path) {
                // The old filename may already name a different file. All
                // jobs still queued for this key must use their own bytes.
                for queued in &mut q.cmds {
                    if let BackupWorkerCmd::RekeyAndCaptureSaved { doc_id, path_moved, .. } = queued
                        && *doc_id == old_id
                    {
                        *path_moved = true;
                    }
                }
            }
        }
        q.cmds.push_back(cmd);
        self.queue.wake.notify_one();
        true
    }

    /// Enqueue an immediate manual save command, cancelling any superseded coalesced autosave
    /// for the same `doc_id` (and returning `Some(true)` when one was cancelled so the caller
    /// keeps `pending_jobs` exact).
    pub(crate) fn send_manual_save(&self, cmd: BackupWorkerCmd, doc_id: &str) -> Option<bool> {
        let mut q = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return None;
        }
        let replaced = if let Some(old) = q.coalesced_autosaves.remove(doc_id) {
            q.coalesced_order.retain(|id| id != doc_id);
            q.retired.push(old);
            true
        } else {
            false
        };
        q.cmds.push_back(cmd);
        self.queue.wake.notify_one();
        Some(replaced)
    }

    /// Enqueue a coalesced autosave `PostSave`, keeping only the newest snapshot per `doc_id`.
    pub(crate) fn send_autosave_post_save(&self, job: AutosavePostSaveJob) -> CoalesceEnqueue {
        let mut q = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return CoalesceEnqueue::Disconnected;
        }
        let doc_id = job.doc_id.clone();
        if let Some(old) = q.coalesced_autosaves.insert(doc_id.clone(), job) {
            q.retired.push(old);
            self.queue.wake.notify_one();
            CoalesceEnqueue::Coalesced
        } else {
            q.coalesced_order.push_back(doc_id);
            self.queue.wake.notify_one();
            CoalesceEnqueue::Enqueued
        }
    }

    pub(crate) fn has_coalesced_autosave(&self, doc_id: &str) -> bool {
        let q = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
        !q.closed && q.coalesced_autosaves.contains_key(doc_id)
    }

    #[cfg(test)]
    pub(crate) fn set_paused_for_test(&self, paused: bool) {
        let mut q = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
        q.paused = paused;
        self.queue.wake.notify_all();
    }

    pub(crate) fn drain_results(&self) -> Vec<BackupWorkerResult> {
        let mut out = Vec::new();
        while let Ok(item) = self.rx.try_recv() {
            out.push(item);
        }
        out
    }
}

const DELETE_GC_DEBOUNCE: Duration = Duration::from_secs(3);

fn worker_loop(
    root: PathBuf,
    queue: Arc<SharedQueue>,
    res_tx: Sender<BackupWorkerResult>,
    wake_slot: Arc<Mutex<Option<egui::Context>>>,
) {
    let mut cached_vault: Option<Vault> = None;
    let mut retention = AutoRetentionTracker::new_at(Instant::now());
    let mut pending_delete_gc: Option<Instant> = None;
    loop {
        let cmd = {
            let mut q = queue.inner.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if !q.retired.is_empty() {
                    let retired = std::mem::take(&mut q.retired);
                    drop(q);
                    drop(retired);
                    q = queue.inner.lock().unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                #[cfg(test)]
                if q.paused && !q.closed {
                    q = queue.wake.wait(q).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                if let Some(cmd) = q.cmds.pop_front() {
                    break cmd;
                }
                if let Some(doc_id) = q.coalesced_order.pop_front() {
                    if let Some(job) = q.coalesced_autosaves.remove(&doc_id) {
                        break job.into_command();
                    }
                    continue;
                }
                if q.closed {
                    drop(q);
                    if pending_delete_gc.take().is_some()
                        && let Ok(vault) = open_or_reuse_vault(&root, &mut cached_vault)
                    {
                        let _ = vault.gc();
                    }
                    return;
                }
                if let Some(since) = pending_delete_gc {
                    let elapsed = since.elapsed();
                    if elapsed >= DELETE_GC_DEBOUNCE {
                        pending_delete_gc = None;
                        drop(q);
                        if let Ok(vault) = open_or_reuse_vault(&root, &mut cached_vault) {
                            let _ = vault.gc();
                        }
                        q = queue.inner.lock().unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    let wait_for = DELETE_GC_DEBOUNCE - elapsed;
                    let (next_q, _) = queue
                        .wake
                        .wait_timeout(q, wait_for)
                        .unwrap_or_else(|e| e.into_inner());
                    q = next_q;
                } else {
                    q = queue.wake.wait(q).unwrap_or_else(|e| e.into_inner());
                }
            }
        };
        let (capture_doc_uid, capture_id) = match &cmd {
            BackupWorkerCmd::CaptureWorkbook {
                doc_uid,
                capture_id,
                ..
            } => (Some(*doc_uid), Some(*capture_id)),
            _ => (None, None),
        };
        let post_save_doc_id = match &cmd {
            BackupWorkerCmd::RekeyAndCaptureSaved { doc_id, .. } => Some(doc_id.clone()),
            _ => None,
        };
        let restoring = matches!(&cmd, BackupWorkerCmd::RestoreToCurrentDoc { .. });
        let heavy_heap_cmd = matches!(
            &cmd,
            BackupWorkerCmd::CaptureWorkbook { .. }
                | BackupWorkerCmd::RekeyAndCaptureSaved {
                    capture_on_save: true,
                    ..
                }
                | BackupWorkerCmd::RestoreToCurrentDoc { .. }
                | BackupWorkerCmd::CleanupExpired { .. }
                | BackupWorkerCmd::VerifyAndRebuildCatalog
        );
        let automatic = matches!(
            &cmd,
            BackupWorkerCmd::CaptureWorkbook { manual: false, .. }
                | BackupWorkerCmd::RekeyAndCaptureSaved {
                    capture_on_save: true,
                    is_autosave: true,
                    ..
                }
        );
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _priority = if automatic {
                crate::recalc_sched::ThreadPriorityGuard::automatic_backup()
            } else {
                None
            };
            handle_cmd(
                &root,
                cmd,
                &mut cached_vault,
                &mut retention,
                &mut pending_delete_gc,
                |version, path| {
                    // 只在暂存完成后请求一次批准。主线程不等待磁盘，关程序或超时均放弃写入。
                    let (approve, rx) = mpsc::channel();
                    if res_tx.send(BackupWorkerResult::CheckRestoreWrite {
                        version,
                        path,
                        approve,
                    }).is_err() {
                        return false;
                    }
                    if let Ok(guard) = wake_slot.lock()
                        && let Some(ctx) = guard.as_ref()
                    {
                        ctx.request_repaint();
                    }
                    rx.recv_timeout(Duration::from_secs(15)).is_ok()
                },
            )
        }));
        let msg = match res {
            Ok(out) => out,
            Err(_) => {
                cached_vault = None;
                BackupWorkerResult::WorkerPanicked {
                    restoring,
                    capture_doc_uid,
                    capture_id,
                    post_save_doc_id,
                    message: "本地备份后台任务异常中断，请重试".into(),
                }
            }
        };
        let _ = res_tx.send(msg);
        if heavy_heap_cmd {
            crate::recalc_sched::collect_current_thread_heap();
        } else {
            crate::recalc_sched::collect_current_thread_heap_light();
        }
        if let Ok(guard) = wake_slot.lock() {
            if let Some(ctx) = guard.as_ref() {
                ctx.request_repaint();
            }
        }
    }
}

fn open_or_reuse_vault<'a>(
    root: &Path,
    cached_vault: &'a mut Option<Vault>,
) -> Result<&'a Vault, VaultError> {
    if cached_vault.is_none() {
        *cached_vault = Some(Vault::open(root.to_path_buf())?);
    }
    Ok(cached_vault.as_ref().expect("cached vault initialized"))
}

fn quota_prevents_protection() -> String {
    crate::i18n::pick(
        "保护备份无法保留，请增加存储配额或取消部分收藏后重试",
        "The backup cannot be retained. Increase storage or unpin some backups and retry.",
    ).to_string()
}

fn maybe_run_auto_retention(
    vault: &Vault,
    meta: &SnapshotMeta,
    policy: &RetentionPolicy,
    retention: &mut AutoRetentionTracker,
    protection: bool,
) -> Result<(), String> {
    retention.record_capture(meta.added_bytes);
    let now = Instant::now();
    let check_age = retention.age_check_due(now);
    let needed = vault.needs_retention(&meta.doc_id, policy, check_age);
    if !retention.should_run_at(now, needed, policy) {
        // Timed retention keeps its cooldown. For an explicit request, verify the
        // byte cap even inside that cooldown (e.g. after unpinning a version).
        if !protection || !needed || policy.max_total_bytes == 0
            || vault.stats().map_err(|e| e.to_string())?.total_stored_bytes <= policy.max_total_bytes
        {
            return Ok(());
        }
    }
    // Only a manual capture that is actually about to retire older versions
    // needs this extra check. Timed and post-save jobs must keep their I/O budget.
    if protection {
        let check = vault.verify_snapshot(&meta.doc_id, &meta.snap_id).map_err(|e| e.to_string())?;
        if !check.ok {
            return Err(crate::i18n::pick(
                "本次备份无法读回，未清理旧版本，请重试",
                "The new backup could not be verified. Earlier versions were kept. Retry.",
            ).into());
        }
    }
    match vault.enforce_retention(policy) {
        Ok(_) => {}
        // Nothing was removed and the new backup is intact. The damaged one is
        // listed in the backup center, where the user can delete it.
        Err(VaultError::CorruptedSnapshot { .. }) => {}
        Err(e) => return Err(crate::i18n::format_ui!(
            "备份清理未完成，请重试：{e}",
            "Backup cleanup did not complete. Please retry. {e}",
        )),
    }
    retention.record_ran(now);
    let current = vault.get_snapshot_meta(&meta.doc_id, &meta.snap_id).map_err(|e| match e {
        VaultError::SnapshotNotFound { .. } => quota_prevents_protection(),
        err => crate::i18n::format_ui!(
            "无法确认清理后的备份，请重试：{err}",
            "Cannot verify the backup after cleanup. Please retry. {err}",
        ),
    })?;
    if current.doc_key != meta.doc_key || current.doc_id != meta.doc_id
        || current.snap_id != meta.snap_id || current.file_sha256 != meta.file_sha256
    {
        return Err(crate::i18n::pick(
            "本次备份已变化，无法确认备份完成",
            "The backup has changed. Backup completion could not be confirmed.",
        ).into());
    }
    Ok(())
}

fn check_restore_host(path: &Path) -> anyhow::Result<()> {
    if let Some(msg) = crate::doc_io::save::check_save_host(path, None) {
        anyhow::bail!("{msg}（已保留恢复前保护快照），请改用「在新标签打开」");
    }
    if crate::session_lock::has_fresh_election(path) {
        anyhow::bail!("检测到其他同事正在启动此文件的实时协作，已阻止恢复覆盖原文件（已保留恢复前保护快照），请改用「在新标签打开」");
    }
    Ok(())
}

fn handle_cmd(
    root: &Path,
    cmd: BackupWorkerCmd,
    cached_vault: &mut Option<Vault>,
    retention: &mut AutoRetentionTracker,
    pending_delete_gc: &mut Option<Instant>,
    approve_write: impl FnOnce(RestoreVersion, PathBuf) -> bool,
) -> BackupWorkerResult {
    match cmd {
        BackupWorkerCmd::CaptureWorkbook {
            doc_uid,
            capture_id,
            fingerprint,
            book,
            req,
            policy,
            manual,
            pre_slim,
        } => {
            let mut hold = None;
            let outcome = (|| -> Result<CaptureOutcome, String> {
                let vault = open_or_reuse_vault(root, cached_vault).map_err(|e| e.to_string())?;
                if (manual || pre_slim)
                    && let Some(pol) = policy.as_ref()
                    && pol.max_total_bytes != 0
                    && retention.last_retention_at.is_some_and(|t| t.elapsed() < AutoRetentionTracker::MIN_COOLDOWN)
                {
                    let stats = vault.stats().map_err(|e| e.to_string())?;
                    if stats.pinned_exceeds_quota_for(pol.max_total_bytes)
                        && stats.pinned_count > 0
                        && stats.pinned_count == stats.snapshot_count
                        && stats.total_stored_bytes > pol.max_total_bytes
                    {
                        return Err(quota_prevents_protection());
                    }
                }
                let out = vault
                    .capture_workbook_owned(*book, req, !manual)
                    .map_err(|e| e.to_string())?;
                if out.is_created()
                    && let Some(pol) = policy.as_ref()
                {
                    maybe_run_auto_retention(vault, out.meta(), pol, retention, manual || pre_slim)?;
                }
                if manual || pre_slim {
                    hold = Some(vault.hold_verified_snapshot(out.meta()).map_err(|e| {
                        crate::i18n::format_ui!(
                            "无法读回本次备份，未确认成功，请重试：{e}",
                            "Could not read the new backup. Backup not confirmed. Retry. {e}",
                        )
                    })?);
                }
                Ok(out)
            })();
            if outcome.is_err() {
                *cached_vault = None;
            }
            BackupWorkerResult::CapturedWorkbook {
                doc_uid,
                capture_id,
                fingerprint,
                manual,
                pre_slim,
                outcome,
                hold,
            }
        }
        BackupWorkerCmd::RekeyAndCaptureSaved {
            doc_uid,
            doc_id,
            untitled_key,
            new_path,
            title,
            capture_on_save,
            is_autosave,
            path_moved,
            local_source,
            saved_fingerprint,
            policy,
        } => {
            let mut rekeyed_doc_id = None;
            let outcome = (|| -> Result<Option<CaptureOutcome>, String> {
                let vault = open_or_reuse_vault(root, cached_vault).map_err(|e| e.to_string())?;
                if let Some(key) = untitled_key {
                    rekeyed_doc_id = vault.rekey_untitled(&key, &new_path, &title)
                        .map_err(|e| crate::i18n::format_ui!("未能迁移此草稿的备份历史：{e}", "Could not transfer the backup history for this draft. {e}"))?;
                }
                if !capture_on_save || (!path_moved && local_source.is_none() && !new_path.is_file()) {
                    drop(local_source);
                    return Ok(None);
                }
                let ext = new_path
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_ascii_lowercase());
                let norm = sheetcore::backup::vault::saved_doc_path(&new_path);
                let req = CaptureFileRequest {
                    source_path: new_path.clone(),
                    doc_key: DocKey::Path(norm),
                    title: title.clone(),
                    original_path: Some(new_path),
                    ext,
                    trigger: BackupTrigger::PostSave,
                    note: String::new(),
                    is_unsigned_draft: false,
                    load_incomplete: false,
                    sheet_names: Vec::new(),
                };
                let out = if path_moved {
                    let source = local_source.as_ref().ok_or_else(|| crate::i18n::pick(
                        "文件已改名，无法核实原保存版本。现有历史仍将迁移，请在新路径手动备份",
                        "Renamed before backup. Existing history will move. Back up the new path manually.",
                    ).to_string())?;
                    vault.capture_retained_post_save(req, source, is_autosave)
                } else {
                    vault.capture_post_save(req, local_source.as_ref(), is_autosave)
                }.map_err(|e| e.to_string())?;
                drop(local_source);
                if out.is_created() {
                    maybe_run_auto_retention(vault, out.meta(), &policy, retention, false)?;
                }
                Ok(Some(out))
            })();
            if outcome.is_err() {
                *cached_vault = None;
            }
            BackupWorkerResult::SavedDocCaptured {
                doc_uid,
                doc_id,
                saved_fingerprint,
                rekeyed_doc_id,
                outcome,
            }
        }
        BackupWorkerCmd::RekeyPath {
            old_path,
            new_path,
            title,
        } => {
            let doc_id = sheetcore::backup::vault::saved_doc_id_for_path(&new_path);
            let mut rekeyed_doc_id = None;
            let outcome = (|| -> Result<Option<CaptureOutcome>, String> {
                let vault = open_or_reuse_vault(root, cached_vault).map_err(|e| e.to_string())?;
                rekeyed_doc_id = vault.rekey_path(&old_path, &new_path, &title)
                    .map_err(|e| crate::i18n::format_ui!(
                        "文件已改名，原路径的备份历史未能完整迁移：{e}",
                        "File renamed, but transferring the backup history did not finish. {e}"
                    ))?;
                Ok(None)
            })();
            if outcome.is_err() {
                *cached_vault = None;
            }
            BackupWorkerResult::SavedDocCaptured {
                doc_uid: 0,
                doc_id,
                saved_fingerprint: None,
                rekeyed_doc_id,
                outcome,
            }
        }
        BackupWorkerCmd::RefreshCatalog {
            generation,
            active_doc_id,
            active_path,
            selected_doc_id,
            policy,
        } => {
            let backup_dir_display = root.display().to_string();
            let vault = match open_or_reuse_vault(root, cached_vault) {
                Ok(v) => v,
                Err(err) => {
                    *cached_vault = None;
                    return BackupWorkerResult::CatalogLoaded {
                        generation,
                        docs: Vec::new(),
                        current_doc_id: active_doc_id,
                        current_snaps: Vec::new(),
                        current_legacy: Vec::new(),
                        selected_doc_id,
                        selected_snaps: Vec::new(),
                        selected_legacy: Vec::new(),
                        usage: VaultUsageView {
                            quota_bytes: policy.max_total_bytes,
                            backup_dir_display,
                            ..Default::default()
                        },
                        pinned_stored_bytes: None,
                        error: Some(err.to_string()),
                    };
                }
            };
            let docs_raw = match vault.list_docs() {
                Ok(d) => d,
                Err(err) => {
                    return BackupWorkerResult::CatalogLoaded {
                        generation,
                        docs: Vec::new(),
                        current_doc_id: active_doc_id,
                        current_snaps: Vec::new(),
                        current_legacy: Vec::new(),
                        selected_doc_id,
                        selected_snaps: Vec::new(),
                        selected_legacy: Vec::new(),
                        usage: VaultUsageView {
                            quota_bytes: policy.max_total_bytes,
                            backup_dir_display,
                            ..Default::default()
                        },
                        pinned_stored_bytes: None,
                        error: Some(err.to_string()),
                    };
                }
            };
            let stats = vault.stats().unwrap_or_default();
            let mut docs: Vec<BackupDocItem> = docs_raw
                .iter()
                .map(|entry| map_doc_item(entry, active_doc_id.as_deref()))
                .collect();
            // A workbook with only damaged snapshots has no catalog entry to select.
            for bad in vault.list_unreadable(None).unwrap_or_default() {
                match docs.iter_mut().find(|d| d.doc_id == bad.doc_id) {
                    Some(doc) if doc.ext.is_empty() => doc.snapshot_count += 1,
                    Some(_) => {}
                    None => docs.push(BackupDocItem {
                        is_active: active_doc_id.as_deref() == Some(bad.doc_id.as_str()),
                        title: crate::i18n::pick("无法读取的备份", "Unreadable backups").into(),
                        latest_time_label: format_unix_ms_local(bad.modified_unix_ms),
                        latest_unix_ms: bad.modified_unix_ms,
                        snapshot_count: 1,
                        doc_id: bad.doc_id,
                        ..Default::default()
                    }),
                }
            }

            let (current_snaps, current_legacy) = match active_doc_id.as_deref() {
                Some(doc_id) => {
                    load_doc_snaps_with_legacy(vault, doc_id, active_path.as_deref())
                }
                None => (Vec::new(), Vec::new()),
            };

            let effective_selected = selected_doc_id
                .filter(|id| docs.iter().any(|d| &d.doc_id == id))
                .or_else(|| docs.first().map(|d| d.doc_id.clone()));

            let (selected_snaps, selected_legacy) = match effective_selected.as_deref() {
                Some(doc_id) if active_doc_id.as_deref() == Some(doc_id) => {
                    (current_snaps.clone(), current_legacy.clone())
                }
                Some(doc_id) => {
                    let orig = docs
                        .iter()
                        .find(|d| d.doc_id == doc_id)
                        .and_then(|d| d.original_path.as_deref())
                        .map(PathBuf::from);
                    load_doc_snaps_with_legacy(vault, doc_id, orig.as_deref())
                }
                None => (Vec::new(), Vec::new()),
            };

            let usage = map_usage_view(&stats, policy.max_total_bytes, backup_dir_display);
            BackupWorkerResult::CatalogLoaded {
                generation,
                docs,
                current_doc_id: active_doc_id,
                current_snaps,
                current_legacy,
                selected_doc_id: effective_selected,
                selected_snaps,
                selected_legacy,
                usage,
                pinned_stored_bytes: stats.pinned_stored_bytes,
                error: None,
            }
        }
        BackupWorkerCmd::LoadDocSnapshots {
            doc_id,
            original_path,
        } => match open_or_reuse_vault(root, cached_vault) {
            Ok(vault) => {
                let (snaps, legacy) =
                    load_doc_snaps_with_legacy(vault, &doc_id, original_path.as_deref());
                BackupWorkerResult::DocSnapshotsLoaded {
                    doc_id,
                    snaps,
                    legacy,
                    error: None,
                }
            }
            Err(err) => {
                *cached_vault = None;
                BackupWorkerResult::DocSnapshotsLoaded {
                    doc_id,
                    snaps: Vec::new(),
                    legacy: Vec::new(),
                    error: Some(err.to_string()),
                }
            }
        },
        BackupWorkerCmd::PreviewSnapshot {
            doc_id,
            snap_id,
            password,
            legacy,
        } => {
            if let Some((original, version)) = legacy {
                return BackupWorkerResult::PreviewLoaded(preview_legacy_version(
                    &doc_id,
                    &snap_id,
                    &original,
                    &version,
                    password.as_deref(),
                ));
            }
            let preview = match open_or_reuse_vault(root, cached_vault) {
                Ok(vault) => match vault.preview_snapshot(&doc_id, &snap_id, password.as_deref(), 6, 5) {
                    Ok(sp) => map_snapshot_preview(sp),
                    Err(VaultError::NeedsPassword) => PreviewGridData {
                        doc_id,
                        snap_id,
                        needs_password: true,
                        ..Default::default()
                    },
                    Err(VaultError::WrongPassword) => PreviewGridData {
                        doc_id,
                        snap_id,
                        needs_password: true,
                        error: Some("打开密码不正确，请重新输入".into()),
                        ..Default::default()
                    },
                    Err(err) => PreviewGridData {
                        doc_id,
                        snap_id,
                        error: Some(err.to_string()),
                        ..Default::default()
                    },
                },
                Err(err) => {
                    *cached_vault = None;
                    PreviewGridData {
                        doc_id,
                        snap_id,
                        error: Some(err.to_string()),
                        ..Default::default()
                    }
                }
            };
            BackupWorkerResult::PreviewLoaded(preview)
        }
        BackupWorkerCmd::OpenAsNewTab {
            doc_id,
            snap_id,
            title,
            password,
            legacy,
        } => {
            let result = if let Some((original, version)) = legacy {
                load_legacy_detached(&original, &version, password.as_deref())
            } else {
                (|| -> Result<Box<Workbook>, LoadSnapError> {
                    let vault = open_or_reuse_vault(root, cached_vault)
                        .map_err(|e| LoadSnapError::Other(e.to_string()))?;
                    let mat = vault
                        .materialize_to_temp(&doc_id, &snap_id)
                        .map_err(|e| LoadSnapError::Other(e.to_string()))?;
                    load_verified_detached(mat.path(), password.as_deref())
                })()
            };
            BackupWorkerResult::OpenAsNewTabReady {
                doc_id,
                snap_id,
                title,
                result,
            }
        }
        BackupWorkerCmd::RestoreToCurrentDoc {
            version,
            draft_id,
            save_target,
            current_title,
            current_book,
            target_doc_id,
            target_snap_id,
            password,
        } => {
            let doc_id_out = target_doc_id.clone();
            let snap_id_out = target_snap_id.clone();
            let result = (|| -> Result<RestorePayload, LoadSnapError> {
                let current_path = current_book.path.clone();
                let (current_doc_key, current_doc_id) =
                    super::doc_key_and_id(draft_id, current_path.as_deref());
                if current_doc_id != target_doc_id
                    || save_target.as_ref().map(|t| t.path()) != current_path.as_deref()
                {
                    return Err(LoadSnapError::Other(super::restore_changed().into()));
                }
                let vault = open_or_reuse_vault(root, cached_vault)
                    .map_err(|e| LoadSnapError::Other(e.to_string()))?;
                // 先校验目标快照可物化并能正常解密/读取（避免因缺密码白白产生无意义的恢复前快照）
                let mat = vault
                    .materialize_to_temp(&target_doc_id, &target_snap_id)
                    .map_err(|e| LoadSnapError::Other(format!("无法提取历史快照：{e}")))?;
                if mat.meta().doc_id != target_doc_id
                    || mat.meta().snap_id != target_snap_id
                    || mat.meta().doc_key != current_doc_key
                    || mat.meta().requires_copy_for_path()
                {
                    return Err(LoadSnapError::Other(super::restore_changed().into()));
                }
                let loaded = load_verified_detached(mat.path(), password.as_deref())?;
                let verified_pw = if sheetcore::crypto::needs_password(mat.path()) {
                    password.filter(|p| !p.is_empty())
                } else {
                    None
                };

                // Layer 3 无条件安全护栏（与 Layer 1/2 一致，均在写入恢复前保护快照之前执行）：
                // 1) 禁止对含数字签名、未通过修改密码验证、或缺少本地打开密码的受邀协作文档执行恢复覆盖/替换；
                if current_book.document_signature_source.is_some() {
                    return Err(LoadSnapError::Other(
                        "当前文件包含数字签名，已阻止恢复覆盖原文件（防止静默破坏数字签名）；请改用「在新标签打开」，核对后再另存或重新签名".into(),
                    ));
                }
                if current_book
                    .file_sharing
                    .as_ref()
                    .is_some_and(|f| f.requires_password())
                {
                    return Err(LoadSnapError::Other(
                        "当前文件受修改密码保护且尚未通过修改密码验证，已阻止恢复覆盖原文件；请先验证修改密码，或改用「在新标签打开」".into(),
                    ));
                }
                if current_book.lacks_local_open_password() {
                    return Err(LoadSnapError::Other(
                        "原协作工作簿设有打开密码且本机不持有原密码，已阻止覆盖当前文档；请改用「在新标签打开」".into(),
                    ));
                }

                let snap_ext = mat.meta().ext.to_ascii_lowercase();
                let dest_ext = current_path
                    .as_ref()
                    .and_then(|dest| dest.extension())
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let same_ext_overwrite = !dest_ext.is_empty() && dest_ext == snap_ext;
                let can_losslessly_convert_to_xls = current_path.is_some()
                    && !same_ext_overwrite
                    && dest_ext == "xls"
                    && !current_book.has_vba
                    && !current_book.has_biff8_unmodeled_objects()
                    && current_book.document_signature_source.is_none()
                    && !current_book.password_protected()
                    && current_book.encryption.is_none()
                    && current_book.source_encryption.is_none()
                    && current_book.protection.is_none()
                    && current_book.audit.log.is_none()
                    && current_book
                        .file_sharing
                        .as_ref()
                        .is_none_or(|f| !f.requires_password())
                    && !loaded.has_vba
                    && loaded.document_signature_source.is_none()
                    && !loaded.password_protected()
                    && loaded.encryption.is_none()
                    && loaded.source_encryption.is_none()
                    && loaded.file_sharing.is_none()
                    && loaded.audit.log.is_none()
                    && loaded.sheets.len() <= 255
                    && !loaded
                        .sheets
                        .iter()
                        .any(|s| !s.dynamic_formula_declarations().is_empty())
                    && !sheetcore::xls_write::has_modern_protection_for_xls(&loaded)
                    && sheetcore::xls_write::native_lossy_features(&loaded).is_empty();
                let will_overwrite_disk = same_ext_overwrite || can_losslessly_convert_to_xls;

                if will_overwrite_disk {
                    if let Some(dest) = current_path.as_deref() {
                        match sheetcore::document_sign::signature_status(dest) {
                            Ok(sheetcore::document_sign::SignatureStatus::Signed) => {
                                return Err(LoadSnapError::Other(
                                    "磁盘原文件包含数字签名，已阻止恢复覆盖原文件（防止静默破坏数字签名）；请改用「在新标签打开」，核对后再另存或重新签名".into(),
                                ));
                            }
                            Ok(
                                sheetcore::document_sign::SignatureStatus::EncryptedUninspectable,
                            ) => {
                                let mut candidates: Vec<&str> = Vec::new();
                                for pw in [
                                    current_book
                                        .source_encryption
                                        .as_ref()
                                        .map(|e| e.password.as_str()),
                                    current_book
                                        .encryption
                                        .as_ref()
                                        .map(|e| e.password.as_str()),
                                    verified_pw.as_deref(),
                                ]
                                .into_iter()
                                .flatten()
                                {
                                    if !pw.is_empty() && !candidates.contains(&pw) {
                                        candidates.push(pw);
                                    }
                                }
                                let mut inspected_unsigned = false;
                                for pw in candidates {
                                    match sheetcore::document_sign::is_signed_with_password(
                                        dest, pw,
                                    ) {
                                        Ok(true) => {
                                            return Err(LoadSnapError::Other(
                                                "磁盘原文件包含数字签名，已阻止恢复覆盖原文件（防止静默破坏数字签名）；请改用「在新标签打开」，核对后再另存或重新签名".into(),
                                            ));
                                        }
                                        Ok(false) => {
                                            inspected_unsigned = true;
                                            break;
                                        }
                                        Err(_) => {}
                                    }
                                }
                                if !inspected_unsigned {
                                    return Err(LoadSnapError::Other(
                                        "磁盘原文件已加密，无法核验是否包含数字签名，已阻止恢复覆盖原文件；请改用「在新标签打开」".into(),
                                    ));
                                }
                            }
                            Ok(sheetcore::document_sign::SignatureStatus::Unsigned) => {}
                            Err(err)
                                if err.chain().any(|c| {
                                    c.downcast_ref::<io::Error>()
                                        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
                                }) => {}
                            Err(err) => {
                                return Err(LoadSnapError::Other(format!(
                                    "无法核验原文件数字签名状态，已阻止恢复覆盖原文件：{err:#}；请改用「在新标签打开」"
                                )));
                            }
                        }
                    }
                    if (current_book.password_protected()
                        || current_book.encryption.is_some()
                        || current_book.source_encryption.is_some())
                        && !loaded.password_protected()
                        && loaded.encryption.is_none()
                        && loaded.source_encryption.is_none()
                    {
                        return Err(LoadSnapError::Other(
                            "当前文件已加密，而所选历史快照为未加密明文，已阻止恢复覆盖原文件（防止静默降级加密保护）；请改用「在新标签打开」，或重新设置打开密码后另存".into(),
                        ));
                    }
                }

                // 强制先为当前文档落盘一份恢复前保护快照，失败则立即中止恢复！
                let cur_ext = current_path
                    .as_ref()
                    .and_then(|p| p.extension())
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_ascii_lowercase())
                    .filter(|e| matches!(e.as_str(), "xlsx" | "xlsm" | "xls"));
                let pre_req = CaptureWorkbookRequest {
                    doc_key: current_doc_key,
                    title: current_title.clone(),
                    original_path: current_path.clone(),
                    ext: cur_ext,
                    trigger: BackupTrigger::PreRestore,
                    note: "恢复前自动保护".into(),
                };
                let pre_outcome = vault
                    .capture_workbook(&current_book, pre_req)
                    .map_err(|e| {
                        LoadSnapError::Other(format!("恢复前自动保护快照写入失败，已取消恢复：{e}"))
                    })?;
                let pre_restore_snap_id = pre_outcome.meta().snap_id.clone();
                let hold = vault.hold_verified_snapshot(pre_outcome.meta())
                    .map_err(|e| LoadSnapError::Other(crate::i18n::format_ui!(
                        "恢复前保护快照无法读回，已取消恢复，请重试：{e}",
                        "The pre-restore snapshot could not be read. Restore canceled. Retry. {e}",
                    )))?;

                // 若当前文档已保存到磁盘：
                // 1) 扩展名一致时直接原子覆盖写回并重载，100% 保持原路径、锁与原包对象；
                // 2) 当前为简单无宏/无未建模原包对象的 `.xls`，且历史 `.xlsx` 快照无 `.xls` 有损特性时，
                //    无损转写回原 `.xls` 磁盘路径并重载，保持原路径不断链；
                // 3) 跨格式且无法无损写回原路径时，绝不静默清空当前标签页的 `wb.path`，改为打开独立恢复副本标签。
                if let Some(dest) = current_path {
                    if will_overwrite_disk {
                        let target = save_target.ok_or_else(|| LoadSnapError::Other(super::restore_changed().into()))?;
                        target.write_export(|staged| {
                            if same_ext_overwrite {
                                let mut reader = File::open(mat.path())?;
                                let mut writer = File::create(staged)?;
                                io::copy(&mut reader, &mut writer)?;
                            } else {
                                let stage = sheetcore::xlsx::SaveTarget::capture(staged)?;
                                sheetcore::xlsx::save_snapshot_to_target(&stage, *loaded)?;
                            }
                            check_restore_host(&dest)?;
                            anyhow::ensure!(approve_write(version, dest.clone()), super::restore_changed());
                            // 等待前台核对期间，其他客户端仍可能发起选主或取得主持权。
                            check_restore_host(&dest)
                        }).map_err(|e| LoadSnapError::Other(crate::i18n::format_ui!(
                            "未恢复原文件（已保留恢复前保护快照）。{e:#}",
                            "The original file was not restored. The pre-restore backup is available. {e:#}",
                        )))?;
                        return Ok(RestorePayload::ReloadOnDisk {
                            path: dest,
                            pre_restore_snap_id,
                            password: verified_pw,
                        });
                    }
                    let stem = dest
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(current_title.as_str());
                    let copy_title = format!("{stem}-历史恢复副本");
                    let mut detached_book = loaded;
                    detached_book.draft_title = Some(copy_title.clone());
                    let status_msg = format!(
                        "该历史快照为 .{snap_ext} 格式，为保护原 .{dest_ext} 文件路径与原包对象不被覆盖丢失，已在新标签打开恢复副本「{copy_title}」"
                    );
                    return Ok(RestorePayload::OpenDetachedCopy {
                        path: dest,
                        title: copy_title,
                        book: detached_book,
                        pre_restore_snap_id,
                        status_msg,
                    });
                }
                Ok(RestorePayload::ReplaceInMemory {
                    book: loaded,
                    pre_restore_snap_id,
                    hold,
                })
            })();
            BackupWorkerResult::RestoreToCurrentReady {
                version,
                doc_id: doc_id_out,
                snap_id: snap_id_out,
                result,
            }
        }
        BackupWorkerCmd::ExportSnapshot {
            doc_id,
            snap_id,
            dest,
            legacy,
        } => {
            let result = if let Some((orig_path, version)) = legacy {
                let expected_ext = orig_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("");
                version
                    .export_new_with_expected_ext(expected_ext, &dest)
                    .map_err(|e| format!("{e:#}"))
            } else {
                (|| -> Result<(), String> {
                    let vault =
                        open_or_reuse_vault(root, cached_vault).map_err(|e| e.to_string())?;
                    vault
                        .export_snapshot(&doc_id, &snap_id, &dest)
                        .map_err(|e| e.to_string())
                })()
            };
            BackupWorkerResult::ExportDone { dest, result }
        }
        BackupWorkerCmd::ExportCrashDraft { source_path, dest } => {
            let result = match crate::recovery::export_crash_draft_if_wal(&source_path, &dest) {
                Ok(true) => Ok(()),
                Ok(false) => export_new_file_safe(&source_path, &dest),
                Err(err) => Err(err),
            };
            BackupWorkerResult::ExportDone { dest, result }
        }
        BackupWorkerCmd::SetPinned {
            doc_id,
            snap_id,
            pinned,
        } => {
            let result = (|| -> Result<SnapshotMeta, String> {
                let vault = open_or_reuse_vault(root, cached_vault).map_err(|e| e.to_string())?;
                vault
                    .set_pinned(&doc_id, &snap_id, pinned)
                    .map_err(|e| e.to_string())
            })();
            BackupWorkerResult::PinUpdated { result }
        }
        BackupWorkerCmd::DeleteSnapshot { doc_id, snap_id } => {
            let result = (|| -> Result<(), String> {
                let vault = open_or_reuse_vault(root, cached_vault).map_err(|e| e.to_string())?;
                vault
                    .delete_snapshot(&doc_id, &snap_id)
                    .map_err(|e| e.to_string())?;
                // Defer/debounce full-vault GC so deleting N snapshots runs GC once after idle/shutdown.
                *pending_delete_gc = Some(Instant::now());
                Ok(())
            })();
            BackupWorkerResult::Deleted {
                doc_id,
                snap_id,
                result,
            }
        }
        BackupWorkerCmd::CleanupExpired { policy } => {
            let result = (|| -> Result<RetentionReport, String> {
                let vault = open_or_reuse_vault(root, cached_vault).map_err(|e| e.to_string())?;
                let report = vault
                    .enforce_retention(&policy)
                    .map_err(|e| e.to_string())?;
                retention.record_ran(Instant::now());
                *pending_delete_gc = None;
                Ok(report)
            })();
            BackupWorkerResult::CleanupDone { result }
        }
        BackupWorkerCmd::VerifyAndRebuildCatalog => {
            *cached_vault = None;
            let result = (|| -> Result<(VaultStats, usize, Vec<(String, String)>), String> {
                let vault = open_or_reuse_vault(root, cached_vault).map_err(|e| e.to_string())?;
                let rep = vault.verify_all_dedup().map_err(|e| e.to_string())?;
                *pending_delete_gc = None;
                Ok((rep.stats, rep.checked_snapshots, rep.corrupted_ids))
            })();
            BackupWorkerResult::VerifyRebuildDone { result }
        }
    }
}

fn load_doc_snaps_with_legacy(
    vault: &Vault,
    doc_id: &str,
    original_path: Option<&Path>,
) -> (
    Vec<BackupSnapshotItem>,
    Vec<(String, PathBuf, timeline::Version)>,
) {
    let mut items: Vec<BackupSnapshotItem> = vault
        .list_snapshots(doc_id)
        .unwrap_or_default()
        .into_iter()
        .map(map_snapshot_item)
        .collect();
    for bad in vault.list_unreadable(Some(doc_id)).unwrap_or_default() {
        // The header may still be readable when the rest of the manifest is not.
        let item = match items.iter_mut().find(|i| i.snap_id == bad.snap_id) {
            Some(item) => item,
            None => {
                items.push(BackupSnapshotItem {
                    doc_id: bad.doc_id,
                    snap_id: bad.snap_id,
                    title: crate::i18n::pick("无法读取的备份", "Unreadable backup").into(),
                    created_unix_ms: bad.modified_unix_ms,
                    time_label: format_unix_ms_local(bad.modified_unix_ms),
                    ..Default::default()
                });
                items.last_mut().expect("just added")
            }
        };
        item.corrupted = true;
        item.pinned = false;
    }
    let mut legacy_out = Vec::new();
    if let (Some(orig), Some(legacy_root)) = (original_path, crate::version_history::storage_root())
    {
        if let Ok(versions) = timeline::list_for_catalog(&legacy_root, orig, doc_id) {
            let title = orig
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "工作簿".into());
            let ext = orig
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("xlsx")
                .to_ascii_lowercase();
            for ver in versions {
                let snap_id = format!("legacy:{doc_id}:{}", ver.id());
                items.push(BackupSnapshotItem {
                    doc_id: doc_id.to_owned(),
                    snap_id: snap_id.clone(),
                    title: title.clone(),
                    ext: ext.clone(),
                    trigger: SnapshotTriggerKind::LegacyVersion,
                    created_unix_ms: ver.created_unix_ms,
                    time_label: ver.stamp.clone(),
                    pinned: false,
                    note: "旧版历史版本（只读）".into(),
                    logical_bytes: ver.bytes,
                    added_bytes: ver.bytes,
                    is_encrypted: false,
                    is_signed: false,
                    is_unsigned_draft: false,
                    load_incomplete: false,
                    sheet_count: 0,
                    sheet_names: Vec::new(),
                    requires_copy_for_path: false,
                    is_legacy_clv: true,
                    legacy_path: Some(orig.to_path_buf()),
                    corrupted: false,
                });
                legacy_out.push((snap_id, orig.to_path_buf(), ver));
            }
        }
    }
    items.sort_by(|a, b| b.created_unix_ms.cmp(&a.created_unix_ms));
    (items, legacy_out)
}

pub(crate) fn load_verified_detached(
    path: &Path,
    password: Option<&str>,
) -> Result<Box<Workbook>, LoadSnapError> {
    let (mut loaded, diag) = if sheetcore::crypto::needs_password(path) {
        let Some(pw) = password.filter(|p| !p.is_empty()) else {
            return Err(LoadSnapError::NeedsPassword);
        };
        sheetcore::xlsx::load_with_password_diag(path, pw)
            .map_err(|e| match OpenDenied::of(&e) {
                Some(OpenDenied::WrongPassword) => {
                    LoadSnapError::WrongPassword("打开密码不正确，请重新输入".into())
                }
                _ => LoadSnapError::Other(format!("读取快照失败：{e:#}")),
            })?
    } else {
        sheetcore::xlsx::load_diag(path)
            .map_err(|e| LoadSnapError::Other(format!("读取快照失败：{e:#}")))?
    };
    if loaded.load_incomplete && !sheetcore::xlsx::can_save_compat_diagnostics(&loaded, &diag) {
        return Err(LoadSnapError::Other("备份快照未能完整读取，已中止加载".into()));
    }
    sheetcore::xlsx::detach_as_base_package(&mut loaded, path)
        .map_err(|e| LoadSnapError::Other(format!("无法分离临时备份包：{e:#}")))?;
    Ok(Box::new(loaded))
}

fn load_legacy_detached(
    original: &Path,
    version: &timeline::Version,
    password: Option<&str>,
) -> Result<Box<Workbook>, LoadSnapError> {
    let mut inner_err: Option<LoadSnapError> = None;
    let res = version.preview(original, |path| match load_verified_detached(path, password) {
        Ok(b) => Ok(Some(b)),
        Err(e) => {
            inner_err = Some(e);
            Ok(None)
        }
    });
    if let Some(err) = inner_err {
        return Err(err);
    }
    match res {
        Ok(Some(b)) => Ok(b),
        Ok(None) => Err(LoadSnapError::Other("读取旧版历史快照失败".into())),
        Err(e) => Err(LoadSnapError::Other(format!("{e:#}"))),
    }
}

fn preview_legacy_version(
    doc_id: &str,
    snap_id: &str,
    original: &Path,
    version: &timeline::Version,
    password: Option<&str>,
) -> PreviewGridData {
    let res = version.preview(original, |path| {
        match sheetcore::backup::vault::preview_ooxml_file(path, password, 6, 5) {
            Ok(Some(sheets)) => {
                let sheet_names: Vec<String> = sheets.iter().map(|s| s.name.clone()).collect();
                let active_sheet = sheet_names.first().cloned().unwrap_or_default();
                let (start_row, headers, rows) = if let Some(first) = sheets.into_iter().next() {
                    let rows = first
                        .rows
                        .into_iter()
                        .map(|r| {
                            r.into_iter()
                                .map(|cell| cell.chars().take(100).collect())
                                .collect()
                        })
                        .collect();
                    (first.start_row, first.headers, rows)
                } else {
                    (1, Vec::new(), Vec::new())
                };
                return Ok(PreviewGridData {
                    doc_id: doc_id.to_owned(),
                    snap_id: snap_id.to_owned(),
                    sheet_names,
                    active_sheet,
                    start_row,
                    headers,
                    rows,
                    loading: false,
                    needs_password: false,
                    error: None,
                });
            }
            Err(VaultError::NeedsPassword) => {
                return Ok(PreviewGridData {
                    doc_id: doc_id.to_owned(),
                    snap_id: snap_id.to_owned(),
                    needs_password: true,
                    ..Default::default()
                });
            }
            Err(VaultError::WrongPassword) => {
                return Ok(PreviewGridData {
                    doc_id: doc_id.to_owned(),
                    snap_id: snap_id.to_owned(),
                    needs_password: true,
                    error: Some("打开密码不正确，请重新输入".into()),
                    ..Default::default()
                });
            }
            Ok(None) | Err(_) => {}
        }
        let book = if sheetcore::crypto::needs_password(path) {
            let Some(pw) = password.filter(|p| !p.is_empty()) else {
                return Ok(PreviewGridData {
                    doc_id: doc_id.to_owned(),
                    snap_id: snap_id.to_owned(),
                    needs_password: true,
                    ..Default::default()
                });
            };
            match sheetcore::xlsx::load_with_password(path, pw) {
                Ok(b) => b,
                Err(e) if OpenDenied::of(&e) != Some(OpenDenied::WrongPassword) => return Err(e),
                Err(_) => {
                    return Ok(PreviewGridData {
                        doc_id: doc_id.to_owned(),
                        snap_id: snap_id.to_owned(),
                        needs_password: true,
                        error: Some("打开密码不正确，请重新输入".into()),
                        ..Default::default()
                    });
                }
            }
        } else {
            sheetcore::xlsx::load(path)?
        };
        let sheet_names: Vec<String> = book.sheets.iter().map(|s| s.name.clone()).collect();
        let active_sheet = sheet_names.first().cloned().unwrap_or_default();
        let mut start_row = 1u32;
        let mut headers = Vec::new();
        let mut rows = Vec::new();
        if let Some(sheet) = book.sheets.first() {
            if let Some((r1, c1, r2, c2)) = sheet.used_bounds() {
                start_row = r1.saturating_add(1);
                let end_r = r2.min(r1.saturating_add(5));
                let end_c = c2.min(c1.saturating_add(4));
                for c in c1..=end_c {
                    headers.push(col_index_label(c));
                }
                for r in r1..=end_r {
                    let row = (c1..=end_c)
                        .map(|c| {
                            sheetcore::style::format_cell_display(
                                sheet,
                                &book.styles,
                                book.date_system,
                                r,
                                c,
                            )
                            .chars()
                            .take(100)
                            .collect()
                        })
                        .collect();
                    rows.push(row);
                }
            }
        }
        Ok(PreviewGridData {
            doc_id: doc_id.to_owned(),
            snap_id: snap_id.to_owned(),
            sheet_names,
            active_sheet,
            start_row,
            headers,
            rows,
            loading: false,
            needs_password: false,
            error: None,
        })
    });
    match res {
        Ok(data) => data,
        Err(err) => PreviewGridData {
            doc_id: doc_id.to_owned(),
            snap_id: snap_id.to_owned(),
            error: Some(format!("{err:#}")),
            ..Default::default()
        },
    }
}

fn map_snapshot_preview(sp: SnapshotPreview) -> PreviewGridData {
    let sheet_names: Vec<String> = sp.sheets.iter().map(|s| s.name.clone()).collect();
    let first = sp.sheets.into_iter().next();
    match first {
        Some(sh) => PreviewGridData {
            doc_id: sp.doc_id,
            snap_id: sp.snap_id,
            sheet_names,
            active_sheet: sh.name,
            start_row: sh.start_row,
            headers: sh.headers,
            rows: sh.rows,
            loading: false,
            needs_password: false,
            error: None,
        },
        None => PreviewGridData {
            doc_id: sp.doc_id,
            snap_id: sp.snap_id,
            sheet_names,
            active_sheet: String::new(),
            start_row: 1,
            headers: Vec::new(),
            rows: Vec::new(),
            loading: false,
            needs_password: false,
            error: None,
        },
    }
}

fn col_index_label(mut col: u32) -> String {
    let mut out = Vec::new();
    loop {
        out.push((b'A' + (col % 26) as u8) as char);
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    out.into_iter().rev().collect()
}

pub(crate) fn map_trigger(t: BackupTrigger) -> SnapshotTriggerKind {
    match t {
        BackupTrigger::Manual => SnapshotTriggerKind::Manual,
        BackupTrigger::TimedIncremental => SnapshotTriggerKind::TimedIncremental,
        BackupTrigger::PreSave => SnapshotTriggerKind::PreSave,
        BackupTrigger::PostSave => SnapshotTriggerKind::PostSave,
        BackupTrigger::PreRestore => SnapshotTriggerKind::PreRestore,
        BackupTrigger::AutoRecover => SnapshotTriggerKind::AutoRecover,
    }
}

pub(crate) fn map_doc_item(entry: &DocCatalogEntry, active_doc_id: Option<&str>) -> BackupDocItem {
    let path_exists = entry
        .original_path
        .as_deref()
        .is_some_and(|p| Path::new(p).exists());
    BackupDocItem {
        doc_id: entry.doc_id.clone(),
        title: entry.title.clone(),
        original_path: entry.original_path.clone(),
        path_exists,
        is_untitled: entry.doc_key.is_untitled(),
        is_active: active_doc_id == Some(entry.doc_id.as_str()),
        ext: entry.ext.clone(),
        latest_time_label: format_unix_ms_local(entry.latest_created_unix_ms),
        latest_unix_ms: entry.latest_created_unix_ms,
        snapshot_count: entry.snapshot_count,
        pinned_count: entry.pinned_count,
        latest_logical_bytes: entry.latest_logical_bytes,
        total_added_bytes: entry.total_added_bytes,
    }
}

pub(crate) fn map_snapshot_item(meta: SnapshotMeta) -> BackupSnapshotItem {
    BackupSnapshotItem {
        requires_copy_for_path: meta.requires_copy_for_path(),
        doc_id: meta.doc_id,
        snap_id: meta.snap_id,
        title: meta.title,
        ext: meta.ext,
        trigger: map_trigger(meta.trigger),
        created_unix_ms: meta.created_unix_ms,
        time_label: format_unix_ms_local(meta.created_unix_ms),
        pinned: meta.pinned,
        note: meta.note,
        logical_bytes: meta.logical_bytes,
        added_bytes: meta.added_bytes,
        is_encrypted: meta.is_encrypted,
        is_signed: meta.is_signed,
        is_unsigned_draft: meta.is_unsigned_draft,
        load_incomplete: meta.load_incomplete,
        sheet_count: meta.sheet_count,
        sheet_names: meta.sheet_names,
        is_legacy_clv: false,
        legacy_path: None,
        corrupted: false,
    }
}

pub(crate) fn map_usage_view(
    stats: &VaultStats,
    quota_bytes: u64,
    backup_dir_display: String,
) -> VaultUsageView {
    VaultUsageView {
        doc_count: stats.doc_count,
        snapshot_count: stats.snapshot_count,
        pinned_count: stats.pinned_count,
        total_logical_bytes: stats.total_logical_bytes,
        total_stored_bytes: stats.total_stored_bytes,
        dedup_saved_bytes: stats.dedup_saved_bytes,
        quota_bytes,
        pinned_exceeds_quota: stats.pinned_exceeds_quota_for(quota_bytes),
        backup_dir_display,
    }
}

/// 将 Unix 毫秒时间戳格式化为面向用户的紧凑本地日期时间（UTC+8，零外部依赖）。
pub(crate) fn format_unix_ms_local(unix_ms: u64) -> String {
    if unix_ms == 0 {
        return "-".into();
    }
    format_unix_secs_local(unix_ms / 1000)
}

/// 将 Unix 秒时间戳格式化为 `YYYY-MM-DD HH:MM:SS`（UTC+8）。
pub(crate) fn format_unix_secs_local(unix_secs: u64) -> String {
    if unix_secs == 0 {
        return "-".into();
    }
    let shifted = unix_secs.saturating_add(8 * 3600);
    let days = (shifted / 86_400) as i64;
    let rem = shifted % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// 仅提取 `HH:MM`（用于状态栏紧凑徽章）。
pub(crate) fn format_unix_ms_hhmm(unix_ms: u64) -> String {
    if unix_ms == 0 {
        return String::new();
    }
    let shifted = (unix_ms / 1000).saturating_add(8 * 3600);
    let rem = shifted % 86_400;
    format!("{:02}:{:02}", rem / 3600, (rem % 3600) / 60)
}

fn civil_from_days(days_since_unix: i64) -> (i64, u32, u32) {
    let z = days_since_unix + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

fn export_new_file_safe(src: &Path, dest: &Path) -> Result<(), String> {
    if let Some(expected_ext) = src
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty())
    {
        let matches = dest
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case(expected_ext));
        if !matches {
            let actual_ext = dest
                .extension()
                .and_then(|e| e.to_str())
                .filter(|e| !e.is_empty());
            return Err(match actual_ext {
                Some(actual) => format!(
                    "该恢复草稿为原始格式副本（.{expected_ext}），不支持直接另存为 .{actual}，请保留 .{expected_ext} 扩展名"
                ),
                None => format!(
                    "该恢复草稿为原始格式副本（.{expected_ext}），请使用 .{expected_ext} 扩展名另存"
                ),
            });
        }
    }
    let absolute = std::path::absolute(dest).map_err(|e| e.to_string())?;
    let parent_raw = absolute
        .parent()
        .ok_or_else(|| "缺少导出目标目录".to_string())?;
    fs::create_dir_all(parent_raw).map_err(|e| e.to_string())?;
    let parent = parent_raw.canonicalize().map_err(|e| e.to_string())?;
    let file_name = absolute
        .file_name()
        .ok_or_else(|| "缺少导出文件名".to_string())?;
    let final_dest = parent.join(file_name);
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&final_dest)
        .map_err(|e| format!("无法创建导出文件（目标可能已存在）：{e}"))?;
    let res = (|| -> io::Result<()> {
        let mut reader = File::open(src)?;
        io::copy(&mut reader, &mut writer)?;
        writer.sync_all()?;
        Ok(())
    })();
    if let Err(err) = res {
        drop(writer);
        let _ = fs::remove_file(&final_dest);
        return Err(format!("导出备份副本失败：{err}"));
    }
    Ok(())
}

// The only files modified belong to this test's fresh TestEnv.
#[cfg(test)]
#[cfg(windows)]
mod m3_restore_points {
    use super::*;
    use crate::test_env::FixtureSheets as _;
    use crate::test_env::TestEnv;
    use sheetcore::backup::vault::{SnapshotManifest, SnapshotPayload};
    use sheetcore::{Cell, Value};
    use std::os::windows::fs::OpenOptionsExt;

    fn book(n: f64) -> Workbook {
        let mut b = Workbook::new_blank();
        b.fixture_sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(n),
                formula: None,
            },
        );
        b
    }

    fn request(key: &DocKey, trigger: BackupTrigger, path: Option<&Path>) -> CaptureWorkbookRequest {
        CaptureWorkbookRequest {
            doc_key: key.clone(),
            title: "M3".into(),
            original_path: path.map(Path::to_owned),
            ext: Some("xlsx".into()),
            trigger,
            note: String::new(),
        }
    }

    fn manifest(root: &Path, m: &SnapshotMeta) -> PathBuf {
        let p = root
            .join("snapshots")
            .join(&m.doc_id)
            .join(format!("{}.snap", m.snap_id));
        assert!(
            p.canonicalize()
                .unwrap()
                .starts_with(root.canonicalize().unwrap())
        );
        p
    }

    fn restored(v: &Vault, doc: &str, snap: &str) -> Workbook {
        let temp = v.materialize_to_temp(doc, snap).unwrap();
        assert_eq!(temp.meta().doc_id, doc);
        assert_eq!(temp.meta().snap_id, snap);
        let mut book = sheetcore::xlsx::load(temp.path()).unwrap();
        if !book.sheets[0].pictures.is_empty() {
            // XLSX loading keeps the package part name. Materialize while the temporary file exists.
            let mut zip = sheetcore::pic::MediaZipSource::open_file(temp.path()).unwrap();
            for p in &mut book.fixture_sheet_mut(0).pictures {
                p.data = Some(Arc::new(zip.read_part(&p.part, 1 << 20).unwrap()));
            }
        }
        book
    }

    fn assert_current(b: &Workbook) {
        assert_eq!(b.sheets[0].value(0, 0), Value::Number(22.));
        assert_eq!(b.sheets[0].pictures.len(), 1);
        let p = &b.sheets[0].pictures[0];
        let image = image::load_from_memory(p.data.as_deref().unwrap())
            .unwrap()
            .to_rgb8();
        assert_eq!(image.dimensions(), (17, 12));
        assert!(image.pixels().all(|p| p.0 == [18, 56, 78]));
    }

    #[test]
    fn before_restore_759_exact_snapshot_must_reopen_with_its_media_or_preserve_the_original() {
        let env = TestEnv::new("m3-759");
        let mut failed = Vec::new();
        for mode in ["healthy", "missing", "truncated", "busy"] {
            let root = env.path(&format!("vault-{mode}"));
            let disk = env.path(&format!("book-{mode}.xlsx"));
            let v = Vault::open(root.clone()).unwrap();
            let (key, id) = super::super::doc_key_and_id(1, Some(&disk));
            let old = book(11.);
            let mut now = book(22.);
            let mut buf = io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(17, 12, image::Rgb([18, 56, 78])))
                .write_to(&mut buf, image::ImageFormat::Png)
                .unwrap();
            let png = buf.into_inner();
            now.fixture_sheet_mut(0).pictures.push(sheetcore::pic::Picture {
                rect: (1, 4, 2, 5),
                part: sheetcore::pic_write::memory_part(&png, "png"),
                data: Some(Arc::new(png)),
                ext: "png".into(),
                name: "receipt".to_owned(),
                ..Default::default()
            });
            now.fixture_sheet_mut(0).pictures_dirty = true;
            sheetcore::xlsx::save_atomic(&disk, &now).unwrap();
            now.path = Some(disk.clone());
            let bytes = fs::read(&disk).unwrap();
            let a = v
                .capture_workbook(&old, request(&key, BackupTrigger::Manual, Some(&disk)))
                .unwrap();
            let b = v
                .capture_workbook(&now, request(&key, BackupTrigger::Manual, Some(&disk)))
                .unwrap();
            let b = b.meta();
            assert_current(&restored(&v, &id, &b.snap_id));
            let m: SnapshotManifest = serde_json::from_slice(&fs::read(manifest(&root, b)).unwrap()).unwrap();
            let SnapshotPayload::OoxmlParts { entries } = m.payload else {
                panic!("not parts")
            };
            let e = entries.iter().find(|e| e.name.starts_with("xl/media/")).unwrap();
            let chunk = &e.chunks[0];
            assert!(chunk.len() > 2 && chunk.chars().all(|c| c.is_ascii_hexdigit()));
            let object = root
                .join("objects")
                .join(&chunk[..2])
                .join(format!("{chunk}.chk"));
            assert!(
                object
                    .canonicalize()
                    .unwrap()
                    .starts_with(root.canonicalize().unwrap())
            );
            let held = match mode {
                "missing" => {
                    fs::remove_file(&object).unwrap();
                    None
                }
                "truncated" => {
                    fs::write(&object, []).unwrap();
                    None
                }
                "busy" => Some(File::options().read(true).share_mode(0).open(&object).unwrap()),
                _ => None,
            };
            if mode != "healthy" {
                assert!(v.materialize_to_temp(&id, &b.snap_id).is_err());
            }
            let cmd = BackupWorkerCmd::RestoreToCurrentDoc {
                version: RestoreVersion {
                    doc_uid: 1,
                    wb_epoch: 1,
                    doc_gen: 0,
                },
                draft_id: 1,
                save_target: Some(Box::new(sheetcore::xlsx::SaveTarget::capture(&disk).unwrap())),
                current_title: "M3".into(),
                current_book: Box::new(now),
                target_doc_id: id.clone(),
                target_snap_id: a.meta().snap_id.clone(),
                password: None,
            };
            let mut approved = false;
            let target = a.meta().snap_id.clone();
            let mut readable_at_approval = None;
            let answer = handle_cmd(
                &root,
                cmd,
                &mut Some(v.clone()),
                &mut AutoRetentionTracker::new_at(Instant::now()),
                &mut None,
                |_, path| {
                    assert_eq!(path, disk);
                    assert_eq!(fs::read(&disk).unwrap(), bytes);
                    let current = v
                        .list_snapshots(&id)
                        .unwrap()
                        .into_iter()
                        .find(|m| m.trigger == BackupTrigger::PreRestore)
                        .expect("protection before approval");
                    assert_ne!(current.snap_id, target);
                    readable_at_approval = Some(v.materialize_to_temp(&id, &current.snap_id).is_ok());
                    approved = true;
                    true
                },
            );
            match answer {
                BackupWorkerResult::RestoreToCurrentReady {
                    result:
                        Ok(RestorePayload::ReloadOnDisk {
                            pre_restore_snap_id, ..
                        }),
                    ..
                } => {
                    let disk_now = sheetcore::xlsx::load(&disk).unwrap().sheet(0).value(0, 0).clone();
                    println!(
                        "M3-759 mode={mode} approved={approved} replacement=true pre={pre_restore_snap_id} readable={readable_at_approval:?} disk={disk_now:?}"
                    );
                    if mode == "busy" || readable_at_approval != Some(true) {
                        failed.push(format!(
                            "{mode}: approved={approved} readable={readable_at_approval:?}, disk={disk_now:?}"
                        ));
                        continue;
                    }
                    assert!(approved);
                    assert_ne!(pre_restore_snap_id, a.meta().snap_id);
                    assert_current(&restored(&v, &id, &pre_restore_snap_id));
                    assert_current(&restored(&v, &id, &b.snap_id));
                    let after = sheetcore::xlsx::load(&disk).unwrap();
                    assert_eq!(after.sheets[0].value(0, 0), Value::Number(11.));
                    assert!(after.sheets[0].pictures.is_empty());
                }
                BackupWorkerResult::RestoreToCurrentReady { result: Err(_), .. } => {
                    assert!(matches!(mode, "busy" | "truncated"), "healthy/missing must work");
                    println!("M3-759 mode={mode} approved={approved} replacement=false");
                    assert_eq!(readable_at_approval, None);
                    assert!(
                        !approved,
                        "approval should be requested only after a usable backup"
                    );
                    assert_eq!(fs::read(&disk).unwrap(), bytes);
                    let original = sheetcore::xlsx::load(&disk).unwrap();
                    assert_eq!(original.sheets[0].value(0, 0), Value::Number(22.));
                    assert_eq!(original.sheets[0].pictures.len(), 1);
                }
                _ => panic!("unexpected restore result"),
            }
            drop(held);
            let prior_version = restored(&v, &id, &a.meta().snap_id);
            assert_eq!(prior_version.sheets[0].value(0, 0), Value::Number(11.));
            assert!(prior_version.sheets[0].pictures.is_empty());
            if mode == "busy" {
                assert_current(&restored(&v, &id, &b.snap_id));
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
    }

    #[test]
    fn gc_761_requires_the_full_snapshot_set_and_keeps_the_favourite_after_unlock() {
        let env = TestEnv::new("m3-761");
        let mut failed = Vec::new();
        for op in ["gc", "verify", "quota", "no-quota"] {
            for lock in [false, true] {
                let root = env.path(&format!("vault-{op}-{lock}"));
                let v = Vault::open(root.clone()).unwrap();
                let key = DocKey::Untitled("m3".into());
                let capture = |n| {
                    v.capture_workbook(&book(n), request(&key, BackupTrigger::Manual, None))
                        .unwrap()
                        .meta()
                        .clone()
                };
                let a = capture(111.);
                let b = capture(222.);
                v.set_pinned(&a.doc_id, &a.snap_id, true).unwrap();
                let check = || {
                    for (m, expected) in [(&a, 111.), (&b, 222.)] {
                        let snap = restored(&v, &m.doc_id, &m.snap_id);
                        assert_eq!(snap.sheets[0].value(0, 0), Value::Number(expected));
                    }
                };
                check();
                let p = manifest(&root, &a);
                let before = fs::read(&p).unwrap();
                let run = || match op {
                    "gc" => v.gc().map(|r| r.removed_chunks),
                    "verify" => v.verify_all_dedup().map(|r| r.gc.removed_chunks),
                    _ => v
                        .enforce_retention(&RetentionPolicy {
                            max_age_days: 0,
                            max_versions_per_doc: 0,
                            max_total_bytes: if op == "quota" { 100_000_000 } else { 0 },
                        })
                        .map(|r| r.gc.removed_chunks),
                };
                let held = lock.then(|| File::options().read(true).share_mode(0).open(&p).unwrap());
                assert_eq!(File::open(&p).is_err(), lock);
                let result = run();
                drop(held);
                println!(
                    "M3-761 op={op} occupied={lock} maintenance_failed={}",
                    result.is_err()
                );
                assert_eq!(fs::read(&p).unwrap(), before);
                if lock && result.is_ok() {
                    let readable = v.materialize_to_temp(&a.doc_id, &a.snap_id).is_ok();
                    failed.push(format!(
                        "{op}: unreadable favourite skipped, removed={result:?}, readable={readable}"
                    ));
                    continue;
                }
                check();
                if !lock {
                    assert_eq!(result.unwrap(), 0);
                }
                assert_eq!(run().unwrap(), 0, "retry after unlocking");
                check();
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
    }

    #[test]
    fn quota_765_manual_and_pre_slim_must_not_report_an_already_evicted_snapshot() {
        let env = TestEnv::new("m3-765");
        let mut failed = Vec::new();
        for pre_slim in [true, false] {
            for over in [false, true] {
                let root = env.path(&format!("vault-{pre_slim}-{over}"));
                let v = Vault::open(root.clone()).unwrap();
                let fav = v
                    .capture_workbook(
                        &book(17.),
                        request(&DocKey::Untitled("other".into()), BackupTrigger::Manual, None),
                    )
                    .unwrap()
                    .meta()
                    .clone();
                v.set_pinned(&fav.doc_id, &fav.snap_id, true).unwrap();
                assert!(fav.added_bytes > 1);
                // Unit-scale policy, not an attempt to reproduce the UI's minimum of 128 MiB.
                // The second click uses the same retention tracker and vault, inside the
                // cooldown of the first operation. The third click lifts the quota and must work.
                let mut tracker = AutoRetentionTracker::new_at(Instant::now());
                for attempt in 0..3 {
                    let blocked = over && attempt < 2;
                    let policy = RetentionPolicy {
                        max_versions_per_doc: 0,
                        max_age_days: 0,
                        max_total_bytes: if blocked { 1 } else { 0 },
                    };
                    let trigger = if pre_slim {
                        BackupTrigger::PreRestore
                    } else {
                        BackupTrigger::Manual
                    };
                    let cmd = BackupWorkerCmd::CaptureWorkbook {
                        doc_uid: 1,
                        capture_id: 2 + attempt,
                        fingerprint: (3, None),
                        book: Box::new(book(42.)),
                        req: request(&DocKey::Untitled("m3".into()), trigger, None),
                        policy: Some(policy),
                        manual: true,
                        pre_slim,
                    };
                    let answer = handle_cmd(
                        &root,
                        cmd,
                        &mut Some(v.clone()),
                        &mut tracker,
                        &mut None,
                        |_, _| panic!("not a restore"),
                    );
                    let BackupWorkerResult::CapturedWorkbook { outcome, .. } = answer else {
                        panic!("bad reply")
                    };
                    let old = restored(&v, &fav.doc_id, &fav.snap_id);
                    assert_eq!(old.sheets[0].value(0, 0), Value::Number(17.));
                    println!(
                        "M3-765 attempt={attempt} limited={blocked} pre_slim={pre_slim} ok={}",
                        outcome.is_ok()
                    );
                    match outcome {
                        Ok(out) => {
                            let meta = out.meta();
                            if blocked {
                                let readable = v.materialize_to_temp(&meta.doc_id, &meta.snap_id).is_ok();
                                failed.push(format!(
                                    "attempt={attempt} pre_slim={pre_slim} acknowledged over quota: readable={readable}"
                                ));
                                continue;
                            }
                            let saved = restored(&v, &meta.doc_id, &meta.snap_id);
                            assert_eq!(saved.sheets[0].value(0, 0), Value::Number(42.));
                        }
                        Err(error) => {
                            assert!(blocked);
                            // A second rejected click must not leave cancelled versions.
                            assert_eq!(v.stats().unwrap().snapshot_count, 1);
                            assert!(
                                error.contains("配额") || error.contains("storage") || error.contains("quota"),
                                "{error}"
                            );
                        }
                    }
                }
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
    }

    #[test]
    fn damaged_backup_761_is_listed_and_its_deletion_lets_cleanup_resume() {
        let env = TestEnv::new("m3-761-remedy");
        let root = env.path("vault");
        let v = Vault::open(root.clone()).unwrap();
        let capture = |key: &str, n| {
            v.capture_workbook(&book(n), request(&DocKey::Untitled(key.into()), BackupTrigger::Manual, None))
                .unwrap().meta().clone()
        };
        let policy = RetentionPolicy { max_versions_per_doc: 1, max_age_days: 0, max_total_bytes: 0 };
        // One workbook also has good versions. The other has nothing but a damaged favourite.
        let old = capture("mixed", 11.);
        capture("mixed", 22.);
        let lone = capture("lone", 33.);
        v.set_pinned(&lone.doc_id, &lone.snap_id, true).unwrap();
        for meta in [&old, &lone] {
            let path = manifest(&root, meta);
            let bytes = fs::read(&path).unwrap();
            fs::write(&path, &bytes[..bytes.len() - 2]).unwrap();
        }
        let run = |cmd, tracker: &mut AutoRetentionTracker| {
            handle_cmd(&root, cmd, &mut Some(v.clone()), tracker, &mut None, |_, _| panic!("not a restore"))
        };
        let mut tracker = AutoRetentionTracker::new_at(Instant::now());
        // The new backup succeeds although cleanup has to wait.
        let reply = run(BackupWorkerCmd::CaptureWorkbook {
            doc_uid: 1, capture_id: 2, fingerprint: (3, None), book: Box::new(book(44.)),
            req: request(&DocKey::Untitled("mixed".into()), BackupTrigger::Manual, None),
            policy: Some(policy.clone()), manual: true, pre_slim: false,
        }, &mut tracker);
        let BackupWorkerResult::CapturedWorkbook { outcome, hold, .. } = reply else { panic!("bad reply") };
        assert!(outcome.is_ok() && hold.is_some(), "{outcome:?}");
        drop(hold);
        assert!(v.enforce_retention(&policy).is_err(), "unknown references still stop cleanup");

        let docs: std::collections::HashSet<_> =
            v.list_unreadable(None).unwrap().into_iter().map(|b| b.doc_id).collect();
        assert_eq!(docs, [old.doc_id.clone(), lone.doc_id.clone()].into());
        for meta in [&old, &lone] {
            let (items, _) = load_doc_snaps_with_legacy(&v, &meta.doc_id, None);
            let bad: Vec<_> = items.iter().filter(|i| i.corrupted).collect();
            assert_eq!(bad.len(), 1);
            assert_eq!((bad[0].snap_id.as_str(), bad[0].pinned), (meta.snap_id.as_str(), false));
            let reply = run(BackupWorkerCmd::DeleteSnapshot {
                doc_id: meta.doc_id.clone(), snap_id: meta.snap_id.clone(),
            }, &mut tracker);
            assert!(matches!(reply, BackupWorkerResult::Deleted { result: Ok(()), .. }));
        }
        assert!(v.list_unreadable(None).unwrap().is_empty());
        v.enforce_retention(&policy).unwrap();
        let left = v.list_snapshots(&old.doc_id).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(restored(&v, &left[0].doc_id, &left[0].snap_id).sheets[0].value(0, 0), Value::Number(44.));
    }

    #[cfg(windows)]
    #[test]
    fn busy_favourite_761_is_neither_listed_as_damaged_nor_deleted() {
        use std::os::windows::fs::OpenOptionsExt;
        let env = TestEnv::new("m3-761-busy-pin");
        let root = env.path("vault");
        let v = Vault::open(root.clone()).unwrap();
        let meta = v.capture_workbook(
            &book(55.), request(&DocKey::Untitled("busy".into()), BackupTrigger::Manual, None),
        ).unwrap().meta().clone();
        v.set_pinned(&meta.doc_id, &meta.snap_id, true).unwrap();
        // Deletion is allowed by this handle, reading is not.
        let busy = fs::OpenOptions::new().read(true).share_mode(4).open(manifest(&root, &meta)).unwrap();
        assert!(v.list_unreadable(None).unwrap().is_empty());
        assert!(v.delete_snapshot(&meta.doc_id, &meta.snap_id).is_err());
        drop(busy);
        assert_eq!(restored(&v, &meta.doc_id, &meta.snap_id).sheets[0].value(0, 0), Value::Number(55.));
    }

    #[test]
    fn maintenance_761_invalid_or_mismatched_manifest_must_not_authorize_even_a_one_byte_sweep() {
        let env = TestEnv::new("m3-761-stale");
        let root = env.path("vault");
        let v = Vault::open(root.clone()).unwrap();
        let capture = |n| {
            v.capture_workbook(
                &book(n),
                request(&DocKey::Untitled("sum".into()), BackupTrigger::Manual, None),
            )
            .unwrap()
            .meta()
            .clone()
        };
        let a = capture(111.);
        let b = capture(222.);
        let pa = manifest(&root, &a);
        let pb = manifest(&root, &b);
        let backup = fs::read(&pa).unwrap();
        let unrelated = fs::read(&pb).unwrap();
        let policy = RetentionPolicy {
            max_versions_per_doc: 1,
            max_age_days: 0,
            max_total_bytes: 1,
        };
        let mut newer: SnapshotManifest = serde_json::from_slice(&backup).unwrap();
        newer.version += 1;
        let tmp = pa.with_file_name(".snap.tmp-m3-761");
        fs::write(&tmp, b"untouched until enumeration finishes").unwrap();
        let catalog = root.join("catalog.json");
        let original_catalog = fs::read(&catalog).unwrap();
        for bytes in [
            b"{".to_vec(),
            unrelated.clone(),
            serde_json::to_vec(&newer).unwrap(),
        ] {
            fs::write(&pa, &bytes).unwrap();
            assert!(v.gc().is_err());
            assert!(v.verify_all_dedup().is_err());
            assert!(v.enforce_retention(&policy).is_err());
            assert_eq!(fs::read(&catalog).unwrap(), original_catalog);
            assert_eq!(fs::read(&tmp).unwrap(), b"untouched until enumeration finishes");
            assert_eq!(fs::read(&pa).unwrap(), bytes);
            assert_eq!(fs::read(&pb).unwrap(), unrelated);
            fs::write(&pa, &backup).unwrap();
            for (snap, n) in [(&a, 111.), (&b, 222.)] {
                assert_eq!(
                    restored(&v, &snap.doc_id, &snap.snap_id).sheet(0).value(0, 0),
                    Value::Number(n)
                );
            }
        }
        assert_eq!(v.verify_all_dedup().unwrap().checked_snapshots, 2);
        assert!(!tmp.exists());
    }

    #[test]
    fn unreadable_759_765_manual_candidate_cannot_retire_the_only_readable_copy() {
        let env = TestEnv::new("m3-759-765-before-sweep");
        for pre_slim in [true, false] {
            let root = env.path(&format!("store-{pre_slim}"));
            let vault = Vault::open(root.clone()).unwrap();
            let key = DocKey::Untitled("totals".into());
            let (old, current) = (book(11.), book(22.));
            let checkpoint = |w: &Workbook| {
                vault
                    .capture_workbook(w, request(&key, BackupTrigger::Manual, None))
                    .unwrap()
                    .meta()
                    .clone()
            };
            let a = checkpoint(&old);
            let b = checkpoint(&current);
            let b_raw = fs::read(manifest(&root, &b)).unwrap();
            let m: SnapshotManifest = serde_json::from_slice(&b_raw).unwrap();
            let SnapshotPayload::OoxmlParts { entries } = m.payload else {
                panic!("expected OOXML parts")
            };
            let sheet = entries
                .iter()
                .find(|e| e.name == "xl/worksheets/sheet1.xml")
                .unwrap();
            let id = &sheet.chunks[0];
            assert!(id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit()));
            let path = root.join("objects").join(&id[..2]).join(format!("{id}.chk"));
            assert!(
                path.canonicalize()
                    .unwrap()
                    .starts_with(root.canonicalize().unwrap())
            );
            fs::write(path, []).unwrap();
            assert!(vault.materialize_to_temp(&b.doc_id, &b.snap_id).is_err());
            let before = || {
                assert_eq!(
                    restored(&vault, &a.doc_id, &a.snap_id).sheet(0).value(0, 0),
                    Value::Number(11.)
                )
            };
            before();
            let trigger = if pre_slim {
                BackupTrigger::PreRestore
            } else {
                BackupTrigger::Manual
            };
            let cmd = BackupWorkerCmd::CaptureWorkbook {
                doc_uid: 1,
                capture_id: 3,
                fingerprint: (11, None),
                book: Box::new(current),
                req: request(&key, trigger, None),
                manual: true,
                pre_slim,
                policy: Some(RetentionPolicy {
                    max_versions_per_doc: 1,
                    max_age_days: 0,
                    max_total_bytes: 0,
                }),
            };
            let answer = handle_cmd(
                &root,
                cmd,
                &mut Some(vault.clone()),
                &mut AutoRetentionTracker::new_at(Instant::now()),
                &mut None,
                |_, _| panic!("not a restore"),
            );
            before();
            assert!(matches!(
                answer,
                BackupWorkerResult::CapturedWorkbook { outcome: Err(_), .. }
            ));
        }
    }

    #[test]
    fn in_memory_759_protection_lives_until_the_receipt_is_released() {
        let env = TestEnv::new("m3-759-in-memory");
        let root = env.path("store");
        let vault = Vault::open(root.clone()).unwrap();
        let (key, doc) = super::super::doc_key_and_id(42, None);
        let old = vault
            .capture_workbook(&book(11.), request(&key, BackupTrigger::Manual, None))
            .unwrap();
        let cmd = BackupWorkerCmd::RestoreToCurrentDoc {
            version: RestoreVersion {
                doc_uid: 1,
                wb_epoch: 2,
                doc_gen: 3,
            },
            draft_id: 42,
            save_target: None,
            current_title: "Draft".into(),
            current_book: Box::new(book(22.)),
            target_doc_id: doc.clone(),
            target_snap_id: old.meta().snap_id.clone(),
            password: None,
        };
        let result = handle_cmd(
            &root,
            cmd,
            &mut Some(vault.clone()),
            &mut AutoRetentionTracker::new_at(Instant::now()),
            &mut None,
            |_, _| panic!("no path to replace"),
        );
        let BackupWorkerResult::RestoreToCurrentReady {
            result:
                Ok(RestorePayload::ReplaceInMemory {
                    book,
                    pre_restore_snap_id: pre,
                    hold,
                }),
            ..
        } = result
        else {
            panic!("expected in-memory restore")
        };
        assert_eq!(book.sheet(0).value(0, 0), Value::Number(11.));
        assert_eq!(
            restored(&vault, &doc, &pre).sheet(0).value(0, 0),
            Value::Number(22.)
        );
        assert!(vault.delete_snapshot(&doc, &pre).is_err());
        drop(hold);
        vault.delete_snapshot(&doc, &pre).unwrap();
        assert_eq!(
            restored(&vault, &doc, &old.meta().snap_id).sheet(0).value(0, 0),
            Value::Number(11.)
        );
    }
    #[test]
    fn protection_759_765_holds_only_the_named_manifest_until_the_receipt_is_released() {
        let env = TestEnv::new("m3-759-765-hold");
        let root = env.path("vault");
        let v = Vault::open(root.clone()).unwrap();
        let captured = |n| {
            v.capture_workbook(
                &book(n),
                request(&DocKey::Untitled("draft".into()), BackupTrigger::Manual, None),
            )
            .unwrap()
            .meta()
            .clone()
        };
        let other = captured(11.);
        let guarded = captured(22.);
        let mut changed = guarded.clone();
        changed.file_sha256.push('0');
        assert!(v.hold_verified_snapshot(&changed).is_err());
        let hold = v.hold_verified_snapshot(&guarded).unwrap();
        assert!(v.delete_snapshot(&guarded.doc_id, &guarded.snap_id).is_err());
        v.delete_snapshot(&other.doc_id, &other.snap_id).unwrap();
        let policy = RetentionPolicy {
            max_versions_per_doc: 0,
            max_age_days: 0,
            max_total_bytes: 1,
        };
        v.enforce_retention(&policy).unwrap();
        assert!(
            !v.get_snapshot_meta(&guarded.doc_id, &guarded.snap_id)
                .unwrap()
                .pinned
        );
        assert_eq!(
            restored(&v, &guarded.doc_id, &guarded.snap_id)
                .sheet(0)
                .value(0, 0),
            Value::Number(22.)
        );
        drop(hold);
        v.enforce_retention(&policy).unwrap();
        assert!(v.get_snapshot_meta(&guarded.doc_id, &guarded.snap_id).is_err());
    }
}

#[cfg(test)]
mod m5p2c_o_unicode_backup;
