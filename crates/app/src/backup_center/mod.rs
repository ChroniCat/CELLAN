//! CELLAN 本地备份中心（Local Incremental Backup Center）运行时控制器。
//!
//! 职责：
//! - 封装独立后台工作线程与备份目录缓存状态（零顶层应用结构体字段堆叠，零 `SheetApp` 反向耦合）；
//! - 协调定时增量备份调度（覆盖活动与后台挂起标签页，含已保存与未命名工作簿，带指纹去重与交互让路防抖）；
//! - 协调手动备份、保存后入库、未命名转保存谱系迁移（`rekey_untitled`）、恢复前强制保护快照与异常退出草稿统一管理；
//! - 向纯视图层 [`ui::show_backup_center`] 提供只读 [`BackupCenterView`]，并把宿主级副作用以 [`BackupHostEffect`] 返回给调用方执行。

pub mod types;
pub mod ui;
pub(crate) mod worker;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui;
use sheetcore::Workbook;
use sheetcore::backup::timeline;
use sheetcore::backup::vault::{
    BackupTrigger, CaptureWorkbookRequest, DocKey, LocalPackageSource, RetentionPolicy,
    saved_doc_id_for_path, doc_id_for_untitled, saved_doc_path, workbook_fingerprint,
};
#[cfg(test)]
use sheetcore::backup::vault::doc_id_for_path;

use crate::recovery::RecoveryEntry;
use crate::ui_prefs::UiPrefs;

use types::{
    BackupCenterAction, BackupCenterTab, BackupCenterUiState, BackupCenterView, BackupDocItem,
    BackupSettingsView, BackupSnapshotItem, CrashDraftItem, PreviewGridData, VaultUsageView,
};
use worker::{
    BackupWorker, BackupWorkerCmd, BackupWorkerResult, LoadSnapError, RestorePayload,
    format_unix_ms_hhmm, format_unix_secs_local, map_usage_view,
};

/// 本地增量备份库根目录（`%LOCALAPPDATA%\CELLAN\backups`）。
/// 测试环境下强制校验 `TestEnv` 隔离目录，严禁污染本机真实数据目录。
pub fn storage_root() -> Option<PathBuf> {
    let profile = crate::debug_flags::app_dir();
    #[cfg(test)]
    if !profile.starts_with(crate::test_env::run_root()) {
        return None;
    }
    Some(profile.join("backups"))
}

/// 文档 UID 只在本次运行中唯一。不同实例不能用同一 UID 认领对方的未命名历史。
fn new_draft_namespace() -> u128 {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_ok() {
        return u128::from_le_bytes(bytes);
    }
    // 随机源暂时不可用时保留实例隔离。标识仅用于归类历史。
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_nanos();
    (now << 64) | (u128::from(std::process::id()) << 32) | u128::from(seq)
}

fn draft_key(id: u128) -> String {
    format!("draft-{id:032x}")
}

fn doc_key_and_id(draft_id: u128, path: Option<&Path>) -> (DocKey, String) {
    match path {
        Some(p) => {
            let key = DocKey::Path(saved_doc_path(p));
            let id = key.doc_id();
            (key, id)
        }
        None => {
            let key_s = draft_key(draft_id);
            let id = doc_id_for_untitled(&key_s);
            (DocKey::Untitled(key_s), id)
        }
    }
}

/// 从 `UiPrefs` 构造 `RetentionPolicy`。
pub(crate) fn retention_policy_from_prefs(prefs: &UiPrefs) -> RetentionPolicy {
    RetentionPolicy {
        max_versions_per_doc: prefs.backup_max_versions.clamp(5, 500) as usize,
        max_age_days: prefs.backup_retain_days.min(3650),
        max_total_bytes: u64::from(prefs.backup_max_mb.clamp(128, 10_240)) * 1024 * 1024,
    }
}

/// 从 `UiPrefs` 构造设置页只读视图。
pub(crate) fn settings_view_from_prefs(prefs: &UiPrefs) -> BackupSettingsView {
    BackupSettingsView {
        enabled: prefs.backup_enabled,
        interval_secs: u64::from(prefs.backup_interval_secs.clamp(60, 3600)),
        on_save: prefs.backup_on_save,
        max_mb: prefs.backup_max_mb.clamp(128, 10_240),
        max_versions_per_doc: prefs.backup_max_versions.clamp(5, 500) as usize,
        retain_days: prefs.backup_retain_days.min(3650),
        autorecover_enabled: prefs.autorecover,
        autorecover_secs: u64::from(prefs.autorecover_secs.clamp(10, 600)),
    }
}

/// 将用户修改的设置回写至 `UiPrefs`。
pub(crate) fn apply_settings_to_prefs(prefs: &mut UiPrefs, view: &BackupSettingsView) {
    prefs.backup_enabled = view.enabled;
    prefs.backup_interval_secs = (view.interval_secs as u32).clamp(60, 3600);
    prefs.backup_on_save = view.on_save;
    prefs.backup_max_mb = view.max_mb.clamp(128, 10_240);
    prefs.backup_max_versions = (view.max_versions_per_doc as u32).clamp(5, 500);
    prefs.backup_retain_days = view.retain_days.min(3650);
    prefs.autorecover = view.autorecover_enabled;
    prefs.autorecover_secs = (view.autorecover_secs as u32).clamp(10, 600);
}

/// 定时增量备份的只读标签页输入描述（不持有可变应用或工作簿引用）。
pub(crate) struct TimedBackupCandidate<'a> {
    pub(crate) doc_uid: u64,
    pub(crate) title: String,
    pub(crate) wb: &'a Workbook,
    pub(crate) opening_or_saving: bool,
}

/// 恢复只对确认时的这一版工作簿有效。相同路径重开、原地替换和普通编辑都能使确认失效。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RestoreVersion {
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) doc_gen: u64,
}

pub(crate) fn restore_changed() -> &'static str {
    crate::i18n::pick(
        "工作簿已切换、修改或正在处理其他操作，已取消恢复。可在备份中心重新选择快照或在新标签打开副本。",
        "Restore canceled because the workbook changed or is busy. Select the snapshot again in Backup Center or open a copy in a new tab.",
    )
}

/// 渲染帧传给 `BackupCenterState` 的当前活动文档窄只读信息。
pub(crate) struct ActiveDocContext<'a> {
    pub(crate) has_active_doc: bool,
    pub(crate) version: RestoreVersion,
    pub(crate) title: String,
    pub(crate) path: Option<PathBuf>,
    pub(crate) is_collab: bool,
    pub(crate) is_busy: bool,
    pub(crate) is_signed: bool,
    pub(crate) requires_modify_password: bool,
    pub(crate) is_encrypted: bool,
    pub(crate) lacks_local_open_password: bool,
    pub(crate) crash_orphans: &'a [RecoveryEntry],
    pub(crate) prefs: &'a UiPrefs,
}

/// 清空动作从界面传到宿主期间，列表可能已被另一条动作改变。
pub(crate) fn same_crash_drafts(approved: &[CrashDraftItem], entries: &[RecoveryEntry]) -> bool {
    !approved.is_empty() && approved.len() == entries.len()
        && approved.iter().zip(entries).all(|(a, b)| {
            a.token == b.token && a.backup_draft_id == b.backup_draft_id && a.ext == b.ext
                && a.saved_unix_secs == b.saved_unix_secs && a.original_path == b.original_path
                && a.title == b.title
        })
}

/// 运行时轮询或动作处理后需要宿主执行的显式副作用（严禁在 `backup_center` 内直接修改宿主状态）。
pub(crate) enum BackupHostEffect {
    RefreshCrashDrafts,
    StatusMessage(String),
    SavePrefs(BackupSettingsView),
    OpenNewTab {
        title: String,
        status_msg: String,
        restored_from: Option<(RestoreVersion, PathBuf)>,
        #[allow(dead_code)]
        snap_id: String,
        book: Box<Workbook>,
    },
    CheckRestoreWrite {
        version: RestoreVersion,
        path: PathBuf,
        approve: std::sync::mpsc::Sender<()>,
    },
    RestoreReloadOnDisk {
        version: RestoreVersion,
        path: PathBuf,
        #[allow(dead_code)]
        pre_restore_snap_id: String,
        password: Option<String>,
    },
    RestoreReplaceInMemory {
        version: RestoreVersion,
        book: Box<Workbook>,
        hold: sheetcore::backup::vault::SnapshotHold,
        #[allow(dead_code)]
        pre_restore_snap_id: String,
    },
    RecoverCrashDraft {
        token: String,
        password: Option<String>,
    },
    DeleteCrashDraft {
        token: String,
    },
    ClearAllCrashDrafts(Vec<CrashDraftItem>),
    RequestManualBackup {
        note: String,
    },
    RequestRestoreCurrent {
        doc_id: String,
        snap_id: String,
        password: Option<String>,
    },
    RequestExportSnapshot {
        doc_id: String,
        snap_id: String,
        is_legacy_clv: bool,
        suggested_name: String,
    },
    RequestExportCrashDraft {
        token: String,
        suggested_name: String,
    },
    OpenBackupFolder(PathBuf),
}

/// 工作簿瘦身前自动备份完成后的只读凭证（供瘦身对话框展示备份名称并允许提交瘦身事务）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreSlimBackupReceipt {
    pub(crate) snap_id: String,
    pub(crate) title: String,
    pub(crate) created_hhmm: String,
    pub(crate) display_name: String,
}

/// Lifetime ends on commit, dismissal, or failed preparation. Only the display
/// receipt survives in the completion report.
#[derive(Debug)]
pub(crate) struct PreSlimPermit {
    pub(crate) receipt: PreSlimBackupReceipt,
    _hold: sheetcore::backup::vault::SnapshotHold,
}

struct BackupBadge {
    doc_id: String,
    path: Option<PathBuf>,
    hhmm: Option<String>,
}

/// 本地备份中心运行时状态（托管在 `AppRuntimeState` 内，零顶层 `SheetApp` 字段）。
pub(crate) struct BackupCenterState {
    pub(crate) open: bool,
    pub(crate) ui_state: BackupCenterUiState,
    draft_namespace: u128,
    // 只有从旧进程恢复的文档更换过 UID。
    recovered_drafts: HashMap<u64, u128>,
    worker: Option<BackupWorker>,
    worker_root: Option<PathBuf>,
    pending_jobs: usize,
    last_timed_tick: Instant,
    /// 各文档上次已成功入库的工作簿指纹（空闲跳过避免无效写入）。
    last_captured_fp: HashMap<u64, (u64, Option<u64>)>,
    // Current live document revision, never updated from an asynchronous receipt.
    edit_revisions: HashMap<u64, u64>,
    /// 各文档最近一次保存后快照（PostSave）的派发/完成时间（按 `doc_id` 节流连续自动保存备份）。
    last_post_save_at: HashMap<String, Instant>,
    /// 正在后台写入增量快照的文档集合（防止并发重复排队）。
    inflight_capture_uids: HashSet<u64>,
    /// 单调递增的 `CaptureWorkbook` 作业编号（精确配对并发/取消中的瘦身前备份）。
    next_capture_id: u64,
    /// 在途的 `capture_id -> doc_uid` 映射（支持同文档多笔并发备份时准确维护 `inflight_capture_uids`）。
    inflight_captures: HashMap<u64, u64>,
    /// 各文档最近一次定时备份调度时间（用于多标签错峰轮询/最久未备份优先，避免饥饿）。
    last_timed_attempt_at: HashMap<u64, Instant>,
    /// 当前是否处于多标签/大表错峰波次中（波次内每帧严格只派发 1 本，直至本波全部完成）。
    stagger_wave_active: bool,
    /// 最近一次备份成功的时间标签（`HH:MM`，用于状态栏徽章）。
    badges: HashMap<u64, BackupBadge>,
    pub(crate) last_backup_error: Option<String>,
    /// 缓存的备份库文档与快照列表。
    docs: Vec<BackupDocItem>,
    current_doc_id_cached: Option<String>,
    catalog_generation: u64,
    selection_generation: u64,
    catalog_started_at_selection: u64,
    displayed_version: Option<RestoreVersion>,
    restoring: bool,
    current_doc_snapshots: Vec<BackupSnapshotItem>,
    verified_bad: HashMap<String, HashSet<String>>,
    current_legacy_map: HashMap<String, (PathBuf, timeline::Version)>,
    selected_doc_snapshots: Vec<BackupSnapshotItem>,
    selected_legacy_map: HashMap<String, (PathBuf, timeline::Version)>,
    preview: Option<PreviewGridData>,
    usage: VaultUsageView,
    /// 已收藏快照的实际去重物理占用字节数（用于随配额调整实时重算 `pinned_exceeds_quota`）。
    pinned_stored_bytes: Option<u64>,
    status_message: Option<(String, bool)>,
    needs_refresh: bool,
    /// 仅限定于当前已解锁快照 `(doc_id, snap_id, password)` 的临时解密凭证（切换快照/文档或关窗即清）。
    unlocked_password: Option<(String, String, String)>,
    /// 正在请求预览时携带的待验证密码 `(doc_id, snap_id, password)`。
    pending_preview_password: Option<(String, String, String)>,
    /// 最近一次异常退出草稿恢复是否由「本地备份中心」触发（便于密码错误时回到备份中心而非旧侧栏）。
    pending_crash_restore: bool,
    /// 供异步任务在主循环未传 `ctx` 时仍可唤醒 UI 线程的缓存上下文。
    last_wake_ctx: Option<egui::Context>,
    /// 正在等待工作簿瘦身前自动备份完成的文档及其唯一 `capture_id`（`doc_uid -> capture_id`）。
    pending_pre_slim: HashMap<u64, u64>,
    /// 已完成的工作簿瘦身前自动备份结果（按 `doc_uid` 隔离）。
    pre_slim_outcomes: HashMap<u64, Result<PreSlimPermit, String>>,
}

impl Default for BackupCenterState {
    fn default() -> Self {
        Self {
            open: false,
            ui_state: BackupCenterUiState::default(),
            draft_namespace: new_draft_namespace(),
            recovered_drafts: HashMap::new(),
            worker: None,
            worker_root: None,
            pending_jobs: 0,
            last_timed_tick: Instant::now(),
            last_captured_fp: HashMap::new(),
            edit_revisions: HashMap::new(),
            last_post_save_at: HashMap::new(),
            inflight_capture_uids: HashSet::new(),
            next_capture_id: 1,
            inflight_captures: HashMap::new(),
            last_timed_attempt_at: HashMap::new(),
            stagger_wave_active: false,
            badges: HashMap::new(),
            last_backup_error: None,
            docs: Vec::new(),
            current_doc_id_cached: None,
            catalog_generation: 0,
            selection_generation: 0,
            catalog_started_at_selection: 0,
            displayed_version: None,
            restoring: false,
            current_doc_snapshots: Vec::new(),
            verified_bad: HashMap::new(),
            current_legacy_map: HashMap::new(),
            selected_doc_snapshots: Vec::new(),
            selected_legacy_map: HashMap::new(),
            preview: None,
            usage: VaultUsageView::default(),
            pinned_stored_bytes: None,
            status_message: None,
            needs_refresh: false,
            unlocked_password: None,
            pending_preview_password: None,
            pending_crash_restore: false,
            last_wake_ctx: None,
            pending_pre_slim: HashMap::new(),
            pre_slim_outcomes: HashMap::new(),
        }
    }
}

impl BackupCenterState {
    pub(crate) fn draft_id(&self, uid: u64) -> u128 {
        self.recovered_drafts.get(&uid).copied().unwrap_or(self.draft_namespace ^ u128::from(uid))
    }

    pub(crate) fn adopt_draft_id(&mut self, uid: u64, id: u128) {
        self.recovered_drafts.insert(uid, id);
    }

