//! 纯 UI 视图模型与动作契约（CELLAN 本地备份中心）。
//!
//! 本模块与运行时解耦：不包含任何工作簿、工作表、撤销栈、协同网络或应用状态引用，
//! 仅承载渲染所需的只读 DTO、界面局部交互状态与 `BackupCenterAction` 指令。

use std::path::PathBuf;

/// 本地备份中心顶部标签页。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum BackupCenterTab {
    #[default]
    CurrentDoc,
    AllBackups,
    CrashRecovery,
    Settings,
}

impl BackupCenterTab {
    pub const ALL: [Self; 4] = [
        Self::CurrentDoc,
        Self::AllBackups,
        Self::CrashRecovery,
        Self::Settings,
    ];

    pub fn as_index(self) -> u8 {
        match self {
            Self::CurrentDoc => 0,
            Self::AllBackups => 1,
            Self::CrashRecovery => 2,
            Self::Settings => 3,
        }
    }

    pub fn from_index(idx: u8) -> Self {
        match idx {
            0 => Self::CurrentDoc,
            1 => Self::AllBackups,
            2 => Self::CrashRecovery,
            _ => Self::Settings,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::CurrentDoc => crate::i18n::pick("当前文档", "Current workbook"),
            Self::AllBackups => crate::i18n::pick("全部备份", "All backups"),
            Self::CrashRecovery => crate::i18n::pick("异常恢复", "Recovery"),
            Self::Settings => crate::i18n::pick("备份设置", "Backup settings"),
        }
    }
}

/// 「全部备份」文档列表筛选条件。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum BackupDocFilter {
    #[default]
    All,
    Pinned,
    Untitled,
    MissingOriginal,
}

impl BackupDocFilter {
    pub const ALL: [Self; 4] = [
        Self::All,
        Self::Pinned,
        Self::Untitled,
        Self::MissingOriginal,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => crate::i18n::pick("全部", "All"),
            Self::Pinned => crate::i18n::pick("已收藏", "Pinned"),
            Self::Untitled => crate::i18n::pick("未命名", "Untitled"),
            Self::MissingOriginal => crate::i18n::pick("原文件已移动或删除", "Original moved or deleted"),
        }
    }
}

/// 历史快照触发来源分类。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum SnapshotTriggerKind {
    #[default]
    Manual,
    TimedIncremental,
    PreSave,
    PostSave,
    PreRestore,
    AutoRecover,
    LegacyVersion,
}

impl SnapshotTriggerKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => crate::i18n::pick("手动备份", "Manual"),
            Self::TimedIncremental => crate::i18n::pick("定时增量", "Scheduled"),
            Self::PreSave => crate::i18n::pick("保存前", "Before save"),
            Self::PostSave => crate::i18n::pick("保存后", "After save"),
            Self::PreRestore => crate::i18n::pick("恢复前保护", "Before restore"),
            Self::AutoRecover => crate::i18n::pick("自动恢复", "AutoRecover"),
            Self::LegacyVersion => crate::i18n::pick("历史版本", "Legacy"),
        }
    }
}

/// 备份目录中的单个文档汇总条目。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct BackupDocItem {
    pub doc_id: String,
    pub title: String,
    pub original_path: Option<String>,
    pub path_exists: bool,
    pub is_untitled: bool,
    pub is_active: bool,
    pub ext: String,
    pub latest_time_label: String,
    pub latest_unix_ms: u64,
    pub snapshot_count: usize,
    pub pinned_count: usize,
    pub latest_logical_bytes: u64,
    pub total_added_bytes: u64,
}

/// 单个历史快照视图条目（包含增量体积、加密/签名标记与旧版只读桥接信息）。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct BackupSnapshotItem {
    pub doc_id: String,
    pub snap_id: String,
    pub title: String,
    pub ext: String,
    pub trigger: SnapshotTriggerKind,
    pub created_unix_ms: u64,
    pub time_label: String,
    pub pinned: bool,
    pub note: String,
    pub logical_bytes: u64,
    pub added_bytes: u64,
    pub is_encrypted: bool,
    pub is_signed: bool,
    pub is_unsigned_draft: bool,
    pub load_incomplete: bool,
    pub sheet_count: usize,
    pub sheet_names: Vec<String>,
    pub requires_copy_for_path: bool,
    pub is_legacy_clv: bool,
    pub legacy_path: Option<PathBuf>,
    pub corrupted: bool,
}

/// 异常退出遗留草稿条目。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct CrashDraftItem {
    pub token: String,
    pub backup_draft_id: Option<u128>,
    pub ext: String,
    pub title: String,
    pub original_path: Option<String>,
    pub saved_time_label: String,
    pub saved_unix_secs: u64,
    pub size_bytes: u64,
    pub is_encrypted: bool,
}

/// 快照内联 6×5 表格预览数据（单元格文本由运行时经 `format_cell_display` 预格式化）。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct PreviewGridData {
    pub doc_id: String,
    pub snap_id: String,
    pub sheet_names: Vec<String>,
    pub active_sheet: String,
    /// 预览起始行号（1-based；为 0 时按第 1 行展示）。
    pub start_row: u32,
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub loading: bool,
    pub needs_password: bool,
    pub error: Option<String>,
}

/// 本地备份库存储与去重统计摘要。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct VaultUsageView {
    pub doc_count: usize,
    pub snapshot_count: usize,
    pub pinned_count: usize,
    pub total_logical_bytes: u64,
    pub total_stored_bytes: u64,
    pub dedup_saved_bytes: u64,
    pub quota_bytes: u64,
    pub pinned_exceeds_quota: bool,
    pub backup_dir_display: String,
}

