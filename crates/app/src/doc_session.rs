//! 单文档会话（`DocSession`）与单文档生命周期状态域（`DocState`）。
//!
//! 本模块与顶层 UI 宿主完全解耦：
//! - `DocCore` 固定封装 9 个高频单文档核心字段，与活动工作簿采用穷尽解构对称搬运；
//! - `DocState` 聚合所有其余单文档生命周期字段（视图、计算/后台依赖、协同、审计、加载诊断、批注锚点、分析辅助、并排比较），
//!   在切文档标签、新建标签与关闭标签时以 `std::mem::replace` 原子换入换出，从类型层根除跨标签状态串扰；
//! - `TabSlot` 统一承载活动标签（`Active`）与后台挂起标签（`Parked(Box<DocSession>)`）。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Instant;

use eframe::egui::{self, Vec2};
use sheetcore::model::Workbook;
use sheetcore::sync::Peer;

use crate::audit_ui::DocAuditState;
use crate::cell_shift;
use crate::collab_outbox::{CollabOutbox, SessionExitReason, SessionExitReport};
use crate::data_reorder;
use crate::debug_flags;
use crate::document_tasks::{CalculatedSnapshot, DocumentTasks};
use crate::net;
use crate::session_lock;
use crate::ui_prefs;
use crate::{EditSpot, HostHeartbeat, NoticeBanner};

/// RAII 选主凭证：只要后台预检线程成功抢得 `.elect`（尚未交由活跃宿主 `Net` 接管），
/// 无论因切标签、关文档、取消、通道断开还是并发前置条件失效而中止，都会自动释放该 `.elect`，
/// 防止僵尸选主卡阻塞其他成员 20 秒。
pub(crate) struct ElectedGuard {
    path: PathBuf,
    session_id: String,
    pub(crate) legacy_ports: Vec<u16>,
    armed: bool,
}

impl ElectedGuard {
    pub(crate) fn new(path: PathBuf, session_id: String) -> Self {
        Self {
            path,
            session_id,
            legacy_ports: Vec::new(),
            armed: true,
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    pub(crate) fn release_now(mut self) {
        if self.armed {
            self.armed = false;
            session_lock::release_election_for(&self.path, &self.session_id);
        }
    }
}

impl Drop for ElectedGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let path = std::mem::take(&mut self.path);
        let session_id = std::mem::take(&mut self.session_id);
        if session_lock::is_remote_network_share(&path) {
            let fallback_path = path.clone();
            let fallback_sid = session_id.clone();
            if std::thread::Builder::new()
                .name("cellan-elect-release".into())
                .spawn(move || {
                    session_lock::release_election_for(&path, &session_id);
                })
                .is_err()
            {
                session_lock::release_election_for(&fallback_path, &fallback_sid);
            }
        } else {
            session_lock::release_election_for(&path, &session_id);
        }
    }
}

/// 异步宿主启动/接任/自动发现预检类型。
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum HostStartKind {
    ManualStart,
    AutoHost,
    Promote {
        old_addr: String,
        original_room_id: String,
        host_closed_gracefully: bool,
    },
    AutoJoin,
}

impl HostStartKind {
    pub(crate) fn is_explicit_user_intent(&self) -> bool {
        matches!(self, Self::ManualStart | Self::Promote { .. })
    }

    pub(crate) fn is_promotion(&self) -> bool {
        matches!(self, Self::Promote { .. })
    }
}

/// 后台宿主启动/接任预检的完整结构化结果（在工作线程完成锁文件读写、TCP 探活与选主后回传 UI 线程收口）。
pub(crate) enum HostStartPreflightOutcome {
    ReadyToHost {
        session_id: String,
        started_ms: u64,
        election: Option<ElectedGuard>,
        is_remote_share: bool,
        mark_auto_join_tried: bool,
    },
    DeferToHost {
        info: session_lock::LockInfo,
        mark_auto_join_tried: bool,
    },
    FirewalledHost {
        info: session_lock::LockInfo,
        write_hint_sent: bool,
        mark_auto_join_tried: bool,
    },
    OldHostStillOnline {
        old_addr: String,
    },
    ElectionBusy {
        mark_auto_join_tried: bool,
    },
    /// 已抢到选主，但磁盘内容与本机已知版本不同（`changed`）或暂时读不到
    DiskNotVerified {
        changed: bool,
    },
    NoAction,
    Cancelled,
}

impl HostStartPreflightOutcome {
    pub(crate) fn release_election_now(self) {
        if let Self::ReadyToHost {
            election: Some(guard),
            ..
        } = self
        {
            guard.release_now();
        }
    }
}

/// 已通过预检并取得选主凭证的就绪宿主启动参数（由 `apply_host_start_outcome` 同步移交给 `start_host_with_options` 立即消费）。
pub(crate) struct ReadyHostStart {
    pub(crate) session_id: String,
    pub(crate) started_ms: u64,
    pub(crate) election: Option<ElectedGuard>,
    pub(crate) is_remote_share: bool,
    pub(crate) is_promotion: bool,
    pub(crate) wake_ctx: Option<egui::Context>,
}

/// 正在后台进行的单文档宿主启动/接任/自动发现预检任务。
pub(crate) struct PendingHostStart {
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) path: Option<PathBuf>,
    pub(crate) kind: HostStartKind,
    pub(crate) allow_auto_join: bool,
    pub(crate) cancelled: Arc<AtomicBool>,
    pub(crate) rx: Receiver<HostStartPreflightOutcome>,
}

impl PendingHostStart {
    pub(crate) fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

impl Drop for PendingHostStart {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(crate) fn default_auto_share() -> bool {
    debug_flags::auto_share_enabled()
}

pub(crate) fn opening_zoom(sheet_percent: u16) -> f32 {
    debug_flags::var("SC_ZOOM")
        .and_then(|v| v.parse::<f32>().ok())
        .map(|z| z.clamp(0.5, 2.5))
        .unwrap_or_else(|| f32::from(sheet_percent.clamp(10, 400)) / 100.0)
}

/// UI-16：每张工作表自己的视图状态，按 Sheet.identity 绑定。
/// 不能按索引存：重排、改名、删除后索引会变；identity 在运行期稳定。
#[derive(Clone)]
pub(crate) struct SheetViewState {
    pub(crate) sel: (u32, u32),
    pub(crate) sel_end: (u32, u32),
    /// 合并区反向拖选或 Tab 移动活动格后，两个端点可能无法表达整个选区。
    pub(crate) selection_bounds: Option<(u32, u32, u32, u32)>,
    pub(crate) extra_sel: Vec<(u32, u32, u32, u32)>,
    pub(crate) scroll: Vec2,
    pub(crate) zoom: f32,
    /// UI-16.1：普通/页面布局/分页预览是每张表各自的视图状态
    pub(crate) view_mode: u8,
    pub(crate) split_panes: Option<(u32, u32)>,
    pub(crate) split_scroll: Vec2,
}

impl Default for SheetViewState {
    fn default() -> Self {
        Self {
            sel: (0, 0),
            sel_end: (0, 0),
            selection_bounds: None,
            extra_sel: Vec::new(),
            scroll: Vec2::ZERO,
            zoom: 1.0,
            view_mode: 0,
            split_panes: None,
            split_scroll: Vec2::ZERO,
        }
    }
}

/// 冻结的 9 个高频单文档核心投影字段。
///
/// 活动文档在顶层保持同名投影字段以维持原生 split-borrow 与全仓测试稳定；
/// 停放与激活统一通过穷尽解构本结构体完成，确保编译期 100% 对称搬运。
pub(crate) struct DocCore {
    pub(crate) wb: Workbook,
    pub(crate) undo: sheetcore::undo::UndoStack,
    pub(crate) sheet_idx: usize,
    pub(crate) sel: (u32, u32),
    pub(crate) sel_end: (u32, u32),
    pub(crate) doc_gen: u64,
    pub(crate) doc_uid: u64,
    pub(crate) tasks: Box<DocumentTasks>,
    pub(crate) net: Option<net::Net>,
}

/// 单文档视图与选区状态（13 字段）。
pub(crate) struct DocViewState {
    /// Ctrl+点击追加的多块选区
    pub(crate) extra_sel: Vec<(u32, u32, u32, u32)>,
    /// 单调递增的多选区变更版本号，供 `SelectionIndex` 等派生缓存 O(1) 判定命中
    pub(crate) extra_sel_rev: u64,
    pub(crate) scroll: Vec2,
    /// 缩放
    pub(crate) zoom: f32,
    /// 工作簿视图：0 普通 1 页面布局 2 分页预览
    pub(crate) view_mode: u8,
    pub(crate) show_gridlines: bool,
    pub(crate) show_headings: bool,
    /// 显示公式（Ctrl+`）：单元格里画公式文本而不是结果
    pub(crate) show_formulas: bool,
    /// 显示分页虚线
    pub(crate) show_pages: bool,
    pub(crate) split_panes: Option<(u32, u32)>,
    pub(crate) split_scroll: Vec2,
    /// UI-16：按工作表 identity 保存的每表视图（切表时保存/恢复）
    pub(crate) sheet_views: HashMap<u64, SheetViewState>,
    /// 工作表标签条的横向滚动量
    pub(crate) tab_scroll: f32,
}

impl DocViewState {
    pub(crate) fn select_view_mode(&mut self, mode: u8, page: &sheetcore::page::PageSetup) -> bool {
        if self.view_mode == mode {
            return false;
        }
        // Keep explicit breaks draggable in Normal view after a preview.
        // A preview with only automatic breaks should not leave a guide behind.
        let manual = !page.row_breaks.is_empty() || !page.col_breaks.is_empty();
        self.show_pages = mode == 2 || (mode == 0 && self.view_mode == 2 && manual);
        self.view_mode = mode;
        true
    }

