//! 应用级、工作区、编辑会话、剪贴板、查找任务、网格交互、界面 Chrome、对话框、渲染缓存与测试探针状态域。
//!
//! 本模块按生命周期收敛原本平铺在顶层的 423 个非核心字段为 10 个独立子结构体：
//! - 全部字段保持原生直接路径访问（禁止 `DerefMut` 包装，完整保留 Rust 字段级 split-borrow）；
//! - 每个单文档敏感域自带 `on_doc_switch_reset` / `close_doc_bound_on_switch` / `invalidate_on_doc_switch` 生命周期钩子；
//! - 本模块生产代码对宿主应用结构体完全不可见（0 反向耦合）。

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use eframe::egui::{self, Pos2, Rect, Vec2};

use crate::border_brush::{BorderBrush, BorderHit};
use crate::cell_images;
use crate::clipboard::{self, Clip, LastPasteState};
use crate::comments_panel;
use crate::csv_import::{self, CsvDlg};
use crate::diagnostic_cache;
use crate::doc_session::TabSlot;
use crate::doc_tab_menu::DocTabMenuState;
use crate::document_sign_ui;
use crate::error_opts::ErrorCheckOptions;
use crate::files::FileTree;
use crate::find_navigation;
use crate::grid;
use crate::grid_render_cache;
use crate::image_cache::ImgCache;
use crate::native_edit_ui;
use crate::office_clipboard;
use crate::recent;
use crate::recovery;
use crate::ribbon;
use crate::selection_stats::{StatsAcc, StatsJob, StatsKey, StatsWorker};
use crate::sheet_edit_target;
use crate::single_instance;
use crate::solver;
use crate::spark_edit::SparkDlg;
use crate::ui_prefs;
use crate::validation;
use crate::version_history;
use crate::workbook_views;
use crate::wps_data_tools;
use crate::wps_menus;
use crate::{
    A11yStep, AdvFilterDlg, AxisDrag, ChartDrag, ConsDlg, CsvExportDlg, CtxMenuState, DataDlg,
    DedupDlg, DvAlert, DvEditMeta, EvalFormulaDlg, FilterPopup, FlashDlg, FlashFillSession,
    FmtMixed, FmtState, FmtTouched, FnWizard, ForecastDlg, FormatPainter, FrameProbe,
    HomeRecentEntry, LastFillState, MergePending, NameBoxMatches, OutlineGroups, PageGeo,
    PageScaleCacheKey, PendingImageDrop, PicDrag, ProtectDlg, RepeatAction, RevisionLogWriter,
    RichDlg, SessionMonitor, SheetMoveDlg, ShiftCellsDlg, SortWarnDlg, SubtotalDlg, TbDrag,
    UpdateUiState, ViewAxesCache,
};

/// 单份受外部引用传播影响的下游工作簿可逆快照条目。
pub(crate) struct DependentXlinkRollback {
    pub(crate) dep_doc_uid: u64,
    pub(crate) link_indices: Vec<usize>,
    /// Positions and the declaration that originally owned the linked formulas.
    pub(crate) owners: Vec<(usize,String,Option<String>)>,
    pub(crate) rollback: sheetcore::xlinks::ExternalRefRollback,
}

/// 源工作簿外部引用传播历史的查找键（区分本地撤销条目 ID 与协作 RoomTx ID）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum XlinkHistoryKey {
    LocalEntry(u64),
    RoomTx(u64),
}

/// 源工作簿一次可撤销提交所对应的下游工作簿外部引用自动传播记录。
pub(crate) struct SourceXlinkHistoryEntry {
    pub(crate) key: XlinkHistoryKey,
    pub(crate) dependents: Vec<DependentXlinkRollback>,
    pub(crate) applied: bool,
    pub(crate) saved: bool,
    pub(crate) at_snapshot: Option<(u64,bool)>,
}

impl SourceXlinkHistoryEntry {
    pub(crate) fn applying(&mut self, forward: bool, saving: Option<u64>) {
        // The first transition after a save started knows what that snapshot contains.
        // A second undo/redo while the save runs must keep that same frozen value.
        if let Some(g) = saving && self.at_snapshot.is_none_or(|(old,_)| old != g) {
            self.at_snapshot = Some((g,self.applied));
        }
        self.applied = forward;
    }

    pub(crate) fn mark_saved(&mut self, generation: Option<u64>) {
        self.saved = self.at_snapshot.take().filter(|(g,_)| generation == Some(*g))
            .map_or(self.applied, |(_,state)| state);
    }
}

/// 顶部文档标签页双击内联重命名会话（按稳定 `doc_uid` 绑定，避免切页/重排/关闭时误改其他工作簿）。
#[derive(Clone, Debug)]
pub(crate) struct DocTabRenameState {
    pub(crate) doc_uid: u64,
    pub(crate) draft: String,
    pub(crate) error: Option<String>,
    pub(crate) request_focus_and_select_all: bool,
    pub(crate) opened_pass: u64,
    /// 开始输入时原路径上的那份文件。提交前核对，避免移动期间换入的另一份文件。
    pub(crate) source: Option<crate::doc_io::tabs::RenameSource>,
}

/// 1. 多标签工作区、关闭退出队列、拖放队列与多窗口视图和大表自动保存调度。
pub(crate) struct AppWorkspaceState {
    /// 标签页：与 active_tab 一一对应，Active 那个的数据在顶层与 `doc` 上
    pub(crate) tabs: Vec<TabSlot>,
    pub(crate) active_tab: usize,
    /// 是否已有用户实际打开/创建的工作簿会话（区分冷启动占位空表与已打开文档）
    pub(crate) has_open_workbook: bool,
    /// 没带文件启动时显示最近文件
    pub(crate) show_start: bool,
    /// 工作簿被整体替换/切换的全局单调递增防碰撞代次（绝不随单文档恢复）
    pub(crate) wb_epoch: u64,
    pub(crate) confirm_close_target: Option<(usize, u64)>,
    pub(crate) resume_exit_after_close_choice: bool,
    pub(crate) tab_close_confirm: Option<u64>,
    pub(crate) pending_tab_closes: Vec<u64>,
    pub(crate) close_save_error: Option<String>,
    pub(crate) save_all_before_exit: bool,
    /// 已在关闭确认框点过“保存”或正在保存中的文档 uid，避免重复弹窗
    pub(crate) close_confirmed_uids: HashSet<u64>,
    /// 整窗退出流程中遇到下一个脏标签时继续询问保存/不保存/取消
    pub(crate) prompt_next_dirty_on_exit: bool,
    pub(crate) pending_tab_switch: Option<usize>,
    /// 从首页发起协作加入、尚在等待宿主鉴权完成 (`Welcome`) 的文档 `(doc_uid, created_new_tab, prev_has_open_workbook)`
    pub(crate) pending_home_join_doc: Option<(u64, bool, bool)>,
    pub(crate) dropped_workbooks: VecDeque<PathBuf>,
    pub(crate) dropped_images: VecDeque<PendingImageDrop>,
    pub(crate) drop_waits_for_edit: bool,
    /// Look-ups of picked or dropped paths that may be on a slow share
    pub(crate) path_checks: crate::doc_io::path_checks::PathChecks,
    /// Registration of the file types that is still running
    pub(crate) association_rx: Option<Receiver<String>>,
    pub(crate) detached_canvas: bool,
    pub(crate) detached_pick: Option<((u32, u32), bool)>,
    pub(crate) workbook_windows: Vec<workbook_views::WorkbookWindow>,
    pub(crate) split_grids: HashMap<(u64, u64), workbook_views::SplitGrid>,
    /// 后台挂起标签页协作事件隔离轮询标记（防止后台事件触碰活动标签缓存/弹窗/AI）
    pub(crate) polling_parked_collab: bool,
    pub(crate) autosave_pace: crate::doc_io::save::AutosavePace,
    /// 顶部文档标签页双击内联重命名会话
    pub(crate) doc_tab_rename: Option<DocTabRenameState>,
    /// 顶部文档标签页已固定集合（按稳定 `doc_uid` 绑定；固定标签固定在左侧且受批量关闭保护）
    pub(crate) pinned_tabs: HashSet<u64>,
    /// 最近关闭的本地已保存文档路径队列（最多 20 条，供「重新打开关闭的标签页 / Ctrl+Shift+T」使用）
    pub(crate) recently_closed_tabs: VecDeque<PathBuf>,
    /// 批量关闭标签页（关闭其他/左侧/右侧/全部）的逐一确认队列
    pub(crate) batch_close_queue: VecDeque<u64>,
    /// 顶部文档标签页 / 标签栏空白区右键菜单状态
    pub(crate) doc_tab_menu: Option<DocTabMenuState>,
}

/// 非 AI 侧边栏唯一槽位标识（全应用仅允许「AI 助手」与最多 1 个此类侧边栏同时打开）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub(crate) enum RightSidebarSlot {
    Files,
    Comments,
    ChartStudio,
    ShapeStudio,
    PivotFields,
    VersionHistory,
    Recovery,
}

impl RightSidebarSlot {
    /// 供 `overlay_state_fingerprint` 使用的稳定槽位编码（0 保留给 `None`）。
    pub(crate) fn fingerprint_code(self) -> u64 {
        match self {
            Self::Files => 1,
            Self::Comments => 2,
            Self::ChartStudio => 3,
            Self::ShapeStudio => 4,
            Self::PivotFields => 5,
            Self::VersionHistory => 6,
            Self::Recovery => 7,
        }
    }

    /// 绑定当前活动文档对象的侧边栏：切文档时自动以 `CloseReason::Preempted` 收起。
    pub(crate) fn is_doc_bound(self) -> bool {
        matches!(
            self,
            Self::ChartStudio | Self::ShapeStudio | Self::PivotFields
        )
    }
}

/// 非 AI 侧边栏显式关闭原因（彻底区分用户手动关闭与被动让位）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CloseReason {
    /// 用户主动点 `×` 或功能区开关关闭：透视表记录单次抑制，离开该透视表或切文档后自动清除。
    UserDismiss,
    /// 被其它侧边栏、画布对象焦点切换、离开目标区域或切表/切文档顶掉：绝不写入 `sidebar_dismissed_id` / `dismissed_table`。
    Preempted,
}

/// 单一非 AI 侧边栏槽位容器（内部私有，强制通过 `open_non_ai_sidebar` / `close_non_ai_sidebar` 变更）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NonAiSidebarSlot(Option<RightSidebarSlot>);

impl NonAiSidebarSlot {
    #[inline]
    pub(crate) fn get(self) -> Option<RightSidebarSlot> {
        self.0
    }

    #[inline]
    pub(crate) fn is_open(self, slot: RightSidebarSlot) -> bool {
        self.0 == Some(slot)
    }

    #[inline]
    pub(crate) fn set_raw(&mut self, slot: Option<RightSidebarSlot>) -> Option<RightSidebarSlot> {
        std::mem::replace(&mut self.0, slot)
    }
}