impl VaultUsageView {
    /// 去重节省百分比（0.0..=100.0）。
    pub fn dedup_saved_percent(&self) -> f32 {
        if self.total_logical_bytes == 0 {
            return 0.0;
        }
        let saved = self
            .dedup_saved_bytes
            .min(self.total_logical_bytes);
        ((saved as f64 / self.total_logical_bytes as f64) * 100.0)
            .clamp(0.0, 100.0) as f32
    }

    /// 已用物理空间占配额比例（0.0..=1.0）。
    pub fn quota_usage_ratio(&self) -> f32 {
        if self.quota_bytes == 0 {
            return 0.0;
        }
        (self.total_stored_bytes as f64 / self.quota_bytes as f64).clamp(0.0, 1.0) as f32
    }
}

/// 本地增量备份与异常恢复设置视图。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackupSettingsView {
    pub enabled: bool,
    pub interval_secs: u64,
    pub on_save: bool,
    pub max_mb: u32,
    pub max_versions_per_doc: usize,
    pub retain_days: u32,
    pub autorecover_enabled: bool,
    pub autorecover_secs: u64,
}

impl Default for BackupSettingsView {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 300,
            on_save: true,
            max_mb: 1024,
            max_versions_per_doc: 50,
            retain_days: 30,
            autorecover_enabled: true,
            autorecover_secs: 60,
        }
    }
}

/// 传入纯渲染层的本地备份中心只读完整快照。
#[derive(Clone, Debug, Default)]
pub struct BackupCenterView {
    pub open: bool,
    pub has_active_doc: bool,
    pub active_doc_id: Option<String>,
    pub active_doc_title: String,
    pub active_doc_path_ext: Option<String>,
    pub active_doc_is_collab: bool,
    pub active_doc_busy: bool,
    pub active_doc_is_signed: bool,
    pub active_doc_requires_modify_password: bool,
    pub active_doc_is_encrypted: bool,
    pub active_doc_lacks_local_open_password: bool,
    pub backup_in_progress: bool,
    pub status_message: Option<(String, bool)>,
    pub docs: Vec<BackupDocItem>,
    pub current_doc_snapshots: Vec<BackupSnapshotItem>,
    pub selected_doc_snapshots: Vec<BackupSnapshotItem>,
    pub crash_drafts: Vec<CrashDraftItem>,
    pub preview: Option<PreviewGridData>,
    pub usage: VaultUsageView,
    pub settings: BackupSettingsView,
}

/// 本地备份中心纯界面局部交互状态（无任何业务持久态）。
#[derive(Clone, Debug, Default)]
pub struct BackupCenterUiState {
    pub active_tab: BackupCenterTab,
    pub search_query: String,
    /// 从主页定位时精确限定工作簿；用户编辑搜索词后恢复普通包含查询。
    pub recent_search_doc: Option<String>,
    pub doc_filter: BackupDocFilter,
    pub selected_doc_id: Option<String>,
    pub selected_snap_key: Option<(String, String)>,
    pub manual_note: String,
    pub preview_password: String,
    pub crash_password: String,
    pub crash_password_token: Option<String>,
    pub confirm_delete_snap: Option<(String, String)>,
    pub confirm_restore_snap: Option<(String, String)>,
    pub confirm_delete_crash: Option<String>,
    pub(crate) confirm_clear_all_crash: crate::confirmation::PendingConfirmation<Vec<CrashDraftItem>>,
    pub confirm_cleanup_expired: bool,
}

impl BackupCenterUiState {
    /// 清除全部二次确认态。
    pub fn clear_confirmations(&mut self) {
        self.confirm_delete_snap = None;
        self.confirm_restore_snap = None;
        self.confirm_delete_crash = None;
        self.confirm_clear_all_crash.clear();
        self.confirm_cleanup_expired = false;
    }

    /// 切换标签页时清除二次确认态与异常恢复临时密码输入态。
    pub fn clear_on_tab_switch(&mut self) {
        self.clear_confirmations();
        self.crash_password.clear();
        self.crash_password_token = None;
    }

    /// 弹窗关闭时清理敏感临时密码与二次确认态。
    pub fn reset_transient(&mut self) {
        self.clear_confirmations();
        self.preview_password.clear();
        self.crash_password.clear();
        self.crash_password_token = None;
    }
}

/// 界面发往运行时的动作指令。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackupCenterAction {
    Close,
    SelectTab(BackupCenterTab),
    SelectDoc(String),
    RequestPreview {
        doc_id: String,
        snap_id: String,
        password: Option<String>,
    },
    ManualBackup {
        note: String,
    },
    OpenAsNewTab {
        doc_id: String,
        snap_id: String,
        is_legacy_clv: bool,
        legacy_path: Option<PathBuf>,
    },
    RestoreToCurrentDoc {
        doc_id: String,
        snap_id: String,
    },
    ExportSnapshot {
        doc_id: String,
        snap_id: String,
        is_legacy_clv: bool,
        legacy_path: Option<PathBuf>,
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
    RecoverCrashDraft {
        token: String,
        password: Option<String>,
    },
    ExportCrashDraft {
        token: String,
    },
    DeleteCrashDraft {
        token: String,
    },
    ClearAllCrashDrafts(Vec<CrashDraftItem>),
    UpdateSettings(BackupSettingsView),
    CleanupExpired,
    VerifyAndRebuildCatalog,
    OpenBackupFolder,
    Refresh,
}

/// 面向用户的紧凑字节大小格式化。
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else if (bytes as f64) < GB {
        format!("{:.2} MB", bytes as f64 / MB)
    } else {
        format!("{:.2} GB", bytes as f64 / GB)
    }
}