    #[inline]
    pub(crate) fn bump_extra_sel_rev(&mut self) {
        self.extra_sel_rev = self.extra_sel_rev.wrapping_add(1);
    }

    pub(crate) fn new_blank() -> Self {
        Self {
            extra_sel: Vec::new(),
            extra_sel_rev: 0,
            scroll: Vec2::ZERO,
            zoom: opening_zoom(100),
            view_mode: 0,
            show_gridlines: !debug_flags::is_set("SC_VIEW_OFF"),
            show_headings: !debug_flags::is_set("SC_VIEW_OFF"),
            show_formulas: false,
            show_pages: false,
            split_panes: None,
            split_scroll: Vec2::ZERO,
            sheet_views: HashMap::new(),
            tab_scroll: 0.0,
        }
    }
}

/// 小表试算和后台求解均使用求解开始时的工作表、版本、输入框和写入坐标。
pub(crate) struct GoalSeekBasis {
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) doc_gen: u64,
    pub(crate) sheet_identity: u64,
    pub(crate) si: usize,
    pub(crate) vr: u32,
    pub(crate) vc: u32,
    pub(crate) parameters: [String; 3],
}

impl GoalSeekBasis {
    pub(crate) fn matches(
        &self,
        doc_uid: u64,
        wb_epoch: u64,
        doc_gen: u64,
        si: usize,
        sheet_identity: Option<u64>,
        parameters: [&str; 3],
    ) -> bool {
        self.doc_uid == doc_uid
            && self.wb_epoch == wb_epoch
            && self.doc_gen == doc_gen
            && self.si == si
            && Some(self.sheet_identity) == sheet_identity
            && self.parameters == parameters
    }
}

pub(crate) struct BgGoalSeekDone {
    pub(crate) basis: GoalSeekBasis,
    pub(crate) res: Result<f64, String>,
}

/// 异步合并计算回传载荷（外部工作簿读取与计划计算均在后台线程完成）。
pub(crate) struct BgConsolidateDone {
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) doc_gen: u64,
    pub(crate) sheet_identity: u64,
    pub(crate) at: (u32, u32),
    pub(crate) func: sheetcore::consolidate::ConsFn,
    pub(crate) sources: String,
    pub(crate) row_labels: bool,
    pub(crate) col_labels: bool,
    pub(crate) result: Result<sheetcore::consolidate::ConsPlan, String>,
}

/// 异步方案摘要回传载荷（大工作簿下在后台完成依赖图与多方案试算）。
pub(crate) struct BgScenarioSummaryDone {
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) doc_gen: u64,
    pub(crate) sheet_identity: u64,
    pub(crate) focus: (usize, u32, u32),
    pub(crate) keys: Vec<(u32, u32)>,
    pub(crate) result_cells: Vec<(u32, u32)>,
    pub(crate) scenarios: Vec<sheetcore::scenarios::Scenario>,
    pub(crate) rows: Vec<Vec<sheetcore::model::Value>>,
}

/// 异步模拟运算表回传载荷（大工作簿下在后台完成 `eval_data_tables_in_workbook` 求值）。
pub(crate) struct BgDataTableDone {
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) doc_gen: u64,
    pub(crate) sheet_identity: u64,
    pub(crate) si: usize,
    pub(crate) mode: &'static str,
    pub(crate) out_rect: (u32, u32, u32, u32),
    pub(crate) cells: Vec<((u32, u32), sheetcore::model::Cell)>,
}

/// 单文档依赖图、后台重算与公式求值通道状态（19 字段）。
pub(crate) struct DocCalcState {
    pub(crate) parked_pivot: Option<Box<crate::pivot_ui::ParkedPivotRefresh>>,
    /// 手动计算模式
    pub(crate) manual_calc: bool,
    /// 依赖图：编辑后只重算受影响的公式
    pub(crate) deps: Arc<sheetcore::formula::deps::Deps>,
    /// 当前文档的依赖图是否已经构建完毕（避免无公式大表每次删除/粘贴重复全表扫描）
    pub(crate) deps_built: bool,
    /// 大文件依赖图还在后台准备，先别让用户编辑
    pub(crate) deps_pending: bool,
    /// 已同步到 UI 缓存的 `wb.coord_epoch()` 值（任一本地/远端/撤销坐标变更自动失效缓存）
    pub(crate) last_seen_coord_epoch: u64,
    /// 后台异步依赖图构建通道：(doc_uid, wb_epoch, doc_gen, Deps)，不阻塞前台编辑
    pub(crate) bg_deps_rx: Option<crate::recalc_sched::DependencyBuild>,
    /// Undo and redo requests that follow a PivotTable refresh still being computed. They stay
    /// with their document and run when it is in front and the refresh is in the history.
    pub(crate) waiting_undo: Vec<crate::pivot_ui::WaitingUndo>,
    /// 静默无遮罩后台公式补算通道：(doc_uid, wb_epoch, doc_gen, snapshot, deps)
    pub(crate) bg_recalc_rx: Option<
        Receiver<(
            u64,
            u64,
            u64,
            CalculatedSnapshot,
            Option<Box<sheetcore::formula::deps::Deps>>,
        )>,
    >,
    pub(crate) bg_recalc_cancel: Option<Arc<AtomicBool>>,
    /// Formulas done / total for a full background recalculation (valid while `bg_recalc_rx` is set).
    pub(crate) bg_recalc_progress: Arc<(AtomicUsize, AtomicUsize)>,
    /// 后台重算期间发生的并发编辑单元集合，供部分采纳（不丢弃无关区域重算结果）
    pub(crate) bg_recalc_concurrent_edits: Vec<(usize, u32, u32)>,
    pub(crate) bg_recalc_wake: Option<egui::Context>,
    /// 当后台线程仍持有 `Arc<Deps>`（`strong_count > 1`）时，延迟入队的增量依赖更新
    pub(crate) pending_dep_updates: Vec<sheetcore::formula::deps::CellKey>,
    /// 打开大文件后台构建 `Deps` 期间用户提前编辑过的单元格坐标（供 `DepsReady`/`Recalced` 增量套用）
    pub(crate) open_edited_keys: Vec<sheetcore::formula::deps::CellKey>,
    pub(crate) open_edited_keys_overflow: bool,
    /// 后台重算连续编辑防饥饿起点
    pub(crate) bg_recalc_first_dirty: Option<Instant>,
    /// Clock serial captured when an incremental background wave was dispatched while the graph
    /// still owed the day's `TODAY()` refresh. Certified on the graph only if that wave's result
    /// is adopted in full, so same-day edits stop cascading into `=TODAY()-B2`-style formulas.
    pub(crate) bg_recalc_today_serial: Option<f64>,
    /// Most recent visible grid cell bounds `(sheet_idx, r1, r2, c1, c2)` painted on screen,
    /// forwarded to `recalc_interactive_plan_with_deadline_and_viewport` so on-screen formulas
    /// update synchronously within the frame budget even when thousands of off-screen cells are dirty.
    pub(crate) last_viewport: Option<(usize, u32, u32, u32, u32)>,
    /// 异步单变量求解结果回传通道
    pub(crate) bg_goal_seek_rx: Option<Receiver<BgGoalSeekDone>>,
    /// 异步合并计算结果回传通道
    pub(crate) bg_consolidate_rx: Option<Receiver<BgConsolidateDone>>,
    /// 异步方案摘要结果回传通道
    pub(crate) bg_scenario_summary_rx: Option<Receiver<BgScenarioSummaryDone>>,
    /// 异步模拟运算表结果回传通道
    pub(crate) bg_data_table_rx: Option<Receiver<BgDataTableDone>>,
    /// 仅因公式重算（后台静默重算、F9、保存时采纳重算结果）而递增 `doc_gen` 的次数，
    /// 用于区分纯公式重算与本地/远端协作编辑。每处重算递增 `doc_gen` 时都必须同步 +1。
    pub(crate) silent_recalc_gen_bumps: u64,
    /// 仅因公式重算（打开后首次重算、F9）而递增 `wb_epoch` 的次数，用于区分纯公式重算与换表、恢复。
    pub(crate) recalc_epoch_bumps: u64,
}