    pub(crate) fn forget_draft_id(&mut self, uid: u64) {
        self.recovered_drafts.remove(&uid);
        self.edit_revisions.remove(&uid);
        self.badges.remove(&uid);
        self.last_captured_fp.remove(&uid);
        self.last_timed_attempt_at.remove(&uid);
        self.pending_pre_slim.remove(&uid);
        self.pre_slim_outcomes.remove(&uid);
    }

    fn prune_expired_post_save_cooldowns(&mut self, prefs: &UiPrefs) {
        const MAX_POST_SAVE_COOLDOWN_ENTRIES: usize = 256;
        if self.last_post_save_at.is_empty() {
            return;
        }
        let cooldown = self.autosave_post_save_cooldown(prefs);
        if cooldown.is_zero() {
            self.last_post_save_at.clear();
            return;
        }
        self.last_post_save_at
            .retain(|_, ts| ts.elapsed() < cooldown);
        if self.last_post_save_at.len() > MAX_POST_SAVE_COOLDOWN_ENTRIES {
            let mut entries: Vec<(String, Instant)> = self
                .last_post_save_at
                .iter()
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            entries.sort_by(|a, b| b.1.cmp(&a.1));
            entries.truncate(MAX_POST_SAVE_COOLDOWN_ENTRIES);
            self.last_post_save_at = entries.into_iter().collect();
        }
    }

    pub(crate) fn note_edit_revision(&mut self, doc_uid: u64, doc_gen: u64) {
        self.edit_revisions.insert(doc_uid, doc_gen);
    }

    fn capture_fingerprint(&self, doc_uid: u64, wb: &Workbook) -> (u64, Option<u64>) {
        // A clean save receipt has the public fingerprint and no unsaved
        // generation. Keep the two components distinct across the worker.
        let revision = if wb.dirty { self.edit_revisions.get(&doc_uid).copied() } else { None };
        (workbook_fingerprint(wb), revision)
    }

    fn track_badge(&mut self, uid: u64, doc_id: &str, path: Option<&Path>) {
        if !self.badges.get(&uid).is_some_and(|b| b.doc_id == doc_id && b.path.as_deref() == path) {
            self.badges.insert(uid, BackupBadge {
                doc_id: doc_id.to_owned(),
                path: path.map(Path::to_owned),
                hhmm: None,
            });
        }
    }

    fn record_badge(&mut self, uid: u64, doc_id: &str, hhmm: &str) {
        if let Some(badge) = self.badges.get_mut(&uid).filter(|b| b.doc_id == doc_id) {
            if !hhmm.is_empty() {
                badge.hhmm = Some(hhmm.to_owned());
            }
        }
    }

    pub(crate) fn last_backup_hhmm(&self, uid: u64, path: Option<&Path>) -> Option<&str> {
        self.badges.get(&uid).filter(|b| b.path.as_deref() == path)?.hhmm.as_deref()
    }

    pub(crate) fn doc_key_and_id(&self, uid: u64, path: Option<&Path>) -> (DocKey, String) {
        doc_key_and_id(self.draft_id(uid), path)
    }

    #[inline]
    pub(crate) fn is_busy(&self) -> bool {
        self.pending_jobs > 0 || !self.inflight_capture_uids.is_empty()
    }

    /// 打开本地备份中心窗口，并按需切换到指定标签页与刷新目录。
    pub(crate) fn open_window(
        &mut self,
        tab: Option<BackupCenterTab>,
        has_active_doc: bool,
        crash_orphan_count: usize,
    ) {
        self.open = true;
        self.ui_state.clear_confirmations();
        self.status_message = None;
        if let Some(t) = tab {
            self.ui_state.active_tab = t;
        } else if crash_orphan_count > 0 && !has_active_doc {
            self.ui_state.active_tab = BackupCenterTab::CrashRecovery;
        } else if !has_active_doc {
            self.ui_state.active_tab = BackupCenterTab::AllBackups;
        } else {
            self.ui_state.active_tab = BackupCenterTab::CurrentDoc;
        }
        self.needs_refresh = true;
    }

    /// 从主页按原始路径找备份时，切走旧文档的快照、预览和临时解锁状态。
    pub(crate) fn search_recent_file(&mut self, path: &Path) {
        self.ui_state.doc_filter = types::BackupDocFilter::All;
        self.ui_state.search_query = crate::recent::display_path(path);
        self.selection_generation = self.selection_generation.wrapping_add(1);
        self.ui_state.selected_doc_id = Some(saved_doc_id_for_path(path));
        self.ui_state.recent_search_doc = self.ui_state.selected_doc_id.clone();
        self.ui_state.selected_snap_key = None;
        self.ui_state.reset_transient();
        self.selected_doc_snapshots.clear();
        self.selected_legacy_map.clear();
        self.preview = None;
        self.clear_unlocked_passwords();
        self.mark_needs_refresh();
    }

    pub(crate) fn close_window(&mut self) {
        self.open = false;
        self.catalog_generation = self.catalog_generation.wrapping_add(1);
        if self.ui_state.recent_search_doc.take().is_some() {
            self.ui_state.search_query.clear();
        }
        self.ui_state.reset_transient();
        self.clear_unlocked_passwords();
    }

    pub(crate) fn clear_unlocked_passwords(&mut self) {
        self.unlocked_password = None;
        self.pending_preview_password = None;
    }

    pub(crate) fn cached_password_for(&self, doc_id: &str, snap_id: &str) -> Option<String> {
        self.unlocked_password
            .as_ref()
            .filter(|(d, s, _)| d == doc_id && s == snap_id)
            .map(|(_, _, pw)| pw.clone())
    }

    pub(crate) fn set_pending_crash_restore(&mut self, active: bool) {
        self.pending_crash_restore = active;
    }

    pub(crate) fn take_pending_crash_restore(&mut self) -> bool {
        std::mem::take(&mut self.pending_crash_restore)
    }

    /// 加密异常恢复草稿需要密码或密码错误时，重新打开备份中心「异常恢复」页并定位至内联密码框。
    pub(crate) fn reopen_crash_password_prompt(&mut self, token: String, reason: String) {
        self.open = true;
        self.ui_state.active_tab = BackupCenterTab::CrashRecovery;
        self.ui_state.crash_password_token = Some(token);
        self.ui_state.crash_password.clear();
        let msg = if reason.is_empty() {
            crate::i18n::pick("此异常恢复草稿受密码保护，请输入打开密码", "Enter the workbook password to recover this draft.").to_string()
        } else {
            reason
        };
        self.set_feedback(msg, true);
    }

    pub(crate) fn reopen_crash_error(&mut self, msg: String) {
        self.open = true;
        self.ui_state.active_tab = BackupCenterTab::CrashRecovery;
        self.set_feedback(msg, true);
    }

    pub(crate) fn set_feedback(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_message = Some((msg.into(), is_error));
    }

    /// 如果缓存目录中已知目标快照与当前磁盘文件扩展名相同且为未加密明文，返回 `true`（用于 UI 侧快速拦截降级覆盖）。
    pub(crate) fn snapshot_is_known_unencrypted_same_ext(
        &self,
        doc_id: &str,
        snap_id: &str,
        dest: &Path,
    ) -> bool {
        let Some(dest_ext) = dest.extension().and_then(|s| s.to_str()) else {
            return false;
        };
        self.current_doc_snapshots
            .iter()
            .chain(self.selected_doc_snapshots.iter())
            .find(|s| s.doc_id == doc_id && s.snap_id == snap_id)
            .is_some_and(|s| {
                !s.is_encrypted && !s.ext.is_empty() && s.ext.eq_ignore_ascii_case(dest_ext)
            })
    }

    pub(crate) fn mark_needs_refresh(&mut self) {
        self.needs_refresh = true;
    }

    #[cfg(test)]
    pub(crate) fn last_feedback_for_test(&self) -> Option<(&str, bool)> {
        self.status_message
            .as_ref()
            .map(|(msg, is_err)| (msg.as_str(), *is_err))
    }

    #[cfg(test)]
    pub(crate) fn seed_current_doc_snapshots_for_test(
        &mut self,
        snaps: Vec<BackupSnapshotItem>,
    ) {
        self.current_doc_snapshots = snaps;
    }

    /// 供测试加速定时增量触发窗口。
    #[cfg(test)]
    pub(crate) fn rewind_timed_tick_for_test(&mut self, ago: Duration) {
        self.last_timed_tick = Instant::now() - ago;
    }

    #[cfg(test)]
    pub(crate) fn pending_job_count_for_test(&self) -> usize {
        self.pending_jobs
    }

    #[cfg(test)]
    pub(crate) fn set_worker_paused_for_test(&mut self, ctx: Option<&egui::Context>, paused: bool) {
        if let Some(worker) = self.ensure_worker(ctx) {
            worker.set_paused_for_test(paused);
        }
    }

    #[cfg(test)]
    pub(crate) fn rewind_post_save_cooldown_for_test(&mut self, doc_id: &str, ago: Duration) {
        if let Some(t) = Instant::now().checked_sub(ago) {
            self.last_post_save_at.insert(doc_id.to_owned(), t);
        }
    }

    #[cfg(test)]
    pub(crate) fn last_captured_fp_for_test(&self, doc_uid: u64) -> Option<u64> {
        self.last_captured_fp.get(&doc_uid).map(|(fp, _)| *fp)
    }

    fn autosave_post_save_cooldown(&self, prefs: &UiPrefs) -> Duration {
        Duration::from_secs(u64::from(prefs.backup_interval_secs.clamp(60, 3600)))
    }

    /// 确保后台线程已按当前 `storage_root()` 启动（切换测试目录时自动重建，并始终绑定 `egui::Context` 唤醒句柄）。
    fn ensure_worker(&mut self, ctx: Option<&egui::Context>) -> Option<&BackupWorker> {
        if let Some(c) = ctx {
            self.last_wake_ctx = Some(c.clone());
        }
        let root = storage_root()?;
        if self.worker_root.as_deref() != Some(root.as_path()) {
            let wake = ctx.cloned().or_else(|| self.last_wake_ctx.clone());
            self.worker = Some(BackupWorker::spawn(root.clone(), wake));
            self.worker_root = Some(root);
        } else if let (Some(worker), Some(c)) = (self.worker.as_ref(), ctx.or(self.last_wake_ctx.as_ref())) {
            worker.bind_wake(c);
        }
        self.worker.as_ref()
    }

    fn dispatch(&mut self, ctx: Option<&egui::Context>, cmd: BackupWorkerCmd) -> bool {
        let Some(worker) = self.ensure_worker(ctx) else {
            return false;
        };
        if worker.send(cmd) {
            self.pending_jobs = self.pending_jobs.saturating_add(1);
            true
        } else {
            self.worker = None;
            self.worker_root = None;
            self.set_feedback(crate::i18n::pick("本地备份后台线程已断开，请重试", "The backup worker stopped. Try again."), true);
            false
        }
    }

    fn clear_current_snapshots(&mut self) {
        self.current_doc_snapshots.clear();
        self.current_legacy_map.clear();
        self.ui_state.selected_snap_key = None;
        self.ui_state.preview_password.clear();
        self.ui_state.clear_confirmations();
        self.preview = None;
        self.clear_unlocked_passwords();
    }

    /// 触发一次完整的备份库目录与快照刷新。
    pub(crate) fn trigger_refresh(
        &mut self,
        ctx: Option<&egui::Context>,
        active_doc_id: Option<String>,
        active_path: Option<PathBuf>,
        prefs: &UiPrefs,
    ) {
        self.needs_refresh = false;
        if self.current_doc_id_cached != active_doc_id {
            self.clear_current_snapshots();
            self.current_doc_id_cached = active_doc_id.clone();
        }
        self.catalog_generation = self.catalog_generation.wrapping_add(1);
        self.catalog_started_at_selection = self.selection_generation;
        let selected_doc_id = self.ui_state.selected_doc_id.clone();
        let policy = retention_policy_from_prefs(prefs);
        self.dispatch(
            ctx,
            BackupWorkerCmd::RefreshCatalog {
                generation: self.catalog_generation,
                active_doc_id,
                active_path,
                selected_doc_id,
                policy,
            },
        );
    }

    fn alloc_capture_id(&mut self) -> u64 {
        let id = self.next_capture_id.max(1);
        self.next_capture_id = id.wrapping_add(1).max(1);
        id
    }

    fn track_inflight_capture(&mut self, capture_id: u64, doc_uid: u64) {
        self.inflight_captures.insert(capture_id, doc_uid);
        self.inflight_capture_uids.insert(doc_uid);
    }

    fn finish_inflight_capture(&mut self, capture_id: Option<u64>, doc_uid: u64) {
        if let Some(cid) = capture_id {
            self.inflight_captures.remove(&cid);
            if !self.inflight_captures.values().any(|&u| u == doc_uid) {
                self.inflight_capture_uids.remove(&doc_uid);
            }
        } else {
            self.inflight_captures.retain(|_, &mut u| u != doc_uid);
            self.inflight_capture_uids.remove(&doc_uid);
        }
    }

    /// 手动立即备份当前工作簿（即使内容与上次一致，也显式创建手动检查点，但内容块 100% 复用）。
    pub(crate) fn trigger_manual_backup(
        &mut self,
        ctx: Option<&egui::Context>,
        doc_uid: u64,
        title: String,
        wb: &Workbook,
        note: String,
        prefs: &UiPrefs,
    ) -> bool {
        if wb.lacks_local_open_password() {
            self.set_feedback(
                crate::i18n::pick("原协作工作簿设有打开密码，本机不持有原密码，无法创建未加密的本地备份；请先使用「另存为」为副本设置打开密码", "The original password for this shared workbook is unavailable. Use Save As to set an opening password on a copy before backing up."),
                true,
            );
            return false;
        }
        let (doc_key, doc_id) = self.doc_key_and_id(doc_uid, wb.path.as_deref());
        self.track_badge(doc_uid, &doc_id, wb.path.as_deref());
        let fp = self.capture_fingerprint(doc_uid, wb);
        let ext = wb
            .path
            .as_ref()
            .and_then(|p| p.extension())
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .filter(|e| matches!(e.as_str(), "xlsx" | "xlsm" | "xls"));
        let req = CaptureWorkbookRequest {
            doc_key,
            title,
            original_path: wb.path.clone(),
            ext,
            trigger: BackupTrigger::Manual,
            note,
        };
        let policy = Some(retention_policy_from_prefs(prefs));
        let capture_id = self.alloc_capture_id();
        self.track_inflight_capture(capture_id, doc_uid);
        let ok = self.dispatch(
            ctx,
            BackupWorkerCmd::CaptureWorkbook {
                doc_uid,
                capture_id,
                fingerprint: fp,
                book: Box::new(wb.clone()),
                req,
                policy,
                manual: true,
                pre_slim: false,
            },
        );
        if !ok {
            self.finish_inflight_capture(Some(capture_id), doc_uid);
        }
        ok
    }