/// 画布浮层对象唯一焦点真源（全工作表互斥：网格 / 图表 / 图片 / 矢量形状，杜绝多 Option 串扰）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum CanvasFocus {
    /// 无浮层对象选中（焦点在单元格网格上）。
    #[default]
    Grid,
    /// 选中单个图表（当前工作表 `charts` 索引）。
    Chart(usize),
    /// 选中单张浮动图片（当前工作表 `pictures` 索引）。
    Picture(usize),
    /// 选中一个或多个矢量形状/文本框（不变量：`selected` 有序去重非空，且恒包含 `primary`）。
    Shape {
        primary: usize,
        selected: Vec<usize>,
    },
    /// 「定位 → 对象」选中的多类对象（图表 / 图片 / 形状混选；不变量：各列表有序去重，
    /// 且至少含两类对象，单类对象一律收敛为上面的专用变体）。只支持整体删除与取消选中。
    Objects {
        charts: Vec<usize>,
        pictures: Vec<usize>,
        shapes: Vec<usize>,
    },
}

/// 供 `CenterChromeKey` 零分配比对的紧凑画布焦点快照。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CanvasFocusKey {
    #[default]
    Grid,
    Chart(usize),
    Picture(usize),
    Shape {
        primary: usize,
        count: usize,
    },
    Objects {
        count: usize,
    },
}

impl CanvasFocus {
    pub(crate) fn shape_single(idx: usize) -> Self {
        Self::Shape {
            primary: idx,
            selected: vec![idx],
        }
    }

    /// 规范化多选形状集合：排序去重并保证 `primary` 恒在集合内；空集自动回退为 `CanvasFocus::Grid`。
    pub(crate) fn from_shape_selection(primary: Option<usize>, mut selected: Vec<usize>) -> Self {
        if let Some(p) = primary
            && selected.is_empty()
        {
            selected.push(p);
        }
        selected.sort_unstable();
        selected.dedup();
        let chosen_primary = primary
            .filter(|p| selected.contains(p))
            .or_else(|| selected.last().copied());
        match chosen_primary {
            Some(p) => Self::Shape {
                primary: p,
                selected,
            },
            None => Self::Grid,
        }
    }

    /// 规范化多类对象选择：空集为 `Grid`，单个对象为对应专用变体，只有形状时为形状多选，
    /// 其余为 `Objects` 混选。
    pub(crate) fn from_objects(
        mut charts: Vec<usize>,
        mut pictures: Vec<usize>,
        mut shapes: Vec<usize>,
    ) -> Self {
        for v in [&mut charts, &mut pictures, &mut shapes] {
            v.sort_unstable();
            v.dedup();
        }
        match (charts.len(), pictures.len(), shapes.len()) {
            (0, 0, 0) => Self::Grid,
            (1, 0, 0) => Self::Chart(charts[0]),
            (0, 1, 0) => Self::Picture(pictures[0]),
            (0, 0, _) => Self::from_shape_selection(None, shapes),
            _ => Self::Objects {
                charts,
                pictures,
                shapes,
            },
        }
    }