impl DocCalcState {
    pub(crate) fn pending_pivot_action(&self) -> bool {
        self.parked_pivot.is_some() || !self.waiting_undo.is_empty()
    }

    pub(crate) fn new_blank() -> Self {
        Self {
            parked_pivot: None,
            waiting_undo: Vec::new(),
            manual_calc: false,
            deps: sheetcore::formula::deps::Deps::empty().into(),
            deps_built: true,
            deps_pending: false,
            last_seen_coord_epoch: 0,
            bg_deps_rx: None,
            bg_recalc_rx: None,
            bg_recalc_cancel: None,
            bg_recalc_progress: Default::default(),
            bg_recalc_concurrent_edits: Vec::new(),
            bg_recalc_wake: None,
            pending_dep_updates: Vec::new(),
            open_edited_keys: Vec::new(),
            open_edited_keys_overflow: false,
            bg_recalc_first_dirty: None,
            bg_recalc_today_serial: None,
            last_viewport: None,
            bg_goal_seek_rx: None,
            bg_consolidate_rx: None,
            bg_scenario_summary_rx: None,
            bg_data_table_rx: None,
            silent_recalc_gen_bumps: 0,
            recalc_epoch_bumps: 0,
        }
    }

    /// 记录一次由公式重算引起的 `doc_gen` 递增。
    pub(crate) fn note_recalc_gen_bump(&mut self) {
        self.silent_recalc_gen_bumps = self.silent_recalc_gen_bumps.wrapping_add(1);
    }

    /// 释放已绑定到当前文档会话的临时交互后台通道（切离/停泊标签时调用，防止大结果滞留内存或切回误报过期）。
    pub(crate) fn clear_transient_interactive_jobs(&mut self) {
        self.bg_goal_seek_rx = None;
        self.bg_consolidate_rx = None;
        self.bg_scenario_summary_rx = None;
        self.bg_data_table_rx = None;
    }

    /// 无损压缩已清空的计算期瞬态缓冲，保留活动依赖图 `deps` 以免切回标签时重建卡顿。
    pub(crate) fn compact_transient_buffers(&mut self) {
        self.clear_transient_interactive_jobs();
        if self.bg_recalc_concurrent_edits.is_empty()
            && self.bg_recalc_concurrent_edits.capacity() > 64
        {
            self.bg_recalc_concurrent_edits.shrink_to_fit();
        }
        if self.pending_dep_updates.is_empty() && self.pending_dep_updates.capacity() > 64 {
            self.pending_dep_updates.shrink_to_fit();
        }
        if self.open_edited_keys.is_empty() && self.open_edited_keys.capacity() > 64 {
            self.open_edited_keys.shrink_to_fit();
        }
    }
}

/// Per-sheet structural-shifted metadata snapshots that match the room's authoritative
/// `NetEvent::Structural` or `CellShiftOverlay` state, so `host_receipt_covers_workbook`
/// recognizes them as host-covered while keeping every `*_dirty` flag intact for failover
/// and still blocking on any subsequent local-only edit.
#[derive(Clone, Debug, Default)]
pub(crate) struct SharedStructuralMetadata {
    pub(crate) row_styles: Option<sheetcore::AxisStyles>,
    pub(crate) col_styles: Option<sheetcore::AxisStyles>,
    pub(crate) freeze: Option<Option<(u32, u32)>>,
    pub(crate) page: Option<sheetcore::page::PageSetup>,
    pub(crate) ignored_errors: Option<sheetcore::CellSet<(u32, u32)>>,
    pub(crate) charts: Option<sheetcore::SharedList<sheetcore::charts::Chart>>,
    pub(crate) sparklines: Option<Vec<sheetcore::sparkline::Sparkline>>,
    pub(crate) pictures: Option<Vec<sheetcore::pic::Picture>>,
    pub(crate) textboxes: Option<Vec<sheetcore::textbox::TextBox>>,
    pub(crate) foreign_anchors: Option<Vec<sheetcore::textbox::ForeignAnchor>>,
    pub(crate) visibility: Option<sheetcore::model::SheetVisibility>,
    pub(crate) tab_color: Option<Option<[u8; 3]>>,
    pub(crate) protection: Option<Option<sheetcore::protection::SheetProtection>>,
    pub(crate) protected_ranges: Option<Vec<sheetcore::protection::ProtectedRange>>,
    pub(crate) scenarios: Option<sheetcore::sync::ScenarioState>,
    pub(crate) sheet_view: Option<(bool, bool)>,
    pub(crate) outline_pr: Option<(bool, bool, bool)>,
    pub(crate) arrays: Option<Vec<(sheetcore::model::CellRef, (u32, u32, u32, u32))>>,
}

impl SharedStructuralMetadata {
    pub(crate) fn covers_row_styles(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.row_styles_dirty || self.row_styles.as_ref().is_some_and(|s| *s == sh.row_styles)
    }

    pub(crate) fn covers_col_styles(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.col_styles_dirty || self.col_styles.as_ref().is_some_and(|s| *s == sh.col_styles)
    }

    pub(crate) fn covers_freeze(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.freeze_dirty || self.freeze.is_some_and(|f| f == sh.freeze)
    }

    pub(crate) fn covers_page(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.page_dirty || self.page.as_ref().is_some_and(|p| *p == sh.page)
    }

    pub(crate) fn covers_ignored_errors(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.ignored_errors_dirty
            || self
                .ignored_errors
                .as_ref()
                .is_some_and(|e| *e == sh.ignored_errors)
    }

    pub(crate) fn covers_charts(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.charts_dirty || self.charts.as_ref().is_some_and(|c| *c == sh.charts)
    }

    pub(crate) fn covers_sparklines(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.sparklines_dirty
            || self
                .sparklines
                .as_ref()
                .is_some_and(|s| *s == sh.sparklines)
    }

    pub(crate) fn covers_pictures(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.pictures_dirty || self.pictures.as_ref().is_some_and(|p| *p == sh.pictures)
    }

    pub(crate) fn covers_textboxes(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.textboxes_dirty || self.textboxes.as_ref().is_some_and(|t| *t == sh.textboxes)
    }

    pub(crate) fn covers_foreign_anchors(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.foreign_anchors_dirty
            || self
                .foreign_anchors
                .as_ref()
                .is_some_and(|f| *f == sh.foreign_anchors)
    }