    /// 触发工作簿瘦身前保护快照（串行复用 `BackupWorker` 并按唯一 `capture_id` 精确配对结果）。
    pub(crate) fn trigger_pre_slim_backup(
        &mut self,
        ctx: Option<&egui::Context>,
        doc_uid: u64,
        title: String,
        wb: &Workbook,
        prefs: &UiPrefs,
    ) -> bool {
        self.pre_slim_outcomes.remove(&doc_uid);
        if wb.lacks_local_open_password() {
            self.pre_slim_outcomes.insert(
                doc_uid,
                Err(
                    crate::i18n::pick("原协作工作簿设有打开密码，本机不持有原密码，无法创建未加密的瘦身前备份；请先使用「另存为」为副本设置打开密码", "The original password for this shared workbook is unavailable. Use Save As to set an opening password on a copy before optimizing.")
                        .into(),
                ),
            );
            return false;
        }
        let (doc_key, doc_id) = self.doc_key_and_id(doc_uid, wb.path.as_deref());
        self.track_badge(doc_uid, &doc_id, wb.path.as_deref());
        let fp = self.capture_fingerprint(doc_uid, wb);
        let ext = wb
            .path
            .as_ref()
            .and_then(|p| p.extension())
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .filter(|e| matches!(e.as_str(), "xlsx" | "xlsm" | "xls"));
        let req = CaptureWorkbookRequest {
            doc_key,
            title,
            original_path: wb.path.clone(),
            ext,
            trigger: BackupTrigger::PreRestore,
            note: "工作簿瘦身前自动备份".into(),
        };
        let policy = Some(retention_policy_from_prefs(prefs));
        let capture_id = self.alloc_capture_id();
        self.track_inflight_capture(capture_id, doc_uid);
        self.pending_pre_slim.insert(doc_uid, capture_id);
        let ok = self.dispatch(
            ctx,
            BackupWorkerCmd::CaptureWorkbook {
                doc_uid,
                capture_id,
                fingerprint: fp,
                book: Box::new(wb.clone()),
                req,
                policy,
                manual: true,
                pre_slim: true,
            },
        );
        if !ok {
            self.finish_inflight_capture(Some(capture_id), doc_uid);
            if self.pending_pre_slim.get(&doc_uid) == Some(&capture_id) {
                self.pending_pre_slim.remove(&doc_uid);
            }
            self.pre_slim_outcomes.insert(
                doc_uid,
                Err(crate::i18n::pick("无法启动本地备份中心（请检查本机存储目录权限）", "Cannot start Backup Center. Check permissions on the local backup folder.").into()),
            );
        }
        ok
    }

    /// 取出指定文档已完成的瘦身前自动备份结果（取后即清）。
    pub(crate) fn take_pre_slim_backup_outcome(
        &mut self,
        doc_uid: u64,
    ) -> Option<Result<PreSlimPermit, String>> {
        self.pre_slim_outcomes.remove(&doc_uid)
    }

    /// 取消或关闭瘦身对话框时清理等待状态。
    pub(crate) fn clear_pre_slim_backup(&mut self, doc_uid: u64) {
        self.pending_pre_slim.remove(&doc_uid);
        self.pre_slim_outcomes.remove(&doc_uid);
    }

    /// 文档保存成功回调（单测便捷入口，转发至 `on_doc_saved_with_options`）。
    #[cfg(test)]
    pub(crate) fn on_doc_saved(
        &mut self,
        ctx: Option<&egui::Context>,
        doc_uid: u64,
        old_path: Option<PathBuf>,
        new_path: PathBuf,
        prefs: &UiPrefs,
    ) {
        self.on_doc_saved_with_options(ctx, doc_uid, old_path, new_path, prefs, false, None, None);
    }