    /// 混选对象集合 `(图表, 图片, 形状)`；非 `Objects` 焦点返回 `None`。
    #[inline]
    pub(crate) fn objects(&self) -> Option<(&[usize], &[usize], &[usize])> {
        match self {
            Self::Objects {
                charts,
                pictures,
                shapes,
            } => Some((charts, pictures, shapes)),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn is_grid(&self) -> bool {
        matches!(self, Self::Grid)
    }

    #[inline]
    pub(crate) fn chart(&self) -> Option<usize> {
        match *self {
            Self::Chart(i) => Some(i),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn picture(&self) -> Option<usize> {
        match *self {
            Self::Picture(i) => Some(i),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn shape_primary(&self) -> Option<usize> {
        match *self {
            Self::Shape { primary, .. } => Some(primary),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn shape_indices(&self) -> &[usize] {
        match self {
            Self::Shape { selected, .. } => selected.as_slice(),
            _ => &[],
        }
    }

    #[inline]
    pub(crate) fn key(&self) -> CanvasFocusKey {
        match self {
            Self::Grid => CanvasFocusKey::Grid,
            Self::Chart(i) => CanvasFocusKey::Chart(*i),
            Self::Picture(i) => CanvasFocusKey::Picture(*i),
            Self::Shape { primary, selected } => CanvasFocusKey::Shape {
                primary: *primary,
                count: selected.len(),
            },
            Self::Objects {
                charts,
                pictures,
                shapes,
            } => CanvasFocusKey::Objects {
                count: charts.len() + pictures.len() + shapes.len(),
            },
        }
    }
}

/// 单一画布焦点容器（内部私有，强制通过统一焦点切换入口变更）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CanvasFocusSlot(CanvasFocus);

impl CanvasFocusSlot {
    #[inline]
    pub(crate) fn get(&self) -> &CanvasFocus {
        &self.0
    }

    #[inline]
    pub(crate) fn replace(&mut self, next: CanvasFocus) -> CanvasFocus {
        std::mem::replace(&mut self.0, next)
    }
}

/// 状态栏消息历史最大留存条数（环形缓冲）。
pub(crate) const STATUS_HISTORY_CAP: usize = 30;

/// 状态栏消息显式严重级别（避免仅凭脆弱关键词或纯颜色区分信息/警告/错误）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum StatusLevel {
    #[default]
    Info,
    Warn,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusSource {
    Action,
    Output,
}

impl StatusLevel {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Info => "提示",
            Self::Warn => "警告",
            Self::Error => "错误",
        }
    }
}

/// 单条状态栏消息历史记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StatusHistoryEntry {
    pub(crate) level: StatusLevel,
    pub(crate) text: String,
    pub(crate) timestamp: String,
}

/// 计算状态栏消息的可见性、透明度与下一次定点唤醒秒数：
/// - `Error`：常驻（不自动消失），不安排定时重绘；
/// - `Warn`：展示 12 秒，最后 1 秒（11..12s）平滑淡出；
/// - `Info`：展示 8 秒，最后 1 秒（7..8s）平滑淡出。
pub(crate) fn status_message_visibility(
    level: StatusLevel,
    elapsed: f64,
    animate: bool,
) -> (bool, f32, Option<f64>) {
    let elapsed = elapsed.max(0.0);
    let lifetime = match level {
        StatusLevel::Error => return (true, 1.0, None),
        StatusLevel::Warn => 12.0_f64,
        StatusLevel::Info => 8.0_f64,
    };
    if elapsed >= lifetime {
        return (false, 0.0, None);
    }
    let fade_start = lifetime - 1.0;
    if !animate {
        return (true, 1.0, Some((lifetime - elapsed + 0.05).max(0.05)));
    }
    if elapsed < fade_start {
        (true, 1.0, Some((fade_start - elapsed).max(0.05)))
    } else {
        let alpha = ((lifetime - elapsed) / 1.0).clamp(0.0, 1.0) as f32;
        (true, alpha, Some(0.033))
    }
}

pub(crate) use crate::action_feedback::classify as classify_status_message;

/// 本地墙钟时间三元组（UTC+8，`(hour, minute, second)`）。
fn local_now_hms() -> (u8, u8, u8) {
    let ts_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .saturating_add(8 * 3600);
    let rem = ts_secs % 86_400;
    (
        (rem / 3600) as u8,
        ((rem % 3600) / 60) as u8,
        (rem % 60) as u8,
    )
}

/// 当前本地墙钟时分（UTC+8，`(hour, minute)`，供协作保存回执等复用）。
pub(crate) fn local_now_hhmm() -> (u8, u8) {
    let (h, m, _) = local_now_hms();
    (h, m)
}

/// 状态历史用的本地墙钟时间（UTC+8，格式 `HH:MM:SS`）。
pub(crate) fn status_now_hhmmss() -> String {
    let (h, m, s) = local_now_hms();
    format!("{h:02}:{m:02}:{s:02}")
}

/// 非空工作表删除前的确认弹窗状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeleteSheetConfirm {
    pub(crate) wb_epoch: u64,
    pub(crate) sheet_idx: usize,
    pub(crate) sheet_identity: u64,
    pub(crate) sheet_name: String,
    pub(crate) has_cells: bool,
    pub(crate) chart_count: usize,
    pub(crate) pivot_count: usize,
    pub(crate) comment_count: usize,
    pub(crate) image_count: usize,
    pub(crate) textbox_count: usize,
}

impl DeleteSheetConfirm {
    pub(crate) fn is_non_empty(&self) -> bool {
        self.has_cells
            || self.chart_count > 0
            || self.pivot_count > 0
            || self.comment_count > 0
            || self.image_count > 0
            || self.textbox_count > 0
    }

    pub(crate) fn content_summary(&self) -> String {
        let mut parts = Vec::new();
        if self.has_cells {
            parts.push("单元格数据".to_string());
        }
        if self.chart_count > 0 {
            parts.push(format!("{} 个图表", self.chart_count));
        }
        if self.pivot_count > 0 {
            parts.push(format!("{} 个数据透视表", self.pivot_count));
        }
        if self.comment_count > 0 {
            parts.push(format!("{} 条批注", self.comment_count));
        }
        if self.image_count > 0 {
            parts.push(format!("{} 张图片", self.image_count));
        }
        if self.textbox_count > 0 {
            parts.push(format!("{} 个文本框", self.textbox_count));
        }
        parts.join("、")
    }
}

/// 完成首次显示名引导后自动续执行的原始意图。
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum NameOnboardingAction {
    StartHost { open_members: bool },
    JoinShared,
    JoinSharedInNewTab,
    OpenNoteEditor {
        anchor: Option<Pos2>,
        target: crate::sheet_edit_target::SheetEditTarget,
    },
    ReplyComment {
        sheet_id: u64,
        doc_uid: u64,
        row: u32,
        col: u32,
        text: String,
    },
}

/// 首次协作/批注「设置协作显示名」引导弹窗状态。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NameOnboardingDialog {
    pub(crate) draft: String,
    pub(crate) error: String,
    pub(crate) pending: NameOnboardingAction,
}

/// 后台等待用户处理管理员授权窗口的防火墙放行任务。
pub(crate) struct FirewallJob {
    pub(crate) doc_uid: u64,
    pub(crate) path: Option<PathBuf>,
    pub(crate) port: u16,
    /// 规则添加成功返回 true，取消授权返回 false，执行失败保留具体错误。
    pub(crate) result: Receiver<std::io::Result<bool>>,
}

/// 2. 应用级运行态：偏好、单实例、更新、审计密钥/写队列、开始页/后台页、自动恢复、外链监控与后台任务通道（63 字段）。
pub(crate) struct AppRuntimeState {
    /// 界面偏好（简繁变体、校对分组等，持久化）
    pub(crate) prefs: ui_prefs::UiPrefs,
    /// 错误检查选项（应用级，持久化到 %LOCALAPPDATA%\CELLAN\errorcheck.ini）
    pub(crate) ec: ErrorCheckOptions,
    pub(crate) my_name: String,
    /// 自动保存开关
    pub(crate) autosave: bool,
    /// 允许文字溢出到右侧空列（Excel 默认；关闭则裁剪在格子里）
    pub(crate) text_spill: bool,
    pub(crate) show_formula_bar: bool,
    /// 显示/隐藏全部批注浮签
    pub(crate) show_all_comments: bool,
    /// 选中含批注单元格时是否自动展开批注浮签
    pub(crate) auto_show_selected_comment: bool,
    /// 是否已完成主题初始化同步
    pub(crate) theme_applied: Option<u8>,
    pub(crate) wheel_scroll_lines: u32,
    pub(crate) sheet_tab_split_ratio: f32,
    /// 单调时钟原点
    pub(crate) t0: Instant,
    pub(crate) last_title: String,
    /// 最近一次记忆的窗口几何（用于落盘防抖）
    pub(crate) last_saved_win_geom: Option<(i32, i32, i32, i32, bool)>,
    /// 窗口几何变更的防抖计时起点
    pub(crate) win_geom_dirty_at: Option<Instant>,
    /// 操作反馈：哪些消息要在表格上方弹出
    pub(crate) feedback: crate::action_feedback::FeedbackTracker,
    /// 状态消息出现的时间（秒）
    pub(crate) status_at: f64,
    pub(crate) status_seen: String,
    /// 当前状态栏消息的严重级别
    pub(crate) status_level: StatusLevel,
    /// 若通过 `set_status_*` 显式设置级别，则保存对应文本，防止帧循环二次记录或覆盖级别
    pub(crate) status_explicit_text: Option<(String, StatusSource)>,
    /// 最近状态栏消息历史（环形缓冲，最多 30 条，最新在队尾）
    pub(crate) status_history: VecDeque<StatusHistoryEntry>,
    /// 状态栏「消息历史」弹出面板开关与锚点
    pub(crate) status_history_open: bool,
    pub(crate) status_history_anchor: Option<Pos2>,
    /// UI-30：最近一次未命中的 Ribbon 命令
    pub(crate) unhandled_action: Option<String>,
    /// 最近一次键入（Key/Text/Ime）时间戳
    pub(crate) last_typing_input: Option<Instant>,
    /// 非编辑态连续多帧触发同帧二次 pass 的计数
    pub(crate) multipass_nav_streak: u8,
    /// 别的进程问"你开的是不是这个文件"
    pub(crate) open_requests: Option<Receiver<PathBuf>>,
    pub(crate) shared_instance_state: Option<Arc<Mutex<single_instance::InstanceState>>>,
    /// 当前主窗口是否接受其他进程转发的新文件并入多标签页
    pub(crate) allow_instance_handoff: bool,
    /// 单实例共享状态的最近一次指纹
    pub(crate) last_instance_fp: Option<u64>,
    pub(crate) update_done: bool,
    pub(crate) update_ui: UpdateUiState,
    /// 更新完成待重启标志
    pub(crate) update_ready_restart: bool,
    /// 等待管理员授权的防火墙放行任务
    pub(crate) firewall_job: Option<FirewallJob>,
    pub(crate) firewall_session_epoch: Option<u64>,
    /// 常驻后台会话监控线程
    pub(crate) session_monitor: Option<SessionMonitor>,
    /// 本机 ECDSA P-256 审计签名密钥（懒加载）
    pub(crate) audit_keypair: Option<sheetcore::audit::AuditKeyPair>,
    /// 单元格编辑修订日志的专用异步落盘队列
    pub(crate) revision_writer: RevisionLogWriter,
    /// 文件后台视图（Excel 的「文件」页）
    pub(crate) backstage: bool,
    pub(crate) backstage_page: u8,
    pub(crate) tree: FileTree,
    /// 开始页搜索框
    pub(crate) home_query: String,
    /// 最近文件的真实缩略图
    pub(crate) home_thumbs: HashMap<PathBuf, Option<egui::TextureHandle>>,
    /// 开始页/后台页最近文件内存缓存
    pub(crate) recent_cache: Option<Vec<HomeRecentEntry>>,
    /// 公式补全最近使用函数内存缓存
    pub(crate) recent_fns_cache: Option<Vec<String>>,
    pub(crate) recent_metadata: recent::MetadataWorker,
    /// 启动期后台清理失效最近文件列表的回传通道
    pub(crate) recent_prune_rx: Option<Receiver<Vec<PathBuf>>>,
    /// 用户主动触发后台清理失效最近文件的回传通道
    pub(crate) recent_manual_prune_rx: Option<Receiver<recent::PruneStep>>,
    /// 独立影子自动恢复后台线程
    pub(crate) recovery_worker: Option<recovery::RecoveryWorker>,
    pub(crate) recovery_last_tick: Instant,
    pub(crate) recovery_saved_gen: HashMap<u64, u64>,
    pub(crate) recovery_inflight_gen: HashMap<u64, u64>,
    pub(crate) recovery_orphans: Vec<recovery::RecoveryEntry>,
    pub(crate) recovery_scan: recovery::OrphanScanState,
    /// 恢复加密草稿时的内联密码输入：(token, password, err)
    pub(crate) recovery_pw: Option<(String, String, String)>,
    pub(crate) recovery_open: Option<recovery::PendingRestore>,
    pub(crate) version_history: version_history::HistoryPanel,
    /// 本地增量备份中心运行态（后台线程、目录缓存、定时调度与弹窗局部交互态）
    pub(crate) backup_center: crate::backup_center::BackupCenterState,
    /// 用户自己的模板：列表、弹窗和后台任务
    pub(crate) my_templates: Box<crate::my_templates::MyTemplates>,
    /// 外部链接后台全自动监控状态
    pub(crate) xlink_last_check: Option<Instant>,
    pub(crate) xlink_stamps: HashMap<(u64, usize), Option<(PathBuf, u64, u128, u64)>>,
    pub(crate) xlink_resolved: HashMap<(u64, usize), Option<PathBuf>>,
    pub(crate) xlink_tab_gens: HashMap<(u64, usize), crate::doc_io::xlinks::OpenTabSync>,
    pub(crate) xlink_tab_uids: HashMap<(u64, usize), u64>,
    pub(crate) xlink_ref_history: HashMap<u64, VecDeque<SourceXlinkHistoryEntry>>,
    pub(crate) xlink_bg_rx: Option<crate::doc_io::xlinks::XlinkWatch>,
    pub(crate) xlinks_trusted_docs: HashSet<u64>,
    /// 异步打印/打印机枚举/宏/CSV导入回传通道
    pub(crate) outputs: crate::output_jobs::OutputJobs,
    pub(crate) bg_printers_rx: Option<Receiver<(Vec<String>, Option<String>)>>,
    pub(crate) macro_run_rx: Option<Receiver<Result<(String, PathBuf), String>>>,
    pub(crate) csv_job: Option<csv_import::PendingImport>,
    /// 最近一次活动文档主动退出协作会话的结构化交付诊断报告。
    pub(crate) last_collab_exit: Option<crate::collab_outbox::SessionExitReport>,
    /// 当前占据单槽位的非 AI 侧边栏单一真源（仅允许 AI 助手 + 最多 1 个非 AI 侧边栏）。
    pub(crate) active_non_ai_sidebar: NonAiSidebarSlot,
}

/// 按当前 `recent_entries` 收敛首页缩略图缓存，及时释放已轮出或移除条目的 GPU 纹理句柄。
pub(crate) fn prune_home_thumbs(
    home_thumbs: &mut HashMap<PathBuf, Option<egui::TextureHandle>>,
    recent_entries: &[HomeRecentEntry],
) {
    if home_thumbs.is_empty() {
        return;
    }
    if recent_entries.is_empty() {
        home_thumbs.clear();
        return;
    }
    if recent_entries.len() <= 32 {
        home_thumbs.retain(|path, _| recent_entries.iter().any(|e| e.path == *path));
    } else {
        let keep: HashSet<&Path> = recent_entries.iter().map(|e| e.path.as_path()).collect();
        home_thumbs.retain(|path, _| keep.contains(path.as_path()));
    }
}

impl AppRuntimeState {
    #[inline]
    pub(crate) fn non_ai_sidebar(&self) -> Option<RightSidebarSlot> {
        self.active_non_ai_sidebar.get()
    }

    #[inline]
    pub(crate) fn is_non_ai_sidebar_open(&self, slot: RightSidebarSlot) -> bool {
        self.active_non_ai_sidebar.is_open(slot)
    }

    #[inline]
    pub(crate) fn set_non_ai_sidebar_raw(
        &mut self,
        slot: Option<RightSidebarSlot>,
    ) -> Option<RightSidebarSlot> {
        self.active_non_ai_sidebar.set_raw(slot)
    }
    pub(crate) fn record_status_history(&mut self, level: StatusLevel, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty()
            || trimmed == "就绪"
            || trimmed == "Ready"
            || trimmed.starts_with("正在编辑 ")
        {
            return;
        }
        let now_ts = status_now_hhmmss();
        // 相邻完全相同的消息原地刷新时间戳，避免后台轮询或重复提醒把「消息 N」刷爆。
        if let Some(last) = self.status_history.back_mut()
            && last.level == level
            && last.text == trimmed
        {
            last.timestamp = now_ts;
            return;
        }
        // 错误/警告若被瞬态提示穿插重复触发，合并最近 3 条内的同款记录并移至最新位置。
        if matches!(level, StatusLevel::Error | StatusLevel::Warn) {
            let start = self.status_history.len().saturating_sub(3);
            if let Some(rel_idx) = self
                .status_history
                .iter()
                .skip(start)
                .position(|entry| entry.level == level && entry.text == trimmed)
            {
                let idx = start + rel_idx;
                self.status_history.remove(idx);
            }
        }
        self.status_history.push_back(StatusHistoryEntry {
            level,
            text: trimmed.to_string(),
            timestamp: now_ts,
        });
        while self.status_history.len() > STATUS_HISTORY_CAP {
            self.status_history.pop_front();
        }
    }

    pub(crate) fn clear_status_history(&mut self) {
        self.status_history.clear();
    }

    pub(crate) fn apply_explicit_status(&mut self, level: StatusLevel, text: &str, source: StatusSource) {
        self.status_level = level;
        self.status_explicit_text = Some((text.to_string(), source));
        self.record_status_history(level, text);
        // 清空 status_seen，使下一帧刷新计时器（即便相同文本再次触发也重新展示）
        self.status_seen.clear();
    }

    /// 帧循环观测当前 `status` 文本变化：若不是显式设置的文本，自动分类并写入消息历史。
    pub(crate) fn observe_status_text(&mut self, current: &str, now_t: f64) -> StatusLevel {
        if current != self.status_seen {
            self.status_seen = current.to_string();
            self.status_at = now_t;
            self.feedback.note_new_message();
            if !matches!(&self.status_explicit_text, Some((text, _)) if text == current) {
                self.status_explicit_text = None;
                self.status_level = classify_status_message(current);
                self.record_status_history(self.status_level, current);
            }
        }
        self.status_level
    }
}

/// 3. 编辑会话辅助态：跨工作簿公式点选、名称框、重复动作与提交确认护栏（26 字段）。
pub(crate) struct EditorSessionState {
    /// UI-11.6：编辑会话所属文档、工作表与目标格（跨工作簿/跨表取引用时视图会切到别的标签页或工作表）
    pub(crate) edit_doc_uid: Option<u64>,
    pub(crate) edit_sheet: Option<usize>,
    pub(crate) edit_sel: Option<(u32, u32)>,
    /// 跨工作簿点选引用切离编辑原文档时暂存的本机协作锁 `(my_lock, requested_lock)`
    pub(crate) edit_origin_locks: Option<(Option<(usize, u32, u32)>, Option<(usize, u32, u32)>)>,
    /// 当前草稿点选标签（小写）→ 源标签页身份，关闭时仅留本次所需的可核对值
    pub(crate) edit_picked_books: HashMap<String, crate::doc_io::xlinks::PickedBook>,
    /// UI-11.3：编辑公式时点选单元格建立的引用框
    pub(crate) pick_rect: Option<(u32, u32, u32, u32)>,
    /// UI-11.5：拖动拾取引用时的锚点与文本区间
    pub(crate) pick_anchor: Option<(u32, u32)>,
    pub(crate) pick_header_axis: Option<(bool, u32)>,
    pub(crate) pick_span: Option<(usize, usize)>,
    pub(crate) pick_drag: grid::FormulaPickDrag,
    /// UI-11：向导里点「拾取」后的区域拾取状态
    pub(crate) wiz_pick: Option<usize>,
    pub(crate) wiz_pick_time: f64,
    pub(crate) wiz_pick_armed: bool,
    /// Ctrl+Shift+Enter 的下一次提交按数组公式处理
    pub(crate) cse_pending: bool,
    /// Taken on entry to the same synchronous confirmation, including its early returns.
    pub(crate) reviewed_array: Option<Box<crate::cell_edit::CseReview>>,
    /// 编辑栏展开与自定义高度（点击展开默认自动适配公式全部内容，底边拖拽则锁定手动高度）
    pub(crate) fx_expanded: bool,
    pub(crate) fx_bar_height: f32,
    pub(crate) fx_bar_height_manual: bool,
    /// 名称框宽度（分隔条拖拽调节 72..=260，默认 108px）
    pub(crate) name_box_w: f32,
    /// 名称框
    pub(crate) name_buf: String,
    pub(crate) name_edit: bool,
    pub(crate) name_dropdown: bool,
    pub(crate) name_focus_request: bool,
    /// 填充/粘贴/智能填充后浮窗与 F4 重复操作
    pub(crate) last_fill: Option<LastFillState>,
    pub(crate) last_paste: Option<LastPasteState>,
    pub(crate) last_flash_fill: Option<FlashFillSession>,
    pub(crate) flash_job: Option<crate::flash_fill::Job>,
    pub(crate) flash_pending: Option<crate::flash_fill::Pending>,
    pub(crate) flash_ghost: Option<crate::flash_ghost::Ghost>,
    pub(crate) last_repeat_action: Option<(u64, RepeatAction)>,
    /// 合并会丢内容时的二次确认
    pub(crate) merge_pending: Option<MergePending>,
    /// 数据验证的“警告/信息”提示框
    pub(crate) dv_alert: Option<DvAlert>,
    /// 用户已经确认过本次数据验证警告，下一次提交跳过验证（一次性）
    pub(crate) dv_force_once: bool,
    /// 单击选中单元格但尚未进入内联编辑态时的输入法组字标记（覆盖不发送 `Preedit`、
    /// 仅发送 `Enabled` 的第三方 Windows IME，防止组字或上屏同帧的 `VK_PROCESSKEY` 触发跳格）。
    pub(crate) idle_ime_composing: bool,
}

impl EditorSessionState {
    pub(crate) fn clear_formula_pick(&mut self) {
        self.pick_rect = None;
        self.pick_anchor = None;
        self.pick_header_axis = None;
        self.pick_span = None;
        self.pick_drag = grid::FormulaPickDrag::None;
    }

    pub(crate) fn on_doc_switch_reset(&mut self, preserve_edit: bool) {
        self.last_fill = None;
        self.last_paste = None;
        self.last_flash_fill = None;
        self.flash_job = None;
        self.flash_pending = None;
        self.flash_ghost = None;
        self.last_repeat_action = None;
        self.merge_pending = None;
        self.dv_alert = None;
        self.dv_force_once = false;
        self.idle_ime_composing = false;
        self.cse_pending = false;
        self.name_edit = false;
        self.name_dropdown = false;
        self.name_focus_request = false;
        self.clear_formula_pick();
        if !preserve_edit {
            self.edit_doc_uid = None;
            self.edit_sheet = None;
            self.edit_sel = None;
            self.edit_origin_locks = None;
            self.edit_picked_books.clear();
            self.wiz_pick = None;
            self.wiz_pick_armed = false;
        }
    }
}

/// 4. 跨文档剪贴板、格式刷、边框画笔与常用色状态（29 字段）。
pub(crate) struct ClipboardState {
    /// 内部剪贴板（带格式，跨表/跨工作簿可用）
    pub(crate) clip: Option<Clip>,
    pub(crate) clip_notes: Vec<(u32, u32, sheetcore::notes::Note)>,
    pub(crate) clip_threads: Vec<(u32, u32, sheetcore::notes::ThreadedComment)>,
    pub(crate) clip_metadata_captured: bool,
    pub(crate) clip_cf: clipboard::CopiedRules,
    pub(crate) clip_dv: clipboard::CopiedValidations,
    /// Links to install with the paste being committed. Its commit takes them, or drops them.
    pub(crate) paste_sources: Option<clipboard::cross_book::CrossBookPasteSession>,
    pub(crate) clip_runs: sheetcore::transfer::CopiedRuns,
    pub(crate) clip_dynamic: sheetcore::model::CellSet<(u32, u32)>,
    pub(crate) clip_pic: Option<(u32, u32, Vec<u8>)>,
    /// 内部图片对象剪贴板（保留旋转角度与裁剪参数）
    pub(crate) pic_clip_obj: Option<sheetcore::pic::Picture>,
    /// 内部形状/文本框对象剪贴板（支持跨表 Ctrl+C / Ctrl+X / Ctrl+V）
    pub(crate) tb_clip_objs: Vec<sheetcore::textbox::TextBox>,
    /// 内部图表对象剪贴板 `(source_sheet_name, chart)`（支持跨表 Ctrl+C / Ctrl+X / Ctrl+V，堆分配避免撑大 SheetApp 栈帧）
    pub(crate) chart_clip_obj: Option<Box<(u64, u64, String, sheetcore::charts::Chart, bool)>>,
    pub(crate) eager_cut_source: Option<Box<office_clipboard::delayed::Range>>,
    pub(crate) clip_stamp: Option<String>,
    pub(crate) clip_generation: u64,
    pub(crate) clip_seq: Option<u32>,
    pub(crate) clip_seq_pending_sync: bool,
    pub(crate) clip_outline: clipboard::CopyOutline,
    pub(crate) clip_copied_at: Option<Instant>,
    pub(crate) clipboard_owner: Option<office_clipboard::delayed::Owner>,
    pub(crate) grid_paste: Option<Rc<office_clipboard::shortcut::GridPaste>>,
    pub(crate) bg_paste: Option<clipboard::BackgroundPaste>,
    /// 格式刷：源区域样式矩阵；连续模式刷完不退出
    pub(crate) format_painter: Option<FormatPainter>,
    pub(crate) painter_double: bool,
    pub(crate) border_brush: Option<BorderBrush>,
    pub(crate) border_brush_style: u8,
    pub(crate) border_brush_start: Option<BorderHit>,
    pub(crate) last_border_action: String,
    pub(crate) last_border_color: [u8; 3],
    pub(crate) last_fill_color: [u8; 3],
    pub(crate) last_font_color: [u8; 3],
    pub(crate) recent_colors: Vec<[u8; 3]>,
}

impl ClipboardState {
    /// 切文档保留剪贴板内容（支持跨工作簿复制粘贴），仅清理单文档画刷工具态。
    pub(crate) fn on_doc_switch_reset(&mut self) {
        self.format_painter = None;
        self.painter_double = false;
        self.border_brush = None;
        self.border_brush_start = None;
    }

    /// 纯文本或文件引用取代系统剪贴板时，退场旧的内部选区/对象剪贴板状态，
    /// 避免用户随后按 Ctrl+V 时误贴出先前复制的单元格区域或图片。
    pub(crate) fn replace_with_plain_text(&mut self) {
        if let Some(owner) = self.clipboard_owner.take() {
            owner.after_replacement();
        }
        self.clip_generation = self.clip_generation.wrapping_add(1);
        self.clip = None;
        self.clip_pic = None;
        self.pic_clip_obj = None;
        self.tb_clip_objs.clear();
        self.chart_clip_obj = None;
        self.clip_stamp = None;
        self.clip_seq = None;
        self.clip_seq_pending_sync = false;
        self.clip_outline = Default::default();
        self.clip_notes.clear();
        self.clip_threads.clear();
        self.clip_metadata_captured = false;
        self.clip_cf = Default::default();
        self.clip_dv = Default::default();
        self.clip_dynamic = Default::default();
        self.clip_runs.clear();
        self.eager_cut_source = None;
    }
}

/// 5. 查找替换后台任务（2 字段；大批量替换协作广播已迁移至 `doc.collab.outbox`）。
#[derive(Default)]
pub(crate) struct FindJobsState {
    pub(crate) find_scan: Option<find_navigation::Replacement>,
    pub(crate) find_navigation: Option<find_navigation::Navigation>,
}

impl FindJobsState {
    pub(crate) fn on_doc_switch_reset(&mut self) {
        self.find_scan = None;
        self.find_navigation = None;
    }
}

/// 6. 网格交互态：多表成组、导航框、拖拽、浮层对象选区、右键/序列下拉与视口度量。
pub(crate) struct GridInteractionState {
    /// Tab/Enter 在矩形选区内循环时保留的原始区域
    pub(crate) nav_rect: Option<(u32, u32, u32, u32)>,
    /// 多工作表成组编辑（Ctrl+Click / Shift+Click 页签）
    pub(crate) selected_sheets: BTreeSet<usize>,
    /// Tab 在 egui 里会顺带把焦点交给功能区；本帧结束后清掉，键盘留在网格
    pub(crate) clear_grid_focus: bool,
    pub(crate) grid_press: Option<(u32, u32)>,
    pub(crate) grid_press_mode: grid::GridPressMode,
    pub(crate) cell_move: Option<grid::CellMoveDrag>,
    pub(crate) cell_move_armed: Option<grid::CellMoveDrag>,
    pub(crate) drag_cancelled_until_release: bool,
    pub(crate) header_move: Option<(bool, u32, u32)>,
    pub(crate) header_sel_drag: Option<grid::HeaderSelDrag>,
    pub(crate) fill_drag: Option<(usize, u32, u32)>,
    pub(crate) col_drag: Option<AxisDrag>,
    pub(crate) row_drag: Option<AxisDrag>,
    pub(crate) resize_ranges: Option<crate::layout_drag::ResizeRanges>,
    pub(crate) layout_drag_target: Option<sheet_edit_target::SheetEditTarget>,
    pub(crate) split_drag: Option<u8>,
    /// 画布浮层对象唯一焦点真源（互斥承载网格 / 图表 / 图片 / 矢量形状多选）。
    pub(crate) canvas_focus: CanvasFocusSlot,
    pub(crate) tb_drag: Option<TbDrag>,
    pub(crate) tb_insert: bool,
    /// 当前拖拽绘制模式对应的目标形状类型（WPS 点击形状库后进入十字绘制模式）
    pub(crate) tb_insert_kind: Option<sheetcore::textbox::ShapeKind>,
    /// 锁定绘图模式（连续绘制多个同类形状，按 Esc 退出）
    pub(crate) tb_lock_draw_mode: bool,
    /// 画布原地文字编辑会话 `(shape_idx, draft_text, undo_before_snapshot)`
    pub(crate) tb_inline_edit: Option<(usize, String, Vec<sheetcore::textbox::TextBox>)>,
    /// 最近使用的形状历史（显示在形状库顶部）
    pub(crate) tb_recent_shapes: Vec<sheetcore::textbox::ShapeKind>,
    /// 拖拽/缩放期间的实时智能对齐参考线 `(is_vertical, screen_coord)`
    pub(crate) tb_align_guides: Vec<(bool, f32)>,
    /// 形状专属右键菜单锚点 `(shape_idx, screen_pos)`
    pub(crate) tb_ctx_menu: Option<(usize, Pos2)>,
    /// 浮动图片专属右键菜单锚点 `(pic_idx, screen_pos)`
    pub(crate) pic_ctx_menu: Option<(usize, Pos2)>,
    /// 图表专属右键菜单与顶部悬浮迷你工具条会话态
    pub(crate) chart_ctx_menu: Option<Box<crate::chart_ctx_menu::ChartCtxMenuState>>,
    /// 浮动「更改形状」选择器弹窗 `(shape_idx, screen_pos)`
    pub(crate) tb_change_picker: Option<(usize, Pos2)>,
    pub(crate) chart_drag: Option<ChartDrag>,
    pub(crate) pic_drag: Option<PicDrag>,
    pub(crate) ctx_menu: Option<CtxMenuState>,
    pub(crate) grid_menu_target: Option<crate::context_menu::GridMenuTarget>,
    pub(crate) ctx_rects: Vec<Rect>,
    pub(crate) dv_open: Option<(u32, u32)>,
    pub(crate) dv_query: String,
    pub(crate) dv_hilite: usize,
    pub(crate) note_hover_hold: Option<(u64, sheetcore::model::CellRef, Instant)>,
    pub(crate) dismissed_selected_comment: Option<(u64, sheetcore::model::CellRef)>,
    pub(crate) dismissed_hover_comment: Option<(u64, sheetcore::model::CellRef)>,
    pub(crate) last_comment_callout_rects: Vec<Rect>,
    pub(crate) callout_scroll_cmds: HashMap<(u64, sheetcore::model::CellRef), bool>,
    pub(crate) last_view: Vec2,
    pub(crate) last_pane: Pos2,
    pub(crate) last_grid_hit: Option<grid::GridHitSnapshot>,
    /// The other panes of a split window. `last_grid_hit` is the active one.
    pub(crate) split_grid_hits: Vec<grid::GridHitSnapshot>,
    pub(crate) last_sel_cell_rect: Option<Rect>,
    pub(crate) scroll_target: Option<Vec2>,
    pub(crate) wheel_soft_stop: grid::scroll_bounds::WheelSoftStopState,
    pub(crate) paint_scale: f32,
}

impl Default for GridInteractionState {
    fn default() -> Self {
        Self {
            nav_rect: None,
            selected_sheets: std::collections::BTreeSet::new(),
            clear_grid_focus: false,
            grid_press: None,
            grid_press_mode: grid::GridPressMode::None,
            cell_move: None,
            cell_move_armed: None,
            drag_cancelled_until_release: false,
            header_move: None,
            header_sel_drag: None,
            fill_drag: None,
            col_drag: None,
            row_drag: None,
            resize_ranges: None,
            layout_drag_target: None,
            split_drag: None,
            canvas_focus: CanvasFocusSlot::default(),
            tb_drag: None,
            tb_insert: false,
            tb_insert_kind: None,
            tb_lock_draw_mode: false,
            tb_inline_edit: None,
            tb_recent_shapes: sheetcore::textbox::ShapeKind::DEFAULT_RECENT.to_vec(),
            tb_align_guides: Vec::new(),
            tb_ctx_menu: None,
            pic_ctx_menu: None,
            chart_ctx_menu: None,
            tb_change_picker: None,
            chart_drag: None,
            pic_drag: None,
            ctx_menu: None,
            grid_menu_target: None,
            ctx_rects: Vec::new(),
            dv_open: None,
            dv_query: String::new(),
            dv_hilite: 0,
            note_hover_hold: None,
            dismissed_selected_comment: None,
            dismissed_hover_comment: None,
            last_comment_callout_rects: Vec::new(),
            callout_scroll_cmds: std::collections::HashMap::new(),
            last_view: Vec2::new(800.0, 600.0),
            last_pane: egui::Pos2::ZERO,
            last_grid_hit: None,
            split_grid_hits: Vec::new(),
            last_sel_cell_rect: None,
            scroll_target: None,
            wheel_soft_stop: grid::scroll_bounds::WheelSoftStopState::default(),
            paint_scale: 1.0,
        }
    }
}

impl GridInteractionState {
    #[inline]
    pub(crate) fn canvas_focus(&self) -> &CanvasFocus {
        self.canvas_focus.get()
    }

    #[inline]
    pub(crate) fn canvas_focus_key(&self) -> CanvasFocusKey {
        self.canvas_focus.get().key()
    }

    #[inline]
    pub(crate) fn selected_chart(&self) -> Option<usize> {
        self.canvas_focus.get().chart()
    }

    #[inline]
    pub(crate) fn selected_picture(&self) -> Option<usize> {
        self.canvas_focus.get().picture()
    }

    #[inline]
    pub(crate) fn selected_shape(&self) -> Option<usize> {
        self.canvas_focus.get().shape_primary()
    }

    #[inline]
    pub(crate) fn selected_shapes(&self) -> &[usize] {
        self.canvas_focus.get().shape_indices()
    }

    /// 原子替换单一画布焦点真源，并自动清理非目标对象类型的拖拽态与浮层菜单。
    pub(crate) fn replace_canvas_focus(&mut self, next: CanvasFocus) -> CanvasFocus {
        let prev = self.canvas_focus.replace(next);
        match self.canvas_focus.get() {
            CanvasFocus::Grid => {
                self.chart_drag = None;
                self.chart_ctx_menu = None;
                self.pic_drag = None;
                self.pic_ctx_menu = None;
                self.tb_drag = None;
                self.tb_align_guides.clear();
                self.tb_ctx_menu = None;
                self.tb_change_picker = None;
            }
            CanvasFocus::Chart(ci) => {
                if self.chart_drag.as_ref().is_some_and(|d| d.idx != *ci) {
                    self.chart_drag = None;
                }
                if self
                    .chart_ctx_menu
                    .as_ref()
                    .is_some_and(|m| m.chart_idx != *ci)
                {
                    self.chart_ctx_menu = None;
                }
                self.pic_drag = None;
                self.pic_ctx_menu = None;
                self.tb_drag = None;
                self.tb_align_guides.clear();
                self.tb_ctx_menu = None;
                self.tb_change_picker = None;
            }
            CanvasFocus::Picture(pi) => {
                self.chart_drag = None;
                self.chart_ctx_menu = None;
                if self.pic_drag.as_ref().is_some_and(|d| d.idx != *pi) {
                    self.pic_drag = None;
                }
                if self.pic_ctx_menu.is_some_and(|(i, _)| i != *pi) {
                    self.pic_ctx_menu = None;
                }
                self.tb_drag = None;
                self.tb_align_guides.clear();
                self.tb_ctx_menu = None;
                self.tb_change_picker = None;
            }
            CanvasFocus::Shape { primary, selected } => {
                self.chart_drag = None;
                self.chart_ctx_menu = None;
                self.pic_drag = None;
                self.pic_ctx_menu = None;
                if self.tb_drag.as_ref().is_some_and(|d| {
                    d.idx != *primary && !selected.contains(&d.idx) && d.idx != usize::MAX
                }) {
                    self.tb_drag = None;
                    self.tb_align_guides.clear();
                }
                if self.tb_ctx_menu.is_some_and(|(i, _)| !selected.contains(&i)) {
                    self.tb_ctx_menu = None;
                }
                if self
                    .tb_change_picker
                    .is_some_and(|(i, _)| !selected.contains(&i))
                {
                    self.tb_change_picker = None;
                }
            }
            CanvasFocus::Objects { .. } => {
                self.chart_drag = None;
                self.chart_ctx_menu = None;
                self.pic_drag = None;
                self.pic_ctx_menu = None;
                self.tb_drag = None;
                self.tb_align_guides.clear();
                self.tb_ctx_menu = None;
                self.tb_change_picker = None;
            }
        }
        prev
    }

    pub(crate) fn clear_sheet_group(&mut self) {
        self.selected_sheets.clear();
    }

    pub(crate) fn on_doc_switch_reset(&mut self) {
        self.clear_sheet_group();
        self.nav_rect = None;
        self.dv_open = None;
        self.dv_query.clear();
        self.dv_hilite = 0;
        let _ = self.replace_canvas_focus(CanvasFocus::Grid);
        self.tb_insert = false;
        self.tb_insert_kind = None;
        self.tb_inline_edit = None;
        self.ctx_menu = None;
        self.grid_menu_target = None;
        self.ctx_rects.clear();
        self.grid_press = None;
        self.grid_press_mode = grid::GridPressMode::None;
        self.cell_move = None;
        self.cell_move_armed = None;
        self.drag_cancelled_until_release = false;
        self.header_move = None;
        self.fill_drag = None;
        self.header_sel_drag = None;
        self.split_drag = None;
        self.scroll_target = None;
        self.wheel_soft_stop = grid::scroll_bounds::WheelSoftStopState::default();
        self.note_hover_hold = None;
        self.dismissed_selected_comment = None;
        self.dismissed_hover_comment = None;
        self.last_comment_callout_rects.clear();
        self.callout_scroll_cmds.clear();
        self.last_grid_hit = None;
        self.split_grid_hits.clear();
        self.last_sel_cell_rect = None;
    }
}

/// 7. 功能区、KeyTips、文件菜单、命令面板与瞬态工具栏浮层（25 字段）。
pub(crate) struct ChromeState {
    pub(crate) ribbon: ribbon::Ribbon,
    pub(crate) ribbon_tab: usize,
    pub(crate) ribbon_popup: Option<ribbon::ui::Popup>,
    pub(crate) ribbon_sub: Option<(String, ribbon::Menu, Pos2)>,
    pub(crate) ribbon_collapsed: bool,
    pub(crate) ribbon_group_w: HashMap<String, f32>,
    pub(crate) keytips: bool,
    pub(crate) keytip_tab: Option<usize>,
    pub(crate) keytip_prefix: String,
    /// Keep repeats with the KeyTip or picker that consumed the key.
    pub(crate) held_command_keys: Vec<egui::Key>,
    pub(crate) alt_down: bool,
    pub(crate) alt_chord_used: bool,
    pub(crate) file_menu_open: bool,
    pub(crate) file_menu_anchor: Option<Pos2>,
    pub(crate) font_buf: String,
    pub(crate) size_buf: String,
    pub(crate) font_menu: bool,
    pub(crate) size_menu: bool,
    pub(crate) color_popup: Option<bool>,
    pub(crate) color_popup_pos: Option<Pos2>,
    pub(crate) palette_open: bool,
    pub(crate) palette_q: String,
    pub(crate) palette_idx: usize,
    pub(crate) dialog_modal: bool,
    pub(crate) undo_history_popup: Option<(bool, Pos2)>,
    pub(crate) error_badge_open: bool,
}

impl ChromeState {
    pub(crate) fn on_doc_switch_reset(&mut self) {
        if self.ribbon_tab >= 100 {
            self.ribbon_tab = 1;
        }
        self.ribbon_popup = None;
        self.ribbon_sub = None;
        self.color_popup = None;
        self.font_menu = false;
        self.size_menu = false;
        self.file_menu_open = false;
        self.undo_history_popup = None;
        self.error_badge_open = false;
        self.keytips = false;
        self.keytip_tab = None;
        self.keytip_prefix.clear();
        self.alt_down = false;
        self.alt_chord_used = false;
    }
}

/// 8a. 单元格格式对话框状态。
pub(crate) struct FormatDialogState {
    pub(crate) fmt_dlg: bool,
    /// 为 true 时，单元格格式对话框处于「格内/编辑栏所选文字字体」模式：仅展示并应用字体页签到当前编辑会话，不改整格样式。
    pub(crate) rich_edit_mode: bool,
    pub(crate) fmt_merge_pending: Option<bool>,
    pub(crate) fmt_state: FmtState,
    pub(crate) fmt_orig: FmtState,
    pub(crate) fmt_mixed: FmtMixed,
    pub(crate) fmt_touched: FmtTouched,
    pub(crate) fmt_tab: u8,
    pub(crate) fmt_num_cat: u8,
    pub(crate) fmt_num_dec: u8,
    pub(crate) fmt_num_sep: bool,
    pub(crate) fmt_num_neg: u8,
    pub(crate) fmt_num_sym: usize,
    pub(crate) fmt_num_cur_mode: sheetcore::currency::CurrencyDisplayMode,
    pub(crate) fmt_num_sym_search: String,
    /// 数值分类零值显示模式：0=默认(0)，1=横线("-")，2=隐藏("")
    pub(crate) fmt_num_zero: u8,
    /// 百分比分类风格：0=常规，1=正负号，2=红涨绿跌，3=绿涨红跌
    pub(crate) fmt_num_pct_style: u8,
    /// 科学记数分类：false=标准科学计数，true=工程计数法
    pub(crate) fmt_num_sci_eng: bool,
    /// 日期分类筛选组：0=全部，1=中文常用，2=国际格式，3=日期时间
    pub(crate) fmt_num_date_group: u8,
    /// 特殊分类左侧选中的类型组索引（如 5 = 单位：万元）
    pub(crate) fmt_num_special_group: usize,
    /// 自定义分类模板搜索词
    pub(crate) fmt_num_custom_search: String,
    /// 字体页签搜索过滤词
    pub(crate) fmt_font_search: String,
    pub(crate) fmt_lines: [sheetcore::style::Border; 8],
    pub(crate) fmt_line_edits: [bool; 8],
    pub(crate) fmt_border_style: u8,
    pub(crate) fmt_border_color: [u8; 3],
}

#[derive(Clone, PartialEq)]
pub(crate) struct PageSetupPaginationKey {
    pub(crate) doc_uid: u64,
    pub(crate) sheet_idx: usize,
    pub(crate) sheet_id: u64,
    pub(crate) doc_gen: u64,
    pub(crate) cells: sheetcore::store::CellVersion,
    pub(crate) style_rev: u64,
    pub(crate) rows_rev: u64,
    pub(crate) cols_rev: u64,
    pub(crate) hidden_rows_rev: u64,
    pub(crate) hidden_rows_user_rev: u64,
    pub(crate) hidden_cols_rev: u64,
    pub(crate) merges_rev: u64,
    pub(crate) objects_fp: u64,
    pub(crate) setup: sheetcore::page::PageSetup,
}

pub(crate) struct PageSetupPaginationCache {
    pub(crate) key: PageSetupPaginationKey,
    pub(crate) layout: Arc<sheetcore::print::Layout>,
}

/// 页面设置「工作表」页签的表格交互式区域拾取目标。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PageSetupPickTarget {
    PrintArea,
    TitleRows,
    TitleCols,
}

/// 页面设置折起拾取模式状态（类似 WPS/Excel RefEdit 浮条）。
#[derive(Clone, Debug)]
pub(crate) struct PageSetupPickState {
    pub(crate) target: PageSetupPickTarget,
    pub(crate) original: crate::cell_edit::GridSelection,
    pub(crate) pick_time: f64,
    pub(crate) saw_grid_press: bool,
    pub(crate) return_tab: u8,
}

/// 页面设置对话框内部编辑态（范围文本草稿、页边距单位、页眉页脚三区草稿、分页符输入与区域拾取）。
#[derive(Clone, Debug, Default)]
pub(crate) struct PageSetupUiState {
    pub(crate) baseline: Option<sheetcore::page::PageSetup>,
    pub(crate) synced: bool,
    pub(crate) print_area_text: String,
    pub(crate) title_rows_text: String,
    pub(crate) title_cols_text: String,
    pub(crate) print_area_err: Option<String>,
    pub(crate) title_rows_err: Option<String>,
    pub(crate) title_cols_err: Option<String>,
    pub(crate) margin_unit_cm: bool,
    pub(crate) hf_slot: u8,
    pub(crate) hf_active_zone: u8,
    pub(crate) hf_header: [String; 3],
    pub(crate) hf_footer: [String; 3],
    pub(crate) hf_first_header: [String; 3],
    pub(crate) hf_first_footer: [String; 3],
    pub(crate) hf_even_header: [String; 3],
    pub(crate) hf_even_footer: [String; 3],
    pub(crate) add_row_break: u32,
    pub(crate) add_col_break_text: String,
    pub(crate) output_expanded: bool,
    pub(crate) picking: Option<PageSetupPickState>,
}

/// 8b. 页面设置与打印预览对话框状态（含分页缓存，消除打开期间每帧重复 `paginate()`）。
pub(crate) struct PageSetupDialogState {
    pub(crate) page_setup_open: bool,
    pub(crate) page_setup_draft: sheetcore::page::PageSetup,
    pub(crate) page_setup_sheet: u64,
    pub(crate) page_setup_printers: Vec<String>,
    pub(crate) page_setup_printer: String,
    pub(crate) print_copies: u32,
    pub(crate) print_range: u8,
    pub(crate) print_from: u32,
    pub(crate) print_to: u32,
    pub(crate) print_preview: bool,
    pub(crate) preview_page: usize,
    pub(crate) preview_zoom: f32,
    pub(crate) hf_dlg: bool,
    pub(crate) pagination_cache: Option<Box<PageSetupPaginationCache>>,
    pub(crate) ui: Box<PageSetupUiState>,
    #[cfg(test)]
    pub(crate) pagination_recompute_count: u64,
}

/// 8c. 批注便签编辑器状态（6 字段）。
pub(crate) struct NoteDialogState {
    pub(crate) note_edit: Option<(u32, u32, String)>,
    pub(crate) note_edit_sheet: usize,
    pub(crate) note_focus_requested: bool,
    pub(crate) note_edit_anchor: Option<Pos2>,
    pub(crate) note_editor_ui: comments_panel::NoteEditorUiState,
    pub(crate) note_reply_buf: String,
}

/// 8d. 筛选与数据工具对话框状态（18 字段）。
pub(crate) struct DataDialogsState {
    pub(crate) filter_popup: Option<FilterPopup>,
    pub(crate) filter_expanded_years: HashSet<i32>,
    pub(crate) filter_expanded_months: HashSet<(i32, u32)>,
    pub(crate) data_dlg: Option<DataDlg>,
    pub(crate) sort_warn_dlg: Option<SortWarnDlg>,
    pub(crate) split_confirm: crate::confirmation::PendingConfirmation<crate::SplitOverwrite>,
    pub(crate) dedup_dlg: Option<DedupDlg>,
    pub(crate) adv_filter_dlg: Option<AdvFilterDlg>,
    /// Matching rows of a long list being looked up for the dialog.
    pub(crate) adv_filter_job: Option<crate::app_dialogs::AdvFilterJob>,
    pub(crate) st_dlg: Option<SubtotalDlg>,
    pub(crate) ff_dlg: Option<FlashDlg>,
    pub(crate) cs_dlg: Option<ConsDlg>,
    pub(crate) fc_dlg: Option<ForecastDlg>,
    pub(crate) wps_data_dialog: Option<wps_data_tools::ToolsDialog>,
    pub(crate) batch_image_tools: Option<Box<crate::cell_images::batch_ui::BatchImageToolsDialog>>,
    pub(crate) image_viewer: Option<Box<crate::cell_images::viewer::ImageViewerModal>>,
    pub(crate) wb_slimmer_dlg: Option<Box<crate::wb_slimmer::WbSlimmerDialog>>,
    pub(crate) cascade_dv_wizard: Option<Box<crate::cascade_dv_ui::CascadeWizardState>>,
    pub(crate) csv_dlg: Option<CsvDlg>,
    pub(crate) csv_export_dlg: Option<CsvExportDlg>,
    pub(crate) dv_edit: Option<sheetcore::dv::DataValidation>,
    pub(crate) dv_edit_meta: DvEditMeta,
    pub(crate) dv_quick: bool,
}

impl WhatIfDialogsState {
    pub(crate) fn goal_parameters(&self) -> [&str; 3] {
        [&self.goal_target, &self.goal_goal, &self.goal_input]
    }
}

/// 8e. 模拟分析（单变量求解/规划求解/方案管理器/模拟运算表）对话框状态（18 字段）。
pub(crate) struct WhatIfDialogsState {
    pub(crate) goal_dlg: bool,
    pub(crate) solver: Option<solver::Dialog>,
    pub(crate) goal_target: String,
    pub(crate) goal_goal: String,
    pub(crate) goal_input: String,
    pub(crate) goal_msg: String,
    pub(crate) goal_preview: Option<(crate::doc_session::GoalSeekBasis, f64)>,
    pub(crate) scen_dlg: bool,
    pub(crate) scen_name: String,
    pub(crate) scen_comment: String,
    pub(crate) scen_range: String,
    pub(crate) scen_result: String,
    pub(crate) scen_msg: String,
    pub(crate) scen_sel: Option<usize>,
    pub(crate) dtable_dlg: bool,
    pub(crate) dtable_row: String,
    pub(crate) dtable_col: String,
    pub(crate) dtable_msg: String,
}

#[derive(Default)]
pub(crate) struct SheetLinkDraft {
    pub(crate) text: String,
    /// Only present while the dialog is collapsed. Dropped with the dialog on document switch.
    pub(crate) picking: Option<crate::app_dialogs::range_picker::DialogRangePick>,
    pub(crate) picked_source: Option<sheet_edit_target::SheetEditTarget>,
}

/// 8f. 公式/名称/监视/外链/分级设置对话框状态（16 字段）。
pub(crate) struct FormulaDialogsState {
    pub(crate) fn_wizard: Option<FnWizard>,
    pub(crate) eval_formula_dlg: Option<EvalFormulaDlg>,
    pub(crate) name_mgr: bool,
    pub(crate) name_new: String,
    pub(crate) name_refers: String,
    pub(crate) name_edit_idx: Option<usize>,
    pub(crate) name_edit_origin: Option<(u64, String, Option<u64>, String)>,
    pub(crate) name_scope_local: bool,
    pub(crate) name_err: String,
    pub(crate) watch_open: bool,
    pub(crate) error_dlg: bool,
    pub(crate) error_list: Vec<sheetcore::errors::Issue>,
    pub(crate) ec_options: bool,
    pub(crate) link_dlg: Option<(sheet_edit_target::SheetEditTarget, Box<SheetLinkDraft>)>,
    pub(crate) link_err: String,
    pub(crate) xlink_dlg: bool,
    pub(crate) outline_set_dlg: bool,
}

impl FormulaDialogsState {
    pub(crate) fn picking_sheet_link(&self) -> bool {
        self.link_dlg.as_ref().is_some_and(|(_, draft)| draft.picking.is_some())
    }
}

/// 8g. 单元格/条件格式/工作表操作对话框状态（26 字段）。
pub(crate) struct CellSheetDialogsState {
    pub(crate) paste_special: bool,
    pub(crate) ps_kind: u8,
    pub(crate) ps_transpose: bool,
    pub(crate) ps_op: u8,
    pub(crate) ps_skip_blanks: bool,
    pub(crate) cf_mgr: bool,
    pub(crate) cf_quick: bool,
    pub(crate) cf_v1: String,
    pub(crate) cf_v2: String,
    pub(crate) cf_rule_dlg: Option<Box<wps_menus::CfRuleDlgState>>,
    pub(crate) spark_dlg: Option<Box<SparkDlg>>,
    pub(crate) rich_dlg: Option<RichDlg>,
    pub(crate) hyper_dlg: Option<crate::small_dialogs::cell_sheet::HyperlinkDraft>,
    /// 非网页外部超链接（本地文件 / UNC / `file://` / 自定义协议）二次安全确认弹窗。
    pub(crate) hyper_confirm_dlg: Option<String>,
    pub(crate) symbol_dlg: bool,
    // Stable worksheet identity, never the mutable tab position.
    pub(crate) rename_sheet: Option<(u64, String)>,
    pub(crate) sheet_move_dlg: Option<SheetMoveDlg>,
    pub(crate) size_dlg: Option<(bool, f32)>,
    pub(crate) zoom_dlg: Option<f32>,
    pub(crate) unhide_open: bool,
    pub(crate) sheet_list_open: bool,
    pub(crate) sheet_list_query: String,
    pub(crate) views_open: bool,
    pub(crate) view_new: Option<String>,
    pub(crate) goto_dlg: Option<wps_menus::GotoDlgState>,
    pub(crate) fill_series_dlg: Option<wps_menus::FillSeriesDlgState>,
    pub(crate) shift_cells_dlg: Option<ShiftCellsDlg>,
}

/// 8h. 审阅/修订/审计溯源/简繁/校对/辅助功能对话框状态（17 字段）。
pub(crate) struct ReviewDialogsState {
    pub(crate) rev_open: bool,
    pub(crate) rev_msg: String,
    pub(crate) rev_filter_who: String,
    pub(crate) rev_filter_kw: String,
    pub(crate) rev_filter: crate::audit_view::AuditFilter,
    pub(crate) audit_blame_popup: Option<(String, u32, u32)>,
    pub(crate) audit_archive_msg: Option<(bool, String)>,
    pub(crate) zh_preview_dlg: bool,
    pub(crate) zh_preview: Vec<(usize, u32, u32, String, String)>,
    pub(crate) zh_preview_all_sheets: bool,
    pub(crate) zh_preview_sheet: Option<usize>,
    pub(crate) zh_preview_variant: sheetcore::zhconv::Variant,
    pub(crate) proof_dlg: bool,
    pub(crate) proof_list: Vec<sheetcore::proof::ProofIssue>,
    pub(crate) proof_scope: Option<crate::small_dialogs::review_security::ProofScope>,
    pub(crate) proof_revision: u64,
    pub(crate) proof_rules: sheetcore::proof::ProofRules,
    pub(crate) proof_only_sel: bool,
    pub(crate) a11y_open: bool,
    pub(crate) a11y_list: Vec<sheetcore::a11y::Issue>,
    pub(crate) a11y_scan_stamp: Option<u64>,
}

/// 8i. 保护、加密口令与数字签名对话框状态（7 字段）。
pub(crate) struct SecurityDialogsState {
    pub(crate) protect_dlg: Option<ProtectDlg>,
    pub(crate) pw_prompt: Option<(PathBuf, String, String)>,
    pub(crate) modify_password_prompt: Option<(u64, String, bool)>,
    pub(crate) resign_dialog: Option<document_sign_ui::ResignDialog>,
    pub(crate) native_edit_dialog: Option<native_edit_ui::PrivatePartEdit>,
    pub(crate) enc_dlg: Option<crate::doc_io::dialogs::EncryptDialog>,
    pub(crate) file_sharing_dlg: Option<Box<crate::file_sharing_ui::FileSharingDialog>>,
    /// 后台读取别的文件时要打开密码
    pub(crate) file_passwords: crate::file_password::FilePasswords,
}

/// 8j. 协作面板、图表/对象、宏与应用关于/账户/选项弹窗状态（18 字段）。
pub(crate) struct CollabChartAppDialogsState {
    pub(crate) members_open: bool,
    pub(crate) members_join_error: Option<String>,
    pub(crate) join_addr: String,
    /// 加入其他共享表格时独立输入的口令（与当前标签自身的 `doc.collab.room_password` 隔离）
    pub(crate) join_password: String,
    pub(crate) chart_edit: Option<Box<sheetcore::charts::Chart>>,
    pub(crate) chart_src: String,
    pub(crate) chart_reload_src: bool,
    pub(crate) chart_mgr: bool,
    pub(crate) tb_dlg: Option<crate::canvas_objects::ObjectDraft<sheetcore::textbox::TextBox>>,
    pub(crate) shape_studio_tab: u8,
    pub(crate) shape_studio_pending_undo: Option<(usize, String, Vec<sheetcore::textbox::TextBox>)>,
    pub(crate) pic_crop_dlg: Option<usize>,
    pub(crate) macro_win: Option<(Vec<sheetcore::vba_src::VbaModule>, usize)>,
    pub(crate) macro_run_dlg: Option<String>,
    pub(crate) macro_result_dlg: Option<(String, PathBuf)>,
    pub(crate) about_open: bool,
    pub(crate) help_open: bool,
    pub(crate) profile_open: bool,
    pub(crate) profile_draft: String,
    pub(crate) profile_msg: String,
    pub(crate) options_dlg_open: bool,
    pub(crate) options_dlg_tab: u8,
    pub(crate) name_onboarding: Option<NameOnboardingDialog>,
    pub(crate) delete_sheet_confirm: Option<DeleteSheetConfirm>,
    pub(crate) embed_prompt: Option<Box<crate::canvas_objects::EmbedPrompt>>,
}

/// 8. 全部对话框状态集合（10 子域，合计 157 字段）。
pub(crate) struct DialogsState {
    pub(crate) field_pick: Option<Box<crate::app_dialogs::range_picker::FieldPick>>,
    pub(crate) format: FormatDialogState,
    pub(crate) page_setup: PageSetupDialogState,
    pub(crate) note: NoteDialogState,
    pub(crate) data: Box<DataDialogsState>,
    pub(crate) what_if: WhatIfDialogsState,
    pub(crate) formula: FormulaDialogsState,
    pub(crate) cell_sheet: CellSheetDialogsState,
    pub(crate) review: ReviewDialogsState,
    pub(crate) security: SecurityDialogsState,
    pub(crate) collab_chart_app: CollabChartAppDialogsState,
}

impl DialogsState {
    /// Keep the input guards independent of which address field owns the pick.
    /// The owning dialog also controls its own modal flag and document lifetime.
    pub(crate) fn picking_dialog_range(&self) -> bool {
        self.field_pick.is_some() || self.formula.picking_sheet_link()
            || self.cell_sheet.spark_dlg.as_deref().is_some_and(SparkDlg::picking)
    }

    /// 切换文档标签时关闭全部单文档绑定对话框，杜绝跨标签静默误写。
    /// `preserve_edit == true`（跨工作簿公式/函数向导拾取）时保留 `formula.fn_wizard`。
    pub(crate) fn close_doc_bound_on_switch(&mut self, preserve_edit: bool) {
        self.field_pick = None;
        self.note.note_edit = None;
        self.note.note_edit_sheet = 0;
        self.note.note_focus_requested = false;
        self.note.note_edit_anchor = None;
        self.note.note_reply_buf.clear();
        self.note.note_editor_ui.reset();

        self.data.filter_popup = None;
        self.data.filter_expanded_years.clear();
        self.data.filter_expanded_months.clear();
        self.data.dv_edit = None;
        self.data.dv_edit_meta = DvEditMeta::default();
        self.data.dv_quick = false;
        self.data.data_dlg = None;
        self.data.sort_warn_dlg = None;
        self.data.split_confirm.clear();
        self.data.dedup_dlg = None;
        self.data.adv_filter_dlg = None;
        self.data.adv_filter_job = None;
        self.data.st_dlg = None;
        self.data.ff_dlg = None;
        self.data.cs_dlg = None;
        self.data.fc_dlg = None;
        self.data.wps_data_dialog = None;
        self.data.batch_image_tools = None;
        self.data.image_viewer = None;
        self.data.wb_slimmer_dlg = None;
        self.data.cascade_dv_wizard = None;
        self.data.csv_export_dlg = None;

        self.what_if.goal_preview = None;
        self.what_if.goal_dlg = false;
        self.what_if.solver = None;
        self.what_if.goal_msg.clear();
        self.what_if.scen_dlg = false;
        self.what_if.scen_sel = None;
        self.what_if.dtable_dlg = false;

        self.format.fmt_dlg = false;
        self.format.rich_edit_mode = false;
        self.format.fmt_merge_pending = None;

        self.page_setup.page_setup_open = false;
        self.page_setup.pagination_cache = None;
        self.page_setup.ui = Box::default();
        self.page_setup.hf_dlg = false;
        self.page_setup.print_preview = false;

        if !preserve_edit {
            self.formula.fn_wizard = None;
        }
        self.formula.eval_formula_dlg = None;
        self.formula.name_mgr = false;
        self.formula.name_edit_idx = None;
        self.formula.name_edit_origin = None;
        self.formula.name_err.clear();
        self.formula.watch_open = false;
        self.formula.error_dlg = false;
        self.formula.error_list.clear();
        self.formula.link_dlg = None;
        self.formula.link_err.clear();
        self.formula.outline_set_dlg = false;

        self.cell_sheet.paste_special = false;
        self.cell_sheet.cf_mgr = false;
        self.cell_sheet.cf_quick = false;
        self.cell_sheet.cf_rule_dlg = None;
        self.cell_sheet.spark_dlg = None;
        self.cell_sheet.rich_dlg = None;
        self.cell_sheet.hyper_dlg = None;
        self.cell_sheet.hyper_confirm_dlg = None;
        self.cell_sheet.symbol_dlg = false;
        self.cell_sheet.rename_sheet = None;
        self.cell_sheet.sheet_move_dlg = None;
        self.cell_sheet.size_dlg = None;
        self.cell_sheet.zoom_dlg = None;
        self.cell_sheet.unhide_open = false;
        self.cell_sheet.sheet_list_open = false;
        self.cell_sheet.views_open = false;
        self.cell_sheet.view_new = None;
        self.cell_sheet.goto_dlg = None;
        self.cell_sheet.fill_series_dlg = None;
        self.cell_sheet.shift_cells_dlg = None;

        self.review.rev_open = false;
        self.review.rev_msg.clear();
        self.review.audit_blame_popup = None;
        self.review.audit_archive_msg = None;
        self.review.zh_preview_dlg = false;
        self.review.zh_preview.clear();
        self.review.proof_dlg = false;
        self.review.proof_list.clear();
        self.review.proof_scope = None;
        self.review.a11y_open = false;
        self.review.a11y_list.clear();
        self.review.a11y_scan_stamp = None;

        self.security.protect_dlg = None;
        self.security.modify_password_prompt = None;
        self.security.resign_dialog = None;
        self.security.native_edit_dialog = None;
        self.security.enc_dlg = None;
        self.security.file_sharing_dlg = None;

        self.collab_chart_app.tb_dlg = None;
        self.collab_chart_app.shape_studio_pending_undo = None;
        self.collab_chart_app.pic_crop_dlg = None;
        self.collab_chart_app.chart_edit = None;
        self.collab_chart_app.chart_mgr = false;
        self.collab_chart_app.chart_reload_src = false;
        self.collab_chart_app.macro_win = None;
        self.collab_chart_app.macro_run_dlg = None;
        self.collab_chart_app.members_join_error = None;
        self.collab_chart_app.name_onboarding = None;
        self.collab_chart_app.delete_sheet_confirm = None;
        self.collab_chart_app.embed_prompt = None;
    }
}

/// 9. 派生渲染、布局、条件格式、校验、统计与图像纹理缓存（30 字段）。
pub(crate) struct RenderCacheState {
    pub(crate) view_axes_cache: RefCell<Option<ViewAxesCache>>,
    pub(crate) cf_stats: sheetcore::cf::CfStats,
    pub(crate) cf_stats_gen: u64,
    pub(crate) paint_merges: sheetcore::merges::MergeIndex,
    pub(crate) normal_page_breaks: grid_render_cache::PageBreaks,
    pub(crate) cf_inputs: grid_render_cache::Rules,
    pub(crate) outline_cache: Option<((u64, u64, u64), Arc<OutlineGroups>)>,
    pub(crate) page_geometry: Option<((u64, u64, u64, u64, u8, u32), sheetcore::page::PageSetup, Arc<PageGeo>)>,
    pub(crate) cf_cache: Option<grid_render_cache::CfViewportCache>,
    pub(crate) stat_cache: Option<(StatsKey, StatsAcc, Option<Arc<sheetcore::Sheet>>)>,
    pub(crate) diagnostics: diagnostic_cache::Diagnostics,
    pub(crate) error_marks: HashSet<(u32, u32)>,
    pub(crate) error_marks_rev: u64,
    pub(crate) cycles: Vec<(u32, u32)>,
    pub(crate) dv_cache: Vec<String>,
    pub(crate) dv_source: Option<(u64, u64, u64, u64, u32, u32)>,
    pub(crate) dv_filtered: Option<(String, Vec<usize>)>,
    pub(crate) name_box_match_cache: RefCell<Option<NameBoxMatches>>,
    pub(crate) page_scale_cache: RefCell<Option<(PageScaleCacheKey, i32)>>,
    pub(crate) invalid_cells: BTreeSet<(u32, u32)>,
    pub(crate) invalid_view: Option<(u64, u64, u64)>,
    pub(crate) invalid_job: Option<validation::InvalidJob>,
    pub(crate) validation_cells: Vec<(u64, u64)>,
    pub(crate) validation_doc_gen: u64,
    pub(crate) validation_scope_fp: u64,
    pub(crate) validation_gen: u64,
    pub(crate) invalid_gen: u64,
    pub(crate) stats_job: Option<StatsJob>,
    pub(crate) stats_worker: Option<StatsWorker>,
    pub(crate) img_cache: ImgCache,
    pub(crate) image_links: cell_images::ImageLinks,
    /// 最近一帧的 `egui::Context`（供自动换行行高测算复用真实字形度量）。
    pub(crate) ui_ctx: Option<egui::Context>,
}

impl RenderCacheState {
    pub(crate) fn invalidate_on_doc_switch(&mut self) {
        self.cf_inputs.on_doc_switch(
            &mut self.cf_stats,
            &mut self.cf_cache,
            self.cf_stats_gen,
        );
        self.cf_stats_gen = u64::MAX;
        self.paint_merges = Default::default();
        *self.view_axes_cache.borrow_mut() = None;
        self.normal_page_breaks.on_doc_switch();
        self.outline_cache = None;
        self.page_geometry = None;
        self.stat_cache = None;
        *self.name_box_match_cache.borrow_mut() = None;
        *self.page_scale_cache.borrow_mut() = None;
        self.diagnostics.on_doc_switch(
            &mut self.error_marks,
            &mut self.error_marks_rev,
            &mut self.cycles,
        );
        self.dv_cache.clear();
        self.dv_source = None;
        self.dv_filtered = None;
        self.invalid_cells.clear();
        self.invalid_view = None;
        self.invalid_job = None;
        self.validation_cells.clear();
        self.validation_doc_gen = 0;
        self.validation_scope_fp = 0;
        self.validation_gen = 0;
        self.invalid_gen = u64::MAX;
        self.stats_job = None;
    }
}

/// 10. 无界面验收与性能探针标志及事件注入队列（34 字段）。
pub(crate) struct ProbeState {
    pub(crate) reveal_probe_selection: bool,
    pub(crate) dump_once: bool,
    pub(crate) dump_accum: String,
    pub(crate) a11y_step: Option<A11yStep>,
    pub(crate) async_save_fired: bool,
    pub(crate) key_seq: Vec<String>,
    pub(crate) key_frames: u32,
    pub(crate) type_seq: Vec<(u32, String)>,
    pub(crate) type_frames: u32,
    pub(crate) cmd_seq: Vec<(u32, String)>,
    pub(crate) cmd_frames: u32,
    pub(crate) macro_ran: bool,
    pub(crate) tabs_done: bool,
    pub(crate) paste_done: bool,
    pub(crate) probe_done: bool,
    pub(crate) style_done: bool,
    pub(crate) struct_done: bool,
    pub(crate) macro_done: bool,
    pub(crate) a_done: bool,
    pub(crate) b5_done: bool,
    pub(crate) b6_done: bool,
    pub(crate) c2_done: bool,
    pub(crate) b3_done: bool,
    pub(crate) b1_done: bool,
    pub(crate) d3_done: bool,
    pub(crate) b4_done: bool,
    pub(crate) probe_at: Instant,
    pub(crate) ribbon_probe_done: bool,
    pub(crate) frame_probe: Option<FrameProbe>,
    pub(crate) pending_autofit: Option<(bool, u32)>,
    pub(crate) chart_auto: bool,
    pub(crate) shot_path: Option<PathBuf>,
    pub(crate) shot_frames: u32,
    pub(crate) shot_sent: bool,
    // ProbeState 最后析构，所有文档和后台组件都先释放。
    #[cfg(test)]
    pub(crate) _test_env: Option<crate::test_env::TestEnv>,
}

#[cfg(test)]
mod linked_snapshot_boundary {
    use super::*;
    #[test]
    fn an_edit_after_the_save_capture_is_not_promoted_by_its_late_receipt() {
        let mut e=SourceXlinkHistoryEntry {
            key:XlinkHistoryKey::LocalEntry(1),dependents:vec![],applied:true,saved:false,at_snapshot:None
        };
        e.applying(false,Some(17));
        e.applying(true,Some(17));
        e.applying(false,Some(17));
        e.mark_saved(Some(17));
        assert!(e.saved);
        assert!(!e.applied);
        e.mark_saved(Some(29));
        assert!(!e.saved);
        e.applying(true,None);
        assert!(!e.saved);
    }
}