    pub(crate) fn covers_visibility(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.hidden_dirty || self.visibility.is_some_and(|v| v == sh.visibility())
    }

    pub(crate) fn covers_tab_color(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.tab_color_dirty || self.tab_color.is_some_and(|c| c == sh.tab_color)
    }

    pub(crate) fn covers_protection(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.protect_dirty || self.protection.as_ref().is_some_and(|p| *p == sh.protection)
    }

    pub(crate) fn covers_protected_ranges(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.protected_ranges_dirty
            || self
                .protected_ranges
                .as_ref()
                .is_some_and(|r| *r == sh.protected_ranges)
    }

    pub(crate) fn covers_scenarios(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.scenarios_dirty
            || self
                .scenarios
                .as_ref()
                .is_some_and(|s| *s == sheetcore::sync::ScenarioState::capture(sh))
    }

    pub(crate) fn covers_sheet_view(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.view_dirty
            || self
                .sheet_view
                .is_some_and(|v| v == (sh.show_gridlines, sh.show_headings))
    }

    pub(crate) fn covers_outline_pr(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.outline_pr_dirty
            || self.outline_pr.is_some_and(|o| {
                o == (
                    sh.outline_summary_below,
                    sh.outline_summary_right,
                    sh.outline_symbols,
                )
            })
    }

    pub(crate) fn covers_arrays(&self, sh: &sheetcore::Sheet) -> bool {
        let Some(synced) = self.arrays.as_ref() else {
            return true;
        };
        if synced.len() != sh.arrays.len() {
            return false;
        }
        if *synced == sh.arrays {
            return true;
        }
        let mut a = synced.clone();
        let mut b = sh.arrays.clone();
        a.sort_unstable();
        b.sort_unstable();
        a == b
    }
}

/// 待确认的跨工作簿（后台协作标签页）移动/复制工作表事务状态，挂在目标标签页的 `DocCollabState` 下，
/// 确保目标房间确认前绝不删除来源表（零丢数、零新增 `SheetApp` 顶层字段）。
#[derive(Clone, Debug)]
pub(crate) struct PendingCrossTabSheetMove {
    pub(crate) tx_id: u64,
    pub(crate) src_doc_uid: u64,
    pub(crate) src_sheet_identity: u64,
    pub(crate) src_doc_gen: u64,
    pub(crate) src_cells: sheetcore::store::CellVersion,
    pub(crate) placed_name: String,
    pub(crate) dst_title: String,
    pub(crate) copy: bool,
}

/// 检测到其他用户正在主持同一共享文件而本标签页未加入时的具体拦截原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForeignHostBlockReason {
    DirtyAutoJoinBlocked,
    Firewalled,
    JoinDenied,
    HostDemoted,
    SaveIntercepted,
}

/// 单文档记录的远端活跃宿主阻止信息（挂在 `DocCollabState` 的 `Option<Box<...>>` 中，保持栈尺寸极小）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ForeignHostBlock {
    pub(crate) path: PathBuf,
    pub(crate) host: String,
    pub(crate) user: String,
    pub(crate) session: String,
    pub(crate) reason: ForeignHostBlockReason,
}

/// Only the public identity displayed by the members panel. Credentials
/// stay with the file's regular collaboration path.
#[derive(Clone)]
pub(crate) struct DetectedHost {
    pub(crate) addr: String,
    pub(crate) session: String,
}