    /// 区分手动保存与自动保存的文档保存回调：
    /// - 手动保存（`is_autosave == false`）始终立即入库，并取代同文档队列中尚未执行的自动保存快照；
    /// - 自动保存（`is_autosave == true`）按 `doc_id` 合并排队并施加冷却节流（会话内首次自动保存立即可受保护），
    ///   且优先读取本机 `%TEMP%` 暂存副本避免经 SMB 重复回读大文件，并在完成后同步 `last_captured_fp`。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_doc_saved_with_options(
        &mut self,
        ctx: Option<&egui::Context>,
        doc_uid: u64,
        old_path: Option<PathBuf>,
        new_path: PathBuf,
        prefs: &UiPrefs,
        is_autosave: bool,
        local_source: Option<LocalPackageSource>,
        saved_fingerprint: Option<u64>,
    ) {
        if !prefs.backup_on_save && old_path.is_some() {
            if let Some(src) = local_source {
                crate::recalc_sched::dispose_large_value(src);
            }
            return;
        }
        self.prune_expired_post_save_cooldowns(prefs);
        let doc_id = saved_doc_id_for_path(&new_path);
        self.track_badge(doc_uid, &doc_id, Some(&new_path));
        let title = new_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "工作簿".into());
        let policy = retention_policy_from_prefs(prefs);

        if is_autosave && old_path.is_some() {
            let already_queued = self
                .worker
                .as_ref()
                .is_some_and(|w| w.has_coalesced_autosave(&doc_id));
            let cooldown = self.autosave_post_save_cooldown(prefs);
            if !already_queued
                && !cooldown.is_zero()
                && self
                    .last_post_save_at
                    .get(&doc_id)
                    .is_some_and(|t| t.elapsed() < cooldown)
            {
                if let Some(fp) = saved_fingerprint {
                    self.last_captured_fp.insert(doc_uid, (fp, None));
                }
                if let Some(src) = local_source {
                    crate::recalc_sched::dispose_large_value(src);
                }
                return;
            }
            let Some(worker) = self.ensure_worker(ctx) else {
                if let Some(src) = local_source {
                    crate::recalc_sched::dispose_large_value(src);
                }
                return;
            };
            let job = worker::AutosavePostSaveJob {
                doc_uid,
                doc_id: doc_id.clone(),
                new_path,
                title,
                capture_on_save: prefs.backup_on_save,
                local_source,
                saved_fingerprint,
                policy,
            };
            match worker.send_autosave_post_save(job) {
                worker::CoalesceEnqueue::Enqueued => {
                    self.pending_jobs = self.pending_jobs.saturating_add(1);
                    self.last_post_save_at.insert(doc_id, Instant::now());
                }
                worker::CoalesceEnqueue::Coalesced => {
                    self.last_post_save_at.insert(doc_id, Instant::now());
                }
                worker::CoalesceEnqueue::Disconnected => {
                    self.worker = None;
                    self.worker_root = None;
                    self.set_feedback(crate::i18n::pick("本地备份后台线程已断开，请重试", "The backup worker stopped. Try again."), true);
                }
            }
            return;
        }

        let untitled_key = old_path.is_none().then(|| draft_key(self.draft_id(doc_uid)));
        let Some(worker) = self.ensure_worker(ctx) else {
            if let Some(src) = local_source {
                crate::recalc_sched::dispose_large_value(src);
            }
            return;
        };
        let cmd = BackupWorkerCmd::RekeyAndCaptureSaved {
            doc_uid,
            untitled_key,
            doc_id: doc_id.clone(),
            new_path,
            title,
            capture_on_save: prefs.backup_on_save,
            is_autosave: false,
            path_moved: false,
            local_source,
            saved_fingerprint,
            policy,
        };
        match worker.send_manual_save(cmd, &doc_id) {
            Some(replaced_coalesced) => {
                if !replaced_coalesced {
                    self.pending_jobs = self.pending_jobs.saturating_add(1);
                }
                if prefs.backup_on_save {
                    self.last_post_save_at.insert(doc_id, Instant::now());
                }
            }
            None => {
                self.worker = None;
                self.worker_root = None;
                self.set_feedback(crate::i18n::pick("本地备份后台线程已断开，请重试", "The backup worker stopped. Try again."), true);
            }
        }
    }

    /// 文档同目录重命名回调：异步迁移本地备份库中的历史快照谱系至新路径。
    pub(crate) fn on_doc_renamed(
        &mut self,
        ctx: Option<&egui::Context>,
        old_path: PathBuf,
        new_path: PathBuf,
    ) {
        // A new document can immediately reuse the old path.
        self.last_post_save_at.remove(&saved_doc_id_for_path(&old_path));
        let title = new_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "工作簿".into());
        self.dispatch(
            ctx,
            BackupWorkerCmd::RekeyPath {
                old_path,
                new_path,
                title,
            },
        );
        self.mark_needs_refresh();
    }

    /// 启动「恢复至当前文档」后台流程（先强制生成恢复前保护快照，失败立即中止）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn dispatch_restore_to_current(
        &mut self,
        ctx: Option<&egui::Context>,
        version: RestoreVersion,
        current_title: String,
        current_wb: &Workbook,
        target_doc_id: String,
        target_snap_id: String,
        password: Option<String>,
    ) -> bool {
        if self.restoring || self.doc_key_and_id(version.doc_uid, current_wb.path.as_deref()).1 != target_doc_id {
            self.set_feedback(crate::i18n::pick(
                "正在恢复其他快照，或所选快照不属于当前工作簿，请刷新后重试。",
                "Another restore is in progress or this snapshot belongs to a different workbook. Refresh and try again.",
            ), true);
            return false;
        }
        // 在批准时绑定文件基线。摘要解析与文件校验留在后台，不能等任务出队后再取基线。
        let save_target = match current_wb.path.as_deref()
            .map(|p| sheetcore::xlsx::SaveTarget::prepare_deferred(current_wb, p))
            .transpose()
        {
            Ok(target) => target.map(Box::new),
            Err(err) => {
                self.set_feedback(crate::i18n::format_ui!(
                    "无法核验恢复目标，已取消恢复。{err:#}",
                    "Restore canceled because the destination could not be verified. {err:#}",
                ), true);
                return false;
            }
        };
        self.set_feedback(crate::i18n::pick("正在创建恢复前保护快照并校验历史版本…", "Creating a backup and verifying the selected snapshot…"), false);
        self.restoring = self.dispatch(
            ctx,
            BackupWorkerCmd::RestoreToCurrentDoc {
                version,
                draft_id: self.draft_id(version.doc_uid),
                save_target,
                current_title,
                current_book: Box::new(current_wb.clone()),
                target_doc_id,
                target_snap_id,
                password,
            },
        );
        self.restoring
    }

    /// 启动快照导出至目标路径。
    pub(crate) fn dispatch_export_snapshot(
        &mut self,
        ctx: Option<&egui::Context>,
        doc_id: String,
        snap_id: String,
        is_legacy_clv: bool,
        dest: PathBuf,
    ) -> bool {
        let legacy = if is_legacy_clv {
            self.find_legacy_version(&doc_id, &snap_id)
        } else {
            None
        };
        if is_legacy_clv && legacy.is_none() {
            self.set_feedback(crate::i18n::pick("未找到对应的旧版历史版本，请刷新后重试", "Legacy version unavailable. Refresh and try again."), true);
            return false;
        }
        self.dispatch(
            ctx,
            BackupWorkerCmd::ExportSnapshot {
                doc_id,
                snap_id,
                dest,
                legacy,
            },
        )
    }

    /// 启动异常退出草稿另存为副本。
    pub(crate) fn dispatch_export_crash_draft(
        &mut self,
        ctx: Option<&egui::Context>,
        entry: &RecoveryEntry,
        dest: PathBuf,
    ) -> bool {
        self.dispatch(
            ctx,
            BackupWorkerCmd::ExportCrashDraft {
                source_path: entry.snapshot_path(),
                dest,
            },
        )
    }

    /// 每帧定时增量备份调度（覆盖活动与挂起标签页，带指纹去重、交互让路防抖、在途背压与多标签错峰）。
    pub(crate) fn tick_timed_backups(
        &mut self,
        ctx: &egui::Context,
        prefs: &UiPrefs,
        has_open_workbook: bool,
        typing_active: bool,
        user_busy: bool,
        candidates: &[TimedBackupCandidate<'_>],
    ) {
        const TIMED_BACKUP_STAGGER_CELLS: usize = 4_096;
        const TIMED_BACKUP_STAGGER_GAP: Duration = Duration::from_millis(250);
        if !prefs.backup_enabled || !has_open_workbook {
            return;
        }
        self.prune_expired_post_save_cooldowns(prefs);
        if storage_root().is_none() {
            return;
        }
        // Bounded in-flight backpressure: the backup worker is a single background thread,
        // so never clone additional dirty workbooks while a capture is already in flight.
        if !self.inflight_capture_uids.is_empty() {
            return;
        }
        let mut eligible: Vec<(&TimedBackupCandidate<'_>, (u64, Option<u64>), usize)> = Vec::new();
        let mut total_cells: usize = 0;
        let mut any_io = false;
        for cand in candidates {
            any_io |= cand.opening_or_saving;
            if cand.opening_or_saving
                || cand.wb.lacks_local_open_password()
                || self.inflight_capture_uids.contains(&cand.doc_uid)
            {
                continue;
            }
            // 未保存空白新表无任何内容时不制造噪音备份
            let has_content = cand.wb.path.is_some()
                || cand.wb.dirty
                || cand
                    .wb
                    .sheets
                    .iter()
                    .any(|sh| sh.used_bounds().is_some());
            if !has_content {
                continue;
            }
            let fp = self.capture_fingerprint(cand.doc_uid, cand.wb);
            // Seed the initial baseline fingerprint for cleanly opened, completely unedited
            // disk workbooks so read-only open tabs never trigger redundant timed captures at T=5m.
            let unedited_clean_disk_book = !cand.wb.dirty
                && cand.wb.path.is_some()
                && !cand.wb.names_dirty
                && !cand.wb.protection_dirty
                && cand.wb.sheets.iter().all(|sh| {
                    !sh.edited
                        && !sh.styles_dirty
                        && !sh.row_styles_dirty
                        && !sh.col_styles_dirty
                        && !sh.merges_dirty
                        && !sh.layout_dirty
                        && !sh.notes_dirty
                        && !sh.threads_dirty
                        && !sh.hyperlinks_dirty
                        && !sh.rich_dirty
                        && !sh.filter_dirty
                        && !sh.tables_dirty
                        && !sh.cf_dirty
                        && !sh.dv_dirty
                        && !sh.freeze_dirty
                        && !sh.page_dirty
                        && !sh.hidden_dirty
                });
            if unedited_clean_disk_book && !self.last_captured_fp.contains_key(&cand.doc_uid) {
                self.last_captured_fp.insert(cand.doc_uid, fp);
                continue;
            }
            if self.last_captured_fp.get(&cand.doc_uid).copied() == Some(fp) {
                continue;
            }
            // When backup-on-save is active and a PostSave capture is already queued or within
            // its cooldown window for this persisted path, skip redundant timed full-book clones.
            if prefs.backup_on_save
                && let Some(path) = cand.wb.path.as_deref()
            {
                let doc_id = saved_doc_id_for_path(path);
                let post_save_queued = self
                    .worker
                    .as_ref()
                    .is_some_and(|w| w.has_coalesced_autosave(&doc_id));
                let cooldown = self.autosave_post_save_cooldown(prefs);
                let in_post_save_cooldown = !cooldown.is_zero()
                    && self
                        .last_post_save_at
                        .get(&doc_id)
                        .is_some_and(|t| t.elapsed() < cooldown);
                if post_save_queued || in_post_save_cooldown {
                    if !cand.wb.dirty {
                        self.last_captured_fp.insert(cand.doc_uid, fp);
                    }
                    continue;
                }
            }
            let cells = cand.wb.sheets.iter().map(|s| s.len()).sum::<usize>();
            total_cells = total_cells.saturating_add(cells);
            eligible.push((cand, fp, cells));
        }
        if eligible.is_empty() {
            self.stagger_wave_active = false;
            return;
        }
        let base_interval =
            Duration::from_secs(u64::from(prefs.backup_interval_secs.clamp(60, 3600)));
        let interval = if total_cells >= 100_000 {
            base_interval.max(Duration::from_secs(300))
        } else {
            base_interval
        };
        let elapsed = self.last_timed_tick.elapsed();
        let remaining = interval.saturating_sub(elapsed);
        if !remaining.is_zero() {
            ctx.request_repaint_after(remaining.min(Duration::from_secs(60)));
            return;
        }
        let max_defer = interval.saturating_add(Duration::from_secs(60));
        let hard_max_defer = max_defer.saturating_add(Duration::from_secs(30));
        let busy_now = user_busy || (total_cells >= 50_000 && any_io);
        if (busy_now && elapsed < max_defer) || (typing_active && elapsed < hard_max_defer) {
            ctx.request_repaint_after(Duration::from_millis(1500));
            return;
        }
        // Mirror `tick_autosave`: stagger multi-tab or non-trivial workbooks to at most 1
        // workbook clone per frame (oldest-due / never-attempted first) so peak RSS and UI
        // frame time remain bounded across 5-10 dirty tabs.
        let total_eligible = eligible.len();
        let max_this_tick = if !self.stagger_wave_active
            && total_eligible <= 2
            && total_cells < TIMED_BACKUP_STAGGER_CELLS
        {
            total_eligible
        } else {
            1
        };
        eligible.sort_by_key(|(cand, _, _)| self.last_timed_attempt_at.get(&cand.doc_uid).copied());
        let now = Instant::now();
        let policy = Some(retention_policy_from_prefs(prefs));
        let mut dispatched_count = 0usize;
        let mut dispatched_cells = 0usize;
        let mut failed_send = false;
        for (cand, fp, cells) in eligible.into_iter().take(max_this_tick) {
            let (doc_key, doc_id) = self.doc_key_and_id(cand.doc_uid, cand.wb.path.as_deref());
            self.track_badge(cand.doc_uid, &doc_id, cand.wb.path.as_deref());
            let ext = cand
                .wb
                .path
                .as_ref()
                .and_then(|p| p.extension())
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
                .filter(|e| matches!(e.as_str(), "xlsx" | "xlsm" | "xls"));
            let req = CaptureWorkbookRequest {
                doc_key,
                title: cand.title.clone(),
                original_path: cand.wb.path.clone(),
                ext,
                trigger: BackupTrigger::TimedIncremental,
                note: String::new(),
            };
            let capture_id = self.alloc_capture_id();
            self.track_inflight_capture(capture_id, cand.doc_uid);
            self.last_timed_attempt_at.insert(cand.doc_uid, now);
            let sent = self.dispatch(
                Some(ctx),
                BackupWorkerCmd::CaptureWorkbook {
                    doc_uid: cand.doc_uid,
                    capture_id,
                    fingerprint: fp,
                    book: Box::new(cand.wb.clone()),
                    req,
                    policy: policy.clone(),
                    manual: false,
                    pre_slim: false,
                },
            );
            if !sent {
                self.finish_inflight_capture(Some(capture_id), cand.doc_uid);
                failed_send = true;
                break;
            }
            dispatched_count += 1;
            dispatched_cells = dispatched_cells.saturating_add(cells);
        }
        if !failed_send && dispatched_count < total_eligible {
            self.stagger_wave_active = true;
            let remaining_cells = total_cells.saturating_sub(dispatched_cells);
            let next_interval = if remaining_cells >= 100_000 {
                base_interval.max(Duration::from_secs(300))
            } else {
                base_interval
            };
            let advance = next_interval.saturating_sub(TIMED_BACKUP_STAGGER_GAP);
            self.last_timed_tick = now.checked_sub(advance).unwrap_or(self.last_timed_tick);
        } else {
            self.stagger_wave_active = false;
            self.last_timed_tick = now;
        }
    }

    /// 轮询后台线程结果，更新内部缓存并返回宿主副作用。
    pub(crate) fn poll_worker(
        &mut self,
        ctx: Option<&egui::Context>,
        active_doc_id: Option<String>,
        active_path: Option<PathBuf>,
        prefs: &UiPrefs,
    ) -> Vec<BackupHostEffect> {
        if let Some(c) = ctx {
            self.last_wake_ctx = Some(c.clone());
            if let Some(w) = self.worker.as_ref() {
                w.bind_wake(c);
            }
        }
        self.prune_expired_post_save_cooldowns(prefs);
        let mut effects = Vec::new();
        let results = match self.worker.as_ref() {
            Some(w) => w.drain_results(),
            None => Vec::new(),
        };
        let mut should_refresh = false;
        for res in results {
            // 写盘前的复核不会结束任务，仍需等待写入回执。
            if !matches!(res, BackupWorkerResult::CheckRestoreWrite { .. }) {
                self.pending_jobs = self.pending_jobs.saturating_sub(1);
            }
            if matches!(res, BackupWorkerResult::RestoreToCurrentReady { .. }) {
                self.restoring = false;
            }
            match res {
                BackupWorkerResult::CapturedWorkbook {
                    doc_uid,
                    capture_id,
                    fingerprint,
                    manual,
                    pre_slim,
                    outcome,
                    hold,
                } => {
                    self.finish_inflight_capture(Some(capture_id), doc_uid);
                    let matches_pending_pre_slim =
                        pre_slim && self.pending_pre_slim.get(&doc_uid) == Some(&capture_id);
                    if matches_pending_pre_slim {
                        self.pending_pre_slim.remove(&doc_uid);
                    }
                    let outcome = outcome.and_then(|out| {
                        if (manual || pre_slim) && hold.is_none() {
                            Err(crate::i18n::pick(
                                "未取得可读的保护快照，已取消操作",
                                "A readable backup was not confirmed. The operation was canceled.",
                            ).into())
                        } else {
                            Ok(out)
                        }
                    });
                    match outcome {
                        Ok(out) => {
                            if self.badges.contains_key(&doc_uid) {
                                self.last_captured_fp.insert(doc_uid, fingerprint);
                            }
                            self.last_backup_error = None;
                            let hhmm = format_unix_ms_hhmm(out.meta().created_unix_ms);
                            self.record_badge(doc_uid, &out.meta().doc_id, &hhmm);
                            if matches_pending_pre_slim && let Some(hold) = hold {
                                let meta = out.meta();
                                let display_name = if hhmm.is_empty() {
                                    format!("{}_瘦身前备份 ({})", meta.title, meta.snap_id)
                                } else {
                                    format!("{}_瘦身前备份_{} ({})", meta.title, hhmm, meta.snap_id)
                                };
                                self.pre_slim_outcomes.insert(
                                    doc_uid,
                                    Ok(PreSlimPermit {
                                        _hold: hold,
                                        receipt: PreSlimBackupReceipt {
                                            snap_id: meta.snap_id.clone(),
                                            title: meta.title.clone(),
                                            created_hhmm: hhmm,
                                            display_name,
                                        },
                                    }),
                                );
                            }
                            if manual && !pre_slim {
                                let added = types::format_bytes(out.meta().added_bytes);
                                let msg = crate::i18n::format_ui!("已创建手动备份快照（新增存储 {added}）", "Manual snapshot created ({added} added)");
                                self.set_feedback(msg.clone(), false);
                                effects.push(BackupHostEffect::StatusMessage(msg));
                            }
                            if self.open {
                                should_refresh = true;
                            }
                        }
                        Err(err) => {
                            self.last_backup_error = Some(err.clone());
                            if matches_pending_pre_slim {
                                self.pre_slim_outcomes.insert(doc_uid, Err(err.clone()));
                            }
                            if manual && !pre_slim {
                                let msg = crate::i18n::format_ui!("手动备份失败：{err}", "Manual backup failed. {err}");
                                self.set_feedback(msg.clone(), true);
                                effects.push(BackupHostEffect::StatusMessage(msg));
                            } else if !pre_slim {
                                self.stagger_wave_active = false;
                                self.last_timed_tick = Instant::now();
                            }
                        }
                    }
                }
                BackupWorkerResult::SavedDocCaptured {
                    doc_uid,
                    doc_id,
                    saved_fingerprint,
                    rekeyed_doc_id,
                    outcome,
                } => match outcome {
                    Ok(Some(out)) => {
                        if let Some(fp) = saved_fingerprint
                            && self.badges.contains_key(&doc_uid)
                        {
                            self.last_captured_fp.insert(doc_uid, (fp, None));
                        }
                        self.last_backup_error = None;
                        let hhmm = format_unix_ms_hhmm(out.meta().created_unix_ms);
                        self.record_badge(doc_uid, &out.meta().doc_id, &hhmm);
                        if rekeyed_doc_id.is_some() || self.open {
                            should_refresh = true;
                        }
                    }
                    Ok(None) => {
                        if rekeyed_doc_id.is_some() && self.open {
                            should_refresh = true;
                        }
                    }
                    Err(err) => {
                        self.last_post_save_at.remove(&doc_id);
                        self.set_feedback(err.clone(), true);
                        self.last_backup_error = Some(err);
                    }
                },
                BackupWorkerResult::CatalogLoaded {
                    generation,
                    docs,
                    current_doc_id,
                    current_snaps,
                    current_legacy,
                    selected_doc_id,
                    selected_snaps,
                    selected_legacy,
                    usage,
                    pinned_stored_bytes,
                    error,
                } => {
                    if self.catalog_generation != generation || current_doc_id != active_doc_id {
                        continue;
                    }
                    self.docs = docs;
                    self.current_doc_snapshots = self.flag_damaged(current_snaps);
                    self.current_legacy_map = current_legacy
                        .into_iter()
                        .map(|(id, p, v)| (id, (p, v)))
                        .collect();
                    // SelectDoc has already queued a read for the newer document.
                    if self.selection_generation == self.catalog_started_at_selection {
                        self.ui_state.selected_doc_id = selected_doc_id;
                        self.selected_doc_snapshots = self.flag_damaged(selected_snaps);
                        self.selected_legacy_map = selected_legacy
                            .into_iter()
                            .map(|(id, p, v)| (id, (p, v)))
                            .collect();
                    }
                    self.usage = usage;
                    self.pinned_stored_bytes = pinned_stored_bytes;
                    if let Some(err) = error {
                        self.set_feedback(err, true);
                    }
                }
                BackupWorkerResult::DocSnapshotsLoaded {
                    doc_id,
                    snaps,
                    legacy,
                    error,
                } => {
                    if self.ui_state.selected_doc_id.as_deref() != Some(doc_id.as_str()) {
                        continue;
                    }
                    self.selected_doc_snapshots = self.flag_damaged(snaps);
                    self.selected_legacy_map = legacy
                        .into_iter()
                        .map(|(id, p, v)| (id, (p, v)))
                        .collect();
                    if let Some(err) = error {
                        self.set_feedback(err, true);
                    }
                }
                BackupWorkerResult::PreviewLoaded(data) => {
                    if !self.preview.as_ref().is_some_and(|p| {
                        p.loading && p.doc_id == data.doc_id && p.snap_id == data.snap_id
                    }) {
                        continue;
                    }
                    if !data.needs_password && data.error.is_none() {
                        if let Some((d, s, pw)) = self.pending_preview_password.take() {
                            if d == data.doc_id && s == data.snap_id {
                                self.unlocked_password = Some((d, s, pw));
                            }
                        }
                    } else {
                        self.pending_preview_password = None;
                        if data.needs_password {
                            self.unlocked_password = None;
                        }
                    }
                    self.preview = Some(data);
                }
                BackupWorkerResult::OpenAsNewTabReady {
                    doc_id,
                    snap_id,
                    title,
                    result,
                } => match result {
                    Ok(book) => {
                        self.close_window();
                        effects.push(BackupHostEffect::OpenNewTab {
                            status_msg: crate::i18n::format_ui!("已打开历史备份副本：{title}", "Opened a backup copy of {title}"),
                            title,
                            restored_from: None,
                            snap_id,
                            book,
                        });
                    }
                    Err(LoadSnapError::NeedsPassword) => {
                        self.unlocked_password = None;
                        self.ui_state.selected_snap_key = Some((doc_id.clone(), snap_id.clone()));
                        self.preview = Some(PreviewGridData {
                            doc_id,
                            snap_id,
                            needs_password: true,
                            ..Default::default()
                        });
                        self.set_feedback(crate::i18n::pick("此备份快照受密码保护，请在右侧预览区输入打开密码后重试", "Enter the workbook password in the preview pane and try again."), true);
                    }
                    Err(LoadSnapError::WrongPassword(err)) => {
                        self.unlocked_password = None;
                        self.ui_state.selected_snap_key = Some((doc_id.clone(), snap_id.clone()));
                        self.preview = Some(PreviewGridData {
                            doc_id,
                            snap_id,
                            needs_password: true,
                            error: Some(err.clone()),
                            ..Default::default()
                        });
                        self.set_feedback(err, true);
                    }
                    Err(LoadSnapError::Other(err)) => {
                        self.set_feedback(err.clone(), true);
                        effects.push(BackupHostEffect::StatusMessage(err));
                    }
                },
                BackupWorkerResult::CheckRestoreWrite { version, path, approve } => {
                    if active_path.as_ref() == Some(&path)
                        && active_doc_id.as_ref() == Some(&saved_doc_id_for_path(&path))
                    {
                        effects.push(BackupHostEffect::CheckRestoreWrite { version, path, approve });
                    }
                }
                BackupWorkerResult::RestoreToCurrentReady {
                    version,
                    doc_id,
                    snap_id,
                    result,
                } => match result {
                    Ok(RestorePayload::ReloadOnDisk {
                        path,
                        pre_restore_snap_id,
                        password,
                    }) => {
                        effects.push(BackupHostEffect::RestoreReloadOnDisk {
                            version,
                            path,
                            pre_restore_snap_id,
                            password,
                        });
                    }
                    Ok(RestorePayload::ReplaceInMemory {
                        book,
                        pre_restore_snap_id,
                        hold,
                    }) => {
                        effects.push(BackupHostEffect::RestoreReplaceInMemory {
                            version,
                            book,
                            pre_restore_snap_id,
                            hold,
                        });
                    }
                    Ok(RestorePayload::OpenDetachedCopy {
                        path,
                        title,
                        book,
                        pre_restore_snap_id: _,
                        status_msg,
                    }) => {
                        effects.push(BackupHostEffect::OpenNewTab {
                            title,
                            status_msg,
                            restored_from: Some((version, path)),
                            snap_id,
                            book,
                        });
                    }
                    Err(LoadSnapError::NeedsPassword) => {
                        self.unlocked_password = None;
                        self.ui_state.selected_snap_key = Some((doc_id.clone(), snap_id.clone()));
                        self.preview = Some(PreviewGridData {
                            doc_id,
                            snap_id,
                            needs_password: true,
                            ..Default::default()
                        });
                        self.set_feedback(crate::i18n::pick("此备份快照受密码保护，请在右侧预览区输入打开密码后再恢复", "Enter the workbook password in the preview pane before restoring."), true);
                    }
                    Err(LoadSnapError::WrongPassword(err)) => {
                        self.unlocked_password = None;
                        self.ui_state.selected_snap_key = Some((doc_id.clone(), snap_id.clone()));
                        self.preview = Some(PreviewGridData {
                            doc_id,
                            snap_id,
                            needs_password: true,
                            error: Some(err.clone()),
                            ..Default::default()
                        });
                        self.set_feedback(err, true);
                    }
                    Err(LoadSnapError::Other(err)) => {
                        self.set_feedback(err.clone(), true);
                        effects.push(BackupHostEffect::StatusMessage(err));
                    }
                },
                BackupWorkerResult::ExportDone { dest, result } => match result {
                    Ok(()) => {
                        let msg = crate::i18n::format_ui!("备份副本已另存至 {}", "Backup copy saved to {}", dest.display());
                        self.set_feedback(msg.clone(), false);
                        effects.push(BackupHostEffect::StatusMessage(msg));
                    }
                    Err(err) => {
                        let msg = crate::i18n::format_ui!("导出备份副本失败：{err}", "Could not export a backup copy. {err}");
                        self.set_feedback(msg.clone(), true);
                        effects.push(BackupHostEffect::StatusMessage(msg));
                    }
                },
                BackupWorkerResult::PinUpdated { result } => match result {
                    Ok(meta) => {
                        let msg = if meta.pinned {
                            crate::i18n::pick("已收藏该快照，自动清理将永久保留", "Pinned. Automatic cleanup will keep this snapshot.")
                        } else {
                            crate::i18n::pick("已取消收藏保护", "Snapshot unpinned")
                        };
                        self.set_feedback(msg, false);
                        should_refresh = true;
                    }
                    Err(err) => {
                        self.set_feedback(err, true);
                    }
                },
                BackupWorkerResult::Deleted {
                    doc_id,
                    snap_id,
                    result,
                } => match result {
                    Ok(()) => {
                        if self.ui_state.selected_snap_key
                            == Some((doc_id.clone(), snap_id.clone()))
                        {
                            self.ui_state.selected_snap_key = None;
                            self.preview = None;
                        }
                        self.set_feedback(crate::i18n::pick("已删除指定快照并回收无用数据块", "Snapshot deleted and unused data reclaimed"), false);
                        should_refresh = true;
                    }
                    Err(err) => {
                        self.set_feedback(err, true);
                    }
                },
                BackupWorkerResult::CleanupDone { result } => match result {
                    Ok(rep) => {
                        let freed = types::format_bytes(rep.gc.freed_bytes);
                        let mut msg = crate::i18n::format_ui!(
                            "已清理 {} 条过期快照，释放存储空间 {freed}", "Removed {} expired snapshots and freed {freed}",
                            rep.deleted_snapshots
                        );
                        if rep.pinned_exceeds_quota {
                            msg.push_str("（提示：已收藏快照体积超出空间配额上限）");
                        }
                        self.set_feedback(msg.clone(), false);
                        effects.push(BackupHostEffect::StatusMessage(msg));
                        should_refresh = true;
                    }
                    Err(err) => {
                        self.set_feedback(crate::i18n::format_ui!("清理过期快照失败：{err}", "Could not clean up expired snapshots. {err}"), true);
                    }
                },
                BackupWorkerResult::VerifyRebuildDone { result } => match result {
                    Ok((stats, checked, bad_ids)) => {
                        let corrupted = bad_ids.len();
                        self.verified_bad.clear();
                        for (doc_id, snap_id) in bad_ids {
                            self.verified_bad.entry(doc_id).or_default().insert(snap_id);
                        }
                        let backup_dir_display = storage_root()
                            .map(|p| p.display().to_string())
                            .unwrap_or_default();
                        let policy = retention_policy_from_prefs(prefs);
                        self.pinned_stored_bytes = stats.pinned_stored_bytes;
                        self.usage =
                            map_usage_view(&stats, policy.max_total_bytes, backup_dir_display);
                        let msg = if corrupted == 0 {
                            crate::i18n::format_ui!("校验完成：全部 {checked} 条快照完整，已重建本地目录索引", "Verified all {checked} snapshots and rebuilt the index")
                        } else {
                            crate::i18n::format_ui!(
                                "校验完成：共检查 {checked} 条快照，发现 {corrupted} 条数据异常，已重建索引", "Checked {checked} snapshots and found {corrupted} with errors. Index rebuilt."
                            )
                        };
                        self.set_feedback(msg.clone(), corrupted > 0);
                        effects.push(BackupHostEffect::StatusMessage(msg));
                        should_refresh = true;
                    }
                    Err(err) => {
                        self.set_feedback(crate::i18n::format_ui!("校验并重建索引失败：{err}", "Verification and index rebuild failed. {err}"), true);
                    }
                },
                BackupWorkerResult::WorkerPanicked {
                    restoring,
                    capture_doc_uid,
                    capture_id,
                    post_save_doc_id,
                    message,
                } => {
                    if restoring {
                        self.restoring = false;
                    }
                    if let Some(uid) = capture_doc_uid {
                        self.finish_inflight_capture(capture_id, uid);
                        if let Some(cid) = capture_id
                            && self.pending_pre_slim.get(&uid) == Some(&cid)
                        {
                            self.pending_pre_slim.remove(&uid);
                            self.pre_slim_outcomes.insert(uid, Err(message.clone()));
                        }
                    }
                    if let Some(doc_id) = post_save_doc_id {
                        self.last_post_save_at.remove(&doc_id);
                    }
                    self.last_backup_error = Some(message.clone());
                    self.set_feedback(message.clone(), true);
                    effects.push(BackupHostEffect::StatusMessage(message));
                }
            }
        }
        if self.open && (self.needs_refresh || should_refresh) {
            self.trigger_refresh(ctx, active_doc_id, active_path, prefs);
        }
        effects
    }

    /// 渲染本地备份中心弹窗，并把用户的界面操作转为后台任务或宿主副作用。
    pub(crate) fn show_window(
        &mut self,
        ctx: &egui::Context,
        active: &ActiveDocContext<'_>,
    ) -> Vec<BackupHostEffect> {
        if !self.open {
            return Vec::new();
        }
        let active_doc_id = active
            .has_active_doc
            .then(|| self.doc_key_and_id(active.version.doc_uid, active.path.as_deref()).1);
        let version = active.has_active_doc.then_some(active.version);
        if self.displayed_version != version {
            if self.displayed_version.map(|v| v.doc_uid) != version.map(|v| v.doc_uid) {
                self.ui_state.manual_note.clear();
            }
            self.ui_state.clear_confirmations();
            if self.displayed_version.is_some_and(|prev| {
                prev.doc_uid != active.version.doc_uid || prev.wb_epoch != active.version.wb_epoch
            }) {
                self.clear_current_snapshots();
                self.needs_refresh = true;
            }
            self.displayed_version = version;
        }
        if self.needs_refresh || self.current_doc_id_cached != active_doc_id {
            self.trigger_refresh(
                Some(ctx),
                active_doc_id.clone(),
                active.path.clone(),
                active.prefs,
            );
        }

        let view = self.build_view(active, active_doc_id.clone());
        let actions = ui::show_backup_center(ctx, &view, &mut self.ui_state);
        self.handle_ui_actions(ctx, active, active_doc_id, actions)
    }

    fn build_view(
        &self,
        active: &ActiveDocContext<'_>,
        active_doc_id: Option<String>,
    ) -> BackupCenterView {
        let show_crash_details = self.ui_state.active_tab == BackupCenterTab::CrashRecovery;
        let crash_drafts: Vec<CrashDraftItem> = active
            .crash_orphans
            .iter()
            .map(|e| {
                let stats = if show_crash_details {
                    crate::recovery::probe_and_cache_draft_stats(e)
                } else {
                    crate::recovery::cached_draft_stats(e).unwrap_or(
                        crate::recovery::CachedDraftStats {
                            size_bytes: 0,
                            is_encrypted: false,
                        },
                    )
                };
                CrashDraftItem {
                    token: e.token.clone(),
                    backup_draft_id: e.backup_draft_id,
                    ext: e.ext.clone(),
                    title: e.title.clone(),
                    original_path: e.original_path.clone(),
                    saved_time_label: format_unix_secs_local(e.saved_unix_secs),
                    saved_unix_secs: e.saved_unix_secs,
                    size_bytes: stats.size_bytes,
                    is_encrypted: stats.is_encrypted,
                }
            })
            .collect();

        let mut usage = self.usage.clone();
        if usage.backup_dir_display.is_empty() {
            usage.backup_dir_display = storage_root()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
        }
        usage.quota_bytes = u64::from(active.prefs.backup_max_mb.clamp(128, 10_240)) * 1024 * 1024;
        usage.pinned_exceeds_quota = if usage.quota_bytes == 0 || usage.pinned_count == 0 {
            false
        } else if let Some(pinned_bytes) = self.pinned_stored_bytes {
            pinned_bytes > usage.quota_bytes
        } else {
            usage.pinned_exceeds_quota && usage.total_stored_bytes > usage.quota_bytes
        };

        let active_doc_path_ext = active
            .path
            .as_deref()
            .and_then(|p| p.extension())
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase());

        BackupCenterView {
            open: self.open,
            has_active_doc: active.has_active_doc,
            active_doc_id,
            active_doc_title: active.title.clone(),
            active_doc_path_ext,
            active_doc_is_collab: active.is_collab,
            active_doc_busy: active.is_busy || self.restoring,
            active_doc_is_signed: active.is_signed,
            active_doc_requires_modify_password: active.requires_modify_password,
            active_doc_is_encrypted: active.is_encrypted,
            active_doc_lacks_local_open_password: active.lacks_local_open_password,
            backup_in_progress: self.is_busy(),
            status_message: self.status_message.clone(),
            docs: self.docs.clone(),
            current_doc_snapshots: self.current_doc_snapshots.clone(),
            selected_doc_snapshots: self.selected_doc_snapshots.clone(),
            crash_drafts,
            preview: self.preview.clone(),
            usage,
            settings: settings_view_from_prefs(active.prefs),
        }
    }

    fn handle_ui_actions(
        &mut self,
        ctx: &egui::Context,
        active: &ActiveDocContext<'_>,
        active_doc_id: Option<String>,
        actions: Vec<BackupCenterAction>,
    ) -> Vec<BackupHostEffect> {
        self.last_wake_ctx = Some(ctx.clone());
        if let Some(w) = self.worker.as_ref() {
            w.bind_wake(ctx);
        }
        let mut effects = Vec::new();
        for action in actions {
            match action {
                BackupCenterAction::Close => {
                    self.close_window();
                }
                BackupCenterAction::SelectTab(tab) => {
                    self.ui_state.active_tab = tab;
                    self.ui_state.clear_confirmations();
                }
                BackupCenterAction::SelectDoc(doc_id) => {
                    self.selection_generation = self.selection_generation.wrapping_add(1);
                    self.ui_state.selected_doc_id = Some(doc_id.clone());
                    self.selected_doc_snapshots.clear();
                    self.selected_legacy_map.clear();
                    self.ui_state.selected_snap_key = None;
                    self.ui_state.clear_confirmations();
                    self.clear_unlocked_passwords();
                    self.preview = None;
                    let orig = self
                        .docs
                        .iter()
                        .find(|d| d.doc_id == doc_id)
                        .and_then(|d| d.original_path.as_deref())
                        .map(PathBuf::from);
                    self.dispatch(
                        Some(ctx),
                        BackupWorkerCmd::LoadDocSnapshots {
                            doc_id,
                            original_path: orig,
                        },
                    );
                }
                BackupCenterAction::RequestPreview {
                    doc_id,
                    snap_id,
                    password,
                } => {
                    let effective_pw = match password.filter(|p| !p.is_empty()) {
                        Some(pw) => {
                            self.pending_preview_password =
                                Some((doc_id.clone(), snap_id.clone(), pw.clone()));
                            Some(pw)
                        }
                        None => {
                            if self
                                .unlocked_password
                                .as_ref()
                                .is_some_and(|(d, s, _)| d != &doc_id || s != &snap_id)
                            {
                                self.clear_unlocked_passwords();
                            }
                            self.cached_password_for(&doc_id, &snap_id)
                        }
                    };
                    let legacy = self.find_legacy_version(&doc_id, &snap_id);
                    if snap_id.starts_with("legacy:") && legacy.is_none() {
                        self.set_feedback(crate::i18n::pick("未找到对应的旧版历史版本，请刷新后重试", "Legacy version unavailable. Refresh and try again."), true);
                        continue;
                    }
                    self.preview = Some(PreviewGridData {
                        doc_id: doc_id.clone(),
                        snap_id: snap_id.clone(),
                        loading: true,
                        ..Default::default()
                    });
                    self.dispatch(
                        Some(ctx),
                        BackupWorkerCmd::PreviewSnapshot {
                            doc_id,
                            snap_id,
                            password: effective_pw,
                            legacy,
                        },
                    );
                }
                BackupCenterAction::ManualBackup { note } => {
                    effects.push(BackupHostEffect::RequestManualBackup { note });
                }
                BackupCenterAction::OpenAsNewTab {
                    doc_id,
                    snap_id,
                    is_legacy_clv,
                    legacy_path: _,
                } => {
                    let snap = self.find_snapshot_item(&doc_id, &snap_id);
                    let title = snap
                        .map(|s| s.title.clone())
                        .unwrap_or_else(|| crate::i18n::pick("历史快照副本", "Snapshot copy").into());
                    let pw = (!self.ui_state.preview_password.is_empty())
                        .then(|| self.ui_state.preview_password.clone())
                        .or_else(|| self.cached_password_for(&doc_id, &snap_id));
                    let legacy = is_legacy_clv
                        .then(|| self.find_legacy_version(&doc_id, &snap_id))
                        .flatten();
                    if is_legacy_clv && legacy.is_none() {
                        self.set_feedback(crate::i18n::pick("未找到对应的旧版历史版本，请刷新后重试", "Legacy version unavailable. Refresh and try again."), true);
                        continue;
                    }
                    self.dispatch(
                        Some(ctx),
                        BackupWorkerCmd::OpenAsNewTab {
                            doc_id,
                            snap_id,
                            title,
                            password: pw,
                            legacy,
                        },
                    );
                }
                BackupCenterAction::RestoreToCurrentDoc { doc_id, snap_id } => {
                    if self.restoring
                        || !active.has_active_doc
                        || self.displayed_version != Some(active.version)
                        || active_doc_id.as_ref() != Some(&doc_id)
                        || !self.current_doc_snapshots.iter().chain(&self.selected_doc_snapshots)
                            .any(|s| s.doc_id == doc_id && s.snap_id == snap_id && !s.is_legacy_clv && !s.corrupted && !s.requires_copy_for_path)
                    {
                        self.set_feedback(restore_changed(), true);
                        continue;
                    }
                    let pw = (!self.ui_state.preview_password.is_empty())
                        .then(|| self.ui_state.preview_password.clone())
                        .or_else(|| self.cached_password_for(&doc_id, &snap_id));
                    effects.push(BackupHostEffect::RequestRestoreCurrent {
                        doc_id,
                        snap_id,
                        password: pw,
                    });
                }
                BackupCenterAction::ExportSnapshot {
                    doc_id,
                    snap_id,
                    is_legacy_clv,
                    legacy_path: _,
                } => {
                    let (stem, ext) = self
                        .find_snapshot_item(&doc_id, &snap_id)
                        .map(|s| {
                            let st = Path::new(&s.title)
                                .file_stem()
                                .and_then(|v| v.to_str())
                                .unwrap_or(crate::i18n::pick("工作簿", "Workbook"))
                                .to_owned();
                            let ex = if s.ext.is_empty() {
                                "xlsx".to_owned()
                            } else {
                                s.ext.clone()
                            };
                            (st, ex)
                        })
                        .unwrap_or_else(|| (crate::i18n::pick("工作簿", "Workbook").into(), "xlsx".into()));
                    effects.push(BackupHostEffect::RequestExportSnapshot {
                        doc_id,
                        snap_id,
                        is_legacy_clv,
                        suggested_name: crate::i18n::format_ui!("{stem}-历史备份.{ext}", "{stem}-backup.{ext}"),
                    });
                }
                BackupCenterAction::SetPinned {
                    doc_id,
                    snap_id,
                    pinned,
                } => {
                    self.dispatch(
                        Some(ctx),
                        BackupWorkerCmd::SetPinned {
                            doc_id,
                            snap_id,
                            pinned,
                        },
                    );
                }
                BackupCenterAction::DeleteSnapshot { doc_id, snap_id } => {
                    self.dispatch(Some(ctx), BackupWorkerCmd::DeleteSnapshot { doc_id, snap_id });
                }
                BackupCenterAction::RecoverCrashDraft { token, password } => {
                    effects.push(BackupHostEffect::RecoverCrashDraft { token, password });
                }
                BackupCenterAction::ExportCrashDraft { token } => {
                    let suggested = active
                        .crash_orphans
                        .iter()
                        .find(|e| e.token == token)
                        .map(|e| {
                            let stem = Path::new(&e.title)
                                .file_stem()
                                .and_then(|v| v.to_str())
                                .unwrap_or(crate::i18n::pick("恢复草稿", "Recovered draft"));
                            let ext = if e.ext.is_empty() { "xlsx" } else { &e.ext };
                            crate::i18n::format_ui!("{stem}-异常恢复.{ext}", "{stem}-recovered.{ext}")
                        })
                        .unwrap_or_else(|| crate::i18n::pick("异常恢复副本.xlsx", "Recovered copy.xlsx").into());
                    effects.push(BackupHostEffect::RequestExportCrashDraft {
                        token,
                        suggested_name: suggested,
                    });
                }
                BackupCenterAction::DeleteCrashDraft { token } => {
                    effects.push(BackupHostEffect::DeleteCrashDraft { token });
                }
                BackupCenterAction::ClearAllCrashDrafts(drafts) => {
                    effects.push(BackupHostEffect::ClearAllCrashDrafts(drafts));
                }
                BackupCenterAction::UpdateSettings(new_settings) => {
                    effects.push(BackupHostEffect::SavePrefs(new_settings));
                }
                BackupCenterAction::CleanupExpired => {
                    let policy = retention_policy_from_prefs(active.prefs);
                    self.dispatch(Some(ctx), BackupWorkerCmd::CleanupExpired { policy });
                }
                BackupCenterAction::VerifyAndRebuildCatalog => {
                    self.dispatch(Some(ctx), BackupWorkerCmd::VerifyAndRebuildCatalog);
                }
                BackupCenterAction::OpenBackupFolder => {
                    if let Some(root) = storage_root() {
                        let _ = std::fs::create_dir_all(&root);
                        effects.push(BackupHostEffect::OpenBackupFolder(root));
                    }
                }
                BackupCenterAction::Refresh => {
                    crate::recovery::invalidate_draft_stats_in_current_dir();
                    effects.push(BackupHostEffect::RefreshCrashDrafts);
                    self.ui_state.confirm_clear_all_crash.clear();
                    self.trigger_refresh(
                        Some(ctx),
                        active_doc_id.clone(),
                        active.path.clone(),
                        active.prefs,
                    );
                }
            }
        }
        effects
    }

    // 复用本次校验已经逐块核实的结果。刷新时不在前台重新读取快照内容。
    fn flag_damaged(&self, mut items: Vec<BackupSnapshotItem>) -> Vec<BackupSnapshotItem> {
        if !self.verified_bad.is_empty() {
            for item in &mut items {
                if self.verified_bad.get(&item.doc_id).is_some_and(|ids| ids.contains(&item.snap_id)) {
                    item.corrupted = true;
                }
            }
        }
        items
    }

    fn find_snapshot_item(&self, doc_id: &str, snap_id: &str) -> Option<&BackupSnapshotItem> {
        self.current_doc_snapshots
            .iter()
            .chain(self.selected_doc_snapshots.iter())
            .find(|s| s.doc_id == doc_id && s.snap_id == snap_id)
    }

    fn find_legacy_version(&self, doc_id: &str, snap_id: &str) -> Option<(PathBuf, timeline::Version)> {
        let item = self.find_snapshot_item(doc_id, snap_id)?;
        let path = item.legacy_path.as_deref()?;
        [&self.current_legacy_map, &self.selected_legacy_map]
            .into_iter()
            .filter_map(|map| map.get(snap_id))
            .find(|(source, _)| source == path)
            .cloned()
    }
}