/// 单文档局域网协同会话、租约、文档/会话级发件箱、离线补发队列与同步基线状态。
pub(crate) struct DocCollabState {
    pub(crate) peer: Option<Peer>,
    /// 文档/会话级协作发件箱：提交点立即定序并按 `(doc_uid, session_id)` 严格 FIFO 排空
    pub(crate) outbox: CollabOutbox,
    /// First ready parked room on the next outbound pass. Holds no connection or payload.
    pub(crate) parked_outbox_turn: usize,
    /// 主动退出协作路径传递给统一退出状态机的原因上下文（单次消费）
    pub(crate) pending_exit_reason: Option<SessionExitReason>,
    /// 后台停放文档退出协作会话后回传给工作区的结构化退出报告（单次消费）
    pub(crate) last_exit_report: Option<SessionExitReport>,
    /// 远端在线协作者选区：site -> (sheet, name, color, anchor_r, anchor_c, end_r, end_c)
    pub(crate) remote: HashMap<u32, (usize, String, u8, u32, u32, u32, u32)>,
    pub(crate) peers_list: Vec<(u32, String, u8)>,
    pub(crate) room_password: String,
    /// 网盘/共享文件夹打开后静默自动开房或加入（默认开启，零配置）
    pub(crate) auto_share: bool,
    pub(crate) wb_base_hash: String,
    /// Contiguous host saves not yet covering this guest's latest edit.
    pub(crate) pending_ooxml: Option<(String, sheetcore::sync::OoxmlSaveRevision)>,
    /// 独立宿主后台心跳线程（切标签/最小化/模态系统对话框期间持续续期 `.lock`/`.elect` 与脑裂裁决）
    pub(crate) host_heartbeat: Option<HostHeartbeat>,
    /// 编辑租约（客户端看到的）
    pub(crate) locks: sheetcore::sync::LockTable,
    /// 等待授权中的编辑（初始输入）
    pub(crate) pending_edit: Option<String>,
    /// 等协作锁批准后，编辑框开在哪（格内 / 编辑栏）
    pub(crate) pending_spot: EditSpot,
    /// 我当前持有的格
    pub(crate) my_lock: Option<(usize, u32, u32)>,
    pub(crate) requested_lock: Option<(usize, u32, u32)>,
    /// 上次续期
    pub(crate) lock_renew: Instant,
    pub(crate) lock_first_at: Option<Instant>,
    /// 占用卡心跳时间
    pub(crate) lock_beat: Option<Instant>,
    /// 已经为哪个文件尝试过自动发现（避免反复重连）
    pub(crate) auto_join_tried: Option<PathBuf>,
    /// 自动加入被临时拒绝后的退避；占用卡一变就立即重试
    pub(crate) join_backoff: Option<JoinBackoff>,
    pub(crate) host_resume: Option<HostResume>,
    /// 打开共享文件后正在等待首次自动发现/加入结果（用于推迟 `refresh_pivots_on_open` 避免入房前私自弄脏工作簿，以及驱动后台打开标签完成首次共享探测）
    pub(crate) awaiting_initial_discovery: bool,
    /// 占用卡上写着的编辑者（没连上时显示在标题栏）
    pub(crate) remote_editor: Option<String>,
    /// 房间断了（可以接任宿主）
    pub(crate) room_lost: bool,
    pub(crate) joined_doc: bool,
    pub(crate) in_snapshot: bool,
    pub(crate) shift_intro: Box<cell_shift::ShiftIntro>,
    pub(crate) snapshot_is_delta: bool,
    /// 远端做过的结构改动（本地换文件后要重新套用）
    pub(crate) struct_history: Vec<(usize, sheetcore::structural::Structural)>,
    /// 已套用到当前工作簿的历史条数
    pub(crate) history_planted: usize,
    /// 上次套用时工作簿的 epoch
    pub(crate) history_last_epoch: u64,
    pub(crate) fw_blocked_peer: Option<String>,
    /// 用户主动点击「暂不提示」所忽略的防火墙拦截同事名（与实时 `fw_blocked_peer` 分离保存，
    /// 切标签停放不丢失持续的同一人提示，且在提示消失或换人前记住主动忽略意图）。
    pub(crate) fw_blocked_dismissed: Option<String>,
    /// 主持期间 WPS/Excel 先占着原文件时的占用者（空串表示 WPS 未写名字），对方关闭后清空
    pub(crate) office_editor: Option<String>,
    pub(crate) bg_editor_rx: Option<Receiver<Option<String>>>,
    pub(crate) last_cursor: Option<(usize, u32, u32, u32, u32)>,
    /// 周期发现的节流
    pub(crate) auto_tick: Option<Instant>,
    /// 协作面板 UI 状态缓存：(时间, 远端宿主地址, 是否标记目录, 是否共享路径)
    pub(crate) collab_ui_cache: Option<(Instant, Option<Arc<DetectedHost>>, bool, bool)>,
    /// 协作面板后台 SMB/锁文件探测通道与对应文档路径
    pub(crate) collab_ui_probe_rx: Option<Receiver<(Option<PathBuf>, Option<Arc<DetectedHost>>, bool, bool)>>,
    pub(crate) collab_ui_probe_path: Option<PathBuf>,
    /// 委托宿主保存等待状态
    pub(crate) delegated_save_pending: Option<(u64, Instant)>,
    /// The user stopped sharing while a save was running. Leave once it is written.
    pub(crate) leave_when_saved: bool,
    /// Clock, watermark and batch ACK at the time the member pressed Save.
    /// Later inputs raise the threshold for clearing dirty, not for answering this save.
    pub(crate) delegated_save_covers: (u64, u64, u64),
    /// The source and tab identified by the host's lock card when joining.
    pub(crate) shared_client_source: Option<(u64, PathBuf)>,
    /// Latest document generation reached exclusively through replicated cell edits.
    pub(crate) shared_cell_generation: Option<(u64, u64)>,
    /// Per-(doc_uid, sheet.identity) layout revisions whose `layout_dirty` state was synced to the collab host.
    pub(crate) synced_layout_revs: HashMap<(u64, u64), (u64, u64, u64, u64, u64)>,
    pub(crate) synced_record_metadata: HashMap<(u64, u64), data_reorder::SharedRecordMetadata>,
    pub(crate) synced_tables: HashMap<
        (u64, u64),
        (
            Vec<sheetcore::table::Table>,
            Option<sheetcore::sort_filter::Filter>,
            sheetcore::layout::HiddenIndices,
        ),
    >,
    pub(crate) synced_validations: HashMap<(u64, u64), Vec<sheetcore::dv::DataValidation>>,
    pub(crate) synced_cf: HashMap<(u64, u64), sheetcore::cf::CfSheet>,
    pub(crate) synced_structural_meta: HashMap<(u64, u64), SharedStructuralMetadata>,
    pub(crate) synced_names: Option<(
        u64,
        Vec<(String, Option<usize>, String)>,
        std::collections::BTreeSet<(String, Option<usize>)>,
    )>,
    pub(crate) synced_wb_protection: Option<
        Box<(
            u64,
            Option<sheetcore::protection::WorkbookProtection>,
            Option<sheetcore::file_sharing::FileSharing>,
        )>,
    >,
    pub(crate) synced_calc_settings: Option<(u64, sheetcore::sync::CalcSettings)>,
    pub(crate) synced_open_password_cleared: Option<u64>,
    pub(crate) synced_external_links: Option<(u64, Vec<sheetcore::xlinks::ExternalBook>, bool)>,
    pub(crate) synced_external_sources: Option<(u64, Vec<sheetcore::external::Source>)>,
    /// 跨工作簿移入/复制到本协作标签页的在途请求（目标确认后才消费并删除源表）
    pub(crate) pending_transfer_move: Option<PendingCrossTabSheetMove>,
    /// 已获目标房间确认、待工作区收口（如删除来源表与提示状态）的跨标签转移记录
    pub(crate) completed_transfer_move: Option<PendingCrossTabSheetMove>,
    /// 目标协作房间拒绝或断线取消跨标签转移时的告警信息 `(动作描述, 拒绝原因)`
    pub(crate) transfer_move_rejected: Option<(String, String)>,
    /// 宿主为在线访客登记的每成员受保护区域密码解锁授权：`(site, sheet_identity) -> Vec<ProtectedRange>`。
    pub(crate) peer_range_grants: HashMap<(u32, u64), Vec<sheetcore::protection::ProtectedRange>>,
    /// 断线重连前暂存的「我自己写的」单元格操作（所属文档 uid, 操作）
    pub(crate) rejoin_outbox: Option<(u64, Vec<sheetcore::sync::Op>)>,
    /// 与 `rejoin_outbox` 配对的房间号与统一坐标纪元 `(doc_uid, room_id, CoordEpoch)`
    pub(crate) rejoin_outbox_meta: Option<cell_shift::RejoinOutboxMeta>,
    /// 接管连接失败后仍要保留的核对基线，供自动重试时确认接任者已包含本机未保存的修改
    pub(crate) guest_rejoin: Option<Box<GuestRejoin>>,
    /// 断线瞬间工作簿 O(pages) CoW 样式基线，用于重连补发样式时的 CAS 冲突检测
    pub(crate) rejoin_style_baseline: Option<Box<sheetcore::Workbook>>,
    /// 断线期间暂存的本地样式、合并与透视表变更
    pub(crate) rejoin_style_outbox: Vec<cell_shift::RejoinStyleEntry>,
    pub(crate) rejoin_merge_outbox: Vec<cell_shift::RejoinMergeEntry>,
    pub(crate) rejoin_pivot_outbox: Vec<cell_shift::RejoinPivotEntry>,
    /// 重连坐标冲突/切换房间时被取消的未确认离线编辑本地恢复草稿
    pub(crate) cancelled_offline_drafts: Vec<cell_shift::CancelledOfflineDraft>,
    /// O(1) 去重索引：`(room_id, coord_epoch, sheet, row, col) -> index in cancelled_offline_drafts`
    pub(crate) cancelled_offline_draft_index: HashMap<cell_shift::CancelledDraftKey, usize>,
    /// 超出容量上限而被截断丢弃的冲突草稿条数
    pub(crate) cancelled_offline_drafts_dropped: usize,
    pub(crate) draft_receipt: cell_shift::DraftReceipt,
    /// 后台宿主启动/接任/自动发现预检任务（在 `tick_session_monitor` 中每帧无阻塞轮询收口）
    pub(crate) pending_host_start: Option<PendingHostStart>,
    /// 供 `apply_host_start_outcome` 同步交接给 `start_host_with_options` 的已预检选主参数（单次消费）
    pub(crate) ready_host_start: Option<ReadyHostStart>,
    /// 最近一次 UI 帧上下文（供后台预检完成后主动唤醒重绘）
    pub(crate) host_start_wake_ctx: Option<egui::Context>,
    /// 宿主断开或优雅关闭后需要立即触发一次零等待无感顺延探测
    pub(crate) urgent_failover: bool,
    /// 原宿主是通过 `HostClosing` 优雅关闭的（区分于异常崩溃/网络中断）
    pub(crate) host_closed_gracefully: bool,
    /// 原宿主优雅关闭或断线前记录的会话 ID（供 `probe_failover` 精确识别死卡/旧 `.elect`）
    pub(crate) closed_host_session: Option<String>,
    /// 单调递增的顺延唤醒序号（配合 `SessionMonitor` 零等待重探）
    pub(crate) failover_nonce: u64,
    /// 选主短暂繁忙（`ElectionBusy`）后的快速重试时刻（150-300ms）
    pub(crate) failover_retry_at: Option<Instant>,
    /// 后台标签页预取出的待处理网络事件（零拷贝交给统一 `poll_net` 消费）
    pub(crate) pending_bg_net_events: Vec<net::NetEvent>,
    /// Only attached to a prefetched frame. Direct drains have no deadline.
    pub(crate) pending_dispatch: Option<(egui::Context, Instant)>,
    /// 协作二进制媒体通道（浮动图片与单元格图片）按需优先拉取、去重缓存与另存完整性守卫状态。
    pub(crate) media: crate::collab_media::GuestMediaState,
    /// 单文档局域网协作会话边界单调代次（开房/升主/加入/全量快照/断线/拒绝/离房时严格递增）。
    pub(crate) collab_session_epoch: u64,
    /// 未加入协作但检测到其他成员正在主持本文件时的直写拦截信息（跨切标签保留）。
    pub(crate) foreign_host_block: Option<Box<ForeignHostBlock>>,
    /// 作为协作访客时，最近一次收到主持人落盘回执的本地时间 `(时, 分)`（跨切标签保留）。
    pub(crate) last_host_saved_hhmm: Option<(u8, u8)>,
}

/// 对同一张占用卡重复自动加入的退避状态。
pub(crate) struct JoinBackoff {
    /// `(会话号, 地址)`
    pub(crate) card: (String, String),
    pub(crate) failures: u32,
    pub(crate) next_try: Instant,
    /// 该会话已明确拒绝（口令、版本等）。只有换了占用卡或用户手动加入才再试
    pub(crate) blocked: bool,
    /// 口令取自占用卡。卡片可能是主持人重启前的旧卡，被拒后值得换卡重试
    pub(crate) card_secret: bool,
}

/// 失去主持资格或被拒绝入房后，自动开房前必须核对磁盘。与用户的 `auto_share` 开关相互独立。
pub(crate) struct HostResume {
    pub(crate) path: PathBuf,
    /// 磁盘内容已不是本机所知的版本，不能再用本机内容自动开房
    pub(crate) disk_changed: bool,
    pub(crate) next_try: Instant,
}

impl HostResume {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path, disk_changed: false, next_try: Instant::now() }
    }
}

/// 已入房的访客更换连接时的核对依据。连接本身可能反复失败，依据必须留到核对完成。
pub(crate) struct GuestRejoin {
    pub(crate) room_id: String,
    /// 连接失败时从 `Net` 收回，下次尝试再交给新连接。
    pub(crate) takeover: net::GuestTakeover,
    /// 离开原房间时的内容，当时的修改均已由原宿主确认。此后的改动都要单独核对。
    pub(crate) confirmed: Vec<sheetcore::Sheet>,
    pub(crate) confirmed_settings: sheetcore::cell_shift_patch::TakeoverSettings,
    /// 最近一次尝试的占用卡 `(会话号, 地址)`
    pub(crate) card: (String, String),
    pub(crate) failures: u32,
    pub(crate) retrying: bool,
    pub(crate) next_try: Instant,
}

impl DocCollabState {
    /// The bytes of a shared picture arrived. The copy kept to recognise shared state gets them
    /// too, or the picture would look like a change only this member has.
    pub(crate) fn fill_synced_pictures(
        &mut self,
        doc_uid: u64,
        parts: &[String],
        bytes: &std::sync::Arc<Vec<u8>>,
    ) {
        for ((uid, _), meta) in &mut self.synced_structural_meta {
            if *uid != doc_uid {
                continue;
            }
            for pic in meta.pictures.iter_mut().flatten() {
                if pic.data.is_none() && parts.contains(&pic.part) {
                    pic.data = Some(std::sync::Arc::clone(bytes));
                }
            }
        }
    }

    pub(crate) fn new_blank() -> Self {
        let now = Instant::now();
        Self {
            peer: None,
            outbox: CollabOutbox::new(),
            parked_outbox_turn: 0,
            pending_exit_reason: None,
            last_exit_report: None,
            remote: HashMap::new(),
            peers_list: Vec::new(),
            room_password: String::new(),
            auto_share: default_auto_share(),
            wb_base_hash: String::new(),
            pending_ooxml: None,
            host_heartbeat: None,
            locks: sheetcore::sync::LockTable::new(20_000),
            pending_edit: None,
            pending_spot: EditSpot::Grid,
            my_lock: None,
            requested_lock: None,
            lock_renew: now,
            lock_first_at: None,
            lock_beat: None,
            auto_join_tried: None,
            join_backoff: None,
            host_resume: None,
            awaiting_initial_discovery: false,
            remote_editor: None,
            room_lost: false,
            joined_doc: false,
            in_snapshot: false,
            shift_intro: Default::default(),
            snapshot_is_delta: false,
            struct_history: Vec::new(),
            history_planted: 0,
            history_last_epoch: u64::MAX,
            fw_blocked_peer: None,
            fw_blocked_dismissed: None,
            office_editor: None,
            bg_editor_rx: None,
            last_cursor: None,
            auto_tick: None,
            collab_ui_cache: None,
            collab_ui_probe_rx: None,
            collab_ui_probe_path: None,
            delegated_save_pending: None,
            leave_when_saved: false,
            delegated_save_covers: (0, 0, 0),
            shared_client_source: None,
            shared_cell_generation: None,
            synced_layout_revs: HashMap::new(),
            synced_record_metadata: HashMap::new(),
            synced_tables: HashMap::new(),
            synced_validations: HashMap::new(),
            synced_cf: HashMap::new(),
            synced_structural_meta: HashMap::new(),
            synced_names: None,
            synced_wb_protection: None,
            synced_calc_settings: None,
            synced_open_password_cleared: None,
            synced_external_links: None,
            synced_external_sources: None,
            pending_transfer_move: None,
            completed_transfer_move: None,
            transfer_move_rejected: None,
            peer_range_grants: HashMap::new(),
            rejoin_outbox: None,
            rejoin_outbox_meta: None,
            guest_rejoin: None,
            rejoin_style_baseline: None,
            rejoin_style_outbox: Vec::new(),
            rejoin_merge_outbox: Vec::new(),
            rejoin_pivot_outbox: Vec::new(),
            cancelled_offline_drafts: Vec::new(),
            cancelled_offline_draft_index: HashMap::new(),
            cancelled_offline_drafts_dropped: 0,
            draft_receipt: cell_shift::DraftReceipt::Uncopied,
            pending_host_start: None,
            ready_host_start: None,
            host_start_wake_ctx: None,
            urgent_failover: false,
            host_closed_gracefully: false,
            closed_host_session: None,
            failover_nonce: 0,
            failover_retry_at: None,
            pending_bg_net_events: Vec::new(),
            pending_dispatch: None,
            media: crate::collab_media::GuestMediaState::default(),
            collab_session_epoch: 0,
            foreign_host_block: None,
            last_host_saved_hhmm: None,
        }
    }

    pub(crate) fn set_foreign_host_block(
        &mut self,
        path: PathBuf,
        host: String,
        user: String,
        session: String,
        reason: ForeignHostBlockReason,
    ) {
        self.foreign_host_block = Some(Box::new(ForeignHostBlock {
            path,
            host,
            user,
            session,
            reason,
        }));
    }

    pub(crate) fn clear_foreign_host_block(&mut self) {
        self.foreign_host_block = None;
    }