/// 在系统文件管理器中打开本地备份目录（测试环境下不做外部进程拉起）。
pub(crate) fn open_folder_in_explorer(path: &Path) -> Result<(), String> {
    #[cfg(test)]
    {
        let _ = path;
        return Ok(());
    }
    #[cfg(all(windows, not(test)))]
    {
        std::process::Command::new("explorer.exe")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| crate::i18n::format_ui!("无法打开资源管理器：{e}", "Cannot open File Explorer. {e}"))
    }
    #[cfg(all(not(windows), not(test)))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(test)]
mod stagger_tests {
    use super::*;
    use sheetcore::backup::vault::Vault;
    use sheetcore::{Cell, Value, Workbook};

    fn make_book(cells: u32, tag: &str) -> Workbook {
        let mut wb = Workbook::new_blank();
        for r in 0..cells {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: if r == 0 {
                        Value::Text(tag.into())
                    } else {
                        Value::Number(f64::from(r))
                    },
                    formula: None,
                },
            );
        }
        wb
    }

    fn wait_idle(state: &mut BackupCenterState, ctx: &egui::Context, prefs: &UiPrefs) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while state.is_busy() {
            state.poll_worker(Some(ctx), None, None, prefs);
            assert!(Instant::now() < deadline, "backup worker timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn tick_timed_backups_staggers_multi_tab_and_large_workbooks_with_backpressure() {
        let _env = crate::test_env::TestEnv::new("bc-stagger-multi-tab");
        let ctx = egui::Context::default();
        let mut prefs = UiPrefs::default();
        prefs.backup_enabled = true;
        prefs.backup_interval_secs = 60;

        // 1. Multi-tab (3 dirty workbooks): must dispatch at most 1 per tick with in-flight backpressure.
        let b1 = make_book(8, "tab-1");
        let b2 = make_book(8, "tab-2");
        let b3 = make_book(8, "tab-3");
        let cands = vec![
            TimedBackupCandidate { doc_uid: 201, title: "T1".into(), wb: &b1, opening_or_saving: false },
            TimedBackupCandidate { doc_uid: 202, title: "T2".into(), wb: &b2, opening_or_saving: false },
            TimedBackupCandidate { doc_uid: 203, title: "T3".into(), wb: &b3, opening_or_saving: false },
        ];
        let mut state = BackupCenterState::default();
        state.rewind_timed_tick_for_test(Duration::from_secs(120));
        state.tick_timed_backups(&ctx, &prefs, true, false, false, &cands);
        assert_eq!(
            state.inflight_capture_uids.len(),
            1,
            "multi-tab timed tick must dispatch exactly 1 workbook per frame"
        );
        assert_eq!(state.pending_job_count_for_test(), 1);

        // Backpressure while in-flight: calling tick_timed_backups again must enqueue nothing.
        state.rewind_timed_tick_for_test(Duration::from_secs(120));
        state.tick_timed_backups(&ctx, &prefs, true, false, false, &cands);
        assert_eq!(
            state.inflight_capture_uids.len(),
            1,
            "in-flight timed backup must block additional dispatches until completion"
        );
        assert_eq!(state.pending_job_count_for_test(), 1);

        // Complete wave 1, then waves 2 and 3 (each only needs >250ms stagger gap, not full 60s).
        wait_idle(&mut state, &ctx, &prefs);
        for _ in 0..2 {
            std::thread::sleep(Duration::from_millis(270));
            state.tick_timed_backups(&ctx, &prefs, true, false, false, &cands);
            assert_eq!(
                state.inflight_capture_uids.len(),
                1,
                "each staggered follow-up tick must dispatch 1 remaining dirty tab"
            );
            wait_idle(&mut state, &ctx, &prefs);
        }

        // All 3 workbooks now captured; next tick must idle-skip.
        state.rewind_timed_tick_for_test(Duration::from_secs(120));
        state.tick_timed_backups(&ctx, &prefs, true, false, false, &cands);
        assert!(!state.is_busy(), "all 3 tabs captured; unchanged workbooks must idle-skip");

        let root = storage_root().expect("TestEnv backup root");
        let vault = Vault::open(root).unwrap();
        for uid in [201u64, 202, 203] {
            let doc_id = state.doc_key_and_id(uid, None).1;
            assert_eq!(
                vault.list_snapshots(&doc_id).unwrap().len(),
                1,
                "expected 1 timed snapshot for staggered doc_uid {uid}"
            );
        }

        // 2. Two large workbooks (>= 4,096 total cells) must also stagger to 1 per tick.
        let big_a = make_book(2_500, "big-a");
        let big_b = make_book(2_500, "big-b");
        let big_cands = vec![
            TimedBackupCandidate { doc_uid: 301, title: "BigA".into(), wb: &big_a, opening_or_saving: false },
            TimedBackupCandidate { doc_uid: 302, title: "BigB".into(), wb: &big_b, opening_or_saving: false },
        ];
        state.rewind_timed_tick_for_test(Duration::from_secs(120));
        state.tick_timed_backups(&ctx, &prefs, true, false, false, &big_cands);
        assert_eq!(
            state.inflight_capture_uids.len(),
            1,
            "large workbooks must stagger to 1 per tick even when only 2 tabs are dirty"
        );
        wait_idle(&mut state, &ctx, &prefs);
        std::thread::sleep(Duration::from_millis(270));
        state.tick_timed_backups(&ctx, &prefs, true, false, false, &big_cands);
        assert_eq!(state.inflight_capture_uids.len(), 1);
        wait_idle(&mut state, &ctx, &prefs);
        for uid in [301u64, 302] {
            let doc_id = state.doc_key_and_id(uid, None).1;
            assert_eq!(vault.list_snapshots(&doc_id).unwrap().len(), 1);
        }
    }

    #[test]
    fn autosave_post_save_coalesces_burst_throttles_cooldown_and_manual_bypasses() {
        let env = crate::test_env::TestEnv::new("bc-autosave-coalesce-throttle");
        let ctx = egui::Context::default();
        let mut prefs = UiPrefs::default();
        prefs.backup_enabled = true;
        prefs.backup_on_save = true;
        prefs.backup_interval_secs = 300;

        let path = env.path("burst.xlsx");
        let doc_id = doc_id_for_path(&path);
        let doc_uid = 501u64;

        let mut state = BackupCenterState::default();
        state.set_worker_paused_for_test(Some(&ctx), true);

        // 1. Burst of 5 rapid autosaves collapses into 1 single pending job per doc_id (keeping v5).
        let mut fp5 = 0u64;
        let mut wb5_saved: Option<Workbook> = None;
        for v in 1..=5u32 {
            let mut wb = make_book(4, &format!("autosave-v{v}"));
            let receipt = sheetcore::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
            receipt.adopt_document(&mut wb, &path, true);
            let local_src = sheetcore::backup::vault::local_package_source_for_path(&wb, &path);
            let fp = workbook_fingerprint(&wb);
            fp5 = fp;
            state.on_doc_saved_with_options(
                Some(&ctx),
                doc_uid,
                Some(path.clone()),
                path.clone(),
                &prefs,
                true,
                local_src,
                Some(fp),
            );
            if v == 5 {
                wb5_saved = Some(wb);
            }
        }
        let wb5_saved = wb5_saved.expect("v5 workbook captured");
        assert_eq!(
            state.pending_job_count_for_test(),
            1,
            "burst of 5 rapid autosaves must coalesce into exactly 1 pending job"
        );
        state.set_worker_paused_for_test(Some(&ctx), false);
        wait_idle(&mut state, &ctx, &prefs);
        assert!(!state.is_busy());

        let vault = Vault::open(storage_root().unwrap()).unwrap();
        let snaps = vault.list_snapshots(&doc_id).unwrap();
        assert_eq!(snaps.len(), 1, "coalesced burst must produce exactly 1 snapshot");
        let mat = vault.materialize_to_temp(&doc_id, &snaps[0].snap_id).unwrap();
        let loaded = sheetcore::xlsx::load(mat.path()).unwrap();
        assert_eq!(
            loaded.sheets[0].value(0, 0),
            Value::Text("autosave-v5".into()),
            "coalesced snapshot must capture the latest autosave version"
        );
        assert_eq!(
            state.last_captured_fp_for_test(doc_uid),
            Some(fp5),
            "PostSave completion must sync last_captured_fp"
        );

        // 2. Timed backup for the already-captured v5 workbook must idle-skip (zero redundant clone/write).
        assert_eq!(workbook_fingerprint(&wb5_saved), fp5);
        state.rewind_timed_tick_for_test(Duration::from_secs(600));
        let cands = vec![TimedBackupCandidate {
            doc_uid,
            title: "burst.xlsx".into(),
            wb: &wb5_saved,
            opening_or_saving: false,
        }];
        state.tick_timed_backups(&ctx, &prefs, true, false, false, &cands);
        assert!(
            !state.is_busy(),
            "tick_timed_backups must idle-skip workbook whose PostSave already synced last_captured_fp"
        );

        // 3. Another autosave within cooldown is throttled (0 jobs, is_busy remains false).
        let mut wb6 = make_book(4, "autosave-v6");
        let r6 = sheetcore::xlsx::save_atomic_with_receipt(&path, &wb6).unwrap();
        r6.adopt_document(&mut wb6, &path, true);
        state.on_doc_saved_with_options(
            Some(&ctx),
            doc_uid,
            Some(path.clone()),
            path.clone(),
            &prefs,
            true,
            sheetcore::backup::vault::local_package_source_for_path(&wb6, &path),
            Some(workbook_fingerprint(&wb6)),
        );
        assert_eq!(state.pending_job_count_for_test(), 0);
        assert!(!state.is_busy(), "throttled autosave must not keep backup_center busy");
        assert_eq!(vault.list_snapshots(&doc_id).unwrap().len(), 1);

        // 4. Manual save (Ctrl+S) bypasses cooldown and captures immediately!
        state.on_doc_saved_with_options(
            Some(&ctx),
            doc_uid,
            Some(path.clone()),
            path.clone(),
            &prefs,
            false,
            sheetcore::backup::vault::local_package_source_for_path(&wb6, &path),
            Some(workbook_fingerprint(&wb6)),
        );
        assert_eq!(state.pending_job_count_for_test(), 1);
        wait_idle(&mut state, &ctx, &prefs);
        assert_eq!(vault.list_snapshots(&doc_id).unwrap().len(), 2);

        // 5. Manual save supersedes an already-queued coalesced autosave without leaking pending_jobs.
        state.rewind_post_save_cooldown_for_test(&doc_id, Duration::from_secs(600));
        state.set_worker_paused_for_test(Some(&ctx), true);
        let mut wb7 = make_book(4, "autosave-v7");
        let r7 = sheetcore::xlsx::save_atomic_with_receipt(&path, &wb7).unwrap();
        r7.adopt_document(&mut wb7, &path, true);
        state.on_doc_saved_with_options(
            Some(&ctx),
            doc_uid,
            Some(path.clone()),
            path.clone(),
            &prefs,
            true,
            sheetcore::backup::vault::local_package_source_for_path(&wb7, &path),
            Some(workbook_fingerprint(&wb7)),
        );
        assert_eq!(state.pending_job_count_for_test(), 1);

        let mut wb8 = make_book(4, "manual-v8");
        let r8 = sheetcore::xlsx::save_atomic_with_receipt(&path, &wb8).unwrap();
        r8.adopt_document(&mut wb8, &path, true);
        state.on_doc_saved_with_options(
            Some(&ctx),
            doc_uid,
            Some(path.clone()),
            path.clone(),
            &prefs,
            false,
            sheetcore::backup::vault::local_package_source_for_path(&wb8, &path),
            Some(workbook_fingerprint(&wb8)),
        );
        assert_eq!(
            state.pending_job_count_for_test(),
            1,
            "manual save must replace pending coalesced autosave for the same doc_id"
        );
        state.set_worker_paused_for_test(Some(&ctx), false);
        wait_idle(&mut state, &ctx, &prefs);
        let snaps_after = vault.list_snapshots(&doc_id).unwrap();
        assert_eq!(snaps_after.len(), 3);
        let mat8 = vault.materialize_to_temp(&doc_id, &snaps_after[0].snap_id).unwrap();
        assert_eq!(
            sheetcore::xlsx::load(mat8.path()).unwrap().sheets[0].value(0, 0),
            Value::Text("manual-v8".into())
        );

        // 6. After cooldown expires, autosave captures again.
        state.rewind_post_save_cooldown_for_test(&doc_id, Duration::from_secs(600));
        let mut wb9 = make_book(4, "autosave-v9");
        let r9 = sheetcore::xlsx::save_atomic_with_receipt(&path, &wb9).unwrap();
        r9.adopt_document(&mut wb9, &path, true);
        state.on_doc_saved_with_options(
            Some(&ctx),
            doc_uid,
            Some(path.clone()),
            path.clone(),
            &prefs,
            true,
            sheetcore::backup::vault::local_package_source_for_path(&wb9, &path),
            Some(workbook_fingerprint(&wb9)),
        );
        assert_eq!(state.pending_job_count_for_test(), 1);
        wait_idle(&mut state, &ctx, &prefs);
        assert_eq!(vault.list_snapshots(&doc_id).unwrap().len(), 4);
    }

    #[test]
    fn post_save_worker_reads_local_retained_copy_without_touching_saved_path() {
        let env = crate::test_env::TestEnv::new("bc-post-save-local-copy");
        let ctx = egui::Context::default();
        let prefs = UiPrefs::default();

        let real_path = env.path("remote_share_ledger.xlsx");
        let doc_uid = 612u64;
        let mut wb = make_book(5, "LocalCopyContent");
        let receipt = sheetcore::xlsx::save_atomic_with_receipt(&real_path, &wb).unwrap();
        receipt.adopt_document(&mut wb, &real_path, true);
        let local_src = sheetcore::backup::vault::local_package_source_for_path(&wb, &real_path)
            .expect("saved workbook must provide local retained copy");
        let fp = workbook_fingerprint(&wb);

        // Remove `real_path` before dispatching PostSave so any attempt to re-read `real_path` fails.
        std::fs::remove_file(&real_path).unwrap();

        let mut state = BackupCenterState::default();
        state.on_doc_saved_with_options(
            Some(&ctx),
            doc_uid,
            Some(real_path.clone()),
            real_path.clone(),
            &prefs,
            true,
            Some(local_src),
            Some(fp),
        );
        assert_eq!(state.pending_job_count_for_test(), 1);
        wait_idle(&mut state, &ctx, &prefs);
        assert!(
            state.last_backup_error.is_none(),
            "PostSave from local retained copy failed: {:?}",
            state.last_backup_error
        );
        assert_eq!(state.last_captured_fp_for_test(doc_uid), Some(fp));

        let vault = Vault::open(storage_root().unwrap()).unwrap();
        let doc_id = doc_id_for_path(&real_path);
        let snaps = vault.list_snapshots(&doc_id).unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(
            snaps[0].original_path.as_deref(),
            Some(real_path.to_string_lossy().as_ref())
        );
        let mat = vault.materialize_to_temp(&doc_id, &snaps[0].snap_id).unwrap();
        assert_eq!(
            sheetcore::xlsx::load(mat.path()).unwrap().sheets[0].value(0, 0),
            Value::Text("LocalCopyContent".into())
        );
    }

    #[test]
    fn auto_retention_tracker_throttles_frequent_gc_sweeps() {
        let t0 = Instant::now();
        let policy = RetentionPolicy {
            max_versions_per_doc: 50,
            max_age_days: 30,
            max_total_bytes: 512 * 1024 * 1024,
        };
        let mut tracker = worker::AutoRetentionTracker::new_at(t0);

        // Startup must not immediately trigger age-only retention on first save.
        assert!(!tracker.age_check_due(t0));
        assert!(!tracker.should_run_at(t0, false, &policy));

        // First real policy breach triggers once.
        tracker.record_capture(1024);
        assert!(tracker.should_run_at(t0, true, &policy));
        tracker.record_ran(t0);

        // Repeated autosaves inside cooldown are throttled.
        for i in 1..=10 {
            tracker.record_capture(1024 * 1024);
            let now = t0 + Duration::from_secs(i * 10);
            assert!(
                !tracker.should_run_at(now, true, &policy),
                "auto retention must throttle within MIN_COOLDOWN at +{}s",
                i * 10
            );
        }

        // After MIN_COOLDOWN with >= WRITE_THRESHOLD writes, retention runs again.
        let t_due = t0 + worker::AutoRetentionTracker::MIN_COOLDOWN;
        assert!(tracker.should_run_at(t_due, true, &policy));
        tracker.record_ran(t_due);

        // Severe byte growth (>= max_total_bytes / 4) uses SEVERE_COOLDOWN (60s), still not per-save.
        tracker.record_capture(150 * 1024 * 1024);
        assert!(!tracker.should_run_at(t_due + Duration::from_secs(30), true, &policy));
        assert!(tracker.should_run_at(
            t_due + worker::AutoRetentionTracker::SEVERE_COOLDOWN,
            true,
            &policy
        ));
    }

    #[test]
    fn tick_timed_backups_skips_unedited_loaded_tabs_and_autosave_cooldown_covered_tabs() {
        let env = crate::test_env::TestEnv::new("bc-skip-unedited-and-autosave");
        let ctx = egui::Context::default();
        let mut prefs = UiPrefs::default();
        prefs.backup_enabled = true;
        prefs.backup_on_save = true;
        prefs.backup_interval_secs = 300;
        prefs.autosave = true;

        let path = env.path("opened_clean.xlsx");
        let doc_id = doc_id_for_path(&path);
        let seed_wb = make_book(8, "initial-on-disk");
        sheetcore::xlsx::save_atomic(&path, &seed_wb).unwrap();

        // 1. Completely unedited cleanly loaded workbook must NEVER trigger CaptureWorkbook at T=5m.
        let mut loaded_wb = sheetcore::xlsx::load(&path).unwrap();
        assert!(!loaded_wb.dirty && loaded_wb.package_digest_for_current_path().is_some());
        let mut state = BackupCenterState::default();
        state.rewind_timed_tick_for_test(Duration::from_secs(600));
        let clean_cands = vec![TimedBackupCandidate {
            doc_uid: 701,
            title: "opened_clean.xlsx".into(),
            wb: &loaded_wb,
            opening_or_saving: false,
        }];
        state.tick_timed_backups(&ctx, &prefs, true, false, false, &clean_cands);
        assert!(
            !state.is_busy(),
            "completely unedited loaded workbook must not fire CaptureWorkbook"
        );
        assert!(
            storage_root()
                .map(|r| Vault::open(r).unwrap().list_snapshots(&doc_id).unwrap().is_empty())
                .unwrap_or(true)
        );

        // 2. Autosave #1 runs PostSave; subsequent throttled autosave #2 + continuous dirty edit
        //    within cooldown must NOT trigger redundant CaptureWorkbook from tick_timed_backups.
        loaded_wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("autosave-1".into()),
                formula: None,
            },
        );
        let r1 = sheetcore::xlsx::save_atomic_with_receipt(&path, &loaded_wb).unwrap();
        r1.adopt_document(&mut loaded_wb, &path, true);
        let fp1 = workbook_fingerprint(&loaded_wb);
        state.on_doc_saved_with_options(
            Some(&ctx),
            701,
            Some(path.clone()),
            path.clone(),
            &prefs,
            true,
            sheetcore::backup::vault::local_package_source_for_path(&loaded_wb, &path),
            Some(fp1),
        );
        wait_idle(&mut state, &ctx, &prefs);
        let vault = Vault::open(storage_root().unwrap()).unwrap();
        assert_eq!(vault.list_snapshots(&doc_id).unwrap().len(), 1);

        // Edit & simulate Autosave #2 throttled by cooldown (with saved_fp=Some(fp2)).
        loaded_wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("autosave-2".into()),
                formula: None,
            },
        );
        let r2 = sheetcore::xlsx::save_atomic_with_receipt(&path, &loaded_wb).unwrap();
        r2.adopt_document(&mut loaded_wb, &path, true);
        let fp2 = workbook_fingerprint(&loaded_wb);
        state.on_doc_saved_with_options(
            Some(&ctx),
            701,
            Some(path.clone()),
            path.clone(),
            &prefs,
            true,
            sheetcore::backup::vault::local_package_source_for_path(&loaded_wb, &path),
            Some(fp2),
        );
        assert!(!state.is_busy(), "throttled autosave should enqueue 0 jobs");
        assert_eq!(
            state.last_captured_fp_for_test(701),
            Some(fp2),
            "throttled clean autosave must sync last_captured_fp"
        );

        // Even if a newer edit immediately marks dirty during the PostSave cooldown window,
        // tick_timed_backups must skip redundant CaptureWorkbook while cooldown covers it.
        let mut editing_wb = loaded_wb.clone();
        editing_wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("mid-edit-during-cooldown".into()),
                formula: None,
            },
        );
        editing_wb.dirty = true;
        state.rewind_timed_tick_for_test(Duration::from_secs(600));
        let cooldown_cands = vec![TimedBackupCandidate {
            doc_uid: 701,
            title: "opened_clean.xlsx".into(),
            wb: &editing_wb,
            opening_or_saving: false,
        }];
        state.tick_timed_backups(&ctx, &prefs, true, false, false, &cooldown_cands);
        assert!(
            !state.is_busy(),
            "tick_timed_backups must skip redundant CaptureWorkbook while PostSave cooldown is active"
        );

        // After cooldown expires, the clean post-autosave `loaded_wb` STILL skips (fp2 synced)!
        state.rewind_post_save_cooldown_for_test(&doc_id, Duration::from_secs(600));
        state.rewind_timed_tick_for_test(Duration::from_secs(600));
        let post_cooldown_clean = vec![TimedBackupCandidate {
            doc_uid: 701,
            title: "opened_clean.xlsx".into(),
            wb: &loaded_wb,
            opening_or_saving: false,
        }];
        state.tick_timed_backups(&ctx, &prefs, true, false, false, &post_cooldown_clean);
        assert!(
            !state.is_busy(),
            "clean post-autosave workbook must not redundantly CaptureWorkbook after cooldown"
        );
        assert_eq!(vault.list_snapshots(&doc_id).unwrap().len(), 1);

        // 3. Still fires normally for: (a) untitled workbooks, (b) backup_on_save == false,
        //    and (c) edited dirty workbooks once autosave is off / cooldown expired!
        let untitled = make_book(5, "untitled-draft");
        state.rewind_timed_tick_for_test(Duration::from_secs(600));
        let untitled_cands = vec![TimedBackupCandidate {
            doc_uid: 702,
            title: "未命名".into(),
            wb: &untitled,
            opening_or_saving: false,
        }];
        state.tick_timed_backups(&ctx, &prefs, true, false, false, &untitled_cands);
        assert!(
            state.is_busy(),
            "untitled workbook must still capture timed backups when autosave is on"
        );
        wait_idle(&mut state, &ctx, &prefs);
        assert_eq!(
            vault
                .list_snapshots(&state.doc_key_and_id(702, None).1)
                .unwrap()
                .len(),
            1
        );

        let mut prefs_no_bos = prefs.clone();
        prefs_no_bos.backup_on_save = false;
        state.rewind_timed_tick_for_test(Duration::from_secs(600));
        let dirty_cands = vec![TimedBackupCandidate {
            doc_uid: 701,
            title: "opened_clean.xlsx".into(),
            wb: &editing_wb,
            opening_or_saving: false,
        }];
        state.tick_timed_backups(&ctx, &prefs_no_bos, true, false, false, &dirty_cands);
        assert!(
            state.is_busy(),
            "tick_timed_backups must fire normally when backup_on_save is false"
        );
        wait_idle(&mut state, &ctx, &prefs_no_bos);
        assert_eq!(vault.list_snapshots(&doc_id).unwrap().len(), 2);
    }

    #[test]
    fn pre_slim_backup_pairs_by_capture_id_against_inflight_timed_and_cancelled_captures() {
        let _env = crate::test_env::TestEnv::new("bc-pre-slim-capture-id-race");
        let ctx = egui::Context::default();
        let mut prefs = UiPrefs::default();
        prefs.backup_enabled = true;
        prefs.backup_interval_secs = 60;

        let doc_uid = 901u64;
        let wb_v1 = make_book(3, "before-edit-v1");
        let wb_v2 = make_book(3, "after-edit-v2");

        let mut state = BackupCenterState::default();
        let doc_id = state.doc_key_and_id(doc_uid, None).1;
        state.set_worker_paused_for_test(Some(&ctx), true);

        // 1. In-flight timed backup for doc_uid=901 captures V1.
        state.rewind_timed_tick_for_test(Duration::from_secs(120));
        let cands = vec![TimedBackupCandidate {
            doc_uid,
            title: "race.xlsx".into(),
            wb: &wb_v1,
            opening_or_saving: false,
        }];
        state.tick_timed_backups(&ctx, &prefs, true, false, false, &cands);
        assert_eq!(state.pending_job_count_for_test(), 1);
        assert!(state.inflight_capture_uids.contains(&doc_uid));

        // 2. While timed V1 is still in flight, user edits to V2 and triggers pre-slim backup.
        assert!(state.trigger_pre_slim_backup(
            Some(&ctx),
            doc_uid,
            "race.xlsx".into(),
            &wb_v2,
            &prefs,
        ));
        assert_eq!(state.pending_job_count_for_test(), 2);
        assert!(state.pending_pre_slim.contains_key(&doc_uid));

        // 3. Unpause worker: V1 finishes first, V2 finishes second.
        //    V1 MUST NOT steal `pending_pre_slim` and V2 MUST NOT emit a manual-backup toast.
        state.set_worker_paused_for_test(Some(&ctx), false);
        let mut effects = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        while state.is_busy() {
            effects.extend(state.poll_worker(Some(&ctx), None, None, &prefs));
            assert!(Instant::now() < deadline, "worker did not finish in time");
            std::thread::sleep(Duration::from_millis(5));
        }

        let receipt = state
            .take_pre_slim_backup_outcome(doc_uid)
            .expect("pre-slim backup receipt must be recorded")
            .expect("pre-slim backup must succeed");
        let no_manual_toast = effects.iter().all(|ef| {
            !matches!(ef, BackupHostEffect::StatusMessage(msg) if msg.contains("手动备份"))
        });
        assert!(
            no_manual_toast,
            "pre-slim backup must not emit spurious manual backup status toast"
        );

        let root = storage_root().expect("TestEnv backup root");
        let vault = Vault::open(root).unwrap();
        let snaps = vault.list_snapshots(&doc_id).unwrap();
        assert_eq!(snaps.len(), 2, "expected timed V1 + pre-slim V2 snapshots");
        let pre_snap = snaps
            .iter()
            .find(|s| s.snap_id == receipt.receipt.snap_id)
            .expect("receipt snap_id must exist in vault");
        assert_eq!(
            pre_snap.trigger,
            BackupTrigger::PreRestore,
            "pre-slim outcome must pair with the PreRestore V2 snapshot, not the earlier timed V1 snapshot"
        );
        let mat_pre = vault
            .materialize_to_temp(&doc_id, &receipt.receipt.snap_id)
            .unwrap();
        let loaded_pre = sheetcore::xlsx::load(mat_pre.path()).unwrap();
        assert_eq!(
            loaded_pre.sheets[0].value(0, 0),
            sheetcore::Value::Text("after-edit-v2".into()),
            "pre-slim receipt must point to post-edit V2 contents, not stale V1"
        );

        // 4. Cancel an in-flight pre-slim backup (V3) and immediately re-trigger (V4):
        //    V3 must not satisfy V4's outcome and must not emit a bogus manual-backup toast.
        let wb_v3 = make_book(3, "cancelled-v3");
        let wb_v4 = make_book(3, "final-v4");
        state.set_worker_paused_for_test(Some(&ctx), true);
        assert!(state.trigger_pre_slim_backup(
            Some(&ctx),
            doc_uid,
            "race.xlsx".into(),
            &wb_v3,
            &prefs,
        ));
        state.clear_pre_slim_backup(doc_uid);
        assert!(state.trigger_pre_slim_backup(
            Some(&ctx),
            doc_uid,
            "race.xlsx".into(),
            &wb_v4,
            &prefs,
        ));
        state.set_worker_paused_for_test(Some(&ctx), false);
        let mut effects2 = Vec::new();
        let deadline2 = Instant::now() + Duration::from_secs(15);
        while state.is_busy() {
            effects2.extend(state.poll_worker(Some(&ctx), None, None, &prefs));
            assert!(Instant::now() < deadline2, "worker did not finish in time");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            effects2.iter().all(|ef| {
                !matches!(ef, BackupHostEffect::StatusMessage(msg) if msg.contains("手动备份"))
            }),
            "cancelled pre-slim capture must not emit manual backup toast"
        );
        let receipt4 = state
            .take_pre_slim_backup_outcome(doc_uid)
            .expect("second pre-slim backup outcome must arrive")
            .expect("second pre-slim backup must succeed");
        let mat_v4 = vault
            .materialize_to_temp(&doc_id, &receipt4.receipt.snap_id)
            .unwrap();
        let loaded_v4 = sheetcore::xlsx::load(mat_v4.path()).unwrap();
        assert_eq!(
            loaded_v4.sheets[0].value(0, 0),
            sheetcore::Value::Text("final-v4".into()),
            "re-triggered pre-slim backup must resolve to V4, not cancelled V3"
        );
    }
}

#[cfg(test)]
#[path = "m5p2c_m_backup.rs"]
mod m5p2c_m;

#[cfg(test)]
mod m5p3b_tests {
    use super::*;
    use crate::SheetApp;
    use crate::doc_session::TabSlot;
    use crate::test_env::TestEnv;
    use sheetcore::backup::vault::{CaptureFileRequest, Vault};
    use sheetcore::{Cell, Value};
    use std::io::Write as _;

    fn incompressible_bytes(len: usize, seed: u64) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut state = seed;
        for b in &mut out {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (state >> 33) as u8;
        }
        out
    }

    fn recv_worker_result(worker: &BackupWorker) -> BackupWorkerResult {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let mut results = worker.drain_results();
            if !results.is_empty() {
                return results.remove(0);
            }
            assert!(
                Instant::now() < deadline,
                "backup worker result timed out"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_for_open(app: &mut SheetApp) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while (app.tasks.open_rx.is_some()
            || app.workspace.tabs.iter().any(|t| {
                matches!(t, TabSlot::Parked(doc) if doc.core.tasks.open_rx.is_some())
            }))
            && Instant::now() < deadline
        {
            app.poll_open();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.tasks.open_rx.is_none(), "open did not finish");
    }

    fn settle_app(app: &mut SheetApp, ctx: &egui::Context) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            app.poll_save();
            app.tick_backup_center(ctx);
            if !app.has_pending_save() && !app.app.backup_center.is_busy() {
                break;
            }
            assert!(Instant::now() < deadline, "app save/backup did not settle");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            app.app.backup_center.last_backup_error.is_none(),
            "unexpected backup error: {:?}",
            app.app.backup_center.last_backup_error
        );
    }

    // ========================================================================
    // #836 — Pinned-over-quota warning tracks actual deduplicated pinned bytes
    //        across quota changes, verify/rebuild, and unpinning
    // ========================================================================

    #[test]
    fn m5p3b_836_pinned_over_quota_updates_on_quota_change_and_verify_rebuild() {
        let env = TestEnv::new("m5p3b-836-pin-quota");
        let root = storage_root().expect("isolated backup root");
        let vault = Vault::open(root.clone()).unwrap();

        let low_quota = 64 * 1024u64;
        let high_quota = 512 * 1024u64;

        let capture_pinned = |name: &str, seed: u64| {
            let p = env.path(name);
            std::fs::write(&p, incompressible_bytes(48 * 1024, seed)).unwrap();
            let meta = vault
                .capture_file(CaptureFileRequest {
                    source_path: p.clone(),
                    doc_key: DocKey::Path(saved_doc_path(&p)),
                    title: name.into(),
                    original_path: Some(p),
                    ext: Some("xls".into()),
                    trigger: BackupTrigger::Manual,
                    note: String::new(),
                    is_unsigned_draft: false,
                    load_incomplete: false,
                    sheet_names: Vec::new(),
                })
                .unwrap()
                .meta()
                .clone();
            vault.set_pinned(&meta.doc_id, &meta.snap_id, true).unwrap()
        };

        let m1 = capture_pinned("pinned-1.xls", 0x1111_2222_3333_4444);
        let m2 = capture_pinned("pinned-2.xls", 0x9999_AAAA_BBBB_CCCC);

        // 1. Enforce retention under low quota (64 KiB < ~96 KiB pinned): over quota.
        let low_policy = RetentionPolicy {
            max_versions_per_doc: 50,
            max_age_days: 30,
            max_total_bytes: low_quota,
        };
        let high_policy = RetentionPolicy {
            max_versions_per_doc: 50,
            max_age_days: 30,
            max_total_bytes: high_quota,
        };
        let rep = vault.enforce_retention(&low_policy).unwrap();
        assert!(rep.pinned_exceeds_quota);
        assert!(
            rep.remaining_stored_bytes > low_quota && rep.remaining_stored_bytes < high_quota,
            "stored={} must lie between low={low_quota} and high={high_quota}",
            rep.remaining_stored_bytes
        );

        let worker = BackupWorker::spawn(root, None);
        let refresh_usage = |generation: u64, policy: RetentionPolicy| -> VaultUsageView {
            assert!(worker.send(BackupWorkerCmd::RefreshCatalog {
                generation,
                active_doc_id: None,
                active_path: None,
                selected_doc_id: None,
                policy,
            }));
            match recv_worker_result(&worker) {
                BackupWorkerResult::CatalogLoaded { usage, .. } => usage,
                _ => panic!("expected CatalogLoaded"),
            }
        };

        // 2. Raising quota above pinned stored bytes must clear `pinned_exceeds_quota`.
        let usage_high = refresh_usage(1, high_policy);
        assert_eq!(usage_high.pinned_count, 2);
        assert!(
            !usage_high.pinned_exceeds_quota,
            "raising quota to {high_quota} (> {} stored) must clear pinned_exceeds_quota",
            usage_high.total_stored_bytes
        );

        // 3. Running verify & rebuild under low quota must NOT invert `pinned_exceeds_quota` to false.
        assert!(worker.send(BackupWorkerCmd::VerifyAndRebuildCatalog));
        match recv_worker_result(&worker) {
            BackupWorkerResult::VerifyRebuildDone { result } => {
                assert!(result.is_ok(), "verify/rebuild failed: {result:?}");
            }
            _ => panic!("expected VerifyRebuildDone"),
        }
        let usage_low_after_verify = refresh_usage(2, low_policy.clone());
        assert_eq!(usage_low_after_verify.pinned_count, 2);
        assert!(
            usage_low_after_verify.pinned_exceeds_quota,
            "after verify/rebuild under low quota {low_quota} (< {} pinned stored), pinned_exceeds_quota must remain true",
            usage_low_after_verify.total_stored_bytes
        );

        // 4. Unpinning one snapshot brings pinned bytes (~48 KiB) below low quota (64 KiB)
        //    even though total stored bytes (~96 KiB) still exceed 64 KiB.
        let _ = vault.set_pinned(&m2.doc_id, &m2.snap_id, false).unwrap();
        let _ = &m1;
        let usage_mixed = refresh_usage(3, low_policy);
        assert_eq!(usage_mixed.pinned_count, 1);
        assert!(
            !usage_mixed.pinned_exceeds_quota,
            "unpinning down to ~48 KiB pinned (<= {low_quota}) must clear pinned_exceeds_quota even with ~96 KiB total"
        );
    }

    // ========================================================================
    // #1638 — Backup settings tab and repeated views must not stat/open
    //         recovery draft files on disk every frame
    // ========================================================================

    #[test]
    fn m5p3b_1638_backup_settings_and_cached_views_avoid_per_frame_recovery_disk_io() {
        let _env = TestEnv::new("m5p3b-1638-settings-io");
        let prefs = UiPrefs::default();

        // Draft 1: password-encrypted recovery draft.
        let mut enc_wb = Workbook::new_blank();
        enc_wb.encryption = Some(sheetcore::crypto::EncryptionSettings {
            password: "secret-1638".into(),
            spin: 1000,
        });
        enc_wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(1638.0),
                formula: None,
            },
        );
        let mut enc_entry = crate::recovery::build_entry(1638, "enc-draft.xlsx", None, false);
        enc_entry.pid = 0;
        enc_entry.token = crate::recovery::make_token(0, 1638);
        crate::recovery::write_recovery_snapshot(&enc_entry, &enc_wb).unwrap();

        // Draft 2: plain recovery draft.
        let mut plain_wb = Workbook::new_blank();
        plain_wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(42.0),
                formula: None,
            },
        );
        let mut plain_entry = crate::recovery::build_entry(1639, "plain-draft.xlsx", None, false);
        plain_entry.pid = 0;
        plain_entry.token = crate::recovery::make_token(0, 1639);
        crate::recovery::write_recovery_snapshot(&plain_entry, &plain_wb).unwrap();

        // 1. Background scan populates orphan list (and should cache size & encryption state).
        let orphans = crate::recovery::scan_orphaned_entries();
        assert_eq!(orphans.len(), 2);
        let orig_enc_len = std::fs::metadata(enc_entry.snapshot_path()).unwrap().len();
        let orig_plain_len = std::fs::metadata(plain_entry.snapshot_path()).unwrap().len();

        // Mutate plain draft size on disk and hold an exclusive handle on the encrypted draft
        // so any per-frame UI-thread `metadata()` / `needs_password()` disk probe is exposed.
        std::fs::OpenOptions::new()
            .append(true)
            .open(plain_entry.snapshot_path())
            .unwrap()
            .write_all(&[0u8; 256])
            .unwrap();
        #[cfg(windows)]
        let _exclusive_enc_lock = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(enc_entry.snapshot_path())
                .unwrap()
        };

        let mut state = BackupCenterState::default();
        state.open = true;
        state.ui_state.active_tab = BackupCenterTab::Settings;

        let active = ActiveDocContext {
            has_active_doc: false,
            version: RestoreVersion {
                doc_uid: 1,
                wb_epoch: 1,
                doc_gen: 0,
            },
            title: String::new(),
            path: None,
            is_collab: false,
            is_busy: false,
            is_signed: false,
            requires_modify_password: false,
            is_encrypted: false,
            lacks_local_open_password: false,
            crash_orphans: &orphans,
            prefs: &prefs,
        };

        let settings_view = state.build_view(&active, None);
        assert_eq!(settings_view.crash_drafts.len(), 2);
        let settings_plain = settings_view
            .crash_drafts
            .iter()
            .find(|d| d.token == plain_entry.token)
            .unwrap();
        assert_ne!(
            settings_plain.size_bytes,
            orig_plain_len + 256,
            "Settings tab build_view must not re-stat recovery draft files on disk every frame"
        );

        state.ui_state.active_tab = BackupCenterTab::CrashRecovery;
        let crash_view = state.build_view(&active, None);
        let crash_enc = crash_view
            .crash_drafts
            .iter()
            .find(|d| d.token == enc_entry.token)
            .unwrap();
        assert!(
            crash_enc.is_encrypted,
            "CrashRecovery build_view must reuse scan-cached encryption state instead of re-opening file on UI thread"
        );
        assert_eq!(crash_enc.size_bytes, orig_enc_len);
        let crash_plain = crash_view
            .crash_drafts
            .iter()
            .find(|d| d.token == plain_entry.token)
            .unwrap();
        assert_eq!(crash_plain.size_bytes, orig_plain_len);

        // 2. Unscanned entry on Settings tab must never trigger synchronous disk stat.
        let mut unscanned = crate::recovery::build_entry(1640, "unscanned.xlsx", None, false);
        unscanned.pid = 0;
        unscanned.token = crate::recovery::make_token(0, 1640);
        crate::recovery::write_recovery_snapshot(&unscanned, &plain_wb).unwrap();
        let unscanned_slice = [unscanned];
        let active_unscanned = ActiveDocContext {
            crash_orphans: &unscanned_slice,
            ..active
        };
        state.ui_state.active_tab = BackupCenterTab::Settings;
        let view_unscanned = state.build_view(&active_unscanned, None);
        assert_eq!(view_unscanned.crash_drafts.len(), 1);
        assert_eq!(
            view_unscanned.crash_drafts[0].size_bytes, 0,
            "Settings tab must not stat an uncached recovery draft synchronously on the UI thread"
        );
    }

    // ========================================================================
    // #1639 — Backup center evicts per-doc UID state on close (without late
    //         worker resurrection) and prunes expired post-save cooldown keys
    // ========================================================================

    #[test]
    fn m5p3b_1639_backup_center_evicts_closed_doc_uids_and_expired_post_save_cooldowns() {
        let env = TestEnv::new("m5p3b-1639-bc-retain");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.prefs.autorecover = false;
        app.app.prefs.backup_enabled = true;
        app.app.prefs.backup_on_save = true;
        app.app.prefs.backup_interval_secs = 300;
        app.app.autosave = false;
        app.doc.collab.auto_share = false;

        let mut saved_doc_ids = Vec::new();
        for i in 1..=4u32 {
            let path = env.path(&format!("retain-{i}.xlsx"));
            let mut wb = Workbook::new_blank();
            wb.sheets[0].set(
                0,
                0,
                Cell {
                    value: Value::Number(f64::from(i)),
                    formula: None,
                },
            );
            sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

            app.open_path(path.clone());
            wait_for_open(&mut app);
            settle_app(&mut app, &ctx);
            assert!(app.workspace.has_open_workbook);
            let uid = app.doc_uid;

            // Edit, run timed backup (populates `last_timed_attempt_at` & `last_captured_fp`),
            // then save (populates `last_post_save_at`).
            app.begin_edit(Some(format!("{}", 100 + i)));
            assert!(app.commit_edit(None));
            app.app
                .backup_center
                .rewind_timed_tick_for_test(Duration::from_secs(450));
            settle_app(&mut app, &ctx);
            assert!(
                app.app
                    .backup_center
                    .last_timed_attempt_at
                    .contains_key(&uid),
                "timed backup should record attempt timestamp while doc is open"
            );

            app.save(false);
            settle_app(&mut app, &ctx);
            saved_doc_ids.push(saved_doc_id_for_path(&path));

            let idx = app.workspace.active_tab;
            app.request_close_tab(idx);
            settle_app(&mut app, &ctx);
            assert!(!app.workspace.has_open_workbook);
        }

        // 1. All closed document UIDs must be evicted from per-doc scheduling maps.
        assert!(
            app.app.backup_center.last_captured_fp.is_empty(),
            "closed doc UIDs must be evicted from last_captured_fp, retained={}",
            app.app.backup_center.last_captured_fp.len()
        );
        assert!(
            app.app.backup_center.last_timed_attempt_at.is_empty(),
            "closed doc UIDs must be evicted from last_timed_attempt_at, retained={}",
            app.app.backup_center.last_timed_attempt_at.len()
        );
        assert!(app.app.backup_center.recovered_drafts.is_empty());
        assert!(app.app.backup_center.edit_revisions.is_empty());
        assert!(app.app.backup_center.badges.is_empty());

        // 2. Late completion of an in-flight capture after closing its tab must not resurrect UID.
        let p1 = env.path("retain-1.xlsx");
        app.open_path(p1);
        wait_for_open(&mut app);
        let late_uid = app.doc_uid;
        app.app
            .backup_center
            .set_worker_paused_for_test(Some(&ctx), true);
        app.trigger_manual_backup_now(String::new());
        assert!(app.app.backup_center.is_busy());
        app.force_close_tab(app.workspace.active_tab);
        assert!(!app.workspace.has_open_workbook);
        app.app
            .backup_center
            .set_worker_paused_for_test(Some(&ctx), false);
        settle_app(&mut app, &ctx);
        assert!(
            !app.app
                .backup_center
                .last_captured_fp
                .contains_key(&late_uid),
            "late worker completion for an already-closed doc must not resurrect its UID in last_captured_fp"
        );

        // 3. Expired `last_post_save_at` path cooldown entries must be pruned automatically.
        for doc_id in &saved_doc_ids {
            app.app
                .backup_center
                .rewind_post_save_cooldown_for_test(doc_id, Duration::from_secs(360));
        }
        app.tick_backup_center(&ctx);
        assert!(
            app.app.backup_center.last_post_save_at.is_empty(),
            "expired post-save cooldown keys must be pruned, retained={}",
            app.app.backup_center.last_post_save_at.len()
        );
    }
}