    pub(crate) fn foreign_host_for_path<'a>(
        &'a self,
        path: Option<&PathBuf>,
    ) -> Option<&'a ForeignHostBlock> {
        let path = path?;
        let block = self.foreign_host_block.as_deref()?;
        crate::single_instance::same_path_text(&block.path, path).then_some(block)
    }

    pub(crate) fn observed_member_room(&self, path: &PathBuf, addr: &str) -> Option<String> {
        if let Some(block) = self.foreign_host_for_path(Some(path))
            && block.host == addr && !block.session.is_empty()
        {
            return Some(block.session.clone());
        }
        let (_, Some(host), _, _) = self.collab_ui_cache.as_ref()? else { return None };
        (self.collab_ui_probe_path.as_ref() == Some(path) && host.addr == addr && !host.session.is_empty())
            .then(|| host.session.clone())
    }

    #[inline]
    pub(crate) fn bump_collab_session_epoch(&mut self) -> u64 {
        self.collab_session_epoch = self.collab_session_epoch.wrapping_add(1);
        self.collab_session_epoch
    }

    /// 应用宿主心跳线程上报的一次性防火墙受阻变化事件：
    /// 提示消失（`None`）或变为另一位同事时重置此前的主动忽略意图；同一人持续触发时保留主动忽略。
    pub(crate) fn apply_fw_blocked_update(&mut self, update: Option<String>) {
        if self.fw_blocked_peer != update {
            if update.as_deref() != self.fw_blocked_dismissed.as_deref() {
                self.fw_blocked_dismissed = None;
            }
            self.fw_blocked_peer = update;
        }
    }

    /// 当前应展示在顶部防火墙协助条里的同事名（无拦截或已被用户主动忽略该同事时返回 `None`）。
    pub(crate) fn visible_fw_blocked_peer(&self) -> Option<&str> {
        let peer = self.fw_blocked_peer.as_deref()?;
        if self.fw_blocked_dismissed.as_deref() == Some(peer) {
            None
        } else {
            Some(peer)
        }
    }

    /// 记录用户主动点击「暂不提示」的忽略意图，不抹除文档上持续存在的底层连接提示状态。
    pub(crate) fn dismiss_fw_blocked_prompt(&mut self) {
        if let Some(peer) = self.fw_blocked_peer.clone() {
            self.fw_blocked_dismissed = Some(peer);
        }
    }

    /// 清空当前文档的防火墙拦截提示及主动忽略记录（用于会话结束、重新主持、降级或已放行端口）。
    pub(crate) fn clear_fw_blocked_state(&mut self) {
        self.fw_blocked_peer = None;
        self.fw_blocked_dismissed = None;
    }

    /// 停放或切离文档时清理仅限前台短暂有效的探针、光标与未授权等锁状态，保留后台协同会话、进行中的选主预检与离线补发队列。
    pub(crate) fn clear_transient_on_park(&mut self) {
        self.pending_edit = None;
        self.pending_spot = EditSpot::Grid;
        self.my_lock = None;
        self.requested_lock = None;
        self.last_cursor = None;
        self.bg_editor_rx = None;
        self.lock_beat = None;
        // The heartbeat only reports changes. Preserve both the firewall prompt
        // (including any explicit user dismissal) and the displayed Office owner
        // while this document remains parked.
        self.collab_ui_cache = None;
        self.collab_ui_probe_rx = None;
        self.collab_ui_probe_path = None;
        self.auto_join_tried = None;
        // Cancelled edits, their deduplication index and the overflow counter
        // are part of this document, not transient foreground controls.
        if self.draft_receipt == cell_shift::DraftReceipt::ConfirmClear {
            self.draft_receipt = cell_shift::DraftReceipt::Uncopied;
        }
        if self.cancelled_offline_drafts.is_empty() && self.cancelled_offline_drafts.capacity() > 64 {
            self.cancelled_offline_drafts.shrink_to_fit();
        }
        if self.cancelled_offline_draft_index.is_empty() && self.cancelled_offline_draft_index.capacity() > 64 {
            self.cancelled_offline_draft_index.shrink_to_fit();
        }
        if self.pending_bg_net_events.is_empty() && self.pending_bg_net_events.capacity() > 64 {
            self.pending_bg_net_events.shrink_to_fit();
        }
        if self
            .pending_host_start
            .as_ref()
            .is_some_and(|p| !p.kind.is_promotion())
        {
            if let Some(pending) = self.pending_host_start.take() {
                pending.cancel();
            }
        }
        self.ready_host_start = None;
    }
}

/// 单文档修订历史与防篡改审计运行态（2 字段）。
pub(crate) struct DocAuditRuntime {
    /// 修订记录（新的在后）
    pub(crate) rev: Vec<sheetcore::revision::Entry>,
    /// 当前活动文档的防篡改审计运行态
    pub(crate) audit_state: DocAuditState,
}

impl DocAuditRuntime {
    pub(crate) fn new_for_blank(wb: &Workbook) -> Self {
        Self {
            rev: Vec::new(),
            audit_state: DocAuditState::new_for_blank(wb),
        }
    }
}

/// 单文档加载诊断与绑定横幅状态（5 字段）。
pub(crate) struct DocLoadState {
    /// C14：本次打开的结构化诊断。带致命问题时禁止覆盖保存，只允许另存抢救副本。
    pub(crate) load_diag: Option<sheetcore::xlsx::LoadDiag>,
    /// 打开不完整时自动弹出的「加载问题」窗口是否显示
    pub(crate) show_load_diag: bool,
    /// 顶部可关闭分级消息条（文档专属通知随文档停放/恢复；`target_doc_uid == None` 的全局通知跨标签保留）
    pub(crate) notice: Option<NoticeBanner>,
    /// 同文档或全局待展示的低优先级/排队消息（高优先级 Error > Warn > Info 始终置顶，不被 Info 冲掉）
    pub(crate) notice_queue: Vec<NoticeBanner>,
    /// 后台轮询类通知的 (tag, 触发对象)：同一对象只提示一次，用户关闭后不再弹出
    announced: Vec<(&'static str, String)>,
}

impl Default for DocLoadState {
    fn default() -> Self {
        Self {
            load_diag: None,
            show_load_diag: false,
            notice: None,
            notice_queue: Vec::new(),
            announced: Vec::new(),
        }
    }
}

impl DocLoadState {
    /// 登记一次后台轮询通知。首次遇到该对象返回 `true`；`clear_notice_tag` 会重置登记。
    pub(crate) fn announce_once(&mut self, tag: &'static str, subject: String) -> bool {
        if self.announced.iter().any(|(t, s)| *t == tag && *s == subject) {
            return false;
        }
        self.announced.retain(|(t, _)| *t != tag);
        self.announced.push((tag, subject));
        true
    }

    fn notice_rank(level: crate::NoticeLevel) -> u8 {
        match level {
            crate::NoticeLevel::Error => 3,
            crate::NoticeLevel::Warn => 2,
            crate::NoticeLevel::Info => 1,
        }
    }

    fn same_notice_key(a: &NoticeBanner, b: &NoticeBanner) -> bool {
        match (a.tag, b.tag) {
            (Some(ta), Some(tb)) => ta == tb,
            (None, None) => a.title == b.title,
            _ => false,
        }
    }

    /// 按优先级（Error > Warn > Info）推入通知并按 tag 去重，避免低优先级提示覆盖致命错误。
    pub(crate) fn push_notice(&mut self, banner: NoticeBanner) {
        self.notice_queue.retain(|q| !Self::same_notice_key(q, &banner));
        match self.notice.take() {
            None => {
                self.notice = Some(banner);
            }
            Some(cur) if Self::same_notice_key(&cur, &banner) => {
                self.notice = Some(banner);
            }
            Some(cur) => {
                if Self::notice_rank(banner.level) >= Self::notice_rank(cur.level) {
                    self.notice_queue.push(cur);
                    self.notice = Some(banner);
                } else {
                    self.notice = Some(cur);
                    self.notice_queue.push(banner);
                }
            }
        }
    }

    /// 关闭当前顶部通知，若有排队通知则自动提升最高优先级的一条。
    pub(crate) fn dismiss_notice(&mut self) {
        self.notice = self.pop_highest_queued();
    }

    /// 按 tag 清理当前与排队中的通知；若清除了当前通知则补位下一条。
    pub(crate) fn clear_notice_tag(&mut self, tag: &str) {
        self.announced.retain(|(t, _)| *t != tag);
        self.notice_queue.retain(|n| n.tag != Some(tag));
        if self.notice.as_ref().is_some_and(|n| n.tag == Some(tag)) {
            self.notice = self.pop_highest_queued();
        }
    }

    fn pop_highest_queued(&mut self) -> Option<NoticeBanner> {
        let best_idx = self
            .notice_queue
            .iter()
            .enumerate()
            .max_by_key(|(idx, b)| (Self::notice_rank(b.level), *idx))
            .map(|(idx, _)| idx)?;
        Some(self.notice_queue.remove(best_idx))
    }
}

/// 单文档批注显示、卡片位置与回复草稿。
#[derive(Default)]
pub(crate) struct DocCommentState {
    pub(crate) reply_target: Option<(u64, sheetcore::CellRef, crate::comments_panel::ReplyRoot)>,
    pub(crate) reply_draft: String,
    /// 单格固定显示（常驻）的批注集合：`(sheet.identity, anchor CellRef)`
    pub(crate) pinned_comments: HashSet<(u64, sheetcore::model::CellRef)>,
    /// 用户手动拖拽过的批注便签偏移量：`(sheet.identity, anchor CellRef) -> 相对默认锚点偏移`
    pub(crate) comment_card_offsets: HashMap<(u64, sheetcore::model::CellRef), egui::Vec2>,
    /// 「显示全部批注」模式下用户通过卡片右上角 `×` 手动关闭显示的批注集合；
    /// 关闭「显示全部批注」或重新显式显示/固定对应批注时自动清除。
    pub(crate) hidden_in_show_all: HashSet<(u64, sheetcore::model::CellRef)>,
}

/// 单文档自定义视图、公式追踪、圈释校验、跳转栈、导入源与区域解锁授权（10 字段）。
#[derive(Default)]
pub(crate) struct DocAnalysisState {
    /// 工作表视图
    pub(crate) views: Vec<ui_prefs::SavedView>,
    pub(crate) view_active: Option<usize>,
    /// 手动编辑时已读取最新视图，即使删空也不接收更早的打开回包。
    pub(crate) views_edited: bool,
    /// 圈释无效数据
    pub(crate) circle_invalid: bool,
    /// 公式审核箭头：（来源区域行1,列1,行2,列2）→（目标行,目标列）
    pub(crate) trace_arrows: Vec<((u32, u32, u32, u32), (u32, u32))>,
    /// 跨表公式审核箭头（含目标表信息）与双击跳转弹窗
    pub(crate) trace_sheet_idx: usize,
    pub(crate) cross_sheet_traces: Vec<((u32, u32), Vec<(usize, u32, u32, u32, u32)>)>,
    pub(crate) cross_trace_popup: Option<((u32, u32), Vec<(usize, u32, u32, u32, u32)>)>,
    /// Ctrl+[ / Ctrl+] 跳转返回栈
    pub(crate) goto_history: Vec<(u64, u32, u32)>,
    /// 上次导入的外部数据（路径, 起始行, 起始列），刷新用
    pub(crate) last_import: Option<(PathBuf, u32, u32)>,
    /// 受保护工作表内已通过密码授权的区域
    pub(crate) range_grants: Vec<(u64, u64, sheetcore::protection::ProtectedRange)>,
}

/// 后台读取中的并排比较文件。
pub(crate) struct CompareLoad {
    pub(crate) path: PathBuf,
    pub(crate) result: std::sync::mpsc::Receiver<Result<Box<sheetcore::model::Workbook>, String>>,
}

/// 单文档并排比较状态。
pub(crate) struct DocCompareState {
    /// Independent transient viewport state, allocated only when painted.
    pub(crate) interaction: Option<Box<crate::app_state::GridInteractionState>>,
    /// 并排比较的第二个工作簿 + 表序号 + 滚动
    pub(crate) compare: Option<(Box<sheetcore::model::Workbook>, usize, Vec2)>,
    /// 正在后台读取的比较文件；重新选择文件时直接替换，旧结果随通道丢弃
    pub(crate) loading: Option<CompareLoad>,
    /// 同步滚动
    pub(crate) compare_sync: bool,
    /// 用独立窗口显示比较文件（否则同窗左右分栏）
    pub(crate) compare_window: bool,
}

impl DocCompareState {
    pub(crate) fn new_blank() -> Self {
        Self {
            interaction: None,
            compare: None,
            loading: None,
            compare_sync: true,
            compare_window: false,
        }
    }
}

fn next_doc_instance_epoch() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// 单文档完整非核心状态集合（8 个生命周期子域 + 实例代次）。
pub(crate) struct DocState {
    pub(crate) view: DocViewState,
    pub(crate) calc: DocCalcState,
    pub(crate) collab: DocCollabState,
    pub(crate) audit: DocAuditRuntime,
    pub(crate) load: DocLoadState,
    pub(crate) comments: Box<DocCommentState>,
    pub(crate) analysis: DocAnalysisState,
    pub(crate) compare: DocCompareState,
    /// 工作簿实例全局单调代次（新建/加载/原地恢复副本替换时严格递增，保留 `doc_uid` 仍可区分不同工作簿实例）。
    pub(crate) instance_epoch: u64,
}

impl DocState {
    pub(crate) fn new_for_blank(wb: &Workbook) -> Self {
        Self {
            view: DocViewState::new_blank(),
            calc: DocCalcState::new_blank(),
            collab: DocCollabState::new_blank(),
            audit: DocAuditRuntime::new_for_blank(wb),
            load: DocLoadState::default(),
            comments: Box::default(),
            analysis: DocAnalysisState::default(),
            compare: DocCompareState::new_blank(),
            instance_epoch: next_doc_instance_epoch(),
        }
    }

    #[inline]
    pub(crate) fn bump_instance_epoch(&mut self) -> u64 {
        self.instance_epoch = next_doc_instance_epoch();
        self.instance_epoch
    }

    /// 停放文档时无损回收已清空的瞬态缓冲容量（保留 `deps`、撤销栈、协同发件箱与视图状态）。
    pub(crate) fn compact_transient_on_park(&mut self) {
        self.collab.clear_transient_on_park();
        self.calc.compact_transient_buffers();
        if self.view.extra_sel.is_empty() && self.view.extra_sel.capacity() > 64 {
            self.view.extra_sel.shrink_to_fit();
        }
        if self.analysis.trace_arrows.is_empty() && self.analysis.trace_arrows.capacity() > 64 {
            self.analysis.trace_arrows.shrink_to_fit();
        }
        if self.analysis.cross_sheet_traces.is_empty()
            && self.analysis.cross_sheet_traces.capacity() > 64
        {
            self.analysis.cross_sheet_traces.shrink_to_fit();
        }
    }
}

/// 统一的单文档会话（替代旧 `ParkedDoc`），完整容纳 9 核心投影字段与全部 `DocState`。
pub(crate) struct DocSession {
    pub(crate) title: String,
    pub(crate) core: DocCore,
    pub(crate) state: Box<DocState>,
}

impl DocSession {
    /// Allocate a blank `DocSession` directly on the heap so parking/swapping
    /// never stages an unboxed `DocSession` or `DocState` on the stack.
    pub(crate) fn new_blank_boxed(title: String) -> Box<Self> {
        let wb = Workbook::new_blank();
        let state = Box::new(DocState::new_for_blank(&wb));
        Box::new(Self {
            title,
            core: DocCore {
                wb,
                undo: sheetcore::undo::UndoStack::new(),
                sheet_idx: 0,
                sel: (0, 0),
                sel_end: (0, 0),
                doc_gen: 0,
                doc_uid: 0,
                tasks: Box::default(),
                net: None,
            },
            state,
        })
    }
}

/// 标签页槽位：一个是当前活动的，其余挂起为 `DocSession`。
pub(crate) enum TabSlot {
    Active,
    Parked(Box<DocSession>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn park_transient_compaction_shrinks_cleared_buffers_and_preserves_state() {
        let wb = Workbook::new_blank();
        let mut state = DocState::new_for_blank(&wb);

        // Inflate transient buffers and then clear them (simulating post-recalc / post-sparse-edit)
        state.view.extra_sel.reserve(4_096);
        state.calc.bg_recalc_concurrent_edits.reserve(2_048);
        state.calc.pending_dep_updates.reserve(2_048);
        state.calc.open_edited_keys.reserve(2_048);
        state.collab.pending_bg_net_events.reserve(512);
        state.collab.cancelled_offline_drafts.reserve(512);
        state.collab.cancelled_offline_draft_index.reserve(512);
        state.analysis.trace_arrows.reserve(512);
        state.analysis.cross_sheet_traces.reserve(512);

        // Preserve non-empty state (active deps Arc & active extra_sel when non-empty)
        let deps_before = Arc::clone(&state.calc.deps);
        state.collab.auto_share = false;

        state.compact_transient_on_park();

        assert!(state.view.extra_sel.capacity() <= 64);
        assert!(state.calc.bg_recalc_concurrent_edits.capacity() <= 64);
        assert!(state.calc.pending_dep_updates.capacity() <= 64);
        assert!(state.calc.open_edited_keys.capacity() <= 64);
        assert!(state.collab.pending_bg_net_events.capacity() <= 64);
        assert!(state.collab.cancelled_offline_drafts.capacity() <= 64);
        assert!(state.collab.cancelled_offline_draft_index.capacity() <= 64);
        assert!(state.analysis.trace_arrows.capacity() <= 64);
        assert!(state.analysis.cross_sheet_traces.capacity() <= 64);
        assert!(
            Arc::ptr_eq(&state.calc.deps, &deps_before),
            "parking compaction must retain live dependency graph Arc"
        );
        assert!(!state.collab.auto_share);
    }
}
