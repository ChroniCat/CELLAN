#![deny(float_literal_f32_fallback)]
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

#[cfg(all(windows, not(debug_assertions)))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod files;
mod file_password;
mod file_sharing_ui;
mod csv_import;
mod bg_gate;
mod sheet_edit_target;
use csv_import::CsvDlg;
mod document_tasks;
mod output_jobs;
mod collab_media;
mod collab_outbox;
mod collab_session;
mod doc_session;
mod action_feedback;
mod app_state;
use app_state::{
    AppRuntimeState, AppWorkspaceState, CellSheetDialogsState, ChromeState, ClipboardState,
    CollabChartAppDialogsState, DataDialogsState, DialogsState, EditorSessionState,
    FindJobsState, FormatDialogState, FormulaDialogsState, GridInteractionState,
    NoteDialogState, PageSetupDialogState, ProbeState, RenderCacheState,
    ReviewDialogsState, SecurityDialogsState, WhatIfDialogsState,
};
use doc_session::{DocSession, DocState, TabSlot};
mod open_formulas;
mod open_positions;
mod column_clip;
mod clipboard;
mod rich_edit;
mod table_growth;
mod solver;
use clipboard::{Clip, LastPasteState, current_os_clipboard_seq, read_system_clip};
#[cfg(test)]
use clipboard::{TEST_CLIP_GEN, clear_test_clipboard, set_test_clipboard};
#[cfg(all(test, windows))]
use clipboard::GetClipboardSequenceNumber;
mod border_brush;
use border_brush::{BorderBrush, BorderHit};
mod data_reorder;
mod cell_shift;
mod tx_exec;
mod selection_edit;
mod long_edit;
mod read_deadline;
mod recalc_sched;
mod structural_ops;
pub(crate) use recalc_sched::{
    StructuralRecalc, disposal_worker, drop_large_deps_and_collect,
    drop_large_workbook_and_collect, replace_deps,
};
#[cfg(test)]
pub(crate) use recalc_sched::bulk_edit_touches_spill_or_array_footprint;
pub(crate) use structural_ops::{
    OutlineGroups, axis_has_zero_in_range, visible_row_intervals_in_range,
};
mod validation;
mod find_navigation;
mod find_replace;
use find_replace::FindState;
#[cfg(test)]
use find_replace::{find_highlight_span, format_find_scope_rects};
mod formula_edit;
use formula_edit::{
    FormulaHelpKeyOutcome, SmartEditOutcome, analyze_formula_parens, apply_formula_pick,
    auto_close_formula_parens, clear_formula_help_rect, draw_formula_help, fn_arg_labels_for,
    fn_arg_names, fn_arg_plain, fn_formula_from_args, fn_is_variadic, fn_variadic_step,
    formula_accepts_mouse_ref_pick, formula_arg_char_span, formula_expects_ref_at_caret,
    formula_help_at_with_recent,
    formula_layout_job_with_caret, formula_signature, function_desc,
    help_url, intercept_formula_smart_edit, parse_formula_call_at_caret, parse_outer_formula_call,
    pointer_over_formula_help, sync_text_edit_cursor,
};
use formula_edit::references::{
    cycle_formula_ref_at, cycle_formula_ref_span, external_sheet_ref_name,
    foreign_ref_highlights, formula_layout_job, insert_reference, insert_reference_ctrl,
    parse_local_ref_token, pick_qualified_header_label,
    pick_qualified_range_label, range_label, ref_byte_spans, ref_color, replace_picked_reference,
    sheet_ref_name, wiz_range_label, wiz_range_label_with_abs,
};
#[cfg(test)]
use formula_edit::{
    formula_help, formula_help_at, formula_help_keys,
    references::{cycle_formula_ref, pick_range_label, ref_spans, replace_char_span, whole_col_label, whole_row_label},
};
mod grid;
mod cell_edit;
mod edit_input;
mod cell_prediction;
mod cell_edit_ops;
mod canvas_objects;
mod chart_ctx_menu;
mod shape_geometry;
mod shape_ui;
mod app_dialogs;
mod collaboration;
mod grid_render_cache;
mod autofit;
mod image_cache;
use image_cache::{ImgCache, ImgTexState};
mod debug_flags;
mod i18n;
mod diagnostic_cache;
mod filter_choices;
mod selection_index;
mod selection_stats;
mod spotlight;
#[cfg(test)]
use selection_stats::{StatsAcc, collect_stats_values, status_stats_rects, status_stats_text};
mod fill_seq;
mod fill_ops;
mod flash_fill;
mod flash_ghost;
use flash_fill::FlashFillSession;
pub(crate) use fill_ops::LastFillState;
mod ai_agent;
pub(crate) mod ai_quick_actions;
mod ai_runtime;
mod ai_sandbox;
mod comments_panel;
mod command_palette;
mod confirmation;
mod note_editor_dialog;
mod members_ui;
mod data_dialogs_ui;
mod small_dialogs;
pub(crate) use small_dialogs::{dlg_cell_label, dlg_col, dlg_section};
#[cfg(test)]
use small_dialogs::elide_middle;
mod context_menu;
mod ctx_menu_ops;
mod doc_tab_menu;
pub(crate) use ctx_menu_ops::{
    CTX_ROW_H, CTX_STRIP_H, CTX_W, CtxAct, CtxKind, CtxMenuState, CtxRow,
    ctx_menu_height, ctx_row_focusable, next_ctx_row,
};
#[cfg(test)]
#[allow(unused_imports)]
use ctx_menu_ops::{ctx_head_rows, ctx_menu_rows, ctx_row_top, ctx_tab_rows};
mod wps_chrome;
mod wps_dialogs;
mod format_borders;
mod wps_tools;
mod my_templates;
mod wps_data_tools;
mod cell_images;
mod excel_multiselect_addin;

mod excel_multiselect_export;
mod document_sign_ui;
mod native_dialog;
mod native_edit_ui;
mod wps_menus;
mod pivot_ui;
mod chart_ui;
mod native_print;
mod page_setup;
mod workbook_views;
mod layout_drag;
mod print_studio;
mod image_export;
mod wb_slimmer;
mod option_pills;
mod cascade_dv_ui;
mod audit_store;
mod audit_ui;
mod audit_view;
mod home_page;
mod host_lease;
mod backstage_ui;
mod headless_probes;
mod doc_io;
pub(crate) use home_page::home_rail_width;
pub(crate) use headless_probes::{is_headless_probe_env, probe_stats};

use document_tasks::DocumentTasks;
#[cfg(test)]
use document_tasks::CalculatedSnapshot;
use error_opts::ErrorCheckOptions;

#[cfg(test)]
mod document_tests;
#[cfg(test)]
mod multi_table_filter_tests;
#[cfg(test)]
mod filter_views_regression_tests;
#[cfg(test)]
mod filter_viewport_tests;
#[cfg(test)]
mod pivot_collab_sync_tests;
#[cfg(test)]
mod open_formula_tests;
#[cfg(test)]
mod xls_perf_ux_tests;
#[cfg(test)]
mod edit_regression_tests;
#[cfg(test)]
mod edit_filter_regression_tests;
#[cfg(test)]
mod companion_window_tests;
#[cfg(test)]
mod wps_regression_tests;
#[cfg(test)]
mod flash_result_tests;
#[cfg(test)]
mod audit_fix_tests;
#[cfg(test)]
mod audit_history_tests;
#[cfg(test)]
mod hang_guard_tests;
#[cfg(test)]
mod stale_room_card_tests;
#[cfg(test)]
mod password_files_tests;
#[cfg(test)]
mod sec_rereview_tests;
#[cfg(test)]
mod arch_guard_tests;
#[cfg(test)]
mod test_env;
#[cfg(test)]
mod perf_wave_bench;
#[cfg(test)]
mod perf_app_probe_tests;
#[cfg(test)] mod m4_e2e_invariant_tests;
#[cfg(test)] mod interaction_contract_tests;
#[cfg(test)] mod cell_shift_band_tests;
#[cfg(test)] mod perf_stateful_workflow_tests;
#[cfg(test)] mod perf_vlookup_e2e_tests;
#[cfg(test)] mod ux_grid_regression_tests;
#[cfg(test)] mod cascade_dv_tests;
#[cfg(test)] mod collab_save_visibility_tests;
#[cfg(test)] mod collab_save_audit_tests;
#[cfg(test)] mod collab_save_fuzz_tests;
#[cfg(test)] mod perf_stalls_tests;
#[cfg(test)] mod m5p1_core_tests;
#[cfg(test)] mod m5p2a_b;
mod net;
mod protected_axis;
mod net_sort;
mod office_clipboard;
mod recent;
mod templates;
#[cfg(test)]
mod m5p1_report;
mod cmdusage;
mod fnrecent;
mod update;
mod mandatory_update;
mod error_opts;
mod ui_prefs;
mod command;
#[cfg(test)]
mod command_target_tests;
#[cfg(test)]
mod m2_targets;
mod key_dispatch;
mod frame_pipeline;
mod slow_frame;
mod palette;
mod ribbon;
mod system_fonts;
mod session_lock;
mod single_instance;
mod recovery;
mod version_history;
mod backup_center;
mod theme;
mod win_chrome;

/// 后台线程发生 panic（在 panic=unwind 下不终止整个进程）时向主线程投递的持久告警消息。
static BG_PANIC_NOTICE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum NoticeLevel {
    Info,
    Warn,
    Error,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum NoticeAction {
    RetrySave,
    SaveAs,
    OpenLoadDiag,
    ReconnectCollab,
    OpenRecovery,
    CheckUpdate,
    OpenAudit,
    TrustExternalLinks,
    SaveWithoutMissingPictures,
}

#[derive(Clone, Debug)]
pub(crate) struct NoticeBanner {
    pub(crate) level: NoticeLevel,
    pub(crate) title: String,
    pub(crate) detail: String,
    pub(crate) actions: Vec<(String, NoticeAction)>,
    pub(crate) tag: Option<&'static str>,
    /// 该消息条归属的文档 uid（None 表示全局消息，如更新/恢复；Some(uid) 表示操作前须切回对应标签页）
    pub(crate) target_doc_uid: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub(crate) enum EditMode {
    /// 直接键入进入：方向键提交并移动光标（Excel「输入」模式）
    Enter,
    /// F2 / 双击 / 点击编辑栏进入：方向键在文本内移动光标（Excel「编辑」模式）
    #[default]
    Edit,
    /// 公式输入遇到 `=` 或运算符后按方向键点选引用单元格（Excel「点选」模式）
    Point,
}

#[derive(Clone, Debug)]
pub(crate) enum RepeatAction {
    Clear(ClearPart),
    FillDown,
    FillRight,
    FillUp,
    FillLeft,
    InsertAxis(CtxAct),
    InsertRows,
    DeleteRows,
    InsertCols,
    DeleteCols,
    MergeCells { on: bool, center: bool },
    MergeAcross,
    MergeContents,
    UnmergeFill,
    NumberFormat(String),
    ToggleBold,
    ToggleItalic,
    ToggleUnderline,
    ToggleStrike,
    ToggleWrap,
    FillColor(Option<[u8; 3]>),
    FontColor([u8; 3]),
    FontName(String),
    FontSize(f32),
    FormatDialog(Box<cell_edit_ops::FormatDialogRepeat>),
    RibbonCmd(String),
    CommitText(String),
    CommitFillSelection(String),
}

#[derive(Clone, Debug)]
pub(crate) struct ShiftCellsDlg {
    pub(crate) insert: bool,
    /// 0=右移/左移, 1=下移/上移, 2=整行, 3=整列
    pub(crate) choice: u8,
}

#[derive(Clone, Debug)]
pub(crate) enum SortWarnAction {
    Quick { col: u32, asc: bool },
    Multi { orig_col: u32 },
    /// 从单列/局部筛选下拉里触发的排序：保留已知筛选表头行
    FilterDrop { header_row: u32, col: u32, asc: bool },
}

/// WPS/Excel 同款「排序提醒」：选中局部列且左右存在相邻数据时，询问扩展到整表还是仅排当前选区。
#[derive(Clone, Debug)]
pub(crate) struct SortWarnDlg {
    pub(crate) owner: (u64, u64),
    pub(crate) current_rect: (u32, u32, u32, u32),
    pub(crate) expanded_rect: (u32, u32, u32, u32),
    pub(crate) action: SortWarnAction,
    /// true = 扩展选定区域（默认推荐），false = 以当前选定区域排序
    pub(crate) expand: bool,
}

pub(crate) struct EvalFormulaDlg {
    pub(crate) sheet_idx: usize,
    pub(crate) row: u32,
    pub(crate) col: u32,
    pub(crate) evaluator: sheetcore::formula::eval_steps::FormulaEvaluator,
    pub(crate) finished_value: Option<String>,
}

#[cfg(test)]
/// 改进程级环境变量（LOCALAPPDATA）的测试必须串行，否则并行跑时互相把
/// 存储目录指到别人的临时目录里，断言时灵时不灵。
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

use eframe::egui;

mod chart_view;
mod spark_edit;
mod spark_view;
mod icons;
mod ui_icons;
mod tokens;
mod ui_kit;
mod border_lines;
mod ui_png;

use ui_icons::Icon;
use files::FileTree;
use sheetcore::refs::name_reference_targets;
use sheetcore::sync::{Cursor, Peer};
use egui::{Align2, Color32, FontId, Key, Rect, Sense, Stroke, Vec2};
use sheetcore::{cell_name, col_label, Cell, Value, Workbook};
use std::collections::HashMap;
use std::path::PathBuf;

const ROW_H: f32 = 19.0;
const COL_W: f32 = 72.0;
/// 行号列宽（Excel 在 96 DPI 下随行号位数变化，29 起步）
const HEAD_W: f32 = 29.0;
const HEAD_H: f32 = 19.0;
/// 滚动条厚度（Excel 17）
const SB: f32 = 17.0;

pub(crate) fn next_doc_uid() -> u64 {
    static NEXT_DOC_UID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT_DOC_UID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn hidden_console_cmd(program: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub(crate) struct DedupDlg {
    owner: (u64, u64),
    rect: (u32, u32, u32, u32),
    header: bool,
    /// 与区域列一一对应
    cols: Vec<bool>,
    /// 缓存去重预览计数 ((header, cols, doc_gen), dup_count)，避免对话框打开期间每帧重复全表扫描
    cached_dup: Option<(DedupPreviewKey, usize)>,
    preview: Option<std::sync::mpsc::Receiver<(DedupPreviewKey, usize)>>,
}

type DedupPreviewKey = (bool, Vec<bool>, u64, u64, u64, u64);

#[derive(Clone, Default, PartialEq)]
pub(crate) struct DataDlg {
    tab: u8,
    /// (列, 是否升序, 是否启用)
    keys: Vec<(u32, bool, bool)>,
    header: bool,
    delim: String,
    /// 0 = 默认（字典序），1 = 拼音，2 = 自定义序列，3 = 笔画，4 = 按填充色，5 = 按字体色
    sort_mode: u8,
    /// 自定义序列，顿号/逗号分隔
    custom: String,
    /// 排序：区分大小写
    case_sensitive: bool,
    /// 按颜色排序时指定的 RGB（None = 无填充/自动色）
    sort_color_rgb: Option<[u8; 3]>,
    sort_icon: Option<(String, u8)>,
    /// 分列：额外分隔符（支持同时启用多种分隔符，如 ";\t "）
    extra_delims: String,
    /// 分列：目标输出起点单元格（空 = 原位覆盖）
    destination: String,
    /// 分列：连续分隔符当一个
    merge_consecutive: bool,
    /// 分列：引号内不拆
    quote: bool,
    /// 分列：识别数字/日期（前导零保留文本）
    detect_types: bool,
    /// 排序方向：false=按列（默认），true=按行（用光标所在行为关键字）
    sort_by_row: bool,
    /// 分列方式：false=按分隔符，true=按固定宽度
    split_fixed: bool,
    /// 固定宽度（每列字符数，逗号分隔，如 "10,20,15"）
    widths: String,
    /// 逐列格式（逗号分隔：常规/文本/日期/跳过），空=全常规
    col_modes: String,
}

/// Remember the parameters that produced the warning, never the write plan.
/// The second click runs planning, permission and conflict checks again.
#[derive(PartialEq)]
pub(crate) struct SplitOverwrite {
    owner: sheet_edit_target::SheetEditTarget,
    generation: u64,
    cells: sheetcore::store::CellVersion,
    date_system: sheetcore::model::DateSystem,
    selection: grid::CellRect,
    source: grid::CellRect,
    destination: grid::CellRect,
    options: DataDlg,
    count: usize,
}

impl SplitOverwrite {
    fn still_visible(&self, app: &SheetApp, options: &DataDlg) -> bool {
        self.owner.is_current(app)
            && self.owner.at == app.sel
            && self.selection == app.sel_rect()
            && self.generation == app.doc_gen
            && &self.cells == app.wb.sheet(app.sheet_idx).cell_version()
            && self.date_system == app.wb.date_system
            && &self.options == options
    }
}

#[derive(Clone)]
pub(crate) struct FormatPainter {
    /// 源区域（同簿内样式号可直接复用）
    rect: (u32, u32, u32, u32),
    /// 按源区域行列保存的样式号
    styles: Vec<Vec<u16>>,
    /// 源区域内的相对合并范围 `(dr1, dc1, dr2, dc2)`
    merges: Vec<(u32, u32, u32, u32)>,
    /// 命中源区域的条件格式块与差异格式表（区域已裁剪并平移为相对坐标 `(0, 0)`）
    cf_blocks: Vec<sheetcore::cf::CfBlock>,
    cf_dxfs: Vec<sheetcore::cf::Dxf>,
    /// 双击进入连续模式，Esc 结束
    continuous: bool,
    /// 取样式时所在文档身份；换文档后样式号不可跨簿解释，必须取消
    wb_epoch: u64,
    sheet: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeKind {
    Standard,
    Across,
    JoinText,
}

/// 合并丢内容的待确认状态。绑定文档、表、矩形与待删内容快照；
/// 任何一项变化都要求重新提示，不能靠一次旧确认删掉别处的内容。
#[derive(Clone)]
pub(crate) struct MergePending {
    wb_epoch: u64,
    doc_gen: u64,
    sheet: usize,
    rect: (u32, u32, u32, u32),
    anchor: sheetcore::model::Cell,
    anchor_display: String,
    removed: Vec<(u32, u32, sheetcore::model::Cell)>,
    kind: MergeKind,
    center_after_merge: bool,
    confirmed: bool,
}

#[derive(Default, Clone)]
pub(crate) struct FmtState {
    font: String,
    bold: bool,
    italic: bool,
    underline: bool,
    double_underline: bool,
    accounting_underline: bool,
    vertical_text: bool,
    strikethrough: bool,
    vert_align: u8,
    rotation: i16,
    size: f32,
    color: [u8; 3],
    fill: Option<[u8; 3]>,
    pattern_style: u8,
    pattern_color: [u8; 3],
    halign: u8,
    valign: u8,
    wrap: bool,
    shrink_to_fit: bool,
    indent: u8,
    format: String,
    border: [bool; 4],
    border_inside_h: bool,
    border_inside_v: bool,
    locked: bool,
    hidden: bool,
}

/// 格式对话框打开时，选中区域里各格式字段是否存在差异；差异项显示“混合”。
#[derive(Default, Clone)]
pub(crate) struct FmtMixed {
    font: bool,
    size: bool,
    bold: bool,
    italic: bool,
    underline: bool,
    double_underline: bool,
    accounting_underline: bool,
    vertical_text: bool,
    strikethrough: bool,
    vert_align: bool,
    rotation: bool,
    color: bool,
    fill: bool,
    pattern_style: bool,
    pattern_color: bool,
    halign: bool,
    valign: bool,
    wrap: bool,
    shrink_to_fit: bool,
    indent: bool,
    format: bool,
    border: [bool; 4],
    locked: bool,
    hidden: bool,
}

/// 用户在格式对话框里明确动过的字段；即使值等于活动格原值也必须应用。
#[derive(Default, Clone)]
pub(crate) struct FmtTouched {
    font: bool,
    size: bool,
    bold: bool,
    italic: bool,
    underline: bool,
    double_underline: bool,
    accounting_underline: bool,
    vertical_text: bool,
    strikethrough: bool,
    vert_align: bool,
    rotation: bool,
    color: bool,
    fill: bool,
    pattern_style: bool,
    pattern_color: bool,
    halign: bool,
    valign: bool,
    wrap: bool,
    shrink_to_fit: bool,
    indent: bool,
    format: bool,
    border: [bool; 4],
    border_inside_h: bool,
    border_inside_v: bool,
    locked: bool,
    hidden: bool,
}

/// 编辑焦点在格内还是编辑栏。缓冲只有一个（`self.editing`），位置只决定谁拿焦点。
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EditSpot {
    /// 格内编辑框（键入 / F2 / 双击进入）
    #[default]
    Grid,
    /// 编辑栏输入行（点编辑栏或 fx 进入）
    FormulaBar,
}

#[derive(Default, Clone)]
pub(crate) struct EditState {
    buf: String,
    /// Only a passive F2 / formula-bar session starts with this snapshot.
    /// An explicit replacement can contain exactly the same displayed text.
    opened_text: Option<String>,
    rich: std::cell::RefCell<Option<Vec<sheetcore::richtext::RichRun>>>,
    rich_color: [u8; 3],
    rich_format_changed: bool,
    /// 光标折叠（无文本选区）时用户通过功能区/快捷键设定的待输入字形，下一段键入文字将沿用此格式而不统一整格。
    typing_style: Option<sheetcore::richtext::RichRun>,
    /// 浮动选区格式条的屏幕矩形，供网格手势过滤避免误提交编辑。
    selection_format_rect: Option<egui::Rect>,
    spot: EditSpot,
    /// 离开公式栏时只提交有变化的公式。校验失败重新编辑之前会清除此一次性请求。
    skip_unchanged_formula: bool,
    /// 自动补全当前高亮项；缓冲区/候选变化时会被夹到范围内。
    complete_idx: usize,
    // Enter may complete a valid A1 address only after explicit navigation
    // of the suggestion list for that exact buffer and caret.
    help_navigated_at: Option<(String, usize)>,
    /// 最近一次处理 Alt+Enter 的帧，防止同一帧重复插入换行
    alt_frame: u64,
    /// 光标位置（字符下标）：点选单元格建立引用时按它插入/替换
    caret: usize,
    /// 当前编辑框中非空文本选区（归一化字符区间 `[start, end)`，用于点选单元格时替换括号内选中内容）
    text_selection: Option<(usize, usize)>,
    /// 下一步要把 TextEdit 的光标强制搬到这个字符位置（补全/点选引用后）
    caret_override: Option<usize>,
    /// 下一步要把 TextEdit 的选区设为 `(start, end)`（点击参数提示选中实参时）
    selection_override: Option<(usize, usize)>,
    /// 按 Esc 收起函数候选弹窗时记住当时的 `(buf, caret)`；内容或光标变化后自动解除。
    help_dismissed_at: Option<(String, usize)>,
    /// 用户点击公式提示卡片右上角 `×` 手动关闭后，本次编辑期间保持隐藏。
    help_closed: bool,
    /// 用户自由拖动公式提示卡片后的固定左上角屏幕坐标（本次编辑内保持）。
    help_pos: Option<egui::Pos2>,
    /// 仅在进入编辑 / 切换编辑栏 / 选引用回焦时主动夺回键盘焦点，避免每帧抢走侧栏 AI 输入框焦点
    focus_requested: bool,
    /// 编辑子模式（输入 / 编辑 / 点选引用）
    mode: EditMode,
    /// 记忆式键入的候选后缀（在光标处虚显，按 Enter/Tab 接受，按 Backspace 放弃）
    autocomplete_suffix: Option<String>,
    prediction: cell_prediction::Prediction,
    prediction_literal: Option<String>,
    /// 当前是否处于输入法组合态（收到非空 Preedit 置 true，Commit/空 Preedit/Disabled 清 false），
    /// 防止中文 IME 按 ↑↓ 选候选词的中间帧误触发方向键提交拼音。
    ime_composing: bool,
    /// The current TextEdit selection is an IME preedit.
    preedit_selected: bool,
    /// Idle grid typing opened this editor for an IME candidate alone.
    /// A plain click elsewhere may cancel it until the first authored input.
    preedit_only: bool,
    pending_keys: Option<edit_input::PendingKeys>,
    /// 最近一次被数据验证「停止」样式拦截时的错误提示，在编辑格旁醒目展示，修改内容后自动清除。
    dv_error: Option<String>,
    /// 缓存公式/文本排版 `Galley`（按内容、公式光标、颜色、字号、换宽及 `(ppp, fonts_gen, FontAtlasId)` 门控），
    /// 避免光标闪烁帧重复解析着色，同时在公式光标移动、DPI 或字体图集切换时即时刷新。
    /// 使用 `Rc<RefCell<...>>` 确保 `layouter` 闭包共享同一缓存单元，而非克隆出局部副本在帧末丢弃。
    cached_galley: std::rc::Rc<std::cell::RefCell<Option<CachedEditGalley>>>,
    /// 格内编辑时顶部编辑栏只读预览的 `Galley` 缓存（按内容、公式光标、颜色、字号、最大宽、展开态及 `(ppp, fonts_gen, FontAtlasId)` 门控）。
    cached_fx_preview_galley: std::rc::Rc<std::cell::RefCell<Option<CachedFxPreviewGalley>>>,
    /// 缓存格内浮层宽度测量 `(buf, font_size_bits, max_line_w)`。
    cached_max_line_w: std::cell::RefCell<Option<(String, u32, f32)>>,
    /// 缓存当前工作簿+工作表公式多引用彩色高亮框 `(buf, doc_uid, sheet_idx, Arc<Vec<...>>)`。
    reference_resize: Option<formula_edit::references::ReferenceResize>,
    cached_local_refs: std::cell::RefCell<
        Option<(
            String,
            u64,
            usize,
            std::sync::Arc<Vec<((u32, u32, u32, u32), usize, usize, usize)>>,
        )>,
    >,
}

#[derive(Clone)]
pub(crate) struct CachedEditGalley {
    pub(crate) text: String,
    pub(crate) caret: Option<usize>,
    pub(crate) color: [u8; 4],
    pub(crate) font_size_bits: u32,
    pub(crate) wrap_w_bits: u32,
    pub(crate) ppp_bits: u32,
    pub(crate) fonts_gen: u64,
    pub(crate) font_atlas: grid_render_cache::FontAtlasId,
    pub(crate) galley: std::sync::Arc<egui::Galley>,
}

#[derive(Clone)]
pub(crate) struct CachedFxPreviewGalley {
    pub(crate) text: String,
    pub(crate) caret: Option<usize>,
    pub(crate) color: [u8; 4],
    pub(crate) font_size_bits: u32,
    pub(crate) max_w_bits: u32,
    pub(crate) fx_expanded: bool,
    pub(crate) ppp_bits: u32,
    pub(crate) fonts_gen: u64,
    pub(crate) font_atlas: grid_render_cache::FontAtlasId,
    pub(crate) galley: std::sync::Arc<egui::Galley>,
}

impl EditState {
    fn new(buf: String) -> Self {
        let caret = buf.chars().count();
        Self {
            buf,
            spot: EditSpot::Grid,
            opened_text: None,
            skip_unchanged_formula: false,
            rich: Default::default(),
            rich_color: [0; 3],
            rich_format_changed: false,
            typing_style: None,
            selection_format_rect: None,
            complete_idx: 0,
            help_navigated_at: None,
            alt_frame: u64::MAX,
            caret,
            text_selection: None,
            caret_override: None,
            selection_override: None,
            help_dismissed_at: None,
            help_closed: false,
            help_pos: None,
            focus_requested: true,
            mode: EditMode::Edit,
            autocomplete_suffix: None,
            prediction: Default::default(),
            prediction_literal: None,
            ime_composing: false,
            preedit_selected: false,
            preedit_only: false,
            pending_keys: None,
            dv_error: None,
            cached_galley: std::rc::Rc::new(std::cell::RefCell::new(None)),
            cached_fx_preview_galley: std::rc::Rc::new(std::cell::RefCell::new(None)),
            cached_max_line_w: std::cell::RefCell::new(None),
            reference_resize: None,
            cached_local_refs: std::cell::RefCell::new(None),
        }
    }

    fn guard_ime_keys(&mut self, ctx: &egui::Context) -> bool {
        ctx.input_mut(|input| {
            // 公式栏先于命令表处理输入。组字期间拦下关闭，避免 Ctrl+W 解锁组字状态。
            // 上屏后保留关闭命令，但去掉 egui 文本框用来删除前一个词的 Ctrl 标志。
            input.events.retain_mut(|event| {
                if let egui::Event::Key {
                    key: egui::Key::W, pressed: true, modifiers, ..
                } = event && key_dispatch::KeyFrameSnapshot::has_ctrl(*modifiers)
                    && !modifiers.shift && !modifiers.alt
                {
                    if self.ime_composing {
                        return false;
                    }
                    modifiers.command = true;
                    modifiers.ctrl = false;
                }
                true
            });
            edit_input::track_preedit(&mut self.preedit_selected, &mut input.events);
            if self.preedit_selected {
                // A shortcut cannot turn marked phonetic text into authored input.
                input.events.retain(|e| !edit_input::save_press(e));
            }
            let guarded = ui_kit::guard_ime_events(&mut self.ime_composing, &mut input.events);
            // Backspace and Escape may edit the candidate alone. Empty
            // preedit/commit on cancellation does not author a blank cell.
            if self.preedit_only && input.events.iter().any(|event| matches!(event,
                egui::Event::Text(s) | egui::Event::Paste(s)
                    | egui::Event::Ime(egui::ImeEvent::Commit(s)) if !s.is_empty()))
            {
                self.preedit_only = false;
            }
            guarded
        })
    }

    /// 规避 egui 0.31 `TextEdit::show`（`builder.rs:796-803`）在首帧获焦且同帧收到
    /// `ImeEvent::Enabled + ImeEvent::Preedit` 时触发 `state.ime_enabled && response.gained_focus()`，
    /// 从而把首个拼音 Preedit 选区 `0..1` 折叠成 `1..1`、导致后续 `Preedit("ni")` 变成 `"nni"` / 残留首字母的缺陷。
    /// 当目标输入框上一帧未聚焦且本帧包含 `Preedit` 时，提前剥离 `ImeEvent::Enabled`：
    /// `TextEdit` 仍正常插入 `Preedit` 并维护 `ime_cursor_range` 与选区，且 `guard_ime_keys` 已拦截组字期冲突按键。
    fn strip_ime_enabled_on_first_focus(ctx: &egui::Context, id: egui::Id) {
        if ctx.memory(|m| m.had_focus_last_frame(id)) {
            return;
        }
        ctx.input_mut(|input| {
            let has_preedit = input
                .events
                .iter()
                .any(|e| matches!(e, egui::Event::Ime(egui::ImeEvent::Preedit(t)) if !t.is_empty()));
            if has_preedit {
                input
                    .events
                    .retain(|e| !matches!(e, egui::Event::Ime(egui::ImeEvent::Enabled)));
            }
        });
    }

    fn is_help_dismissed(&self) -> bool {
        self.help_closed
            || self
                .help_dismissed_at
                .as_ref()
                .is_some_and(|(b, c)| *c == self.caret && b == &self.buf)
    }

    fn dismiss_help(&mut self) {
        self.help_dismissed_at = Some((self.buf.clone(), self.caret));
    }

    fn close_help(&mut self) {
        self.help_closed = true;
    }

    fn sync_help_dismissed(&mut self) {
        if self.help_navigated_at.as_ref().is_some_and(|(b, c)| *c != self.caret || b != &self.buf) {
            self.help_navigated_at = None;
            self.complete_idx = 0;
        }
        if self
            .help_dismissed_at
            .as_ref()
            .is_some_and(|(b, c)| *c != self.caret || b != &self.buf)
        {
            self.help_dismissed_at = None;
        }
    }

    fn layout_formula_cached(
        &self,
        ui: &egui::Ui,
        text: &str,
        font: egui::FontId,
        wrap_width: f32,
    ) -> std::sync::Arc<egui::Galley> {
        let color = theme::palette().default_cell_text;
        let color_key = color.to_array();
        let caret_key = text.starts_with('=').then_some(self.caret);
        let f_bits = font.size.to_bits();
        let w_bits = wrap_width.to_bits();
        let ppp_bits = ui.ctx().pixels_per_point().to_bits();
        let fonts_gen = system_fonts::generation();
        let font_atlas = grid_render_cache::FontAtlasId::current(ui.ctx());
        if let Some(hit) = self.cached_galley.borrow().as_ref()
            && hit.caret == caret_key
            && hit.color == color_key
            && hit.font_size_bits == f_bits
            && hit.wrap_w_bits == w_bits
            && hit.ppp_bits == ppp_bits
            && hit.fonts_gen == fonts_gen
            && hit.font_atlas == font_atlas
            && hit.text == text
        {
            return hit.galley.clone();
        }
        let mut job = formula_layout_job_with_caret(text, caret_key, font, color);
        job.wrap.max_width = wrap_width;
        let g = ui.fonts(|f| f.layout_job(job));
        *self.cached_galley.borrow_mut() = Some(CachedEditGalley {
            text: text.to_owned(),
            caret: caret_key,
            color: color_key,
            font_size_bits: f_bits,
            wrap_w_bits: w_bits,
            ppp_bits,
            fonts_gen,
            font_atlas,
            galley: g.clone(),
        });
        g
    }
}

pub(crate) const FORMULA_EDIT_LOCK_FILTER: egui::EventFilter = egui::EventFilter {
    tab: true,
    horizontal_arrows: true,
    vertical_arrows: true,
    escape: true,
};

/// 保持编辑框焦点并挂上全按键锁（不重复调用 `request_focus` 以免清空 egui 的 `focused_widget.filter`）。
pub(crate) fn ensure_editor_focus_locked(ctx: &egui::Context, edit_id: egui::Id) {
    ctx.memory_mut(|m| {
        if !m.has_focus(edit_id) {
            m.request_focus(edit_id);
        }
        m.set_focus_lock_filter(edit_id, FORMULA_EDIT_LOCK_FILTER);
    });
}

/// UI-11.4：公式提交时记账「最近使用的函数」。
/// 测试默认不写真实用户目录；要验这条线路的用例用 `TestEnv` 隔离 LOCALAPPDATA
/// 并显式打开 `SC_FNRECENT_RECORD`。
pub(crate) fn note_formula_use(text: &str) {
    if cfg!(test) && !debug_flags::fnrecent_record() {
        return;
    }
    fnrecent::record_formula(text);
}

/// UI-11.4：函数向导（搜索 + 参数填空）。
#[derive(Clone, Default)]
pub(crate) struct FnWizard {
    target: Option<crate::sheet_edit_target::SheetEditTarget>,
    query: String,
    name: String,
    args: Vec<String>,
    /// An explicit final omission, e.g. IF(FALSE, 1,), survives UI padding.
    explicit_end: usize,
    /// 打开后把选中的函数滚进列表视野（只做一次）
    scrolled: bool,
    /// 打开时已经有编辑会话（插入/替换到当前公式中），否则从当前格新起一个公式
    editing: bool,
    /// 类别筛选；空/"全部" 表示不过滤
    cat: String,
    /// 打开向导时的原始文档 `doc_uid`，跨工作簿拾取后自动切回并补工作簿限定前缀
    orig_doc_uid: u64,
    /// 打开向导时的原始工作表下标，跨表拾取完区域后还原并自动补表名前缀
    orig_sheet: usize,
    /// 打开向导时的原始目标格，拾取完区域后还原，防止覆写源格
    orig_sel: (u32, u32),
    /// 向导拾取期间记录的外部工作簿名 → `doc_uid` 精确映射（确认插入公式后保留给提交阶段注册链接）
    picked_books: std::collections::HashMap<String, doc_io::xlinks::PickedBook>,
    /// 编辑已有公式打开向导时，当前函数调用在缓冲里的字符区间 `[start, end)`，确认时原地替换避免重复拼接
    replace_span: Option<(usize, usize)>,
}

/// 「常规,文本,日期,跳过」→ Vec<ColMode>；空串返回 None（=全部常规）
fn parse_col_modes(s: &str) -> Option<Vec<sheetcore::data_tools::ColMode>> {
    use sheetcore::data_tools::ColMode;
    let mut out = Vec::new();
    if s.trim().is_empty() {
        return None;
    }
    for part in s.split([',', '，']).map(str::trim) {
        out.push(match part.to_ascii_lowercase().as_str() {
            "" | "常规" | "常规格式" | "general" => ColMode::General,
            "文本" | "text" => ColMode::Text,
            "日期" | "date" => ColMode::Date,
            "跳过" | "不导入" | "skip" => ColMode::Skip,
            _ => return None,
        });
    }
    if out.is_empty() { None } else { Some(out) }
}

fn split_dialog_options(
    dlg: &DataDlg,
    date_system: sheetcore::model::DateSystem,
) -> Result<sheetcore::data_tools::SplitOpts, String> {
    let fixed_widths = if dlg.split_fixed {
        Some(
            sheetcore::data_tools::parse_fixed_widths(&dlg.widths)
                .ok_or_else(|| "固定宽度要写正整数，逗号分隔，如 10,20,15".to_owned())?,
        )
    } else {
        None
    };
    let destination =
        if dlg.destination.trim().is_empty() {
            None
        } else {
            Some(SheetApp::parse_addr(dlg.destination.trim()).ok_or_else(|| {
                format!("目标区域「{}」无效，请写成如 D1", dlg.destination.trim())
            })?)
        };
    let mut chars = dlg.delim.chars().chain(dlg.extra_delims.chars());
    let delim = match chars.next() {
        Some(first) => first,
        None if fixed_widths.is_some() => ',',
        None => {
            return Err(i18n::pick(
                "请至少勾选或输入一个分隔符。",
                "Select or enter at least one delimiter.",
            )
            .into());
        }
    };
    let col_modes = parse_col_modes(&dlg.col_modes);
    if !dlg.col_modes.trim().is_empty() && col_modes.is_none() {
        let slot = dlg
            .col_modes
            .split([',', '，'])
            .map(str::trim)
            .position(|s| !s.is_empty() && parse_col_modes(s).is_none())
            .unwrap_or(0);
        return Err(if i18n::is_en() {
            format!("Unknown column format at position {}.", slot + 1)
        } else {
            format!("第 {} 个字段的列格式无法识别", slot + 1)
        });
    }
    Ok(sheetcore::data_tools::SplitOpts {
        delim,
        extra_delims: chars.collect(),
        destination,
        merge_consecutive: dlg.merge_consecutive && fixed_widths.is_none(),
        quote: dlg.quote && fixed_widths.is_none(),
        detect_types: dlg.detect_types,
        date_system,
        fixed_widths,
        col_modes,
    })
}

/// 数据验证的警告/信息提示框（Excel 的「是/否/取消」与「确定」）。
/// 停止样式不弹这个框：它留在编辑框里让用户重试。
#[derive(Clone)]
pub(crate) struct DvAlert {
    target: Option<Box<cell_edit::ValidationTarget>>,
    draft: Option<EditState>,
    r: u32,
    c: u32,
    buf: String,
    /// true = 信息框（确定/取消，和 Excel 一样：取消不写入）；false = 警告框（是/否/取消）
    info_only: bool,
    /// true = 来自 Ctrl+Enter 批量填充选区
    fill_selection: bool,
    title: String,
    msg: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DvAlertChoice {
    Primary,
    Secondary,
    Cancel,
}
/// 一帧编辑框的处置：保持编辑 / 提交（附带选区移动）/ Ctrl+Enter 填满选区 / 取消
enum EditAct {
    Keep,
    Commit(Option<(i32, i32)>),
    CommitFillSelection,
    Cancel,
}

/// 拖选或拖填充柄越出内容视口边缘时计算自动滚动速度（px/帧）。
fn edge_autoscroll(pos: egui::Pos2, content: Rect, dt: f32) -> Vec2 {
    let dt = dt.clamp(0.004, 0.05);
    let axis = |v: f32, lo: f32, hi: f32| -> f32 {
        let over = if v < lo {
            v - lo
        } else if v > hi {
            v - hi
        } else {
            0.0
        };
        if over.abs() < 1.0 {
            return 0.0;
        }
        let speed = (over.abs() * 14.0 + 180.0).min(2400.0);
        over.signum() * speed * dt
    };
    Vec2::new(
        axis(pos.x, content.left(), content.right()),
        axis(pos.y, content.top(), content.bottom()),
    )
}

/// 去掉页眉页脚里的 OOXML 控制码（&L/&C/&R/&B 等），只留文字

/// 矩形中心到目标点的连线与矩形的交点（公式审核箭头用）
fn edge_point(x0: f32, y0: f32, x1: f32, y1: f32, tx: f32, ty: f32) -> (f32, f32) {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let dx = tx - cx;
    let dy = ty - cy;
    if dx.abs() < 1e-6 && dy.abs() < 1e-6 {
        return (cx, cy);
    }
    let hw = (x1 - x0).abs() * 0.5;
    let hh = (y1 - y0).abs() * 0.5;
    let sx = if dx.abs() > 1e-6 { hw / dx.abs() } else { f32::INFINITY };
    let sy = if dy.abs() > 1e-6 { hh / dy.abs() } else { f32::INFINITY };
    let k = sx.min(sy).min(1.0);
    (cx + dx * k, cy + dy * k)
}

/// 把 "A1"/"$B$2" 解析成 0 基 (行, 列)
fn parse_a1_ref(s: &str) -> Option<(u32, u32)> {
    sheetcore::a1::parse_cell_ignoring_dollar(s)
}

fn chart_handle_at(r: egui::Rect, p: egui::Pos2) -> Option<u8> {
    let pts = [
        (r.left_top(), 1u8),
        (egui::pos2(r.center().x, r.top()), 2),
        (r.right_top(), 3),
        (egui::pos2(r.right(), r.center().y), 4),
        (r.right_bottom(), 5),
        (egui::pos2(r.center().x, r.bottom()), 6),
        (r.left_bottom(), 7),
        (egui::pos2(r.left(), r.center().y), 8),
    ];
    for (pt, m) in pts {
        if (p - pt).length() <= 7.0 {
            return Some(m);
        }
    }
    None
}

/// CSV 编码与分隔符导出对话框状态
#[derive(Clone)]
pub(crate) struct CsvExportDlg {
    /// 0=UTF-8 BOM, 1=UTF-8, 2=GB18030(GBK), 3=UTF-16LE
    pub encoding: u8,
    /// 0=逗号, 1=分号, 2=制表符, 3=竖线, 4=自定义
    pub delim: u8,
    pub custom_delim: String,
    pub msg: String,
}

impl Default for CsvExportDlg {
    fn default() -> Self {
        Self {
            encoding: 0,
            delim: 0,
            custom_delim: ",".into(),
            msg: String::new(),
        }
    }
}

/// 富文本编辑对话框
#[derive(Clone, Default)]
pub(crate) struct RichDlg {
    doc_uid: u64,
    sheet_id: u64,
    coordinates: u64,
    source_cell: Option<sheetcore::Cell>,
    source_runs: Option<Vec<sheetcore::richtext::RichRun>>,
    opened_runs: Vec<sheetcore::richtext::RichRun>,
    r: u32,
    c: u32,
    runs: Vec<sheetcore::richtext::RichRun>,
    sel: (usize, usize),
    color: [u8; 3],
    size: f32,
    font: String,
}

/// 工作表保护对话框
#[derive(Clone)]
pub(crate) struct ProtectDlg {
    scope: (u64,u64),
    ranges: Vec<sheetcore::protection::ProtectedRange>,
    range_password: String,
    unprotect: bool,
    pw: String,
    confirm: String,
    err: String,
    /// 「允许此工作表的所有用户进行」那组勾选
    perms: sheetcore::protection::ProtPerms,
    /// 允许编辑区域新增草稿（标题）
    new_range_title: String,
    /// 工作簿结构保护开关与密码
    lock_wb_structure: bool,
    wb_pw: String,
}

impl Default for ProtectDlg {
    fn default() -> Self {
        Self {
            unprotect: false,
            scope: (0,0),
            ranges: Vec::new(),
            range_password: String::new(),
            pw: String::new(),
            confirm: String::new(),
            err: String::new(),
            perms: sheetcore::protection::ProtPerms::select_only(),
            new_range_title: String::new(),
            lock_wb_structure: false,
            wb_pw: String::new(),
        }
    }
}

/// 图表拖动/缩放的状态
/// 预测工作表对话框（Holt-Winters ETS 季节性预测 + 置信区间）
#[derive(Clone)]
pub(crate) struct ForecastDlg {
    range: String,
    periods: u32,
    /// 季节周期（0 = 自动检测）
    season_len: usize,
    /// 置信水平百分比（如 95）
    confidence: u8,
    msg: String,
}

/// 分类汇总对话框
#[derive(Clone)]
pub(crate) struct SubtotalDlg {
    range: String,
    key_col: String,
    funcs: sheetcore::subtotal::SubFn,
    value_cols: String,
    replace_existing: bool,
    page_break_between_groups: bool,
    msg: String,
}

/// 高级筛选对话框
#[derive(Clone)]
pub(crate) struct AdvFilterDlg {
    pub(crate) list_range: String,
    pub(crate) criteria_range: String,
    pub(crate) copy_to: String,
    pub(crate) in_place: bool,
    pub(crate) unique_only: bool,
    pub(crate) msg: String,
}

/// 智能填充对话框
#[derive(Clone)]
pub(crate) struct FlashDlg {
    target: sheet_edit_target::SheetEditTarget,
    selection: Vec<selection_index::CellRect>,
    range: String,
    src_col: String,
    dst_col: String,
    aux_col: String,
    msg: String,
}

/// 合并计算执行结果（小规模纯本簿同步直出，含外部工作簿或大区域走后台线程）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ConsRunOutcome {
    Completed(String),
    RunningBg,
}

/// 合并计算对话框
pub(crate) struct ConsDlg {
    pub(crate) funcs: sheetcore::consolidate::ConsFn,
    pub(crate) sources: String,
    pub(crate) row_labels: bool,
    pub(crate) col_labels: bool,
    pub(crate) msg: String,
    /// 后台探测外部工作簿首表与有效范围的回传通道 `(file_label, rx)`
    pub(crate) ext_load: Option<(String, std::sync::mpsc::Receiver<Result<String, String>>)>,
}

/// 文本框/矢量形状拖动、缩放、旋转、变形控制点与拖拽绘制会话（松手时统一进撤销栈）
#[derive(Clone)]
pub(crate) struct TbDrag {
    pub(crate) idx: usize,
    /// 0 = 移动，1..=8 = 八向缩放，10 = 旋转，11 = 黄点变形(0)，12 = 黄点变形(1)，13 = 线起点，14 = 线终点，20 = 拖拽绘制新形状
    pub(crate) mode: u8,
    pub(crate) start: egui::Pos2,
    pub(crate) rect: (f32, f32, f32, f32),
    pub(crate) before: Vec<sheetcore::textbox::TextBox>,
    pub(crate) multi_rects: Vec<(usize, (f32, f32, f32, f32))>,
    pub(crate) orig_rot_deg: f32,
    pub(crate) orig_flip_h: bool,
    pub(crate) orig_flip_v: bool,
    pub(crate) ctrl_copy_idx: Option<usize>,
    pub(crate) draw_kind: Option<sheetcore::textbox::ShapeKind>,
    pub(crate) hud_text: String,
    pub(crate) screen_space: bool,
}

#[derive(Clone)]
pub(crate) struct ChartDrag {
    idx: usize,
    /// 0=移动，1..8=八个手柄（顺时针，从左上开始）
    mode: u8,
    start: egui::Pos2,
    rect: (f32, f32, f32, f32),
    anchor: (u32, u32, u32, u32),
    placement: sheetcore::charts::ChartPlacement,
    lock_aspect: bool,
    uid: u64,
    preview: Option<((u32, u32, u32, u32), sheetcore::charts::ChartPlacement)>,
    hud_text: String,
}

/// 图片拖动/缩放：松手才进撤销栈
pub(crate) struct PicDrag {
    idx: usize,
    /// 0=移动，1..8=八个手柄
    mode: u8,
    start: egui::Pos2,
    rect: (f32, f32, f32, f32),
    before: sheetcore::pic::Picture,
    preview: Option<((u32, u32, u32, u32), [i64; 4], sheetcore::pic::PicturePlacement)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct PageScaleCacheKey {
    pub sheet_identity: u64,
    pub cell_rev: u64,
    pub rows_rev: u64,
    pub cols_rev: u64,
    pub hidden_rows_rev: u64,
    pub hidden_rows_user_rev: u64,
    pub hidden_cols_rev: u64,
    pub landscape: bool,
    pub paper: u16,
    pub fit_width: u16,
    pub fit_height: u16,
    pub margins_bits: [u32; 4],
    pub print_area: Option<(u32, u32, u32, u32)>,
}

pub(crate) type NameBoxMatchKey = (u64, u64, u64, usize, usize);

#[cfg(test)]
thread_local! {
    pub(crate) static NAME_BOX_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The defined names of one sheet by the rectangle they cover, so that moving the selection does
/// not parse every name again.
pub(crate) struct NameBoxMatches {
    key: NameBoxMatchKey,
    /// Names and sheet names the rectangles were read from; edits elsewhere leave it unchanged.
    source: u64,
    by_rect: HashMap<(u32, u32, u32, u32), String>,
}

/// 页面布局视图的几何：页纸尺寸、页间距、内容原点
#[derive(Clone)]
pub(crate) struct PageGeo {
    bx: Vec<f32>,
    by: Vec<f32>,
    paper_w: f32,
    paper_h: f32,
    ml: f32,
    mr: f32,
    mt: f32,
    mb: f32,
    content_w: f32,
    content_h: f32,
    origin_x: f32,
    origin_y: f32,
    area_r1: u32,
    area_c1: u32,
    pages_x: usize,
    pages_y: usize,
    total_w: f32,
    total_h: f32,
    /// 页面缩放（打印比例/调整为 1 页）
    scale: f32,
}

/// 筛选下拉面板的状态（Excel 那个：排序 / 清除 / 文本筛选 / 搜索框 / 值列表）
pub(crate) struct FilterPopup {
    col: u32,
    list: filter_choices::Choices,
    loading: Option<std::sync::mpsc::Receiver<filter_choices::Choices>>,
    source: (u64, u64, u64, (u32, u32, u32, u32)),
    /// 实际扫描与应用的筛选范围：表格筛选与 `source.3` 一致，普通自动筛选向下自动吸收紧邻新增的非空数据行。
    effective_range: (u32, u32, u32, u32),
    /// 上一次刷新弹窗时的 `sheet.hidden_rows_user.revision()`，用于手动隐藏或行分级折叠变化后同步重算计数。
    hidden_rows_user_rev: u64,
    /// 本次打开弹窗后用户是否操作过值列表/日期树（用于在保留颜色筛选直接点「确定」关闭与切换到值筛选之间做区分）。
    selection_touched: bool,
    /// 同一区域在协作期间可能已被另一张表格接管。
    source_table: Option<String>,
    column_snapshot: sheetcore::sort_filter::FilterColumn,
    initial_allows: Option<std::sync::Arc<std::collections::HashSet<String>>>,
    changed_choices: std::sync::Arc<std::collections::HashMap<String, bool>>,
    cancel_load: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 搜索框内容：只影响显示，不影响勾选
    search: String,
    /// 面板左上角（表头按钮正下方）
    anchor: egui::Pos2,
    /// 文本/数字筛选对话框：Some((条件, 输入框1, 输入框2))
    crit_dlg: Option<(sheetcore::sort_filter::CmpOp, String, String)>,
    /// 自定义自动筛选第二条件逻辑（true=与 AND，false=或 OR）
    crit_and: bool,
    /// 自定义自动筛选第二条件运算符与值
    crit_op2: Option<sheetcore::sort_filter::CmpOp>,
    crit_val2: String,
    /// 前/后 N 项筛选对话框：Some((top, percent, count))
    top_dlg: Option<(bool, bool, u32)>,
    /// 「文本筛选 ▸」的二级面板是否展开，以及它的锚点
    ops_open: bool,
    ops_anchor: egui::Pos2,
    /// 仅在弹窗刚打开时请求搜索框焦点，避免每帧抢走其他面板输入框焦点
    focus_search: bool,
    /// 列日期层级树与唯一填充色/字体色元数据（懒扫描缓存）
    meta: Option<sheetcore::sort_filter::ColumnFilterMeta>,
    /// 大表筛选弹窗后台并行预计算的列日期/颜色元数据通道，避免首帧在 UI 线程同步全列扫描
    meta_loading: Option<std::sync::mpsc::Receiver<sheetcore::sort_filter::ColumnFilterMeta>>,
    /// 日期树中已勾选的 (年, 月, 日) 叶子集合
    date_selected: std::collections::HashSet<(i32, u32, u32)>,
    date_draft: filter_choices::DateDraft,
    /// 是否切换到按年/月/日树状筛选视图
    date_mode: bool,
    /// 是否展开「按颜色筛选」区块
    color_open: bool,
    /// 是否使用级联格式化选项模式
    use_cascading: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct AxisDrag {
    anchor: u32,
    targets: std::sync::Arc<[(u32, f32)]>,
    preview: Option<(f32, std::sync::Arc<sheetcore::layout::Axis>)>,
    start_pos: f32,
    start_size: f32,
    /// True when dragging a hidden header double-line open to unhide & expand `anchor`.
    unhiding: bool,
}

/// SC_SEL_STEP="1500:0,0;1,1;2,2"：立即切到第 0 格，随后每 1.5s 移到下一个单元格，
/// 完成后停在终态不再重跑。仅用于无界面/UI Automation 验收选中事件，正常启动不生效。
#[derive(Debug)]
pub(crate) enum A11yStep {
    Running {
        t0: std::time::Instant,
        idx: usize,
        path: Vec<(u32, u32)>,
        ms: u64,
    },
    Done,
}

pub(crate) struct ViewAxesCache {
    revisions: [u64; 6],
    cols: std::sync::Arc<sheetcore::layout::Axis>,
    rows: std::sync::Arc<sheetcore::layout::Axis>,
}

impl ViewAxesCache {
    pub(crate) fn matching_axes(
        &self,
        sh: &sheetcore::Sheet,
    ) -> Option<(
        std::sync::Arc<sheetcore::layout::Axis>,
        std::sync::Arc<sheetcore::layout::Axis>,
    )> {
        if self.revisions[0] == sh.cols.revision()
            && self.revisions[1] == sh.rows.revision()
            && self.revisions[2] == sh.hidden_cols.revision()
            && self.revisions[3] == sh.hidden_rows.revision()
            && self.revisions[4] == sh.hidden_rows_user.revision()
        {
            Some((self.cols.clone(), self.rows.clone()))
        } else {
            None
        }
    }
}

enum UpdateWorkerMsg {
    CheckDone {
        manual: bool,
        result: Result<Option<update::AvailableUpdate>, String>,
    },
    Progress {
        received: u64,
        total: u64,
    },
    Installing,
    InstalledInPlace {
        version: String,
    },
    Failed(String),
}

#[derive(Default)]
pub(crate) struct UpdateUiState {
    channels: update::channels::Channels,
    rx: Option<std::sync::mpsc::Receiver<UpdateWorkerMsg>>,
    download_attempt: Option<update::DownloadAttempt>,
    checking: bool,
    downloading: bool,
    progress: Option<(u64, u64)>,
    available: Option<update::AvailableUpdate>,
    installed_ready_version: Option<String>,
    error: Option<String>,
    dialog_open: bool,
    next_check: Option<std::time::Instant>,
    peer_doc_uid: Option<u64>,
    peer_transfer: Option<(u64, std::time::Instant)>,
    peer_transfer_started: Option<(u64, std::time::Instant)>,
    installing: bool,
}

/// `CentralPanel` 前后用于同帧同步顶部编辑栏/功能区/浮窗/对话框状态的紧凑快照键（避免超过 12 元组限制）。
#[derive(Clone, Copy, PartialEq, Eq)]
struct CenterChromeKey {
    doc_uid: u64,
    sheet_idx: usize,
    sel: (u32, u32),
    sel_end: (u32, u32),
    extra_sel_len: usize,
    doc_gen: u64,
    edit_spot: Option<EditSpot>,
    edit_mode: Option<EditMode>,
    ribbon_tab: usize,
    ribbon_collapsed: bool,
    show_start: bool,
    show_formulas: bool,
    backstage: bool,
    dialog_modal: bool,
    canvas_focus: app_state::CanvasFocusKey,
    non_ai_sidebar: Option<app_state::RightSidebarSlot>,
    overlay_fp: u64,
}

/// 拖入的图片批次（若当前处于模态框或未提交的数据验证草稿中，先排队待完成后再插入）。
pub(crate) struct PendingImageDrop {
    paths: Vec<PathBuf>,
    target: doc_io::path_checks::ImageDropTarget,
    embed_in_cell: bool,
}

struct SheetApp {
    // ---- 冻结的 9 个单文档核心投影字段（与 DocSession.core 穷尽解构对称搬运）----
    wb: Workbook,
    undo: sheetcore::undo::UndoStack,
    sheet_idx: usize,
    sel: (u32, u32),
    sel_end: (u32, u32),
    doc_gen: u64,
    pub(crate) doc_uid: u64,
    tasks: Box<DocumentTasks>,
    net: Option<net::Net>,
    // ---- 统一单文档生命周期状态域（切文档标签原子换入换出）----
    pub(crate) doc: Box<DocState>,
    // ---- 既有 8 个高频子域/核心状态 ----
    status: String,
    editing: Option<EditState>,
    find: FindState,
    ai: Box<ai_agent::AiState>,
    pivot_ui: Box<pivot_ui::PivotUiState>,
    chart_studio: Box<chart_ui::ChartStudioState>,
    comments_panel: comments_panel::CommentsPanelState,
    print_studio: Box<print_studio::PrintStudioState>,
    // ---- 按生命周期收敛的 10 个独立子状态域（原生字段级 split-borrow）----
    pub(crate) workspace: AppWorkspaceState,
    pub(crate) app: Box<AppRuntimeState>,
    pub(crate) editor: Box<EditorSessionState>,
    pub(crate) clipboard: Box<ClipboardState>,
    pub(crate) find_jobs: FindJobsState,
    pub(crate) interaction: Box<GridInteractionState>,
    pub(crate) chrome: ChromeState,
    pub(crate) dialogs: Box<DialogsState>,
    pub(crate) caches: Box<RenderCacheState>,
    pub(crate) probes: ProbeState,
}

impl structural_ops::StructuralOpsHost for SheetApp {
    fn try_external_history(&mut self, redo: bool) -> Option<bool> {
        self.apply_external_pivot_history(redo)
    }

    fn flush_before_ordered_change(&mut self) -> bool {
        self.flush_before_ordered_change().is_ok()
    }

    fn range_edit_allowed(
        &self,
        sheet_id: u64,
        pr: &sheetcore::protection::ProtectedRange,
    ) -> bool {
        SheetApp::range_edit_allowed(self, sheet_id, pr)
    }

    fn ctx_mut(&mut self) -> structural_ops::StructuralOpsCtx<'_> {
        let editing_starts_with_eq = self.can_switch_target_for_formula_ref();
        structural_ops::StructuralOpsCtx {
            wb: &mut self.wb,
            undo: &mut self.undo,
            sheet_idx: &mut self.sheet_idx,
            sel: &mut self.sel,
            sel_end: &mut self.sel_end,
            doc_gen: &mut self.doc_gen,
            doc_uid: self.doc_uid,
            wb_epoch: self.workspace.wb_epoch,
            tasks: &mut self.tasks,
            net: self.net.as_ref(),
            view: &mut self.doc.view,
            calc: &mut self.doc.calc,
            collab: &mut self.doc.collab,
            status: &mut self.status,
            is_editing: self.editing.is_some(),
            editing_starts_with_eq,
            wiz_pick_active: self.editor.wiz_pick.is_some(),
            tabs: &mut self.workspace.tabs,
            active_tab: self.workspace.active_tab,
            selected_sheets: &mut self.interaction.selected_sheets,
            nav_rect: &mut self.interaction.nav_rect,
            dv_open: &mut self.interaction.dv_open,
            last_view: self.interaction.last_view,
            scroll_target: &mut self.interaction.scroll_target,
            cf_stats_gen: &mut self.caches.cf_stats_gen,
            invalid_gen: &mut self.caches.invalid_gen,
            outline_cache: &mut self.caches.outline_cache,
            sort_warn_dlg: &mut self.dialogs.data.sort_warn_dlg,
            delete_sheet_confirm: &mut self.dialogs.collab_chart_app.delete_sheet_confirm,
        }
    }

    fn sel_rect(&self) -> (u32, u32, u32, u32) {
        SheetApp::sel_rect(self)
    }

    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> {
        SheetApp::sel_rects(self)
    }

    fn view_axes(&self) -> (std::sync::Arc<sheetcore::layout::Axis>, std::sync::Arc<sheetcore::layout::Axis>) {
        SheetApp::view_axes(self)
    }

    fn cached_page_geometry(
        &self,
        cols: &sheetcore::layout::Axis,
        rows: &sheetcore::layout::Axis,
    ) -> Option<std::sync::Arc<PageGeo>> {
        if self.doc.view.view_mode == 0 {
            return None;
        }
        let sh = self.wb.sheet(self.sheet_idx);
        let key = (
            sh.identity,
            grid::page_geometry_bounds_fingerprint(sh),
            rows.revision(),
            cols.revision(),
            self.doc.view.view_mode,
            self.doc.view.zoom.to_bits(),
        );
        self.caches
            .page_geometry
            .as_ref()
            .filter(|(k, setup, _)| *k == key && setup == &sh.page)
            .map(|(_, _, g)| g.clone())
    }

    fn cancel_page_setup_pick_before_sheet_switch(&mut self) {
        if self.dialogs.page_setup.page_setup_open
            && self.wb.sheet(self.sheet_idx).identity == self.dialogs.page_setup.page_setup_sheet
            && let Some(pick) = self.dialogs.page_setup.ui.picking.take()
        {
            self.restore_grid_selection(pick.original);
            self.dialogs.page_setup.ui.synced = false;
            self.dialogs.page_setup.page_setup_open = false;
            self.dialogs.page_setup.pagination_cache = None;
        }
    }

    fn split_grid_offsets(&self, doc_uid: u64, sheet_id: u64) -> Option<(usize, [egui::Vec2; 4])> {
        self.workspace
            .split_grids
            .get(&(doc_uid, sheet_id))
            .map(workbook_views::SplitGrid::active_and_offsets)
    }

    fn set_split_grid_offsets(&mut self, doc_uid: u64, sheet_id: u64, offsets: [egui::Vec2; 4]) {
        if let Some(panes) = self.workspace.split_grids.get_mut(&(doc_uid, sheet_id)) {
            panes.set_offsets(offsets);
        }
    }

    fn cf_merge_at(&self, r: u32, c: u32) -> Option<(u32, u32, u32, u32)> {
        self.caches.cf_inputs.merges.at(r, c)
    }

    fn cf_merge_matches(&self, sh: &sheetcore::Sheet) -> bool {
        self.caches.cf_inputs.merges.matches(sh)
    }

    fn merge_rect_at(&self, r: u32, c: u32) -> Option<(u32, u32, u32, u32)> {
        SheetApp::merge_rect_at(self, r, c)
    }

    fn merge_anchor_at(&self, r: u32, c: u32) -> (u32, u32) {
        SheetApp::merge_anchor_at(self, r, c)
    }

    fn clamp_rect_to_used(&self, rect: (u32, u32, u32, u32)) -> Option<(u32, u32, u32, u32)> {
        SheetApp::clamp_rect_to_used(self, rect)
    }

    fn selected_table_sort_range(&self) -> Option<grid::CellRect> {
        SheetApp::selected_table_sort_range(self)
    }

    fn edit_blocked(&mut self) -> bool {
        SheetApp::edit_blocked(self)
    }

    fn waiting_for_shared_snapshot(&mut self) -> bool {
        SheetApp::waiting_for_shared_snapshot(self)
    }

    fn prot_denied(&mut self, op: sheetcore::protection::ProtOp, what: &str) -> bool {
        SheetApp::prot_denied(self, op, what)
    }

    fn sel_blocked_at(&self, r: u32, c: u32) -> bool {
        SheetApp::sel_blocked_at(self, r, c)
    }

    fn rect_sel_blocked(&self, a: (u32, u32), b: (u32, u32)) -> bool {
        SheetApp::rect_sel_blocked(self, a, b)
    }

    fn filter_selectable_rects(
        &self,
        rects: Vec<(u32, u32, u32, u32)>,
    ) -> (Vec<(u32, u32, u32, u32)>, bool) {
        SheetApp::filter_selectable_rects(self, rects)
    }

    fn local_has_any_locked_on(&self, sheet: usize, rect: (u32, u32, u32, u32)) -> bool {
        self.wb
            .sheets
            .get(sheet)
            .is_some_and(|sh| self.local_has_any_locked(sh, rect))
    }

    fn extend_selection_to(&mut self, target: (u32, u32)) -> bool {
        self.apply_selection_span(self.sel, target, false)
    }

    fn block_selection(&mut self) {
        SheetApp::block_selection(self);
    }

    fn write_preflight(&mut self, keys: &[(u32, u32)], what: &str) -> bool {
        SheetApp::write_preflight(self, keys, what)
    }

    fn finish_pending_edit(&mut self) -> bool {
        SheetApp::finish_pending_edit(self)
    }

    fn commit_edit(&mut self) {
        SheetApp::commit_edit(self, None);
    }

    fn switch_sheet_for_ref(&mut self, idx: usize) -> bool {
        SheetApp::switch_sheet_for_ref(self, idx)
    }

    fn drop_merge_confirmation(&mut self) {
        SheetApp::drop_merge_confirmation(self);
    }

    fn cancel_layout_drags(&mut self) {
        SheetApp::cancel_layout_drags(self);
    }

    fn clear_canvas_focus_on_sheet_switch(&mut self) {
        SheetApp::clear_canvas_focus_on_sheet_switch(self);
    }

    fn remap_canvas_sheet(&mut self, new_idx: Option<usize>) {
        SheetApp::remap_canvas_sheet(self, new_idx);
    }

    fn capture_local_layers(&self, redo: bool) -> Option<crate::canvas_objects::CanvasUiRemoteGuard> {
        let (shapes, pictures) = self.undo.next_canvas_layers(redo, self.sheet_idx);
        (shapes || pictures).then(|| self.snapshot_canvas_ui(shapes, false, pictures))
    }

    fn reconcile_local_layers(&mut self, before: crate::canvas_objects::CanvasUiRemoteGuard) {
        self.reconcile_canvas_ui_after_remote_mutation(before, None, false, false);
    }

    fn clear_internal_clip(&mut self) {
        SheetApp::clear_internal_clip(self);
    }

    fn clear_notice_tag(&mut self, tag: &str) {
        SheetApp::clear_notice_tag(self, tag);
    }

    fn set_notice(&mut self, banner: NoticeBanner) {
        SheetApp::set_notice(self, banner);
    }

    fn set_status_level(&mut self, level: app_state::StatusLevel, msg: String) {
        SheetApp::set_status_with_level(self, level, msg);
    }

    fn pivot_at_sel(&self) -> Option<usize> {
        SheetApp::pivot_at_sel(self)
    }

    fn cell_in_any_pivot(&self, sheet_idx: usize, r: u32, c: u32) -> bool {
        SheetApp::cell_in_any_pivot(self, sheet_idx, r, c)
    }

    fn rect_overlaps_any_pivot(&self, sheet_idx: usize, rect: (u32, u32, u32, u32)) -> bool {
        SheetApp::rect_overlaps_any_pivot(self, sheet_idx, rect)
    }

    fn structural_partially_slices_pivot(
        &self,
        sheet_idx: usize,
        op: &sheetcore::structural::Structural,
    ) -> bool {
        SheetApp::structural_partially_slices_pivot(self, sheet_idx, op)
    }

    fn structural_lease_conflict(
        &self,
        sheet: usize,
        op: &sheetcore::structural::Structural,
    ) -> Option<(String, u32, u32)> {
        SheetApp::structural_lease_conflict(self, sheet, op)
    }

    fn confirm_native_edit(&mut self, action: native_edit_ui::AxisEdit) -> bool {
        SheetApp::confirm_native_edit(self, action)
    }

    fn only_shared_cell_edits(&self) -> bool {
        SheetApp::only_shared_cell_edits(self)
    }

    fn is_delegated_collab_client(&self) -> bool {
        SheetApp::is_delegated_collab_client(self)
    }

    fn sheet_layout_is_synced(&self, sh: &sheetcore::model::Sheet) -> bool {
        SheetApp::sheet_layout_is_synced(self, sh)
    }

    fn mark_sheet_layout_synced(&mut self, si: usize, layout_was_clean_or_synced: bool) {
        SheetApp::mark_sheet_layout_synced(self, si, layout_was_clean_or_synced);
    }

    fn mark_table_filter_synced(&mut self, sheet: usize, name: &str, range: (u32, u32, u32, u32)) {
        SheetApp::mark_table_filter_synced(self, sheet, name, range);
    }

    fn mark_sheet_filter_synced(&mut self, sheet: usize) {
        SheetApp::mark_sheet_filter_synced(self, sheet);
    }

    fn visibility_scope_for_sheet(&self, sheet: usize) -> sheetcore::tx::RecalcScope {
        SheetApp::visibility_scope_for_sheet(self, sheet)
    }

    fn shift_collab_coordinates(&mut self, sheet: usize, op: &sheetcore::structural::Structural) {
        SheetApp::shift_collab_coordinates(self, sheet, op);
    }

    fn txn_begin(&self, keys: &[(u32, u32)]) -> Vec<sheetcore::undo::CellDelta> {
        SheetApp::txn_begin(self, keys)
    }

    fn txn_end(&mut self, label: &str, before: Vec<sheetcore::undo::CellDelta>) {
        SheetApp::txn_end(self, label, before);
    }

    fn execute_local_tx(
        &mut self,
        intent: sheetcore::tx::TxIntent,
        label: Option<String>,
        focus: (usize, u32, u32),
    ) -> Result<(u64, sheetcore::tx::TxEffects), sheetcore::tx::TxError> {
        SheetApp::execute_local_tx(self, intent, label, focus)
    }

    fn execute_local_tx_with_recalc(
        &mut self,
        intent: sheetcore::tx::TxIntent,
        label: Option<String>,
        focus: (usize, u32, u32),
        structural_recalc: Option<StructuralRecalc>,
    ) -> Result<(u64, sheetcore::tx::TxEffects), sheetcore::tx::TxError> {
        SheetApp::execute_local_tx_with_recalc(self, intent, label, focus, structural_recalc)
    }

    fn apply_tx_effects(&mut self, label: &str, effects: &sheetcore::tx::TxEffects) {
        SheetApp::apply_tx_effects(self, label, effects);
    }

    fn commit_meta_tx(
        &mut self,
        label: &str,
        focus: (usize, u32, u32),
        edit: sheetcore::undo::MetaEdit,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
        sync_kinds: Vec<(usize, sheetcore::sync::SheetMetaKind)>,
    ) -> u64 {
        SheetApp::commit_meta_tx(self, label, focus, edit, recalc, invalidate_render_caches, sync_kinds)
    }

    fn finish_post_mutation_effects(
        &mut self,
        recalc: &sheetcore::tx::RecalcScope,
        invalidate_deps: bool,
        invalidate_render_caches: bool,
        clear_transient_pivot_ui: bool,
        structural_recalc: Option<StructuralRecalc>,
    ) {
        SheetApp::finish_post_mutation_effects(
            self,
            recalc,
            invalidate_deps,
            invalidate_render_caches,
            clear_transient_pivot_ui,
            structural_recalc,
        );
    }

    fn execute_table_intent(
        &mut self,
        intent: sheetcore::table_sync::TableIntent,
    ) -> Result<bool, String> {
        SheetApp::execute_table_intent(self, intent)
    }

    fn execute_delete_row_intervals(
        &mut self,
        sheet: usize,
        intervals: Vec<(u32, u32)>,
        label: String,
    ) -> Result<bool, String> {
        SheetApp::execute_delete_row_intervals(self, sheet, intervals, label)
    }

    fn replay_local_image_in_room(&mut self) -> Option<bool> {
        SheetApp::replay_local_image_in_room(self)
    }

    fn replay_runs_in_room(&mut self, redo: bool) -> bool {
        SheetApp::replay_runs_in_room(self, redo)
    }

    fn request_room_shift_replay(
        &mut self,
        id: u64,
        patch: std::sync::Arc<sheetcore::cell_shift_patch::CellShiftPatch>,
        redo: bool,
    ) -> bool {
        SheetApp::request_room_shift_replay(self, id, patch, redo)
    }

    fn request_room_tx_replay(
        &mut self,
        id: u64,
        patch: std::sync::Arc<sheetcore::tx::RoomTxPatch>,
        redo: bool,
    ) -> bool {
        SheetApp::request_room_tx_replay(self, id, patch, redo)
    }

    fn request_room_axis_permute(
        &mut self,
        sheet: usize,
        axis: sheetcore::refs::Axis,
        from: u32,
        n: u32,
        drop: u32,
    ) -> Result<bool, String> {
        SheetApp::request_room_axis_permute(self, sheet, axis, from, n, drop)
    }

    fn broadcast_line_permutation(
        &mut self,
        sheet: usize,
        order: sheetcore::data_tools::LinePermutation,
        cells: Vec<(u32, u32, bool)>,
    ) -> Option<u64> {
        SheetApp::broadcast_line_permutation(self, sheet, order, cells.into_iter())
    }

    fn broadcast_pivot_sync(
        &mut self,
        patch: sheetcore::pivot_sync::PivotSyncPatch,
        base_sheet_names: Vec<String>,
        was_shared_only: bool,
    ) {
        SheetApp::broadcast_pivot_sync(self, patch, base_sheet_names, was_shared_only);
    }

    fn broadcast_cells(&mut self, keys: &[(usize, u32, u32)]) {
        SheetApp::broadcast_cells(self, keys);
    }

    fn broadcast_cell_styles(&mut self, keys: &[(usize, u32, u32)]) {
        SheetApp::broadcast_cell_styles(self, keys);
    }

    fn audit_on_undo(&mut self, undone_id: u64) {
        if self.editor.last_flash_fill.as_ref().is_some_and(|s| s.owner_id == Some(undone_id)) {
            self.editor.last_flash_fill = None;
        }
        SheetApp::audit_on_undo(self, undone_id);
    }

    fn audit_on_redo(&mut self, redone_id: u64) {
        SheetApp::audit_on_redo(self, redone_id);
    }

    fn project_revision_axis(&mut self, sheet: usize, source: (u64, u64), op: &sheetcore::structural::Structural) {
        self.follow_revision_axis(sheet, source, op);
    }

    fn audit_note_undo_applied(&mut self, applied: &sheetcore::undo::Applied) {
        SheetApp::audit_note_undo_applied(self, applied);
    }

    fn audit_note_structural(
        &mut self,
        site: Option<u32>,
        sheet_idx: usize,
        op: &sheetcore::structural::Structural,
        undo_id: Option<u64>,
    ) {
        SheetApp::audit_note_structural(self, site, sheet_idx, op, undo_id);
    }

    fn structural_updates(
        &self,
        sheet: usize,
        op: &sheetcore::structural::Structural,
    ) -> StructuralRecalc {
        SheetApp::structural_updates(self, sheet, op)
    }

    fn recalc_all_and_deps_adaptive(&mut self) {
        SheetApp::recalc_all_and_deps_adaptive(self);
    }

    fn recalc_and_broadcast(&mut self, keys: &[(usize, u32, u32)]) {
        SheetApp::recalc_and_broadcast(self, keys);
    }

    fn recalc_filter_hidden_on(&mut self, sheet_idx: usize) {
        SheetApp::recalc_filter_hidden_on(self, sheet_idx);
    }

    fn run_reorder(
        &mut self,
        rect: (u32, u32, u32, u32),
        operation: data_reorder::Operation,
    ) {
        SheetApp::run_reorder(self, rect, operation);
    }

    fn open_data_dlg_with_col(&mut self, tab: u8, preferred_col: Option<u32>) {
        SheetApp::open_data_dlg_with_col(self, tab, preferred_col);
    }

    fn replay_external_ref_history(&mut self, source_entry_id: u64, redo: bool) {
        SheetApp::replay_external_ref_history(self, source_entry_id, redo);
    }

    fn commit_peer_eq_meta(
        &mut self,
        sheet: usize,
        label: &str,
        kind: sheetcore::sync::SheetMetaKind,
    ) -> Result<bool, String> {
        SheetApp::commit_peer_eq_meta(self, sheet, label, kind)
    }

    fn mark_peer_eq_meta_synced(
        &mut self,
        sheet: usize,
        kind: &sheetcore::sync::SheetMetaKind,
        layout_ok_before: bool,
    ) {
        SheetApp::mark_peer_eq_meta_synced(self, sheet, kind, layout_ok_before);
    }

    fn prepare_cloned_sheet_objects(
        &self,
        wb: &Workbook,
        sheet: &mut sheetcore::Sheet,
        orig_name: &str,
    ) {
        SheetApp::prepare_cloned_sheet_objects(wb, sheet, orig_name);
    }

    fn open_transferred_workbook_in_new_tab(&mut self, new_wb: Workbook) {
        self.release_lock();
        self.cancel_bg_recalc_on_switch();
        let parked = self.park_current();
        self.workspace.tabs[self.workspace.active_tab] = TabSlot::Parked(parked);
        self.workspace.tabs.push(TabSlot::Active);
        self.workspace.active_tab = self.workspace.tabs.len() - 1;
        self.install_blank_doc_state(new_wb);
        self.reset_editor_state();
        self.doc_uid = next_doc_uid();
        self.ai.sync_sandbox_mounts_for_doc(self.doc_uid);
        self.workspace.wb_epoch = self.workspace.wb_epoch.wrapping_add(1);
        self.load_sheet_view(0);
        self.recalc_all_and_deps_adaptive();
    }

    fn try_request_room_axis_structural(
        &mut self,
        sheet: usize,
        op: &sheetcore::structural::Structural,
    ) -> Result<bool, String> {
        SheetApp::try_request_room_axis_structural(self, sheet, op)
    }

    fn submit_parked_tab_sheet_transfer(
        &mut self,
        target_doc: usize,
        patch: sheetcore::tx::SheetTabPatch,
        pending: crate::doc_session::PendingCrossTabSheetMove,
    ) -> Result<(), String> {
        SheetApp::submit_parked_tab_sheet_transfer(self, target_doc, patch, pending)
    }

    fn lock_now(&self) -> u64 {
        SheetApp::lock_now(self)
    }
}

impl recalc_sched::RecalcSchedHost for SheetApp {
    fn processing_parked_book(&self) -> bool { self.workspace.polling_parked_collab }
    fn ctx_mut(&mut self) -> recalc_sched::RecalcSchedCtx<'_> {
        recalc_sched::RecalcSchedCtx {
            wb: &mut self.wb,
            sheet_idx: self.sheet_idx,
            sel: &mut self.sel,
            sel_end: &mut self.sel_end,
            extra_sel: &mut self.doc.view.extra_sel,
            nav_rect: &mut self.interaction.nav_rect,
            doc_gen: &mut self.doc_gen,
            doc_uid: self.doc_uid,
            wb_epoch: self.workspace.wb_epoch,
            tasks: &mut self.tasks,
            calc: &mut self.doc.calc,
            analysis: &mut self.doc.analysis,
            cf_stats_gen: &mut self.caches.cf_stats_gen,
            status: &mut self.status,
            joined_doc: self.doc.collab.joined_doc,
            in_snapshot: self.doc.collab.in_snapshot,
            room_lost: self.doc.collab.room_lost,
            shared_cell_generation: &mut self.doc.collab.shared_cell_generation,
        }
    }

    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> {
        SheetApp::sel_rects(self)
    }

    fn sel_rect(&self) -> (u32, u32, u32, u32) {
        SheetApp::sel_rect(self)
    }

    fn only_shared_cell_edits(&self) -> bool {
        SheetApp::only_shared_cell_edits(self)
    }

    fn is_delegated_collab_client(&self) -> bool {
        SheetApp::is_delegated_collab_client(self)
    }

    fn advance_pending_outbox_coverage_gen(&mut self, prev_gen: u64, next_gen: u64) {
        self.doc
            .collab
            .outbox
            .advance_pending_delegated_coverage_gen(self.doc_uid, prev_gen, next_gen);
    }

    fn sync_xlinks_from_open_tabs_inline(&mut self) -> Vec<String> {
        SheetApp::sync_xlinks_from_open_tabs_inline(self)
    }

    fn ai_recalculated(&mut self, gen_at: u64) {
        SheetApp::ai_recalculated(self, gen_at);
    }

    fn broadcast_cells(&mut self, keys: &[(usize, u32, u32)]) {
        SheetApp::broadcast_cells(self, keys);
    }

    fn push_goto_history(&mut self, si: usize, r: u32, c: u32) {
        SheetApp::push_goto_history(self, si, r, c);
    }

    fn switch_sheet_view(&mut self, idx: usize) -> bool {
        SheetApp::switch_sheet_view(self, idx)
    }

    fn ensure_visible(&mut self) {
        SheetApp::ensure_visible(self);
    }

    fn filter_selectable_rects_on(
        &self,
        sheet: usize,
        rects: Vec<(u32, u32, u32, u32)>,
    ) -> (Vec<(u32, u32, u32, u32)>, bool) {
        SheetApp::filter_selectable_rects_on(self, sheet, rects)
    }

    fn block_selection(&mut self) {
        SheetApp::block_selection(self);
    }
}

impl fill_ops::FillOpHost for SheetApp {
    fn ctx_mut(&mut self) -> fill_ops::FillOpCtx<'_> {
        fill_ops::FillOpCtx {
            wb: &mut self.wb,
            sheet_idx: self.sheet_idx,
            sel: &mut self.sel,
            sel_end: &mut self.sel_end,
            status: &mut self.status,
            extra_sel: &self.doc.view.extra_sel,
            selected_sheets: &self.interaction.selected_sheets,
            last_fill: &mut self.editor.last_fill,
            manual_calc: self.doc.calc.manual_calc,
            has_deps: !self.doc.calc.deps.is_empty(),
        }
    }

    fn sel_rect(&self) -> (u32, u32, u32, u32) {
        SheetApp::sel_rect(self)
    }

    fn has_net(&self) -> bool {
        self.net.is_some()
    }

    fn in_room(&self) -> bool {
        self.net.is_some() || self.doc.collab.room_lost
    }

    fn follows_moves_on_protected_sheets(&self) -> bool {
        SheetApp::follows_moves_on_protected_sheets(self)
    }

    fn collab_blocks_validation_sync(&self) -> bool {
        (self.net.is_some() || self.doc.collab.room_lost)
            && self
                .net
                .as_ref()
                .is_none_or(|n| !n.supports_validation_sync())
    }

    fn edit_blocked(&mut self) -> bool {
        SheetApp::edit_blocked(self)
    }

    fn finish_edit_for_selection_command(&mut self) -> bool {
        SheetApp::finish_edit_for_selection_command(self)
    }

    fn rect_overlaps_any_pivot(&self, sheet_idx: usize, rect: (u32, u32, u32, u32)) -> bool {
        SheetApp::rect_overlaps_any_pivot(self, sheet_idx, rect)
    }

    fn structural_partially_slices_pivot(
        &self,
        sheet_idx: usize,
        op: &sheetcore::structural::Structural,
    ) -> bool {
        SheetApp::structural_partially_slices_pivot(self, sheet_idx, op)
    }

    fn delete_pivot_by_id(&mut self, pivot_id: u64) {
        SheetApp::delete_pivot_by_id(self, pivot_id);
    }

    fn thread_rects_allowed(&mut self, sheet: usize, rects: &[(u32, u32, u32, u32)]) -> bool {
        SheetApp::thread_rects_allowed(self, sheet, rects)
    }

    fn preflight_access(&mut self, req: &crate::tx_exec::AccessRequirements, label: &str) -> bool {
        match SheetApp::preflight_access(self, req, label) {
            Ok(()) => true,
            Err(
                err @ (sheetcore::tx::TxError::InvalidSheet
                | sheetcore::tx::TxError::InvalidCellCoord),
            ) => {
                self.status = err.message().into();
                false
            }
            Err(_) => false,
        }
    }

    fn can_paste_validations(&mut self, carry: bool) -> bool {
        SheetApp::can_paste_validations(self, carry)
    }

    fn shift_insert_collab_lock_conflict(
        &self,
        sheet: usize,
        rects: &[(u32, u32, u32, u32)],
    ) -> Option<String> {
        let site = self
            .net
            .as_ref()
            .map(|net| net.site)
            .or_else(|| self.doc.collab.peer.as_ref().map(|peer| peer.site))
            .unwrap_or(0);
        let now = self.lock_now();
        for &rect in rects {
            let host = self
                .net
                .as_ref()
                .and_then(|net| net.host_lock_conflict_rect(sheet, rect));
            if let Some((0, message, _, _)) = &host {
                return Some(message.clone());
            }
            let holder = host.map(|(_, name, row, col)| (name, row, col)).or_else(|| {
                self.doc
                    .collab
                    .locks
                    .conflicts_rect(sheet, rect.0, rect.1, rect.2, rect.3, site, now)
                    .map(|((row, col), lease)| (lease.name.clone(), row, col))
            });
            if let Some((name, row, col)) = holder {
                return Some(format!(
                    "{name} 正在编辑 {}，不能插入并移动",
                    cell_name(row, col)
                ));
            }
        }
        None
    }

    fn room_paste_original(&self, carry: bool) -> Option<Workbook> {
        SheetApp::room_paste_original(self, carry)
    }

    fn submit_room_paste(
        &mut self,
        original: Workbook,
        include_merges: bool,
        clear_cut: bool,
    ) -> bool {
        SheetApp::submit_room_paste(self, original, include_merges, clear_cut)
    }

    fn submit_room_drag(
        &mut self,
        original: Workbook,
        keys: Vec<(u32, u32)>,
        move_range: Option<sheetcore::cell_shift_patch::PortableMoveRange>,
    ) -> bool {
        self.doc.collab.shift_intro.pending_room_move_range = move_range;
        let ok = SheetApp::submit_room_drag(self, original, keys);
        self.doc.collab.shift_intro.pending_room_move_range = None;
        ok
    }

    fn broadcast_style_if_connected(
        &mut self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    ) {
        let _ = self.enqueue_collab_styles(sheet, items);
    }

    fn queue_or_broadcast_style(
        &mut self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    ) {
        SheetApp::queue_or_broadcast_style(self, sheet, items);
    }

    fn record_revision_sample(
        &mut self,
        label: &str,
        deltas: &[sheetcore::undo::CellDelta],
        total: usize,
    ) {
        SheetApp::record_revision_sample(self, label, deltas, total);
    }

    fn record_cow_batch_revision_and_audit(
        &mut self,
        label: &str,
        sheet_idx: usize,
        before: &sheetcore::Sheet,
        sample: &[sheetcore::undo::CellDelta],
        total: usize,
    ) {
        SheetApp::record_cow_batch_revision_and_audit(self, label, sheet_idx, before, sample, total);
    }

    fn commit_fill_move_references_tx(
        &mut self,
        action: sheetcore::undo::Action,
        notes: Option<sheetcore::undo::NoteUndoEdit>,
        refs: sheetcore::undo::MoveReferences,
        record_revision: bool,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
        broadcast_cells: &[(usize, u32, u32)],
        broadcast_notes: bool,
    ) -> Option<u64> {
        SheetApp::commit_fill_move_references_tx(
            self,
            action,
            notes,
            refs,
            record_revision,
            recalc,
            invalidate_render_caches,
            broadcast_cells,
            broadcast_notes,
        )
    }

    fn propagate_external_ref_changes(
        &mut self,
        changes: &[sheetcore::xlinks::ExternalRefChange],
        source_entry_id: Option<u64>,
    ) {
        SheetApp::propagate_external_ref_changes(self, changes, source_entry_id);
    }

    fn commit_fill_notes_tx(
        &mut self,
        action: sheetcore::undo::Action,
        notes: Option<sheetcore::undo::NoteUndoEdit>,
        record_revision: bool,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
        broadcast_cells: &[(usize, u32, u32)],
        broadcast_notes: bool,
    ) -> Option<u64> {
        SheetApp::commit_fill_notes_tx(
            self,
            action,
            notes,
            record_revision,
            recalc,
            invalidate_render_caches,
            broadcast_cells,
            broadcast_notes,
        )
    }

    fn grouped_clear_commit(&self) -> Option<fill_ops::GroupedClearCommit<Self>> {
        Some(SheetApp::commit_grouped_snapshots_tx)
    }

    fn commit_fill_cow_batch_tx(
        &mut self,
        label: &str,
        sheet_idx: usize,
        before_sheet: &sheetcore::Sheet,
        focus: (usize, u32, u32),
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
    ) -> Option<u64> {
        SheetApp::commit_cow_batch_tx(
            self,
            label,
            sheet_idx,
            before_sheet,
            focus,
            recalc,
            invalidate_render_caches,
        )
    }

    fn commit_structure_tx(
        &mut self,
        label: &str,
        focus: (usize, u32, u32),
        before: sheetcore::undo::StructureSnapshot,
        after: sheetcore::undo::StructureSnapshot,
        effects: sheetcore::tx::TxEffects,
    ) {
        SheetApp::commit_structure_tx(self, label, focus, before, after, effects);
    }

    fn audit_note_style_rects(
        &mut self,
        label: &str,
        sheet_idx: usize,
        rects: &[(u32, u32, u32, u32)],
        undo_id: Option<u64>,
    ) {
        SheetApp::audit_note_style_rects(self, label, sheet_idx, rects, undo_id);
    }

    fn set_repeat_action(&mut self, act: RepeatAction) {
        SheetApp::set_repeat_action(self, act);
    }

    fn apply_style_with(&mut self, f: fn(&mut sheetcore::style::CellStyle)) {
        SheetApp::apply_style(self, f);
    }

    fn smart_fill_to_mode_checked(
        &mut self,
        target_row: u32,
        vertical: bool,
        mode: fill_seq::FillMode,
        record_last_fill: bool,
    ) -> bool {
        SheetApp::smart_fill_to_mode_checked(self, target_row, vertical, mode, record_last_fill)
    }
}

#[derive(Default)]
pub(crate) struct DvEditMeta {
    rects: Vec<(u32, u32, u32, u32)>,
    preview_at: (u32, u32),
    /// `rects` 所属工作表的身份与坐标版本。窗口不锁表格，打开期间可能切表或增删行列。
    target: Option<(u64, u64)>,
    source_rule: Option<sheetcore::dv::DataValidation>,
    has_other_same: bool,
    apply_to_same: bool,
    extend_notice: bool,
}

/// 最近文件列表的内存缓存项：避免主页与后台页每帧重复读盘和 stat 网络盘路径。
#[derive(Clone)]
pub(crate) struct HomeRecentEntry {
    pub(crate) path: PathBuf,
    pub(crate) lower_haystack: String,
    pub(crate) name: String,
    pub(crate) short_dir: String,
    pub(crate) size_txt: String,
    /// 缓存原始时间，切换语言与时间流逝都不必重新探测文件。
    pub(crate) modified_ms: Option<u64>,
    pub(crate) pinned: bool,
}

impl HomeRecentEntry {
    fn size_label(&self) -> &str {
        if self.size_txt == "共享盘" { i18n::pick("共享盘", "Network") } else { &self.size_txt }
    }
}

/// UI-16：移动或复制工作表对话框的草稿（支持当前工作簿、其他已打开标签或新建工作簿）。
#[derive(Clone, Copy)]
pub(crate) struct SheetMoveDlg {
    src: usize,
    copy: bool,
    /// 插入位置：0..=len，len 表示末尾
    target: usize,
    /// 目标工作簿：None = 当前工作簿，Some(usize::MAX) = 新工作簿，Some(tab_idx) = 已打开的其他标签页
    target_doc: Option<usize>,
}

/// 标签页槽位：一个是当前活动的，其余挂起
pub(crate) struct XlinkWatchResult {
    doc_uid: u64,
    resolved: std::collections::HashMap<usize, Option<PathBuf>>,
    updates: Vec<(
        usize,
        (PathBuf, u64, u128, u64),
        (
            Vec<String>,
            std::collections::BTreeMap<(usize, u32, u32), sheetcore::model::Value>,
            Option<Vec<(String, Option<usize>, String)>>,
        ),
    )>,
}

enum RevisionWriteCmd {
    Append {
        path: PathBuf,
        entry: sheetcore::revision::Entry,
        legacy: bool,
    },
    Flush(std::sync::mpsc::Sender<()>),
}

/// A single ordered marker in the writer's FIFO. Opening and saving move this
/// receiver to the worker that actually needs the preceding writes to be done.
#[derive(Default)]
pub(crate) struct RevisionBarrier(Option<std::sync::mpsc::Receiver<()>>);

impl RevisionBarrier {
    fn wait(self) {
        if let Some(ack) = self.0 {
            let _ = ack.recv();
        }
    }
}

/// Dedicated single-thread background writer for per-edit revision logs (`add_revision`).
/// Keeps single-cell Enter/Tab commits free of synchronous disk I/O while guaranteeing
/// FIFO ordering of append, rotation and flush. Drop drains the remaining queue.
#[derive(Default)]
pub(crate) struct RevisionLogWriter {
    tx: Option<std::sync::mpsc::Sender<RevisionWriteCmd>>,
    handle: Option<std::thread::JoinHandle<()>>,
    write_failures: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl RevisionLogWriter {
    fn spawn_worker(&mut self) {
        let (tx, rx) = std::sync::mpsc::channel::<RevisionWriteCmd>();
        let write_failures = self.write_failures.clone();
        let handle = std::thread::spawn(move || {
            let mut pending: Option<RevisionWriteCmd> = None;
            loop {
                let first = match pending.take() {
                    Some(cmd) => cmd,
                    None => match rx.recv() {
                        Ok(cmd) => cmd,
                        Err(_) => break,
                    },
                };
                match first {
                    RevisionWriteCmd::Append { path, entry, legacy } => {
                        // Coalesce consecutive Appends targeting the same `(path, legacy)` into a
                        // single file open/write/close while strictly preserving Flush barriers
                        // and FIFO ordering across different paths.
                        let mut batch = vec![entry];
                        while batch.len() < 128 {
                            match rx.try_recv() {
                                Ok(RevisionWriteCmd::Append {
                                    path: next_path,
                                    entry: next_entry,
                                    legacy: next_legacy,
                                }) if next_path == path && next_legacy == legacy => {
                                    batch.push(next_entry);
                                }
                                Ok(other) => {
                                    pending = Some(other);
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                        let result = if legacy {
                            sheetcore::revision::append_batch(&path, &batch)
                        } else {
                            sheetcore::revision::append_audit_batch(&path, &batch)
                        };
                        if result.is_err() {
                            // Report failures even when the corresponding open/save was cancelled.
                            write_failures.fetch_add(batch.len(), std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    RevisionWriteCmd::Flush(ack) => {
                        let _ = ack.send(());
                    }
                }
            }
        });
        self.tx = Some(tx);
        self.handle = Some(handle);
    }

    fn enqueue(&mut self, path: PathBuf, entry: sheetcore::revision::Entry, legacy: bool) {
        if self.tx.is_none() {
            self.spawn_worker();
        }
        let cmd = RevisionWriteCmd::Append { path, entry, legacy };
        if let Some(tx) = &self.tx {
            if let Err(std::sync::mpsc::SendError(unsent)) = tx.send(cmd) {
                // Worker exited unexpectedly: join old handle, respawn cleanly, and retry once.
                self.tx = None;
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
                self.spawn_worker();
                if let Some(tx2) = &self.tx {
                    let _ = tx2.send(unsent);
                }
            }
        }
    }

    fn barrier(&self) -> RevisionBarrier {
        let Some(tx) = &self.tx else { return RevisionBarrier::default() };
        // A rendezvous channel would stall all later writes while an open worker
        // is parsing, still queued or its save target picker has been cancelled.
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        let _ = tx.send(RevisionWriteCmd::Flush(ack_tx));
        RevisionBarrier(Some(ack_rx))
    }

    fn flush(&self) {
        self.barrier().wait();
    }

    fn take_write_failures(&self) -> usize {
        self.write_failures.swap(0, std::sync::atomic::Ordering::Relaxed)
    }
}

impl Drop for RevisionLogWriter {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Precomputed auxiliary metadata produced in parallel by the open worker after `OpenMsg::Loaded`.
pub(crate) struct OpenAuxData {
    pub(crate) audit_verification: Option<sheetcore::audit::AuditVerification>,
    pub(crate) revisions: Vec<sheetcore::revision::Entry>,
    pub(crate) views: Vec<ui_prefs::SavedView>,
    pub(crate) recent_paths: Option<Vec<PathBuf>>,
    pub(crate) device_pubkey: Option<String>,
}

enum OpenMsg {
    /// The worker resolved a different spelling of an already-open or loading path.
    DuplicatePath(PathBuf),
    /// Cached first display, whether automatic formulas need checking, diagnostics, file hash.
    Loaded(Box<Workbook>, bool, Box<sheetcore::xlsx::LoadDiag>, String),
    /// 打开后的公式计算或外链刷新已完成。
    Recalced(Box<Workbook>, Box<sheetcore::formula::deps::Deps>),
    /// Cached values can stay on screen (verified, manual mode, or no formulas).
    DepsReady(Box<sheetcore::formula::deps::Deps>, Vec<sheetcore::xlinks::ExternalBook>),
    /// 手动“重算全部”的后台结果（带上发起时的 wb_epoch 与 doc_gen）
    RecalcedWb(Box<Workbook>, Box<sheetcore::formula::deps::Deps>, u64, u64, bool),
    /// 后台重算被取消（未写回，模型保持原值）
    RecalcCancelled,
    /// 后台探测到加密工作簿（如 CFB 加密 `.xls`/`.xlsx`），通知 UI 弹出密码框，避免主线程同步解析大文件 CFB 目录
    NeedsPassword(PathBuf),
    /// 密码弹窗触发的异步解密失败（回弹密码框并展示错误提示，不阻塞 UI 也不解密两遍）
    PasswordFailed(PathBuf, String),
    Failed(String),
}

fn open_load_stage_label(ctrl: &sheetcore::xlsx::LoadControl) -> Option<&'static str> {
    let zh = ctrl.stage_label()?;
    Some(crate::i18n::pick(zh, match ctrl.stage() {
        sheetcore::xlsx::LOAD_STAGE_READING => "Reading workbook structure",
        sheetcore::xlsx::LOAD_STAGE_OFFICE_CONVERT => "Converting with local Office",
        sheetcore::xlsx::LOAD_STAGE_PARSING => "Parsing worksheet data",
        sheetcore::xlsx::LOAD_STAGE_VERIFYING => "Verifying workbook integrity",
        _ => "Preparing to display",
    }))
}

fn open_display_name(label: &str) -> String {
    let display_name = std::path::Path::new(label)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(label);
    if display_name.chars().count() > 36 {
        let mut s: String = display_name.chars().take(35).collect();
        s.push('…');
        s
    } else {
        display_name.to_string()
    }
}

fn format_open_overlay<'a>(
    label: &str,
    stage: Option<&'a str>,
    prog: Option<f32>,
    secs: f32,
) -> (&'a str, String) {
    let en = crate::i18n::is_en();
    let title = stage.unwrap_or(crate::i18n::pick("正在打开", "Opening"));
    let short_name = open_display_name(label);
    let detail = match prog {
        Some(p) if en => format!("{short_name} ({:.0}%, {secs:.1}s elapsed)", p * 100.0),
        None if en => format!("{short_name} ({secs:.1}s elapsed)"),
        Some(p) => format!("{short_name}（{:.0}%，已等待 {secs:.1}s）", p * 100.0),
        None => format!("{short_name}（已等待 {secs:.1}s）"),
    };
    (title, detail)
}

// ---------------------------------------------------------------- 右键菜单（Excel 365 样式）

/// 清除的三种粒度（对应 Excel 清除内容 / 清除格式 / 清除全部）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ClearPart {
    Contents,
    Formats,
    All,
}

pub(crate) struct FrameProbe {
    limit: usize,
    previous_start: Option<std::time::Instant>,
    builds: Vec<f64>,
    intervals: Vec<f64>,
    backend: Vec<f64>,
}

impl FrameProbe {
    fn from_env() -> Option<Self> {
        let limit = debug_flags::var("SC_FRAME_LOG")?.parse().ok()?;
        (limit > 0).then(|| Self { limit, previous_start: None, builds: Vec::new(), intervals: Vec::new(), backend: Vec::new() })
    }

    fn sample(&mut self, start: std::time::Instant, backend_seconds: Option<f32>) -> bool {
        let Some(previous) = self.previous_start.replace(start) else { return false };
        if let Some(elapsed) = backend_seconds { self.backend.push(f64::from(elapsed) * 1000.0); }
        self.intervals.push((start - previous).as_secs_f64() * 1000.0);
        self.builds.push(start.elapsed().as_secs_f64() * 1000.0);
        if self.builds.len() < self.limit { return false; }
        for (tag, label, samples) in [
            ("cpu", "帧 update() 耗时", &mut self.builds),
            ("frame", "帧相邻 update() 开始间隔", &mut self.intervals),
            ("backend", "eframe 帧 CPU 耗时（含三角化和渲染提交，排除 vsync 等待）", &mut self.backend),
        ] {
            if samples.is_empty() { continue; }
            let avg = samples.iter().sum::<f64>() / samples.len() as f64;
            let (n, p50, p95, max) = probe_stats(samples);
            eprintln!("[{tag}] {n} {label}：avg={avg:.2}ms p50={p50:.2}ms p95={p95:.2}ms max={max:.2}ms");
        }
        true
    }
}

impl SheetApp {
    fn new_with_paths(cc: &eframe::CreationContext<'_>, initial_paths: Vec<PathBuf>) -> Box<Self> {
        let mut app = Self::new_with_context_paths(&cc.egui_ctx, initial_paths);
        #[cfg(feature = "glow")]
        if cc.gl.is_some() && (app.tasks.open_rx.is_some() || app.wb.path.is_some()) {
            app.prepare_glow_open_workers(&cc.egui_ctx);
            return app;
        }
        app
    }

    // On Windows/Glow the first OS thread created after presenting the window can
    // stall the next GL synchronization for 100+ ms. Start the real consumers
    // before the first present. No directory, session or workbook work is sent
    // until the usual UI paths have a request for it.
    #[cfg(any(feature = "glow", test))]
    fn prepare_glow_open_workers(&mut self, ctx: &egui::Context) {
        sheetcore::formula::prepare_workers();
        system_fonts::async_loader();
        disposal_worker();
        self.caches.diagnostics.prepare_worker();
        if self.app.revision_writer.tx.is_none() {
            self.app.revision_writer.spawn_worker();
        }
        self.app.session_monitor.get_or_insert_with(|| {
            SessionMonitor::start(SessionMonitorConfig::default(), Vec::new(), ctx.clone())
        });
        self.app.tree.prepare_readers(ctx);
    }

    fn new_with_context_paths(ctx: &egui::Context, initial_paths: Vec<PathBuf>) -> Box<Self> {
        let mut iter = initial_paths.into_iter();
        let first = iter.next();
        let mut app = Self::new_with_context(ctx, first);
        let rest: Vec<PathBuf> = iter.collect();
        if !rest.is_empty() {
            app.open_multiple_paths(rest);
        }
        app
    }

    fn new_with_context(ctx: &egui::Context, initial: Option<PathBuf>) -> Box<Self> {
        Self::new_with_prefs(ctx,initial,None)
    }

    fn new_with_prefs(ctx:&egui::Context, initial:Option<PathBuf>, view_prefs:Option<ui_prefs::UiPrefs>) -> Box<Self> {
        #[cfg(test)]
        let test_env = test_env::TestEnv::for_app();
        let canvas_only = view_prefs.is_some();
        if !canvas_only {
            install_fonts(ctx);
            ui_kit::apply_theme(ctx);
            audit_store::prewarm_device_keypair();
        }
        // 截图时关掉淡入动画，否则会抓到窗口半透明的中间帧
        if debug_flags::shot() {
            ctx.style_mut(|s| s.animation_time = 0.0);
        }
        // 启动期只读一次 UiPrefs，同时服务 zh_preview_variant / prefs / my_name，避免 3 次重复读盘。
        let mut loaded_prefs = view_prefs.unwrap_or_else(ui_prefs::UiPrefs::load);
        let _ = i18n::sync_current_lang(i18n::AppLang::from_u8(loaded_prefs.lang));
        if let Some(v) = debug_flags::var("SC_STAT_MASK") {
            if let Ok(m) = v.parse::<u8>() {
                loaded_prefs.stat_mask = m & 0b11_1111;
            }
        }
        let init_zh_variant = ui_prefs::variant_from_u8(loaded_prefs.zh_variant);
        let init_my_name = load_display_name_from(&loaded_prefs.user_name);
        let recent_prune_rx = recent::prune_missing_async(Some(ctx.clone()));
        let initial_wb = Workbook::new_blank();
        let initial_audit_state = audit_ui::DocAuditState::new_for_blank(&initial_wb);
        let mut initial_doc = DocState::new_for_blank(&initial_wb);
        initial_doc.audit.audit_state = initial_audit_state;
        if let Some(spec) = debug_flags::var("SC_EXTRA_SEL") {
            for one in spec.split(';') {
                let p: Vec<u32> = one
                    .split(',')
                    .filter_map(|x| x.trim().parse().ok())
                    .collect();
                if p.len() == 4 {
                    initial_doc.view.extra_sel.push((p[0], p[1], p[2], p[3]));
                }
            }
        }
        if let Some(vm) = debug_flags::var("SC_VIEW_MODE").and_then(|v| v.parse().ok()) {
            initial_doc.view.view_mode = vm;
        }
        if let Some(p) = debug_flags::var("SC_COMPARE") {
            if let Ok(wb) = sheetcore::xlsx::load(std::path::Path::new(&p)) {
                initial_doc.compare.compare = Some((Box::new(wb), 0, Vec2::ZERO));
            }
        }
        initial_doc.compare.compare_window = debug_flags::is_set("SC_WIN");
        let mut app = Box::new(Self {
            wb: initial_wb,
            undo: sheetcore::undo::UndoStack::new(),
            sheet_idx: 0,
            sel: {
                let mut se = (0u32, 0u32);
                if let Some(v) = debug_flags::var("SC_SEL") {
                    if let Some((a, b)) = v.split_once(',') {
                        if let (Ok(r), Ok(c)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) {
                            se = (r, c);
                        }
                    }
                }
                se
            },
            sel_end: {
                // SC_SEL2 可单独给选区右下角（无界面验收时造多格选区）
                let mut se = (0u32, 0u32);
                if let Some(v) = debug_flags::var("SC_SEL2").or_else(|| debug_flags::var("SC_SEL")) {
                    if let Some((a, b)) = v.split_once(',') {
                        if let (Ok(r), Ok(c)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) {
                            se = (r, c);
                        }
                    }
                }
                se
            },
            doc_gen: 0,
            doc_uid: next_doc_uid(),
            tasks: Box::default(),
            net: None,
            doc: Box::new(initial_doc),
            status: "就绪".into(),
            editing: None,
            find: FindState::default(),
            ai: Box::default(),
            pivot_ui: Box::default(),
            chart_studio: Box::default(),
            comments_panel: comments_panel::CommentsPanelState::default(),
            print_studio: Box::default(),
            workspace: AppWorkspaceState {
                tabs: vec![TabSlot::Active],
                active_tab: 0,
                has_open_workbook: cfg!(test),
                show_start: false,
                wb_epoch: 0,
                confirm_close_target: None,
                resume_exit_after_close_choice: false,
                tab_close_confirm: None,
                pending_tab_closes: Vec::new(),
                close_save_error: None,
                save_all_before_exit: false,
                close_confirmed_uids: std::collections::HashSet::new(),
                prompt_next_dirty_on_exit: false,
                pending_tab_switch: None,
                pending_home_join_doc: None,
                dropped_workbooks: Default::default(),
                dropped_images: Default::default(),
                drop_waits_for_edit: false,
                path_checks: Default::default(),
                association_rx: None,
                detached_canvas: false,
                detached_pick: None,
                workbook_windows: Vec::new(),
                split_grids: HashMap::new(),
                polling_parked_collab: false,
                autosave_pace: Default::default(),
                doc_tab_rename: None,
                pinned_tabs: std::collections::HashSet::new(),
                recently_closed_tabs: std::collections::VecDeque::new(),
                batch_close_queue: std::collections::VecDeque::new(),
                doc_tab_menu: None,
            },
            app: Box::new(AppRuntimeState {
                prefs: loaded_prefs,
                ec: ErrorCheckOptions::load(),
                my_name: init_my_name,
                autosave: false,
                text_spill: true,
                show_formula_bar: true,
                show_all_comments: false,
                auto_show_selected_comment: true,
                theme_applied: None,
                wheel_scroll_lines: win_chrome::system_wheel_scroll_lines(),
                sheet_tab_split_ratio: 0.55,
                t0: std::time::Instant::now(),
                last_title: String::new(),
                last_saved_win_geom: None,
                win_geom_dirty_at: None,
                status_at: 0.0,
                feedback: Default::default(),
                status_seen: String::new(),
                status_level: app_state::StatusLevel::Info,
                status_explicit_text: None,
                status_history: std::collections::VecDeque::new(),
                status_history_open: false,
                status_history_anchor: None,
                unhandled_action: None,
                last_typing_input: None,
                multipass_nav_streak: 0,
                open_requests: None,
                shared_instance_state: None,
                allow_instance_handoff: true,
                last_instance_fp: None,
                update_done: false,
                update_ui: UpdateUiState::default(),
                update_ready_restart: false,
                firewall_job: None,
                firewall_session_epoch: None,
                session_monitor: None,
                audit_keypair: None,
                revision_writer: RevisionLogWriter::default(),
                backstage: debug_flags::is_set("SC_BACKSTAGE"),
                backstage_page: 0,
                tree: {
                let mut t = FileTree::new();
                t.set_recent(recent::load());
                t
            },
                home_query: String::new(),
                home_thumbs: std::collections::HashMap::new(),
                recent_cache: None,
                recent_fns_cache: None,
                recent_metadata: recent::MetadataWorker::new(ctx),
                recent_prune_rx: recent_prune_rx,
                recent_manual_prune_rx: None,
                recovery_worker: None,
                recovery_last_tick: std::time::Instant::now(),
                recovery_saved_gen: std::collections::HashMap::new(),
                recovery_inflight_gen: std::collections::HashMap::new(),
                recovery_orphans: Vec::new(),
                recovery_scan: Default::default(),
                recovery_pw: None,
                recovery_open: None,
                version_history: Default::default(),
                backup_center: Default::default(),
                my_templates: Default::default(),
                xlink_last_check: None,
                xlink_stamps: std::collections::HashMap::new(),
                xlink_resolved: std::collections::HashMap::new(),
                xlink_tab_gens: std::collections::HashMap::new(),
                xlink_tab_uids: std::collections::HashMap::new(),
                xlink_ref_history: std::collections::HashMap::new(),
                xlink_bg_rx: None,
                xlinks_trusted_docs: std::collections::HashSet::new(),
                outputs: Default::default(),
                bg_printers_rx: None,
                macro_run_rx: None,
                csv_job: None,
                last_collab_exit: None,
                active_non_ai_sidebar: app_state::NonAiSidebarSlot::default(),
            }),
            editor: Box::new(EditorSessionState {
                edit_doc_uid: None,
                edit_sheet: None,
                edit_sel: None,
                edit_origin_locks: None,
                edit_picked_books: std::collections::HashMap::new(),
                pick_rect: None,
                pick_anchor: None,
                pick_header_axis: None,
                pick_span: None,
                pick_drag: grid::FormulaPickDrag::None,
                wiz_pick: None,
                wiz_pick_time: 0.0,
                wiz_pick_armed: false,
                cse_pending: false,
                reviewed_array: None,
                fx_expanded: false,
                fx_bar_height: 82.0,
                fx_bar_height_manual: false,
                name_box_w: 108.0,
                name_buf: String::new(),
                name_edit: false,
                name_dropdown: false,
                name_focus_request: false,
                last_fill: None,
                last_paste: None,
                last_flash_fill: None,
                flash_job: None,
                flash_pending: None,
                flash_ghost: None,
                last_repeat_action: None,
                merge_pending: None,
                dv_alert: None,
                dv_force_once: false,
                idle_ime_composing: false,
            }),
            clipboard: Box::new(ClipboardState {
                clip: None,
                clip_notes: Vec::new(),
                clip_threads: Vec::new(),
                clip_metadata_captured: false,
                clip_cf: Default::default(),
                clip_dv: Default::default(),
                clip_dynamic: Default::default(),
                clip_runs: Default::default(),
                paste_sources: None,
                clip_pic: None,
                pic_clip_obj: None,
                tb_clip_objs: Vec::new(),
                chart_clip_obj: None,
                eager_cut_source: None,
                clip_stamp: None,
                clip_generation: 0,
                clip_seq: None,
                clip_seq_pending_sync: false,
                clip_outline: Default::default(),
                clip_copied_at: None,
                clipboard_owner: None,
                grid_paste: None,
                bg_paste: None,
                format_painter: None,
                painter_double: false,
                border_brush: None,
                border_brush_style: 1,
                border_brush_start: None,
                last_border_action: "BordersAll".into(),
                last_border_color: [0, 0, 0],
                last_fill_color: [255, 242, 0],
                last_font_color: [216, 59, 1],
                recent_colors: Vec::new(),
            }),
            find_jobs: FindJobsState {
                find_scan: None,
                find_navigation: None,
            },
            interaction: Box::default(),
            chrome: ChromeState {
                ribbon: ribbon::load(),
                ribbon_tab: debug_flags::var("SC_TAB").and_then(|v| v.parse().ok()).unwrap_or(1),
                ribbon_popup: None,
                ribbon_sub: None,
                ribbon_collapsed: debug_flags::is_set("SC_RIB_COLLAPSE"),
                ribbon_group_w: std::collections::HashMap::new(),
                keytips: debug_flags::is_set("SC_KEYTIPS"),
                keytip_tab: None,
                keytip_prefix: String::new(),
                held_command_keys: Vec::new(),
                alt_down: false,
                alt_chord_used: false,
                file_menu_open: false,
                file_menu_anchor: None,
                font_buf: String::new(),
                size_buf: String::new(),
                font_menu: false,
                size_menu: false,
                color_popup: None,
                color_popup_pos: None,
                palette_open: false,
                palette_q: String::new(),
                palette_idx: 0,
                dialog_modal: false,
                undo_history_popup: None,
                error_badge_open: false,
            },
            caches: Box::new(RenderCacheState {
                view_axes_cache: Default::default(),
                cf_stats: sheetcore::cf::CfStats::default(),
                cf_stats_gen: u64::MAX,
                paint_merges: Default::default(),
                normal_page_breaks: Default::default(),
                cf_inputs: Default::default(),
                outline_cache: None,
                page_geometry: None,
                cf_cache: None,
                stat_cache: None,
                diagnostics: Default::default(),
                error_marks: std::collections::HashSet::new(),
                error_marks_rev: 0,
                cycles: Vec::new(),
                dv_cache: Vec::new(),
                dv_source: None,
                dv_filtered: None,
                name_box_match_cache: std::cell::RefCell::new(None),
                page_scale_cache: std::cell::RefCell::new(None),
                invalid_cells: Default::default(),
                invalid_view: None,
                invalid_job: None,
                validation_cells: Vec::new(),
                validation_doc_gen: 0,
                validation_scope_fp: 0,
                validation_gen: 0,
                invalid_gen: u64::MAX,
                stats_job: None,
                stats_worker: None,
                img_cache: ImgCache::default(),
                image_links: Default::default(),
                ui_ctx: Some(ctx.clone()),
            }),
            probes: ProbeState {
                #[cfg(test)]
                _test_env: test_env,
                reveal_probe_selection: false,
                dump_once: true,
                dump_accum: String::new(),
                a11y_step: None,
                async_save_fired: false,
                key_seq: debug_flags::var("SC_KEYSEQ")
                .map(|v| {
                    v.split(',')
                        .map(|x| x.trim().to_string())
                        .filter(|x| !x.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
                key_frames: 0,
                type_seq: debug_flags::var("SC_TYPE")
                .map(|v| {
                    v.split(';')
                        .filter_map(|part| {
                            let (n, t) = part.split_once(':')?;
                            Some((n.trim().parse::<u32>().ok()?, t.to_string()))
                        })
                        .collect()
                })
                .unwrap_or_default(),
                type_frames: 0,
                cmd_seq: debug_flags::var("SC_CMD")
                .map(|v| {
                    v.split(';')
                        .filter_map(|part| {
                            let (n, cmd) = part.split_once(':')?;
                            Some((n.trim().parse::<u32>().ok()?, cmd.trim().to_string()))
                        })
                        .collect()
                })
                .unwrap_or_default(),
                cmd_frames: 0,
                macro_ran: false,
                tabs_done: false,
                paste_done: false,
                probe_done: false,
                style_done: false,
                struct_done: false,
                macro_done: false,
                a_done: false,
                b5_done: false,
                b6_done: false,
                c2_done: false,
                b3_done: false,
                b1_done: false,
                d3_done: false,
                b4_done: false,
                probe_at: std::time::Instant::now(),
                ribbon_probe_done: false,
                frame_probe: FrameProbe::from_env(),
                pending_autofit: None,
                chart_auto: debug_flags::is_set("SC_CHART"),
                shot_path: debug_flags::var("SC_SHOT").map(PathBuf::from),
                shot_frames: 0,
                shot_sent: false,
            },
            dialogs: Box::new(DialogsState {
                field_pick: None,
                format: FormatDialogState {
                    fmt_dlg: false,
                    rich_edit_mode: false,
                    fmt_merge_pending: None,
                    fmt_state: FmtState::default(),
                    fmt_orig: FmtState::default(),
                    fmt_mixed: FmtMixed::default(),
                    fmt_touched: FmtTouched::default(),
                    fmt_tab: 0,
                    fmt_num_cat: 0,
                    fmt_num_dec: 2,
                    fmt_num_sep: false,
                    fmt_num_neg: 0,
                    fmt_num_sym: sheetcore::currency::CURRENCY_CNY_IDX,
                    fmt_num_cur_mode: sheetcore::currency::CurrencyDisplayMode::Symbol,
                    fmt_num_sym_search: String::new(),
                    fmt_num_zero: 0,
                    fmt_num_pct_style: 0,
                    fmt_num_sci_eng: false,
                    fmt_num_date_group: 0,
                    fmt_num_special_group: sheetcore::number_format_catalog::SPECIAL_UNIT_GROUP_IDX,
                    fmt_num_custom_search: String::new(),
                    fmt_font_search: String::new(),
                    fmt_lines: [Default::default(); 8],
                    fmt_line_edits: [false; 8],
                    fmt_border_style: 1,
                    fmt_border_color: [0, 0, 0],
                },
                page_setup: PageSetupDialogState {
                    page_setup_open: false,
                    page_setup_draft: sheetcore::page::PageSetup::default(),
                    page_setup_sheet: 0,
                    page_setup_printers: Vec::new(),
                    page_setup_printer: String::new(),
                    print_copies: 1,
                    print_range: 0,
                    print_from: 1,
                    print_to: 1,
                    print_preview: debug_flags::var_eq("SC_PREVIEW_OPEN", "1"),
                    preview_page: 0,
                    preview_zoom: 1.0,
                    hf_dlg: false,
                    pagination_cache: None,
                    ui: Box::default(),
                    #[cfg(test)]
                    pagination_recompute_count: 0,
                },
                note: NoteDialogState {
                    note_edit: None,
                    note_edit_sheet: 0,
                    note_focus_requested: false,
                    note_edit_anchor: None,
                    note_editor_ui: comments_panel::NoteEditorUiState::default(),
                    note_reply_buf: String::new(),
                },
                data: Box::new(DataDialogsState {
                    filter_popup: None,
                    filter_expanded_years: std::collections::HashSet::new(),
                    filter_expanded_months: std::collections::HashSet::new(),
                    data_dlg: None,
                    sort_warn_dlg: None,
                    split_confirm: Default::default(),
                    dedup_dlg: None,
                    adv_filter_dlg: None,
                    adv_filter_job: None,
                    st_dlg: None,
                    ff_dlg: None,
                    cs_dlg: None,
                    fc_dlg: None,
                    wps_data_dialog: None,
                    batch_image_tools: None,
                    image_viewer: None,
                    wb_slimmer_dlg: None,
                    cascade_dv_wizard: None,
                    csv_dlg: None,
                    csv_export_dlg: None,
                    dv_edit: None,
                    dv_edit_meta: DvEditMeta::default(),
                    dv_quick: false,
                }),
                what_if: WhatIfDialogsState {
                    goal_dlg: false,
                    solver: None,
                    goal_target: String::new(),
                    goal_goal: String::new(),
                    goal_input: String::new(),
                    goal_msg: String::new(),
                    goal_preview: None,
                    scen_dlg: false,
                    scen_name: String::new(),
                    scen_comment: String::new(),
                    scen_range: String::new(),
                    scen_result: String::new(),
                    scen_msg: String::new(),
                    scen_sel: None,
                    dtable_dlg: false,
                    dtable_row: String::new(),
                    dtable_col: String::new(),
                    dtable_msg: String::new(),
                },
                formula: FormulaDialogsState {
                    fn_wizard: None,
                    eval_formula_dlg: None,
                    name_mgr: false,
                    name_new: String::new(),
                    name_refers: String::new(),
                    name_edit_idx: None,
                    name_edit_origin: None,
                    name_scope_local: false,
                    name_err: String::new(),
                    watch_open: false,
                    error_dlg: false,
                    error_list: Vec::new(),
                    ec_options: false,
                    link_dlg: None,
                    link_err: String::new(),
                    xlink_dlg: false,
                    outline_set_dlg: false,
                },
                cell_sheet: CellSheetDialogsState {
                    paste_special: false,
                    ps_kind: 0,
                    ps_transpose: false,
                    ps_op: 0,
                    ps_skip_blanks: false,
                    cf_mgr: false,
                    cf_quick: false,
                    cf_v1: "100".into(),
                    cf_v2: "0".into(),
                    cf_rule_dlg: None,
                    spark_dlg: None,
                    rich_dlg: None,
                    hyper_dlg: None,
                    hyper_confirm_dlg: None,
                    symbol_dlg: false,
                    rename_sheet: None,
                    sheet_move_dlg: None,
                    size_dlg: None,
                    zoom_dlg: None,
                    unhide_open: false,
                    sheet_list_open: debug_flags::var_eq("SC_SHEET_LIST", "1"),
                    sheet_list_query: debug_flags::var("SC_SHEET_LIST_Q").unwrap_or_default(),
                    views_open: false,
                    view_new: None,
                    goto_dlg: None,
                    fill_series_dlg: None,
                    shift_cells_dlg: None,
                },
                review: ReviewDialogsState {
                    rev_open: false,
                    rev_msg: String::new(),
                    rev_filter_who: String::new(),
                    rev_filter_kw: String::new(),
                    rev_filter: Default::default(),
                    audit_blame_popup: None,
                    audit_archive_msg: None,
                    zh_preview_dlg: false,
                    zh_preview: Vec::new(),
                    zh_preview_all_sheets: false,
                    zh_preview_sheet: None,
                    zh_preview_variant: init_zh_variant,
                    proof_dlg: false,
                    proof_list: Vec::new(),
                    proof_scope: None,
                    proof_revision: 0,
                    proof_rules: sheetcore::proof::ProofRules::default(),
                    proof_only_sel: false,
                    a11y_open: false,
                    a11y_list: Vec::new(),
                    a11y_scan_stamp: None,
                },
                security: SecurityDialogsState {
                    protect_dlg: None,
                    pw_prompt: None,
                    modify_password_prompt: None,
                    resign_dialog: None,
                    native_edit_dialog: None,
                    enc_dlg: None,
                    file_sharing_dlg: None,
                    file_passwords: Default::default(),
                },
                collab_chart_app: CollabChartAppDialogsState {
                    members_open: false,
                    members_join_error: None,
                    join_addr: String::new(),
                    join_password: String::new(),
                    chart_edit: None,
                    chart_src: String::new(),
                    chart_reload_src: false,
                    chart_mgr: false,
                    tb_dlg: None,
                    shape_studio_tab: 0,
                    shape_studio_pending_undo: None,
                    pic_crop_dlg: None,
                    macro_win: None,
                    macro_run_dlg: None,
                    macro_result_dlg: None,
                    about_open: false,
                    help_open: false,
                    profile_open: false,
                    profile_draft: String::new(),
                    profile_msg: String::new(),
                    options_dlg_open: false,
                    options_dlg_tab: 0,
                    name_onboarding: None,
                    delete_sheet_confirm: None,
                    embed_prompt: None,
                },
            }),
        });
        if canvas_only {
            app.workspace.show_start=false;
            app.workspace.has_open_workbook=true;
            app.workspace.detached_canvas=true;
            return app;
        }
        app.app.autosave = app.app.prefs.autosave;
        theme::set_current_theme(theme::AppTheme::from_u8(app.app.prefs.theme));
        theme::set_current_accent(theme::AppAccent::from_u8(app.app.prefs.accent));
        if !debug_flags::has_any_sc() && !cfg!(test) {
            app.app.recovery_scan.start_startup_scan(ctx);
        }
        // 总是先检查并消费一次性的更新重启会话文件（避免带有 initial 参数时永不删除，下次正常启动误弹旧标签）
        let restored_any = if !debug_flags::has_any_sc() && !cfg!(test) {
            app.restore_restart_session()
        } else {
            false
        };
        if let Some(p) = initial {
            if restored_any {
                app.open_in_new_tab(p);
            } else {
                app.workspace.has_open_workbook = true;
                app.workspace.show_start = false;
                app.open_path(p);
            }
        }
        if let Some(dlg) = debug_flags::var("SC_OPEN_DLG") {
            match dlg.trim() {
                "account" => {
                    app.dialogs.collab_chart_app.profile_draft = app.app.my_name.clone();
                    app.dialogs.collab_chart_app.profile_open = true;
                }
                "about" => {
                    app.dialogs.collab_chart_app.about_open = true;
                }
                "format" => {
                    app.workspace.has_open_workbook = true;
                    app.workspace.show_start = false;
                    app.open_format_dialog();
                }
                "format_border" => {
                    app.workspace.has_open_workbook = true;
                    app.workspace.show_start = false;
                    app.open_format_dialog();
                    app.dialogs.format.fmt_tab = 3;
                }
                "find" => {
                    app.workspace.has_open_workbook = true;
                    app.workspace.show_start = false;
                    app.find.open = true;
                    app.find.tab = 1;
                }
                "palette" => {
                    app.workspace.has_open_workbook = true;
                    app.workspace.show_start = false;
                    app.chrome.palette_open = true;
                }
                "members" => {
                    app.dialogs.collab_chart_app.members_open = true;
                }
                "close_confirm" => {
                    app.workspace.has_open_workbook = true;
                    app.workspace.show_start = false;
                    app.workspace.resume_exit_after_close_choice = true;
                    app.workspace.tab_close_confirm = Some(app.doc_uid);
                }
                "print" => {
                    app.workspace.has_open_workbook = true;
                    app.workspace.show_start = false;
                    app.dialogs.page_setup.print_preview = true;
                }
                "filemenu" => {
                    app.workspace.has_open_workbook = true;
                    app.workspace.show_start = false;
                    app.chrome.file_menu_open = true;
                }
                "ai" => {
                    app.workspace.has_open_workbook = true;
                    app.workspace.show_start = false;
                    app.ai.open = true;
                }
                "comments" => {
                    app.workspace.has_open_workbook = true;
                    app.workspace.show_start = false;
                    app.open_non_ai_sidebar(app_state::RightSidebarSlot::Comments);
                }
                "recovery_demo" => {
                    app.workspace.has_open_workbook = true;
                    app.workspace.show_start = false;
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    app.app.recovery_orphans = vec![
                        recovery::RecoveryEntry {
                            token: "rec-0-101".into(),
                            title: "2026年Q4财务预算汇总表.xlsx".into(),
                            original_path: Some(r"D:\财务共享\2026预算\2026年Q4财务预算汇总表.xlsx".into()),
                            saved_unix_secs: now.saturating_sub(180),
                            pid: 0,
                            doc_uid: 101,
                            backup_draft_id: None,
                            ext: "xlsx".into(),
                        },
                        recovery::RecoveryEntry {
                            token: "rec-0-102".into(),
                            title: "未命名工作簿 2".into(),
                            original_path: None,
                            saved_unix_secs: now.saturating_sub(2400),
                            pid: 0,
                            doc_uid: 102,
                            backup_draft_id: None,
                            ext: "xlsx".into(),
                        },
                    ];
                    app.open_non_ai_sidebar(app_state::RightSidebarSlot::Recovery);
                    app.set_notice(NoticeBanner {
                        level: NoticeLevel::Warn,
                        title: "检测到 2 份未正常保存的自动恢复草稿".into(),
                        detail: "程序上次异常退出前已在独立恢复区保存副本，点击查看可恢复或清理。".into(),
                        actions: vec![("查看恢复文件".into(), NoticeAction::OpenRecovery)],
                        tag: Some("recovery"),
                        target_doc_uid: None,
                    });
                }
                "files" => {
                    app.workspace.has_open_workbook = true;
                    app.workspace.show_start = false;
                    app.open_non_ai_sidebar(app_state::RightSidebarSlot::Files);
                }
                "pivot_wizard" => {
                    app.workspace.has_open_workbook = true;
                    app.workspace.show_start = false;
                    app.seed_pivot_demo_data();
                    app.open_pivot_create_wizard(None);
                }
                "pivot_demo" => {
                    app.workspace.has_open_workbook = true;
                    app.workspace.show_start = false;
                    app.seed_pivot_demo_workbook();
                }
                _ => {}
            }
        }
        app
    }

    /// 决定无参/带参冷启动后的首页与工作簿状态：
    /// - 已有恢复会话、命令行传入文件或调试开关打开工作簿视图时保持工作簿态；
    /// - `--host` / 打印预览无文件启动时进入空白工作簿；
    /// - 其余普通冷启动直接进入首页，不新建空白「未命名」文件。
    fn apply_cold_start_mode(
        &mut self,
        initial: Option<&std::path::Path>,
        auto_host: bool,
        auto_join: bool,
    ) {
        if self.workspace.has_open_workbook {
            return;
        }
        if self.dialogs.page_setup.print_preview || auto_host {
            self.workspace.has_open_workbook = true;
            self.workspace.show_start = false;
        } else if initial.is_none() && !auto_join {
            self.workspace.show_start = true;
            self.workspace.has_open_workbook = false;
        } else {
            self.workspace.show_start = initial.is_none();
            self.workspace.has_open_workbook = initial.is_some();
        }
    }

    fn open(&mut self) { doc_io::open::open(self); }
    fn new_document(&mut self) { doc_io::open::new_document(self); }
    pub(crate) fn drop_pointer_pos(&self, ctx: &egui::Context) -> Option<egui::Pos2> { doc_io::open::drop_pointer_pos(ctx) }
    pub(crate) fn drop_shift_held(&self, ctx: &egui::Context) -> bool { doc_io::open::drop_shift_held(ctx) }
    fn open_dropped_workbooks(&mut self, ctx: &egui::Context) {
        if self.dialogs.picking_dialog_range() {
            // Never queue a source-sheet image drop for replay on the destination.
            if ctx.input_mut(|i| !std::mem::take(&mut i.raw.dropped_files).is_empty()) {
                self.set_status_warn(i18n::pick("请先完成区域拾取，再拖入文件", "Finish picking a range before dropping files."));
            }
            return;
        }
        doc_io::open::open_dropped_workbooks(self, ctx);
    }
    fn open_dialog(&mut self) { doc_io::open::open_dialog(self); }
    pub(crate) fn open_multiple_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>) { doc_io::open::open_multiple_paths(self, paths); }
    pub(crate) fn focus_existing_tab_by_path(&mut self, path: &std::path::Path) -> bool { doc_io::open::focus_existing_tab_by_path(self, path) }
    fn open_any(&mut self, path: PathBuf) { doc_io::open::open_any(self, path); }
    fn open_path(&mut self, path: PathBuf) { doc_io::open::open_path(self, path); }
    fn open_path_plain(&mut self, path: PathBuf) { doc_io::open::open_path_plain(self, path); }
    fn open_path_with_password_inner(&mut self, path: PathBuf, pw: String, reprompt_on_err: bool) { doc_io::open::open_path_with_password_inner(self, path, pw, reprompt_on_err); }

    /// 手动全量重算：复制一份到后台算，界面不冻结。
    /// 显式 F9/“开始计算”必须绕过 calcMode=manual；算完仍保留手动模式标记。
    fn recalc_all_async(&mut self) {
        recalc_sched::recalc_all_async(self);
    }

    /// “计算工作表”：只把当前表及其下游拉进重算范围。
    fn recalc_sheet_async(&mut self, sheet: usize) {
        recalc_sched::recalc_sheet_async(self, sheet);
    }

    fn recalc_async(&mut self, sheet: Option<usize>) {
        recalc_sched::recalc_async(self, sheet);
    }

    fn is_biff8_compat_inplace_open(wb: &Workbook, diag: &sheetcore::xlsx::LoadDiag) -> bool { doc_io::open::is_biff8_compat_inplace_open(wb, diag) }
    fn is_compat_inplace_load(wb: &Workbook, diag: &sheetcore::xlsx::LoadDiag) -> bool { doc_io::open::is_compat_inplace_load(wb, diag) }
    fn should_open_load_diag(wb: &Workbook, diag: &sheetcore::xlsx::LoadDiag) -> bool { doc_io::open::should_open_load_diag(wb, diag) }
    fn build_load_incomplete_notice(wb: &Workbook, diag: &sheetcore::xlsx::LoadDiag, doc_uid: u64) -> Option<NoticeBanner> { doc_io::open::build_load_incomplete_notice(wb, diag, doc_uid) }
    fn load_diag_ui(&mut self, ctx: &egui::Context) { doc_io::dialogs::load_diag_ui(self, ctx); }
    fn password_prompt_ui(&mut self, ctx: &egui::Context) { doc_io::dialogs::password_prompt_ui(self, ctx); }
    fn encrypt_dialog_ui(&mut self, ctx: &egui::Context) { doc_io::dialogs::encrypt_dialog_ui(self, ctx); }
    fn poll_open(&mut self) { doc_io::open::poll_open(self); }
    fn poll_parked_open_tabs(&mut self) { doc_io::open::poll_parked_open_tabs(self); }

    /// 当前客户端是否已连上同一份共享原文件的活跃宿主（此时原文件保存统一委托宿主执行，避免多机争抢同一文件）
    fn is_delegated_collab_client(&self) -> bool {
        let Some(net) = self.net.as_ref() else { return false };
        if net.hosting || self.doc.collab.room_lost || !self.doc.collab.joined_doc {
            return false;
        }
        self.is_shared_client_source()
    }

    fn is_shared_client_source(&self) -> bool {
        self.doc.collab.shared_client_source.as_ref().is_some_and(|(uid, source)|
            *uid == self.doc_uid && self.wb.path.as_ref() == Some(source))
    }

    fn shared_source_requires_host(&self) -> bool {
        self.net.as_ref().is_none_or(|n| !n.hosting)
            && (self.tasks.autosave_after_detach == Some(false) || self.is_shared_client_source())
    }

    fn only_shared_cell_edits(&self) -> bool {
        !self.wb.dirty || self.doc.collab.shared_cell_generation == Some((self.doc_uid, self.doc_gen))
    }

    /// 当前标签页是否处于协作访客会话中（含已连入、下载快照期与断线后台重连态，
    /// 防止访客在任意阶段创建会被宿主快照覆盖的孤立对象）
    fn is_collab_guest(&self) -> bool {
        self.net.as_ref().is_some_and(|n| !n.hosting)
    }

    fn sheet_layout_revs(sh: &sheetcore::model::Sheet) -> (u64, u64, u64, u64, u64) {
        collab_session::sheet_layout_revs(sh)
    }

    fn sheet_layout_is_synced(&self, sh: &sheetcore::model::Sheet) -> bool {
        self.doc.collab.synced_layout_revs
            .get(&(self.doc_uid, sh.identity))
            .is_some_and(|&rev| rev == Self::sheet_layout_revs(sh))
    }

    fn mark_sheet_layout_synced(&mut self, si: usize, layout_was_clean_or_synced: bool) {
        if let Some(sh) = self.wb.sheets.get(si) {
            let key = (self.doc_uid, sh.identity);
            if layout_was_clean_or_synced {
                self.doc.collab.synced_layout_revs.insert(key, Self::sheet_layout_revs(sh));
            } else {
                self.doc.collab.synced_layout_revs.remove(&key);
            }
        }
    }

    fn tables_and_filter_synced(&self, sh: &sheetcore::Sheet) -> bool {
        (!sh.tables_dirty && !sh.filter_dirty) || self.doc.collab.synced_tables.get(&(self.doc_uid, sh.identity))
            .is_some_and(|(tables, filter, hidden)| {
                *tables == sh.tables && *filter == sh.filter && *hidden == sh.hidden_rows
            })
    }

    fn validations_synced(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.dv_dirty
            || self
                .doc.collab.synced_validations
                .get(&(self.doc_uid, sh.identity))
                .is_some_and(|dv| *dv == sh.dv)
    }

    fn cf_synced(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.cf_dirty
            || self
                .doc.collab.synced_cf
                .get(&(self.doc_uid, sh.identity))
                .is_some_and(|cf| *cf == sh.cf)
    }

    fn host_receipt_covers_workbook(&self) -> bool {
        collab_session::doc_host_receipt_covers_workbook(
            self.doc_uid,
            self.doc_gen,
            &self.wb,
            &self.doc.collab,
        )
    }

    #[cfg(test)]
    fn receive_host_save(&mut self, clock: u64) { doc_io::save::receive_host_save(self, clock); }
    fn receive_host_save_with_watermark(&mut self, clock: u64, watermark_seq: Option<u64>) { doc_io::save::receive_host_save_with_watermark(self, clock, watermark_seq); }
    fn format_save_error_detail(wb: &Workbook, error: String) -> String { doc_io::save::format_save_error_detail(wb, error) }
    fn save(&mut self, force_dialog: bool) {
        self.dismiss_last_paste();
        doc_io::save::save(self, force_dialog);
    }
    pub(crate) fn request_host_save(&mut self) -> bool { doc_io::save::request_host_save(self) }
    pub(crate) fn save_copy_and_join_host(&mut self, addr: String) {
        self.dismiss_last_paste();
        doc_io::save::save_copy_and_join_host(self, addr);
    }
    #[allow(dead_code)]
    pub(crate) fn save_copy_to_path_and_join_host(
        &mut self,
        copy_path: PathBuf,
        addr: String,
    ) -> Result<(), String> {
        self.dismiss_last_paste();
        doc_io::save::save_copy_to_path_and_join_host(self, copy_path, addr)
    }
    fn save_with_certificate(&mut self, force_dialog: bool, certificate: Option<document_sign_ui::SignatureChoice>) {
        self.dismiss_last_paste();
        doc_io::save::save_with_certificate(self, force_dialog, certificate);
    }
    fn save_host(&self) -> Option<(String, u64, Option<(u64, usize)>)> { doc_io::save::save_host(self) }
    fn check_save_host(path: &std::path::Path, my_session: Option<&str>) -> Option<String> { doc_io::save::check_save_host(path, my_session) }
    fn other_document_paths(&self, owner: usize) -> Vec<PathBuf> { doc_io::save::other_document_paths(self, owner) }
    pub(crate) fn confirm_export_path(path: &std::path::Path) -> anyhow::Result<Option<sheetcore::xlsx::SaveTarget>> { doc_io::save::confirm_export_path(path) }
    fn confirm_bound_export(target: sheetcore::xlsx::SaveTarget) -> Option<sheetcore::xlsx::SaveTarget> { doc_io::save::confirm_bound_export(target) }
    fn pick_save_path(wb: &Workbook, offer_text: bool) -> Result<Option<sheetcore::xlsx::SaveTarget>, String> { doc_io::save::pick_save_path(wb, offer_text) }
    fn start_document_save_to(
        wb: &mut Workbook,
        tasks: &mut DocumentTasks,
        diagnostic: Option<&sheetcore::xlsx::LoadDiag>,
        force_dialog: bool,
        other_paths: &[PathBuf],
        host: Option<(String, u64, Option<(u64, usize)>)>,
        generation: u64,
        deps: Option<std::sync::Arc<sheetcore::formula::deps::Deps>>,
        chosen: Option<sheetcore::xlsx::SaveTarget>,
        certificate: Option<document_sign_ui::SignatureChoice>,
    ) -> Result<String, String> {
        doc_io::save::start_document_save_to(wb, tasks, diagnostic, force_dialog, other_paths, host, generation, deps, chosen, certificate)
    }
    fn poll_save(&mut self) {
        doc_io::save::poll_save(self);
        if self.doc.collab.leave_when_saved && self.tasks.saving.is_none() {
            self.leave_session();
        }
    }
    fn has_pending_save(&self) -> bool { doc_io::save::has_pending_save(self) }
    fn guest_can_save_local_copy(&self) -> bool { doc_io::save::guest_can_save_local_copy(self) }
    pub(crate) fn tick_autosave(&mut self, ctx: Option<&egui::Context>) { doc_io::save::tick_autosave(self, ctx); }
    fn closing_document(&self, uid: u64) -> bool { doc_io::save::closing_document(self, uid) }
    fn commit_edit_before_close(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        // A later pass may cancel a close requested earlier in this frame.
        doc_io::save::resume_window_rooms(self);
        // 帧首和帧末都检查关窗。网格可能已经取走首字符，同帧重排时也不能再提交这次草稿。
        let key = egui::Id::new(("window_close_waiting_for_text", ctx.viewport_id()));
        let first_pass = ctx.cumulative_pass_nr()
            .saturating_sub(ctx.output(|o| o.num_completed_passes) as u64);
        if ctx.data(|d| d.get_temp::<u64>(key)) == Some(first_pass) {
            return;
        }
        if Self::incoming_cell_text(ctx) {
            ctx.data_mut(|d| d.insert_temp(key, first_pass));
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            return;
        }
        doc_io::save::commit_edit_before_close(self, ctx);
    }
    fn pause_close(&mut self, uid: u64, error: Option<String>) { doc_io::save::pause_close(self, uid, error); }
    fn tab_close_confirm_dialog(&mut self, ctx: &egui::Context) { doc_io::dialogs::tab_close_confirm_dialog(self, ctx); }

    /// 打开本地备份中心弹窗并异步刷新异常退出草稿（自动退场旧异常恢复侧栏避免重复窗口，不阻塞 UI 线程）。
    pub(crate) fn open_backup_center(&mut self, tab: Option<backup_center::types::BackupCenterTab>) {
        if self.is_non_ai_sidebar_open(app_state::RightSidebarSlot::Recovery) {
            self.close_non_ai_sidebar(
                app_state::RightSidebarSlot::Recovery,
                app_state::CloseReason::Preempted,
            );
        }
        self.app.recovery_scan.request_async_refresh(None);
        self.app.backup_center.open_window(
            tab,
            self.workspace.has_open_workbook,
            self.app.recovery_orphans.len(),
        );
    }

    /// 立即为当前工作簿创建一条手动本地增量快照。
    pub(crate) fn trigger_manual_backup_now(&mut self, note: String) {
        if !self.workspace.has_open_workbook {
            let msg = "当前没有已打开的工作簿，无法创建手动备份".to_string();
            self.app.backup_center.set_feedback(msg.clone(), true);
            self.status = msg;
            return;
        }
        if self.tasks.has_io() {
            let msg = "当前文档正在读写中，请稍后再手动备份".to_string();
            self.app.backup_center.set_feedback(msg.clone(), true);
            self.status = msg;
            return;
        }
        if self.wb.lacks_local_open_password() {
            let msg = "原协作工作簿设有打开密码，本机不持有原密码，无法创建未加密的本地备份；请先使用「另存为」为副本设置打开密码".to_string();
            self.app.backup_center.set_feedback(msg.clone(), true);
            self.status = msg;
            return;
        }
        let ime_active = self.editor.idle_ime_composing
            || self.editing.as_ref().is_some_and(|ed| ed.ime_composing)
            || self.caches.ui_ctx.as_ref().is_some_and(|ctx| {
                ctx.input(|i| {
                    crate::edit_input::correction_before_press(i)
                        || i.events.iter().any(crate::edit_input::process_composition)
                })
            });
        if ime_active {
            if self.editing.is_some() {
                self.restore_editor_focus_after_popup();
            }
            let msg = i18n::pick(
                "请先完成当前输入法输入后再手动备份",
                "Finish IME composition before creating a manual backup",
            )
            .to_string();
            self.app.backup_center.set_feedback(msg.clone(), true);
            self.status = msg;
            return;
        }
        if self.has_shape_text_draft()
            || self.workbook_draft_window(Some(self.doc_uid)).is_some()
        {
            let msg = i18n::pick(
                "请先确认或取消正在编辑的形状文字或独立窗口中的单元格，再手动备份",
                "Finish the shape text or the cell in the separate window before creating a manual backup",
            )
            .to_string();
            self.app.backup_center.set_feedback(msg.clone(), true);
            self.status = msg;
            return;
        }
        if self.editor.dv_alert.is_some() {
            let msg = i18n::pick(
                "请先处理当前单元格的数据验证提示后再手动备份",
                "Resolve the cell validation prompt before creating a manual backup",
            )
            .to_string();
            self.app.backup_center.set_feedback(msg.clone(), true);
            self.status = msg;
            return;
        }
        let owner = self.doc_uid;
        if self.editing.is_some() && (!self.finish_pending_edit() || self.doc_uid != owner) {
            let msg = i18n::pick(
                "请先完成或取消当前单元格编辑后再手动备份",
                "Finish or cancel the active cell edit before creating a manual backup",
            )
            .to_string();
            self.app.backup_center.set_feedback(msg.clone(), true);
            self.status = msg;
            return;
        }
        let title = self.tab_title(self.workspace.active_tab);
        self.app.backup_center.note_edit_revision(self.doc_uid, self.doc_gen);
        if self.app.backup_center.trigger_manual_backup(
            None,
            self.doc_uid,
            title,
            &self.wb,
            note,
            &self.app.prefs,
        ) {
            self.status = "正在创建本地增量备份快照…".into();
        } else {
            let msg = "无法初始化本地备份目录，请检查应用数据目录权限".to_string();
            self.app.backup_center.set_feedback(msg.clone(), true);
            self.status = msg;
        }
    }

    /// 文档保存成功后自动衔接未命名备份谱系并按策略记录保存后快照。
    pub(crate) fn on_backup_doc_saved(
        &mut self,
        doc_uid: u64,
        old_path: Option<PathBuf>,
        new_path: PathBuf,
    ) {
        let (is_autosave, local_source, saved_fp, skip_unencrypted_host_pw) =
            if self.doc_uid == doc_uid {
                let is_auto = self.tasks.take_last_save_was_autosave();
                let skip = self.wb.lacks_local_open_password();
                let local =
                    sheetcore::backup::vault::local_package_source_for_path(&self.wb, &new_path);
                let fp = (!self.wb.dirty && self.wb.path.as_deref() == Some(new_path.as_path()))
                    .then(|| sheetcore::backup::vault::workbook_fingerprint(&self.wb));
                (is_auto, local, fp, skip)
            } else if let Some(TabSlot::Parked(doc)) = self
                .workspace
                .tabs
                .iter_mut()
                .find(|t| matches!(t, TabSlot::Parked(d) if d.core.doc_uid == doc_uid))
            {
                let is_auto = doc.core.tasks.take_last_save_was_autosave();
                let skip = doc.core.wb.lacks_local_open_password();
                let local = sheetcore::backup::vault::local_package_source_for_path(
                    &doc.core.wb,
                    &new_path,
                );
                let fp = (!doc.core.wb.dirty
                    && doc.core.wb.path.as_deref() == Some(new_path.as_path()))
                .then(|| sheetcore::backup::vault::workbook_fingerprint(&doc.core.wb));
                (is_auto, local, fp, skip)
            } else {
                (false, None, None, false)
            };
        if skip_unencrypted_host_pw {
            if let Some(src) = local_source {
                crate::recalc_sched::dispose_large_value(src);
            }
            return;
        }
        self.app.backup_center.on_doc_saved_with_options(
            None,
            doc_uid,
            old_path,
            new_path,
            &self.app.prefs,
            is_autosave,
            local_source,
            saved_fp,
        );
    }

    /// 每帧定时增量备份调度与后台备份结果轮询。
    pub(crate) fn tick_backup_center(&mut self, ctx: &egui::Context) {
        let shared_original =
            |doc_uid: u64, wb_path: Option<&PathBuf>, net: Option<&net::Net>, collab: &doc_session::DocCollabState| {
                crate::collab_session::is_doc_delegated_collab_client(doc_uid, wb_path, net, collab)
                    || (wb_path.is_none() && net.is_some_and(|n| !n.hosting && n.is_live())
                        && !collab.room_lost
                        && collab.joined_doc)
            };
        let typing_active = self.editing.is_some()
            || self
                .app
                .last_typing_input
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(1500));
        let user_busy = typing_active
            || self
                .app
                .last_typing_input
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(3))
            || self
                .tasks
                .last_edit
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(3))
            || self.doc.calc.bg_recalc_rx.is_some()
            || self.pivot_ui.bg_rx.is_some()
            || ctx.input(|i| i.pointer.any_down())
            || self.interaction.col_drag.is_some()
            || self.interaction.row_drag.is_some()
            || self.interaction.fill_drag.is_some()
            || self.interaction.chart_drag.is_some()
            || self.interaction.pic_drag.is_some();

        if self.app.prefs.backup_enabled && self.workspace.has_open_workbook {
            let mut candidates = Vec::with_capacity(self.workspace.tabs.len().max(1));
            if !self.wb.lacks_local_open_password()
                && !shared_original(
                    self.doc_uid,
                    self.wb.path.as_ref(),
                    self.net.as_ref(),
                    &self.doc.collab,
                )
            {
                let active_title = self.tab_title(self.workspace.active_tab);
                self.app.backup_center.note_edit_revision(self.doc_uid, self.doc_gen);
                candidates.push(backup_center::TimedBackupCandidate {
                    doc_uid: self.doc_uid,
                    title: active_title,
                    wb: &self.wb,
                    opening_or_saving: self.tasks.has_io(),
                });
            }
            for tab in &self.workspace.tabs {
                if let TabSlot::Parked(doc) = tab
                    && !doc.core.wb.lacks_local_open_password()
                    && !shared_original(
                        doc.core.doc_uid,
                        doc.core.wb.path.as_ref(),
                        doc.core.net.as_ref(),
                        &doc.state.collab,
                    )
                {
                    self.app.backup_center.note_edit_revision(doc.core.doc_uid, doc.core.doc_gen);
                    candidates.push(backup_center::TimedBackupCandidate {
                        doc_uid: doc.core.doc_uid,
                        title: doc.title.clone(),
                        wb: &doc.core.wb,
                        opening_or_saving: doc.core.tasks.has_io(),
                    });
                }
            }
            self.app.backup_center.tick_timed_backups(
                ctx,
                &self.app.prefs,
                self.workspace.has_open_workbook,
                typing_active,
                user_busy,
                &candidates,
            );
        }

        let active_doc_id = self
            .workspace
            .has_open_workbook
            .then(|| self.app.backup_center.doc_key_and_id(self.doc_uid, self.wb.path.as_deref()).1);
        let active_path = self.wb.path.clone();
        let effects = self.app.backup_center.poll_worker(
            Some(ctx),
            active_doc_id,
            active_path,
            &self.app.prefs,
        );
        if !effects.is_empty() {
            self.apply_backup_host_effects(ctx, effects);
        }
    }

    fn backup_restore_version(&self) -> backup_center::RestoreVersion {
        backup_center::RestoreVersion {
            doc_uid: self.doc_uid,
            wb_epoch: self.workspace.wb_epoch,
            doc_gen: self.doc_gen,
        }
    }

    fn backup_restore_collaborating(&self) -> bool {
        self.net.is_some()
            || self.doc.collab.room_lost
            || self.shared_source_requires_host()
            || self.doc.collab.awaiting_initial_discovery
            || self.doc.collab.pending_host_start.is_some()
            || self.doc.collab.ready_host_start.is_some()
    }

    fn backup_restore_busy(&self) -> bool {
        self.tasks.has_io() || self.tasks.busy || self.tasks.has_unfinished_edit()
            || self.pivot_ui.bg_rx.is_some()
    }

    // 暂存完成和结果回到前台时各复核一次。此处不能提交或取消恢复期间新输入的草稿。
    fn accepts_backup_restore(
        &self,
        version: backup_center::RestoreVersion,
        path: Option<&std::path::Path>,
    ) -> bool {
        self.workspace.has_open_workbook
            && version == self.backup_restore_version()
            && self.wb.path.as_deref() == path
            && self.editing.is_none()
            && self.editor.dv_alert.is_none()
            && !self.has_shape_text_draft()
            && self.workbook_draft_window(Some(self.doc_uid)).is_none()
            && !self.backup_restore_busy()
            && !self.backup_restore_collaborating()
            && self.wb.document_signature_source.is_none()
            && !self.wb.lacks_local_open_password()
            && !self.wb.file_sharing.as_ref().is_some_and(|f| f.requires_password())
    }

    /// 渲染本地备份中心模态窗口并派发用户动作。
    pub(crate) fn draw_backup_center(&mut self, ctx: &egui::Context) {
        if !self.app.backup_center.open {
            return;
        }
        let title = if self.workspace.has_open_workbook {
            self.tab_title(self.workspace.active_tab)
        } else {
            String::new()
        };
        let active = backup_center::ActiveDocContext {
            has_active_doc: self.workspace.has_open_workbook,
            version: self.backup_restore_version(),
            title,
            path: self.wb.path.clone(),
            is_collab: self.backup_restore_collaborating(),
            is_busy: self.backup_restore_busy(),
            is_signed: self.wb.document_signature_source.is_some(),
            requires_modify_password: self
                .wb
                .file_sharing
                .as_ref()
                .is_some_and(|f| f.requires_password()),
            is_encrypted: self.wb.password_protected()
                || self.wb.encryption.is_some()
                || self.wb.source_encryption.is_some(),
            lacks_local_open_password: self.wb.lacks_local_open_password(),
            crash_orphans: &self.app.recovery_orphans,
            prefs: &self.app.prefs,
        };
        let effects = self.app.backup_center.show_window(ctx, &active);
        if !effects.is_empty() {
            self.apply_backup_host_effects(ctx, effects);
        }
        if self.app.backup_center.open {
            self.chrome.dialog_modal = true;
        }
    }

    /// 底部状态栏本地备份状态徽章（点击直达本地备份中心对应标签页）。
    pub(crate) fn draw_backup_status_pill(&mut self, ui: &mut egui::Ui) {
        let pal = theme::palette();
        let en = i18n::is_en();
        let orphan_cnt = self.app.recovery_orphans.len();
        let busy = self.app.backup_center.is_busy();
        let backed_up = self.app.backup_center.last_backup_hhmm(self.doc_uid, self.wb.path.as_deref());
        let (label, fg, bg, target_tab, tip) = if orphan_cnt > 0 {
            let lbl = if en {
                format!("Recover {orphan_cnt}")
            } else {
                format!("待恢复 {orphan_cnt} 份")
            };
            let tip = i18n::pick(
                "检测到异常退出恢复草稿 · 点击打开本地备份中心「异常恢复」",
                "Crash recovery drafts available · Click to open Backup Center",
            )
            .to_string();
            (
                lbl,
                pal.warn_fg,
                pal.warn_bg,
                backup_center::types::BackupCenterTab::CrashRecovery,
                tip,
            )
        } else if busy {
            let lbl = i18n::pick("正在备份…", "Backing up…").to_string();
            let tip = i18n::pick(
                "后台正在写入本地增量备份快照 · 点击打开本地备份中心",
                "Capturing local incremental snapshot · Click to open Backup Center",
            )
            .to_string();
            (
                lbl,
                pal.accent,
                pal.accent_tint,
                backup_center::types::BackupCenterTab::CurrentDoc,
                tip,
            )
        } else if let Some(hhmm) = backed_up {
            let lbl = if en {
                format!("Backed up {hhmm}")
            } else {
                format!("已备份 {hhmm}")
            };
            let tip = i18n::pick(
                "本地增量备份已就绪 · 点击打开本地备份中心",
                "Local incremental backup ready · Click to open Backup Center",
            )
            .to_string();
            (
                lbl,
                pal.text_weak,
                pal.hover,
                backup_center::types::BackupCenterTab::CurrentDoc,
                tip,
            )
        } else {
            let lbl = i18n::pick("备份中心", "Backup").to_string();
            let tip = i18n::pick(
                "打开本地备份中心（历史快照、异常恢复与备份策略）",
                "Open Local Backup Center (snapshots, crash recovery & settings)",
            )
            .to_string();
            (
                lbl,
                pal.text_weak,
                Color32::TRANSPARENT,
                backup_center::types::BackupCenterTab::CurrentDoc,
                tip,
            )
        };

        ui.add_space(4.0);
        // 窄屏下将静态「备份中心」折叠为图标以释放状态栏宽度；待恢复/备份中/时间戳态始终展示完整文字
        let idle_compact = orphan_cnt == 0
            && !busy
            && backed_up.is_none()
            && ui.ctx().screen_rect().width() < 1180.0;
        let font = FontId::proportional(11.0);
        let galley = (!idle_compact).then(|| {
            ui.painter()
                .layout_no_wrap(label.clone(), font, Color32::PLACEHOLDER)
        });
        let pill_w = if let Some(g) = galley.as_ref() {
            (g.size().x + 28.0).max(66.0)
        } else {
            22.0
        };
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(pill_w, 19.0), Sense::click());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let fill = if resp.hovered() {
            if bg == Color32::TRANSPARENT {
                pal.hover
            } else {
                ui_kit::lerp_color(bg, pal.accent_tint, 0.35)
            }
        } else {
            bg
        };
        if fill != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, 9.5, fill);
        }
        let icon_cx = if galley.is_some() {
            rect.left() + 10.5
        } else {
            rect.center().x
        };
        ui_icons::draw_mono(
            ui.painter(),
            Rect::from_center_size(egui::pos2(icon_cx, rect.center().y), Vec2::splat(11.5)),
            ui_icons::Icon::Revision,
            fg,
        );
        if let Some(galley) = galley {
            let text_pos = Align2::LEFT_CENTER
                .anchor_size(egui::pos2(rect.left() + 20.0, rect.center().y), galley.size())
                .min;
            ui.painter()
                .galley_with_override_text_color(text_pos, galley, fg);
        }
        ui_kit::a11y_name(&resp, &label, true, Some(self.app.backup_center.open));
        ui_kit::focus_ring(ui, &resp, rect, 9.5);
        if resp.on_hover_text(tip).clicked() {
            self.open_backup_center(Some(target_tab));
        }
    }

    /// 执行本地备份中心发回的宿主级副作用（保持备份中心模块对 `SheetApp` 零耦合）。
    fn apply_backup_host_effects(
        &mut self,
        ctx: &egui::Context,
        effects: Vec<backup_center::BackupHostEffect>,
    ) {
        use backup_center::BackupHostEffect;
        for effect in effects {
            match effect {
                BackupHostEffect::StatusMessage(msg) => {
                    self.status = msg;
                }
                BackupHostEffect::SavePrefs(new_settings) => {
                    backup_center::apply_settings_to_prefs(&mut self.app.prefs, &new_settings);
                    self.app.prefs.save();
                    self.app.backup_center.set_feedback("备份设置已保存", false);
                    ctx.request_repaint();
                }
                BackupHostEffect::OpenNewTab {
                    title,
                    status_msg,
                    restored_from,
                    snap_id: _,
                    book,
                } => {
                    if let Some((version, path)) = restored_from {
                        if !self.accepts_backup_restore(version, Some(&path)) {
                            self.status = backup_center::restore_changed().into();
                            recalc_sched::dispose_large_value(book);
                            continue;
                        }
                        self.app.backup_center.close_window();
                    }
                    let banner = NoticeBanner {
                        level: NoticeLevel::Info,
                        title: format!("已在新标签打开历史备份副本「{title}」"),
                        detail: "当前为脱离原路径的独立副本，查看或编辑后可点击「另存为」保存到正式路径。".into(),
                        actions: vec![("另存为".into(), NoticeAction::SaveAs)],
                        tag: Some("backup_copy"),
                        target_doc_uid: None,
                    };
                    doc_io::tabs::open_detached_workbook_in_new_tab(
                        self,
                        *book,
                        status_msg,
                        Some(banner),
                    );
                }
                BackupHostEffect::CheckRestoreWrite { version, path, approve } => {
                    if self.accepts_backup_restore(version, Some(&path)) {
                        let _ = approve.send(());
                    }
                }
                BackupHostEffect::RestoreReloadOnDisk {
                    version,
                    path,
                    pre_restore_snap_id: _,
                    password,
                } => {
                    if self.accepts_backup_restore(version, Some(&path)) {
                        self.app.backup_center.close_window();
                        let doc_uid = version.doc_uid;
                        recovery::retire(self.app.recovery_worker.as_ref(), doc_uid);
                        self.app.recovery_inflight_gen.remove(&doc_uid);
                        self.app.recovery_saved_gen.remove(&doc_uid);
                        if let Some(pw) = password {
                            self.detach_session_for_navigation();
                            self.doc.collab.room_password.clear();
                            self.doc.collab.collab_ui_cache = None;
                            self.doc.collab.collab_ui_probe_rx = None;
                            self.doc.collab.collab_ui_probe_path = None;
                            self.workspace.has_open_workbook = true;
                            self.workspace.show_start = false;
                            self.app.recent_cache = None;
                            doc_io::open::open_path_with_password_inner(self, path, pw, true);
                        } else {
                            self.open_path(path);
                        }
                        self.set_notice(NoticeBanner {
                            level: NoticeLevel::Info,
                            title: "已恢复至选定的历史快照".into(),
                            detail: "恢复前已自动在本地备份中心保存一份「恢复前保护」快照，可随时回退。".into(),
                            actions: Vec::new(),
                            tag: Some("backup_restored"),
                            target_doc_uid: None,
                        });
                    } else {
                        self.status = i18n::format_ui!(
                            "历史快照已写入「{}」。工作簿状态已变化，已保留当前编辑和恢复草稿，请核对后另存。",
                            "Snapshot written to {}. The workbook changed. Your edits and recovery draft are still available. Review your changes and use Save As.",
                            path.display(),
                        );
                    }
                    self.app.backup_center.mark_needs_refresh();
                }
                BackupHostEffect::RestoreReplaceInMemory {
                    version,
                    book,
                    pre_restore_snap_id: _,
                    hold: _protection,
                } => {
                    if self.accepts_backup_restore(version, None) {
                        self.app.backup_center.close_window();
                        let doc_uid = version.doc_uid;
                        recovery::retire(self.app.recovery_worker.as_ref(), doc_uid);
                        self.app.recovery_inflight_gen.remove(&doc_uid);
                        self.app.recovery_saved_gen.remove(&doc_uid);
                        let banner = NoticeBanner {
                            level: NoticeLevel::Info,
                            title: "已恢复至选定的历史快照".into(),
                            detail: "恢复前已自动在本地备份中心保存一份「恢复前保护」快照，可随时回退。".into(),
                            actions: Vec::new(),
                            tag: Some("backup_restored"),
                            target_doc_uid: Some(doc_uid),
                        };
                        doc_io::tabs::replace_active_workbook_with_restored(
                            self,
                            *book,
                            "已恢复至历史快照（已自动保存恢复前保护快照）".into(),
                            Some(banner),
                        );
                        self.finish_post_mutation_effects(
                            &sheetcore::tx::RecalcScope::Full,
                            false,
                            true,
                            true,
                            None,
                        );
                    } else {
                        self.status = backup_center::restore_changed().into();
                        recalc_sched::dispose_large_value(book);
                    }
                    self.app.backup_center.mark_needs_refresh();
                }
                BackupHostEffect::RecoverCrashDraft { token, password } => {
                    if self.app.recovery_open.is_some() {
                        self.app.backup_center.set_feedback("正在加载另一份恢复草稿，请稍候", true);
                        continue;
                    }
                    let Some(entry) = self
                        .app
                        .recovery_orphans
                        .iter()
                        .find(|e| e.token == token)
                        .cloned()
                    else {
                        self.app.backup_center.set_feedback("未找到对应的恢复草稿，可能已被清理", true);
                        continue;
                    };
                    match recovery::PendingRestore::start(entry, password, ctx.clone()) {
                        Ok(pending) => {
                            self.app.recovery_open = Some(pending);
                            self.app.backup_center.set_pending_crash_restore(true);
                            self.app.backup_center.close_window();
                            self.status = "正在加载异常恢复草稿…".into();
                        }
                        Err(err) => {
                            self.app.backup_center.set_feedback(
                                format!("无法启动异常恢复线程：{err}"),
                                true,
                            );
                        }
                    }
                }
                BackupHostEffect::DeleteCrashDraft { token } => {
                    if self.app.recovery_orphans.iter().any(|e| e.token == token)
                        && self.delete_orphan_drafts(Some(&token))
                    {
                        self.app.backup_center.set_feedback("已删除指定的异常退出草稿", false);
                    }
                }
                BackupHostEffect::RefreshCrashDrafts => {
                    self.app.recovery_scan.request_async_refresh(Some(ctx));
                }
                BackupHostEffect::ClearAllCrashDrafts(drafts) => {
                    if !backup_center::same_crash_drafts(&drafts, &self.app.recovery_orphans) {
                        self.app.backup_center.set_feedback("草稿列表已更新，请重新确认清空", true);
                        continue;
                    }
                    if self.delete_orphan_drafts(None) {
                        self.app.backup_center.set_feedback("已清空全部异常退出草稿", false);
                    }
                }
                BackupHostEffect::RequestManualBackup { note } => {
                    self.trigger_manual_backup_now(note);
                }
                BackupHostEffect::RequestRestoreCurrent {
                    doc_id,
                    snap_id,
                    password,
                } => {
                    if !self.workspace.has_open_workbook {
                        self.app.backup_center.set_feedback("当前没有已打开的工作簿可恢复", true);
                        continue;
                    }
                    if self.backup_restore_collaborating() {
                        self.app.backup_center.set_feedback(
                            "当前文档处于共享协作状态（或正在检测协作状态），禁止直接覆盖恢复；请改用「在新标签打开」",
                            true,
                        );
                        continue;
                    }
                    if self.wb.document_signature_source.is_some() {
                        self.app.backup_center.set_feedback(
                            "当前文档包含数字签名，禁止通过历史快照直接覆盖原文件（防止静默破坏数字签名）；请改用「在新标签打开」，核对后再另存或重新签名",
                            true,
                        );
                        continue;
                    }
                    if self
                        .wb
                        .file_sharing
                        .as_ref()
                        .is_some_and(|f| f.requires_password())
                    {
                        self.app.backup_center.set_feedback(
                            "当前文档受修改密码保护且尚未通过修改密码验证，禁止直接覆盖恢复；请先验证修改密码，或改用「在新标签打开」",
                            true,
                        );
                        continue;
                    }
                    if self.wb.lacks_local_open_password() {
                        self.app.backup_center.set_feedback(
                            "原协作工作簿设有打开密码且本机不持有原密码，禁止直接覆盖当前文档；请改用「在新标签打开」",
                            true,
                        );
                        continue;
                    }
                    if (self.wb.password_protected()
                        || self.wb.encryption.is_some()
                        || self.wb.source_encryption.is_some())
                        && self.wb.path.as_deref().is_some_and(|dest| {
                            self.app
                                .backup_center
                                .snapshot_is_known_unencrypted_same_ext(&doc_id, &snap_id, dest)
                        })
                    {
                        self.app.backup_center.set_feedback(
                            "当前文档已加密，而所选历史快照为未加密明文，禁止直接覆盖原文件（防止静默降级加密保护）；请改用「在新标签打开」，或重新设置打开密码后另存",
                            true,
                        );
                        continue;
                    }
                    if self.backup_restore_busy() {
                        self.app.backup_center.set_feedback(
                            "当前文档正在执行保存、打开或透视表刷新任务，请稍后再恢复",
                            true,
                        );
                        continue;
                    }
                    if self.app.backup_center.doc_key_and_id(self.doc_uid, self.wb.path.as_deref()).1 != doc_id {
                        self.app.backup_center.set_feedback(backup_center::restore_changed(), true);
                        continue;
                    }
                    if !self.finish_pending_edit() {
                        self.app.backup_center.set_feedback("请先完成或取消当前单元格编辑后再恢复", true);
                        continue;
                    }
                    if self.has_shape_text_draft()
                        || self.workbook_draft_window(Some(self.doc_uid)).is_some()
                    {
                        self.app.backup_center.set_feedback(
                            i18n::pick(
                                "请先确认或取消正在编辑的形状文字或独立窗口中的单元格，再恢复",
                                "Finish the shape text or the cell in the separate window before restoring",
                            ),
                            true,
                        );
                        continue;
                    }
                    let title = self.tab_title(self.workspace.active_tab);
                    let effective_pw = password
                        .or_else(|| self.wb.encryption.as_ref().map(|e| e.password.clone()));
                    let version = self.backup_restore_version();
                    self.app.backup_center.dispatch_restore_to_current(
                        Some(ctx),
                        version,
                        title,
                        &self.wb,
                        doc_id,
                        snap_id,
                        effective_pw,
                    );
                }
                BackupHostEffect::RequestExportSnapshot {
                    doc_id,
                    snap_id,
                    is_legacy_clv,
                    suggested_name,
                } => {
                    let ext = std::path::Path::new(&suggested_name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("");
                    let mut dialog = crate::native_dialog::FileDialog::new()
                        .set_file_name(&suggested_name);
                    if !ext.is_empty() {
                        let filter_name = i18n::format_ui!(
                            "原始格式副本 (*.{ext})",
                            "Original format (*.{ext})"
                        );
                        dialog = dialog.add_filter(filter_name, &[ext]);
                    }
                    if let Some(dest) = dialog.save_file() {
                        self.app.backup_center.dispatch_export_snapshot(
                            Some(ctx),
                            doc_id,
                            snap_id,
                            is_legacy_clv,
                            dest,
                        );
                    }
                }
                BackupHostEffect::RequestExportCrashDraft {
                    token,
                    suggested_name,
                } => {
                    let Some(entry) = self
                        .app
                        .recovery_orphans
                        .iter()
                        .find(|e| e.token == token)
                        .cloned()
                    else {
                        self.app.backup_center.set_feedback("未找到对应的异常恢复草稿", true);
                        continue;
                    };
                    let ext = std::path::Path::new(&suggested_name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("");
                    let mut dialog = crate::native_dialog::FileDialog::new()
                        .set_file_name(&suggested_name);
                    if !ext.is_empty() {
                        let filter_name = i18n::format_ui!(
                            "原始格式副本 (*.{ext})",
                            "Original format (*.{ext})"
                        );
                        dialog = dialog.add_filter(filter_name, &[ext]);
                    }
                    if let Some(dest) = dialog.save_file() {
                        self.app.backup_center.dispatch_export_crash_draft(
                            Some(ctx),
                            &entry,
                            dest,
                        );
                    }
                }
                BackupHostEffect::OpenBackupFolder(root) => {
                    if let Err(err) = backup_center::open_folder_in_explorer(&root) {
                        self.app.backup_center.set_feedback(err, true);
                    }
                }
            }
        }
    }

    fn poll_bg_panic(&mut self) {
        if let Ok(mut slot) = BG_PANIC_NOTICE.lock() {
            if let Some(msg) = slot.take() {
                self.set_notice(NoticeBanner {
                    level: NoticeLevel::Error,
                    title: "后台任务异常".into(),
                    detail: msg,
                    actions: vec![("另存备份".into(), NoticeAction::SaveAs)],
                    tag: Some("bg_panic"),
                    target_doc_uid: None,
                });
            }
        }
    }

    /// 轮询已移出主线程的异步交互作业（打印、打印机枚举、单变量求解、大透视表、大剪贴板解析）。
    pub(crate) fn poll_async_ui_jobs(&mut self) {
        self.poll_firewall_job();
        self.poll_system_print();
        self.poll_clean_targets();
        // Record every terminal status, even when several jobs complete in the same frame.
        while let Some(done) = self.app.outputs.poll_next() {
            if done.clean_copy && done.uid == self.doc_uid {
                self.dialogs.review.audit_archive_msg = Some((done.ok, done.text.clone()));
            }
            let level = if done.ok { app_state::StatusLevel::Info } else { app_state::StatusLevel::Error };
            self.app.apply_explicit_status(level, &done.text, app_state::StatusSource::Output);
            self.status = done.text;
            if !done.ok && done.print_failure.is_none() {
                doc_io::save::keep_window_open_after_failure(self);
            }
            if let Some((title, detail)) = done.print_failure {
                let mut banner = NoticeBanner {
                    level: NoticeLevel::Error,
                    title,
                    detail,
                    actions: Vec::new(),
                    tag: Some("print_err"),
                    target_doc_uid: Some(done.uid),
                };
                if done.uid != self.doc_uid {
                    if let Some(owner) = self.workspace.tabs.iter_mut().find_map(|tab| match tab {
                        TabSlot::Parked(doc) if doc.core.doc_uid == done.uid => Some(doc),
                        _ => None,
                    }) {
                        owner.state.load.push_notice(banner);
                        continue;
                    }
                    // The source tab has closed. Keep the original title in a global notice.
                    banner.target_doc_uid = None;
                }
                self.doc.load.push_notice(banner);
            }
        }
        if let Some(rx) = &self.app.bg_printers_rx {
            match rx.try_recv() {
                Ok((printers, default_name)) => {
                    self.app.bg_printers_rx = None;
                    self.dialogs.page_setup.page_setup_printers = printers;
                    if self.dialogs.page_setup.page_setup_printer.is_empty() {
                        if let Some(def) = default_name {
                            self.dialogs.page_setup.page_setup_printer = def;
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.app.bg_printers_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.doc.calc.bg_goal_seek_rx {
            match rx.try_recv() {
                Ok(done) => {
                    let crate::doc_session::BgGoalSeekDone { basis, res } = done;
                    let (uid, si) = (basis.doc_uid, basis.si);
                    self.doc.calc.bg_goal_seek_rx = None;
                    let fresh = basis.matches(
                        self.doc_uid,
                        self.workspace.wb_epoch,
                        self.doc_gen,
                        self.sheet_idx,
                        self.wb.sheets.get(si).map(|s| s.identity),
                        self.dialogs.what_if.goal_parameters(),
                    );
                    if !fresh {
                        self.dialogs.what_if.goal_msg =
                            "工作簿、工作表或参数已变更，已放弃过期的单变量求解结果".into();
                        self.status = self.dialogs.what_if.goal_msg.clone();
                    } else if self.editing.is_some() {
                        self.dialogs.what_if.goal_msg =
                            "正在编辑单元格，已放弃单变量求解结果".into();
                        self.status = self.dialogs.what_if.goal_msg.clone();
                    } else if uid == self.doc_uid && si < self.wb.sheets.len() && self.editing.is_none() {
                        match res {
                            Ok(found) => {
                                small_dialogs::what_if_formula::finish_goal_result(self, basis, found, None);
                            }
                            Err(e) => {
                                self.dialogs.what_if.goal_msg = e.clone();
                                self.status = format!("单变量求解：{e}");
                            }
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.doc.calc.bg_goal_seek_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.doc.calc.bg_consolidate_rx {
            match rx.try_recv() {
                Ok(done) => {
                    self.doc.calc.bg_consolidate_rx = None;
                    let target_si = self
                        .wb
                        .sheets
                        .iter()
                        .position(|s| s.identity == done.sheet_identity);
                    let fresh = done.doc_uid == self.doc_uid
                        && done.wb_epoch == self.workspace.wb_epoch
                        && done.doc_gen == self.doc_gen
                        && target_si == Some(self.sheet_idx)
                        && self.dialogs.data.cs_dlg.as_ref().is_none_or(|d| {
                            d.sources == done.sources
                                && d.funcs == done.func
                                && d.row_labels == done.row_labels
                                && d.col_labels == done.col_labels
                                && d.ext_load.is_none()
                        });
                    if !fresh {
                        let msg = "工作簿、当前工作表或参数已变更，已放弃过期的合并计算结果".to_string();
                        self.status = msg.clone();
                        if let Some(d) = self.dialogs.data.cs_dlg.as_mut() {
                            d.msg = msg;
                        }
                    } else if self.editing.is_some() {
                        let msg = "正在编辑单元格，已放弃合并计算结果".to_string();
                        self.status = msg.clone();
                        if let Some(d) = self.dialogs.data.cs_dlg.as_mut() {
                            d.msg = msg;
                        }
                    } else {
                        match done.result {
                            Ok(plan) => match self.commit_consolidate_plan(
                                self.sheet_idx,
                                done.at,
                                done.func,
                                plan,
                            ) {
                                Ok(_) => {
                                    self.dialogs.data.cs_dlg = None;
                                }
                                Err(e) => {
                                    self.status = e.clone();
                                    if let Some(d) = self.dialogs.data.cs_dlg.as_mut() {
                                        d.msg = e;
                                    }
                                }
                            },
                            Err(e) => {
                                self.status = e.clone();
                                if let Some(d) = self.dialogs.data.cs_dlg.as_mut() {
                                    d.msg = e;
                                }
                            }
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.doc.calc.bg_consolidate_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        small_dialogs::what_if_formula::poll_bg_scenario_summary(self);
        small_dialogs::what_if_formula::poll_bg_data_table(self);
        self.poll_background_paste();
    }

    pub(crate) fn start_prune_missing_recent(&mut self, ctx: &egui::Context) {
        recent::start_manual_prune(&mut self.app.recent_manual_prune_rx, &mut self.status, ctx);
    }

    pub(crate) fn draw_notice_banner(&mut self, ctx: &egui::Context) {
        let Some(banner) = self.doc.load.notice.clone() else { return };
        // 启动页仅隐藏文档专属通知，保留全局通知（如更新待重启、崩溃恢复提示）
        if self.workspace.show_start && banner.target_doc_uid.is_some() {
            return;
        }
        // 文档恢复侧边栏或备份中心已打开时，隐藏同源顶部恢复提示横幅，避免双份重复提示
        if banner.tag == Some("recovery")
            && (self.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::Recovery)
                || self.app.backup_center.open)
        {
            return;
        }
        let queued_count = self.doc.load.notice_queue.len();
        let pal = theme::palette();
        let (bg, border, accent) = match banner.level {
            NoticeLevel::Info => (pal.info_bg, pal.info_border(), pal.info_fg),
            NoticeLevel::Warn => (pal.warn_bg, pal.warn_border(), pal.warn_fg),
            NoticeLevel::Error => (pal.err_bg, pal.err_border(), pal.err_fg),
        };
        let mut clicked_action: Option<NoticeAction> = None;
        let mut dismissed = false;

        let render_card = |ui: &mut egui::Ui,
                           clicked_action: &mut Option<NoticeAction>,
                           dismissed: &mut bool,
                           max_w: Option<f32>| {
            let mut frame = egui::Frame::NONE
                .fill(bg)
                .stroke(Stroke::new(1.0_f32, border))
                .corner_radius(8.0)
                .inner_margin(egui::Margin {
                    left: 13,
                    right: 8,
                    top: 6,
                    bottom: 6,
                });
            if max_w.is_some() {
                frame = frame.shadow(ui_kit::card_shadow(pal, 14, 4));
            }
            let card = frame.show(ui, |ui| {
                if let Some(mw) = max_w {
                    ui.set_max_width(mw);
                }
                // 先在右侧分配关闭与操作按钮，再在剩余左侧空间截断正文，避免窄窗/高缩放下操作按钮被长提示文字挤出可视区。
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if ui_kit::close_icon_button(ui, "关闭提示").clicked() {
                        *dismissed = true;
                    }
                    if queued_count > 0 {
                        let q_txt = format!("还有 {queued_count} 条");
                        let q_resp = ui.label(
                            egui::RichText::new(q_txt)
                                .size(11.0)
                                .color(pal.text_weak),
                        );
                        let titles: Vec<&str> = self
                            .doc
                            .load
                            .notice_queue
                            .iter()
                            .map(|n| n.title.as_str())
                            .collect();
                        q_resp.on_hover_text(format!("队列中还有 {} 条提示：\n{}", queued_count, titles.join("\n")));
                    }
                    for (label, act) in banner.actions.iter().rev() {
                        if ui_kit::badge_button(
                            ui,
                            egui::RichText::new(label).font(ui_kit::medium_in(ui.ctx(), 12.0)).color(accent),
                            pal.card_bg,
                            Stroke::new(1.0_f32, border),
                        ).clicked() {
                            *clicked_action = Some(act.clone());
                        }
                    }
                    ui.add_space(4.0);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(
                            egui::RichText::new(&banner.title)
                                .font(ui_kit::medium_in(ui.ctx(), 12.0))
                                .color(accent),
                        );
                        if !banner.detail.is_empty() {
                            ui.label(
                                egui::RichText::new("·")
                                    .size(12.0)
                                    .color(pal.text_muted),
                            );
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&banner.detail)
                                        .size(12.0)
                                        .color(pal.text_weak),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&banner.detail);
                        }
                    });
                });
            });
            let r = card.response.rect;
            ui.painter().rect_filled(
                Rect::from_min_max(
                    egui::pos2(r.left() + 1.0, r.top() + 5.0),
                    egui::pos2(r.left() + 4.0, r.bottom() - 5.0),
                ),
                1.5,
                accent,
            );
        };

        // 无交互按钮的普通 Info 通知采用右下/右上浮层卡片展示，避免推挤主表格产生垂直跳动。
        if banner.level == NoticeLevel::Info && banner.actions.is_empty() {
            let screen = ctx.screen_rect();
            let toast_w = (screen.width() - 32.0).clamp(240.0, 460.0);
            egui::Area::new(egui::Id::new("notice_info_toast"))
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-14.0, 108.0))
                .show(ctx, |ui| {
                    render_card(ui, &mut clicked_action, &mut dismissed, Some(toast_w));
                });
        } else {
            egui::TopBottomPanel::top("notice_banner")
                .show_separator_line(false)
                .frame(
                    egui::Frame::NONE
                        .fill(pal.page_bg)
                        .inner_margin(egui::Margin {
                            left: 8,
                            right: 8,
                            top: 4,
                            bottom: 2,
                        }),
                )
                .show(ctx, |ui| {
                    render_card(ui, &mut clicked_action, &mut dismissed, None);
                });
        }

        if dismissed {
            self.doc.load.dismiss_notice();
        }
        if let Some(act) = clicked_action {
            // Saving commits a draft and may switch to its owner. A notification
            // belongs to the document that failed, even during a reference pick.
            if matches!(
                act,
                NoticeAction::RetrySave | NoticeAction::SaveAs | NoticeAction::SaveWithoutMissingPictures
            ) && let Some(owner) = self.editor.edit_doc_uid
                && owner != banner.target_doc_uid.unwrap_or(self.doc_uid)
            {
                self.status = crate::i18n::pick(
                    "请先完成另一本工作簿中的编辑，再保存此工作簿",
                    "Finish editing the other workbook before saving this one.",
                ).into();
                return;
            }
            let switch_to_target = |app: &mut Self| -> bool {
                let Some(uid) = banner.target_doc_uid else {
                    return true;
                };
                if uid == app.doc_uid {
                    return true;
                }
                if let Some(idx) = app.find_tab_by_uid(uid) {
                    app.switch_tab(idx);
                    app.doc_uid == uid
                } else {
                    app.status = "对应工作簿标签页已关闭".into();
                    false
                }
            };
            match act {
                NoticeAction::RetrySave => {
                    self.doc.load.dismiss_notice();
                    if switch_to_target(self) {
                        self.save(false);
                    }
                }
                NoticeAction::SaveAs => {
                    if !notice_tag_preserved_across_save_as(banner.tag) {
                        self.doc.load.dismiss_notice();
                    }
                    if switch_to_target(self) {
                        self.save(true);
                    }
                }
                NoticeAction::SaveWithoutMissingPictures => {
                    if switch_to_target(self) {
                        doc_io::save::save_copy_without_missing_pictures(self);
                    }
                }
                NoticeAction::OpenLoadDiag => {
                    if switch_to_target(self) {
                        self.doc.load.show_load_diag = true;
                    }
                }
                NoticeAction::ReconnectCollab => {
                    if switch_to_target(self) {
                        self.dialogs.collab_chart_app.members_open = true;
                    }
                }
                NoticeAction::OpenRecovery => {
                    self.open_backup_center(Some(backup_center::types::BackupCenterTab::CrashRecovery));
                }
                NoticeAction::CheckUpdate => {
                    self.check_update();
                }
                NoticeAction::OpenAudit => {
                    if switch_to_target(self) {
                        self.open_audit_panel();
                    }
                }
                NoticeAction::TrustExternalLinks => {
                    if switch_to_target(self) {
                        self.trust_and_refresh_xlinks(ctx);
                    }
                }
            }
        }
    }

    // An entire window saves one document per receipt. Later edits, including
    // edits made during serialization, remain dirty and get their own receipt.
    fn advance_save_and_exit(&mut self, ctx: &egui::Context) { doc_io::save::advance_save_and_exit(self, ctx); }
    fn save_closing_document(&mut self, idx: usize, choose_path: bool) { doc_io::save::save_closing_document(self, idx, choose_path); }

    /// 提交当前编辑：写回单元格、增量重算、广播给协作者

    /// 无界面测试钩子：SC_LOCK=r,c 占住某格；SC_LOCK_TRY=r,c 反复尝试
    fn lock_probe(&mut self, ctx: &egui::Context) {
        headless_probes::lock_probe(self, ctx);
    }

    /// 无界面自检：导入 CSV + 刷新
    fn b4_probe(&mut self) {
        headless_probes::b4_probe(self);
    }

    fn run_csv_refresh_probe(&mut self) {
        headless_probes::run_csv_refresh_probe(self);
    }

    /// 无界面自检：图表改颜色/轴标题 → 写盘 → 重读
    fn d3_probe(&mut self) {
        headless_probes::d3_probe(self);
    }

    /// 无界面自检：选区转表格 + 结构化引用 + 存盘
    fn b1_probe(&mut self) {
        headless_probes::b1_probe(self);
    }

    /// 无界面自检：Ctrl+Shift+Enter 数组公式 → 存盘带 t="array"
    fn b3_probe(&mut self) {
        headless_probes::b3_probe(self);
    }

    /// 无界面自检：成员列表内容（谁在线、在哪个格）
    fn c2_probe(&mut self) {
        headless_probes::c2_probe(self);
    }

    /// 无界面自检：圈释无效 + 输入提示
    fn b6_probe(&mut self, ctx: &egui::Context) {
        headless_probes::b6_probe(self, ctx);
    }

    /// 无界面自检：条件格式管理器（描述文本 + 删规则 + 调顺序）
    fn b5_probe(&mut self) {
        headless_probes::b5_probe(self);
    }

    /// 无界面自检：A 组（剪贴板/查找替换/工作表）
    fn a_group_probe(&mut self, ctx: &egui::Context) {
        headless_probes::a_group_probe(self, ctx);
    }

    /// 无界面自检：打开宏窗口并打印读到的模块
    fn macro_probe(&mut self) {
        headless_probes::macro_probe(self);
    }

    /// 无界面自检：在顶部插两行，验证协作同步
    fn struct_probe(&mut self) {
        headless_probes::struct_probe(self);
    }

    /// 无界面自检：给 B2 加粗并广播，用来验格式同步
    fn style_probe(&mut self) {
        headless_probes::style_probe(self);
    }

    /// 无界面自检：按 XML 命令直接触发一次（截图验证功能区连线用）
    fn ribbon_probe(&mut self, ctx: &egui::Context) {
        headless_probes::ribbon_probe(self, ctx);
    }

    /// 无界面自检：编辑 → 撤销 → 重做 → 格式撤销
    fn undo_probe(&mut self) {
        headless_probes::undo_probe(self);
    }

    fn retire_struct_history(&mut self) {
        structural_ops::retire_struct_history(self);
    }

    fn reset_struct_history(&mut self) {
        structural_ops::reset_struct_history(self);
    }

    /// 把远端做过的结构改动套到当前工作簿上。
    fn sync_history(&mut self) {
        structural_ops::sync_history(self);
    }

    fn lock_now(&self) -> u64 {
        self.app.t0.elapsed().as_millis() as u64
    }

    /// 这个格子现在能不能由我编辑
    fn lock_holder(&self, row: u32, col: u32) -> Option<String> {
        self.lock_holder_on(self.sheet_idx, row, col)
    }

    fn lock_holder_on(&self, sheet: usize, row: u32, col: u32) -> Option<String> {
        // 离线时也认本地租约表：表里已有他人持有时，不能因为暂时没连网就放行
        let site = self.net.as_ref().map(|n| n.site).unwrap_or(0);
        self.doc.collab.locks
            .holder_other(sheet, row, col, site, self.lock_now())
            .map(|h| h.name.clone())
    }

    /// 开始编辑：没联网直接开；联网先申请租约，批准后才开
    /// 工作表受保护时阻止一切改内容的操作
    /// 只读查询：当前选区是否因后台构图或工作表保护而被禁止编辑（供菜单/功能区灰态判定，不改 status）
    pub(crate) fn is_edit_blocked(&self) -> bool {
        if self.doc.calc.deps_pending || self.net.as_ref().is_some_and(net::Net::pending_structure) {
            return true;
        }
        let sh = self.wb.sheet(self.sheet_idx);
        if sh.protection.is_none() {
            return false;
        }
        let sel_idx = self.selection_index();
        let cache_key = selection_index::EditBlockedCacheKey {
            sel_key: sel_idx.key(),
            doc_uid: self.doc_uid,
            wb_epoch: self.workspace.wb_epoch,
            doc_gen: self.doc_gen,
            style_rev: sh.display_style_revision(),
            styles_len: self.wb.styles.len(),
            row_styles_len: sh.row_styles.len(),
            col_styles_len: sh.col_styles.len(),
            prot_ranges_len: sh.protected_ranges.len(),
            prot_ranges_ptr: if sh.protected_ranges.is_empty() {
                0
            } else {
                sh.protected_ranges.as_ptr() as usize
            },
            range_grants_len: self.doc.analysis.range_grants.len(),
            range_grants_ptr: if self.doc.analysis.range_grants.is_empty() {
                0
            } else {
                self.doc.analysis.range_grants.as_ptr() as usize
            },
            has_net: self.net.is_some(),
            room_lost: self.doc.collab.room_lost,
        };
        if let Some((prev_key, val)) = self.caches.cf_inputs.selection_preds.borrow().edit_blocked
            && prev_key == cache_key
        {
            return val;
        }
        let blocked = self.rects_have_locked(sel_idx.all_sorted_raw());
        self.caches.cf_inputs.selection_preds.borrow_mut().edit_blocked = Some((cache_key, blocked));
        blocked
    }

    /// The sheet on screen is not yet the one being joined or opened, so nothing may be written to it.
    fn waiting_for_shared_snapshot(&mut self) -> bool {
        // A member who reloads to join keeps working in the open book until the new one arrives.
        if self.tasks.awaiting_open_workbook() && !self.tasks.joining_at(document_tasks::JoinStep::Loading) {
            self.status = crate::i18n::pick(
                "正在打开工作簿，完成后即可编辑", "Opening the workbook. Edit it when it is open.",
            ).into();
            return true;
        }
        if self.is_collab_guest() && !self.doc.collab.joined_doc && !self.doc.collab.room_lost {
            self.status = "正在接收共享工作簿，完成同步后即可编辑".into();
            return true;
        }
        false
    }

    /// 仅检查与单元格锁定无关的文档级编辑门禁（快照同步、待确认结构操作、后台构图），
    /// 供目标格不同于当前选区的命令（如自动求和）放行只读源选区并交由目标写入路径校验锁定态。
    pub(crate) fn edit_blocked_non_lock(&mut self) -> bool {
        if self.waiting_for_shared_snapshot() {
            return true;
        }
        if self.net.as_ref().is_some_and(|n| n.sheet_position_pending(self.sheet_idx)) {
            self.status = "正在等待宿主确认插删操作".into();
            return true;
        }
        if self.doc.calc.deps_pending {
            self.status = "大型工作簿正在后台构建依赖图，请稍候再编辑".into();
            return true;
        }
        false
    }

    fn edit_blocked(&mut self) -> bool {
        if self.edit_blocked_non_lock() {
            return true;
        }
        if self.wb.sheet(self.sheet_idx).protection.is_some() {
            let rects = self.sel_rects();
            if self.rects_have_locked(&rects) {
                self.status =
                    "工作表受保护：选中区域含锁定单元格，只能在未锁定区域编辑".into();
                return true;
            }
        }
        false
    }

    /// 受保护表上某格是否锁定（没有样式的格子按 Excel 默认视为锁定；落入免密或已解锁的「允许编辑区域」则放行）
    fn cell_locked_on(&self, sheet: usize, r: u32, c: u32) -> bool {
        let sh = self.wb.sheet(sheet);
        if sh.protected_ranges.iter().any(|pr|pr.contains(r,c) && self.range_edit_allowed(sh.identity,pr)) {
            return false;
        }
        let sid = sh.style_of(r, c);
        self.wb.styles.get(sid).locked
    }

    fn range_edit_allowed(&self, identity:u64, pr:&sheetcore::protection::ProtectedRange) -> bool {
        !pr.has_password()
            || self.doc.analysis.range_grants.iter().any(|(doc, sheet, grant)| {
                *doc == self.doc_uid && *sheet == identity && grant == pr
            })
    }

    pub(crate) fn range_edit_allowed_for_site(
        &self,
        site: u32,
        identity: u64,
        pr: &sheetcore::protection::ProtectedRange,
    ) -> bool {
        if !pr.has_password() {
            return true;
        }
        if (self.net.is_none() && site == 0) || self.net.as_ref().is_some_and(|n| n.site == site) {
            return self.range_edit_allowed(identity, pr);
        }
        self.doc
            .collab
            .peer_range_grants
            .get(&(site, identity))
            .is_some_and(|grants| grants.iter().any(|g| g == pr))
    }

    pub(crate) fn cell_locked_for_site(&self, site: u32, sheet: usize, r: u32, c: u32) -> bool {
        let sh = self.wb.sheet(sheet);
        if sh
            .protected_ranges
            .iter()
            .any(|pr| pr.contains(r, c) && self.range_edit_allowed_for_site(site, sh.identity, pr))
        {
            return false;
        }
        let sid = sh.style_of(r, c);
        self.wb.styles.get(sid).locked
    }

    /// 请求解锁受密码保护的允许编辑区域：单机或主持人直接本地校验授信；
    /// Gen 6 协作访客经主持人远端校验并登记每成员授权，确保后续跨网单元格编辑也被宿主放行。
    pub(crate) fn request_protected_range_unlock(
        &mut self,
        sheet: usize,
        title: &str,
        password: &str,
    ) -> Result<bool, String> {
        let pr = self
            .wb
            .verify_protected_range_unlock(sheet, title, password)
            .map_err(|e| e.to_owned())?;
        let label = pr.title.clone();
        if self.is_collab_guest() {
            if !sheetcore::sync::valid_range_title(title) {
                return Err("区域标识过长，请先为该区域设置唯一短名称".into());
            }
            let Some(net) = self.net.as_ref() else {
                return Err("协作连接尚未就绪".into());
            };
            if self.doc.collab.room_lost || !net.is_live() || !self.doc.collab.joined_doc {
                let msg = "协作连接尚未就绪或已中断，暂无法向主持人申请解锁区域".to_string();
                self.set_status_warn(msg.clone());
                return Err(msg);
            }
            if !net.supports_peer_eq_meta() {
                let msg = "当前协作房间存在旧版客户端，暂不支持协作解锁受密码保护区域，请升级后再试".to_string();
                self.set_status_warn(msg.clone());
                return Err(msg);
            }
            if !net.request_range_unlock(sheet, title.to_owned(), password.to_owned()) {
                let msg = "发送区域解锁请求失败，请检查协作连接".to_string();
                self.set_status_warn(msg.clone());
                return Err(msg);
            }
            self.status = format!("已向主持人申请解锁区域「{label}」…");
            return Ok(false);
        }
        if let Some(identity) = self.wb.sheets.get(sheet).map(|sh| sh.identity) {
            let exists = self
                .doc
                .analysis
                .range_grants
                .iter()
                .any(|(d, sid, g)| *d == self.doc_uid && *sid == identity && g == &pr);
            if !exists {
                self.doc
                    .analysis
                    .range_grants
                    .push((self.doc_uid, identity, pr));
            }
        }
        self.status = format!("已允许编辑区域「{label}」");
        Ok(true)
    }

    fn local_has_any_locked(&self, sh: &sheetcore::Sheet, rect: (u32, u32, u32, u32)) -> bool {
        column_clip::rect_has_any_locked_with_ranges(&self.wb, sh, rect, |pr| {
            self.range_edit_allowed(sh.identity, pr)
        })
    }

    fn local_has_any_unlocked(&self, sh: &sheetcore::Sheet, rect: (u32, u32, u32, u32)) -> bool {
        column_clip::rect_has_any_unlocked_with_ranges(&self.wb, sh, rect, |pr| {
            self.range_edit_allowed(sh.identity, pr)
        })
    }

    /// 受保护表的选择权限（指定工作表）：Excel 的「选定锁定单元格 / 选定未锁定单元格」被关掉时点不进去。
    pub(crate) fn sel_blocked_on(&self, sheet: usize, r: u32, c: u32) -> bool {
        let Some(sh) = self.wb.sheets.get(sheet) else {
            return true;
        };
        let Some(p) = sh.protection.as_ref() else {
            return false;
        };
        if !p.sheet {
            return false;
        }
        if self.cell_locked_on(sheet, r, c) {
            !p.perms.select_locked
        } else {
            !p.perms.select_unlocked
        }
    }

    /// 受保护表的选择权限：Excel 的「选定锁定单元格 / 选定未锁定单元格」被关掉时点不进去。
    pub(crate) fn sel_blocked_at(&self, r: u32, c: u32) -> bool {
        self.sel_blocked_on(self.sheet_idx, r, c)
    }

    /// 整块选区门禁（指定工作表）：名称框、鼠标拖选、Shift+点击、Shift+方向键与跨表跳转都走这里；
    /// 走稀疏样式分层索引精确判定任意大小选区（消除 200k 逐格循环与超大选区误判）。
    pub(crate) fn rect_sel_blocked_on(
        &self,
        sheet: usize,
        a: (u32, u32),
        b: (u32, u32),
    ) -> bool {
        let Some(sh) = self.wb.sheets.get(sheet) else {
            return true;
        };
        let Some(p) = sh.protection.as_ref() else {
            return false;
        };
        if !p.sheet || (p.perms.select_locked && p.perms.select_unlocked) {
            return false;
        }
        if !p.perms.select_locked && !p.perms.select_unlocked {
            return true;
        }
        let rect = (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1));
        if !p.perms.select_locked {
            self.local_has_any_locked(sh, rect)
        } else {
            self.local_has_any_unlocked(sh, rect)
        }
    }

    /// 整块选区门禁：名称框、鼠标拖选、Shift+点击、Shift+方向键都走这里；
    /// 走稀疏样式分层索引精确判定任意大小选区（消除 200k 逐格循环与超大选区误判）。
    pub(crate) fn rect_sel_blocked(&self, a: (u32, u32), b: (u32, u32)) -> bool {
        self.rect_sel_blocked_on(self.sheet_idx, a, b)
    }

    /// 批注/线程写操作统一预检：同时校验 `ProtOp::EditObjects` 与目标格锁定/协作写权限。
    pub(crate) fn preflight_comment_write_on(
        &mut self,
        sheet: usize,
        keys: &[(u32, u32)],
        what: &str,
    ) -> bool {
        self.write_preflight_on_op(
            sheet,
            &[],
            what,
            Some(sheetcore::protection::ProtOp::EditObjects),
        ) && self.write_preflight_on(sheet, keys, what)
    }

    /// 按当前工作表选择权限过滤矩形集合，剔除禁止选择的锁定/未锁定单元格（支持超大区域 O(sparse) 分解）。
    pub(crate) fn filter_selectable_rects(
        &self,
        rects: Vec<(u32, u32, u32, u32)>,
    ) -> (Vec<(u32, u32, u32, u32)>, bool) {
        self.filter_selectable_rects_on(self.sheet_idx, rects)
    }

    /// 按指定工作表选择权限过滤矩形集合，剔除禁止选择的锁定/未锁定单元格（支持超大区域 O(sparse) 分解）。
    /// 第二个返回值为真：区域过于零散，允许选择的单元格没有全部列出，调用方必须告诉用户。
    pub(crate) fn filter_selectable_rects_on(
        &self,
        sheet: usize,
        rects: Vec<(u32, u32, u32, u32)>,
    ) -> (Vec<(u32, u32, u32, u32)>, bool) {
        const MAX_FILTERED_RECTS: usize = 2_000;
        let Some(sh) = self.wb.sheets.get(sheet) else {
            return (Vec::new(), false);
        };
        let Some(p) = sh.protection.as_ref().filter(|p| p.sheet) else {
            return (rects, false);
        };
        if p.perms.select_locked && p.perms.select_unlocked {
            return (rects, false);
        }
        if !p.perms.select_locked && !p.perms.select_unlocked {
            return (Vec::new(), false);
        }
        let want_unlocked = !p.perms.select_locked && p.perms.select_unlocked;
        let mut out: Vec<(u32, u32, u32, u32)> = Vec::new();
        let mut partial = false;
        for (ra, ca, rb, cb) in rects {
            if out.len() >= MAX_FILTERED_RECTS {
                partial = true;
                break;
            }
            let rect = (ra.min(rb), ca.min(cb), ra.max(rb), ca.max(cb));
            let (r1, c1, r2, c2) = rect;
            if !self.rect_sel_blocked_on(sheet, (r1, c1), (r2, c2)) {
                out.push(rect);
                continue;
            }
            if want_unlocked {
                if !self.local_has_any_unlocked(sh, rect) {
                    continue;
                }
            } else if !self.local_has_any_locked(sh, rect) {
                continue;
            }
            let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
            if area <= 65_536 {
                let mut local: Vec<(u32, u32, u32, u32)> = Vec::new();
                for r in r1..=r2 {
                    let mut c = c1;
                    while c <= c2 {
                        if self.sel_blocked_on(sheet, r, c) {
                            c += 1;
                            continue;
                        }
                        let start = c;
                        while c < c2 && !self.sel_blocked_on(sheet, r, c + 1) {
                            c += 1;
                        }
                        local.push((r, start, r, c));
                        c += 1;
                    }
                }
                local.sort_unstable_by_key(|&(a, b, _, d)| (b, d, a));
                for seg in local {
                    if let Some(last) = out.last_mut()
                        && last.1 == seg.1
                        && last.3 == seg.3
                        && last.2.checked_add(1) == Some(seg.0)
                    {
                        last.2 = seg.2;
                    } else {
                        if out.len() >= MAX_FILTERED_RECTS {
                            partial = true;
                            break;
                        }
                        out.push(seg);
                    }
                }
                continue;
            }
            // Large mixed rect (> 65,536 cells): compute exact unlocked sub-rectangles in O(sparse),
            // strictly bounded to avoid O(N^2) fragmentation and ALWAYS validated fail-closed.
            const MAX_WORK_RECTS: usize = 1_024;
            const MAX_EXPLICIT_RUNS: usize = 4_096;
            let mut unlocked: Vec<(u32, u32, u32, u32)> = Vec::new();
            let mut truncated = false;
            sh.col_styles.visit_range_segments(c1, c2, |lo, hi, opt| {
                if !self.wb.styles.get(opt.unwrap_or(0)).locked {
                    if unlocked.len() >= MAX_WORK_RECTS {
                        truncated = true;
                    } else {
                        unlocked.push((r1, lo, r2, hi));
                    }
                }
            });
            for sp in sh.row_styles.spans_in_range(r1, r2) {
                if unlocked.len() >= MAX_WORK_RECTS {
                    truncated = true;
                    break;
                }
                let rr = (sp.start.max(r1), c1, sp.end.min(r2), c2);
                if rr.0 > rr.2 {
                    continue;
                }
                if !unlocked.is_empty() {
                    unlocked = sheetcore::cf::subtract_rect(&unlocked, rr);
                }
                if !self.wb.styles.get(sp.style_id).locked {
                    if unlocked.len() >= MAX_WORK_RECTS {
                        truncated = true;
                        break;
                    }
                    unlocked.push(rr);
                }
            }
            let base_had_unlocked = !unlocked.is_empty();
            let mut explicit_budget = 0usize;
            if !truncated {
                sh.styles.visit_rect_style_runs(rect, |col, r_lo, r_hi, sid| {
                    explicit_budget += 1;
                    if explicit_budget > MAX_EXPLICIT_RUNS || unlocked.len() >= MAX_WORK_RECTS {
                        truncated = true;
                        return std::ops::ControlFlow::Break(());
                    }
                    let er = (r_lo, col, r_hi, col);
                    if base_had_unlocked && !unlocked.is_empty() {
                        unlocked = sheetcore::cf::subtract_rect(&unlocked, er);
                        if unlocked.len() >= MAX_WORK_RECTS {
                            truncated = true;
                            return std::ops::ControlFlow::Break(());
                        }
                    }
                    if !self.wb.styles.get(sid).locked {
                        unlocked.push(er);
                    }
                    std::ops::ControlFlow::Continue(())
                });
            }
            if !truncated {
                for pr in &sh.protected_ranges {
                    if !self.range_edit_allowed(sh.identity, pr) {
                        continue;
                    }
                    for &(pr1, pc1, pr2, pc2) in &pr.sqref {
                        if unlocked.len() >= MAX_WORK_RECTS {
                            truncated = true;
                            break;
                        }
                        let a = pr1.min(pr2).max(r1);
                        let b = pc1.min(pc2).max(c1);
                        let d = pr1.max(pr2).min(r2);
                        let e = pc1.max(pc2).min(c2);
                        if a <= d && b <= e {
                            let clipped = (a, b, d, e);
                            if !unlocked.is_empty() {
                                unlocked = sheetcore::cf::subtract_rect(&unlocked, clipped);
                            }
                            if unlocked.len() >= MAX_WORK_RECTS {
                                truncated = true;
                                break;
                            }
                            unlocked.push(clipped);
                        }
                    }
                    if truncated {
                        break;
                    }
                }
            }
            let mut pieces = if want_unlocked {
                unlocked
            } else {
                let mut locked = vec![rect];
                for u in unlocked {
                    locked = sheetcore::cf::subtract_rect(&locked, u);
                    if locked.is_empty() || locked.len() >= MAX_WORK_RECTS {
                        break;
                    }
                }
                locked
            };
            pieces.sort_unstable_by_key(|&(a, b, d, e)| (a, b, d, e));
            partial |= truncated;
            for piece in pieces {
                if out.len() >= MAX_FILTERED_RECTS {
                    partial = true;
                    break;
                }
                // Fail-closed invariant: never emit any rectangle containing a blocked cell,
                // even if sparse decomposition hit `MAX_WORK_RECTS` / `MAX_EXPLICIT_RUNS`.
                if self.rect_sel_blocked_on(sheet, (piece.0, piece.1), (piece.2, piece.3)) {
                    partial = true;
                    continue;
                }
                out.push(piece);
            }
        }
        (out, partial)
    }

    pub(crate) fn block_selection(&mut self) {
        self.status = "工作表受保护：不允许选择该区域的单元格（审阅 → 撤销保护后可改）".into();
    }

    /// 选区里是否含锁定单元格；走稀疏样式分层索引精确判定，消除 200k 逐格扫描与大区域误报。
    fn rects_have_locked(&self, rects: &[(u32, u32, u32, u32)]) -> bool {
        let sh = self.wb.sheet(self.sheet_idx);
        column_clip::rects_have_any_locked_with_ranges(&self.wb, sh, rects, |pr| {
            self.range_edit_allowed(sh.identity, pr)
        })
    }

    /// 受保护表是否允许这项操作（未受保护一律允许）
    fn prot_can(&self, op: sheetcore::protection::ProtOp) -> bool {
        match self.wb.sheet(self.sheet_idx).protection.as_ref() {
            Some(p) => p.can(op),
            None => true,
        }
    }

    /// 需要整表权限的操作（插入/删除行列、排序、筛选）：没授权就拒绝并说明原因
    fn prot_denied(&mut self, op: sheetcore::protection::ProtOp, what: &str) -> bool {
        if self.net.as_ref().is_some_and(net::Net::pending_structure) {
            self.status = "正在等待宿主确认插删操作".into();
            return true;
        }
        if self.wb.sheet(self.sheet_idx).protection.is_none() || self.prot_can(op) {
            return false;
        }
        self.status =
            format!("工作表受保护：没有「{what}」权限（审阅 → 撤销保护后可改）");
        true
    }

    /// 统一写入门禁：所有直接改模型的入口先过这里。
    /// - 后台依赖未就绪、工作表受保护 → 拒绝；
    /// - 目标区域里**任何一格**被别人锁定 → 整批拒绝，不做部分写入。
    fn write_preflight(&mut self, keys: &[(u32, u32)], what: &str) -> bool {
        self.write_preflight_on(self.sheet_idx, keys, what)
    }

    /// 指定工作表的统一门禁（跨表剪切等场景不能只看当前表）
    fn write_preflight_on(&mut self, sheet: usize, keys: &[(u32, u32)], what: &str) -> bool {
        self.write_preflight_on_op(sheet, keys, what, None)
    }

    /// 带权限类别的写入前检查：`Some(op)` 表示这次操作由该权限放行，
    /// 不再逐格要求未锁定（Excel 的「排序」「插入行」等权限就是这样生效的）。
    fn write_preflight_op(
        &mut self,
        keys: &[(u32, u32)],
        what: &str,
        op: sheetcore::protection::ProtOp,
    ) -> bool {
        self.write_preflight_on_op(self.sheet_idx, keys, what, Some(op))
    }

    fn write_preflight_on_op(
        &mut self,
        sheet: usize,
        keys: &[(u32, u32)],
        what: &str,
        op: Option<sheetcore::protection::ProtOp>,
    ) -> bool {
        if self.waiting_for_shared_snapshot() {
            return false;
        }
        if self.net.as_ref().is_some_and(|n| n.sheet_position_pending(sheet)) {
            self.status = "正在等待宿主确认插删操作".into();
            return false;
        }
        if self.doc.calc.deps_pending {
            self.status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
            return false;
        }
        if let Some(p) = self.wb.sheet(sheet).protection.as_ref()
            && (p.sheet
                || matches!(
                    op,
                    Some(
                        sheetcore::protection::ProtOp::EditObjects
                            | sheetcore::protection::ProtOp::EditScenarios
                    )
                ))
        {
            let allowed = match op {
                Some(op) => p.can(op),
                None => !keys.iter().any(|(r, c)| self.cell_locked_on(sheet, *r, *c)),
            };
            if !allowed {
                let name = self.wb.sheet(sheet).name.clone();
                self.status = match op {
                    Some(_) => format!("工作表「{name}」受保护：没有{what}的权限"),
                    None => format!("工作表「{name}」受保护：目标区域含锁定单元格，不能{what}"),
                };
                return false;
            }
        }
        if let Some(net) = self.net.as_ref() {
            if let Some((_, holder, r, c)) = net.host_lock_conflict_cells(sheet, keys) {
                self.status = format!("{holder} 正在编辑 {}，不能{what}", cell_name(r, c));
                return false;
            }
        }
        if self.doc.collab.locks.is_empty() { return true; }
        for (r, c) in keys {
            if let Some(holder) = self.lock_holder_on(sheet, *r, *c) {
                self.status = format!("{holder} 正在编辑 {}，不能{what}", cell_name(*r, *c));
                return false;
            }
        }
        true
    }

    pub(crate) fn open_protect_sheet_dialog(&mut self) {
        let lock_wb = self.wb.protection.as_ref().is_some_and(|p| p.lock_structure);
        let sh=self.wb.sheet(self.sheet_idx);
        self.dialogs.security.protect_dlg = Some(ProtectDlg {
            scope:(self.doc_uid,sh.identity),
            ranges:sh.protected_ranges.clone(),
            unprotect: sh.protection.is_some(),
            lock_wb_structure: lock_wb,
            ..Default::default()
        });
    }

    fn merge_rect_at(&self, r: u32, c: u32) -> Option<(u32, u32, u32, u32)> {
        self.merge_at_fast(r, c)
    }

    fn merge_anchor_at(&self, r: u32, c: u32) -> (u32, u32) {
        self.merge_rect_at(r, c).map_or((r, c), |(r1, c1, _, _)| (r1, c1))
    }

    /// 格式化单元格用于编辑栏和 F2 格内编辑：日期显示为 YYYY/M/D、百分比显示为 15%、撇号文本带前导 `'`。
    fn format_cell_edit_text(&self, r: u32, c: u32) -> String {
        let sh = self.wb.sheet(self.sheet_idx);
        match sh.get(r, c) {
            Some(cell) => {
                if let Some(f) = cell.formula.as_deref() {
                    sheetcore::xlinks::display_formula(&self.wb, f)
                } else {
                    let sid = sh.style_of(r, c);
                    let st = self.wb.styles.get(sid);
                    let quoted = self.wb.styles.quote_of(sid);
                    sheetcore::input_parse::format_cell_for_edit(
                        self.wb.date_system,
                        &cell.value,
                        &st.format,
                        quoted,
                    )
                }
            }
            None => String::new(),
        }
    }

    fn format_notice_status(banner: &NoticeBanner) -> String {
        action_feedback::banner_status_text(&banner.title, &banner.detail)
    }

    fn same_notice_content(a: &NoticeBanner, b: &NoticeBanner) -> bool {
        a.tag == b.tag && a.title == b.title && a.detail == b.detail
    }

    /// 推送顶部可关闭分级消息条（按 Error > Warn > Info 优先级排队且按 tag 去重），并同步写入 `self.status`。
    fn set_notice(&mut self, banner: NoticeBanner) {
        let next_status = Self::format_notice_status(&banner);
        if self.status != next_status {
            self.status = next_status;
        }
        self.doc.load.push_notice(banner);
    }

    /// 后台静默任务（如自动保存）推送持久化顶部消息条：
    /// 相同 `(tag, title, detail)` 已在顶部展示或排队时，不改写 `self.status`、不重复记入消息历史；
    /// 首次出现时写入 `self.status` 并记一次历史，同时同步 `status_seen` 避免触发多余浮动吐司。
    fn set_notice_quiet(&mut self, banner: NoticeBanner) {
        let already_present = self
            .doc
            .load
            .notice
            .as_ref()
            .is_some_and(|cur| Self::same_notice_content(cur, &banner))
            || self
                .doc
                .load
                .notice_queue
                .iter()
                .any(|q| Self::same_notice_content(q, &banner));
        if !already_present {
            let next_status = Self::format_notice_status(&banner);
            let level = match banner.level {
                NoticeLevel::Error => app_state::StatusLevel::Error,
                NoticeLevel::Warn => app_state::StatusLevel::Warn,
                NoticeLevel::Info => app_state::StatusLevel::Info,
            };
            if self.status != next_status {
                self.status = next_status;
            }
            self.app.status_level = level;
            self.app.status_explicit_text = Some((self.status.clone(), app_state::StatusSource::Action));
            self.app.record_status_history(level, &self.status);
            self.app.status_seen = self.status.clone();
        }
        self.doc.load.push_notice(banner);
    }

    fn clear_notice_tag(&mut self, tag: &str) {
        self.doc.load.clear_notice_tag(tag);
    }

    /// 自动筛选状态下把选区矩形拆分为仅含可见行的矩形列表，跳过被筛掉的 `hidden_rows`（手动隐藏行 `hidden_rows_user` 不受影响）。
    fn visible_rects_for_filter(&self, rects: &[(u32, u32, u32, u32)]) -> Vec<(u32, u32, u32, u32)> {
        let sh = self.wb.sheet(self.sheet_idx);
        if sh.hidden_rows.is_empty() {
            return rects.to_vec();
        }
        let mut out = Vec::with_capacity(rects.len());
        for &(r1, c1, r2, c2) in rects {
            if !sh.hidden_rows.intersects_range(r1, r2) {
                out.push((r1, c1, r2, c2));
            } else {
                for (lo, hi) in visible_row_intervals_in_range(&sh.hidden_rows, r1, r2) {
                    out.push((lo, c1, hi, c2));
                }
            }
        }
        out
    }

    /// 解析非公式用户输入并计算自动应用的样式 ID（日期/百分比/货币/千分位格式、`'` 文本前缀与 `@` 文本列保护）。
    fn parse_input_for_cell(
        &mut self,
        sheet_idx: usize,
        r: u32,
        c: u32,
        raw: &str,
    ) -> (Value, Option<(u16, sheetcore::style::CellStyle)>) {
        let (value, style) = self.plan_input_for_cell(sheet_idx, r, c, raw);
        let style = style.map(|(st, quote)| (self.wb.styles.intern_with_quote(st.clone(), quote), st));
        (value, style)
    }

    /// 编辑结束/放弃，立即交还已确认及在途申请的编辑租约（消除快速回车切格时的孤儿锁残留）
    fn release_lock(&mut self) {
        let confirmed = self.doc.collab.my_lock.take();
        let requested = self.doc.collab.requested_lock.take();
        let site = self.net.as_ref().map(|n| n.site).unwrap_or(0);
        if let Some((sheet, row, col)) = confirmed {
            if let Some(net) = self.net.as_ref() {
                net.release_lock(sheet, row, col);
            }
            self.doc.collab.locks.release(sheet, row, col, site);
        }
        if let Some((sheet, row, col)) = requested {
            if confirmed != Some((sheet, row, col)) {
                if let Some(net) = self.net.as_ref() {
                    net.release_lock(sheet, row, col);
                }
                self.doc.collab.locks.release(sheet, row, col, site);
            }
        }
        self.doc.collab.pending_edit = None;
    }

    /// 编辑中定期续期，防止长时间思考时被判定超时
    fn renew_lock_if_needed(&mut self) {
        if self.doc.collab.my_lock.is_none() {
            return;
        }
        if self.doc.collab.lock_renew.elapsed().as_secs() < 8 {
            return;
        }
        self.doc.collab.lock_renew = std::time::Instant::now();
        if let (Some(net), Some((sheet, row, col))) = (self.net.as_ref(), self.doc.collab.my_lock) {
            let name = self.app.my_name.clone();
            net.request_lock(sheet, row, col, &name);
        }
    }


    /// 记一步撤销：先 capture，改完 finish
    fn txn_begin(&self, keys: &[(u32, u32)]) -> Vec<sheetcore::undo::CellDelta> {
        sheetcore::undo::capture(self.wb.sheet(self.sheet_idx), self.sheet_idx, keys)
    }

    fn txn_end(&mut self, label: &str, before: Vec<sheetcore::undo::CellDelta>) {
        let deltas = sheetcore::undo::finish(before, self.wb.sheet(self.sheet_idx));
        self.record_deltas(label, deltas);
    }

    fn record_deltas(&mut self, label: &str, deltas: Vec<sheetcore::undo::CellDelta>) {
        self.record_deltas_and_merges(label, deltas, None);
    }

    fn record_deltas_and_merges(&mut self, label: &str, deltas: Vec<sheetcore::undo::CellDelta>, merges: Option<sheetcore::undo::MergeEdit>) {
        self.record_deltas_at(label, deltas, merges, (self.sheet_idx, self.sel.0, self.sel.1));
    }

    fn record_deltas_at(&mut self, label: &str, deltas: Vec<sheetcore::undo::CellDelta>,
        merges: Option<sheetcore::undo::MergeEdit>, focus: (usize,u32,u32)) {
        if deltas.is_empty() && merges.is_none() { return; }
        self.commit_cell_action_tx(
            sheetcore::undo::Action {
                label: label.to_string(),
                merges,
                deltas,
                focus,
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            true,
            sheetcore::tx::RecalcScope::None,
            false,
        );
    }


    fn protected_workbook(&self) -> bool {
        self.wb.password_protected()
    }

    fn apply_recalculated_workbook(wb: &mut Workbook, calculated: Workbook) {
        recalc_sched::apply_recalculated_workbook(wb, calculated);
    }

    fn set_workbook_open_password(&mut self, password: String) {
        let shared = self.net.is_some();
        if shared {
            self.leave_session();
        }
        self.wb.encryption = Some(sheetcore::crypto::EncryptionSettings::new(password));
        self.finish_post_mutation_effects(&sheetcore::tx::RecalcScope::None, false, false, false, None);
        self.tasks.autosave_paused_for_format = None;
        let was_saved = self.app.recovery_saved_gen.remove(&self.doc_uid).is_some();
        let was_inflight = self.app.recovery_inflight_gen.remove(&self.doc_uid).is_some();
        let had_recovery = was_saved || was_inflight;
        // Immediately retire any prior plaintext AutoRecover snapshot/WAL so plaintext drafts
        // never remain on disk if AutoRecover is disabled or the process exits before the next tick.
        recovery::retire(self.app.recovery_worker.as_ref(), self.doc_uid);
        if !was_inflight {
            recovery::remove_for_doc(self.doc_uid);
        }
        if had_recovery {
            let base_interval = std::time::Duration::from_secs(u64::from(
                self.app.prefs.autorecover_secs.clamp(10, 3600),
            ));
            let cells: usize = self.wb.sheets.iter().map(|s| s.len()).sum();
            let interval = if cells >= 100_000 {
                base_interval.max(std::time::Duration::from_secs(180))
            } else {
                base_interval
            };
            let rewind = interval.saturating_add(std::time::Duration::from_secs(61));
            let now = std::time::Instant::now();
            if let Some(ts) = now.checked_sub(rewind).or_else(|| now.checked_sub(interval)) {
                self.app.recovery_last_tick = ts;
            }
        }
        self.status = if shared {
            "已断开协作并设置打开密码，保存后生效"
        } else {
            "已设置打开密码，保存后生效"
        }.into();
    }

    fn clear_workbook_open_password(&mut self) {
        let password =
            self.wb.encryption.as_ref().map(|e| e.password.clone()).unwrap_or_default();
        let was_guest = self.is_collab_guest();
        let kind = sheetcore::sync::SheetMetaKind::ClearOpenPassword { password };
        if self.commit_peer_eq_meta(0, "取消打开密码", kind).unwrap_or(false) && !was_guest {
            self.status = "已取消打开密码，保存后生效".into();
        }
    }

    pub(crate) fn open_file_sharing_dialog(&mut self) {
        if !self.finish_pending_edit() {
            return;
        }
        if self.net.is_some() || self.doc.collab.room_lost {
            self.status = crate::i18n::pick(
                "协同编辑期间暂不支持修改「修改密码与只读建议」，请先退出协作后再操作",
                "Modify password & read-only recommendation cannot be changed during collaboration",
            )
            .into();
            return;
        }
        let user_name = load_display_name_from(&self.app.prefs.user_name);
        self.dialogs.security.file_sharing_dlg = Some(Box::new(
            file_sharing_ui::FileSharingDialog::new(
                self.doc_uid,
                self.wb.file_sharing.as_ref(),
                &user_name,
            ),
        ));
    }

    pub(crate) fn toggle_grid_watermark(&mut self) {
        let prev = self.app.prefs.grid_watermark;
        let next = !prev;
        let mut seeded = false;
        let si = self.sheet_idx;
        if next && !self.wb.sheet(si).page.watermark.is_active() {
            let before = self.wb.sheet(si).page.clone();
            let mut after = before.clone();
            let user_name = load_display_name_from(&self.app.prefs.user_name);
            if crate::grid::watermark_overlay::default_grid_watermark_if_empty(
                &mut after.watermark,
                &user_name,
            ) {
                match self.commit_peer_eq_meta(
                    si,
                    "启用编辑区水印",
                    sheetcore::sync::SheetMetaKind::PageSetup {
                        before: Box::new(before),
                        after: Box::new(after),
                    },
                ) {
                    Ok(changed) => seeded = changed,
                    Err(_) => {
                        if !self.wb.sheet(si).page.watermark.is_active() {
                            self.app.prefs.grid_watermark = prev;
                        }
                        return;
                    }
                }
            }
        }
        self.app.prefs.grid_watermark = next;
        self.app.prefs.save();
        self.status = crate::grid::watermark_overlay::grid_watermark_status_hint(
            next,
            seeded,
            &self.wb.sheet(self.sheet_idx).page.watermark,
        );
    }

    fn draw_file_sharing_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.dialogs.security.file_sharing_dlg.take() else {
            return;
        };
        if dlg.doc_uid != self.doc_uid {
            return;
        }
        match dlg.show(ctx) {
            file_sharing_ui::FileSharingEvent::None => {
                self.dialogs.security.file_sharing_dlg = Some(dlg);
            }
            file_sharing_ui::FileSharingEvent::Close => {}
            file_sharing_ui::FileSharingEvent::Apply {
                doc_uid,
                sharing,
                status_message,
            } => {
                if doc_uid == self.doc_uid {
                    self.apply_workbook_file_sharing(sharing, status_message);
                }
            }
        }
    }

    fn reload_revisions(&mut self) {
        self.app.revision_writer.flush();
        let state = &self.doc.audit.audit_state;
        let pending = self.doc.audit.rev.len().saturating_sub(state.rev_count_at_last_save);
        self.read_revision_log();
        self.doc.audit.audit_state.rev_count_at_last_save =
            self.doc.audit.rev.len().saturating_sub(pending);
    }

    fn read_revision_log(&mut self) {
        if self.protected_workbook() {
            return;
        }
        if let Some(path) = &self.wb.path {
            if debug_flags::is_set("SC_REV_REVERT") {
                self.doc.audit.rev = sheetcore::revision::load(path, 200);
            } else {
                // 从 %LOCALAPPDATA%\CELLAN\audit\ 读取持久化审计日志（绝不污染工作簿原目录）
                self.doc.audit.rev = sheetcore::revision::load_audit(path, 500);
            }
        }
    }

    fn add_revision(&mut self, mut entry: sheetcore::revision::Entry) {
        // Invitation-only workbooks have no local audit file. Keep the same bounded
        // in-session history without borrowing the other computer's path.
        if let Some(path) = &self.wb.path && !self.protected_workbook() {
            let legacy = !entry.remote && debug_flags::is_set("SC_REV_REVERT");
            let live = entry.live.take(); // never send process-local pointers to the file queue
            self.app.revision_writer
                .enqueue(path.to_path_buf(), entry.clone(), legacy);
            entry.live = live;
        }
        self.doc.audit.rev.push(entry);
        if self.doc.audit.rev.len() > 500 {
            let overflow = self.doc.audit.rev.len() - 500;
            self.doc.audit.rev.drain(0..overflow);
            self.doc.audit.audit_state.note_rev_dropped(overflow);
        }
    }

    fn peer_display_name(&self, site: u32) -> String {
        self.doc.collab.peers_list
            .iter()
            .find(|(s, _, _)| *s == site)
            .map(|(_, n, _)| n.clone())
            .unwrap_or_else(|| format!("用户#{site}"))
    }

    /// 远端改动也进日志（按站点+工作表合并为单条日志并采样封顶 `MAX_CELLS = 200`，消除十万格逐条分配与头部搬移）
    fn record_remote_ops(
        &mut self,
        ops: &[sheetcore::sync::Op],
        befores: Vec<Option<sheetcore::model::Cell>>,
    ) {
        self.audit_note_remote_ops(ops);
        self.audit_note_remote_steps(ops, &befores);
        if self.wb.path.is_none() && self.net.is_none() {
            return;
        }
        let mut befores_iter = befores.into_iter();
        let mut current_group: Option<(u32, usize, sheetcore::revision::Entry, usize)> = None;
        for op in ops {
            let before_opt = befores_iter.next().flatten();
            if op.sheet >= self.wb.sheets.len() {
                continue;
            }
            let need_new_group = current_group
                .as_ref()
                .is_none_or(|(s, sh, _, _)| *s != op.site || *sh != op.sheet);
            if need_new_group {
                if let Some((_, _, mut entry, total)) = current_group.take() {
                    if total > 0 {
                        if total > sheetcore::revision::MAX_CELLS {
                            entry.note = format!("共修改 {total} 个单元格");
                        }
                        self.add_revision(entry);
                    }
                }
                let who = self.peer_display_name(op.site);
                let sheet_name = self.wb.sheets[op.sheet].name.clone();
                let mut e = sheetcore::revision::Entry::new(&who, op.site, "远端编辑", &sheet_name);
                e.remote = true;
                current_group = Some((op.site, op.sheet, e, 0));
            }
            let (_, _, entry, total) = current_group.as_mut().unwrap();
            if entry.cells.len() < sheetcore::revision::MAX_CELLS {
                let b = before_opt.unwrap_or_default();
                let a = self.wb.sheets[op.sheet]
                    .get(op.row, op.col)
                    .map(|c| c.into_owned())
                    .unwrap_or_default();
                if b.value == a.value && b.formula == a.formula {
                    continue;
                }
                entry.cells.push(sheetcore::revision::Change {
                    r: op.row,
                    c: op.col,
                    before: sheetcore::revision::Snap::from_cell(&b),
                    after: sheetcore::revision::Snap::from_cell(&a),
                    before_style: None,
                    after_style: None,
                });
            }
            *total += 1;
        }
        if let Some((_, _, mut entry, total)) = current_group {
            if total > 0 {
                if total > sheetcore::revision::MAX_CELLS {
                    entry.note = format!("共修改 {total} 个单元格");
                }
                self.add_revision(entry);
            }
        }
    }

    fn record_remote_note_revision(
        &mut self,
        site: u32,
        label: &str,
        sheet_idx: usize,
        note: String,
    ) {
        if site == 0 {
            return;
        }
        self.audit_note_remote_step(site, label, sheet_idx, &note);
        if self.wb.path.is_none() && self.net.is_none() {
            return;
        }
        let Some(sheet) = self.wb.sheets.get(sheet_idx) else {
            return;
        };
        let who = self.peer_display_name(site);
        let mut e = sheetcore::revision::Entry::new(&who, site, label, &sheet.name);
        e.remote = true;
        e.note = note;
        self.add_revision(e);
    }

    /// 把一次动作写进修订日志（本地动作）
    fn record_revision(&mut self, label: &str, deltas: &[sheetcore::undo::CellDelta]) {
        self.record_revision_sample(label, deltas, deltas.len());
    }

    fn record_revision_sample(&mut self, label: &str, deltas: &[sheetcore::undo::CellDelta], total: usize) {
        self.audit_sync_undo_steps();
        self.audit_note_local_deltas(label, deltas);
        self.record_revision_sample_only(label, deltas, total);
    }

    /// CoW 大批量编辑（可能超过 200 格采样上限）提交撤销栈之后调用：
    /// 同步撤销步骤、按 CoW 整表差异全量归属审计作者，并写入 200 格 UI 修订采样。
    pub(crate) fn record_cow_batch_revision_and_audit(
        &mut self,
        label: &str,
        sheet_idx: usize,
        before: &sheetcore::Sheet,
        sample: &[sheetcore::undo::CellDelta],
        total: usize,
    ) {
        self.audit_sync_undo_steps();
        self.audit_note_local_cow_sheet_diff(label, sheet_idx, before, sample, total);
        if !sample.is_empty() {
            self.record_revision_sample_only(label, sample, total);
        }
    }

    pub(crate) fn record_revision_sample_only(
        &mut self,
        label: &str,
        deltas: &[sheetcore::undo::CellDelta],
        total: usize,
    ) {
        if self.wb.path.is_none() && self.net.is_none() {
            return;
        }
        let sheet_idx = deltas.first().map(|d| d.sheet).unwrap_or(self.sheet_idx);
        let sheet = self.wb.sheet(sheet_idx).name.clone();
        let my_site = self.net.as_ref().map(|n| n.site).unwrap_or(0);
        let mut e = sheetcore::revision::Entry::new(&self.app.my_name, my_site, label, &sheet);
        let mut only_style = true;
        for d in deltas.iter().take(sheetcore::revision::MAX_CELLS) {
            if d.before.value != d.after.value || d.before.formula != d.after.formula {
                only_style = false;
            }
            let (bs, as_) = if d.before_style != d.after_style {
                (
                    Some(self.wb.styles.get(d.before_style).clone()),
                    Some(self.wb.styles.get(d.after_style).clone()),
                )
            } else {
                (None, None)
            };
            e.cells.push(sheetcore::revision::Change {
                r: d.row,
                c: d.col,
                before: sheetcore::revision::Snap::from_cell(&d.before),
                after: sheetcore::revision::Snap::from_cell(&d.after),
                before_style: bs,
                after_style: as_,
            });
        }
        if only_style && total > 0 {
            e.note = "格式变更".into();
        }
        if total > sheetcore::revision::MAX_CELLS {
            e.note = format!("共 {total} 格，只记前 {} 格", sheetcore::revision::MAX_CELLS);
        }
        // Only the producing document knows the exact positions, contents and count.
        e.total = Some(total);
        if total == deltas.len() && total == e.cells.len()
            && deltas.iter().all(|d| d.dynamic.is_none_or(|(before, after)| !before && !after))
        {
            e.bind_local(self.doc_uid, &self.wb, deltas.iter().map(|d| (d.sheet,d.row,d.col)), total);
            e.keep_exact(deltas.iter().map(|d| (d.before.clone(), d.after.clone())));
        }
        let key = e.local_key(self.doc_uid);
        self.add_revision(e);
        let top = self.undo.top_undo_id();
        self.doc.audit.audit_state.link_last_revision(top, self.doc.audit.rev.len(), key);
    }

    fn ensure_deps_ready_or_bg(&mut self) {
        recalc_sched::ensure_deps_ready_or_bg(self);
    }

    pub(crate) fn set_deps(&mut self, new_deps: std::sync::Arc<sheetcore::formula::deps::Deps>) {
        recalc_sched::set_deps(self, new_deps);
    }

    pub(crate) fn fresh_deps_for_worker(
        &mut self,
    ) -> Option<std::sync::Arc<sheetcore::formula::deps::Deps>> {
        recalc_sched::fresh_deps_for_worker(self)
    }

    fn request_silent_bg_recalc(&mut self) {
        recalc_sched::request_silent_bg_recalc(self);
    }

    fn update_dependency(&mut self, key: sheetcore::formula::deps::CellKey) {
        recalc_sched::update_dependency(self, key);
    }

    fn flush_pending_dep_updates(&mut self) -> bool {
        recalc_sched::flush_pending_dep_updates(self)
    }

    fn cancel_silent_recalc(&mut self) {
        recalc_sched::cancel_silent_recalc(self);
    }

    fn poll_silent_recalc(&mut self) {
        recalc_sched::poll_silent_recalc(self);
    }

    /// Formulas done / total of the running full background recalculation, if known.
    fn silent_recalc_progress(&self) -> Option<(usize, usize)> {
        recalc_sched::silent_recalc_progress(&self.doc.calc)
    }

    fn spawn_silent_recalc_worker(&mut self, wake: Option<egui::Context>) {
        recalc_sched::spawn_silent_recalc_worker(self, wake);
    }

    fn start_silent_recalc(&mut self, ctx: &egui::Context) {
        recalc_sched::start_silent_recalc(self, ctx);
    }

    fn fast_recalc_cells(&mut self, keys: &[(usize, u32, u32)]) {
        recalc_sched::fast_recalc_cells(self, keys);
    }

    pub(crate) fn fast_recalc_cells_with_deadline(
        &mut self,
        keys: &[(usize, u32, u32)],
        deadline: std::time::Instant,
        seeds_already_evaluated: bool,
        deps_already_updated: bool,
    ) {
        recalc_sched::fast_recalc_cells_with_deadline(
            self,
            keys,
            deadline,
            seeds_already_evaluated,
            deps_already_updated,
        );
    }

    fn broadcast_cells(&mut self, keys: &[(usize, u32, u32)]) {
        let _ = self.enqueue_collab_cell_ops(keys);
    }

    fn should_queue_rejoin_outbox(&self) -> bool {
        self.doc.collab.room_lost
            || self
                .net
                .as_ref()
                .is_some_and(|n| !n.hosting && !n.is_live() && self.doc.collab.joined_doc)
    }

    fn push_rejoin_style(&mut self, sheet: usize, items: Vec<(u32, u32, sheetcore::style::CellStyle)>) {
        if items.is_empty() {
            return;
        }
        let paired = self.pair_rejoin_style_baselines(sheet, items, Vec::new());
        self.push_rejoin_style_with_before(sheet, paired);
    }

    fn push_rejoin_style_with_before(
        &mut self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle, sheetcore::style::CellStyle)>,
    ) {
        if items.is_empty() {
            return;
        }
        let coord = self.current_outbox_coord();
        self.doc.collab.rejoin_style_outbox.push(cell_shift::RejoinStyleEntry {
            doc_uid: self.doc_uid,
            coord,
            sheet,
            items,
        });
        crate::collab_session::finish_delegated_post_commit_sync_step(
            self.doc_uid,
            self.doc_gen,
            self.net.as_ref(),
            &mut self.doc.collab,
            false,
        );
        self.enforce_rejoin_outbox_capacity();
    }

    fn push_rejoin_merge(&mut self, sheet: usize, rect: (u32, u32, u32, u32), on: bool) {
        let coord = self.current_outbox_coord();
        self.doc.collab.rejoin_merge_outbox.push(cell_shift::RejoinMergeEntry {
            doc_uid: self.doc_uid,
            coord,
            sheet,
            rect,
            before_present: !on,
            on,
        });
        crate::collab_session::finish_delegated_post_commit_sync_step(
            self.doc_uid,
            self.doc_gen,
            self.net.as_ref(),
            &mut self.doc.collab,
            false,
        );
        self.enforce_rejoin_outbox_capacity();
    }

    fn queue_or_broadcast_style(
        &mut self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    ) {
        if items.is_empty() {
            return;
        }
        if self
            .net
            .as_ref()
            .is_some_and(|n| n.is_live() && !self.doc.collab.room_lost)
        {
            let _ = self.enqueue_collab_styles(sheet, items);
        } else if self.should_queue_rejoin_outbox() {
            self.push_rejoin_style(sheet, items);
        }
    }

    fn sync_style_edits_with_before(
        &mut self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle, sheetcore::style::CellStyle)>,
    ) {
        if items.is_empty() {
            return;
        }
        if self
            .net
            .as_ref()
            .is_some_and(|n| n.is_live() && !self.doc.collab.room_lost)
        {
            let _ = self.enqueue_collab_styles_with_before(sheet, items);
        } else if self.should_queue_rejoin_outbox() {
            self.push_rejoin_style_with_before(sheet, items);
        }
    }

    fn sync_merge_edit(&mut self, sheet: usize, rect: (u32, u32, u32, u32), on: bool) {
        if self
            .net
            .as_ref()
            .is_some_and(|n| n.is_live() && !self.doc.collab.room_lost)
        {
            let _ = self.enqueue_collab_merge(sheet, rect, on);
        } else if self.should_queue_rejoin_outbox() {
            self.push_rejoin_merge(sheet, rect, on);
        }
    }

    fn queue_or_broadcast_merge(&mut self, sheet: usize, rect: (u32, u32, u32, u32), on: bool) {
        if self
            .net
            .as_ref()
            .is_some_and(|n| n.is_live() && !self.doc.collab.room_lost)
        {
            let _ = self.enqueue_collab_merge(sheet, rect, on);
        } else if self.should_queue_rejoin_outbox() {
            self.push_rejoin_merge(sheet, rect, on);
        }
    }

    fn clear_doc_rejoin_outboxes(&mut self) {
        let uid = self.doc_uid;
        if self.doc.collab.rejoin_outbox.as_ref().is_some_and(|(o, _)| *o == uid) {
            self.doc.collab.rejoin_outbox = None;
        }
        if self
            .doc.collab.rejoin_outbox_meta
            .as_ref()
            .is_some_and(|m| m.doc_uid == uid)
        {
            self.doc.collab.rejoin_outbox_meta = None;
        }
        self.doc.collab.rejoin_style_baseline = None;
        self.doc.collab.rejoin_style_outbox.retain(|e| e.doc_uid != uid);
        self.doc.collab.rejoin_merge_outbox.retain(|e| e.doc_uid != uid);
        self.doc.collab.rejoin_pivot_outbox.retain(|e| e.doc_uid != uid);
    }

    fn broadcast_cell_styles(&mut self, keys: &[(usize, u32, u32)]) {
        if self.net.is_none() && !self.doc.collab.room_lost {
            return;
        }
        for chunk in keys.chunks(sheetcore::sync::STYLE_PALETTE_CHUNK_ITEMS) {
            for group in chunk.chunk_by(|a, b| a.0 == b.0) {
                let sheet = group[0].0;
                let Some(sh) = self.wb.sheets.get(sheet) else { continue };
                let mut cache: std::collections::HashMap<u16, sheetcore::style::CellStyle> =
                    std::collections::HashMap::new();
                let items = group
                    .iter()
                    .map(|&(_, r, c)| {
                        let sid = sh.style_of(r, c);
                        let st = cache
                            .entry(sid)
                            .or_insert_with(|| self.wb.styles.get(sid).clone())
                            .clone();
                        (r, c, st)
                    })
                    .collect();
                self.queue_or_broadcast_style(sheet, items);
            }
        }
    }

    fn recalc_and_broadcast(&mut self, keys: &[(usize, u32, u32)]) {
        recalc_sched::recalc_and_broadcast(self, keys);
    }

    /// 双击填充柄时的终点：看左右相邻列谁有连续数据（自动跳过筛选与手动隐藏行、解析合并主格）
    fn fill_down_limit(&self, c1: u32, c2: u32) -> u32 {
        let (_, _, r2, _) = self.expand_single_merge_rect(self.sel_rect());
        fill_ops::fill_down_limit(self.wb.sheet(self.sheet_idx), r2, c1, c2)
    }

    /// Ctrl+D / Ctrl+R：用选区首行（首列）填满整个选区，公式按位移调整（自动跳过筛选隐藏行）；
    /// 单行按 Ctrl+D 时从上方最近可见行复制到当前行，单列按 Ctrl+R 时从左侧一列复制到当前列（Excel 同款）。
    fn fill_cmd(&mut self, down: bool) {
        if !self.canvas_focus().is_grid() {
            self.set_status_warn(i18n::pick(
                "请先选择要填充的单元格",
                "Select the cells to fill first.",
            ));
            return;
        }
        fill_ops::fill_cmd(self, down);
    }
    #[cfg(test)]
    fn dv_visible_items(&self, r: u32, c: u32) -> Vec<String> {
        filter_dv_items(&self.dv_items(r, c), &self.interaction.dv_query)
    }

    fn refresh_dv_source(&mut self, r: u32, c: u32) {
        let generation = self.validation_generation();
        let key = (self.doc_uid, self.workspace.wb_epoch, self.wb.sheet(self.sheet_idx).identity, generation, r, c);
        if self.caches.dv_source != Some(key) {
            self.caches.dv_cache = self.dv_items(r, c);
            self.caches.dv_source = Some(key);
            self.caches.dv_filtered = None;
        }
    }

    fn refresh_dv_filter(&mut self) {
        let query = self.interaction.dv_query.trim();
        if query.is_empty() {
            self.caches.dv_filtered = None;
        } else if !self.caches.dv_filtered.as_ref().is_some_and(|(old, _)| old == query) {
            self.caches.dv_filtered = Some((
                query.to_owned(),
                crate::validation::dv_fuzzy_matching_indices(&self.caches.dv_cache, query),
            ));
        }
    }

    fn dv_item_count(&self) -> usize {
        self.caches.dv_filtered.as_ref().map_or(self.caches.dv_cache.len(), |(_, indices)| indices.len())
    }

    fn dv_item_at(&self, index: usize) -> &String {
        let i = self.caches.dv_filtered.as_ref().map_or(index, |(_, matches)| matches[index]);
        &self.caches.dv_cache[i]
    }

    fn dv_items(&self, r: u32, c: u32) -> Vec<String> {
        let sheet = self.wb.sheet(self.sheet_idx);
        match sheetcore::dv::find(&sheet.dv, r, c) {
            Some(dv) if dv.kind == sheetcore::dv::DvKind::List => {
                sheetcore::dv::list_items_wb(&self.wb, self.sheet_idx, dv, r, c).unwrap_or_default()
            }
            _ => self.column_pick_list(r, c),
        }
    }

    /// Excel `Alt+↓` 同款：无序列验证时，扫描当前列连续非空文本单元格，去重排序作为快捷下拉列表。
    fn column_pick_list(&self, r: u32, c: u32) -> Vec<String> {
        let sh = self.wb.sheet(self.sheet_idx);
        let mut seen = std::collections::BTreeSet::new();
        let mut up = r;
        let mut steps = 0usize;
        while up > 0 && steps < 4096 {
            up -= 1;
            steps += 1;
            match sh.get(up, c) {
                Some(cell) if !cell.is_blank() => {
                    if let Value::Text(t) = &cell.value {
                        let s = t.trim();
                        if !s.is_empty() {
                            seen.insert(s.to_string());
                        }
                    }
                }
                _ => break,
            }
        }
        let mut dn = r;
        steps = 0;
        while dn + 1 < 1_048_576 && steps < 4096 {
            dn += 1;
            steps += 1;
            match sh.get(dn, c) {
                Some(cell) if !cell.is_blank() => {
                    if let Value::Text(t) = &cell.value {
                        let s = t.trim();
                        if !s.is_empty() {
                            seen.insert(s.to_string());
                        }
                    }
                }
                _ => break,
            }
        }
        seen.into_iter().take(256).collect()
    }

    /// Alt+↓ / 点击箭头：打开序列下拉，并把高亮放在当前值上（Excel 的行为）。
    fn dv_open_for_selection(&mut self) {
        let (r, c) = self.sel;
        if self.editing.is_some() {
            return;
        }
        self.refresh_dv_source(r, c);
        if self.caches.dv_cache.is_empty() {
            self.status = self
                .dv_open_blank_parent_hint(r, c)
                .unwrap_or("当前单元格没有可用的序列来源")
                .into();
            return;
        }
        let cur = self.wb.sheet(self.sheet_idx).value(r, c).display();
        self.interaction.dv_query.clear();
        self.caches.dv_filtered = None;
        self.interaction.dv_hilite = self.caches.dv_cache.iter().position(|it| *it == cur).unwrap_or(0);
        self.interaction.dv_open = Some((r, c));
    }

    /// 验证下拉选中一项后真正写入：和手输同一套门禁、撤销事务与广播。
    fn dv_pick_apply(&mut self, dr: u32, dc: u32, v: &str) -> bool {
        self.dv_apply_choice(dr, dc, v, false)
    }

    fn dv_apply_choice(&mut self, dr: u32, dc: u32, v: &str, replace_stale: bool) -> bool {
        if !self.write_preflight(&[(dr, dc)], "选择验证下拉值") {
            self.interaction.dv_open = None;
            return false;
        }
        let sheet = self.wb.sheet(self.sheet_idx);
        let rule = sheetcore::dv::find(&sheet.dv, dr, dc);
        let (value, style_update) = if let Some(rule) = rule.filter(|r| r.multi_select && r.kind == sheetcore::dv::DvKind::List) {
            let old = sheet.get(dr, dc).map(|c| c.value.display()).unwrap_or_default();
            let Some(source) = sheetcore::dv::cached_list_set_wb(&self.wb,self.sheet_idx,rule,dr,dc) else {
                self.status = "列表来源已失效，请检查数据验证规则".into(); return false;
            };
            if v.is_empty() || !source.contains(v) {self.status = "选项已从列表来源中移除".into(); return false;}
            let mut items=sheetcore::dv::selected_items(&old);
            if !items.is_empty() && !sheetcore::dv::valid_selected_items(&items,|s|source.contains(s)) {
                if !replace_stale { self.status = "列表来源已更改，请在下拉面板中确认替换失效项".into(); return false; }
                let mut seen = std::collections::HashSet::new();
                items.retain(|s| !s.is_empty() && source.contains(s) && seen.insert(s.clone()));
                if !items.iter().any(|s|s==v){items.push(v.to_owned());}
            } else if items.iter().any(|s| s == v) {
                items.retain(|s| s != v);
            } else {
                items.push(v.to_owned());
            }
            let text = match self.dv_encode_selection(items.iter().map(String::as_str)) {
                Ok(text) => text,
                Err(msg) => { self.status = msg.into(); return false; }
            };
            if text.is_empty() && !rule.allow_blank {
                self.status = "此列表至少需要选中一项".into();
                return false;
            }
            (if text.is_empty() { Value::Empty } else { Value::Text(text.into()) }, None)
        } else if rule.is_some_and(|r| r.kind == sheetcore::dv::DvKind::List) {
            // 选项与手输同样解析，13%、日期、1,000 都能参与计算。联动上级例外：下级按原文查找，
            // 转成数值后会变样的选项（001、80%、日期）保留文本。
            let is_parent = sheetcore::cascade_dv::is_cascade_parent_cell(
                &self.wb,
                self.sheet_idx,
                dr,
                dc,
            );
            let parsed = self.plan_input_for_cell(self.sheet_idx, dr, dc, v);
            if is_parent && !v.is_empty() && !parsed.0.with_display_str(|s| s == v) {
                (Value::Text(v.into()), None)
            } else {
                parsed
            }
        } else if rule.is_some() {
            let Some(planned) = self.plan_column_choice(dr, dc, v) else {
                return false;
            };
            planned
        } else {
            self.plan_input_for_cell(self.sheet_idx, dr, dc, v)
        };
        let cell = Cell {
            value,
            formula: None,
        };
        let style_id = style_update.map(|(st, quote)| self.wb.styles.intern_with_quote(st, quote));
        match self.commit_single_cell_with_cascade_clear(
            dr,
            dc,
            cell,
            style_id,
            "选择验证下拉值",
        ) {
            Ok((cleared, skipped)) => {
                self.status = if skipped > 0 {
                    format!(
                        "已选择 {v}，已自动清空 {cleared} 个失效下级（另有 {skipped} 个下级受保护或被他人锁定未清空）"
                    )
                } else if cleared > 0 {
                    format!("已选择 {v}，已自动清空 {cleared} 个失效下级")
                } else {
                    format!("已选择 {v}")
                };
                true
            }
            Err(()) => false,
        }
    }

    /// 填充柄：委托给 4 向智能填充引擎（保留原有签名）
    fn fill_to(&mut self, target_row: u32, vertical: bool) {
        fill_ops::fill_to(self, target_row, vertical);
    }

    fn fill_to_checked(&mut self, target_row: u32, vertical: bool) -> bool {
        fill_ops::fill_to_checked(self, target_row, vertical)
    }

    pub(crate) fn apply_col_widths_undoable(&mut self, updates: Vec<(u32, f32)>, status_msg: String) {
        structural_ops::apply_col_widths_undoable(self, updates, status_msg);
    }

    pub(crate) fn apply_row_heights_undoable(&mut self, updates: Vec<(u32, f32)>, status_msg: String) {
        structural_ops::apply_row_heights_undoable(self, updates, status_msg);
    }

    pub(crate) fn apply_row_heights_undoable_auto(
        &mut self,
        updates: Vec<(u32, f32)>,
        status_msg: String,
    ) {
        structural_ops::apply_row_heights_undoable_auto(self, updates, status_msg);
    }

    // ===== 数据工具 =====
    fn clamp_rect_to_used(&self, rect: (u32, u32, u32, u32)) -> Option<(u32, u32, u32, u32)> {
        let (r1, c1, mut r2, mut c2) = rect;
        if (r2.saturating_sub(r1) as u64 + 1) * (c2.saturating_sub(c1) as u64 + 1) > 200_000 {
            let (_, _, ur2, uc2) = self.wb.sheet(self.sheet_idx).used_bounds()?;
            if ur2 < r1 || uc2 < c1 {
                return None;
            }
            r2 = r2.min(ur2);
            c2 = c2.min(uc2);
        }
        Some((r1, c1, r2, c2))
    }

    fn open_data_dlg(&mut self, tab: u8) {
        self.open_data_dlg_with_col(tab, None);
    }

    fn selected_table_sort_range(&self) -> Option<grid::CellRect> {
        let (r1, c1, r2, c2) = self.sel_rect();
        self.wb.sheet(self.sheet_idx).tables.iter().find(|t| {
            grid::rect_contains_cell(t.range, (r1, c1)) && grid::rect_contains_cell(t.range, (r2, c2))
        }).and_then(|t| t.filter_range())
    }

    fn open_data_dlg_with_col(&mut self, tab: u8, preferred_col: Option<u32>) {
        self.dialogs.data.split_confirm.clear();
        let orig_col = preferred_col.unwrap_or(self.sel.1);
        let raw = self.sel_rect();
        let table = (tab == 0).then(|| self.selected_table_sort_range()).flatten();
        let (r1, c1, r2, c2) =
            if let Some(reg) =
                table.filter(|t| !self.rect_sel_blocked((t.0, t.1), (t.2, t.3)))
            {
                self.sel = (reg.0, reg.1);
                self.sel_end = (reg.2, reg.3);
                reg
            } else if tab == 0 && raw.0 == raw.2 && raw.1 == raw.3 {
                let reg = sheetcore::sort_filter::current_region(
                    self.wb.sheet(self.sheet_idx),
                    raw.0,
                    raw.1,
                );
                if (reg.2 > reg.0 || reg.3 > reg.1)
                    && !self.rect_sel_blocked((reg.0, reg.1), (reg.2, reg.3))
                {
                    self.sel = (reg.0, reg.1);
                    self.sel_end = (reg.2, reg.3);
                    reg
                } else {
                    raw
                }
            } else {
                (if tab == 0 {
                    sheetcore::data_tools::record_move_bounds(self.wb.sheet(self.sheet_idx), raw)
                } else {
                    self.clamp_rect_to_used(raw)
                })
                    .unwrap_or((raw.0, raw.1, raw.0, raw.3.min(raw.1 + 255)))
            };
        let c2_ui = c2.min(c1 + 255);
        let header = table.is_some() || sheetcore::sort_filter::sort_header_rows(
            self.wb.sheet(self.sheet_idx),
            (r1, c1, r2, c2_ui),
        ) > 0;
        let primary_col = orig_col.clamp(c1, c2_ui);
        let mut keys = Vec::with_capacity((c2_ui - c1 + 1) as usize);
        keys.push((primary_col, true, true));
        for c in c1..=c2_ui {
            if c != primary_col {
                keys.push((c, true, false));
            }
        }
        self.dialogs.data.data_dlg = Some(DataDlg {
            tab,
            keys,
            header,
            delim: ",".into(),
            sort_mode: 1,
            custom: "高,中,低".into(),
            case_sensitive: false,
            sort_color_rgb: None,
            sort_icon: None,
            extra_delims: String::new(),
            destination: String::new(),
            merge_consecutive: true,
            sort_by_row: false,
            split_fixed: false,
            widths: String::new(),
            col_modes: String::new(),
            quote: true,
            detect_types: true,
        });
    }

    fn run_sort(&mut self, dlg: &DataDlg) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let Some((r1, c1, r2, c2)) = sheetcore::data_tools::record_move_bounds(self.wb.sheet(self.sheet_idx), self.sel_rect()) else {
            self.status = "选区内没有可排序的数据".into();
            return;
        };
        let rect = (r1, c1, r2, c2);
        if dlg.sort_mode == 6 && dlg.sort_icon.is_none() {
            self.status = "请选择要排序的条件格式图标".into();
            return;
        }
        let sort_mode_val = || -> sheetcore::data_tools::SortMode {
            match dlg.sort_mode {
                1 => sheetcore::data_tools::SortMode::Pinyin,
                3 => sheetcore::data_tools::SortMode::Stroke,
                4 => sheetcore::data_tools::SortMode::FillColor(dlg.sort_color_rgb),
                6 => {
                    let (set, level) = dlg.sort_icon.clone().unwrap();
                    sheetcore::data_tools::SortMode::Icon { set, level }
                }
                5 => sheetcore::data_tools::SortMode::FontColor(dlg.sort_color_rgb.unwrap_or([0, 0, 0])),
                2 => sheetcore::data_tools::SortMode::Custom(
                    dlg.custom
                        .split(['，', ',', '、', ';'])
                        .map(|x| x.trim().to_string())
                        .filter(|x| !x.is_empty())
                        .collect(),
                ),
                _ => sheetcore::data_tools::SortMode::Default,
            }
        };
        let needs_styles = matches!(dlg.sort_mode, 4 | 5);
        let styles_arc = needs_styles.then(|| std::sync::Arc::new(self.wb.styles.clone()));
        let cf_book = (matches!(dlg.sort_mode, 4..=6) && !self.wb.sheet(self.sheet_idx).cf.blocks.is_empty())
            .then(|| {
                let mut snap = self.wb.clone_for_calc();
                if let Some(sh) = snap.sheets.get_mut(self.sheet_idx) {
                    sh.cf = self.wb.sheet(self.sheet_idx).cf.clone();
                }
                std::sync::Arc::new(snap)
            });
        if dlg.sort_by_row {
            let row = self.sel.0.clamp(r1, r2);
            let Some(asc) = dlg.keys.iter().find(|(_, _, on)| *on).map(|(_, a, _)| *a) else {
                self.status = if i18n::is_en() {
                    "Select a sort key first"
                } else {
                    "请先选择排序关键字"
                }
                .into();
                return;
            };
            let row_keys = vec![sheetcore::data_tools::SortKey {
                col: row,
                asc,
                ignore_case: !dlg.case_sensitive,
                mode: sort_mode_val(),
            }];
            self.run_reorder(
                rect,
                data_reorder::Operation::Multi {
                    keys: row_keys,
                    header: dlg.header,
                    horizontal: true,
                    styles: styles_arc,
                    cf_book,
                },
            );
            return;
        }
        let keys: Vec<sheetcore::data_tools::SortKey> = dlg
            .keys
            .iter()
            .filter(|(_, _, on)| *on)
            .map(|(c, asc, _)| sheetcore::data_tools::SortKey {
                col: *c,
                asc: *asc,
                ignore_case: !dlg.case_sensitive,
                mode: sort_mode_val(),
            })
            .collect();
        if keys.is_empty() {
            self.status = "至少选一列排序".into();
            return;
        }
        self.run_reorder(
            rect,
            data_reorder::Operation::Multi {
                keys,
                header: dlg.header,
                horizontal: false,
                styles: styles_arc,
                cf_book,
            },
        );
    }

    /// 删除重复（旧入口/探针用）：全列比较、无对话框。
    fn run_dedup(&mut self) {
        let Some((r1, c1, r2, c2)) = sheetcore::data_tools::record_move_bounds(self.wb.sheet(self.sheet_idx), self.sel_rect()) else {
            self.status = "没有重复行".into();
            return;
        };
        let header = sheetcore::sort_filter::has_header(self.wb.sheet(self.sheet_idx), r1, c1, r2, c2);
        self.apply_dedup((r1, c1, r2, c2), header, &[]);
    }

    fn apply_dedup(&mut self, rect: (u32, u32, u32, u32), header: bool, cols: &[u32]) {
        let Some((r1, c1, r2, c2)) = sheetcore::data_tools::record_move_bounds(self.wb.sheet(self.sheet_idx), rect) else {
            self.status = "没有重复行".into();
            return;
        };
        let total_data_rows = (r2.saturating_sub(r1) + 1).saturating_sub(u32::from(header)) as usize;
        self.run_reorder(
            (r1, c1, r2, c2),
            data_reorder::Operation::Dedup {
                cols: cols.to_vec(),
                header,
                total_data_rows,
            },
        );
    }

    /// UI-22：Ctrl+Q / Alt+Q 命令搜索（数据来自 ribbon 控件，执行走同一 ribbon_action）。
    fn command_palette(&mut self, ctx: &egui::Context) {
        let shortcut = ctx.input(|i| {
            let ctrl_q = (i.modifiers.ctrl || i.modifiers.command)
                && !i.modifiers.alt
                && !i.modifiers.shift
                && i.key_pressed(Key::Q);
            let alt_q = i.modifiers.alt
                && !i.modifiers.ctrl
                && !i.modifiers.command
                && !i.modifiers.shift
                && i.key_pressed(Key::Q);
            ctrl_q || alt_q
        });
        if shortcut && !self.dialogs.collab_chart_app.options_dlg_open
            && !ui_kit::is_dialog_blocking(ctx)
        {
            self.chrome.palette_open = true;
            self.chrome.palette_q.clear();
            self.chrome.palette_idx = 0;
            self.chrome.keytips = false;
            self.chrome.keytip_tab = None;
            self.chrome.keytip_prefix.clear();
            if ctx.input(|i| i.modifiers.alt) {
                self.chrome.alt_down = true;
                self.chrome.alt_chord_used = true;
            }
        }
        if !self.chrome.palette_open {
            return;
        }
        let mut all = palette::entries(self);
        all.retain(|entry| self.palette_action_allowed(&entry.action));
        let actions = command_palette::show(
            ctx,
            &mut command_palette::CommandPaletteCtx {
                open: &mut self.chrome.palette_open,
                query: &mut self.chrome.palette_q,
                selected_idx: &mut self.chrome.palette_idx,
                dialog_modal: &mut self.chrome.dialog_modal,
                entries: &all,
                shortcut_triggered: shortcut,
            },
        );
        for act in actions {
            match act {
                command_palette::CommandPaletteAction::ClearGridFocus => {
                    self.interaction.clear_grid_focus = true;
                }
                command_palette::CommandPaletteAction::RunRibbonAction(action) => {
                    let _ = self.run_palette_ribbon_action(&action, &all, ctx);
                }
            }
        }
    }

    /// 命令面板派发功能区动作前二次核验 `ctl_state(...).enabled`，禁止绕过禁用/保护态。
    pub(crate) fn run_palette_ribbon_action(
        &mut self,
        action: &str,
        entries: &[palette::Entry],
        ctx: &egui::Context,
    ) -> bool {
        if !self.palette_action_allowed(action) {
            return false;
        }
        let entry_opt = entries.iter().find(|e| e.action == action);
        let action_st = self.ctl_state(action);
        let ctl_st = entry_opt
            .filter(|e| e.ctl_id != action)
            .map(|e| self.ctl_state(&e.ctl_id));
        let enabled = action_st.enabled
            && ctl_st.as_ref().is_none_or(|st| st.enabled)
            && entry_opt.is_none_or(|e| e.enabled);
        if !enabled {
            let reason = ctl_st
                .and_then(|st| st.tip)
                .or(action_st.tip)
                .or_else(|| entry_opt.and_then(|e| e.disabled_tip.clone()))
                .unwrap_or_else(|| {
                    i18n::pick(
                        "当前状态下该命令不可用（工作表受保护或上下文不适用）",
                        "This command is unavailable in the current state",
                    )
                    .to_string()
                });
            self.status = reason;
            return false;
        }
        self.ribbon_action(action, ctx);
        true
    }
    // Include connected formula cells not already covered by a checked edit
    // rectangle. Ordinary unprotected local edits only compute rewrites once.
    fn preflight_formula_observers(
        &mut self,
        label: &str,
        read: impl FnOnce(&sheetcore::Workbook) -> Vec<(usize, u32, u32)>,
    ) -> bool {
        if self.net.is_none()
            && !self.doc.collab.room_lost
            && self.wb.pivots.is_empty()
            && self.wb.external_pivots.is_empty()
            && self
                .wb
                .sheets
                .iter()
                .all(|s| s.protection.as_ref().is_none_or(|p| !p.sheet) && s.arrays.is_empty())
        {
            return true;
        }
        let keys = read(&self.wb);
        for batch in keys.chunk_by(|a, b| a.0 == b.0) {
            let mut req = crate::tx_exec::AccessRequirements::for_sheet(batch[0].0);
            req.content_cells.extend(batch.iter().map(|&(_, r, c)| (r, c)));
            if self.preflight_access(&req, label).is_err() {
                return false;
            }
        }
        true
    }

    fn run_split(&mut self, dlg: &DataDlg) {
        // Even a rejected retry ends the previous request.
        let mut previous = std::mem::take(&mut self.dialogs.data.split_confirm);
        let Some((r1, c1, r2, c2)) = self.clamp_rect_to_used(self.sel_rect()) else {
            self.status = "选区内没有可分列的数据".into();
            return;
        };
        let opts = match split_dialog_options(dlg, self.wb.date_system) {
            Ok(options) => options,
            Err(message) => {
                self.status = message;
                return;
            }
        };
        let destination = opts.destination;
        // 前置快速检查：以 O(pages) 探测源列实际非空行跨度；每一非空行至少输出 1 列，
        // 避免对稀疏大选区误拒，同时在拆分任何行前立即拦截超 20 万格的满列选区。
        let Some((min_row, max_row)) = sheetcore::data_tools::split_column_non_empty_bounds(
            self.wb.sheet(self.sheet_idx),
            r1,
            c1,
            r2,
        ) else {
            self.status = "选区内没有可分列的数据".into();
            return;
        };
        let (dst_r0, dst_c0) = destination.unwrap_or((r1, c1));
        if dst_c0 >= sheetcore::sync::MAX_COLS
            || u64::from(dst_r0) + u64::from(max_row - r1) >= u64::from(sheetcore::sync::MAX_ROWS)
        {
            self.status = "分列结果超出工作表边界，无法执行".into();
            return;
        }
        let pre_dst_r1 = dst_r0 + (min_row - r1);
        let pre_dst_r2 = dst_r0 + (max_row - r1);
        let pre_dst_c2 = if destination.is_none() {
            dst_c0.max(c2.min(sheetcore::sync::MAX_COLS - 1))
        } else {
            dst_c0
        };
        let min_expanded_cells = (u64::from(pre_dst_r2.saturating_sub(pre_dst_r1)) + 1)
            .saturating_mul(u64::from(pre_dst_c2.saturating_sub(dst_c0)) + 1);
        if min_expanded_cells > sheetcore::data_tools::MAX_SPLIT_OUTPUT_CELLS {
            self.status = "分列展开后超过 20 万格，请分批处理".into();
            return;
        }
        let si = self.sheet_idx;
        if self.wb.sheet(si).hidden_rows.intersects_range(r1, r2) {
            self.status = crate::i18n::pick(
                "目标区域包含筛选隐藏行，请先取消筛选后再执行分列",
                "Cannot run Text to Columns on a range containing filter-hidden rows; clear the filter first",
            )
            .into();
            return;
        }
        // 单次流式规划：超限/越界/合并冲突/数组冲突立即中止，未超限直接复用已拆结果（消除 dry_run + apply 重复拆分两遍）
        let plan = match sheetcore::data_tools::plan_text_to_columns(
            self.wb.sheet(si),
            (r1, c1, r2, c2),
            &opts,
            Some(sheetcore::data_tools::MAX_SPLIT_OUTPUT_CELLS),
        ) {
            Ok(plan) => plan,
            Err(sheetcore::data_tools::SplitPlanError::LimitExceeded(_)) => {
                self.status = "分列展开后超过 20 万格，请分批处理".into();
                return;
            }
            Err(err) => {
                self.status = err.message();
                return;
            }
        };
        let Some((dst_r1, dst_c1, dst_r2, dst_c2)) = plan.expanded_rect() else {
            self.status = "选区内没有可分列的数据".into();
            return;
        };
        if self.wb.sheet(si).hidden_rows.intersects_range(dst_r1, dst_r2) {
            self.status = crate::i18n::pick(
                "分列目标区域包含筛选隐藏行，请先取消筛选或更换目标位置",
                "Text to Columns destination intersects filter-hidden rows; clear the filter or choose another destination",
            )
            .into();
            return;
        }
        // 分列会向右写出 width 列并整体右移右侧原有列：权限门禁和撤销都必须覆盖完整展开区域
        if (dst_r2 - dst_r1 + 1) as u64 * (dst_c2 - dst_c1 + 1) as u64
            > sheetcore::data_tools::MAX_SPLIT_OUTPUT_CELLS
        {
            self.status = "分列展开后超过 20 万格，请分批处理".into();
            return;
        }
        if self.rect_overlaps_any_pivot(si, (dst_r1, dst_c1, dst_r2, dst_c2)) {
            self.status = "分列目标区域包含数据透视表，无法执行".into();
            return;
        }
        let overwritten = plan.preview.overwritten;
        let split_paste = plan.into_sheet_paste_intent(self.wb.sheet(si), &self.wb.styles, si);
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si)
            .with_content_rect((dst_r1, dst_c1, dst_r2, dst_c2));
        if split_paste.has_style_or_rich_change {
            req = req.with_format_cells();
        }
        if self.preflight_access(&req, "分列").is_err() {
            return;
        }
        if split_paste.has_thread_change && !self.thread_change_allowed(true) {
            return;
        }
        if overwritten > 0 {
            let target = SplitOverwrite {
                owner: sheet_edit_target::SheetEditTarget::current(self, self.sel),
                generation: self.doc_gen,
                cells: self.wb.sheet(si).cell_version().clone(),
                date_system: self.wb.date_system,
                selection: self.sel_rect(),
                source: (r1, c1, r2, c2),
                destination: (dst_r1, dst_c1, dst_r2, dst_c2),
                options: dlg.clone(),
                count: overwritten,
            };
            if !previous.take_matching(&target) {
                self.dialogs.data.split_confirm.request(target);
                self.status = if i18n::is_en() {
                    format!("Text to Columns will overwrite {overwritten} nonempty cell(s). Confirm in the dialog.")
                } else {
                    format!("分列会覆盖 {overwritten} 个非空单元格，请在窗口中确认")
                };
                return;
            }
        }
        if !self.preflight_formula_observers("分列", |wb| split_paste.observer_cells(wb)) {
            return;
        }
        let n = split_paste.report.width;
        match self.execute_sheet_paste_edit(split_paste.intent, &req, "分列", (si, dst_r1, dst_c1)) {
            Ok(crate::tx_exec::ValuesBatchOutcome::Committed(_))
            | Ok(crate::tx_exec::ValuesBatchOutcome::NoOp) => {
                self.status = if n <= 1 {
                    "没有找到分隔符".into()
                } else {
                    format!("已分成 {n} 列")
                };
            }
            Ok(crate::tx_exec::ValuesBatchOutcome::QueuedInRoom) => {}
            Err(sheetcore::tx::TxError::WriteBlocked | sheetcore::tx::TxError::CollabRejected) => {}
            Err(err) => {
                self.status = err.message().into();
            }
        }
    }

    /// 打印预览：按页面设置分页，把每一页画成一张纸
    fn print_preview_window(&mut self, ctx: &egui::Context) { doc_io::export_import::print_preview_window(self, ctx); }
    #[cfg(test)]
    fn print_page_span(&self, total: usize) -> Option<(usize, usize)> { doc_io::export_import::print_page_span(self, total) }
    fn print_to_printer(&mut self) { doc_io::export_import::print_to_printer(self); }
    fn export_pdf_dialog(&mut self) { doc_io::export_import::export_pdf_dialog(self); }
    fn selected_export_target(&mut self, path: &std::path::Path) -> Option<sheetcore::xlsx::SaveTarget> { doc_io::export_import::selected_export_target(self, path) }
    fn capture_export_target(&mut self, path: &std::path::Path) -> Option<sheetcore::xlsx::SaveTarget> { doc_io::export_import::capture_export_target(self, path) }
    fn export_pdf_to(&mut self, path: &std::path::Path) { doc_io::export_import::export_pdf_to(self, path); }
    fn export_pdf_selected(&mut self, target: sheetcore::xlsx::SaveTarget) { doc_io::export_import::export_pdf_selected(self, target); }
}

impl SheetApp {
    /// 导出 CSV / TSV（支持 UTF-8 BOM / UTF-8 / GB18030(GBK) / UTF-16LE 与自定义分隔符）
    fn csv_export_dialog(&mut self, ctx: &egui::Context) { doc_io::dialogs::csv_export_dialog(self, ctx); }
    fn import_csv(&mut self) { doc_io::export_import::import_csv(self); }
    fn prepare_cloned_sheet_objects(wb: &Workbook, sheet: &mut sheetcore::Sheet, orig_name: &str) { doc_io::export_import::prepare_cloned_sheet_objects(wb, sheet, orig_name); }
    fn import_workbook(&mut self) { doc_io::export_import::import_workbook(self); }
    fn poll_bg_import_and_macro(&mut self, ctx: &egui::Context) { doc_io::export_import::poll_bg_import_and_macro(self, ctx); }

    /// C09：选文件后先打开选项对话框（编码/引号/表头/文本列 + 真实预览）
    fn open_csv_dialog(&mut self, path: &std::path::Path) {
        self.app.csv_job = None;
        self.dialogs.data.csv_dlg = Some(CsvDlg::new(path, sheet_edit_target::SheetEditTarget::current(self, self.sel), &self.wb));
    }

    fn csv_dlg_ui(&mut self, ctx: &egui::Context) { doc_io::dialogs::csv_dlg_ui(self, ctx); }
    fn import_csv_from(&mut self, path: &std::path::Path) { doc_io::export_import::import_csv_from(self, path); }

    /// 稀疏校验受保护工作表矩形区域内是否存在被锁定单元格（直接委托 `column_clip::rect_has_any_locked`）。
    #[inline]
    fn rect_has_protected_locked_cell(
        wb: &Workbook,
        sheet: &sheetcore::model::Sheet,
        rect: (u32, u32, u32, u32),
    ) -> bool {
        sheet.protection.is_some() && crate::column_clip::rect_has_any_locked(wb, sheet, rect)
    }

    fn rect_overlaps_partial_array(
        sheet: &sheetcore::model::Sheet,
        rect: (u32, u32, u32, u32),
    ) -> bool {
        sheetcore::tx::partially_covers_legacy_array(sheet, rect)
    }

    /// 校验目标矩形的协作编辑锁与工作表保护（无需稠密展开 `rect_keys`）。
    fn check_sparse_rect_preflight(
        &mut self,
        si: usize,
        rect: (u32, u32, u32, u32),
        sparse_keys: &[(u32, u32)],
        op: &str,
    ) -> bool {
        if !self.write_preflight_on(si, sparse_keys, op) {
            return false;
        }
        let conflict = self
            .net
            .as_ref()
            .and_then(|net| net.host_lock_conflict_rect(si, rect))
            .map(|(_, name, row, col)| (name, row, col))
            .or_else(|| {
                let site = self.net.as_ref().map_or(0, |net| net.site);
                self.doc.collab.locks
                    .conflicts_rect(si, rect.0, rect.1, rect.2, rect.3, site, self.lock_now())
                    .map(|((row, col), holder)| (holder.name.clone(), row, col))
            });
        if let Some((name, row, col)) = conflict {
            self.status = format!(
                "{name} 正在编辑 {}，不能{op}",
                sheetcore::cell_name(row, col)
            );
            return false;
        }
        if self
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet)
            && self.local_has_any_locked(self.wb.sheet(si), rect)
        {
            self.status = format!("工作表受保护：目标区域含锁定单元格，不能{op}");
            return false;
        }
        if Self::rect_overlaps_partial_array(self.wb.sheet(si), rect) {
            self.status = format!("不能只修改数组公式的一部分，不能{op}");
            return false;
        }
        true
    }

    /// 把选区转成 Excel 表格对象（ListObject），首行当列名
    fn make_table(&mut self) {
        structural_ops::make_table(self);
    }

    fn active_share_addr_and_secret(&self) -> (Option<String>, String) {
        self.active_share_addr_and_secret_with_ctx(None)
    }

    fn active_share_addr_and_secret_with_ctx(
        &self,
        ctx: Option<&egui::Context>,
    ) -> (Option<String>, String) {
        let Some(net) = self.net.as_ref() else {
            return (None, String::new());
        };
        let addr = if net.hosting {
            Some(format!("{}:{}", local_ip_hint(), self.active_net_port()))
        } else {
            // 优先取当前标签页活动连接自身的宿主地址，避免多标签切换后误用全局 join_addr
            let from_net = net
                .addr
                .split(',')
                .map(str::trim)
                .find(|s| !s.is_empty())
                .map(str::to_string);
            from_net
                .or_else(|| {
                    if self.doc.collab.collab_ui_probe_path == self.wb.path {
                        if let Some((_, Some(host), _, _)) = &self.doc.collab.collab_ui_cache {
                            return Some(host.addr.clone());
                        }
                    }
                    self.wb
                        .path
                        .as_ref()
                        .and_then(|p| session_lock::read_cached_nonblocking(p, ctx))
                        .map(|i| i.host)
                })
        };
        (addr, net.share_secret.clone())
    }

    fn share_state(&self) -> Option<members_ui::ShareState> {
        use members_ui::ShareState;
        let net = self.net.as_ref()?;
        let room = &self.doc.collab;
        Some(if !net.hosting && room.room_lost && !room.in_snapshot {
            if room.pending_host_start.is_some() {
                ShareState::TakingOver
            } else {
                ShareState::Lost
            }
        } else if (net.hosting && net.is_live() && !room.room_lost)
            || collab_session::is_live_collab_guest_session(Some(net), room)
        {
            ShareState::Live
        } else {
            ShareState::Connecting
        })
    }

    fn can_take_over_room(&self) -> bool {
        self.share_state() == Some(members_ui::ShareState::Lost)
    }

    fn share_panel_info(&self, ctx: &egui::Context) -> Option<backstage_ui::BackstageShareInfo> {
        let net = self.net.as_ref()?;
        let state = self.share_state()?;
        let (addr, secret) = if state == members_ui::ShareState::Live {
            self.active_share_addr_and_secret_with_ctx(Some(ctx))
        } else {
            (None, String::new())
        };
        let doc_name = self.net.as_ref().filter(|n| !n.hosting)
            .and_then(|n| n.connected_doc_title())
            .unwrap_or_else(|| self.tab_title(self.workspace.active_tab));
        Some(backstage_ui::BackstageShareInfo {
            state,
            hosting: net.hosting,
            peer_count: self.doc.collab.peers_list.len().max(1),
            addr,
            secret,
            doc_name,
        })
    }

    fn save_shared_original_from_panel(&mut self) {
        if self.share_state() != Some(members_ui::ShareState::Live) {
            self.set_status_warn(i18n::pick(
                "协作连接尚未就绪，原文件未保存。",
                "Not connected. The shared original was not saved.",
            ));
            return;
        }
        if self.net.as_ref().is_some_and(|n| n.hosting) {
            // 与访客的面板按钮一致，跳过 Ctrl+S 提交当前输入的步骤。
            doc_io::save::save_committed(self, false, None);
        } else {
            self.request_host_save();
        }
    }

    /// 局域网实时协作中心：单文件一键局域网共享（不暴露同目录其他文件）、粘贴邀请码秒加、在线成员与锁定定位
    fn members_window(&mut self, ctx: &egui::Context) {
        self.poll_pending_dir_share_results();
        if !self.dialogs.collab_chart_app.members_open {
            members_ui::clear_confirmation(ctx);
            return;
        }
        let hosting = self.net.as_ref().map(|n| n.hosting).unwrap_or(false);
        let connected = self.net.is_some();
        let me = self.net.as_ref().map(|n| n.site);
        let active_port = self.active_net_port();
        let (cached_lock_host, marked, auto_net) = members_ui::poll_collab_ui_probe(
            ctx,
            self.wb.path.as_ref(),
            hosting,
            active_port,
            members_ui::CollabUiProbeState {
                cache: &mut self.doc.collab.collab_ui_cache,
                rx: &mut self.doc.collab.collab_ui_probe_rx,
                probe_path: &mut self.doc.collab.collab_ui_probe_path,
            },
        );
        let current_doc_name = self.tab_title(self.workspace.active_tab);
        let (share_state, host_addr, share_secret, remote_doc_name) = self.share_panel_info(ctx)
            .map(|s| (s.state, s.addr, s.secret, s.doc_name))
            .unwrap_or_default();
        let join_err = self
            .dialogs
            .collab_chart_app
            .members_join_error
            .clone()
            .unwrap_or_default();
        let from_home_join_only = self.workspace.show_start || !self.workspace.has_open_workbook;
        let home_joining = from_home_join_only
            && self
                .workspace
                .pending_home_join_doc
                .is_some_and(|(uid, _, _)| uid == self.doc_uid)
            && self.net.is_some()
            && !hosting
            && !self.doc.collab.joined_doc;
        let show_home_join_card = from_home_join_only && (!connected || home_joining);
        let peers = members_ui::build_peer_rows(
            &self.wb,
            self.sheet_idx,
            self.sel,
            me,
            &self.doc.collab.peers_list,
            &self.doc.collab.locks,
            &self.doc.collab.remote,
        );

        let protocol_notice = self
            .net
            .as_ref()
            .and_then(|n| n.protocol_upgrade_notice());
        let (detected_host_addr, detected_host_user, detected_host_reason) =
            if !connected && !show_home_join_card && self.wb.path.is_some() {
                let block = self.doc.collab.foreign_host_for_path(self.wb.path.as_ref());
                let pause = self
                    .tasks
                    .foreign_host_autosave_paused_for(self.wb.path.as_ref())
                    .then(|| self.tasks.autosave_paused_for_foreign_host.as_deref())
                    .flatten();
                let addr = block
                    .map(|b| b.host.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| pause.map(|p| p.host.as_str()).filter(|s| !s.is_empty()))
                    .or(cached_lock_host.as_deref().filter(|s| !s.is_empty()))
                    .map(str::to_string);
                let user = block
                    .map(|b| b.user.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| pause.map(|p| p.user.as_str()).filter(|s| !s.is_empty()))
                    .or_else(|| {
                        self.doc
                            .collab
                            .remote_editor
                            .as_deref()
                            .filter(|s| !s.is_empty())
                    })
                    .map(str::to_string);
                let reason = block.map(|b| b.reason).or_else(|| {
                    if self.doc.collab.fw_blocked_peer.is_some() {
                        Some(doc_session::ForeignHostBlockReason::Firewalled)
                    } else if pause.is_some() {
                        Some(doc_session::ForeignHostBlockReason::SaveIntercepted)
                    } else {
                        None
                    }
                });
                (addr, user, reason)
            } else {
                (None, None, None)
            };
        let has_unsaved_local_edits = self.wb.dirty;
        let source = members_ui::MemberSource {
            share_state,
            doc_uid: self.doc_uid,
            edits: self.doc_gen.wrapping_sub(self.doc.calc.silent_recalc_gen_bumps),
            instance: self.doc.instance_epoch,
            session: self.doc.collab.collab_session_epoch,
            path: detected_host_addr.as_ref().and(self.wb.path.as_ref()).cloned(),
            expected_room: self.wb.path.as_ref().zip(detected_host_addr.as_deref())
                .and_then(|(path, host)| self.doc.collab.observed_member_room(path, host)),
            host_handle: self.net.as_ref().filter(|n| n.hosting).map(|n| n.handle_id()),
        };
        let actions = members_ui::show(
            ctx,
            &mut members_ui::MembersWindowCtx {
                source,
                open: &mut self.dialogs.collab_chart_app.members_open,
                my_name: self.app.my_name.clone(),
                join_addr: &mut self.dialogs.collab_chart_app.join_addr,
                join_password: &mut self.dialogs.collab_chart_app.join_password,
                room_password: &mut self.doc.collab.room_password,
                auto_share: &mut self.doc.collab.auto_share,
                has_file_path: self.wb.path.is_some(),
                hosting,
                connected,
                show_home_join_card,
                home_joining,
                marked,
                auto_net,
                host_addr,
                share_secret,
                current_doc_name,
                remote_doc_name,
                join_err,
                protocol_notice,
                peers,
                detected_host_addr,
                detected_host_user,
                detected_host_reason,
                has_unsaved_local_edits,
            },
        );

        let mut do_join = false;
        let mut do_join_new_tab = false;
        for action in actions {
            match action {
                members_ui::MembersUiAction::SetStatus(msg) => {
                    self.status = msg;
                }
                members_ui::MembersUiAction::ToggleDirShare(en) => {
                    self.doc.collab.collab_ui_cache = None;
                    self.doc.collab.collab_ui_probe_rx = None;
                    self.doc.collab.collab_ui_probe_path = None;
                    if let Some(path) = self.wb.path.clone() {
                        session_lock::enqueue_set_dir_marked_shared(
                            self.doc_uid,
                            path,
                            en,
                            Some(ctx.clone()),
                        );
                        self.status = if en {
                            "正在标记为协作目录…".into()
                        } else {
                            "正在取消当前目录的协作共享标记…".into()
                        };
                    }
                }
                members_ui::MembersUiAction::ClearJoinError => {
                    self.dialogs.collab_chart_app.members_join_error = None;
                }
                members_ui::MembersUiAction::CancelHomeJoin => {
                    self.leave_session();
                    self.revert_pending_home_join(None);
                    self.status = "已取消加入协作".into();
                }
                members_ui::MembersUiAction::StartHost => {
                    self.request_start_host(false);
                }
                members_ui::MembersUiAction::PasteAndJoin => {
                    let clip = clipboard::clipboard_text();
                    if clip.trim().is_empty() {
                        let msg = "剪贴板为空，请先复制同事发来的共享链接或邀请消息".to_string();
                        self.set_status_warn(msg.clone());
                        self.dialogs.collab_chart_app.members_join_error = Some(msg);
                    } else {
                        self.dialogs.collab_chart_app.join_addr = clip;
                        do_join = true;
                    }
                }
                members_ui::MembersUiAction::PasteAndJoinInNewTab => {
                    let clip = clipboard::clipboard_text();
                    if clip.trim().is_empty() {
                        let msg = "剪贴板为空，请先复制同事发来的共享链接或邀请消息".to_string();
                        self.set_status_warn(msg.clone());
                        self.dialogs.collab_chart_app.members_join_error = Some(msg);
                    } else {
                        self.dialogs.collab_chart_app.join_addr = clip;
                        do_join_new_tab = true;
                    }
                }
                members_ui::MembersUiAction::OpenNewWindow => match collab_session::spawn_new_window() {
                    Ok(()) => self.status = "已启动新的独立窗口".into(),
                    Err(e) => self.set_status_warn(e),
                },
                members_ui::MembersUiAction::ClosedWhileHomeJoining => {
                    self.leave_session();
                    self.revert_pending_home_join(None);
                }
                members_ui::MembersUiAction::JoinShared => {
                    do_join = true;
                }
                members_ui::MembersUiAction::JoinSharedInNewTab => {
                    do_join_new_tab = true;
                }
                members_ui::MembersUiAction::JoinDetectedHostClean(addr) => {
                    self.join_detected_host_clean(addr);
                }
                members_ui::MembersUiAction::SaveCopyAndJoinDetectedHost(addr) => {
                    self.dialogs.collab_chart_app.members_open = false;
                    self.save_copy_and_join_host(addr);
                }
                members_ui::MembersUiAction::DiscardLocalAndJoinDetectedHost(addr) => {
                    self.dialogs.collab_chart_app.members_open = false;
                    self.discard_local_edits_and_join_host(addr);
                }
                members_ui::MembersUiAction::SaveAsCopy => {
                    self.dialogs.collab_chart_app.members_open = false;
                    self.save(true);
                }
                members_ui::MembersUiAction::LeaveSession => {
                    self.leave_session_when_saved();
                }
                members_ui::MembersUiAction::PromoteHost => {
                    if self.can_take_over_room() {
                        self.promote_to_host();
                    }
                }
                members_ui::MembersUiAction::SaveStandaloneCopy => {
                    self.dialogs.collab_chart_app.members_open = false;
                    doc_io::save::save_standalone_copy(self);
                }
                members_ui::MembersUiAction::RequestHostSave => self.save_shared_original_from_panel(),
                members_ui::MembersUiAction::OpenFirewallPort => {
                    self.open_firewall_port();
                }
                members_ui::MembersUiAction::CheckUpdate => {
                    self.check_update();
                }
                members_ui::MembersUiAction::UpdateDisplayName(new_name) => {
                    let _ = self.apply_display_name(&new_name);
                }
                members_ui::MembersUiAction::JumpToCell {
                    sheet_idx: sh,
                    row: r,
                    col: c,
                } => {
                    if sh >= self.wb.sheets.len() || self.sel_blocked_on(sh, r, c) {
                        self.block_selection();
                        continue;
                    }
                    if sh != self.sheet_idx && !self.switch_sheet_view(sh) {
                        continue;
                    }
                    self.sel = (r, c);
                    self.sel_end = (r, c);
                    self.ensure_visible();
                    self.status = format!("已定位到 {}", cell_name(r, c));
                }
            }
        }
        if do_join_new_tab {
            self.request_join_shared_in_new_tab();
        } else if do_join {
            self.request_join_shared();
        }
    }

    /// 条件格式管理器：看规则、调顺序、删除、定位
    /// 按当前块/规则的先后重新编号 priority（1 起）。只在用户显式调序/删除后调用，
    /// 打开文件时不重排，保证 Excel 给的 priority 原样往返。
    fn renumber_cf_sheet(cf: &mut sheetcore::cf::CfSheet) {
        let mut p = 1u32;
        for b in cf.blocks.iter_mut() {
            for r in b.rules.iter_mut() {
                r.priority = p;
                p += 1;
            }
        }
    }

    fn renumber_cf(&mut self) {
        Self::renumber_cf_sheet(&mut self.wb.sheet_mut(self.sheet_idx).cf);
    }

    /// 统一条件格式写事务：权限校验 + 协作事务同步（Gen 3 `ConditionalPastePatch`）+ MetaEdit 撤销记录 + 脏标记 + 缓存失效。
    pub(crate) fn mutate_cf<F>(&mut self, label: &str, f: F) -> bool
    where
        F: FnOnce(&mut sheetcore::cf::CfSheet) -> bool,
    {
        if self.waiting_for_shared_snapshot()
            || self.prot_denied(sheetcore::protection::ProtOp::FormatCells, label)
        {
            return false;
        }
        let in_collab = self.net.is_some() || self.doc.collab.room_lost;
        if self.doc.collab.room_lost {
            self.set_status_warn("协作连接已断开，请重连后再修改条件格式");
            return false;
        }
        let can_sync_cf = self
            .net
            .as_ref()
            .is_some_and(net::Net::supports_conditional_paste);
        if in_collab && !can_sync_cf {
            self.set_status_warn("当前协作连接暂不支持同步条件格式，请更新协作端或另存为独立文件后再修改");
            return false;
        }
        let room_original = if in_collab && can_sync_cf {
            self.room_paste_original(true)
        } else {
            None
        };
        let si = self.sheet_idx;
        let before = self.wb.sheet(si).cf.clone();
        let changed = {
            let sh = self.wb.sheet_mut(si);
            let ok = f(&mut sh.cf) && sh.cf != before;
            if ok {
                sh.cf_dirty = true;
                sh.bump_display_style_revision();
            }
            ok
        };
        if !changed {
            return false;
        }
        if let Some(original) = room_original {
            return self.submit_room_paste(original, false, false);
        }
        let after = self.wb.sheet(si).cf.clone();
        self.commit_meta_tx(
            label,
            (si, self.sel.0, self.sel.1),
            sheetcore::undo::MetaEdit {
                sheet: si,
                cf: Some((before, after)),
                ..Default::default()
            },
            sheetcore::tx::RecalcScope::None,
            false,
            Vec::new(),
        );
        self.invalidate_render_caches_with(crate::grid_render_cache::RenderCacheInvalidation::CF);
        true
    }

    /// UI-30：把旧菜单里的快捷规则原样放进窗口（规则数/数据条/图标集/色阶都在这里）
    fn cf_quick_window(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::cf_quick_window(self, ctx);
    }

    /// UI-30：数据验证快捷菜单（圈释无效、清除验证等）
    fn dv_quick_window(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::dv_quick_window(self, ctx);
    }

    fn cf_manager(&mut self, ctx: &egui::Context) {
        if !self.dialogs.cell_sheet.cf_mgr {
            return;
        }
        let tr = crate::i18n::pick;
        let en = crate::i18n::is_en();
        let sel_rects = self.sel_rects();
        let sheet_idx = self.sheet_idx;
        let doc_uid = self.doc_uid;
        let wb_epoch = self.workspace.wb_epoch;
        let doc_gen = self.doc_gen;
        let sh = self.wb.sheet(sheet_idx);
        let sh_id = sh.identity;
        let actions = data_dialogs_ui::show_cf_manager(
            ctx,
            &mut data_dialogs_ui::CfManagerCtx {
                rule_dlg_open: self.dialogs.cell_sheet.cf_rule_dlg.is_some(),
                open: &mut self.dialogs.cell_sheet.cf_mgr,
                doc_uid,
                wb_epoch,
                doc_gen,
                sheet_id: sh_id,
                sheet_idx,
                sheet_name: &sh.name,
                all_sheets: &self.wb.sheets,
                sel_rects: &sel_rects,
                blocks: &sh.cf.blocks,
                dxfs: &sh.cf.dxfs,
                unknown_ext: sh.cf.unknown_ext,
                dxf_unsupported: sh.cf.dxf_unsupported,
            },
        );
        for action in actions {
            match action {
                data_dialogs_ui::CfManagerAction::SwitchSheet(idx) => {
                    if idx < self.wb.sheets.len() && idx != self.sheet_idx {
                        let _ = self.switch_sheet_view(idx);
                    }
                }
                data_dialogs_ui::CfManagerAction::NewRule => self.open_cf_new_rule_dlg(),
                data_dialogs_ui::CfManagerAction::ClearSelection => {
                    let _ = self.clear_cf();
                }
                data_dialogs_ui::CfManagerAction::ClearAll => self.apply_cf_preset("CfClearSheet"),
                data_dialogs_ui::CfManagerAction::EditRule { members } => {
                    self.open_cf_edit_rule_group_dlg(&members);
                }
                data_dialogs_ui::CfManagerAction::DuplicateRule { members } => {
                    let mut created = None;
                    let sh_name = self.wb.sheet(self.sheet_idx).name.clone();
                    if self.mutate_cf(
                        tr("复制条件格式规则", "Duplicate Conditional Formatting Rule"),
                        |cf| {
                            created = data_dialogs_ui::duplicate_cf_rule_group_in_sheet(
                                cf,
                                &members,
                                &sh_name,
                            );
                            created.is_some()
                        },
                    ) {
                        data_dialogs_ui::set_cf_manager_selected(ctx, sh_id, created);
                        if self.net.is_none() {
                            self.status = tr(
                                "已复制一条条件格式规则",
                                "Duplicated conditional formatting rule",
                            )
                            .into();
                        }
                    }
                }
                data_dialogs_ui::CfManagerAction::ToggleStop { members, stop } => {
                    if self.mutate_cf(
                        tr("切换条件格式命中即停", "Toggle Conditional Formatting Stop If True"),
                        |cf| data_dialogs_ui::toggle_cf_rule_group_stop_in_sheet(cf, &members, stop),
                    ) && self.net.is_none()
                    {
                        self.status = if stop {
                            tr("已开启「命中即停」", "Enabled Stop If True").into()
                        } else {
                            tr("已关闭「命中即停」", "Disabled Stop If True").into()
                        };
                    }
                }
                data_dialogs_ui::CfManagerAction::ApplyRanges(edits) => {
                    let mut parsed_edits = Vec::with_capacity(edits.len());
                    let mut bad = false;
                    for e in &edits {
                        let parsed = data_dialogs_ui::parse_cf_sqref_input(&e.sqref);
                        if parsed.is_empty() {
                            bad = true;
                            break;
                        }
                        parsed_edits.push((e.members.clone(), parsed));
                    }
                    if bad || parsed_edits.is_empty() {
                        self.status = tr(
                            "条件格式区域无效，请使用 A1:B10 或 ∪/逗号/空格分隔多区域",
                            "Invalid conditional formatting range. Use A1:B10 or union ranges.",
                        )
                        .into();
                    } else {
                        let mut next_sel = None;
                        let sh_name = self.wb.sheet(self.sheet_idx).name.clone();
                        if self.mutate_cf(
                            tr("修改条件格式区域", "Update Conditional Formatting Range"),
                            |cf| {
                                let (changed, pos) =
                                    data_dialogs_ui::apply_cf_rule_group_ranges_in_sheet(
                                        cf,
                                        &parsed_edits,
                                        &sh_name,
                                    );
                                next_sel = pos;
                                changed
                            },
                        ) {
                            data_dialogs_ui::cf_ranges_applied(ctx, sh_id, next_sel, &edits);
                            if self.net.is_none() {
                                self.status = if edits.len() == 1 {
                                    let pretty = data_dialogs_ui::format_cf_union_ranges(
                                        &parsed_edits[0].1,
                                    );
                                    if en {
                                        format!("Updated rule range to {pretty}")
                                    } else {
                                        format!("已更新规则区域为 {pretty}")
                                    }
                                } else if en {
                                    format!("Updated {} rule ranges", edits.len())
                                } else {
                                    format!("已更新 {} 条规则的应用区域", edits.len())
                                };
                            }
                        }
                    }
                }
                data_dialogs_ui::CfManagerAction::DeleteRule { members } => {
                    let mut next_sel = None;
                    if self.mutate_cf(
                        tr("删除条件格式规则", "Delete Conditional Formatting Rule"),
                        |cf| {
                            if let Some(sel) =
                                data_dialogs_ui::delete_cf_rule_group_in_sheet(cf, &members)
                            {
                                next_sel = sel;
                                true
                            } else {
                                false
                            }
                        },
                    ) {
                        data_dialogs_ui::set_cf_manager_selected(ctx, sh_id, next_sel);
                        if self.net.is_none() {
                            self.status = tr(
                                "已删除一条条件格式规则",
                                "Deleted conditional formatting rule",
                            )
                            .into();
                        }
                    }
                }
                data_dialogs_ui::CfManagerAction::ReorderRule {
                    from,
                    target,
                    move_up,
                } => {
                    let mut moved_to = None;
                    if self.mutate_cf(
                        tr("调整条件格式优先级", "Reorder Conditional Formatting Rule"),
                        |cf| {
                            moved_to = data_dialogs_ui::reorder_cf_rule_group_in_sheet(
                                cf, &from, &target, move_up,
                            );
                            moved_to.is_some()
                        },
                    ) {
                        data_dialogs_ui::set_cf_manager_selected(ctx, sh_id, moved_to);
                        if self.net.is_none() {
                            self.status = tr(
                                "已调整条件格式规则顺序",
                                "Updated conditional formatting rule order",
                            )
                            .into();
                        }
                    }
                }
                data_dialogs_ui::CfManagerAction::GotoRanges(ranges) => {
                    let (ranges, partial) = self.filter_selectable_rects(ranges);
                    if ranges.is_empty() {
                        self.block_selection();
                    } else if partial {
                        self.status = structural_ops::PARTIAL_SELECTION_MSG.into();
                    }
                    if let Some(&(r1, c1, r2, c2)) = ranges.first() {
                        self.sel = (r1, c1);
                        self.sel_end = (r2, c2);
                        self.doc.view.extra_sel = ranges[1..].to_vec();
                        self.doc.view.bump_extra_sel_rev();
                        self.ensure_visible();
                    }
                }
            }
        }
    }

    fn sort_warn_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.dialogs.data.sort_warn_dlg.take() else {
            return;
        };
        let sh = self.wb.sheet(self.sheet_idx);
        if dlg.owner != (self.doc_uid, sh.identity) {
            return;
        }
        match data_dialogs_ui::show_sort_warn_dialog(ctx, &mut dlg) {
            data_dialogs_ui::SortWarnDialogAction::Apply => self.apply_sort_warn(dlg),
            data_dialogs_ui::SortWarnDialogAction::KeepOpen => {
                self.dialogs.data.sort_warn_dlg = Some(dlg);
            }
            data_dialogs_ui::SortWarnDialogAction::Close => {}
        }
    }

    fn data_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.dialogs.data.data_dlg.take() else {
            return;
        };
        let sel_rect = self.sel_rect();
        if self.dialogs.data.split_confirm.requested().is_some_and(|p| !p.still_visible(self, &dlg)) {
            self.dialogs.data.split_confirm.clear();
        }
        let action = data_dialogs_ui::show_data_dialog(
            ctx,
            &mut data_dialogs_ui::DataDialogCtx {
                split_warning: self.dialogs.data.split_confirm.requested(),
                dlg: &mut dlg,
                wb: &self.wb,
                sheet_idx: self.sheet_idx,
                sel: self.sel,
                sel_rect,
            },
        );
        // An edit and a click may arrive in the same frame.
        if self.dialogs.data.split_confirm.requested().is_some_and(|p| p.options != dlg) {
            self.dialogs.data.split_confirm.clear();
        }
        match action {
            data_dialogs_ui::DataDialogAction::RunSort => self.run_sort(&dlg),
            data_dialogs_ui::DataDialogAction::RunSplit => {
                self.run_split(&dlg);
                if self.dialogs.data.split_confirm.requested().is_some() {
                    self.dialogs.data.data_dlg = Some(dlg);
                    ctx.request_repaint();
                }
            }
            data_dialogs_ui::DataDialogAction::KeepOpen => {
                self.dialogs.data.data_dlg = Some(dlg);
            }
            data_dialogs_ui::DataDialogAction::Close => self.dialogs.data.split_confirm.clear(),
        }
    }
    // ===== 查找替换（薄转发至独立窄接口模块 `find_replace`）=====
    fn search_opts(&self) -> sheetcore::search::SearchOpts {
        self.find.search_opts()
    }

    fn search_order(&self) -> sheetcore::search::SearchOrder {
        self.find.search_order()
    }

    fn current_sel_signature(&self) -> (usize, (u32, u32, u32, u32), Vec<(u32, u32, u32, u32)>) {
        (self.sheet_idx, self.sel_rect(), self.doc.view.extra_sel.clone())
    }

    #[cfg(test)]
    fn has_multi_cell_selection(&self) -> bool {
        find_replace::has_multi_cell_selection(
            &self.wb,
            self.sheet_idx,
            self.sel_rect(),
            &self.doc.view.extra_sel,
        )
    }

    fn sync_find_scope_with_grid_selection(&mut self) {
        let main = self.sel_rect();
        find_replace::sync_find_scope_with_grid_selection(
            &mut self.find,
            &mut self.find_jobs,
            &self.wb,
            self.sheet_idx,
            main,
            &self.doc.view.extra_sel,
        );
    }

    fn find_open_new_session(&mut self) {
        self.dialogs.cell_sheet.goto_dlg = None;
        let main = self.sel_rect();
        find_replace::open_new_session(
            &mut self.find,
            &mut self.find_jobs,
            &self.wb,
            self.sheet_idx,
            main,
            &self.doc.view.extra_sel,
        );
    }

    fn find_rects(&self) -> Vec<(u32, u32, u32, u32)> {
        self.find.active_rects(self.sel_rect(), &self.doc.view.extra_sel)
    }

    fn lock_find_rects(&mut self) {
        let main = self.sel_rect();
        self.find.lock_rects(main, &self.doc.view.extra_sel);
    }

    fn find_hits(&self) -> Vec<sheetcore::search::Hit> {
        self.compiled_search().all_hits(&self.wb, self.search_order())
    }

    fn start_scan(&mut self, purpose: u8) {
        if purpose == 0 {
            self.find_summary(true);
        } else {
            self.start_replace_scan();
        }
    }

    fn cancel_find_scan(&mut self) {
        let indexing_summary = self.indexing_find_summary();
        find_replace::cancel_find_scan(&mut self.find_jobs, indexing_summary, &mut self.status);
    }

    fn replace_current(&mut self) {
        find_replace::replace_current(self);
    }

    fn replace_all(&mut self) {
        find_replace::replace_all(self);
    }

    #[cfg(test)]
    fn replace_comment_text_at_opts(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        needle: &str,
        replace: &str,
        opts: &sheetcore::search::SearchOpts,
    ) -> Result<bool, String> {
        find_replace::replace_comment_text_at_opts(self, sheet, r, c, needle, replace, opts)
    }

    #[cfg(test)]
    fn find_hit_row_context(
        &self,
        sheet_idx: usize,
        row: u32,
        col: u32,
    ) -> (Option<String>, Option<String>) {
        find_replace::find_hit_row_context(&self.wb, sheet_idx, row, col)
    }

    // ===== 工作表 =====
    fn sheet_structure_unavailable_reason(&self) -> Option<&'static str> {
        structural_ops::sheet_structure_unavailable_reason(
            &self.wb,
            self.doc.collab.room_lost,
            self.net.as_ref().is_none_or(|n| n.supports_sheet_tab_tx()),
            self.tasks.open_rx.is_some(),
        )
    }

    pub(crate) fn pivot_new_sheet_unavailable_reason(&self) -> Option<&'static str> {
        structural_ops::pivot_new_sheet_unavailable_reason(&self.wb, self.tasks.open_rx.is_some())
    }

    fn can_change_sheets(&mut self) -> bool {
        structural_ops::can_change_sheets(self)
    }

    fn structural_updates(&self, sheet: usize, op: &sheetcore::structural::Structural) -> StructuralRecalc {
        recalc_sched::structural_updates(&self.wb, &self.doc.calc, &self.tasks, sheet, op)
    }

    fn recalc_after_structural(&mut self, updates: StructuralRecalc) {
        recalc_sched::recalc_after_structural(self, updates);
    }

    /// Choosing synchronous or background recalculation only reads per-sheet counts.
    fn recalc_all_and_deps_adaptive(&mut self) {
        recalc_sched::recalc_all_and_deps_adaptive(self);
    }

    fn finish_sheet_change(&mut self) {
        structural_ops::finish_sheet_change(self);
    }

    fn refresh_after_sheet_change(&mut self) {
        structural_ops::refresh_after_sheet_change(self);
    }

    fn set_sheet_name(&mut self, idx: usize, name: &str) -> bool {
        structural_ops::set_sheet_name(self, idx, name)
    }

    fn add_sheet(&mut self) {
        structural_ops::add_sheet(self);
    }

    fn insert_sheet_after(&mut self, after_idx: usize) {
        structural_ops::insert_sheet_after(self, after_idx);
    }

    fn delete_sheet(&mut self, idx: usize) {
        structural_ops::delete_sheet(self, idx);
    }

    #[allow(dead_code)]
    fn delete_sheet_immediate(&mut self, idx: usize) {
        structural_ops::delete_sheet_immediate(self, idx);
    }

    fn confirm_delete_sheet(&mut self) -> bool {
        structural_ops::confirm_delete_sheet(self)
    }

    fn cancel_delete_sheet(&mut self) {
        structural_ops::cancel_delete_sheet(self);
    }

    pub(crate) fn resolve_merge_pending(
        &mut self,
        choice: small_dialogs::workspace_info::MergeConfirmChoice,
    ) -> bool {
        cell_edit_ops::resolve_merge_pending(self, choice)
    }

    fn move_sheet(&mut self, idx: usize, delta: i32) {
        structural_ops::move_sheet(self, idx, delta);
    }

    fn swap_sheet_positions(&mut self, from: usize, to: usize) -> bool {
        structural_ops::swap_sheet_positions(self, from, to)
    }

    /// 网格的文件快捷键（含 Ctrl+Shift+Z）与命令表使用相同的按下事件。
    fn handle_file_shortcuts(&mut self, ctx: &egui::Context) -> bool {
        if self.editing.is_some() {
            return false; // 编辑态交给 TextEdit 自己处理文本级撤销
        }
        let hit = ctx.input(|input| {
            key_dispatch::key_presses(input).find(|&(_, key, modifiers)| {
                key_dispatch::KeyFrameSnapshot::has_ctrl(modifiers)
                    && !modifiers.alt
                    && (matches!(key, Key::S | Key::Z) || (key == Key::Y && !modifiers.shift))
            })
        });
        match hit {
            Some((_, Key::S, m)) => self.save(m.shift),
            Some((_, Key::Z, m)) => self.do_undo(m.shift),
            Some((_, Key::Y, _)) if self.undo.can_redo() => self.do_undo(true),
            Some((_, Key::Y, _)) => self.repeat_last_action(ctx),
            _ => return false,
        }
        true
    }

    /// Record F4 only after a real number-format transaction. A filtered
    /// selection or an unchanged style leaves the previous repeat operation alone.
    fn apply_repeatable_number_format(&mut self, format: String) -> bool {
        if !self.finish_edit_for_selection_command() {
            return false;
        }
        let before = self.undo.top_undo_id();
        if !cell_edit_ops::apply_style_uniform(self, |style| style.format.clone_from(&format))
            || self.undo.top_undo_id() == before
        {
            return false;
        }
        self.set_repeat_action(RepeatAction::NumberFormat(format));
        true
    }

    /// 登记「上一步可重复操作」并绑定当前 `doc_gen`：一旦后续发生了未登记的编辑使 `doc_gen` 推进，
    /// 旧动作自动失效，杜绝 F4/Ctrl+Y 错把更早的清除等破坏性操作重演一遍。
    pub(crate) fn set_repeat_action(&mut self, act: RepeatAction) {
        self.editor.last_repeat_action = Some((self.doc_gen, act));
    }

    /// F4 / Ctrl+Y（重做栈为空时）：重复上一步操作（Excel 同款）。
    fn repeat_last_action(&mut self, ctx: &egui::Context) {
        let Some((saved_gen, act)) = self.editor.last_repeat_action.clone() else {
            self.status = "没有可重复的操作".into();
            return;
        };
        if saved_gen != self.doc_gen {
            self.editor.last_repeat_action = None;
            self.status = "上一步操作不可重复".into();
            return;
        }
        match act {
            RepeatAction::Clear(part) => self.clear_rects(part),
            RepeatAction::FillDown => self.fill_cmd(true),
            RepeatAction::FillRight => self.fill_cmd(false),
            RepeatAction::FillUp => self.fill_up(),
            RepeatAction::FillLeft => self.fill_left(),
            RepeatAction::InsertAxis(command) => self.ctx_menu_run(command, 0, ctx),
            RepeatAction::InsertRows => self.ctx_menu_run(CtxAct::InsertRows, 0, ctx),
            RepeatAction::DeleteRows => self.ctx_menu_run(CtxAct::DeleteRows, 0, ctx),
            RepeatAction::InsertCols => self.ctx_menu_run(CtxAct::InsertCols, 0, ctx),
            RepeatAction::DeleteCols => self.ctx_menu_run(CtxAct::DeleteCols, 0, ctx),
            RepeatAction::MergeCells { on, center } => {
                let command = if center {
                    cell_edit_ops::MergeRequest::Center
                } else {
                    on.into()
                };
                cell_edit_ops::toggle_merge(self, command);
            }
            RepeatAction::MergeAcross => self.merge_across(),
            RepeatAction::MergeContents => self.merge_contents(),
            RepeatAction::UnmergeFill => self.unmerge_and_fill(),
            RepeatAction::NumberFormat(fmt) => {
                self.apply_repeatable_number_format(fmt);
            }
            RepeatAction::ToggleBold => self.ribbon_action("Bold", ctx),
            RepeatAction::ToggleItalic => self.ribbon_action("Italic", ctx),
            RepeatAction::ToggleUnderline => self.ribbon_action("Underline", ctx),
            RepeatAction::ToggleStrike => self.ribbon_action("StrikeThrough", ctx),
            RepeatAction::ToggleWrap => self.ribbon_action("WrapText", ctx),
            RepeatAction::FillColor(col) => {
                self.apply_style(move |s| {
                    s.fill = col;
                    s.fill_pattern = Some(sheetcore::style_ext::SimpleFillPattern::CLEAR);
                });
                self.set_repeat_action(RepeatAction::FillColor(col));
            }
            RepeatAction::FontColor(col) => {
                self.apply_style(move |s| s.color = col);
                self.set_repeat_action(RepeatAction::FontColor(col));
            }
            RepeatAction::FontName(font) => {
                ribbon::ui::CompactRibbonHost::compact_set_font(self, font);
            }
            RepeatAction::FontSize(size) => {
                ribbon::ui::CompactRibbonHost::compact_set_font_size(self, size);
            }
            RepeatAction::FormatDialog(patch) => {
                let _ = cell_edit_ops::apply_format_dialog_patch(self, &patch);
            }
            RepeatAction::RibbonCmd(cmd) => self.ribbon_action(&cmd, ctx),
            RepeatAction::CommitText(txt) => {
                self.begin_edit(Some(txt));
                if self.editing.is_some() {
                    self.commit_edit(None);
                }
            }
            RepeatAction::CommitFillSelection(txt) => {
                self.begin_edit(Some(txt));
                if self.editing.is_some() {
                    self.commit_edit_fill_selection();
                }
            }
        }
    }

    fn do_undo(&mut self, redo: bool) {
        if !self.undo_meets_long_edit(redo) && !self.undo_waits_for_pivot(redo, None) {
            self.do_undo_now(redo);
        }
    }

    pub(crate) fn do_undo_now(&mut self, redo: bool) {
        let before = self.undo.depth();
        let touches_media = self.undo.next_touches_media(redo);
        structural_ops::do_undo(self, redo);
        if touches_media && self.undo.depth() != before {
            self.caches.img_cache.forget_document(self.doc_uid);
        }
    }

    /// 连续撤销或重做指定步数（供 QAT 历史下拉菜单一键回退多步）
    fn apply_undo_steps(&mut self, redo: bool, count: usize) -> usize {
        if self.undo_meets_long_edit(redo) || self.undo_waits_for_pivot(redo, Some(count)) {
            return 0;
        }
        self.apply_undo_steps_now(redo, count)
    }

    pub(crate) fn apply_undo_steps_now(&mut self, redo: bool, count: usize) -> usize {
        let applied = structural_ops::apply_undo_steps(self, redo, count);
        if applied > 0 {
            self.caches.img_cache.forget_document(self.doc_uid);
        }
        applied
    }

    /// True when the complete entry (or offline atomic undo group) was applied without a conflict.
    fn apply_undo(&mut self, redo: bool) -> bool {
        self.settle_pivot_refresh_before_undo();
        structural_ops::apply_undo_atomic(self, redo)
    }

    pub(crate) fn apply_undo_single(&mut self, redo: bool) -> bool {
        self.settle_pivot_refresh_before_undo();
        structural_ops::apply_undo(self, redo)
    }

    /// 复制工作表：插到原表后面，名字自动去重
    fn duplicate_sheet(&mut self, i: usize) {
        structural_ops::duplicate_sheet(self, i);
    }

    /// 已用区域的右下角
    fn used_end(&self) -> (u32, u32) {
        structural_ops::used_end(&self.wb, self.sheet_idx)
    }

    /// Ctrl+方向：沿方向跳过空白，停在连续数据块的边缘（Excel 语义，跳过隐藏行列且无 4096 行截断）
    fn jump_edge(&self, dr: i64, dc: i64) -> (u32, u32) {
        self.jump_edge_from(self.sel, dr, dc)
    }

    /// 从任意起点 `(r, c)` 执行 Ctrl+方向跳边（支持 Ctrl+Shift+方向从 `sel_end` 扩选）。
    fn jump_edge_from(&self, from: (u32, u32), dr: i64, dc: i64) -> (u32, u32) {
        let (cols, rows) = self.view_axes();
        structural_ops::jump_edge_from(&self.wb, self.sheet_idx, &cols, &rows, from, dr, dc)
    }

    /// 打开单元格格式对话框，先读选区左上角的样式
    fn open_format_dialog(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        cell_edit_ops::open_format_dialog(self);
    }

    /// 打开单元格格式对话框并切到指定页签（0=数字，1=对齐，2=字体，3=边框，4=填充，5=保护）
    pub(crate) fn open_format_dialog_on_tab(&mut self, tab: u8) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        cell_edit_ops::open_format_dialog_on_tab(self, tab);
    }

    /// 打开单元格格式对话框并直接切到指定的数字分类（如 `2`=货币、`3`=会计专用）。
    pub(crate) fn open_format_dialog_on_cat(&mut self, cat: u8) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        cell_edit_ops::open_format_dialog_on_cat(self, cat);
    }

    /// 格式对话框的“当前值”预览：用活动格真实值和草稿格式渲染。
    #[allow(dead_code)]
    fn format_dialog_preview(&self) -> String {
        cell_edit_ops::format_dialog_preview(
            &self.wb,
            self.sheet_idx,
            self.sel,
            &self.dialogs.format.fmt_state.format,
        )
    }

    /// 取消格式对话框：草稿只存在于 `fmt_state`，不碰文档/撤销/脏标记。
    fn cancel_format_dialog(&mut self) {
        cell_edit_ops::cancel_format_dialog(&mut self.dialogs.format);
    }

    /// 提交格式对话框：只覆盖用户改过的字段；未改直接确定不产生事务。
    fn apply_format_dialog(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        cell_edit_ops::apply_format_dialog(self);
    }

    /// 名称管理器：名称是否是保留的单元格地址（A1、$A$1、R1C1、R、C）。
    fn reserved_cell_name(name: &str) -> bool {
        let n = name.trim();
        if n.is_empty() {
            return true;
        }
        let up = n.to_ascii_uppercase();
        if up == "R" || up == "C" {
            return true;
        }
        if sheetcore::sparse::parse_ref(&n.replace('$', "")).is_some() {
            return true;
        }
        let Some(rest) = up.strip_prefix('R') else {
            return false;
        };
        let Some((row, col)) = rest.split_once('C') else {
            return false;
        };
        !row.is_empty()
            && !col.is_empty()
            && row.bytes().all(|b| b.is_ascii_digit())
            && col.bytes().all(|b| b.is_ascii_digit())
    }

    fn valid_defined_name(name: &str) -> bool {
        let n = name.trim();
        n.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
            && n.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.')
            && !Self::reserved_cell_name(n)
    }

    /// 名称引用：单格/区域（可带表名）或 `={...}` 常量/`=公式(...)`。
    /// 明显错误的引用（如 `Sheet1!A1:`、`BOGUS`）不能静默保存。
    fn valid_name_refers(&self, raw: &str) -> bool {
        let s = raw.trim();
        if s.is_empty() {
            return false;
        }
        let body = s.strip_prefix('=').map(str::trim).unwrap_or(s);
        if s.starts_with('=') && (body.starts_with('{') || body.contains('(') || body.parse::<f64>().is_ok()) {
            return sheetcore::formula::parse(body).is_ok();
        }
        let range_part = if let Some((sheet, range)) =
            crate::small_dialogs::cell_sheet::split_dv_sheet_ref(body)
        {
            let name = sheet.trim();
            let quoted = name.strip_prefix('\'').and_then(|s| s.strip_suffix('\''))
                .map(|s| s.replace("''", "'"));
            if !self.wb.sheets.iter().any(|sh| sh.name.eq_ignore_ascii_case(quoted.as_deref().unwrap_or(name))) {
                return false;
            }
            range
        } else {
            body
        };
        let clean = range_part.replace('$', "");
        let mut pieces = clean.split(':');
        let first = pieces.next();
        let second = pieces.next();
        let extra = pieces.next();
        let a = first.and_then(sheetcore::sparse::parse_ref);
        let b = match second {
            Some(s) => sheetcore::sparse::parse_ref(s),
            None => a,
        };
        extra.is_none() && a.is_some() && b.is_some()
    }

    /// 解析 R1C1 绝对单元格引用（如 `R5C3` -> `(4, 2)`，大小写不敏感）。
    fn parse_r1c1_ref(tok: &str) -> Option<(u32, u32)> {
        let up = tok.trim().to_ascii_uppercase();
        let rest = up.strip_prefix('R')?;
        let (r_str, c_str) = rest.split_once('C')?;
        if r_str.is_empty()
            || c_str.is_empty()
            || !r_str.bytes().all(|b| b.is_ascii_digit())
            || !c_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let r1: u32 = r_str.parse().ok()?;
        let c1: u32 = c_str.parse().ok()?;
        if (1..=1_048_576).contains(&r1) && (1..=16_384).contains(&c1) {
            Some((r1 - 1, c1 - 1))
        } else {
            None
        }
    }

    /// 解析名称框或定义名称目标：`Sheet2!$A$1:$C$5`、`'My Sheet'!B2`、`$A$1`、`A:C`、`1:5`、`R5C3:R8C6`。
    fn parse_goto_target(&self, raw: &str) -> Option<(Option<usize>, (u32, u32), (u32, u32))> {
        let body = raw.trim().trim_start_matches('=').trim();
        if body.is_empty() {
            return None;
        }
        let (sheet_idx, range_part) = if let Some((s, r)) = body.rsplit_once('!') {
            let nm = s.trim();
            let unquoted = if nm.starts_with('\'') && nm.ends_with('\'') && nm.len() >= 2 {
                nm[1..nm.len() - 1].replace("''", "'")
            } else {
                nm.to_string()
            };
            let idx = self
                .wb
                .sheets
                .iter()
                .position(|sh| sh.name.eq_ignore_ascii_case(&unquoted))?;
            (Some(idx), r.trim())
        } else {
            (None, body)
        };
        let clean: String = range_part
            .chars()
            .filter(|&ch| ch != '$' && !ch.is_whitespace())
            .collect();
        if clean.is_empty() {
            return None;
        }
        let parse_col_only = |tok: &str| -> Option<u32> {
            if tok.is_empty() || tok.len() > 3 || !tok.bytes().all(|b| b.is_ascii_alphabetic()) {
                return None;
            }
            let (r, c) = sheetcore::sparse::parse_ref(&format!("{}1", tok.to_ascii_uppercase()))?;
            (r == 0 && c < 16_384).then_some(c)
        };
        let parse_row_only = |tok: &str| -> Option<u32> {
            if tok.is_empty() || tok.len() > 7 || !tok.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let r1: u32 = tok.parse().ok()?;
            (1..=1_048_576).contains(&r1).then(|| r1 - 1)
        };
        let parse_cell = |tok: &str| -> Option<(u32, u32)> {
            sheetcore::sparse::parse_ref(tok).or_else(|| Self::parse_r1c1_ref(tok))
        };
        let up = clean.to_ascii_uppercase();
        let parts: Vec<&str> = up.split(':').collect();
        if parts.len() == 2 {
            if let (Some(a), Some(b)) = (parse_cell(parts[0]), parse_cell(parts[1])) {
                return Some((sheet_idx, a, b));
            }
            if let (Some(c1), Some(c2)) = (parse_col_only(parts[0]), parse_col_only(parts[1])) {
                return Some((sheet_idx, (0, c1.min(c2)), (1_048_575, c1.max(c2))));
            }
            if let (Some(r1), Some(r2)) = (parse_row_only(parts[0]), parse_row_only(parts[1])) {
                return Some((sheet_idx, (r1.min(r2), 0), (r1.max(r2), 16_383)));
            }
            return None;
        }
        if parts.len() == 1 {
            if let Some(a) = parse_cell(parts[0]) {
                return Some((sheet_idx, a, a));
            }
        }
        None
    }

    /// 拆解逗号（中/英文）分隔的多区域引用，例如 `A1:B5,D1:E5` 或 `'表 1'!A1,'表 1'!C3`。
    fn split_goto_segments(raw: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut in_quote = false;
        let mut start = 0usize;
        for (idx, ch) in raw.char_indices() {
            if ch == '\'' {
                in_quote = !in_quote;
            } else if !in_quote && matches!(ch, ',' | '，') {
                let seg = raw[start..idx].trim();
                if !seg.is_empty() {
                    out.push(seg);
                }
                start = idx + ch.len_utf8();
            }
        }
        let tail = raw[start..].trim();
        if !tail.is_empty() {
            out.push(tail);
        }
        out
    }

    /// 解析单区域或逗号分隔的多重区域引用，全部落到同一目标工作表时返回 `(Option<sheet_idx>, Vec<((r1,c1),(r2,c2))>)`。
    fn parse_goto_targets(
        &self,
        raw: &str,
    ) -> Option<(Option<usize>, Vec<((u32, u32), (u32, u32))>)> {
        let body = raw.trim().trim_start_matches('=').trim();
        if body.is_empty() {
            return None;
        }
        let segs = Self::split_goto_segments(body);
        if segs.is_empty() {
            return None;
        }
        let mut target_sheet: Option<usize> = None;
        let mut ranges = Vec::with_capacity(segs.len());
        for seg in segs {
            let (sh, a, b) = self.parse_goto_target(seg)?;
            if let Some(s) = sh {
                if let Some(prev) = target_sheet {
                    if prev != s {
                        return None;
                    }
                } else {
                    target_sheet = Some(s);
                }
            }
            ranges.push((a, b));
        }
        Some((target_sheet, ranges))
    }

    /// 记录一次跳转前的位置到 `goto_history`，供 `F5 / Ctrl+G` 回车返回原位。
    pub(crate) fn push_goto_history(&mut self, si: usize, r: u32, c: u32) {
        let Some(sheet) = self.wb.sheets.get(si) else { return };
        let location = (sheet.identity, r, c);
        if self.doc.analysis.goto_history.last() == Some(&location) {
            return;
        }
        self.doc.analysis.goto_history.push(location);
        if self.doc.analysis.goto_history.len() > 32 {
            self.doc.analysis.goto_history.remove(0);
        }
    }

    /// 应用一组定位目标区域（支持跨表与多重选区），跳转前写入 `goto_history`。
    fn apply_goto_ranges(
        &mut self,
        sheet_opt: Option<usize>,
        ranges: &[((u32, u32), (u32, u32))],
    ) -> Result<(), String> {
        let Some(&(first_a, first_b)) = ranges.first() else {
            return Err("引用位置为空".into());
        };
        let target_si = sheet_opt.unwrap_or(self.sheet_idx);
        if target_si >= self.wb.sheets.len()
            || (sheet_opt.is_some() && target_si != self.sheet_idx && self.wb.sheet(target_si).is_hidden())
        {
            return Err("目标工作表已隐藏或不可访问".into());
        }
        for &(a, b) in ranges {
            if self.rect_sel_blocked_on(target_si, a, b) {
                self.block_selection();
                return Err(self.status.clone());
            }
        }
        if !self.finish_edit_for_sheet_command() {
            return Err(self.status.clone());
        }
        let prev = (self.sheet_idx, self.sel.0, self.sel.1);
        if target_si != self.sheet_idx && !self.switch_sheet_view(target_si) {
            return Err("目标工作表已隐藏或不可访问".into());
        }
        self.clear_canvas_focus();
        if prev != (self.sheet_idx, first_a.0, first_a.1) {
            self.push_goto_history(prev.0, prev.1, prev.2);
        }
        // 解析失败、受保护或新建名称均须保留 Tab / Enter 导航前的完整选区。
        self.interaction.nav_rect = None;
        self.sel = first_a;
        self.sel_end = first_b;
        self.doc.view.extra_sel = ranges
            .iter()
            .skip(1)
            .map(|&(a, b)| (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1)))
            .collect();
        self.doc.view.bump_extra_sel_rev();
        self.ensure_visible();
        Ok(())
    }

    /// 按名称文本解析定义名称：支持工作表限定形式（`Sheet2!LocalName` / `'My Sheet'!LocalName`），
    /// 未限定时当前表局部名称优先，其次工作簿全局名称。
    fn resolve_defined_name_for_goto(&self, text: &str) -> Option<(Option<usize>, String)> {
        if let Some((s, npart)) = text.rsplit_once('!') {
            let nm = s.trim();
            let unquoted = if nm.starts_with('\'') && nm.ends_with('\'') && nm.len() >= 2 {
                nm[1..nm.len() - 1].replace("''", "'")
            } else {
                nm.to_string()
            };
            let npart = npart.trim();
            if npart.is_empty() {
                return None;
            }
            let target_si = self
                .wb
                .sheets
                .iter()
                .position(|sh| sh.name.eq_ignore_ascii_case(&unquoted))?;
            return self
                .wb
                .names
                .iter()
                .find(|(n, sh, _)| *sh == Some(target_si) && n.eq_ignore_ascii_case(npart))
                .map(|(_, sh, body)| (*sh, body.clone()));
        }
        let mut global = None;
        for (n, sh, body) in self.wb.names.iter() {
            if !n.eq_ignore_ascii_case(text) {
                continue;
            }
            match *sh {
                Some(si) if si == self.sheet_idx => return Some((*sh, body.clone())),
                Some(_) => {}
                None => global = Some((*sh, body.clone())),
            }
        }
        global
    }

    /// 定位对话框专属跳转：支持单格/区域/多区域（逗号分隔）/R1C1/跨表/已定义名称（含跨表局部名称）/表格名；
    /// 不会把拼写错误静默当成“新建定义名称”。
    pub(crate) fn goto_ref_from_dialog(&mut self, raw: &str) -> Result<(), String> {
        let text = raw.trim().to_string();
        if text.is_empty() {
            return Err("请输入引用位置、名称或表名".into());
        }
        if !self.finish_edit_for_sheet_command() {
            return Err("当前编辑尚未完成或定位的工作表已切换".into());
        }
        if let Some((sheet_opt, ranges)) = self.parse_goto_targets(&text) {
            self.apply_goto_ranges(sheet_opt, &ranges)?;
            self.status = if ranges.len() > 1 {
                format!("已定位到 {} 块区域（{}）", ranges.len(), text)
            } else {
                format!("已定位到 {text}")
            };
            return Ok(());
        }
        if let Some((sh, body)) = self.resolve_defined_name_for_goto(&text) {
            if let Some((sheet_opt, ranges)) = self.parse_goto_targets(&name_reference_targets(&body)) {
                self.apply_goto_ranges(sheet_opt.or(sh), &ranges)?;
                self.status = format!("已定位到名称「{text}」");
                return Ok(());
            }
            return Err(format!("名称「{text}」指向常量或公式（{body}），无法直接定位区域"));
        }
        // 工作簿表格对象名（ListObject，如 Table1 / 表1）
        let table_hit = self.wb.sheets.iter().enumerate().find_map(|(si, sh)| {
            sh.tables
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(&text) || t.display.eq_ignore_ascii_case(&text))
                .map(|tb| (si, tb.range, tb.name.clone()))
        });
        if let Some((si, (r1, c1, r2, c2), tname)) = table_hit {
            self.apply_goto_ranges(Some(si), &[((r1, c1), (r2, c2))])?;
            self.status = format!("已定位到表格「{tname}」");
            return Ok(());
        }
        Err(format!("引用位置无效或找不到名称「{text}」"))
    }

    /// 若当前选区恰好等于某个已定义名称（本表局部优先于工作簿全局），返回该名称供名称框反显。
    fn matching_defined_name_for_sel(&self) -> Option<String> {
        if self.wb.names.is_empty() {
            return None;
        }
        let cur = self.sel_rect();
        let key: NameBoxMatchKey = (
            self.doc_uid,
            self.workspace.wb_epoch,
            self.doc_gen,
            self.sheet_idx,
            self.wb.names.len(),
        );
        let mut cache = self.caches.name_box_match_cache.borrow_mut();
        if let Some(cached) = cache.as_mut() {
            if cached.key == key {
                return cached.by_rect.get(&cur).cloned();
            }
            if (cached.key.0, cached.key.1, cached.key.3) == (key.0, key.1, key.3)
                && cached.source == self.name_box_source()
            {
                cached.key = key;
                return cached.by_rect.get(&cur).cloned();
            }
        }
        let mut by_rect = HashMap::new();
        // Names of this sheet win over workbook names; within a scope the first one wins.
        for local in [true, false] {
            for (n, sh, body) in frame_pipeline::name_box_definitions(&self.wb, self.sheet_idx) {
                if sh.is_some() != local {
                    continue;
                }
                let Some((target_sh, a, b)) = self.parse_goto_target(&name_reference_targets(body)) else {
                    continue;
                };
                if target_sh.or(*sh).unwrap_or(self.sheet_idx) != self.sheet_idx {
                    continue;
                }
                let rect = (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1));
                by_rect.entry(rect).or_insert_with(|| n.clone());
            }
        }
        #[cfg(test)]
        NAME_BOX_BUILDS.with(|n| n.set(n.get() + 1));
        let hit = by_rect.get(&cur).cloned();
        *cache = Some(NameBoxMatches { key, source: self.name_box_source(), by_rect });
        hit
    }

    fn name_box_source(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.wb.names.hash(&mut h);
        self.wb.hidden_names.hash(&mut h);
        for sheet in &self.wb.sheets {
            sheet.name.hash(&mut h);
        }
        h.finish()
    }

    /// 名称框下拉项直接定位：按选中的定义名称 `(scope, body)` 或表格 `(sheet, range)` 跳转，
    /// 绝不跌落到新建定义名称分支。
    pub(crate) fn goto_name_box_pick(&mut self, pick: frame_pipeline::NameBoxPick) {
        if !self.finish_edit_for_sheet_command() {
            return;
        }
        match pick {
            frame_pipeline::NameBoxPick::DefinedName { name, scope, body } => {
                if let Some((sheet_opt, ranges)) = self.parse_goto_targets(&name_reference_targets(&body)) {
                    if let Err(err) = self.apply_goto_ranges(sheet_opt.or(scope), &ranges) {
                        self.status = err;
                    } else {
                        self.status = format!("已定位到名称「{name}」");
                    }
                } else {
                    self.status =
                        format!("名称「{name}」已定义为常量或公式（{body}），请使用名称管理器修改");
                }
            }
            frame_pipeline::NameBoxPick::Table {
                sheet,
                name,
                range: (r1, c1, r2, c2),
            } => {
                if let Err(err) = self.apply_goto_ranges(Some(sheet), &[((r1, c1), (r2, c2))]) {
                    self.status = err;
                } else {
                    self.status = format!("已定位到表格「{name}」");
                }
            }
        }
    }

    /// 名称框：支持 `$A$1`、`$A$1:$B$2`、`Sheet2!A1`、`A:C`、`1:5`、已有定义名称（含跨表局部名称）、表格名，
    /// 以及输入合法新标识符时直接为当前选区（含 `extra_sel` 多重选区）新建工作簿定义名称（支持撤销）。
    fn goto_name(&mut self) {
        let text = self.editor.name_buf.trim().to_string();
        if text.is_empty() {
            return;
        }
        if !self.finish_edit_for_selection_command() {
            return;
        }
        if let Some((sheet_opt, ranges)) = self.parse_goto_targets(&text) {
            let _ = self.apply_goto_ranges(sheet_opt, &ranges);
            return;
        }
        if let Some((sh, body)) = self.resolve_defined_name_for_goto(&text) {
            if let Some((sheet_opt, ranges)) = self.parse_goto_targets(&name_reference_targets(&body)) {
                let _ = self.apply_goto_ranges(sheet_opt.or(sh), &ranges);
                return;
            }
            // 同作用域内已存在同名常量/公式定义：不得跌落到新建分支追加重名区域覆盖原定义
            self.status = format!("名称「{text}」已定义为常量或公式（{body}），请使用名称管理器修改");
            return;
        }
        // 表格名定位（优先于新建定义名称，与 Excel/WPS 名称框一致）
        let table_hit = self.wb.sheets.iter().enumerate().find_map(|(si, sh)| {
            sh.tables
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(&text) || t.display.eq_ignore_ascii_case(&text))
                .map(|tb| (si, tb.range))
        });
        if let Some((si, (r1, c1, r2, c2))) = table_hit {
            let _ = self.apply_goto_ranges(Some(si), &[((r1, c1), (r2, c2))]);
            return;
        }
        // 非法引用但属于合法新定义名称标识符：按 Excel 习惯直接为当前选区（含多选区）新建工作簿名称（可撤销）
        if Self::valid_defined_name(&text) {
            let rects = self.sel_rects();
            let sref = sheet_ref_name(&self.wb.sheet(self.sheet_idx).name);
            let abs_cell = |rr: u32, cc: u32| format!("${}${}", col_label(cc), rr + 1);
            let refers = rects
                .iter()
                .map(|&(r1, c1, r2, c2)| {
                    if (r1, c1) == (r2, c2) {
                        format!("{sref}!{}", abs_cell(r1, c1))
                    } else {
                        format!("{sref}!{}:{}", abs_cell(r1, c1), abs_cell(r2, c2))
                    }
                })
                .collect::<Vec<_>>()
                .join(",");
            let (r1, c1, _, _) = rects.first().copied().unwrap_or_else(|| self.sel_rect());
            let intent = sheetcore::tx::DefinedNameIntent::Define {
                name: text.clone(),
                scope: None,
                formula: refers.clone(),
            };
            match self.submit_defined_name_intent(
                intent,
                &format!("定义名称 {text}"),
                (self.sheet_idx, r1, c1),
            ) {
                Ok(true) if self.net.is_none() => {
                    self.status = format!("已定义名称：{text} = {refers}");
                }
                Ok(_) => {}
                Err(err) => {
                    self.status = err.message().into();
                }
            }
            return;
        }
        self.status = format!("找不到名称：{text}");
    }

    #[inline]
    pub(crate) fn is_on_edit_origin_doc(&self) -> bool {
        self.editor.edit_doc_uid.is_none_or(|u| u == self.doc_uid)
    }

    #[inline]
    pub(crate) fn is_on_edit_origin(&self) -> bool {
        self.is_on_edit_origin_doc() && self.editor.edit_sheet.is_none_or(|es| es == self.sheet_idx)
    }

    pub(crate) fn current_doc_book_name(&self) -> String {
        self.wb
            .path
            .as_ref()
            .or(self.tasks.open_path.as_ref())
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .or_else(|| {
                self.net
                    .as_ref()
                    .filter(|n| !n.hosting)
                    .and_then(|n| n.connected_doc_title())
            })
            .or_else(|| {
                self.wb
                    .draft_title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "未命名".into())
    }

    pub(crate) fn doc_book_name_by_uid(&self, uid: u64) -> Option<String> {
        if self.doc_uid == uid {
            return Some(self.current_doc_book_name());
        }
        for tab in &self.workspace.tabs {
            if let TabSlot::Parked(doc) = tab
                && doc.core.doc_uid == uid
            {
                return Some(
                    doc.core.wb
                        .path
                        .as_ref()
                        .or(doc.core.tasks.open_path.as_ref())
                        .and_then(|p| p.file_name())
                        .map(|s| s.to_string_lossy().to_string())
                        .or_else(|| {
                            doc.core.wb
                                .draft_title
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| doc.title.clone()),
                );
            }
        }
        None
    }

    /// Pick labels only live for this draft. Keep the first spelling and
    /// disambiguate further tabs, including two workbooks never saved to disk.
    fn picked_book_label(&self) -> String {
        let book = self.current_doc_book_name();
        let mut label = book.clone();
        let mut suffix = 1;
        let origin = self.editor.edit_doc_uid
            .or_else(|| self.dialogs.formula.fn_wizard.as_ref().map(|w| w.orig_doc_uid))
            .and_then(|uid| self.workspace.tabs.iter().find_map(|tab| match tab {
                TabSlot::Parked(doc) if doc.core.doc_uid == uid => Some(&doc.core),
                _ => None,
            }));
        loop {
            let key = sheetcore::path_norm::normalize_nfc(&label).to_lowercase();
            let occupied = match self.editor.edit_picked_books.get(&key) {
                Some(pick) => pick.uid != self.doc_uid,
                None => origin.is_some_and(|doc| {
                    // A previous operand may already use the one display name
                    // from the original document, even before the first pick.
                    sheetcore::xlinks::resolve_book(&doc.wb, &label).is_some_and(|li| {
                        let slot = doc.wb.links[li].index;
                        self.app.xlink_tab_uids.get(&(doc.doc_uid, slot)) != Some(&self.doc_uid)
                    })
                }),
            };
            if !occupied {
                return label;
            }
            suffix += 1;
            label = format!("{book} ({suffix})");
        }
    }

    pub(crate) fn note_current_picked_book(&mut self) {
        if !self.is_on_edit_origin_doc() {
            let book = self.picked_book_label();
            let key = sheetcore::path_norm::normalize_nfc(&book).to_lowercase();
            self.editor.edit_picked_books.insert(key, self.doc_uid.into());
        }
    }

    pub(crate) fn current_ref_prefix(&self) -> (Option<String>, bool) {
        if !self.is_on_edit_origin_doc() {
            let book = self.picked_book_label();
            let sheet = self
                .wb
                .sheets
                .get(self.sheet_idx)
                .map(|s| s.name.as_str())
                .unwrap_or("Sheet1");
            (Some(external_sheet_ref_name(&book, sheet)), true)
        } else if self.editor.edit_sheet.is_some_and(|es| es != self.sheet_idx) {
            let sheet = self
                .wb
                .sheets
                .get(self.sheet_idx)
                .map(|s| s.name.as_str())
                .unwrap_or("Sheet1");
            (Some(sheet_ref_name(sheet)), false)
        } else {
            (None, false)
        }
    }

    pub(crate) fn qualify_pick_cell(&mut self, r: u32, c: u32) -> String {
        self.note_current_picked_book();
        let (prefix, abs) = self.current_ref_prefix();
        pick_qualified_range_label(prefix.as_deref(), abs, (r, c), (r, c))
    }

    pub(crate) fn qualify_pick_range(&mut self, a: (u32, u32), b: (u32, u32)) -> String {
        self.note_current_picked_book();
        let (prefix, abs) = self.current_ref_prefix();
        pick_qualified_range_label(prefix.as_deref(), abs, a, b)
    }

    pub(crate) fn qualify_pick_header(&mut self, is_col: bool, a: u32, b: u32) -> String {
        self.note_current_picked_book();
        let (prefix, abs) = self.current_ref_prefix();
        pick_qualified_header_label(prefix.as_deref(), abs, is_col, a, b)
    }

    fn edit_origin_label(&self) -> String {
        let Some((r, c)) = self.editor.edit_sel else {
            return String::new();
        };
        let Some(es) = self.editor.edit_sheet else {
            return cell_name(r, c);
        };
        if self.is_on_edit_origin_doc() {
            return self
                .wb
                .sheets
                .get(es)
                .map(|s| format!("{}!{}", sheet_ref_name(&s.name), cell_name(r, c)))
                .unwrap_or_else(|| cell_name(r, c));
        }
        let Some(origin_uid) = self.editor.edit_doc_uid else {
            return cell_name(r, c);
        };
        let book = self
            .doc_book_name_by_uid(origin_uid)
            .unwrap_or_else(|| "未命名".into());
        let sheet_name = self
            .workspace.tabs
            .iter()
            .find_map(|tab| match tab {
                TabSlot::Parked(doc) if doc.core.doc_uid == origin_uid => {
                    doc.core.wb.sheets.get(es).map(|s| s.name.as_str())
                }
                _ => None,
            })
            .unwrap_or("Sheet1");
        format!(
            "{}!{}",
            external_sheet_ref_name(&book, sheet_name),
            cell_name(r, c)
        )
    }

    /// 当前编辑状态是否处于可接受鼠标点选单元格/行列标引用的合法槽位（对齐 Excel 规则）。
    pub(crate) fn can_mouse_pick_formula_ref(&self, ctrl: bool) -> bool {
        if self.editor.wiz_pick.is_some() {
            return false;
        }
        let Some(ed) = self.editing.as_ref() else {
            return false;
        };
        formula_accepts_mouse_ref_pick(
            &ed.buf,
            ed.caret,
            ed.text_selection,
            self.editor.pick_span,
            ctrl,
        )
    }

    /// 切换工作表或工作簿标签时是否保持跨表/跨簿取引用模式（完整公式末尾切表应先提交再切换）。
    pub(crate) fn can_switch_target_for_formula_ref(&self) -> bool {
        self.can_mouse_pick_formula_ref(false)
            || (self.editor.wiz_pick.is_none()
                && self.editing.as_ref().is_some_and(|ed| ed.buf.starts_with('='))
                && !self.is_on_edit_origin())
    }

    /// UI-11.6：公式编辑中切工作表只换视图、不提交（Excel 里点另一张表页是接着取引用）。
    fn switch_sheet_for_ref(&mut self, idx: usize) -> bool {
        if self.wb.sheets.get(idx).is_none_or(|sh| sh.hidden) { return false; }
        if idx == self.sheet_idx {
            return true;
        }
        let formula_edit = self.can_switch_target_for_formula_ref();
        if !formula_edit {
            if !self.finish_pending_edit() {
                return false;
            }
            return self.switch_sheet_view(idx);
        }
        self.editor.edit_doc_uid.get_or_insert(self.doc_uid);
        self.editor.edit_sheet.get_or_insert(self.sheet_idx);
        self.editor.edit_sel.get_or_insert(self.sel);
        self.remember_sheet_view();
        self.load_sheet_view(idx);
        let back = self.edit_origin_label();
        // 跨表后原锚点在别的表上，引用区间不能横跨两张表：
        // 清掉锚点，让这张表上的第一次点选/拖动重新立锚（Excel 同样把新表当起点）
        self.editor.pick_anchor = None;
        self.editor.pick_header_axis = None;
        self.editor.pick_span = None;
        self.editor.pick_rect = None;
        self.editor.pick_drag = grid::FormulaPickDrag::None;
        // 切离源表时将焦点平滑切到顶部编辑栏（Excel 同款），防止格内编辑框悬浮遮挡目标表 A1 等格子
        let move_to_fx = self.app.show_formula_bar && !self.is_on_edit_origin();
        if let Some(ed) = self.editing.as_mut() {
            if move_to_fx && ed.spot == EditSpot::Grid {
                ed.clear_prediction();
                ed.spot = EditSpot::FormulaBar;
            }
            ed.focus_requested = true;
            // 切表只清除旧网格的锚点，保留公式栏里显式选中的待替换坐标。
            ed.selection_override = ed.text_selection;
            ed.caret_override = ed.text_selection.is_none().then_some(ed.caret);
        }
        self.status = format!("点选引用（回车写回 {back}）");
        true
    }

    /// UI-11.6：跨工作簿/跨表引用限定符。
    fn qualify_ref(&self, label: &str) -> String {
        match self.current_ref_prefix() {
            (Some(prefix), _) => format!("{prefix}!{label}"),
            (None, _) => label.to_string(),
        }
    }

    pub(crate) fn ensure_recent_fns(&mut self) {
        if self.app.recent_fns_cache.is_none() {
            let list = if cfg!(test) && !debug_flags::fnrecent_record() {
                Vec::new()
            } else {
                fnrecent::load()
            };
            self.app.recent_fns_cache = Some(list);
        }
    }

    pub(crate) fn recent_fns_slice(&self) -> &[String] {
        self.app.recent_fns_cache.as_deref().unwrap_or(&[])
    }

    pub(crate) fn record_recent_fn_use(&mut self, name: &str) {
        let up = name.trim().to_ascii_uppercase();
        if up.is_empty() {
            return;
        }
        self.ensure_recent_fns();
        if let Some(list) = self.app.recent_fns_cache.as_mut() {
            list.retain(|n| n != &up);
            list.insert(0, up.clone());
            list.truncate(fnrecent::MAX);
        }
        if !(cfg!(test) && !debug_flags::fnrecent_record()) {
            fnrecent::record(&up);
        }
    }

    pub(crate) fn note_committed_formula_fns(&mut self, text: &str) {
        let fns = fnrecent::formula_functions(text);
        if !fns.is_empty() {
            self.ensure_recent_fns();
            if let Some(list) = self.app.recent_fns_cache.as_mut() {
                for name in fns {
                    list.retain(|n| n != &name);
                    list.insert(0, name);
                }
                list.truncate(fnrecent::MAX);
            }
        }
        crate::note_formula_use(text);
    }

    pub(crate) fn clear_formula_pick_state(&mut self) {
        self.editor.pick_span = None;
        self.editor.pick_anchor = None;
        self.editor.pick_header_axis = None;
        self.editor.pick_rect = None;
        self.editor.pick_drag = grid::FormulaPickDrag::None;
    }

    /// 手动在输入框内点击定位或拖选文字后，仅退出交互式拾取会话，保留公式自身的彩色引用高亮。
    pub(crate) fn clear_formula_pick_interaction(&mut self) {
        self.editor.pick_span = None;
        self.editor.pick_anchor = None;
        self.editor.pick_header_axis = None;
        self.editor.pick_drag = grid::FormulaPickDrag::None;
    }

    /// 接受公式自动补全候选并同步 egui `TextEdit` 光标与焦点（同时适配键盘 `Tab`/`Enter` 与鼠标单击）。
    pub(crate) fn apply_formula_help_pick_and_sync(
        &mut self,
        ctx: &egui::Context,
        edit_id: egui::Id,
        help: &formula_edit::FormulaHelp,
        idx: usize,
        before_text_edit: bool,
    ) {
        let picked_name = help.suggestions.get(idx).map(|(n, _)| n.clone());
        let mut target_caret = None;
        if let Some(ed) = self.editing.as_mut() {
            apply_formula_pick(ed, help, idx);
            ed.help_dismissed_at = None;
            ed.selection_override = None;
            ed.clear_prediction();
            if ed.mode == EditMode::Point {
                ed.mode = EditMode::Enter;
            }
            let target = ed.caret.min(ed.buf.chars().count());
            ed.caret = target;
            if before_text_edit {
                ed.caret_override = None;
            } else {
                ed.caret_override = Some(target);
            }
            ed.focus_requested = true;
            target_caret = Some(target);
        }
        if let Some(target) = target_caret {
            sync_text_edit_cursor(ctx, edit_id, (target, target));
            ensure_editor_focus_locked(ctx, edit_id);
        }
        self.clear_formula_pick_state();
        if let Some(name) = picked_name {
            self.record_recent_fn_use(&name);
        }
        ctx.request_repaint();
    }

    /// 点击参数提示中的某个参数：选中该实参区间（若存在）并保持编辑框焦点。
    pub(crate) fn select_formula_help_arg(
        &mut self,
        ctx: &egui::Context,
        edit_id: egui::Id,
        arg_idx: usize,
    ) {
        let mut selected_span = None;
        if let Some(ed) = self.editing.as_mut() {
            if let Some((s, e)) = formula_arg_char_span(&ed.buf, ed.caret, arg_idx) {
                let len = ed.buf.chars().count();
                let (s, e) = (s.min(len), e.min(len));
                ed.caret = e;
                ed.text_selection = (s < e).then_some((s, e));
                ed.caret_override = None;
                ed.selection_override = Some((s, e));
                selected_span = Some((s, e));
            }
            ed.focus_requested = true;
        }
        if let Some(span) = selected_span {
            sync_text_edit_cursor(ctx, edit_id, span);
            self.clear_formula_pick_state();
        }
        ensure_editor_focus_locked(ctx, edit_id);
        ctx.request_repaint();
    }

    /// UI-11.6：在表格上点一格 = 往公式缓冲里插引用（跨工作簿/跨表带限定符；本工作簿透视表数值格自动生成 GETPIVOTDATA）。
    fn insert_pick_reference(&mut self, r: u32, c: u32) -> String {
        self.insert_pick_reference_with_ctrl(r, c, false)
    }

    /// 单元格与表头使用同一段草稿。连续改选区域终点只替换本轮点选的字符，保留冒号前的起点。
    fn insert_picked_label(&mut self, label: &str, ctrl: bool) -> bool {
        let pick_span = self.editor.pick_span;
        let Some(ed) = self.editing.as_mut() else { return false };
        let Some(span) = formula_edit::mouse_ref_pick_span(
            &ed.buf, ed.caret, ed.text_selection, pick_span, ctrl,
        ) else {
            return false;
        };
        let (buf, picked) = if ctrl {
            let (buf, caret) = insert_reference_ctrl(&ed.buf, ed.caret, label);
            (buf, (caret - label.chars().count(), caret))
        } else {
            replace_picked_reference(&ed.buf, span, label)
        };
        ed.buf = buf;
        ed.caret = picked.1;
        ed.text_selection = None;
        ed.selection_override = None;
        ed.caret_override = Some(picked.1);
        ed.focus_requested = true;
        self.editor.pick_span = Some(picked);
        true
    }

    /// 公式点选引用（支持 `ctrl = true` 时自动补 `,` 追加非连续引用段，如 `=SUM(A1:A3,C1:C3`）。
    fn insert_pick_reference_with_ctrl(&mut self, r: u32, c: u32, ctrl: bool) -> String {
        let label = self
            .is_on_edit_origin_doc()
            .then(|| self.build_getpivotdata_formula_at(r, c))
            .flatten()
            .unwrap_or_else(|| self.qualify_pick_cell(r, c));
        if !self.insert_picked_label(&label, ctrl) {
            return String::new();
        }
        self.editor.pick_anchor = Some((r, c));
        self.editor.pick_header_axis = None;
        self.editor.pick_rect = Some((r, c, r, c));
        let _ = self.qualify_ref("");
        self.status = format!("已插入引用 {label}");
        label
    }

    /// 公式「点选模式」（输入 `=` 后按方向键）：从当前格或已有选区出发移动/扩展引用并实时写回公式文本。
    fn step_formula_point_ref(&mut self, dr: i32, dc: i32, shift: bool, ctrl: bool) {
        let base_anchor = self.editor.pick_anchor.unwrap_or(self.sel);
        let cur_end = self
            .editor.pick_rect
            .filter(|_| self.editor.pick_anchor.is_some())
            .map(|(r1, c1, r2, c2)| {
                let er = if base_anchor.0 == r1 { r2 } else { r1 };
                let ec = if base_anchor.1 == c1 { c2 } else { c1 };
                (er, ec)
            })
            .unwrap_or(base_anchor);
        let (nr, nc) = if ctrl {
            let saved_sel = self.sel;
            self.sel = cur_end;
            let jumped = self.jump_edge(dr as i64, dc as i64);
            self.sel = saved_sel;
            jumped
        } else {
            let r = if dr > 0 {
                self.next_visible_row(cur_end.0, true)
            } else if dr < 0 {
                self.next_visible_row(cur_end.0, false)
            } else {
                cur_end.0
            };
            let c = if dc > 0 {
                self.next_visible_col(cur_end.1, true)
            } else if dc < 0 {
                self.next_visible_col(cur_end.1, false)
            } else {
                cur_end.1
            };
            (r, c)
        };
        let (anchor, rect) = if shift && self.editor.pick_anchor.is_some() {
            let a = base_anchor;
            (a, (a.0.min(nr), a.1.min(nc), a.0.max(nr), a.1.max(nc)))
        } else {
            ((nr, nc), (nr, nc, nr, nc))
        };
        let ref_txt = self.qualify_pick_range((rect.0, rect.1), (rect.2, rect.3));
        if let Some(ed) = self.editing.as_mut() {
            if let Some(span) = self.editor.pick_span {
                let (buf, picked) = replace_picked_reference(&ed.buf, span, &ref_txt);
                ed.buf = buf;
                ed.caret = picked.1;
                ed.caret_override = Some(picked.1);
                ed.mode = EditMode::Point;
                self.editor.pick_span = Some(picked);
            } else {
                let (buf, caret) = insert_reference(&ed.buf, ed.caret, &ref_txt);
                let start = caret.saturating_sub(ref_txt.chars().count());
                ed.buf = buf;
                ed.caret = caret;
                ed.caret_override = Some(caret);
                ed.mode = EditMode::Point;
                self.editor.pick_span = Some((start, caret));
            }
            ed.focus_requested = true;
        }
        self.editor.pick_anchor = Some(anchor);
        self.editor.pick_header_axis = None;
        self.editor.pick_rect = Some(rect);
    }

    /// 求当前活动单元格所在的连续非空块矩形（与 Excel「当前区域」一致）。
    pub(crate) fn current_region_rect(&self, r: u32, c: u32) -> (u32, u32, u32, u32) {
        sheetcore::sort_filter::current_region(self.wb.sheet(self.sheet_idx), r, c)
    }

    /// Ctrl+[ / Ctrl+]（含 Ctrl+Shift+[ / ]）及定位条件「引用/从属单元格」：
    /// 支持单格或多格选区，追踪直接或所有级别引用/从属（支持跨表并写入返回栈）。
    pub(crate) fn jump_precedents_or_dependents(&mut self, precedents: bool, all_levels: bool) {
        recalc_sched::jump_precedents_or_dependents(self, precedents, all_levels);
    }

    /// 让活动格留在可视范围内（列宽行高不统一，只能按实际位置算）
    fn ensure_visible(&mut self) {
        structural_ops::ensure_visible(self);
    }

    /// 让指定单元格 `(r, c)` 留在可视范围内（Shift+方向扩选时追踪 `sel_end`）。
    fn ensure_cell_visible(&mut self, r: u32, c: u32) {
        structural_ops::ensure_cell_visible(self, r, c);
    }

    /// 仅在纵向滚动使第 `r` 行留在可视范围内（整行 Shift 扩选时不碰水平滚动，防止跳到 XFD 列）。
    fn ensure_row_visible(&mut self, r: u32) {
        structural_ops::ensure_row_visible(self, r);
    }

    /// 仅在横向滚动使第 `c` 列留在可视范围内（整列 Shift 扩选时不碰纵向滚动，防止跳到 1048576 行）。
    fn ensure_col_visible(&mut self, c: u32) {
        structural_ops::ensure_col_visible(self, c);
    }

    /// O(log spans) 查找 `< from` 的最近可见行/列（直接调用区间段表 `Axis::prev_visible`）。
    #[inline]
    pub(crate) fn axis_prev_visible(axis: &sheetcore::layout::Axis, from: u32) -> Option<u32> {
        structural_ops::axis_prev_visible(axis, from)
    }

    #[inline]
    pub(crate) fn axis_step_visible(
        axis: &sheetcore::layout::Axis,
        from: u32,
        max_idx: u32,
        forward: bool,
    ) -> u32 {
        structural_ops::axis_step_visible(axis, from, max_idx, forward)
    }

    /// 当前视口实际可见的数据行数（跳过隐藏行、扣除冻结行与列大纲表头；含底部部分可见行）。
    fn visible_page_rows(&self) -> u32 {
        let (_, rows) = self.view_axes();
        let sh = self.wb.sheet(self.sheet_idx);
        let (fy, _) = structural_ops::effective_freeze_panes(self.doc.view.view_mode, sh.freeze);
        let col_gutter_h = if self.doc.view.show_headings && sh.outline_symbols && !sh.col_levels.is_empty() {
            let outline = structural_ops::OutlineGroups::from_sheet(sh);
            grid::OutlineMetrics::from_sheet(true, true, &outline).col_gutter_h
        } else {
            0.0
        };
        let head_h = structural_ops::effective_header_height(self.doc.view.show_headings, col_gutter_h);
        structural_ops::visible_body_page_rows(
            &rows,
            self.interaction.last_view.y,
            head_h,
            rows.pos(fy),
            fy,
            self.doc.view.scroll.y,
        )
    }

    /// 下一个可见行/列，跳过隐藏（尺寸为 0）的行/列。
    /// 到首/末边界且边界本身隐藏时，停在该方向最近的可见行；只有全表都隐藏才返回原值。
    fn next_visible_row(&self, from: u32, down: bool) -> u32 {
        let (_, rows) = self.view_axes();
        structural_ops::axis_step_visible(&rows, from, 1_048_575, down)
    }

    /// 当前视口首/末可见数据行；和活动格无关，用来按原视口边界翻页。
    fn visible_page_bounds(&self) -> (u32, u32) {
        let (_, rows) = self.view_axes();
        let sh = self.wb.sheet(self.sheet_idx);
        let (fy, _) = structural_ops::effective_freeze_panes(self.doc.view.view_mode, sh.freeze);
        let col_gutter_h = if self.doc.view.show_headings && sh.outline_symbols && !sh.col_levels.is_empty() {
            let outline = structural_ops::OutlineGroups::from_sheet(sh);
            grid::OutlineMetrics::from_sheet(true, true, &outline).col_gutter_h
        } else {
            0.0
        };
        let head_h = structural_ops::effective_header_height(self.doc.view.show_headings, col_gutter_h);
        structural_ops::visible_body_page_bounds(
            &rows,
            self.interaction.last_view.y,
            head_h,
            rows.pos(fy),
            fy,
            self.doc.view.scroll.y,
            self.sel.0,
        )
    }

    /// PageUp/PageDown：按原视口边界翻页（保留一行重叠），同时保持活动格
    /// 在页内的相对位置；按住 Shift 时从 `sel_end` 沿纵向扩选（支持整行选区）。
    fn page_move(&mut self, down: bool, extend: bool) {
        structural_ops::page_move(self, down, extend);
    }

    /// UI-16：把当前表的选区/滚动/缩放存到该表的 identity 下。
    fn remember_sheet_view(&mut self) {
        structural_ops::remember_sheet_view(self);
    }

    fn remember_sheet_view_for(&mut self, id: u64) {
        structural_ops::remember_sheet_view_for(self, id);
    }

    /// UI-16：切到 idx 前先保存当前表视图；目标表没有记录时用新表默认视图。
    fn switch_sheet_view(&mut self, idx: usize) -> bool {
        structural_ops::switch_sheet_view(self, idx)
    }

    /// 把目标表自己的视图装回活动字段；调用方负责 sheet_idx 边界。
    fn load_sheet_view(&mut self, idx: usize) {
        structural_ops::load_sheet_view(self, idx);
    }

    /// Ctrl+PageUp/PageDown：在当前文档内切换可见工作表，跳过隐藏表。
    fn switch_sheet_relative(&mut self, delta: i32) {
        structural_ops::switch_sheet_relative(self, delta);
    }

    /// 开始区域的 Tab/Enter 循环：多格选区记下原始矩形，单格不启用。
    fn begin_nav_rect(&mut self) {
        structural_ops::begin_nav_rect(self);
    }

    /// 列方向的下一个可见列：与 next_visible_row 相同的边界回退语义。
    fn next_visible_col(&self, from: u32, right: bool) -> u32 {
        let (cols, _) = self.view_axes();
        structural_ops::axis_step_visible(&cols, from, 16_383, right)
    }

    /// Enter/Tab 的活动格推进：多格选区在区域内循环，单格跳到下一个可见行/列。
    fn advance_active(&mut self, dr: i32, dc: i32) {
        structural_ops::advance_active(self, dr, dc);
    }

    /// Ctrl+A：第一次选当前数据区域（落在透视表内时精准选中该透视表完整区域），第二次在已选整块时选全表（Excel 的两段行为）。
    fn select_region_or_all(&mut self) {
        structural_ops::select_region_or_all(self);
    }

    fn select_whole_row(&mut self) {
        structural_ops::select_whole_row(self);
    }

    fn select_whole_col(&mut self) {
        structural_ops::select_whole_col(self);
    }

    /// 当前 KeyTips 页签下所有带 keytip 的可见命令（序列 → onAction）。
    fn keytip_actions(&self) -> Vec<(String, String)> {
        let Some(tab) = self.chrome.keytip_tab.and_then(|i| self.chrome.ribbon.tabs.get(i)) else {
            return Vec::new();
        };
        let raw = key_dispatch::collect_ribbon_keytip_candidates(tab);
        key_dispatch::filter_keytip_actions(raw, |id| {
            let st = self.ctl_state(id);
            st.visible && st.enabled
        })
    }

    /// F4 在编辑态下处理：仅对以 `=` 开头的公式生效，绝不改写普通文本；
    /// 若当前处于点选引用模式（`pick_span` 有效且光标落在其中），循环整个点选引用（含区域两端点）
    /// 并同步更新 `pick_span`，避免后续 Shift+方向键扩选时残留 `$` 碎片。
    pub(crate) fn handle_f4_in_edit(&mut self) -> bool {
        let Some(ed) = self.editing.as_mut() else {
            return false;
        };
        if !ed.buf.starts_with('=') {
            return false;
        }
        if let Some(mut drag) = ed.reference_resize.take() {
            let Some(caret) = drag.cycle_locks(&mut ed.buf) else { return false };
            ed.caret = caret;
            ed.caret_override = Some(caret);
            ed.reference_resize = Some(drag);
            return true;
        }
        if let Some(span) = self.editor.pick_span {
            if ed.caret >= span.0 && ed.caret <= span.1 {
                if let Some(new_span) = cycle_formula_ref_span(&mut ed.buf, span) {
                    self.editor.pick_span = Some(new_span);
                    ed.caret = new_span.1;
                    ed.caret_override = Some(new_span.1);
                    return true;
                }
            } else {
                self.editor.pick_span = None;
            }
        }
        if let Some(new_caret) = cycle_formula_ref_at(&mut ed.buf, ed.caret) {
            ed.caret = new_caret;
            ed.caret_override = Some(new_caret);
            return true;
        }
        false
    }

    fn guard_idle_grid_ime_keys(&mut self, ctx: &egui::Context) -> bool {
        if ctx.input(|i| i.pointer.any_pressed()) {
            self.editor.idle_ime_composing = false;
        }
        ctx.input_mut(|input| {
            ui_kit::guard_ime_events(&mut self.editor.idle_ime_composing, &mut input.events)
        })
    }

    /// 在 `handle_keys` 提前返回（编辑态、模态窗、快捷键已消费等）时同步 Alt 组合键状态，
    /// 避免 `Alt+=`、`Alt+Down`、`Ctrl+Alt+V`、编辑态 `Alt+Enter` 等在松开 Alt 后误激活 KeyTips。
    fn sync_alt_chord_on_bypass(&mut self, snap: &key_dispatch::KeyFrameSnapshot) {
        if snap.modifiers.alt {
            self.chrome.alt_down = true;
            self.chrome.alt_chord_used = true;
        } else {
            self.chrome.alt_down = false;
            self.chrome.alt_chord_used = false;
        }
        if snap.modifiers.alt || snap.event_alt_down {
            self.chrome.keytips = false;
            self.chrome.keytip_tab = None;
            self.chrome.keytip_prefix.clear();
        }
    }

    /// 键盘：方向键移动、回车/制表符提交并移动、直接键入进入编辑。
    /// 纯快捷键意图分类与 KeyTips 状态机已收敛至 `crate::key_dispatch`，此处仅做清晰动作派发。
    fn handle_keys(&mut self, ctx: &egui::Context) {
        use key_dispatch::{
            DvKeyIntent, EditKeyIntent, GridShortcutIntent, KeyDispatchContext, KeyFrameSnapshot,
            KeyTipsOutcome, KeyTipsState, PostKeyTipsIntent, PreModalAction,
        };

        // Text menus own shortcuts, including Escape to dismiss without cancelling the editor.
        if self.interaction.tb_inline_edit.is_some() || ui_kit::any_text_edit_context_menu_open(ctx) {
            self.editor.idle_ime_composing = false;
            if ctx.input(|i| i.modifiers.alt) {
                self.chrome.alt_down = true;
                self.chrome.alt_chord_used = true;
            } else {
                self.chrome.alt_down = false;
                self.chrome.alt_chord_used = false;
            }
            return;
        }

        let mut dispatch_ctx = KeyDispatchContext {
            editing: self.editing.is_some(),
            editing_is_formula: self.editing.as_ref().is_some_and(|ed| ed.buf.starts_with('=')),
            dialog_modal: self.chrome.dialog_modal || self.dialogs.cell_sheet.goto_dlg.is_some(),
            fmt_dlg: self.dialogs.format.fmt_dlg,
            profile_open: self.dialogs.collab_chart_app.profile_open,
            about_open: self.dialogs.collab_chart_app.about_open,
            help_open: self.dialogs.collab_chart_app.help_open,
            filter_popup_open: self.dialogs.data.filter_popup.is_some(),
            pivot_grid_filter_open: self.pivot_ui.grid_filter.is_some(),
            palette_open: self.chrome.palette_open,
            find_open: self.find.open,
            ai_open: self.ai.open && ui_kit::workspace_panels::visible(ctx, self.doc_uid, true),
            ctx_menu_open: self.interaction.ctx_menu.is_some(),
            has_active_drag: self.interaction.cell_move.is_some()
                || self.interaction.cell_move_armed.is_some()
                || self.interaction.fill_drag.is_some()
                || self.interaction.header_move.is_some()
                || self.interaction.col_drag.is_some()
                || self.interaction.row_drag.is_some()
                || self.interaction.chart_drag.is_some()
                || self.interaction.pic_drag.is_some()
                || self.interaction.tb_drag.is_some(),
            has_painter_or_merge_pending: self.clipboard.format_painter.is_some()
                || self.editor.merge_pending.is_some()
                || self.dialogs.format.fmt_merge_pending.is_some(),
            has_extra_sel: !self.doc.view.extra_sel.is_empty(),
            has_clip: self.clipboard.clip.is_some(),
            has_tb_sel: self.interaction.selected_shape().is_some(),
            tabs_len: self.workspace.tabs.len(),
            wants_keyboard_input: ctx.wants_keyboard_input(),
        };
        let grid_owns_idle_ime = self.editing.is_none()
            && self.canvas_focus().is_grid()
            && !dispatch_ctx.wants_keyboard_input
            && !key_dispatch::is_modal_blocked(&dispatch_ctx)
            && !dispatch_ctx.ctx_menu_open
            && self.interaction.dv_open.is_none()
            && !self.chrome.keytips
            && !ctx.is_context_menu_open();
        let idle_ime_active = if grid_owns_idle_ime {
            self.guard_idle_grid_ime_keys(ctx)
        } else {
            if self.editing.is_some()
                || dispatch_ctx.wants_keyboard_input
                || ctx.input(|i| i.pointer.any_pressed())
            {
                self.editor.idle_ime_composing = false;
            }
            false
        };
        if idle_ime_active && self.flash_ghost_current() {
            self.clear_flash_ghost();
        }
        self.guard_flash_ghost_ime(ctx);
        let snap = KeyFrameSnapshot::from_egui(ctx);

        let grid_escape = !dispatch_ctx.editing
            && !dispatch_ctx.dialog_modal
            && !dispatch_ctx.ctx_menu_open
            && !dispatch_ctx.palette_open
            && !dispatch_ctx.filter_popup_open
            && !dispatch_ctx.pivot_grid_filter_open
            && !self.chrome.file_menu_open
            && !dispatch_ctx.has_active_drag
            && snap.key_pressed(Key::Escape);
        // 还在后台读取或解析的粘贴，Esc 先取消它。
        if grid_escape && self.cancel_waiting_paste() {
            self.sync_alt_chord_on_bypass(&snap);
            ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
            return;
        }
        // 粘贴选项下拉菜单展开时，首次按 Esc 仅收起菜单，不误清剪贴板蚂蚁线。
        if grid_escape
            && self
                .editor
                .last_paste
                .as_ref()
                .is_some_and(|lp| lp.popup_open && lp.is_current(self))
        {
            self.sync_alt_chord_on_bypass(&snap);
            if let Some(lp) = self.editor.last_paste.as_mut() {
                lp.popup_open = false;
            }
            ui_kit::clear_popup_dismiss_pass(ctx, egui::Id::new("wps_paste_badge_pop").with("pass"));
            ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
            return;
        }

        // 阶段 0：模态门禁前的全局高频键与焦点协调
        let pre = key_dispatch::classify_pre_modal(&dispatch_ctx, &snap);
        if pre.toggle_ribbon_collapsed {
            self.chrome.ribbon_collapsed = !self.chrome.ribbon_collapsed;
        }
        match pre.action {
            PreModalAction::EditF4 => {
                if self.handle_f4_in_edit() {
                    self.sync_alt_chord_on_bypass(&snap);
                    return;
                }
                if key_dispatch::is_toggle_ai_shortcut(&dispatch_ctx, &snap) {
                    self.sync_alt_chord_on_bypass(&snap);
                    self.toggle_ai_from_ui(ctx);
                    return;
                }
            }
            PreModalAction::RepeatLastAction => {
                self.sync_alt_chord_on_bypass(&snap);
                self.repeat_last_action(ctx);
                return;
            }
            PreModalAction::FindNext { backwards } => {
                self.sync_alt_chord_on_bypass(&snap);
                ctx.input_mut(|i| {
                    i.consume_key(
                        if backwards { egui::Modifiers::SHIFT } else { egui::Modifiers::NONE },
                        Key::F3,
                    );
                });
                if self.find.has_query() {
                    self.find.debounce_since = None;
                    self.find.results_dirty = false;
                    self.find.record_history();
                    self.find_next(backwards);
                }
                return;
            }
            PreModalAction::RecalcSheet => {
                self.sync_alt_chord_on_bypass(&snap);
                self.recalc_sheet_async(self.sheet_idx);
                return;
            }
            PreModalAction::RecalcAll => {
                self.sync_alt_chord_on_bypass(&snap);
                self.recalc_all_async();
                return;
            }
            PreModalAction::OpenProof => {
                self.sync_alt_chord_on_bypass(&snap);
                self.open_proof();
                return;
            }
            PreModalAction::OpenNoteEditor => {
                self.sync_alt_chord_on_bypass(&snap);
                self.open_note_editor(Some(ctx));
                return;
            }
            PreModalAction::AddSheet => {
                self.sync_alt_chord_on_bypass(&snap);
                let idx = self.sheet_idx;
                self.insert_sheet_after(idx);
                return;
            }
            PreModalAction::OpenCellContextMenu => {
                self.sync_alt_chord_on_bypass(&snap);
                let pos = ctx
                    .input(|i| i.pointer.hover_pos())
                    .filter(|p| ctx.screen_rect().contains(*p))
                    .unwrap_or_else(|| ctx.screen_rect().center());
                self.chrome.keytips = false;
                self.chrome.keytip_tab = None;
                self.open_grid_context_menu(CtxMenuState {
                    pos,
                    frame: ctx.cumulative_pass_nr(),
                    sub: None,
                    kind: CtxKind::Cell,
                    idx: 0,
                    key: 0,
                    sub_key: 0,
                });
                ctx.request_repaint();
                return;
            }
            PreModalAction::BlockForContextMenu | PreModalAction::YieldToFocusedWidget => {
                self.sync_alt_chord_on_bypass(&snap);
                return;
            }
            PreModalAction::CancelActiveDrag => {
                self.sync_alt_chord_on_bypass(&snap);
                let msg = if self.interaction.tb_drag.is_some() {
                    "已取消形状调整"
                } else if self.interaction.chart_drag.is_some() {
                    "已取消图表调整"
                } else if self.interaction.pic_drag.is_some() {
                    "已取消图片调整"
                } else if self.interaction.row_drag.is_some() || self.interaction.col_drag.is_some() {
                    "已取消行高或列宽调整"
                } else if self.interaction.cell_move.is_some() || self.interaction.cell_move_armed.is_some() {
                    "已取消移动单元格"
                } else if self.interaction.fill_drag.is_some() {
                    "已取消自动填充"
                } else {
                    "已取消移动行/列"
                };
                self.cancel_layout_drags();
                self.interaction.drag_cancelled_until_release = ctx.input(|i| i.pointer.any_down());
                self.status = msg.into();
                return;
            }
            PreModalAction::CancelPainterOrMergePending => {
                self.sync_alt_chord_on_bypass(&snap);
                let had_painter = self.clipboard.format_painter.is_some();
                let had_merge = self.editor.merge_pending.is_some() || self.dialogs.format.fmt_merge_pending.is_some();
                self.clipboard.format_painter = None;
                self.clipboard.painter_double = false;
                self.drop_merge_confirmation();
                self.status = match (had_painter, had_merge) {
                    (true, true) => "格式刷与未确认的合并已取消".into(),
                    (true, false) => "格式刷已取消".into(),
                    _ => "已取消未确认的合并".into(),
                };
                return;
            }
            PreModalAction::CancelClipOrExtraSel => {
                self.sync_alt_chord_on_bypass(&snap);
                let had_clip = self.clipboard.clip.is_some();
                let had_extra = !self.doc.view.extra_sel.is_empty();
                self.dismiss_last_paste();
                if had_clip {
                    self.clear_internal_clip();
                    self.clipboard.clip_copied_at = None;
                    self.retire_previous_clipboard();
                }
                if had_extra {
                    self.doc.view.extra_sel.clear();
                    self.doc.view.bump_extra_sel_rev();
                }
                self.status = if had_clip {
                    "已退出复制/剪切状态".into()
                } else {
                    "已取消多块选区".into()
                };
                return;
            }
            PreModalAction::ToggleAiAssistant => {
                self.sync_alt_chord_on_bypass(&snap);
                self.toggle_ai_from_ui(ctx);
                return;
            }
            PreModalAction::SurrenderFocusForGridTab => {
                if let Some(id) = ctx.memory(|m| m.focused()) {
                    ctx.memory_mut(|m| m.surrender_focus(id));
                }
                ctx.memory_mut(|m| m.stop_text_input());
                self.interaction.clear_grid_focus = true;
                dispatch_ctx.wants_keyboard_input = false;
            }
            PreModalAction::Continue => {}
        }

        // 阶段 1：编辑态专用按键（在 TextEdit 处理 IME 前先过护栏）
        if self.editing.is_some() {
            self.sync_alt_chord_on_bypass(&snap);
            if self.inline_chrome_owns_keyboard(ctx) {
                return;
            }
            match key_dispatch::classify_editing_key(&dispatch_ctx, &snap) {
                EditKeyIntent::Escape => {
                    if !self.editing.as_mut().is_some_and(|ed| ed.guard_ime_keys(ctx)) {
                        self.ensure_recent_fns();
                        if let Some(ed) = self.editing.as_mut() {
                            ed.sync_help_dismissed();
                        }
                        let dismiss_suggestions = self.editing.as_ref().is_some_and(|ed| {
                            !ed.is_help_dismissed()
                                && formula_help_at_with_recent(&ed.buf, ed.caret, self.recent_fns_slice())
                                    .is_some_and(|h| !h.suggestions.is_empty())
                        });
                        let dismiss_prediction = self.editing.as_ref().is_some_and(|ed| {
                            ed.spot == EditSpot::Grid && !ed.prediction.items.is_empty()
                                && cell_prediction::popup::live_rect(ctx).is_some()
                        });
                        if dismiss_prediction || dismiss_suggestions {
                            if let Some(ed) = self.editing.as_mut() {
                                if dismiss_prediction {
                                    ed.dismiss_prediction();
                                } else {
                                    ed.dismiss_help();
                                }
                                ed.focus_requested = true;
                            }
                            ctx.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, Key::Escape);
                                i.events.retain(|ev| {
                                    !matches!(ev, egui::Event::Key { key: Key::Escape, pressed: true, .. })
                                });
                            });
                        } else {
                            self.cancel_edit();
                            clear_formula_help_rect(ctx);
                            if let Some(fid) = ctx.memory(|m| m.focused()) {
                                ctx.memory_mut(|m| m.surrender_focus(fid));
                            }
                            for id in [egui::Id::new("grid_edit"), egui::Id::new("fx_edit")] {
                                if ctx.memory(|m| m.has_focus(id)) {
                                    ctx.memory_mut(|m| m.surrender_focus(id));
                                }
                                ui_kit::reset_text_edit_ime_state(ctx, id);
                            }
                            ctx.memory_mut(|m| m.stop_text_input());
                        }
                    }
                }
                EditKeyIntent::SwitchTabForRef { backwards } => {
                    if !self.editing.as_mut().is_some_and(|ed| ed.guard_ime_keys(ctx))
                        && ctx.input_mut(|i| snap.consume_press(i, Key::Tab))
                    {
                        let n = self.workspace.tabs.len();
                        let next = (self.workspace.active_tab + if backwards { n - 1 } else { 1 }) % n;
                        self.switch_tab_for_ref(next);
                    }
                }
                EditKeyIntent::CommitAndFlashFill => {
                    if !self.editing.as_mut().is_some_and(|ed| ed.guard_ime_keys(ctx))
                        && ctx.input_mut(|i| snap.consume_press(i, Key::E))
                    {
                        self.commit_edit(None);
                        if self.editing.is_none() {
                            clear_formula_help_rect(ctx);
                        }
                        for id in [egui::Id::new("grid_edit"), egui::Id::new("fx_edit")] {
                            if ctx.memory(|m| m.has_focus(id)) {
                                ctx.memory_mut(|m| m.surrender_focus(id));
                            }
                            if self.editing.is_none() {
                                ui_kit::reset_text_edit_ime_state(ctx, id);
                            }
                        }
                        if self.editing.is_none() && self.editor.dv_alert.is_none() {
                            self.flash_fill_from_shortcut();
                        }
                    }
                }
                EditKeyIntent::OpenFormatFont => {
                    if !self.editing.as_mut().is_some_and(|ed| ed.guard_ime_keys(ctx))
                        && ctx.input_mut(|i| snap.consume_press(i, Key::Num1))
                    {
                        self.open_inline_format_font_dialog();
                    }
                }
                EditKeyIntent::InsertCurrentDatetime { time } => {
                    if !self.editing.as_mut().is_some_and(|ed| ed.guard_ime_keys(ctx))
                        && let Some((key, _)) = snap.datetime_press()
                        && ctx.input_mut(|i| snap.consume_press(i, key))
                    {
                        self.insert_current_datetime_in_edit(time, ctx);
                    }
                }
                EditKeyIntent::None => {}
            }
            return;
        }

        if key_dispatch::is_modal_blocked(&dispatch_ctx) {
            self.sync_alt_chord_on_bypass(&snap);
            return;
        }

        // 序列下拉打开时键盘接管：↑↓ 移动、Enter 选、Esc 关
        if let Some((dr, dc)) = self.interaction.dv_open {
            self.refresh_dv_source(dr, dc);
            self.refresh_dv_filter();
            let count = self.dv_item_count();
            if self.caches.dv_cache.is_empty() {
                self.interaction.dv_open = None;
            } else if !ui_kit::text_edit_ime_busy(ctx, grid::dv_search_id())
                && !ui_kit::ime_event_in_frame(ctx)
                && !ui_kit::text_edit_context_menu_open(ctx, grid::dv_search_id())
            {
                match key_dispatch::classify_dv_dropdown_key(&snap, count) {
                    DvKeyIntent::Close => {
                        self.sync_alt_chord_on_bypass(&snap);
                        self.interaction.dv_open = None;
                        self.status = "已关闭序列下拉（未写入）".into();
                        return;
                    }
                    DvKeyIntent::MoveNext => {
                        self.sync_alt_chord_on_bypass(&snap);
                        self.interaction.dv_hilite = (self.interaction.dv_hilite + 1) % count;
                        return;
                    }
                    DvKeyIntent::MovePrev => {
                        self.sync_alt_chord_on_bypass(&snap);
                        self.interaction.dv_hilite = (self.interaction.dv_hilite + count - 1) % count;
                        return;
                    }
                    DvKeyIntent::Accept => {
                        self.sync_alt_chord_on_bypass(&snap);
                        let v = self.dv_item_at(self.interaction.dv_hilite.min(count - 1)).clone();
                        if !sheetcore::dv::find(&self.wb.sheet(self.sheet_idx).dv, dr, dc)
                            .is_some_and(|d| d.multi_select)
                        {
                            self.interaction.dv_open = None;
                        }
                        self.dv_pick_apply(dr, dc, &v);
                        return;
                    }
                    DvKeyIntent::None => {}
                }
            }
        }
        if self.handle_flash_ghost_key(ctx) {
            self.sync_alt_chord_on_bypass(&snap);
            return;
        }
        if snap.event_alt_down {
            self.sync_alt_chord_on_bypass(&snap);
            if !self.try_open_pivot_filter_at_sel() {
                self.dv_open_for_selection();
            }
            return;
        }

        // 文件级快捷键（Ctrl+S / Ctrl+Z / Ctrl+Y）
        if self.handle_file_shortcuts(ctx) {
            self.sync_alt_chord_on_bypass(&snap);
            return;
        }

        // 阶段 2：KeyTips 之前的常用格式 / 结构 / 分级显示 / 文本框快捷键
        // 提示键 B 按下之后才按 Ctrl，不能把它当成 Ctrl+B。正常组合键仍优先。
        // A plain tab letter after releasing Alt can arrive in the same
        // frame. Its own lack of modifiers distinguishes it from Alt+H.
        if self.chrome.alt_down && !self.chrome.alt_chord_used
            && !snap.modifiers.alt && !snap.pointer_any_click && !snap.pointer_any_down
            && ctx.input(key_dispatch::next_keytip_press)
                .is_some_and(|(press, _)| key_dispatch::keytip_tab_choice(&press).is_some())
        {
            self.chrome.alt_down = false;
            self.chrome.keytips = !self.chrome.keytips;
            self.chrome.keytip_tab = None;
            self.chrome.keytip_prefix.clear();
        }
        let ordered_keytips = self.chrome.keytips && !self.chrome.alt_down
            && !snap.modifiers.alt && !snap.pointer_any_click;
        let mut tip_press = if ordered_keytips {
            ctx.input(key_dispatch::next_keytip_press)
        } else {
            None
        };
        let grid_shortcut = if tip_press.as_ref()
            .is_some_and(|(press, _)| key_dispatch::pressed_key_char(press).is_some())
        {
            GridShortcutIntent::None
        } else {
            key_dispatch::classify_grid_shortcut(&dispatch_ctx, &snap)
        };
        if grid_shortcut != GridShortcutIntent::None {
            self.sync_alt_chord_on_bypass(&snap);
        }
        match grid_shortcut {
            GridShortcutIntent::RibbonAction(act) => {
                self.ribbon_action(act, ctx);
                return;
            }
            GridShortcutIntent::SelectRegionOrAll => {
                self.select_region_or_all();
                return;
            }
            GridShortcutIntent::StartFilter => {
                self.start_filter();
                return;
            }
            GridShortcutIntent::AutoSum => {
                self.auto_sum();
                return;
            }
            GridShortcutIntent::OpenHyperlinkDialog => {
                self.open_hyperlink_dialog();
                return;
            }
            GridShortcutIntent::SwitchTab { backwards } => {
                let n = self.workspace.tabs.len();
                let next = (self.workspace.active_tab + if backwards { n - 1 } else { 1 }) % n;
                self.switch_tab_for_ref(next);
                return;
            }
            GridShortcutIntent::InsertCurrentDatetime { time } => {
                self.insert_current_datetime(time);
                return;
            }
            GridShortcutIntent::SelectWholeCol => {
                self.select_whole_col();
                return;
            }
            GridShortcutIntent::SelectWholeRow => {
                self.select_whole_row();
                return;
            }
            GridShortcutIntent::SelectVisibleCells => {
                self.chrome.keytips = false;
                self.chrome.keytip_tab = None;
                self.select_special(wps_menus::SpecialTarget::VisibleCells);
                return;
            }
            GridShortcutIntent::PivotRefresh { all } => {
                self.chrome.keytips = false;
                self.chrome.keytip_tab = None;
                self.run_pivot_command(if all { "PivotRefreshAll" } else { "PivotRefresh" });
                return;
            }
            GridShortcutIntent::OpenGotoDialog => {
                self.open_goto_dlg(0);
                return;
            }
            GridShortcutIntent::JumpPrecedents { all } => {
                self.jump_precedents_or_dependents(true, all);
                return;
            }
            GridShortcutIntent::JumpDependents { all } => {
                self.jump_precedents_or_dependents(false, all);
                return;
            }
            GridShortcutIntent::ClearBorders => {
                ctx.input_mut(|i| {
                    i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, Key::Minus);
                });
                self.ribbon_action("BorderNone", ctx);
                return;
            }
            GridShortcutIntent::DeleteCellsOrAxis | GridShortcutIntent::InsertCellsOrAxis => {
                let insert = grid_shortcut == GridShortcutIntent::InsertCellsOrAxis;
                ctx.input_mut(|i| {
                    if insert {
                        i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, Key::Equals);
                        i.consume_key(egui::Modifiers::COMMAND, Key::Plus);
                    } else {
                        i.consume_key(egui::Modifiers::COMMAND, Key::Minus);
                        i.consume_key(egui::Modifiers::CTRL, Key::Minus);
                    }
                });
                ctx_menu_ops::run_selected_axis(self, insert, ctx);
                return;
            }
            GridShortcutIntent::OutlineGroup { group } => {
                self.chrome.keytips = false;
                self.chrome.keytip_tab = None;
                self.chrome.keytip_prefix.clear();
                if self.pivot_at_sel().is_some() {
                    self.run_pivot_command(if group {
                        "PivotGroupSelection"
                    } else {
                        "PivotUngroup"
                    });
                } else if group {
                    self.group_selection();
                } else {
                    self.ungroup_selection();
                }
                return;
            }
            GridShortcutIntent::SetRowsHidden { unhide } => {
                let rects = self.sel_rects();
                let intervals = ctx_menu_ops::selected_axis_intervals(&rects, false);
                if intervals.len() > 1 {
                    structural_ops::set_rows_hidden_intervals_undoable(self, &intervals, !unhide);
                } else if let Some(&(r1, r2)) = intervals.first() {
                    self.set_rows_hidden_undoable(r1, r2, !unhide);
                }
                return;
            }
            GridShortcutIntent::SetColsHidden { unhide } => {
                let rects = self.sel_rects();
                let intervals = ctx_menu_ops::selected_axis_intervals(&rects, true);
                if intervals.len() > 1 {
                    structural_ops::set_cols_hidden_intervals_undoable(self, &intervals, !unhide);
                } else if let Some(&(c1, c2)) = intervals.first() {
                    self.set_cols_hidden_undoable(c1, c2, !unhide);
                }
                return;
            }
            GridShortcutIntent::ApplyNumberFormat { format, label } => {
                if self.apply_repeatable_number_format(format.to_string()) {
                    self.status = format!("已应用{label}");
                }
                return;
            }
            GridShortcutIntent::DeleteSelectedTextbox => {
                if self.interaction.selected_shape().is_some() {
                    self.tb_delete_selected();
                    return;
                }
            }
            GridShortcutIntent::None => {}
        }

        // 阶段 3：Alt KeyTips 状态机
        let mut kt = KeyTipsState {
            active: self.chrome.keytips,
            tab: self.chrome.keytip_tab,
            prefix: std::mem::take(&mut self.chrome.keytip_prefix),
            alt_down: self.chrome.alt_down,
            alt_chord_used: self.chrome.alt_chord_used,
        };
        let mut consumed_tip = false;
        let kt_outcome = if ordered_keytips {
            loop {
                let Some((press, range)) = tip_press else {
                    break KeyTipsOutcome::Continue;
                };
                let outcome = key_dispatch::step_keytips(&mut kt, &press, || self.keytip_actions());
                if outcome == KeyTipsOutcome::Continue && !press.key_pressed(Key::Escape) {
                    break outcome;
                }
                ctx.input_mut(|i| {
                    let from = range.start;
                    i.events.drain(range);
                    if key_dispatch::pressed_key_char(&press).is_some() {
                        let held = &mut self.chrome.held_command_keys;
                        held.push(press.pressed_keys[0]);
                        key_dispatch::filter_command_repeats(i, held, from);
                    }
                });
                consumed_tip = true;
                match outcome {
                    KeyTipsOutcome::SelectTab(idx) => {
                        // 同帧下一次按键要查询刚选中的页签，不能仍用之前的命令列表。
                        self.chrome.keytip_tab = Some(idx);
                        self.chrome.ribbon_tab = idx;
                        self.chrome.ribbon_collapsed = false;
                    }
                    KeyTipsOutcome::Consumed => {}
                    KeyTipsOutcome::Continue if kt.active => {
                        self.chrome.keytip_tab = kt.tab;
                    }
                    other => break other,
                }
                tip_press = ctx.input(key_dispatch::next_keytip_press);
            }
        } else {
            key_dispatch::step_keytips(&mut kt, &snap, || self.keytip_actions())
        };
        if ordered_keytips && kt.active && Self::incoming_cell_text(ctx) {
            // 未配对的文字（含输入法）交回网格时一并退出提示模式。
            kt.active = false;
            kt.tab = None;
            kt.prefix.clear();
        }
        self.chrome.keytips = kt.active;
        self.chrome.keytip_tab = kt.tab;
        self.chrome.keytip_prefix = kt.prefix;
        self.chrome.alt_down = kt.alt_down;
        self.chrome.alt_chord_used = kt.alt_chord_used;
        match kt_outcome {
            KeyTipsOutcome::Consumed => return,
            KeyTipsOutcome::OpenBackstage => {
                self.app.backstage = true;
                self.app.backstage_page = 0;
                return;
            }
            KeyTipsOutcome::SelectTab(idx) => {
                self.chrome.ribbon_tab = idx;
                self.chrome.ribbon_collapsed = false;
            }
            KeyTipsOutcome::TriggerRibbonAction(action) => {
                if let Some(popup) = self.chrome.ribbon.tabs.get(self.chrome.ribbon_tab)
                    .and_then(|tab| ribbon::ui::keytip_popup(ctx, tab, &action))
                {
                    self.chrome.ribbon_sub = None;
                    self.chrome.ribbon_popup = Some(popup);
                    return;
                }
                let target = (self.doc_uid, self.wb.sheet(self.sheet_idx).identity, self.sel);
                self.ribbon_action(&action, ctx);
                // 仅在命令完成后网格仍拥有原目标时继续交付独立键入。
                if !Self::incoming_cell_text(ctx) || self.editing.is_some()
                    || ctx.wants_keyboard_input()
                    || !frame_pipeline::is_clean_grid_typing_surface(self.has_any_non_grid_overlay(), ctx)
                    || target != (self.doc_uid, self.wb.sheet(self.sheet_idx).identity, self.sel)
                {
                    return;
                }
            }
            KeyTipsOutcome::Continue => {}
        }
        // 后续快捷键与导航不能再看见刚处理过的提示键。
        let snap = if consumed_tip { KeyFrameSnapshot::from_egui(ctx) } else { snap };
        if debug_flags::keytip_log() && (self.chrome.keytips || self.chrome.keytip_tab.is_some()) {
            eprintln!(
                "[keytip] active={} tab={:?} ribbon_tab={}",
                self.chrome.keytips, self.chrome.keytip_tab, self.chrome.ribbon_tab
            );
        }

        // Esc 优先退出形状绘制模式 / 关闭形状浮层 / 取消形状选中
        if !self.chrome.dialog_modal && self.editing.is_none() && snap.key_pressed(Key::Escape) {
            if self.interaction.tb_insert {
                self.tb_cancel_draw_mode();
                self.status = "已退出绘图模式".into();
                return;
            }
            if let Some(cm) = self.interaction.chart_ctx_menu.as_mut() {
                ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
                if cm.mini_tab.is_some() {
                    cm.mini_tab = None;
                } else if cm.submenu.is_some() {
                    cm.submenu = None;
                } else {
                    self.interaction.chart_ctx_menu = None;
                }
                return;
            }
            if self.interaction.tb_ctx_menu.is_some() || self.interaction.tb_change_picker.is_some() {
                self.interaction.tb_ctx_menu = None;
                self.interaction.tb_change_picker = None;
                return;
            }
            if self.interaction.selected_shape().is_some() {
                self.tb_select_single(None);
                return;
            }
            if self.interaction.canvas_focus().objects().is_some() {
                self.clear_canvas_focus();
                return;
            }
            if self.editor.last_paste.is_some()
                && !self.chrome.palette_open
                && !self.chrome.file_menu_open
                && self.dialogs.data.filter_popup.is_none()
                && self.pivot_ui.grid_filter.is_none()
            {
                self.dismiss_last_paste();
                ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
                return;
            }
        }

        // 阶段 4：剪贴板、查找、整页/边缘跳转与填充快捷键
        let post = key_dispatch::classify_post_keytips(&snap);
        if post.toggle_show_formulas {
            self.doc.view.show_formulas = !self.doc.view.show_formulas;
            self.status = if self.doc.view.show_formulas {
                "显示公式（再按 Ctrl+` 切回结果）".into()
            } else {
                "显示结果".into()
            };
        }
        if let Some(values_only) = self.clipboard.grid_paste.as_ref().and_then(|hook| hook.take()) {
            self.paste_clipboard(values_only, None);
            return;
        }
        match post.intent {
            PostKeyTipsIntent::Copy | PostKeyTipsIntent::Cut => {
                self.clip_copy(matches!(post.intent, PostKeyTipsIntent::Cut), ctx);
                return;
            }
            PostKeyTipsIntent::Paste { values_only } => {
                let text = ctx.input(|i| {
                    i.events.iter().find_map(|e| match e {
                        egui::Event::Paste(t) => Some(t.clone()),
                        _ => None,
                    })
                });
                self.paste_clipboard(values_only, text);
                return;
            }
            PostKeyTipsIntent::OpenFind { replace } => {
                self.find.tab = if replace { 1 } else { 0 };
                self.find_open_new_session();
                return;
            }
            PostKeyTipsIntent::OpenPasteSpecial => {
                self.chrome.keytips = false;
                self.chrome.keytip_tab = None;
                self.chrome.keytip_prefix.clear();
                self.dialogs.cell_sheet.paste_special = true;
                return;
            }
            PostKeyTipsIntent::JumpUsedCorner { home, extend } => {
                self.editor.idle_ime_composing = false;
                ctx.input_mut(|i| {
                    i.events.retain(|ev| {
                        !matches!(
                            ev,
                            egui::Event::Key {
                                key: Key::Home | Key::End,
                                pressed: true,
                                ..
                            }
                        )
                    });
                });
                self.commit_edit(None);
                let target = if home { (0, 0) } else { self.used_end() };
                self.navigate_grid_to(target, extend);
                return;
            }
            PostKeyTipsIntent::JumpRowStart { extend } => {
                self.editor.idle_ime_composing = false;
                ctx.input_mut(|i| {
                    i.events.retain(|ev| {
                        !matches!(
                            ev,
                            egui::Event::Key {
                                key: Key::Home,
                                pressed: true,
                                ..
                            }
                        )
                    });
                });
                self.commit_edit(None);
                let r = if extend { self.sel_end.0 } else { self.sel.0 };
                self.navigate_grid_to((r, 0), extend);
                return;
            }
            PostKeyTipsIntent::SwitchSheetRelative { delta } => {
                self.switch_sheet_relative(delta);
                return;
            }
            PostKeyTipsIntent::PageMove { down, extend } => {
                self.editor.idle_ime_composing = false;
                ctx.input_mut(|i| {
                    i.events.retain(|ev| {
                        !matches!(
                            ev,
                            egui::Event::Key {
                                key: Key::PageUp | Key::PageDown,
                                pressed: true,
                                ..
                            }
                        )
                    });
                });
                self.commit_edit(None);
                self.page_move(down, extend);
                return;
            }
            PostKeyTipsIntent::JumpDataEdge { dr, dc, extend } => {
                self.editor.idle_ime_composing = false;
                ctx.input_mut(|i| {
                    i.events.retain(|ev| {
                        !matches!(
                            ev,
                            egui::Event::Key {
                                key: Key::ArrowUp
                                    | Key::ArrowDown
                                    | Key::ArrowLeft
                                    | Key::ArrowRight,
                                pressed: true,
                                ..
                            }
                        )
                    });
                });
                self.commit_edit(None);
                let whole_rows = extend
                    && self.sel.1 == 0
                    && self.sel_end.1 == sheetcore::sync::MAX_COLS - 1;
                let whole_cols = extend
                    && self.sel.0 == 0
                    && self.sel_end.0 == sheetcore::sync::MAX_ROWS - 1;
                if (whole_rows && dr == 0 && dc != 0) || (whole_cols && dc == 0 && dr != 0) {
                    return;
                }
                let (r, c) = if whole_rows && dr != 0 && dc == 0 {
                    let (jr, _) = self.jump_edge_from((self.sel_end.0, self.sel.1), dr, 0);
                    (jr, sheetcore::sync::MAX_COLS - 1)
                } else if whole_cols && dc != 0 && dr == 0 {
                    let (_, jc) = self.jump_edge_from((self.sel.0, self.sel_end.1), 0, dc);
                    (sheetcore::sync::MAX_ROWS - 1, jc)
                } else {
                    let from = if extend { self.sel_end } else { self.sel };
                    self.jump_edge_from(from, dr, dc)
                };
                if whole_rows || whole_cols {
                    self.extend_grid_axis_to((r, c), whole_rows);
                } else {
                    self.navigate_grid_to((r, c), extend);
                }
                return;
            }
            PostKeyTipsIntent::OpenFormatDialog => {
                self.open_format_dialog();
                return;
            }
            PostKeyTipsIntent::RibbonAction(act) => {
                self.ribbon_action(act, ctx);
                return;
            }
            PostKeyTipsIntent::FillCmd { down } => {
                if down && self.interaction.selected_shape().is_some() {
                    self.tb_duplicate_selected();
                    return;
                }
                if down && let Some(ci) = self.interaction.selected_chart() {
                    self.duplicate_chart_at(ci);
                    return;
                }
                self.fill_cmd(down);
                return;
            }
            PostKeyTipsIntent::FlashFill => {
                self.flash_fill_from_shortcut();
                return;
            }
            PostKeyTipsIntent::None => {}
        }

        // 阶段 5：选中形状时的方向键微调与 F2/Enter 原地文字编辑（对标 WPS 键盘体验）
        // Text typed on an object must not reach an old cell or be carried
        // backwards into a shape editor opened by a later Enter in this frame.
        let (typed_before_motion, typed_cutoff) = if idle_ime_active {
            (true, usize::MAX)
        } else {
            ctx.input(|i| key_dispatch::idle_typed_precedes_motion(&i.events))
        };
        if typed_before_motion && !self.canvas_focus().is_grid() {
            return;
        }
        if let Some(sel_i) = self.interaction.selected_shape() {
            let motion_tb = key_dispatch::classify_grid_motion(&snap);
            if motion_tb.start_edit || (motion_tb.commit && motion_tb.dr == 1 && motion_tb.dc == 0) {
                ctx.input_mut(|i| {
                    i.consume_key(egui::Modifiers::NONE, Key::F2);
                });
                self.tb_begin_inline_edit(sel_i);
                return;
            }
            if !motion_tb.commit && (motion_tb.dr != 0 || motion_tb.dc != 0) {
                let arrow = snap.arrow_modifiers().unwrap_or_default();
                let step = if KeyFrameSnapshot::has_ctrl(arrow) {
                    1.0
                } else if arrow.shift {
                    16.0
                } else {
                    4.0
                };
                self.tb_nudge_selected(motion_tb.dc as f32 * step, motion_tb.dr as f32 * step);
                return;
            }
        }

        // 阶段 5：网格方向键 / Enter / Tab / Delete / Backspace / F2 与直接键入
        // 若本帧处于空闲网格 IME 组字/上屏保护，或可键入字符先于移动/提交键到达，
        // 则先在当前选中格开启内联编辑，杜绝先跳格再写到下一格；反之先执行网格移动并消费已处理按键。
        if !typed_before_motion {
            let motion = key_dispatch::classify_grid_motion(&snap);
            if (motion.del_clear || motion.bksp_edit) && self.interaction.canvas_focus().objects().is_some() {
                self.delete_selected_canvas_objects();
                ctx.input_mut(|i| {
                    i.events.retain(|ev| {
                        !matches!(
                            ev,
                            egui::Event::Key {
                                key: Key::Delete | Key::Backspace,
                                pressed: true,
                                ..
                            }
                        )
                    });
                });
                return;
            }
            if motion.del_clear || motion.bksp_edit {
                if motion.del_clear && self.interaction.selected_chart().is_some() {
                    self.delete_selected_chart();
                } else if let Some(i) = self.interaction.selected_picture() {
                    self.pic_delete(i);
                } else if motion.bksp_edit {
                    if !self.canvas_focus().is_grid() {
                        return;
                    }
                    ctx.input_mut(|i| {
                        i.events.retain(|ev| {
                            !matches!(
                                ev,
                                egui::Event::Key {
                                    key: Key::Backspace,
                                    pressed: true,
                                    ..
                                }
                            )
                        });
                    });
                    if !self.edit_blocked() {
                        let (ar, ac) = self.merge_anchor_at(self.sel.0, self.sel.1);
                        if self.cell_in_any_pivot(self.sheet_idx, ar, ac) {
                            self.status = "不能直接修改数据透视表的局部内容（请通过右侧字段列表或更改数据源调整）".into();
                        } else if self.write_preflight(&[(ar, ac)], "编辑单元格") {
                            self.begin_edit(Some(String::new()));
                        }
                    }
                    return;
                } else {
                    self.clear_values();
                }
                if motion.del_clear {
                    ctx.input_mut(|i| {
                        i.events.retain(|ev| {
                            !matches!(
                                ev,
                                egui::Event::Key {
                                    key: Key::Delete,
                                    pressed: true,
                                    ..
                                }
                            )
                        });
                    });
                }
            }
            if motion.commit || motion.dr != 0 || motion.dc != 0 {
                if motion.commit {
                    self.advance_active(motion.dr as i32, motion.dc as i32);
                    ctx.input_mut(|i| {
                        i.events.retain(|ev| {
                            !matches!(
                                ev,
                                egui::Event::Key {
                                    key: Key::Enter | Key::Tab,
                                    pressed: true,
                                    ..
                                }
                            )
                        });
                    });
                } else {
                    let extend = motion.extend;
                    let whole_rows = extend
                        && self.sel.1 == 0
                        && self.sel_end.1 == sheetcore::sync::MAX_COLS - 1;
                    let whole_cols = extend
                        && self.sel.0 == 0
                        && self.sel_end.0 == sheetcore::sync::MAX_ROWS - 1;
                    let whole_axis_noop = (whole_rows && motion.dr == 0 && motion.dc != 0)
                        || (whole_cols && motion.dc == 0 && motion.dr != 0);
                    if !whole_axis_noop {
                        let origin_cell = if extend { self.sel_end } else { self.sel };
                        let cur_merge = (!whole_rows && !whole_cols)
                            .then(|| self.merge_rect_at(origin_cell.0, origin_cell.1))
                            .flatten();
                        let mut nr = if motion.dr > 0 && !whole_cols {
                            let base = cur_merge.map_or(origin_cell.0, |(_, _, mr2, _)| mr2);
                            self.next_visible_row(base, true)
                        } else if motion.dr < 0 && !whole_cols {
                            let base = cur_merge.map_or(origin_cell.0, |(mr1, _, _, _)| mr1);
                            self.next_visible_row(base, false)
                        } else {
                            origin_cell.0
                        };
                        let mut nc = if motion.dc > 0 && !whole_rows {
                            let base = cur_merge.map_or(origin_cell.1, |(_, _, _, mc2)| mc2);
                            self.next_visible_col(base, true)
                        } else if motion.dc < 0 && !whole_rows {
                            let base = cur_merge.map_or(origin_cell.1, |(_, mc1, _, _)| mc1);
                            self.next_visible_col(base, false)
                        } else {
                            origin_cell.1
                        };
                        if whole_rows || whole_cols {
                            self.extend_grid_axis_to((nr, nc), whole_rows);
                        } else {
                            if extend && !self.wb.sheet(self.sheet_idx).merges.is_empty() {
                                let (cols, rows) = self.view_axes();
                                let sh = self.wb.sheet(self.sheet_idx);
                                let rect = self.sel_rect();
                                if motion.dr != 0 {
                                    nr = structural_ops::shrink_selection_edge(
                                        sh, rect, &rows, true, self.sel.0, origin_cell.0, nr,
                                    );
                                }
                                if motion.dc != 0 {
                                    nc = structural_ops::shrink_selection_edge(
                                        sh, rect, &cols, false, self.sel.1, origin_cell.1, nc,
                                    );
                                }
                            }
                            self.navigate_grid_to((nr, nc), extend);
                        }
                    }
                    ctx.input_mut(|i| {
                        i.events.retain(|ev| {
                            !matches!(
                                ev,
                                egui::Event::Key {
                                    key: Key::ArrowUp
                                        | Key::ArrowDown
                                        | Key::ArrowLeft
                                        | Key::ArrowRight,
                                    pressed: true,
                                    ..
                                }
                            )
                        });
                    });
                }
            }
            if motion.start_edit && self.canvas_focus().is_grid() {
                ctx.input_mut(|i| {
                    i.consume_key(egui::Modifiers::NONE, Key::F2);
                });
                self.begin_edit(None);
            }
        }
        // 直接打字（含中文输入法拼音 Preedit / 候选词 Commit）零延迟开启内联编辑，
        // 并就地消费已吸收的字符事件，杜绝同一帧后续 TextEdit 重复插入或首字母丢失。
        if self.editing.is_none() && self.canvas_focus().is_grid() {
            let (typed, has_ime_preedit) = ctx.input_mut(|i| {
                let mut acc = String::new();
                let mut preedit = false;
                let mut idx = 0usize;
                i.events.retain(|e| {
                    let cur = idx;
                    idx += 1;
                    if cur >= typed_cutoff {
                        return true;
                    }
                    match e {
                        egui::Event::Text(t)
                            if !t.is_empty() && !t.chars().next().unwrap().is_control() =>
                        {
                            acc.push_str(t);
                            false
                        }
                        egui::Event::Ime(egui::ImeEvent::Commit(t))
                            if !t.is_empty() && !t.chars().next().unwrap().is_control() =>
                        {
                            acc.push_str(t);
                            false
                        }
                        egui::Event::Ime(egui::ImeEvent::Preedit(t)) if !t.is_empty() => {
                            preedit = true;
                            true
                        }
                        _ => true,
                    }
                });
                (acc, preedit)
            });
            if !typed.is_empty() {
                self.begin_edit(Some(typed));
            } else if has_ime_preedit {
                self.begin_edit(Some(String::new()));
                if let Some(ed) = self.editing.as_mut() {
                    ed.preedit_only = true;
                }
            }
        }
    }

    /// 画表格：行列标题、单元格、选区、远端光标

    /// 选中或按 Shift/Ctrl 扩展/追加整列或整行表头选区：
    /// - 普通点击：单选目标行/列；
    /// - Shift+点击：以当前锚点（`self.sel`）连续扩选到目标行/列，再次 Shift+点击仍保持原锚点；
    /// - Ctrl+点击：未完全选中时追加目标行/列；已完全选中时反选扣除（保留至少 1 格）；
    /// - Ctrl+Shift+点击：保留 `extra_sel`，并从当前锚点连续扩选到目标行/列。
    fn select_axis_header(&mut self, index: u32, columns: bool, add: bool, extend: bool) -> bool {
        structural_ops::select_axis_header(self, index, columns, add, extend)
    }

    pub(crate) fn clear_grid_press(&mut self) {
        self.interaction.grid_press = None;
        self.interaction.grid_press_mode = grid::GridPressMode::None;
    }

    /// 跳转和方向键共用同一选区提交路径。只有成功替换选区才丢弃旧的闭合矩形。
    fn navigate_grid_to(&mut self, target: (u32, u32), extend: bool) {
        if extend {
            if self.apply_selection_span(self.sel, target, false) {
                // 另一行/列上的合并块可能把边界撑过锚点。已退回锚点的轴保留
                // 键盘落点，下一次按键才能越过锚点，完整高亮仍取闭合矩形。
                let mut end = self.sel_end;
                if target.0 == self.sel.0 {
                    end.0 = target.0;
                }
                if target.1 == self.sel.1 {
                    end.1 = target.1;
                }
                if end != self.sel_end {
                    self.interaction.nav_rect = Some(self.sel_rect());
                    self.sel_end = end;
                }
                self.ensure_cell_visible(target.0, target.1);
            }
            return;
        }
        let anchor = self.merge_anchor_at(target.0, target.1);
        if self.sel_blocked_at(anchor.0, anchor.1) {
            self.block_selection();
            return;
        }
        self.interaction.nav_rect = None;
        self.sel = anchor;
        self.sel_end = anchor;
        self.doc.view.extra_sel.clear();
        self.doc.view.bump_extra_sel_rev();
        self.ensure_visible();
    }

    fn extend_grid_axis_to(&mut self, target: (u32, u32), whole_rows: bool) {
        if self.rect_sel_blocked(self.sel, target) {
            self.block_selection();
            return;
        }
        self.interaction.nav_rect = None;
        self.sel_end = target;
        if whole_rows {
            self.ensure_row_visible(target.0);
        } else {
            self.ensure_col_visible(target.1);
        }
    }

    pub(crate) fn expand_single_merge_rect(&self, rect: grid::CellRect) -> grid::CellRect {
        structural_ops::expand_single_merge_rect(self, &self.wb, self.sheet_idx, rect)
    }

    /// 计算矩形选区覆盖到的合并单元格最小闭包（整行/整列选区保持不外扩）。
    pub(crate) fn expand_merge_closure_rect(&self, rect: grid::CellRect) -> grid::CellRect {
        if (rect.0 == 0 && rect.2 == sheetcore::sync::MAX_ROWS - 1)
            || (rect.1 == 0 && rect.3 == sheetcore::sync::MAX_COLS - 1)
        {
            return rect;
        }
        let sh = self.wb.sheet(self.sheet_idx);
        if sh.merges.is_empty() {
            return rect;
        }
        if self.caches.cf_inputs.merges.matches(sh) {
            return self.caches.cf_inputs.merges.expand_rect_closure(rect);
        }
        // 首帧或合并版本变化时先查工作表索引。普通选区无需重建缓存，
        // 需要向外扩展时与已绘制网格走同一个有界算法。
        let (top, left, bottom, right) = rect;
        if sh.merges.overlapping_rect(top, left, bottom, right).iter()
            .all(|&(a, b, c, d)| a >= top && b >= left && c <= bottom && d <= right)
        {
            return rect;
        }
        let mut cache = grid_render_cache::MergeCache::default();
        cache.ensure(sh, self.doc_gen, self.workspace.wb_epoch);
        cache.expand_rect_closure(rect)
    }

    /// 将交互选区从 `anchor` 扩展到 `target` 并自动合入跨边界合并单元格的完整闭包。
    /// - 若闭包仍仅为 `anchor` 所在的单个单元格/合并块，收敛回单格锚点避免点击微抖撕裂合并块；
    /// - 反向跨越合并块导致锚点落入闭包内部时，通过 `nav_rect` 保持完整选区且活动格留在锚点。
    pub(crate) fn apply_selection_span(
        &mut self,
        anchor: (u32, u32),
        target: (u32, u32),
        shift_swap: bool,
    ) -> bool {
        let raw = grid::normalize_cell_rect(anchor, target);
        let closed = self.expand_merge_closure_rect(raw);
        if self.rect_sel_blocked((closed.0, closed.1), (closed.2, closed.3)) {
            self.block_selection();
            return false;
        }
        let anchor_single = self.expand_single_merge_rect((anchor.0, anchor.1, anchor.0, anchor.1));
        if closed == anchor_single {
            self.interaction.nav_rect = None;
            let anchor_cell = (anchor_single.0, anchor_single.1);
            self.sel = anchor_cell;
            self.sel_end = anchor_cell;
            return true;
        }
        if shift_swap {
            let target_anchor = self.merge_anchor_at(target.0, target.1);
            if grid::normalize_cell_rect(anchor, target_anchor) == closed {
                self.interaction.nav_rect = None;
                self.sel = target_anchor;
                self.sel_end = anchor;
            } else {
                self.sel = target_anchor;
                self.sel_end = anchor;
                self.interaction.nav_rect = Some(closed);
            }
        } else {
            let anchor_cell = (anchor_single.0, anchor_single.1);
            let end_r = if target.0 >= anchor_cell.0 {
                closed.2
            } else {
                closed.0
            };
            let end_c = if target.1 >= anchor_cell.1 {
                closed.3
            } else {
                closed.1
            };
            let far = (end_r, end_c);
            if grid::normalize_cell_rect(anchor_cell, far) == closed {
                self.interaction.nav_rect = None;
                self.sel = anchor_cell;
                self.sel_end = far;
            } else {
                self.sel = anchor_cell;
                self.sel_end = far;
                self.interaction.nav_rect = Some(closed);
            }
        }
        true
    }

    pub(crate) fn expanded_sel_rects(&self) -> Vec<grid::CellRect> {
        structural_ops::expanded_sel_rects(self, &self.wb, self.sheet_idx)
    }

    /// 从多选区快照中扣除 `cut`；若扣除后为空则保持原选区不变，确保选区永不为空。
    pub(crate) fn apply_deselect_from_snapshot(
        &mut self,
        before_rects: &[grid::CellRect],
        cut: grid::CellRect,
        before_sel: (u32, u32),
        before_sel_end: (u32, u32),
        before_nav_rect: Option<grid::CellRect>,
        before_extra: &[grid::CellRect],
    ) {
        structural_ops::apply_deselect_from_snapshot(
            self,
            before_rects,
            cut,
            before_sel,
            before_sel_end,
            before_nav_rect,
            before_extra,
        );
    }

    fn axis_drag_targets(
        &mut self,
        anchor: u32,
        columns: bool,
    ) -> Option<std::sync::Arc<[(u32, f32)]>> {
        let ranges = structural_ops::axis_drag_targets(self, anchor, columns)?;
        Some(self.prepare_axis_resize(anchor, columns, ranges))
    }

    pub(crate) fn selection_index(&self) -> std::sync::Arc<selection_index::SelectionIndex> {
        let sh = self.wb.sheet(self.sheet_idx);
        let key = selection_index::SelectionIndexKey::compute(
            sh.identity,
            sh.merges_revision(),
            self.sel_rect(),
            self.doc.view.extra_sel_rev,
            &self.doc.view.extra_sel,
        );
        {
            let guard = self.caches.cf_inputs.selection_index.borrow();
            if let Some(cached) = guard.as_ref()
                && cached.key() == key
            {
                return std::sync::Arc::clone(cached);
            }
        }
        let has_merges = !sh.merges.is_empty();
        let merges_cached = has_merges && self.caches.cf_inputs.merges.matches(sh);
        let built = std::sync::Arc::new(selection_index::SelectionIndex::build(
            key,
            &self.doc.view.extra_sel,
            has_merges,
            |r, c| {
                if merges_cached {
                    self.caches.cf_inputs.merges.at(r, c)
                } else {
                    sh.merge_at(r, c)
                }
            },
            |rect| self.expand_merge_closure_rect(rect),
        ));
        *self.caches.cf_inputs.selection_index.borrow_mut() = Some(std::sync::Arc::clone(&built));
        built
    }

    pub(crate) fn dv_find_cached<'a>(
        &self,
        sh: &'a sheetcore::Sheet,
        r: u32,
        c: u32,
    ) -> Option<&'a sheetcore::dv::DataValidation> {
        if sh.dv.is_empty() {
            return None;
        }
        if sh.dv.len() <= 4 {
            return sheetcore::dv::find(&sh.dv, r, c);
        }
        let key = selection_index::DvIndexCacheKey::compute(
            sh.identity,
            self.workspace.wb_epoch,
            self.doc_gen,
            &sh.dv,
        );
        {
            let guard = self.caches.cf_inputs.dv_index.borrow();
            if let Some(cached) = guard.as_ref()
                && cached.key == key
            {
                return cached.index.find(&sh.dv, r, c);
            }
        }
        let index = sheetcore::dv::DvIndex::new(&sh.dv);
        let found = index.find(&sh.dv, r, c);
        *self.caches.cf_inputs.dv_index.borrow_mut() = Some(selection_index::DvIndexCache {
            key,
            index,
        });
        found
    }

    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> {
        let mut v: Vec<(u32, u32, u32, u32)> = self.doc.view.extra_sel.clone();
        v.push(self.expand_single_merge_rect(self.sel_rect()));
        v
    }

    /// 规范化后的选区 (r1, c1, r2, c2)
    fn sel_rect(&self) -> (u32, u32, u32, u32) {
        if let Some((r1, c1, r2, c2)) = self.interaction.nav_rect {
            // 活动格已经离开矩形（查找/撤销/外部跳转）时，即使某个入口忘了清
            // nav_rect，也不能再把旧矩形当成当前选区。
            if self.sel.0 >= r1 && self.sel.0 <= r2 && self.sel.1 >= c1 && self.sel.1 <= c2 {
                return (r1, c1, r2, c2);
            }
        }
        let (r1, r2) = (self.sel.0.min(self.sel_end.0), self.sel.0.max(self.sel_end.0));
        let (c1, c2) = (self.sel.1.min(self.sel_end.1), self.sel.1.max(self.sel_end.1));
        (r1, c1, r2, c2)
    }

    /// 选区左上角的样式（工具栏按钮显示当前状态）
    /// 小数位 +1/−1：把当前区域的小数格式改成 n±1 位（按字节索引操作，支持中文前缀、百分比与多段格式）
    fn decimals(&mut self, delta: i32) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let cur = self.current_style();
        let src = if cur.format.is_empty() || cur.format.eq_ignore_ascii_case("general") {
            "0".to_string()
        } else {
            cur.format.clone()
        };
        let Some(next) = cell_edit_ops::adjust_format_decimals(&src, delta) else {
            return;
        };
        self.apply_style(move |s| s.format = next.clone());
    }
}

impl SheetApp {

    /// 自动求和：当前格上方连续数字 → =SUM(首:末)
    fn auto_sum(&mut self) {
        self.auto_func("SUM");
    }

    /// WPS 自动求和 / 平均值 / 计数：委托给 auto_func_wps（上探空则左探，单格进确认编辑态）
    fn auto_func(&mut self, func: &str) {
        self.auto_func_wps(func);
    }

    fn after_clear_wrap_shrink(&mut self, before_id: Option<u64>) {
        let after_id = self.undo.top_undo_id();
        if after_id != before_id && !self.wb.sheet(self.sheet_idx).auto_row_heights.is_empty() {
            self.sync_sel_rows_for_wrap(false, true, None, after_id);
        }
    }

    /// 只清内容，保留格式/批注（Excel「清除内容」）
    fn clear_values(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let before_id = self.undo.top_undo_id();
        let rects = self.sel_rects();
        let total_cells: u64 = rects
            .iter()
            .map(|&(r1, c1, r2, c2)| {
                (u64::from(r2.saturating_sub(r1)) + 1)
                    .saturating_mul(u64::from(c2.saturating_sub(c1)) + 1)
            })
            .sum();
        if self.interaction.selected_sheets.len() <= 1 && total_cells > 0 && total_cells <= 256 {
            let mut coords = Vec::with_capacity(total_cells as usize);
            let sh = self.wb.sheet(self.sheet_idx);
            for &(r1, c1, r2, c2) in &rects {
                for r in r1..=r2 {
                    if sh.hidden_rows.contains(&r) {
                        continue;
                    }
                    for c in c1..=c2 {
                        coords.push((r, c));
                    }
                }
            }
            coords.sort_unstable();
            coords.dedup();
            if !coords.is_empty() && self.clear_cells_with_cascade_clear(&coords) {
                self.after_clear_wrap_shrink(before_id);
                return;
            }
        }
        fill_ops::clear_values(self);
        self.after_clear_wrap_shrink(before_id);
    }

    /// 清除格式（保留内容）
    fn clear_formats(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let before_id = self.undo.top_undo_id();
        fill_ops::clear_formats(self);
        self.after_clear_wrap_shrink(before_id);
    }

    /// 清除全部（内容 + 格式），一次事务、一步撤销
    fn clear_all(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let before_id = self.undo.top_undo_id();
        fill_ops::clear_all(self);
        self.after_clear_wrap_shrink(before_id);
    }

    /// 统一的 ClearContents/ClearFormats/ClearAll 命令：整列/整行/全表走 O(sparse) 路径避免爆内存
    fn clear_rects(&mut self, part: ClearPart) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let before_id = self.undo.top_undo_id();
        fill_ops::clear_rects(self, part);
        self.after_clear_wrap_shrink(before_id);
    }

    /// 填充柄向内拖回清除尾部矩形：走统一 `visible_rects_for_filter` + `AccessRequirements` +
    /// `execute_cell_batch_values_edit`（自动尊重筛选隐藏行、透视表/CSE 数组、保护/锁与富文本清理）。
    pub(crate) fn clear_fill_drag_tail_rect(&mut self, rect: (u32, u32, u32, u32)) -> bool {
        let si = self.sheet_idx;
        let vis_rects = self.visible_rects_for_filter(&[rect]);
        if vis_rects.is_empty() {
            self.status = "选区内没有可见单元格（筛选隐藏行已保留）".into();
            return false;
        }
        if vis_rects
            .iter()
            .any(|&vr| self.rect_overlaps_any_pivot(si, vr))
        {
            self.status =
                "不能直接清除数据透视表的局部内容（请全选透视表按 Delete 或右键「删除透视表」）"
                    .into();
            return false;
        }
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
        req.content_rects = vis_rects.clone();
        if !self.preflight_access(&req, "填充柄清除").is_ok() {
            return false;
        }
        let writes: Vec<sheetcore::tx::CellWrite> = {
            let sh = self.wb.sheet(si);
            let mut out = Vec::new();
            for &vr in &vis_rects {
                for (pos, _) in sh.iter_rect(vr) {
                    if sh.authored_input(pos.row, pos.col).is_some()
                        || sh.rich.contains_key(&(pos.row, pos.col))
                    {
                        out.push(sheetcore::tx::CellWrite::cell(
                            pos.row,
                            pos.col,
                            sheetcore::Cell::default(),
                        ));
                    }
                }
            }
            out
        };
        if writes.is_empty() {
            return false;
        }
        let focus = (si, writes[0].row, writes[0].col);
        match self.execute_cell_batch_values_edit(
            sheetcore::tx::CellBatchIntent::new(si, writes),
            "填充柄清除",
            focus,
        ) {
            Ok(crate::tx_exec::ValuesBatchOutcome::Committed(_))
            | Ok(crate::tx_exec::ValuesBatchOutcome::QueuedInRoom) => true,
            Ok(crate::tx_exec::ValuesBatchOutcome::NoOp) => false,
            Err(sheetcore::tx::TxError::WriteBlocked | sheetcore::tx::TxError::CollabRejected) => {
                false
            }
            Err(err) => {
                self.status = err.message().into();
                false
            }
        }
    }

    /// 单元格样式库的 5 个预设（真写入 CellStyle）
    fn apply_style_preset(&mut self, kind: &str) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        fill_ops::apply_style_preset(self, kind);
    }

    /// 填充：把选区第一可见行复制到其余可见行（值、公式、样式、数据验证，自动跳过筛选隐藏行）
    fn fill_down(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        fill_ops::fill_down(self);
    }
    /// 表格汇总行：加一行 SUBTOTAL(109,…)，再点一次去掉
    fn toggle_totals_row(&mut self, table_name: &str) {
        structural_ops::toggle_totals_row(self, table_name);
    }

    /// 切换表格汇总行当前列的 SUBTOTAL 聚合函数（sum / average / count / countNums / max / min / stdDev / var / none）
    fn set_table_totals_fn(&mut self, fn_name: &str) {
        structural_ops::set_table_totals_fn(self, fn_name);
    }

    /// 拖动选区移动（dr/dc 可正可负）：值、样式、批注、富文本、超链接一起搬
    fn move_selection_by(&mut self, dr: i64, dc: i64) {
        let before = (self.sel, self.sel_end);
        fill_ops::move_selection_by(self, dr, dc);
        if (self.sel, self.sel_end) != before {
            self.interaction.nav_rect = None;
        }
    }

    // An insert-and-move records its own combined structural history after this step.
    fn move_selection_with_history(&mut self, dr: i64, dc: i64, record_history: bool) -> bool {
        let before = (self.sel, self.sel_end);
        let ok = fill_ops::move_selection_with_history(self, dr, dc, record_history);
        if ok && (self.sel, self.sel_end) != before {
            self.interaction.nav_rect = None;
        }
        ok
    }

    /// Shift+拖动：把选区「插」到目标位置（整行下移 / 整列右移），Excel 的 shift 拖放
    fn shift_insert_by(&mut self, dr: i64, dc: i64) {
        let before = (self.sel, self.sel_end);
        fill_ops::shift_insert_by(self, dr, dc);
        if (self.sel, self.sel_end) != before {
            self.interaction.nav_rect = None;
        }
    }

    /// Ctrl+拖动选区边框：复制到新位置（源保留）
    fn copy_selection_by(&mut self, dr: i64, dc: i64) {
        let before = (self.sel, self.sel_end);
        fill_ops::copy_selection_by(self, dr, dc);
        if (self.sel, self.sel_end) != before {
            self.interaction.nav_rect = None;
        }
    }
    /// 算一遍简转繁的差异（不动数据），供预览对话框显示
    fn zh_preview_scan(&mut self) {
        small_dialogs::review_security::zh_preview_scan(self);
    }

    /// 按预览列表逐条写入（跨表也用这个，一个撤销事务）
    fn zh_apply_preview(&mut self) {
        small_dialogs::review_security::zh_apply_preview(self);
    }

    fn zh_preview_window(&mut self, ctx: &egui::Context) {
        small_dialogs::review_security::zh_preview_window(self, ctx);
    }

    /// 只修指定的几格（双击列表行时用）
    fn proof_fix_cells(&mut self, cells: Vec<(u32, u32)>) {
        small_dialogs::review_security::proof_fix_cells(self, cells);
    }

    /// 按当前规则修正：only_sel=true 只修当前选中的那一格
    fn proof_apply_fix(&mut self, only_sel: bool) {
        small_dialogs::review_security::proof_apply_fix(self, only_sel);
    }

    /// 分级显示设置：明细位置（上/下、左/右）+ 是否显示分级符号
    fn outline_settings_window(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::outline_settings_window(self, ctx);
    }

    /// 按当前范围重扫：整表或选区
    fn proof_rescan(&mut self) {
        small_dialogs::review_security::proof_rescan(self);
    }

    fn open_proof(&mut self) {
        small_dialogs::review_security::open_proof(self);
    }

    fn proof_window(&mut self, ctx: &egui::Context) {
        small_dialogs::review_security::proof_window(self, ctx);
    }

    /// 中文简繁转换：把选区里的文本单元格整段转换（词组优先，见 core::zhconv）
    fn zh_convert(&mut self, to_trad: bool, variant: sheetcore::zhconv::Variant) {
        small_dialogs::review_security::zh_convert(self, to_trad, variant);
    }

    /// 清除内容（保留格式，和 Excel「清除内容」一致）
    fn clear_selection(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        cell_edit_ops::clear_selection(self);
    }

    /// 字体/填充颜色面板（Excel 的主题色 + 标准色）
    fn color_popup_window(&mut self, ctx: &egui::Context) {
        self.draw_wps_color_popup(ctx);
    }

    pub(crate) fn current_style_ref(&self) -> &sheetcore::style::CellStyle {
        cell_edit_ops::current_style_ref(&self.wb, self.sheet_idx, self.sel)
    }

    fn current_style(&self) -> sheetcore::style::CellStyle {
        cell_edit_ops::current_style(&self.wb, self.sheet_idx, self.sel)
    }

    /// 对选区每个格子套用坐标无关的样式改动
    fn apply_style<F: Fn(&mut sheetcore::style::CellStyle)>(&mut self, f: F) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        cell_edit_ops::apply_style(self, f);
    }

    /// 同上，但闭包能拿到格子坐标（画边框要用）
    fn apply_style_xy<F: Fn(&mut sheetcore::style::CellStyle, u32, u32)>(&mut self, f: F) -> bool {
        if !self.finish_edit_for_selection_command() {
            return false;
        }
        cell_edit_ops::apply_style_xy(self, f)
    }

    /// 针对矩形边框类样式变更，按 9 宫格边界分解并复用 `StyleRemapCache` 避免大选区逐格克隆
    fn apply_style_rect_edges<F: Fn(&mut sheetcore::style::CellStyle, [bool; 4])>(
        &mut self,
        f: F,
    ) -> bool {
        if !self.finish_edit_for_selection_command() {
            return false;
        }
        cell_edit_ops::apply_style_rect_edges(self, f)
    }

    /// 只给选区外沿加边框（内部各格不重复画）
    fn outer_border(&mut self, style: u8, color: [u8; 3]) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        cell_edit_ops::outer_border(self, style, color);
    }

    fn toggle_merge(&mut self, on: bool) {
        cell_edit_ops::toggle_merge(self, on);
    }

    /// 切换合并状态（选区内已有合并则取消合并，否则合并居中），并记录供 F4 重复。
    pub(crate) fn merge_toggle(&mut self) {
        cell_edit_ops::merge_toggle(self);
    }

    /// 跨越合并（Excel Merge Across）：将选区内的每一行分别横向合并为单独的合并单元格。
    pub(crate) fn merge_across(&mut self) {
        cell_edit_ops::merge_across(self);
    }

    /// 合并内容（WPS 特性）：按行优先拼接选区内所有非空单元格文本到左上角，再合并为单个单元格。
    pub(crate) fn merge_contents(&mut self) {
        cell_edit_ops::merge_contents(self);
    }

    /// 拆分并填充内容（WPS 特性）：取消选区内的所有合并单元格，并将每个合并区左上角的值/公式与样式填充到拆出的每个单元格。
    pub(crate) fn unmerge_and_fill(&mut self) {
        cell_edit_ops::unmerge_and_fill(self);
    }

    /// 格式对话框点「确定」：先落格式，再执行挂起的合并动作。
    fn commit_fmt_merge(&mut self) {
        cell_edit_ops::commit_fmt_merge(self);
    }

    /// 按 `(dr, dc)` 平移条件格式规则中的相对单元格引用（尊重 `$` 绝对锁定，支持正负位移）。
    pub(crate) fn translate_cf_rules(
        rules: &mut [sheetcore::cf::CfRule],
        dr: i64,
        dc: i64,
        sheet_name: &str,
    ) {
        cell_edit_ops::translate_cf_rules(rules, dr, dc, sheet_name);
    }

    /// 格式刷：把源区域样式（含同簿跨表、合并格与条件格式）按行列重复铺到当前选区，支持撤销。
    fn apply_format_painter(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        cell_edit_ops::apply_format_painter(self);
    }
}

impl cell_edit_ops::CellStyleHost for SheetApp {
    fn ctx_mut(&mut self) -> cell_edit_ops::CellStyleCtx<'_> {
        cell_edit_ops::CellStyleCtx {
            wb: &mut self.wb,
            undo: &mut self.undo,
            sheet_idx: self.sheet_idx,
            sel: &mut self.sel,
            sel_end: &mut self.sel_end,
            extra_sel: &self.doc.view.extra_sel,
            doc_gen: &mut self.doc_gen,
            wb_epoch: self.workspace.wb_epoch,
            status: &mut self.status,
            selected_sheets: &self.interaction.selected_sheets,
            merge_pending: &mut self.editor.merge_pending,
            format_painter: &mut self.clipboard.format_painter,
            painter_double: &mut self.clipboard.painter_double,
            format_dlg: &mut self.dialogs.format,
            deps_pending: self.doc.calc.deps_pending,
        }
    }

    fn sel_rect(&self) -> (u32, u32, u32, u32) {
        SheetApp::sel_rect(self)
    }

    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> {
        SheetApp::sel_rects(self)
    }

    fn visible_rects_for_filter(&self, rects: &[(u32, u32, u32, u32)]) -> Vec<(u32, u32, u32, u32)> {
        SheetApp::visible_rects_for_filter(self, rects)
    }

    fn read_border_draft(&mut self) {
        SheetApp::read_border_draft(self);
    }

    fn clear_selection_contents(&mut self) {
        self.clear_rects(ClearPart::Contents);
    }

    fn edit_blocked(&mut self) -> bool {
        SheetApp::edit_blocked(self)
    }

    fn rects_have_locked(&self, rects: &[(u32, u32, u32, u32)]) -> bool {
        SheetApp::rects_have_locked(self, rects)
    }

    fn rect_overlaps_any_pivot(&self, sheet_idx: usize, rect: (u32, u32, u32, u32)) -> bool {
        SheetApp::rect_overlaps_any_pivot(self, sheet_idx, rect)
    }

    fn rect_overlaps_pivot_merges(&self, sheet_idx: usize, rect: (u32, u32, u32, u32)) -> bool {
        SheetApp::rect_overlaps_pivot_merges(self, sheet_idx, rect)
    }

    fn write_preflight_on_op(
        &mut self,
        sheet: usize,
        keys: &[(u32, u32)],
        what: &str,
        op: Option<sheetcore::protection::ProtOp>,
    ) -> bool {
        SheetApp::write_preflight_on_op(self, sheet, keys, what, op)
    }

    fn check_sparse_rect_preflight(
        &mut self,
        sheet_idx: usize,
        rect: (u32, u32, u32, u32),
        sparse_keys: &[(u32, u32)],
        op: &str,
    ) -> bool {
        SheetApp::check_sparse_rect_preflight(self, sheet_idx, rect, sparse_keys, op)
    }

    fn preflight_access(
        &mut self,
        req: &crate::tx_exec::AccessRequirements,
        label: &str,
    ) -> bool {
        match SheetApp::preflight_access(self, req, label) {
            Ok(()) => true,
            Err(
                err @ (sheetcore::tx::TxError::InvalidSheet
                | sheetcore::tx::TxError::InvalidCellCoord),
            ) => {
                self.status = err.message().into();
                false
            }
            Err(_) => false,
        }
    }

    fn commit_cell_action_with_notes_tx(
        &mut self,
        action: sheetcore::undo::Action,
        notes: Option<sheetcore::undo::NoteUndoEdit>,
        record_revision: bool,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
        broadcast_notes: bool,
    ) -> Option<u64> {
        SheetApp::commit_fill_notes_tx(
            self,
            action,
            notes,
            record_revision,
            recalc,
            invalidate_render_caches,
            &[],
            broadcast_notes,
        )
    }

    fn has_net(&self) -> bool {
        self.net.is_some()
    }

    fn has_peer_and_net(&self) -> bool {
        self.doc.collab.peer.is_some() && self.net.is_some()
    }

    fn should_collect_style_wire(&self) -> bool {
        self.net.is_some() || self.doc.collab.room_lost
    }

    fn should_queue_rejoin_outbox(&self) -> bool {
        SheetApp::should_queue_rejoin_outbox(self)
    }

    fn lock_conflict_rect(
        &self,
        sheet_idx: usize,
        rect: (u32, u32, u32, u32),
    ) -> Option<(String, u32, u32)> {
        let my_site = self.net.as_ref().map_or(0, |n| n.site);
        let now = self.lock_now();
        self.net
            .as_ref()
            .and_then(|n| n.host_lock_conflict_rect(sheet_idx, rect))
            .map(|(_, name, r, c)| (name, r, c))
            .or_else(|| {
                if self.doc.collab.locks.is_empty() {
                    return None;
                }
                self.doc
                    .collab
                    .locks
                    .conflicts_rect(sheet_idx, rect.0, rect.1, rect.2, rect.3, my_site, now)
                    .map(|((r, c), h)| (h.name.clone(), r, c))
            })
    }

    fn locked_cells_in_rects(
        &self,
        sheet_idx: usize,
        rects: &[(u32, u32, u32, u32)],
    ) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        for ((si, r, c), _) in self.doc.collab.locks.iter() {
            if si == sheet_idx
                && rects
                    .iter()
                    .any(|&(mr1, mc1, mr2, mc2)| r >= mr1 && r <= mr2 && c >= mc1 && c <= mc2)
            {
                out.push((r, c));
            }
        }
        out
    }

    fn broadcast_local_axis_styles(
        &self,
        sheet_idx: usize,
        patch: sheetcore::sync::AxisStylePatch,
        wire_styles: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    ) -> bool {
        self.net
            .as_ref()
            .map_or(true, |net| net.broadcast_local_axis_styles(sheet_idx, patch, wire_styles.into_iter()))
    }

    fn broadcast_net_style(
        &mut self,
        sheet_idx: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    ) {
        let _ = self.enqueue_collab_styles(sheet_idx, items);
    }

    fn broadcast_net_merge(&mut self, sheet_idx: usize, rect: (u32, u32, u32, u32), on: bool) {
        let _ = self.enqueue_collab_merge(sheet_idx, rect, on);
    }

    fn sync_style_edits_with_before(
        &mut self,
        sheet_idx: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle, sheetcore::style::CellStyle)>,
    ) {
        SheetApp::sync_style_edits_with_before(self, sheet_idx, items);
    }

    fn queue_or_broadcast_merge(&mut self, sheet_idx: usize, rect: (u32, u32, u32, u32), on: bool) {
        SheetApp::queue_or_broadcast_merge(self, sheet_idx, rect, on);
    }

    fn sync_merge_edit(&mut self, sheet_idx: usize, rect: (u32, u32, u32, u32), on: bool) {
        SheetApp::sync_merge_edit(self, sheet_idx, rect, on);
    }

    fn commit_cf_edits(
        &mut self,
        label: &str,
        f: Box<dyn FnOnce(&mut sheetcore::cf::CfSheet) -> bool>,
    ) {
        let _ = SheetApp::mutate_cf(self, label, f);
    }

    fn sync_local_cell_ops_live(&mut self, sheet_idx: usize, cells: &[(u32, u32)]) {
        if self
            .net
            .as_ref()
            .is_some_and(|n| n.is_live() && !self.doc.collab.room_lost)
        {
            let keys: Vec<(usize, u32, u32)> = cells.iter().map(|&(r, c)| (sheet_idx, r, c)).collect();
            let _ = self.enqueue_collab_cell_ops(&keys);
        } else if let Some(peer) = self.doc.collab.peer.as_mut() {
            let sh = self.wb.sheet(sheet_idx);
            let blank = sheetcore::Cell::default();
            for &(r, c) in cells {
                let cell = sh.authored_input(r, c);
                let _ = peer.local_set(sheet_idx, r, c, cell.as_deref().unwrap_or(&blank));
            }
        }
    }

    fn broadcast_peer_cell_ops(&mut self, sheet_idx: usize, cells: &[(u32, u32)]) {
        let keys: Vec<(usize, u32, u32)> = cells.iter().map(|&(r, c)| (sheet_idx, r, c)).collect();
        let _ = self.enqueue_collab_cell_ops(&keys);
    }

    fn record_deltas(&mut self, label: &str, deltas: Vec<sheetcore::undo::CellDelta>) {
        SheetApp::record_deltas(self, label, deltas);
    }

    fn commit_grouped_styles_tx(
        &mut self,
        label: &str,
        before: &[(usize, sheetcore::Sheet)],
        focus: (usize, u32, u32),
    ) -> Option<(u64, Vec<usize>)> {
        SheetApp::commit_grouped_styles_tx(self, label, before, focus)
    }

    fn commit_cow_batch_tx(
        &mut self,
        label: &str,
        sheet_idx: usize,
        before_sheet: &sheetcore::Sheet,
        focus: (usize, u32, u32),
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
    ) -> Option<u64> {
        SheetApp::commit_cow_batch_tx(
            self,
            label,
            sheet_idx,
            before_sheet,
            focus,
            recalc,
            invalidate_render_caches,
        )
    }

    fn commit_cell_action_tx(
        &mut self,
        action: sheetcore::undo::Action,
        record_revision: bool,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
    ) -> Option<u64> {
        SheetApp::commit_cell_action_tx(
            self,
            action,
            record_revision,
            recalc,
            invalidate_render_caches,
        )
    }

    fn commit_cell_action_with_refs_tx(
        &mut self,
        action: sheetcore::undo::Action,
        refs: sheetcore::undo::MoveReferences,
        record_revision: bool,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
    ) -> Option<u64> {
        SheetApp::commit_fill_move_references_tx(
            self,
            action,
            None,
            refs,
            record_revision,
            recalc,
            invalidate_render_caches,
            &[],
            false,
        )
    }

    fn room_paste_original(&self, carry: bool) -> Option<sheetcore::Workbook> {
        SheetApp::room_paste_original(self, carry)
    }

    fn submit_room_paste(
        &mut self,
        original: sheetcore::Workbook,
        cut: bool,
        rich_edit: bool,
    ) -> bool {
        SheetApp::submit_room_paste(self, original, cut, rich_edit)
    }

    fn commit_meta_tx(
        &mut self,
        label: &str,
        focus: (usize, u32, u32),
        edit: sheetcore::undo::MetaEdit,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
        sync_kinds: Vec<(usize, sheetcore::sync::SheetMetaKind)>,
    ) -> u64 {
        SheetApp::commit_meta_tx(
            self,
            label,
            focus,
            edit,
            recalc,
            invalidate_render_caches,
            sync_kinds,
        )
    }

    fn audit_note_style_rects(
        &mut self,
        label: &str,
        sheet_idx: usize,
        rects: &[(u32, u32, u32, u32)],
        undo_id: Option<u64>,
    ) {
        SheetApp::audit_note_style_rects(self, label, sheet_idx, rects, undo_id);
    }

    fn recalc_all_and_deps_adaptive(&mut self) {
        SheetApp::recalc_all_and_deps_adaptive(self);
    }

    fn fast_recalc_cells(&mut self, keys: &[(usize, u32, u32)]) {
        SheetApp::fast_recalc_cells(self, keys);
    }

    fn set_repeat_action(&mut self, act: RepeatAction) {
        SheetApp::set_repeat_action(self, act);
    }

    fn mark_last_edit(&mut self) {
        self.tasks.last_edit = Some(std::time::Instant::now());
    }

    fn sync_wrap_rows_after_style_edit(
        &mut self,
        undo_id: Option<u64>,
        allow_grow: bool,
        allow_shrink: bool,
    ) {
        self.sync_sel_rows_for_wrap(allow_grow, allow_shrink, None, undo_id);
    }
}

impl SheetApp {

    /// 格式工具栏（第二行）
    // ===== 功能区（Excel 式分组）=====

    /// Excel 的「文件」后台视图：左侧一列导航，右侧整块内容。
    /// 打开时盖住功能区和表格，标题栏保留。
    /// 富文本：选中文字后加粗/斜体/下划线/删除线/上下标/改色/改字号，带实时预览、保护守卫与撤销
    fn rich_dialog(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::rich_dialog(self, ctx);
    }

    /// 打开超链接编辑框并预填已有地址、显示文字与悬停提示（ScreenTip）
    pub(crate) fn open_hyperlink_dialog(&mut self) {
        small_dialogs::cell_sheet::open_hyperlink_dialog(self);
    }

    /// 提取 `=HYPERLINK(link_location, [friendly_name])` 公式单元格的可跳转目标
    pub(crate) fn formula_hyperlink_target(&self, r: u32, c: u32) -> Option<String> {
        small_dialogs::cell_sheet::formula_hyperlink_target(&self.wb, self.sheet_idx, r, c)
    }

    /// 打开超链接：外部地址交给系统默认程序，内部位置支持 `#A1` / `#Sheet2!A1` / `#'Sheet 2'!$B$2:$C$4`
    fn open_hyperlink(&mut self, link: &sheetcore::hyperlinks::Hyperlink) -> bool {
        small_dialogs::cell_sheet::open_hyperlink(self, link)
    }

    /// 打开当前活动单元格上的超链接（右键菜单入口）
    pub(crate) fn open_hyperlink_at_sel(&mut self) {
        let anchor = self.merge_anchor_at(self.sel.0, self.sel.1);
        if let Some(link) = self.hyperlink_at_cell(anchor) {
            self.open_hyperlink(&link);
        }
    }

    /// 插入/编辑超链接对话框（支持编辑预填、悬停提示 ScreenTip 与移除链接）
    fn hyperlink_dialog(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::hyperlink_dialog(self, ctx);
    }

    /// 关于窗口：版本、协作方式、常用快捷键、许可
    /// 把一个符号插进当前编辑框；没在编辑就先通过 `begin_edit(None)` 进入编辑（继承锁定、透视表、隐藏行与隐藏公式守卫）
    fn insert_symbol(&mut self, ch: char) -> bool {
        if self.editing.is_none() {
            self.begin_edit(None);
        }
        if let Some(e) = self.editing.as_mut() {
            e.buf.push(ch);
            let caret = e.buf.chars().count();
            e.caret = caret;
            e.caret_override = Some(caret);
            e.focus_requested = true;
            return true;
        }
        false
    }

    /// 单元格当前数值（数字才算，其它返回 None）
    fn cell_num(&self, r: u32, c: u32) -> Option<f64> {
        small_dialogs::what_if_formula::cell_num(&self.wb, self.sheet_idx, r, c)
    }

    /// 单变量求解：找可变格的值，让目标格的公式等于目标值。
    fn goal_seek_run(&mut self, tr: u32, tc: u32, goal: f64, vr: u32, vc: u32) -> Result<f64, String> {
        small_dialogs::what_if_formula::goal_seek_run(self, tr, tc, goal, vr, vc)
    }

    /// 解析 "A1" / "$B$2" 形式的地址
    fn parse_addr(s: &str) -> Option<(u32, u32)> {
        small_dialogs::what_if_formula::parse_addr(s)
    }

    /// 以当前错误检查规则读取活动工作表的问题清单。
    #[cfg(test)]
    fn scan_issues(&self) -> Vec<sheetcore::errors::Issue> {
        small_dialogs::review_security::scan_issues(&self.wb, self.sheet_idx, &self.app.ec)
    }

    /// 打开错误检查：重扫一遍当前表
    fn open_error_check(&mut self) {
        small_dialogs::review_security::open_error_check(self);
    }

    fn error_window(&mut self, ctx: &egui::Context) {
        small_dialogs::review_security::error_window(self, ctx);
    }

    /// O(1) 检查单个单元格的错误检查类型（供网格「!」浮标使用，不扫描整表）。
    #[cfg(test)]
    fn issue_at_cell(&self, r: u32, c: u32) -> Option<sheetcore::errors::IssueKind> {
        small_dialogs::review_security::issue_at_cell(&self.wb, self.sheet_idx, &self.app.ec, r, c)
    }

    /// 一键将当前选区中所有「文本型数字」转换为真实数值并清除文本格式 `@` / 撇号标记。
    #[cfg(test)]
    pub(crate) fn convert_selection_text_to_numbers(&mut self) -> usize {
        small_dialogs::review_security::convert_selection_text_to_numbers(self)
    }

    /// 活动单元格带错误检查绿三角时，在旁绘出可点击的黄色「!」浮标与快捷处理菜单。
    fn draw_error_badge(&mut self, ctx: &egui::Context, anchor: egui::Pos2) {
        small_dialogs::review_security::draw_error_badge(self, ctx, anchor);
    }

    /// 可撤销的隐藏 / 取消隐藏行（记录 `MetaEdit`，支持 Ctrl+Z 恢复并实时协同同步）
    fn set_rows_hidden_undoable(&mut self, r1: u32, r2: u32, hide: bool) {
        structural_ops::set_rows_hidden_undoable(self, r1, r2, hide);
    }

    /// 可撤销的隐藏 / 取消隐藏列（记录 `MetaEdit`，支持 Ctrl+Z 恢复并实时协同同步）
    fn set_cols_hidden_undoable(&mut self, c1: u32, c2: u32, hide: bool) {
        structural_ops::set_cols_hidden_undoable(self, c1, c2, hide);
    }

    /// 双击表头隐藏双线标记：一键展开该隐藏区间内的所有手动隐藏/零尺寸行列（筛选隐藏行保持不变并给出明确提示）。
    pub(crate) fn unhide_header_gap(&mut self, columns: bool, start: u32, end: u32) {
        structural_ops::unhide_header_gap(self, columns, start, end);
    }

    /// QAT 撤销 / 重做历史列表弹出窗
    fn draw_undo_history_popup(&mut self, ctx: &egui::Context) {
        if let Some((redo, steps)) = small_dialogs::workspace_info::draw_undo_history_popup(
            ctx,
            &mut self.chrome.undo_history_popup,
            &self.undo,
        ) {
            self.apply_undo_steps(redo, steps);
        }
    }

    /// 插入 / 删除单元格移动方向选择对话框（Ctrl+Shift+= / Ctrl+- / 右键单元格…）
    fn shift_cells_dialog(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::shift_cells_dialog(self, ctx);
    }

    /// 打开「公式求值」分步求值对话框
    pub(crate) fn open_evaluate_formula(&mut self) {
        small_dialogs::what_if_formula::open_evaluate_formula(self);
    }

    /// 跨表追踪定位弹窗：列出跨工作表引用/从属目标，点击直接切换工作表并选中
    fn draw_cross_trace_popup(&mut self, ctx: &egui::Context) {
        small_dialogs::what_if_formula::draw_cross_trace_popup(self, ctx);
    }

    /// 从网格感叹号或公式检查窗口打开错误检查设置。
    fn ec_options_window(&mut self, ctx: &egui::Context) {
        small_dialogs::review_security::ec_options_window(self, ctx);
    }

    /// 方案管理器：保存/显示/删除/摘要
    fn scenario_window(&mut self, ctx: &egui::Context) {
        small_dialogs::what_if_formula::scenario_window(self, ctx);
    }

    fn show_scenario(&mut self, index: usize) {
        small_dialogs::what_if_formula::show_scenario(self, index);
    }

    /// "A1:C3" / "A1" → (r1, c1, r2, c2)
    fn parse_rect(s: &str) -> Option<(u32, u32, u32, u32)> {
        small_dialogs::what_if_formula::parse_rect(s)
    }

    /// 生成「方案摘要」工作表（和 Excel 一样：每行一个方案）。
    fn build_scenario_summary(&mut self, results: &str) -> Result<String, String> {
        small_dialogs::what_if_formula::build_scenario_summary(self, results)
    }

    fn goal_window(&mut self, ctx: &egui::Context) {
        small_dialogs::what_if_formula::goal_window(self, ctx);
    }

    /// 模拟运算表：列式单变量 / 行式单变量 / 双变量三种版式，按选区形状自动判断。
    fn data_table_run(
        &mut self,
        row_in: Option<(u32, u32)>,
        col_in: Option<(u32, u32)>,
    ) -> Result<(String, usize), String> {
        small_dialogs::what_if_formula::data_table_run(self, row_in, col_in)
    }

    fn dtable_window(&mut self, ctx: &egui::Context) {
        small_dialogs::what_if_formula::dtable_window(self, ctx);
    }

    fn symbol_window(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::symbol_window(self, ctx);
    }

    /// 显式设置状态栏消息与严重级别，并写入最近消息历史（30 条环形缓冲）。
    pub(crate) fn set_status_with_level(
        &mut self,
        level: app_state::StatusLevel,
        msg: impl Into<String>,
    ) {
        let msg = msg.into();
        self.status = msg.clone();
        self.app.apply_explicit_status(level, &msg, app_state::StatusSource::Action);
    }

    pub(crate) fn set_status_info(&mut self, msg: impl Into<String>) {
        self.set_status_with_level(app_state::StatusLevel::Info, msg);
    }

    pub(crate) fn set_status_warn(&mut self, msg: impl Into<String>) {
        self.set_status_with_level(app_state::StatusLevel::Warn, msg);
    }

    #[allow(dead_code)]
    pub(crate) fn set_status_error(&mut self, msg: impl Into<String>) {
        self.set_status_with_level(app_state::StatusLevel::Error, msg);
    }

    fn draw_status_history_popup(&mut self, ctx: &egui::Context) {
        let act = small_dialogs::workspace_info::draw_status_history_popup(
            ctx,
            &mut self.app.status_history_open,
            self.app.status_history_anchor,
            &self.app.status_history,
        );
        if let Some(act) = act {
            match act {
                small_dialogs::workspace_info::StatusHistoryPopupAction::CopyAll => {
                    let joined: String = self
                        .app
                        .status_history
                        .iter()
                        .rev()
                        .map(|e| format!("[{} {}] {}", e.timestamp, e.level.label(), e.text))
                        .collect::<Vec<_>>()
                        .join("\n");
                    ctx.copy_text(joined);
                    self.set_status_info("已复制全部历史消息");
                }
                small_dialogs::workspace_info::StatusHistoryPopupAction::CopyOne(text) => {
                    ctx.copy_text(text);
                    self.set_status_info("已复制状态消息");
                }
                small_dialogs::workspace_info::StatusHistoryPopupAction::Clear => {
                    self.app.clear_status_history();
                    self.app.status_history_open = false;
                }
            }
        }
    }

    fn merge_confirm_dialog(&mut self, ctx: &egui::Context) {
        if self.editor.merge_pending.is_none() {
            return;
        }
        if !cell_edit_ops::merge_pending_is_live(self) {
            self.editor.merge_pending = None;
            self.set_status_warn("选区或单元格内容已变化，已取消本次合并确认");
            return;
        }
        self.chrome.dialog_modal = true;
        let p = self.editor.merge_pending.as_ref().unwrap();
        if let Some(choice) = small_dialogs::workspace_info::merge_confirm_window(
            ctx, p.kind, &p.anchor_display, p.removed.len(),
        ) {
            self.resolve_merge_pending(choice);
        }
    }

    fn delete_sheet_confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(dlg) = self.dialogs.collab_chart_app.delete_sheet_confirm.clone() else {
            return;
        };
        let still_valid = dlg.wb_epoch == self.workspace.wb_epoch
            && self
                .wb
                .sheets
                .iter()
                .any(|s| s.identity == dlg.sheet_identity);
        if !still_valid {
            self.dialogs.collab_chart_app.delete_sheet_confirm = None;
            return;
        }
        self.chrome.dialog_modal = true;
        if let Some(choice) =
            small_dialogs::workspace_info::delete_sheet_confirm_window(ctx, &dlg)
        {
            match choice {
                small_dialogs::workspace_info::DeleteSheetConfirmChoice::ConfirmDelete => {
                    self.confirm_delete_sheet();
                }
                small_dialogs::workspace_info::DeleteSheetConfirmChoice::Cancel => {
                    self.cancel_delete_sheet();
                }
            }
        }
    }

    pub(crate) fn needs_display_name_onboarding(&self) -> bool {
        self.app.prefs.user_name.trim().is_empty()
            && !self.app.prefs.name_onboarded
            && debug_flags::var("SC_USER_NAME")
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
    }

    pub(crate) fn open_name_onboarding(&mut self, pending: app_state::NameOnboardingAction) {
        self.dialogs.collab_chart_app.name_onboarding = Some(app_state::NameOnboardingDialog {
            draft: String::new(),
            error: String::new(),
            pending,
        });
    }

    pub(crate) fn request_start_host(&mut self, open_members: bool) {
        // 首次取名期间，目录发现任务可能已经把此文档加入会话。
        if self.net.is_some() {
            self.dialogs.collab_chart_app.members_open = true;
            return;
        }
        if self.needs_display_name_onboarding() {
            self.open_name_onboarding(app_state::NameOnboardingAction::StartHost { open_members });
            return;
        }
        self.start_host();
        if open_members {
            self.dialogs.collab_chart_app.members_open = true;
        }
    }

    pub(crate) fn request_join_shared(&mut self) {
        if self.needs_display_name_onboarding() {
            self.open_name_onboarding(app_state::NameOnboardingAction::JoinShared);
            return;
        }
        self.join_shared();
        if self.net.is_none() && self.dialogs.collab_chart_app.members_join_error.is_none() {
            self.dialogs.collab_chart_app.members_join_error = Some(self.status.clone());
        }
    }

    pub(crate) fn request_join_shared_in_new_tab(&mut self) {
        if self.needs_display_name_onboarding() {
            self.open_name_onboarding(app_state::NameOnboardingAction::JoinSharedInNewTab);
            return;
        }
        self.join_shared_in_new_tab();
        if self.net.is_none() && self.dialogs.collab_chart_app.members_join_error.is_none() {
            self.dialogs.collab_chart_app.members_join_error = Some(self.status.clone());
        }
    }

    pub(crate) fn resolve_name_onboarding(
        &mut self,
        choice: small_dialogs::workspace_info::NameOnboardingChoice,
        ctx: Option<&egui::Context>,
    ) -> bool {
        use small_dialogs::workspace_info::NameOnboardingChoice;
        let Some(mut dlg) = self.dialogs.collab_chart_app.name_onboarding.take() else {
            return false;
        };
        match choice {
            NameOnboardingChoice::Cancel => false,
            NameOnboardingChoice::SaveAndContinue(raw) => {
                let clean = clean_user_name(&raw);
                if clean.is_empty() {
                    dlg.error = "请输入显示名，或点击「暂用默认名」".into();
                    self.dialogs.collab_chart_app.name_onboarding = Some(dlg);
                    return false;
                }
                let _ = self.apply_display_name(&clean);
                self.continue_name_onboarding_action(dlg.pending, ctx);
                true
            }
            NameOnboardingChoice::UseDefault => {
                self.app.prefs.name_onboarded = true;
                self.app.prefs.save();
                self.continue_name_onboarding_action(dlg.pending, ctx);
                true
            }
        }
    }

    fn continue_name_onboarding_action(
        &mut self,
        action: app_state::NameOnboardingAction,
        ctx: Option<&egui::Context>,
    ) {
        match action {
            app_state::NameOnboardingAction::StartHost { open_members } => {
                self.request_start_host(open_members);
            }
            app_state::NameOnboardingAction::JoinShared => {
                self.join_shared();
                if self.net.is_none() && self.dialogs.collab_chart_app.members_join_error.is_none()
                {
                    self.dialogs.collab_chart_app.members_join_error = Some(self.status.clone());
                }
            }
            app_state::NameOnboardingAction::JoinSharedInNewTab => {
                self.join_shared_in_new_tab();
                if self.net.is_none() && self.dialogs.collab_chart_app.members_join_error.is_none()
                {
                    self.dialogs.collab_chart_app.members_join_error = Some(self.status.clone());
                }
            }
            app_state::NameOnboardingAction::OpenNoteEditor { anchor, target } => {
                if target.is_current(self)
                    && self.note_anchor(self.sel.0, self.sel.1) == target.at
                    && self.editing.is_none() && self.editor.dv_alert.is_none()
                {
                    self.open_note_editor_at_direct(ctx, anchor);
                } else {
                    self.status = "批注目标已变化，请重新选择要编辑的批注".into();
                }
            }
            app_state::NameOnboardingAction::ReplyComment {
                sheet_id,
                doc_uid,
                row,
                col,
                text,
            } => {
                self.send_panel_reply(doc_uid, sheet_id, row, col, &text);
            }
        }
    }

    fn name_onboarding_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.dialogs.collab_chart_app.name_onboarding.take() else {
            return;
        };
        self.chrome.dialog_modal = true;
        let choice =
            small_dialogs::workspace_info::name_onboarding_window(ctx, &self.app.my_name, &mut dlg);
        self.dialogs.collab_chart_app.name_onboarding = Some(dlg);
        if let Some(choice) = choice {
            self.resolve_name_onboarding(choice, Some(ctx));
        }
    }

    /// 应用右上角账户窗口里的显示名。
    fn apply_display_name(&mut self, raw: &str) -> bool {
        let mut dctx = small_dialogs::workspace_info::DisplayNameCtx {
            my_name: &mut self.app.my_name,
            prefs: &mut self.app.prefs,
            collab: &mut self.doc.collab,
            net: self.net.as_ref(),
            wb_path: self.wb.path.as_deref(),
            tabs: &mut self.workspace.tabs,
            profile_msg: &mut self.dialogs.collab_chart_app.profile_msg,
            status: &mut self.status,
        };
        small_dialogs::workspace_info::apply_display_name(&mut dctx, raw)
    }

    /// 右上角账户窗口：设置本机在协作/修订里显示的名字。
    fn account_window(&mut self, ctx: &egui::Context) {
        if let Some(draft) = small_dialogs::workspace_info::account_window(
            ctx,
            &self.app.my_name,
            &mut self.dialogs.collab_chart_app.profile_open,
            &mut self.dialogs.collab_chart_app.profile_draft,
            &self.dialogs.collab_chart_app.profile_msg,
            &mut self.dialogs.collab_chart_app.about_open,
        ) {
            if self.apply_display_name(&draft) {
                self.dialogs.collab_chart_app.profile_open = false;
            }
        }
    }

    fn about_window(&mut self, ctx: &egui::Context) {
        small_dialogs::workspace_info::about_window(ctx, &mut self.dialogs.collab_chart_app.about_open);
    }

    /// 使用帮助与快捷键指南窗口（独立于「关于」对话框）
    fn help_window(&mut self, ctx: &egui::Context) {
        small_dialogs::workspace_info::help_window(
            ctx,
            &mut self.dialogs.collab_chart_app.help_open,
            &mut self.dialogs.collab_chart_app.about_open,
        );
    }
    /// Submit a workbook defined-name edit (Define / Update / Remove / ReplaceAll),
    /// executing locally when solo or via host-sequenced `RoomTx` when collaborating.
    pub(crate) fn submit_defined_name_intent(
        &mut self,
        intent: sheetcore::tx::DefinedNameIntent,
        label: &str,
        focus: (usize, u32, u32),
    ) -> Result<bool, sheetcore::tx::TxError> {
        if self.net.is_some() {
            return self.request_room_defined_names(intent);
        }
        match self.execute_local_tx(
            sheetcore::tx::TxIntent::from_defined_names(intent),
            Some(label.to_string()),
            focus,
        ) {
            Ok(_) => Ok(true),
            Err(sheetcore::tx::TxError::NoOp) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// 名称管理器：列出/新建/修改/删除定义名称
    fn name_manager_window(&mut self, ctx: &egui::Context) {
        small_dialogs::what_if_formula::name_manager_window(self, ctx);
    }

    /// 工作表保护：设置/撤销密码
    fn protect_dialog(&mut self, ctx: &egui::Context) {
        small_dialogs::review_security::protect_dialog(self, ctx);
    }

    // ---------------------------------------------------------------- 工作表视图 / 窗口

    fn views_key(&self) -> String {
        self.wb
            .path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    /// 把当前缩放/冻结/选区存成一个命名视图
    fn view_capture(&self, name: &str) -> ui_prefs::SavedView {
        small_dialogs::cell_sheet::view_capture(
            &self.wb,
            self.sheet_idx,
            self.doc.view.zoom,
            self.sel,
            name,
        )
    }

    /// 应用一个视图
    fn view_apply(&mut self, idx: usize) {
        small_dialogs::cell_sheet::view_apply(self, idx);
    }

    fn view_new_dialog(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::view_new_dialog(self, ctx);
    }

    fn views_window(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::views_window(self, ctx);
    }

    /// 取消隐藏：列出所有隐藏的表
    fn unhide_window(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::unhide_window(self, ctx);
    }

    /// UI-16：把工作表移到指定插入位置（0..=len，len 为末尾），可 Ctrl+Z 撤销。
    fn move_sheet_to(&mut self, from: usize, target: usize) -> bool {
        structural_ops::move_sheet_to(self, from, target)
    }

    /// UI-16：复制工作表到指定插入位置（0..=len，len 为末尾），可 Ctrl+Z 撤销。
    fn copy_sheet_to(&mut self, from: usize, target: usize) -> bool {
        structural_ops::copy_sheet_to(self, from, target)
    }

    /// 跨工作簿移动或复制工作表（目标可为另一个已打开标签或新建工作簿；完整重映射样式并克隆图表/表格）
    fn transfer_sheet_to_workbook(
        &mut self,
        from: usize,
        target_doc: usize,
        copy: bool,
    ) -> bool {
        structural_ops::transfer_sheet_to_workbook(self, from, target_doc, copy)
    }

    /// UI-16：移动或复制工作表的对话框（支持当前工作簿、其他已打开工作簿及新工作簿）。
    fn sheet_move_window(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::sheet_move_window(self, ctx);
    }

    /// 标签栏和列表共用的单选行为。公式编辑与向导拾取保留原位置以便跨表取引用。
    fn activate_sheet_tab(&mut self, idx: usize) -> bool {
        structural_ops::activate_sheet_tab(self, idx)
    }

    /// UI-16：工作表列表的搜索过滤（隐藏表不参与）。
    fn sheet_list_matches(&self, query: &str) -> Vec<usize> {
        structural_ops::sheet_list_matches(&self.wb, query)
    }

    /// UI-16：工作表列表，带搜索定位；大量工作表时不用横向找标签。
    fn sheet_list_window(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::sheet_list_window(self, ctx);
    }

    /// 隐藏当前工作表（至少留一张可见）
    fn hide_current_sheet(&mut self) {
        structural_ops::hide_current_sheet(self);
    }

    /// 取消隐藏指定工作表（通过统一工作表事务提交）
    pub(crate) fn unhide_sheet(&mut self, idx: usize) -> bool {
        structural_ops::unhide_sheet(self, idx)
    }

    // ---------------------------------------------------------------- 辅助功能 / 批注导航

    fn a11y_scan(&mut self) {
        small_dialogs::review_security::a11y_scan(self);
    }

    fn a11y_window(&mut self, ctx: &egui::Context) {
        small_dialogs::review_security::a11y_window(self, ctx);
    }

    fn broadcast_note_meta(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        note: Option<&sheetcore::notes::Note>,
    ) -> bool {
        if self.net.is_none() { return true; }
        let kind = match note {
            Some(n) => sheetcore::sync::SheetMetaKind::Note {
                row: r,
                col: c,
                author: n.author.clone(),
                text: Some(n.text.clone()),
            },
            None => sheetcore::sync::SheetMetaKind::Note {
                row: r,
                col: c,
                author: String::new(),
                text: None,
            },
        };
        self.send_ordered_sheet_meta(sheet, kind)
    }

    #[cfg(test)]
    fn broadcast_thread_meta(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        thread: Option<&sheetcore::notes::ThreadedComment>,
    ) -> bool {
        if self.net.is_none() { return true; }
        self.send_ordered_sheet_meta(
            sheet,
            sheetcore::sync::SheetMetaKind::Thread {
                row: r,
                col: c,
                thread: thread.cloned(),
            },
        )
    }

    fn broadcast_thread_reply_meta(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        seed_root: Option<sheetcore::notes::ThreadEntry>,
        entry: sheetcore::notes::ThreadEntry,
    ) -> bool {
        self.send_ordered_sheet_meta(
            sheet,
            sheetcore::sync::SheetMetaKind::ThreadReply {
                row: r,
                col: c,
                seed_root: seed_root.map(Box::new),
                entry: Box::new(entry),
            },
        )
    }

    pub(crate) fn broadcast_note_undo_edit(&mut self, edit: &sheetcore::undo::NoteUndoEdit) {
        if self.net.is_none() {
            return;
        }
        for (sheet, kind) in edit.to_meta_sync(true) {
            let _ = self.enqueue_collab_sheet_meta(sheet, kind);
        }
    }

    /// 统一的删除/清除选区批注与线程会话入口（右键「删除批注」与功能区「清除批注」共用）
    pub(crate) fn delete_comments_in_selection(&mut self, label: &str) {
        if self.edit_blocked() {
            return;
        }
        let targets = self.comment_keys_in_sel();
        if targets.is_empty() {
            self.status = "所选区域没有批注".into();
            return;
        }
        if !self.thread_change_allowed(targets.iter().any(|key| self.wb.sheet(self.sheet_idx).threads.contains_key(key))) { return; }
        let gate: Vec<(u32, u32)> = targets.iter().map(|k| (k.row, k.col)).collect();
        if !self.preflight_comment_write_on(self.sheet_idx, &gate, label) {
            return;
        }
        let si = self.sheet_idx;
        let sheet_id = self.wb.sheet(si).identity;
        let mut note_diffs = Vec::new();
        let mut thread_diffs = Vec::new();
        {
            let sh = self.wb.sheet_mut(si);
            for k in &targets {
                if let Some(old) = sh.notes.remove(k) {
                    note_diffs.push(((k.row, k.col), Some(old), None));
                }
                if let Some(old_tc) = sh.threads.remove(k) {
                    thread_diffs.push(((k.row, k.col), Some(old_tc), None));
                }
                self.doc.comments.pinned_comments.remove(&(sheet_id, *k));
                self.doc.comments.comment_card_offsets.remove(&(sheet_id, *k));
                self.doc.comments.hidden_in_show_all.remove(&(sheet_id, *k));
            }
            if !note_diffs.is_empty() {
                sh.notes_dirty = true;
            }
            if !thread_diffs.is_empty() {
                sh.threads_dirty = true;
            }
            if !note_diffs.is_empty() || !thread_diffs.is_empty() {
                sh.bump_display_style_revision();
            }
        }
        let removed_cells: std::collections::HashSet<(u32, u32)> = note_diffs
            .iter()
            .map(|(p, ..)| *p)
            .chain(thread_diffs.iter().map(|(p, ..)| *p))
            .collect();
        let removed = removed_cells.len();
        if removed > 0 {
            let _delegated_scope = self
                .net
                .is_some()
                .then(crate::collab_session::scoped_delegated_pre_broadcast_meta);
            self.broadcast_comment_diffs(si, &note_diffs, &thread_diffs);
            self.commit_meta_tx(
                label,
                (si, self.sel.0, self.sel.1),
                sheetcore::undo::MetaEdit {
                    sheet: si,
                    notes: note_diffs,
                    threads: thread_diffs,
                    ..Default::default()
                },
                sheetcore::tx::RecalcScope::None,
                false,
                Vec::new(),
            );
            self.status = if removed == 1 {
                format!("已{label}")
            } else {
                format!("已{label} {removed} 条")
            };
        } else {
            self.status = "所选区域没有批注".into();
        }
    }

    /// 合并单元格内部任意坐标统一归一化到左上角锚点（绘制与保存批注均挂在锚点上）
    pub(crate) fn note_anchor(&self, r: u32, c: u32) -> (u32, u32) {
        self.wb
            .sheet(self.sheet_idx)
            .merge_at(r, c)
            .map(|(mr1, mc1, _, _)| (mr1, mc1))
            .unwrap_or((r, c))
    }

    /// 收集当前选区（含交集的合并区域锚点）内所有批注与线程会话坐标
    pub(crate) fn comment_keys_in_sel(&self) -> Vec<sheetcore::model::CellRef> {
        let sh = self.wb.sheet(self.sheet_idx);
        if sh.notes.is_empty() && sh.threads.is_empty() {
            return Vec::new();
        }
        let sel_idx = self.selection_index();
        let mut out: Vec<sheetcore::model::CellRef> = sh
            .notes
            .keys()
            .chain(sh.threads.keys())
            .copied()
            .filter(|k| {
                if sel_idx.contains_cell(k.row, k.col) {
                    return true;
                }
                if let Some((mr1, mc1, mr2, mc2)) = self.merge_at_fast(k.row, k.col) {
                    if (k.row, k.col) == (mr1, mc1) {
                        return sel_idx.overlaps_rect(mr1, mc1, mr2, mc2);
                    }
                }
                false
            })
            .collect();
        out.sort_by_key(|k| (k.row, k.col));
        out.dedup();
        out
    }

    pub(crate) fn selection_has_comment(&self) -> bool {
        let sh = self.wb.sheet(self.sheet_idx);
        if sh.notes.is_empty() && sh.threads.is_empty() {
            return false;
        }
        let primary = self.sel_rect();
        if self.doc.view.extra_sel.is_empty() && primary.0 == primary.2 && primary.1 == primary.3 {
            let direct = sheetcore::model::CellRef::new(primary.0, primary.1);
            if sh.notes.contains_key(&direct) || sh.threads.contains_key(&direct) {
                return true;
            }
            if let Some((mr1, mc1, _, _)) = self.merge_at_fast(primary.0, primary.1) {
                let anchor = sheetcore::model::CellRef::new(mr1, mc1);
                return sh.notes.contains_key(&anchor) || sh.threads.contains_key(&anchor);
            }
            return false;
        }
        let sel_idx = self.selection_index();
        let cache_key = selection_index::CommentSelCacheKey {
            sel_key: sel_idx.key(),
            doc_gen: self.doc_gen,
            wb_epoch: self.workspace.wb_epoch,
            style_rev: sh.display_style_revision(),
            notes_len: sh.notes.len(),
            threads_len: sh.threads.len(),
            notes_dirty: sh.notes_dirty,
            threads_dirty: sh.threads_dirty,
        };
        if let Some((prev_key, val)) = self.caches.cf_inputs.selection_preds.borrow().has_comment
            && prev_key == cache_key
        {
            return val;
        }
        let found = sh.notes.keys().chain(sh.threads.keys()).any(|&k| {
            if sel_idx.contains_cell(k.row, k.col) {
                return true;
            }
            if let Some((mr1, mc1, mr2, mc2)) = self.merge_at_fast(k.row, k.col) {
                if (k.row, k.col) == (mr1, mc1) {
                    return sel_idx.overlaps_rect(mr1, mc1, mr2, mc2);
                }
            }
            false
        });
        self.caches.cf_inputs.selection_preds.borrow_mut().has_comment = Some((cache_key, found));
        found
    }

    pub(crate) fn merge_at_fast(&self, r: u32, c: u32) -> Option<(u32, u32, u32, u32)> {
        let sh = self.wb.sheet(self.sheet_idx);
        if sh.merges.is_empty() {
            return None;
        }
        if self.caches.cf_inputs.merges.matches(sh) {
            self.caches.cf_inputs.merges.at(r, c)
        } else {
            sh.merge_at(r, c)
        }
    }

    pub(crate) fn selection_has_merge(&self) -> bool {
        let sh = self.wb.sheet(self.sheet_idx);
        if sh.merges.is_empty() {
            return false;
        }
        let sel_idx = self.selection_index();
        let sel_key = sel_idx.key();
        if let Some((prev_key, val)) = self.caches.cf_inputs.selection_preds.borrow().has_merge
            && prev_key == sel_key
        {
            return val;
        }
        let found = if self.caches.cf_inputs.merges.matches(sh)
            && sel_idx.rect_count() <= sh.merges.len()
        {
            sel_idx
                .all_sorted_raw()
                .iter()
                .any(|&(sr1, sc1, sr2, sc2)| self.caches.cf_inputs.merges.has_overlap(sr1, sc1, sr2, sc2))
        } else {
            sh.merges
                .iter()
                .any(|&(mr1, mc1, mr2, mc2)| sel_idx.overlaps_rect(mr1, mc1, mr2, mc2))
        };
        self.caches.cf_inputs.selection_preds.borrow_mut().has_merge = Some((sel_key, found));
        found
    }

    pub(crate) fn can_merge_selection(&self) -> bool {
        let (r1, c1, r2, c2) = self.sel_rect();
        if r1 == r2 && c1 == c2 {
            return false;
        }
        self.merge_at_fast(r1, c1) != Some((r1, c1, r2, c2))
    }

    /// 当前工作表内所有批注/线程会话的排序坐标列表
    pub(crate) fn sheet_comment_keys(&self, sheet_idx: usize) -> Vec<(u32, u32)> {
        let Some(sh) = self.wb.sheets.get(sheet_idx) else {
            return Vec::new();
        };
        let mut keys: Vec<(u32, u32)> = sh
            .notes
            .keys()
            .chain(sh.threads.keys())
            .map(|k| (k.row, k.col))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    /// O(1) 判断当前工作表是否包含至少 2 个不同单元格的批注/线程会话。
    pub(crate) fn sheet_has_multiple_comments(&self, sheet_idx: usize) -> bool {
        let Some(sh) = self.wb.sheets.get(sheet_idx) else {
            return false;
        };
        if sh.notes.len() >= 2 || sh.threads.len() >= 2 {
            return true;
        }
        match (sh.notes.keys().next(), sh.threads.keys().next()) {
            (Some(nk), Some(tk)) => nk != tk,
            _ => false,
        }
    }

    /// O(1) 判断当前工作表是否存在除 `(row, col)` 之外的其他批注/线程（驱动便签弹窗“上一条/下一条”显隐）。
    pub(crate) fn sheet_has_other_comment(&self, sheet_idx: usize, row: u32, col: u32) -> bool {
        if self.sheet_has_multiple_comments(sheet_idx) {
            return true;
        }
        let Some(sh) = self.wb.sheets.get(sheet_idx) else {
            return false;
        };
        let cur = sheetcore::model::CellRef::new(row, col);
        sh.notes.keys().chain(sh.threads.keys()).any(|&k| k != cur)
    }

    /// O(M) 时间 / O(1) 空间单趟扫描，按 `(row, col)` 字典序定位当前单元格的前驱或后继批注（首尾环绕）。
    pub(crate) fn sheet_next_comment_key(
        &self,
        sheet_idx: usize,
        cur: (u32, u32),
        forward: bool,
    ) -> Option<(u32, u32)> {
        let sh = self.wb.sheets.get(sheet_idx)?;
        let iter = sh
            .notes
            .keys()
            .chain(sh.threads.keys())
            .map(|k| (k.row, k.col));
        if forward {
            let mut min_all: Option<(u32, u32)> = None;
            let mut min_after: Option<(u32, u32)> = None;
            for pos in iter {
                if min_all.is_none_or(|m| pos < m) {
                    min_all = Some(pos);
                }
                if pos > cur && min_after.is_none_or(|m| pos < m) {
                    min_after = Some(pos);
                }
            }
            min_after.or(min_all)
        } else {
            let mut max_all: Option<(u32, u32)> = None;
            let mut max_before: Option<(u32, u32)> = None;
            for pos in iter {
                if max_all.is_none_or(|m| pos > m) {
                    max_all = Some(pos);
                }
                if pos < cur && max_before.is_none_or(|m| pos > m) {
                    max_before = Some(pos);
                }
            }
            max_before.or(max_all)
        }
    }

    /// 切换指定单元格批注的单格固定常显状态
    pub(crate) fn toggle_pin_comment(&mut self, sheet_idx: usize, r: u32, c: u32) -> bool {
        let Some(sh) = self.wb.sheets.get(sheet_idx) else {
            return false;
        };
        let (ar, ac) = sh.merge_at(r, c).map(|(mr1, mc1, _, _)| (mr1, mc1)).unwrap_or((r, c));
        let key = sheetcore::model::CellRef::new(ar, ac);
        if !sh.notes.contains_key(&key) && !sh.threads.contains_key(&key) {
            return false;
        }
        let sid = sh.identity;
        if self.doc.comments.pinned_comments.remove(&(sid, key)) {
            self.status = format!("已隐藏固定批注 {}", cell_name(ar, ac));
            false
        } else {
            self.doc.comments.pinned_comments.insert((sid, key));
            self.reveal_comment_display(sid, key);
            self.status = format!("已固定显示批注 {}", cell_name(ar, ac));
            true
        }
    }

    /// 统一打开批注编辑窗口（右键菜单、功能区、顶栏按钮、交互浮签共用）：
    /// 提交挂起格内编辑 -> 合并锚点归一化 -> 锁与保护门禁 -> 锚定到目标格旁自动聚焦 + 请求立即重绘。
    pub(crate) fn open_note_editor(&mut self, ctx: Option<&egui::Context>) {
        let anchor = self.interaction.last_sel_cell_rect.map(|rect| rect.right_top());
        self.open_note_editor_at(ctx, anchor);
    }

    pub(crate) fn open_note_editor_at(&mut self, ctx: Option<&egui::Context>, anchor: Option<egui::Pos2>) {
        if self.edit_blocked() || !self.finish_edit_for_selection_command() {
            return;
        }
        let (r, c) = self.note_anchor(self.sel.0, self.sel.1);
        if !self.preflight_comment_write_on(self.sheet_idx, &[(r, c)], "编辑批注") {
            return;
        }
        if self.needs_display_name_onboarding() {
            self.open_name_onboarding(app_state::NameOnboardingAction::OpenNoteEditor {
                anchor,
                target: sheet_edit_target::SheetEditTarget::current(self, (r, c)),
            });
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
            return;
        }
        self.open_note_editor_at_direct(ctx, anchor);
    }

    fn resolve_note_editor_sheet(&mut self) -> Option<usize> {
        let note = &mut self.dialogs.note;
        if let Some(origin) = &note.note_editor_ui.origin {
            note.note_edit_sheet = origin.sheet_index(&self.wb, note.note_edit_sheet)?;
        }
        (note.note_edit_sheet < self.wb.sheets.len()).then_some(note.note_edit_sheet)
    }

    /// Reopening the same card must not reload the stored text over
    /// its draft. A different card follows the normal Next/Save path.
    fn finish_note_for_target(&mut self, ctx: Option<&egui::Context>, si: usize, r: u32, c: u32) -> bool {
        let Some(&(row, col, _)) = self.dialogs.note.note_edit.as_ref() else { return true };
        let Some(sheet_idx) = self.resolve_note_editor_sheet() else {
            self.status = note_editor_dialog::draft_conflict();
            return false;
        };
        if (sheet_idx, row, col) == (si, r, c) {
            self.dialogs.note.note_focus_requested = true;
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
            return false;
        }
        let target = note_editor_dialog::NoteDialogTarget { sheet_idx, row, col };
        let Some((_, _, text)) = self.dialogs.note.note_edit.take() else { return true };
        note_editor_dialog::apply_note_dialog_actions(self, ctx, target, vec![
            note_editor_dialog::NoteDialogAction::CommitNote { text, apply: true, step_dir: None },
        ]);
        self.dialogs.note.note_edit.is_none()
    }

    fn open_note_editor_at_direct(&mut self, ctx: Option<&egui::Context>, anchor: Option<egui::Pos2>) {
        if self.edit_blocked() {
            return;
        }
        if self.editing.is_some() && !self.finish_pending_edit() {
            return;
        }
        let (r, c) = self.note_anchor(self.sel.0, self.sel.1);
        if !self.preflight_comment_write_on(self.sheet_idx, &[(r, c)], "编辑批注") {
            return;
        }
        if !self.finish_note_for_target(ctx, self.sheet_idx, r, c) {
            return;
        }
        let key = sheetcore::model::CellRef::new(r, c);
        let sid = self.wb.sheet(self.sheet_idx).identity;
        self.reveal_comment_display(sid, key);
        let original = note_editor_dialog::NoteOrigin::capture(self.wb.sheet(self.sheet_idx), key);
        let cur = original.text().to_owned();
        if let Some(ctx) = ctx {
            note_editor_dialog::clear_note_editor_widget_state(ctx, self.sheet_idx, r, c);
        }
        self.dialogs.note.note_edit = Some((r, c, cur));
        self.dialogs.note.note_edit_sheet = self.sheet_idx;
        self.dialogs.note.note_edit_anchor = anchor;
        self.dialogs.note.note_editor_ui.reset();
        self.dialogs.note.note_editor_ui.origin = Some(original);
        self.dialogs.note.note_reply_buf.clear();
        self.dialogs.note.note_focus_requested = true;
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    }

    /// 上一条/下一条批注：按行列排序在当前表里找（涵盖传统批注与线程批注，受保护表遵守选区门禁）
    fn note_step(&mut self, forward: bool) {
        let cur = self.note_anchor(self.sel.0, self.sel.1);
        let Some(target) = self.sheet_next_comment_key(self.sheet_idx, cur, forward) else {
            self.status = "当前表没有批注".into();
            return;
        };
        if !self.apply_selection_span(target, target, false) {
            return;
        }
        self.doc.view.extra_sel.clear();
        self.ensure_visible();
        let sid = self.wb.sheet(self.sheet_idx).identity;
        self.reveal_comment_display(sid, sheetcore::model::CellRef::new(target.0, target.1));
        self.status = format!("批注 {}", cell_name(target.0, target.1));
    }

    /// 显示/隐藏当前批注（Excel/WPS 原生语义）：
    /// - 当前格有批注：切换该格的单格固定常显状态；
    /// - 当前格无批注：跳到当前表第一条批注并固定显示。
    fn note_show(&mut self) {
        let si = self.sheet_idx;
        let (r, c) = self.note_anchor(self.sel.0, self.sel.1);
        let key = sheetcore::model::CellRef::new(r, c);
        let has_cur = {
            let sh = self.wb.sheet(si);
            sh.notes.contains_key(&key) || sh.threads.contains_key(&key)
        };
        if has_cur {
            let sid = self.wb.sheet(si).identity;
            if self.app.show_all_comments {
                if self.doc.comments.hidden_in_show_all.remove(&(sid, key)) {
                    self.reveal_comment_display(sid, key);
                    self.status = format!("已显示批注 {}", cell_name(r, c));
                } else {
                    self.app.show_all_comments = false;
                    self.doc.comments.hidden_in_show_all.clear();
                    self.doc.comments.pinned_comments.remove(&(sid, key));
                    self.status = format!("已关闭全部显示并隐藏批注 {}", cell_name(r, c));
                }
            } else {
                self.toggle_pin_comment(si, r, c);
            }
        } else {
            let keys: Vec<_> = self
                .wb
                .sheets
                .get(si)
                .map(|sh| sh.notes.keys().chain(sh.threads.keys()).map(|k| (k.row, k.col)).collect())
                .unwrap_or_default();
            let first = keys.iter().copied().filter(|&(r, c)| !self.sel_blocked_on(si, r, c)).min();
            let Some(t) = first else {
                if keys.is_empty() {
                    self.status = "当前表没有批注".into();
                } else {
                    self.block_selection();
                }
                return;
            };
            if let Err(msg) = self.apply_goto_ranges(Some(si), &[(t, t)]) {
                self.status = msg;
                return;
            }
            let sid = self.wb.sheet(si).identity;
            let first_key = sheetcore::model::CellRef::new(t.0, t.1);
            self.doc.comments.pinned_comments.insert((sid, first_key));
            self.reveal_comment_display(sid, first_key);
            self.status = format!("已定位并固定显示批注 {}", cell_name(t.0, t.1));
        }
    }

    // ---------------------------------------------------------------- 数据工具

    /// 预测工作表：Holt-Winters ETS（含自动季节性检测 + 置信上下界 + 日期时间轴外推）
    fn forecast_run(&mut self, range: &str, periods: u32) -> Result<String, String> {
        self.forecast_run_opts(range, periods, 0, 95)
    }

    fn forecast_run_opts(
        &mut self,
        range: &str,
        periods: u32,
        season_len: usize,
        confidence_pct: u8,
    ) -> Result<String, String> {
        if !self.can_change_sheets() {
            return Err(self.status.clone());
        }
        let Some(raw_rect) = Self::parse_rect(range) else {
            return Err(format!("区域「{range}」看不懂，写成 A1:B13 或 A1:A13"));
        };
        let Some((r1, c1, r2, c2)) = self.clamp_rect_to_used(raw_rect) else {
            return Err("选区内没有数据".into());
        };
        // 每列至少两个数字才参与预测。按列号取前两列分别作时间轴和数值，只有一列时按样本序号外推。
        let sh_src = self.wb.sheet(self.sheet_idx);
        let mut counts = vec![0u8; (c2 - c1 + 1) as usize];
        for (pos, cell) in sh_src.iter_rect_views((r1, c1, r2, c2)) {
            #[cfg(test)]
            crate::m5p2b_s_work::add(1);
            if matches!(cell.value().as_ref(), Value::Number(_)) {
                let count = &mut counts[(pos.col - c1) as usize];
                *count = count.saturating_add(1);
            }
        }
        let mut numeric_cols = (c1..=c2).zip(counts).filter_map(|(c, n)| (n >= 2).then_some(c));
        let Some(first) = numeric_cols.next() else {
            return Err("选区内没有至少两个数字的列".into());
        };
        let (date_col, vc) = match numeric_cols.next() {
            Some(second) => (Some(first), second),
            None => (None, first),
        };
        let mut xs: Vec<f64> = Vec::new();
        let mut ys: Vec<f64> = Vec::new();
        let mut date_fmt: Option<String> = None;
        // A single-column page iterator visits rows in increasing order. Missing
        // time values still fall back to the one-based ordinal of the observed Y.
        for (pos, cell) in sh_src.iter_rect_views((r1, vc, r2, vc)) {
            #[cfg(test)]
            crate::m5p2b_s_work::add(1);
            let r = pos.row;
            if let Value::Number(y) = cell.value().into_owned() {
                let x = if let Some(dc) = date_col {
                    if date_fmt.is_none() {
                        let f = &self.wb.styles.get(sh_src.style_of(r, dc)).format;
                        if sheetcore::style::is_date_format(f) {
                            date_fmt = Some(f.clone());
                        }
                    }
                    match sh_src.value(r, dc) {
                        Value::Number(xv) => xv,
                        _ => xs.len() as f64 + 1.0,
                    }
                } else {
                    xs.len() as f64 + 1.0
                };
                xs.push(x);
                ys.push(y);
            }
        }
        if ys
            .len()
            .checked_add(1)
            .and_then(|n| n.checked_add(periods as usize))
            .is_none_or(|rows| rows > sheetcore::sync::MAX_ROWS as usize)
        {
            return Err("工作表无法容纳表头、全部历史值和预测期数，请缩小范围或减少期数".into());
        }
        let conf = (confidence_pct.clamp(50, 99) as f64) / 100.0;
        let forced_season = (season_len > 0).then_some(season_len);
        let Some(ets) = sheetcore::forecast::ets(&ys, periods as usize, forced_season, conf) else {
            return Err("数据太少，至少需要 2 个数值点才能预测".into());
        };
        let x_step = if xs.len() >= 2 {
            let mut diffs: Vec<f64> = xs.windows(2).map(|w| w[1] - w[0]).filter(|d| d.is_finite() && *d > 0.0).collect();
            diffs.sort_by(|a, b| a.total_cmp(b));
            diffs.get(diffs.len() / 2).copied().unwrap_or(1.0)
        } else {
            1.0
        };
        let last_x = xs.last().copied().unwrap_or(0.0);
        let calendar = date_fmt.as_ref().and_then(|_| fill_seq::monthly_axis(&xs, self.wb.date_system));
        if calendar.as_ref().is_some_and(|f| !f(periods as i64).is_finite()) {
            return Err("预测日期超出工作簿支持的年份，请减少预测期数".into());
        }

        xs.extend((1..=ets.future.len()).map(|period| {
            calendar.as_ref().map_or_else(
                || last_x + x_step * period as f64,
                |f| f(period as i64),
            )
        }));

        // 新建工作表
        let mut name = "预测".to_string();
        let mut k = 2;
        while self.wb.sheets.iter().any(|s| s.name == name) {
            name = format!("预测{k}");
            k += 1;
        }
        let mut sh = sheetcore::Sheet::new_blank(name.clone());
        let date_sid = date_fmt.as_ref().map(|fmt| {
            let mut st = sheetcore::style::CellStyle::default();
            st.format = fmt.clone();
            self.wb.styles.intern(st)
        });
        let pct_lbl = confidence_pct.clamp(50, 99);
        sh.set(0, 0, Cell { value: Value::Text(if date_fmt.is_some() { "时间" } else { "期" }.into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("原值".into()), formula: None });
        sh.set(0, 2, Cell { value: Value::Text("ETS拟合值".into()), formula: None });
        sh.set(0, 3, Cell { value: Value::Text("预测值".into()), formula: None });
        sh.set(0, 4, Cell { value: Value::Text(format!("{pct_lbl}%置信下界").into()), formula: None });
        sh.set(0, 5, Cell { value: Value::Text(format!("{pct_lbl}%置信上界").into()), formula: None });
        // Historical and projected points use the same axis and date format.
        for i in 0..xs.len() {
            let r = i as u32 + 1;
            sh.set(r, 0, Cell { value: Value::Number(xs[i]), formula: None });
            if let Some(sid) = date_sid {
                sh.set_style(r, 0, sid);
            }
            if i >= ys.len() {
                continue;
            }
            sh.set(r, 1, Cell { value: Value::Number(ys[i]), formula: None });
            sh.set(r, 2, Cell { value: Value::Number(ets.fitted[i]), formula: None });
        }
        let n = ys.len() as u32;
        for k in 0..ets.future.len() {
            let r = n + 1 + k as u32;
            sh.set(r, 3, Cell { value: Value::Number(ets.future[k]), formula: None });
            sh.set(r, 4, Cell { value: Value::Number(ets.lower[k]), formula: None });
            sh.set(r, 5, Cell { value: Value::Number(ets.upper[k]), formula: None });
        }
        let info = [
            ("水平平滑 α", ets.alpha),
            ("趋势平滑 β", ets.beta),
            ("季节平滑 γ", ets.gamma),
            ("季节周期", ets.season_len as f64),
            ("均方根误差 RMSE", ets.rmse),
            ("平均绝对误差 MAE", ets.mae),
            ("拟合优度 R²", ets.r2),
        ];
        sh.set(0, 7, Cell { value: Value::Text("ETS 模型参数".into()), formula: None });
        for (i, (k2, v)) in info.iter().enumerate() {
            let r = i as u32 + 1;
            sh.set(r, 7, Cell { value: Value::Text((*k2).into()), formula: None });
            sh.set(r, 8, Cell { value: Value::Number(*v), formula: None });
        }
        let prev_focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let was_collab = self.net.is_some();
        let intent = sheetcore::tx::TxIntent::from_sheet_tab(
            sheetcore::tx::SheetTabIntent::Append { sheet: Box::new(sh) },
        );
        self.execute_local_tx(intent, Some("生成预测工作表".into()), prev_focus)
            .map_err(|_| {
                if !was_collab {
                    self.status = "无法创建预测工作表".into();
                }
                self.status.clone()
            })?;
        if !was_collab {
            let idx = self.wb.sheets.len().saturating_sub(1);
            self.switch_sheet_view(idx);
            self.sel = (0, 0);
            self.sel_end = (0, 0);
            self.status = format!(
                "已生成 ETS 预测表「{name}」：季节周期={}，RMSE={:.4}，R²={:.3}，外推 {} 期（{pct_lbl}% 置信区间）",
                ets.season_len,
                ets.rmse,
                ets.r2,
                periods
            );
        }
        Ok(self.status.clone())
    }

    /// 分类汇总
    fn subtotal_run(
        &mut self,
        range: &str,
        key: &str,
        value_cols: &str,
        f: sheetcore::subtotal::SubFn,
    ) -> Result<String, String> {
        self.subtotal_run_opts(
            range,
            key,
            value_cols,
            f,
            sheetcore::subtotal::SubtotalOpts {
                replace_existing: false,
                page_break_between_groups: false,
                summary_below: true,
            },
        )
    }

    fn subtotal_run_opts(
        &mut self,
        range: &str,
        key: &str,
        value_cols: &str,
        f: sheetcore::subtotal::SubFn,
        opts: sheetcore::subtotal::SubtotalOpts,
    ) -> Result<String, String> {
        let Some(raw_rect) = Self::parse_rect(range) else {
            return Err(format!("区域「{range}」看不懂"));
        };
        let Some(rect) = self.clamp_rect_to_used(raw_rect) else {
            return Err("选区内没有可分组的行".into());
        };
        let key_col = Self::parse_col(key)
            .ok_or_else(|| format!("分组列「{key}」看不懂，写成 A 或 1"))?;
        let mut cols: Vec<u32> = Vec::new();
        for part in value_cols.split([',', '，']) {
            let p = part.trim();
            if p.is_empty() {
                continue;
            }
            let c = Self::parse_col(p).ok_or_else(|| format!("汇总列「{p}」看不懂"))?;
            cols.push(c);
        }
        if cols.is_empty() {
            return Err("至少填一个汇总列".into());
        }
        if self.rect_overlaps_any_pivot(self.sheet_idx, rect) {
            return Err("不能在数据透视表区域内执行分类汇总".into());
        }
        if !self.write_preflight_op(&[], "分类汇总", sheetcore::protection::ProtOp::InsertRows) {
            return Err(self.status.clone());
        }
        let intent = sheetcore::room_tx::SubtotalIntent::Apply {
            sheet: self.sheet_idx,
            region: rect,
            key_col,
            value_cols: cols,
            func: f,
            opts,
        };
        self.execute_subtotal_intent(intent)
    }

    pub(crate) fn subtotal_remove(&mut self, range: &str) -> Result<String, String> {
        let Some(raw_rect) = Self::parse_rect(range) else {
            return Err(format!("区域「{range}」看不懂"));
        };
        let Some(rect) = self.clamp_rect_to_used(raw_rect) else {
            return Err("选区内没有可移除的分类汇总行".into());
        };
        if self.rect_overlaps_any_pivot(self.sheet_idx, rect) {
            return Err("不能在数据透视表区域内移除分类汇总".into());
        }
        if !self.write_preflight_op(&[], "移除分类汇总", sheetcore::protection::ProtOp::DeleteRows) {
            return Err(self.status.clone());
        }
        let intent = sheetcore::room_tx::SubtotalIntent::Remove {
            sheet: self.sheet_idx,
            region: rect,
        };
        self.execute_subtotal_intent(intent)
    }

    fn flash_local_owner(&self, r: u32, c: u32) -> bool {
        self.net.as_ref().is_none_or(|n| {
            self.doc.collab.peer.as_ref().is_some_and(|p| {
                p.cells
                    .get(&(self.sheet_idx, r, c))
                    .is_none_or(|op| op.site == n.site)
            })
        })
    }

    fn flash_stamp(&self) -> flash_fill::Stamp {
        flash_fill::Stamp::new(
            self.wb.sheet(self.sheet_idx),
            self.doc_gen,
            self.selection_index().key(),
            self.sel,
            self.app.prefs.flash_fill_source_totals,
        )
    }

    fn flashfill_run(
        &mut self,
        range: &str,
        src: &str,
        dst: &str,
        aux: &str,
    ) -> Result<String, String> {
        self.start_manual_flash_fill(range, src, dst, aux, false)?;
        Ok(self.status.clone())
    }

    fn start_manual_flash_fill(
        &mut self,
        range: &str,
        src: &str,
        dst: &str,
        aux: &str,
        background: bool,
    ) -> Result<(), String> {
        let rect = Self::parse_rect(range).ok_or("请输入有效的填充区域")?;
        let source = Self::parse_col(src).ok_or("请输入有效的源列")?;
        let dest = Self::parse_col(dst).ok_or("请输入有效的目标列")?;
        let aux = if aux.trim().is_empty() {
            None
        } else {
            Some(Self::parse_col(aux).ok_or("请输入有效的辅助列")?)
        };
        let req = flash_fill::Request {
            rect,
            anchor: (rect.0, dest),
            origin: flash_fill::Origin::Manual { source, dest, aux },
            ..Default::default()
        };
        self.start_flash_fill(req, None, background)
    }

    pub(crate) fn start_drag_flash_fill(
        &mut self,
        snapshot: Workbook,
        rect: selection_index::CellRect,
        anchor: (u32, u32),
        examples: Vec<u32>,
        allowed: std::collections::HashSet<u32>,
    ) -> Result<(), String> {
        self.start_flash_fill(
            flash_fill::Request {
                rect,
                anchor,
                origin: flash_fill::Origin::Drag,
                examples: Some(examples),
                allowed: Some(allowed.into()),
                ..Default::default()
            },
            Some(snapshot),
            true,
        )
    }

    pub(crate) fn flash_fill_from_shortcut(&mut self) {
        self.flash_fill_exec(false);
    }

    pub(crate) fn flash_fill_instant_or_dialog(&mut self) {
        self.flash_fill_exec(true);
    }

    fn flash_fill_exec(&mut self, dialog_fallback: bool) {
        if self.edit_blocked() || !self.finish_pending_edit() {
            return;
        }
        let sh = self.wb.sheet(self.sheet_idx);
        let last = sh.used_bounds().map_or(0, |b| b.2);
        let mut req = match flash_fill::Request::selected(&self.sel_rects(), self.sel, last) {
            Ok(req) => req,
            Err(e) => {
                self.status = e;
                return;
            }
        };
        let previous = self.editor.last_flash_fill.as_ref().filter(|prev| {
            prev.target.sheet == self.sheet_idx && prev.target.valid(self)
        });
        if let Some(prev) = previous
            && self.editor.flash_job.is_none() && self.editor.flash_pending.is_none()
            && self.interaction.selected_sheets.len() <= 1
            && prev.completed_auto(&self.flash_stamp(), &req)
        {
            self.clear_flash_ghost();
            self.status = "智能填充已完成，当前区域没有待填空格".into();
            return;
        }
        if let Some(prev) = previous
            && let Some(column) = prev.columns().find(|s| s.dst_col == req.anchor.1)
            && let Some(retry) = column.retry(sh, &req, None, |r, c| self.flash_local_owner(r, c))
        {
            req = retry;
        } else {
            req.dialog_fallback = dialog_fallback && self.doc.view.extra_sel.is_empty();
        }
        if let Err(e) = self.start_flash_fill(req, None, true) {
            self.status = e;
        }
    }

    fn start_flash_fill(
        &mut self,
        mut req: flash_fill::Request,
        original: Option<Workbook>,
        background: bool,
    ) -> Result<(), String> {
        self.clear_flash_ghost();
        if self.editor.flash_job.is_some() || self.editor.flash_pending.is_some() {
            return Err("正在识别填充规律，请先等待或取消".into());
        }
        if self.interaction.selected_sheets.len() > 1 {
            return Err("智能填充请先取消工作表成组选择".into());
        }
        if self.edit_blocked() {
            return Err(self.status.clone());
        }
        let sh = self.wb.sheet(self.sheet_idx);
        req.include_source_totals = self.app.prefs.flash_fill_source_totals;
        if background && req.large(sh) {
            let snapshot = original.unwrap_or_else(|| {
                let mut wb = Workbook::new_blank();
                wb.sheets = vec![sheetcore::flashfill::flash_fill_snapshot(sh)];
                wb.styles = self.wb.styles.clone();
                wb.date_system = self.wb.date_system;
                wb
            });
            let target = sheet_edit_target::SheetEditTarget::current(self, self.sel);
            self.editor.flash_job = Some(flash_fill::Job::start(
                snapshot,
                req,
                target,
                self.flash_stamp(),
            )?);
            self.status = "正在识别填充规律，可取消".into();
            return Ok(());
        }
        let result = match original {
            Some(wb) => req.plan_many(&wb, 0, None),
            None => req.plan_many(&self.wb, self.sheet_idx, None),
        };
        self.finish_flash_plans(req, result, false)
    }

    fn poll_flash_fill(&mut self, ctx: &egui::Context) {
        if self.editor.flash_pending.is_some() {
            if let Err(e) = self.poll_flash_pending(ctx) {
                self.status = e;
            }
            return;
        }
        let Some(job) = self.editor.flash_job.as_ref() else {
            return;
        };
        let result = if job.target.sheet != self.sheet_idx
            || !job.target.valid(self)
            || job.stamp != self.flash_stamp()
            || self.editing.is_some()
            || self.editor.dv_alert.is_some()
            || self.chrome.dialog_modal
            || self.interaction.selected_sheets.len() > 1
        {
            Err("工作表、数据或选区已变化，已取消智能填充".to_string())
        } else {
            job.poll(ctx)
        };
        if matches!(result, Ok(None)) {
            return;
        }
        self.editor.flash_job = None;
        let result = result.and_then(|completed| match completed {
            Some((req, plans)) => {
                ctx.request_repaint();
                self.finish_flash_plans(req, plans, true)
            }
            None => Ok(()),
        });
        if let Err(e) = result {
            self.status = e;
        }
    }

    fn finish_flash_fill(
        &mut self,
        req: flash_fill::Request,
        result: Result<sheetcore::flashfill::FlashFillPlan, String>,
    ) -> Result<(), String> {
        self.finish_flash_plans(req, result.map(|plan| vec![plan]), false)
    }

    fn finish_flash_plans(
        &mut self,
        req: flash_fill::Request,
        result: Result<flash_fill::Plans, String>,
        deferred: bool,
    ) -> Result<(), String> {
        if self.edit_blocked() {
            return Err(self.status.clone());
        }
        let plans = match result {
            Ok(plans) => plans,
            Err(e)
                if req.dialog_fallback
                    && (e.contains("相邻列没有") || e.contains("选区内没有可用")) =>
            {
                let (r1, c1, r2, c2) = req.rect;
                self.dialogs.data.ff_dlg = Some(FlashDlg {
                    target: sheet_edit_target::SheetEditTarget::current(self, self.sel),
                    selection: self.sel_rects(),
                    range: format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2)),
                    src_col: col_label(if c1 == c2 { c1.saturating_sub(1) } else { c1 }),
                    dst_col: col_label(if c1 == c2 { c1.max(1) } else { c2 }),
                    aux_col: String::new(),
                    msg: "未检测到相邻数据，请指定源列和目标列".into(),
                });
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        if plans.is_empty() {
            return Err("请选择包含示例和待填空格的区域".into());
        }
        let target = sheet_edit_target::SheetEditTarget::current(self, self.sel);
        let pending = flash_fill::Pending::new(
            target,
            self.flash_stamp(),
            req,
            plans,
            self.wb.sheet(self.sheet_idx).dv.clone(),
        );
        if pending.ask() || deferred {
            self.status = if pending.ask() {
                "多种规律符合示例，请先核对预览"
            } else {
                "正在检查填充结果"
            }
            .into();
            self.editor.flash_pending = Some(pending);
            return Ok(());
        }
        self.validate_and_apply_flash(pending, None, false)
    }

    fn poll_flash_pending(&mut self, ctx: &egui::Context) -> Result<(), String> {
        use flash_fill::Decision;
        let Some(mut p) = self.editor.flash_pending.take() else {
            return Ok(());
        };
        if p.target.sheet != self.sheet_idx
            || !p.target.valid(self)
            || p.stamp != self.flash_stamp()
            || p.dv != self.wb.sheet(self.sheet_idx).dv
            || self.editing.is_some()
            || self.editor.dv_alert.is_some()
            || self.interaction.selected_sheets.len() > 1
            || (!p.ask() && self.chrome.dialog_modal)
        {
            return Err("工作表、验证规则或选区已变化，已取消智能填充".into());
        }
        let action = p.present(ctx);
        if !matches!(action, Decision::Wait) {
            ctx.request_repaint();
        }
        match action {
            Decision::Wait => {
                self.editor.flash_pending = Some(p);
                Ok(())
            }
            Decision::Cancel => Err("智能填充已取消，未写入数据".into()),
            Decision::Inspect => {
                let notes = p.take_warning().ok_or("验证结果已失效")?;
                self.apply_goto_ranges(None, &flash_fill::ranges(notes.cells))?;
                self.status = "已选中需要确认的单元格，未写入数据".into();
                Ok(())
            }
            Decision::Replan => {
                let snapshot = if p.req.origin == flash_fill::Origin::Drag {
                    Some(self.drag_flash_snapshot()?)
                } else {
                    None
                };
                self.start_flash_fill(p.req, snapshot, true)
            }
            Decision::Validate | Decision::Accept | Decision::Apply => {
                let accepted = p.take_warning();
                let defer = !matches!(action, Decision::Apply)
                    && p.req.large(self.wb.sheet(self.sheet_idx));
                self.validate_and_apply_flash(p, accepted, defer)
            }
        }
    }

    fn validate_and_apply_flash(
        &mut self,
        mut pending: flash_fill::Pending,
        accepted: Option<flash_fill::Notices>,
        defer: bool,
    ) -> Result<(), String> {
        if self.edit_blocked() {
            return Err(self.status.clone());
        }
        let req = &pending.req;
        let plans = &pending.plans;
        for (i, plan) in plans.iter().enumerate() {
            let part = req.part(i);
            if let Some(overwrite) = &part.overwrite {
                if plan
                    .writes
                    .iter()
                    .any(|w| overwrite.contains(&w.row) && !self.flash_local_owner(w.row, w.col))
                {
                    return Err("其他成员已更新填充结果，未覆盖对方的修改".into());
                }
                if plan.unmatched_rows.iter().any(|r| overwrite.contains(r)) {
                    return Err("新规律无法匹配部分已填结果，已保留原值，请补充示例".into());
                }
            }
        }
        let drag = req.origin == flash_fill::Origin::Drag;
        let notices = self.validate_flash_fill(plans, drag)?;
        if !notices.cells.is_empty() && accepted.as_ref() != Some(&notices) {
            self.status = format!("{} 个单元格需要确认，尚未写入数据", notices.cells.len());
            pending.warning(notices);
            self.editor.flash_pending = Some(pending);
            return Ok(());
        }
        if defer {
            pending.apply_later(accepted);
            self.editor.flash_pending = Some(pending);
            self.status = "即将应用智能填充，可取消".into();
            return Ok(());
        }
        let refined = req.part(0).overwrite.is_some();
        let undo_id = if drag {
            let old = self.undo.top_undo_id();
            self.commit_drag_flash_fill(&plans[0])?;
            self.undo.top_undo_id().filter(|id| Some(*id) != old)
        } else if plans.iter().any(|p| !p.writes.is_empty()) {
            let id = self.commit_flash_batch(
                plans,
                if refined {
                    "智能填充修正"
                } else {
                    "智能填充"
                },
            )?;
            (id != 0).then_some(id)
        } else {
            None
        };
        let summary = flash_fill::describe(plans, refined);
        self.status = if plans.len() == 1 {
            format!("智能填充 · {} · {summary}", plans[0].rule.label())
        } else {
            format!("智能填充 · {summary}")
        };
        if undo_id.is_none() && plans.iter().all(|p| p.unmatched == 0) {
            return Ok(());
        }
        let stamp = self.flash_stamp();
        let mut previous = vec![];
        if let Some(mut old) = self.editor.last_flash_fill.take()
            && refined
        {
            previous.append(&mut old.siblings);
            previous.push(old);
        }
        let mut sessions = Vec::with_capacity(plans.len());
        for (i, plan) in pending.plans.into_iter().enumerate() {
            let part = req.part(i);
            let target =
                sheet_edit_target::SheetEditTarget::current(self, (part.anchor.0, plan.dst_col));
            let prior = previous
                .iter()
                .position(|s| s.dst_col == plan.dst_col)
                .map(|idx| previous.swap_remove(idx));
            sessions.push(FlashFillSession::new(
                target,
                stamp.clone(),
                undo_id,
                self.wb.sheet(self.sheet_idx),
                plan,
                part,
                prior,
            ));
        }
        let mut session = sessions.pop().unwrap();
        session.summary = summary;
        // A correction may only touch one column of a split. Keep the other
        // columns available for another correction or retry in the same menu.
        sessions.extend(previous);
        sessions.sort_unstable_by_key(|s| s.dst_col);
        session.siblings = sessions;
        self.editor.last_fill = None;
        self.editor.last_paste = None;
        self.editor.last_flash_fill = Some(session);
        Ok(())
    }

    fn draw_flash_result(&mut self, ctx: &egui::Context, anchor: egui::Pos2) {
        use flash_fill::Action;
        let Some(s) = self.editor.last_flash_fill.as_ref() else {
            return;
        };
        if s.dismissed
            || self.editor.flash_job.is_some()
            || self.editor.flash_pending.is_some()
            || s.target.sheet != self.sheet_idx
            || !s.target.valid(self)
            || self.chrome.dialog_modal
        {
            return;
        }
        let stale = s.stamp != self.flash_stamp();
        if stale
            && !s.columns().any(|col| {
                col.dst_col == self.sel.1
                    && col.contains_row(self.sel.0)
                    && !col.unmatched.is_empty()
            })
        {
            return;
        }
        let id = s.undo_id;
        let action = flash_fill::badge(
            ctx,
            anchor,
            self.editor.last_flash_fill.as_mut().unwrap(),
            stale,
        );
        let s = self.editor.last_flash_fill.as_ref().unwrap();
        match action {
            Some(Action::Locate(_) | Action::Select(_)) => {
                let (ranges, at) = if let Some(Action::Locate(back)) = action {
                    let Some(entry) = s.neighbor(back) else {
                        return;
                    };
                    (vec![(entry.0, entry.0)], Some(entry))
                } else {
                    let points = if matches!(action, Some(Action::Select(true))) {
                        s.current_results(self.wb.sheet(self.sheet_idx), |r, c| self.flash_local_owner(r, c))
                    } else {
                        s.coordinates(false)
                    };
                    if points.is_empty() {
                        return;
                    }
                    (flash_fill::ranges(points), None)
                };
                if let Err(e) = self.apply_goto_ranges(None, &ranges) {
                    self.status = e;
                    return;
                }
                let stamp = self.flash_stamp();
                if let Some(s) = self.editor.last_flash_fill.as_mut() {
                    s.stamp = stamp;
                    s.cursor = at.map(|a| a.0);
                    if let Some(((r, c), pos, total)) = at {
                        self.status = format!("未匹配 {pos}/{total} · {}", cell_name(r, c));
                    }
                }
            }
            Some(Action::Undo) if id.is_some() && id == self.undo.top_undo_id() => {
                if self.apply_undo(false) {
                    self.editor.last_flash_fill = None;
                }
            }
            Some(Action::Retry) => {
                let requests = s
                    .columns()
                    .filter_map(|col| {
                        col.unmatched_request(self.wb.sheet(self.sheet_idx), |r, c| {
                            self.flash_local_owner(r, c)
                        })
                    })
                    .collect::<Vec<_>>();
                if requests.is_empty() {
                    self.status = "没有可重试的未匹配空格".into();
                    return;
                }
                let req = flash_fill::Request::combine(requests);
                if let Err(e) = self.start_flash_fill(req, None, true) {
                    self.status = e;
                }
            }
            Some(Action::Choose(c, idx)) => {
                let Some(col) = s.columns().find(|s| s.dst_col == c) else {
                    return;
                };
                let selected = flash_fill::Request {
                    anchor: (col.target.at.0, c),
                    ..Default::default()
                };
                let retry = col.retry(
                    self.wb.sheet(self.sheet_idx),
                    &selected,
                    Some(idx),
                    |r, c| self.flash_local_owner(r, c),
                );
                if let Some(req) = retry
                    && let Err(e) = self.start_flash_fill(req, None, true)
                {
                    self.status = e;
                }
            }
            _ => {}
        }
    }

    /// 合并计算（同步入口，供无头探针与直接测试调用）。
    fn consolidate_run(
        &mut self,
        sources: &str,
        f: sheetcore::consolidate::ConsFn,
        row_labels: bool,
        col_labels: bool,
    ) -> Result<String, String> {
        match self.consolidate_run_with_ctx(None, sources, f, row_labels, col_labels)? {
            ConsRunOutcome::Completed(msg) => Ok(msg),
            ConsRunOutcome::RunningBg => Ok(self.status.clone()),
        }
    }

    /// 合并计算：当 `ctx.is_some()` 且包含外部工作簿或源面积较大（> 20,000 格）时，
    /// 将外部 `xlsx::load` 与 `plan_consolidate_at` 卸载至后台线程，就绪后回 UI 线程
    /// 校验文档/工作表版本与写权限再通过 `execute_local_tx` 提交。
    pub(crate) fn consolidate_run_with_ctx(
        &mut self,
        ctx: Option<&egui::Context>,
        sources: &str,
        f: sheetcore::consolidate::ConsFn,
        row_labels: bool,
        col_labels: bool,
    ) -> Result<ConsRunOutcome, String> {
        enum ConsTarget {
            Local {
                label: String,
                sheet: String,
                rect: (u32, u32, u32, u32),
            },
            External {
                label: String,
                raw_file: PathBuf,
                sheet: String,
                rect: (u32, u32, u32, u32),
            },
        }

        const ASYNC_AREA_THRESHOLD: u64 = 20_000;
        let cur_sheet_name = self.wb.sheet(self.sheet_idx).name.clone();
        let base_dir = self
            .wb
            .path
            .as_deref()
            .and_then(|p| p.parent())
            .map(std::path::Path::to_path_buf);
        let mut parsed_targets: Vec<ConsTarget> = Vec::new();
        let mut has_external = false;
        let mut total_area: u64 = 0;

        for line in sources.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let parsed = sheetcore::consolidate::parse_source_ref(line)?;
            let Some(rect) = Self::parse_rect(&parsed.range) else {
                return Err(format!("引用「{line}」的区域看不懂"));
            };
            if let Some(raw_file) = parsed.file {
                has_external = true;
                let sheet = parsed.sheet.unwrap_or_else(|| "Sheet1".to_string());
                parsed_targets.push(ConsTarget::External {
                    label: line.to_string(),
                    raw_file,
                    sheet,
                    rect,
                });
            } else {
                let sheet = parsed.sheet.unwrap_or_else(|| cur_sheet_name.clone());
                let Some(sh) = self.wb.sheets.iter().find(|x| x.name == sheet) else {
                    return Err(format!("没有工作表「{sheet}」"));
                };
                let (r1, c1, mut r2, mut c2) = rect;
                let raw_area = (r2.saturating_sub(r1) as u64 + 1)
                    .saturating_mul(c2.saturating_sub(c1) as u64 + 1);
                if raw_area > 200_000
                    && let Some((_, _, ur2, uc2)) = sh.used_bounds()
                {
                    r2 = r2.min(ur2);
                    c2 = c2.min(uc2);
                }
                let area = if r2 >= r1 && c2 >= c1 {
                    (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64
                } else {
                    0
                };
                total_area = total_area.saturating_add(area);
                parsed_targets.push(ConsTarget::Local {
                    label: sheet.clone(),
                    sheet,
                    rect,
                });
            }
        }
        if parsed_targets.is_empty() {
            return Err("至少填一行引用位置，例如 一月!A1:B10".into());
        }

        // 没有界面时问不了密码，带密码的文件直接报错。
        let asker = ctx.map(|ctx| {
            self.dialogs.security.file_passwords.asker(
                self.doc_uid,
                file_password::Reader::Consolidate,
                Some(ctx.clone()),
            )
        });
        let execute_targets = move |targets: &[ConsTarget],
                               local_sheets: &std::collections::HashMap<String, sheetcore::Sheet>,
                               base_dir: Option<&std::path::Path>,
                               at: (u32, u32)|
         -> Result<sheetcore::consolidate::ConsPlan, String> {
            let mut ext_books: std::collections::HashMap<PathBuf, Workbook> =
                std::collections::HashMap::new();
            let mut resolved_paths: Vec<Option<PathBuf>> = Vec::with_capacity(targets.len());
            for item in targets {
                match item {
                    ConsTarget::Local { .. } => resolved_paths.push(None),
                    ConsTarget::External { raw_file, .. } => {
                        let resolved = if raw_file.is_relative() {
                            if let Some(dir) = base_dir {
                                let candidate = dir.join(raw_file);
                                if candidate.exists() {
                                    candidate
                                } else {
                                    raw_file.clone()
                                }
                            } else {
                                raw_file.clone()
                            }
                        } else {
                            raw_file.clone()
                        };
                        if !ext_books.contains_key(&resolved) {
                            let ask = |path: &std::path::Path, wrong| asker.as_ref()?.ask(path, wrong);
                            let (loaded, _) = sheetcore::other_book::load_workbook(&resolved, &ask)
                                .map_err(|e| {
                                    format!("无法读取外部工作簿「{}」：{e}", resolved.display())
                                })?;
                            ext_books.insert(resolved.clone(), loaded);
                        }
                        resolved_paths.push(Some(resolved));
                    }
                }
            }
            let mut sheet_sources: Vec<sheetcore::consolidate::SheetSource<'_>> =
                Vec::with_capacity(targets.len());
            for (item, resolved_opt) in targets.iter().zip(resolved_paths.iter()) {
                match item {
                    ConsTarget::Local { label, sheet, rect } => {
                        let Some(sh) = local_sheets.get(sheet) else {
                            return Err(format!("没有工作表「{sheet}」"));
                        };
                        sheet_sources.push(sheetcore::consolidate::SheetSource {
                            label: label.clone(),
                            sheet: sh,
                            rect: *rect,
                        });
                    }
                    ConsTarget::External {
                        label, sheet, rect, ..
                    } => {
                        let path = resolved_opt.as_ref().expect("external path resolved above");
                        let ext = ext_books.get(path).expect("external workbook loaded above");
                        let Some(sh) = ext
                            .sheets
                            .iter()
                            .find(|x| x.name == *sheet || x.name.eq_ignore_ascii_case(sheet))
                        else {
                            return Err(format!(
                                "外部工作簿「{}」中没有工作表「{sheet}」",
                                path.display()
                            ));
                        };
                        sheet_sources.push(sheetcore::consolidate::SheetSource {
                            label: label.clone(),
                            sheet: sh,
                            rect: *rect,
                        });
                    }
                }
            }
            sheetcore::consolidate::plan_consolidate_at(
                at,
                &sheet_sources,
                f,
                row_labels,
                col_labels,
            )
        };

        let at = self.sel;
        let mut local_sheets: std::collections::HashMap<String, sheetcore::Sheet> =
            std::collections::HashMap::new();
        for item in &parsed_targets {
            if let ConsTarget::Local { sheet, .. } = item
                && !local_sheets.contains_key(sheet)
                && let Some(sh) = self.wb.sheets.iter().find(|x| x.name == *sheet)
            {
                local_sheets.insert(sheet.clone(), sh.search_snapshot());
            }
        }

        if let Some(wake_ctx) = ctx
            && (has_external || total_area > ASYNC_AREA_THRESHOLD)
        {
            let doc_uid = self.doc_uid;
            let wb_epoch = self.workspace.wb_epoch;
            let doc_gen = self.doc_gen;
            let sheet_identity = self.wb.sheet(self.sheet_idx).identity;
            let sources = sources.to_owned();
            let wake = wake_ctx.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
                let result = execute_targets(&parsed_targets, &local_sheets, base_dir.as_deref(), at);
                let _ = tx.send(crate::doc_session::BgConsolidateDone {
                    doc_uid,
                    wb_epoch,
                    doc_gen,
                    sheet_identity,
                    at,
                    func: f,
                    sources,
                    row_labels,
                    col_labels,
                    result,
                });
                wake.request_repaint();
            });
            self.doc.calc.bg_consolidate_rx = Some(rx);
            self.status = "正在后台执行合并计算…".into();
            return Ok(ConsRunOutcome::RunningBg);
        }

        let plan = execute_targets(&parsed_targets, &local_sheets, base_dir.as_deref(), at)?;
        let msg = self.commit_consolidate_plan(self.sheet_idx, at, f, plan)?;
        Ok(ConsRunOutcome::Completed(msg))
    }

    fn commit_consolidate_plan(
        &mut self,
        sheet_idx: usize,
        at: (u32, u32),
        f: sheetcore::consolidate::ConsFn,
        plan: sheetcore::consolidate::ConsPlan,
    ) -> Result<String, String> {
        if sheet_idx >= self.wb.sheets.len() {
            let msg = "目标工作表不存在".to_string();
            self.status = msg.clone();
            return Err(msg);
        }
        if let Err(err) = sheetcore::consolidate::validate_target_sheet(self.wb.sheet(sheet_idx), &plan) {
            self.status = err.clone();
            return Err(err);
        }
        let keys: Vec<(u32, u32)> = plan.writes.iter().map(|(pos, _)| *pos).collect();
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(sheet_idx);
        req.content_cells = keys;
        if self.preflight_access(&req, "合并计算").is_err() {
            return Err(self.status.clone());
        }
        let rep = plan.report;
        let writes: Vec<sheetcore::tx::CellWrite> = plan
            .writes
            .into_iter()
            .map(|((row, col), cell)| sheetcore::tx::CellWrite::cell(row, col, cell))
            .collect();
        let intent = sheetcore::tx::TxIntent::from_cell_batch(sheet_idx, writes);
        match self.execute_local_tx(intent, Some("合并计算".into()), (sheet_idx, at.0, at.1)) {
            Ok(_) | Err(sheetcore::tx::TxError::NoOp) => {}
            Err(err) => return Err(format!("合并计算写入失败：{err:?}")),
        }
        self.status = format!(
            "合并计算（{}）：{} 行 × {} 列，写在 {}",
            f.label(),
            rep.rows,
            rep.cols,
            cell_name(at.0, at.1)
        );
        Ok(self.status.clone())
    }

    /// 列字母或 1 起的列号
    fn parse_col(s: &str) -> Option<u32> {
        let raw=s.trim();
        let t=raw.strip_suffix('列').unwrap_or(raw).trim_end();
        if t.is_empty(){return None;}
        let max=sheetcore::sync::MAX_COLS;
        if t.bytes().all(|ch|ch.is_ascii_digit()){
            let n=t.parse::<u32>().ok()?;
            return (1..=max).contains(&n).then(|| n-1);
        }
        let mut v=0u32;
        for ch in t.bytes(){
            if !ch.is_ascii_alphabetic(){return None;}
            v=v*26+u32::from(ch.to_ascii_uppercase()-b'A'+1);
            if v>max{return None;}
        }
        v.checked_sub(1)
    }

    // ---------------------------------------------------------------- 文本框

    /// 监视窗口：列出当前表的公式单元格
    fn watch_window(&mut self, ctx: &egui::Context) {
        small_dialogs::what_if_formula::watch_window(self, ctx);
    }

    /// 缩放对话框
    fn zoom_dialog(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::zoom_dialog(self, ctx);
    }

    /// 列宽/行高对话框（表头右键 → 列宽…/行高…）
    fn size_dialog(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::size_dialog(self, ctx);
    }

    fn backstage_ui(&mut self, ctx: &egui::Context) {
        if !self.app.backstage {
            return;
        }
        let page = self.app.backstage_page;
        let wb_path = self.wb.path.clone();
        let file_size_txt = if page == 0 {
            wb_path.as_ref().and_then(|p| {
                self.ensure_recent_cache()
                    .iter()
                    .find(|row| &row.path == p)
                    .map(|row| row.size_label().to_owned())
            })
        } else {
            None
        };
        let recent_entries = if page == 2 {
            self.ensure_recent_cache().iter().take(8).cloned().collect()
        } else {
            Vec::new()
        };
        let share = if page == 5 {
            self.share_panel_info(ctx)
        } else {
            None
        };
        let wb_title = self
            .wb
            .draft_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|_| self.wb.title());
        let my_templates = if page == 1 {
            self.app.my_templates.ensure_listed(ctx);
            self.app.my_templates.items().to_vec()
        } else {
            Vec::new()
        };
        let bs = backstage_ui::BackstageCtx {
            page,
            wb_path,
            wb_title,
            has_vba: self.wb.has_vba,
            sheet_count: self.wb.sheets.len(),
            cell_count: self.wb.sheet(self.sheet_idx).len(),
            link_count: self.wb.links.len(),
            file_size_txt,
            has_encryption: self.wb.has_open_password(),
            has_file_sharing_password: self.wb.file_sharing.as_ref().is_some_and(|f| f.has_password()),
            read_only_recommended: self.wb.file_sharing.as_ref().is_some_and(|f| f.read_only_recommended),
            recent_entries,
            share,
            my_templates,
        };
        let actions = backstage_ui::show_backstage(ctx, &bs, |ui, close| {
            self.draw_backstage_audit_section(ui, close);
        });
        let mut close = false;
        for act in actions {
            match act {
                backstage_ui::BackstageAction::SelectPage(p) => self.app.backstage_page = p,
                backstage_ui::BackstageAction::Close => close = true,
                backstage_ui::BackstageAction::GoHome => {
                    if self.finish_pending_edit() {
                        self.workspace.show_start = true;
                        close = true;
                    }
                }
                backstage_ui::BackstageAction::OpenOptions => {
                    self.dialogs.collab_chart_app.options_dlg_open = true;
                    close = true;
                }
                backstage_ui::BackstageAction::OpenBackupCenter => {
                    self.open_backup_center(Some(backup_center::types::BackupCenterTab::CurrentDoc));
                    close = true;
                }
                backstage_ui::BackstageAction::BackupNow => {
                    self.trigger_manual_backup_now(String::new());
                    close = true;
                }
                backstage_ui::BackstageAction::OpenVersionHistory => {
                    if let Some(path) = self.wb.path.clone() {
                        self.open_version_history_sidebar(ctx, &path);
                    }
                }
                backstage_ui::BackstageAction::OpenEditHistory => {
                    self.open_audit_panel();
                    close = true;
                }
                backstage_ui::BackstageAction::OpenRecovery => {
                    self.open_backup_center(Some(backup_center::types::BackupCenterTab::CrashRecovery));
                    close = true;
                }
                backstage_ui::BackstageAction::SaveAs => self.save(true),
                backstage_ui::BackstageAction::ExportPdf => self.export_pdf_dialog(),
                backstage_ui::BackstageAction::ExportImage => {
                    self.open_image_export_dialog(None);
                    close = true;
                }
                backstage_ui::BackstageAction::WorkbookSlimmer => {
                    self.open_wb_slimmer_dialog();
                    close = true;
                }
                backstage_ui::BackstageAction::ExportCleanCopy => self.export_clean_copy_dialog(),
                backstage_ui::BackstageAction::ProtectSheet => self.open_protect_sheet_dialog(),
                backstage_ui::BackstageAction::CheckUpdate => self.check_update(),
                backstage_ui::BackstageAction::RegisterFileAssoc => {
                    self.register_file_association(true);
                }
                backstage_ui::BackstageAction::ClearOpenPassword => {
                    self.dialogs.security.enc_dlg =
                        Some(doc_io::dialogs::EncryptDialog::remove(self.doc_uid));
                }
                backstage_ui::BackstageAction::OpenEncryptDialog => {
                    self.dialogs.security.enc_dlg =
                        Some(doc_io::dialogs::EncryptDialog::set(self.doc_uid));
                }
                backstage_ui::BackstageAction::OpenFileSharingDialog => {
                    self.open_file_sharing_dialog();
                }
                backstage_ui::BackstageAction::OpenBatchConvert => {
                    self.open_data_tool("BatchConvert");
                }
                backstage_ui::BackstageAction::CreateFromTemplate(ti) => {
                    self.create_from_template(ti);
                }
                backstage_ui::BackstageAction::UseMyTemplate(file) => {
                    self.app.my_templates.create(ctx, &file);
                }
                backstage_ui::BackstageAction::ManageTemplates => {
                    if self.finish_pending_edit() {
                        home_page::show_templates(ctx);
                        self.workspace.show_start = true;
                    }
                }
                backstage_ui::BackstageAction::SaveAsTemplate => {
                    if self.tasks.awaiting_open_workbook() {
                        self.set_status_warn(i18n::pick("文件还在打开，请稍后再存为模板", "The file is still opening. Try again shortly"));
                    } else {
                        let name = self.wb.save_file_stem().to_owned();
                        self.app.my_templates.ask_save(ctx, self.doc_uid, &name);
                    }
                }
                backstage_ui::BackstageAction::BrowseOpen => self.open(),
                backstage_ui::BackstageAction::OpenRecent(path) => self.open_any(path),
                backstage_ui::BackstageAction::PrintPreview => {
                    self.dialogs.page_setup.preview_page = 0;
                    self.dialogs.page_setup.print_preview = true;
                }
                backstage_ui::BackstageAction::OpenMembers => {
                    self.dialogs.collab_chart_app.members_open = true;
                }
                backstage_ui::BackstageAction::SaveSharedOriginal => self.save_shared_original_from_panel(),
                backstage_ui::BackstageAction::PromoteHost => {
                    if self.can_take_over_room() {
                        self.promote_to_host();
                    }
                    self.dialogs.collab_chart_app.members_open = true;
                }
                backstage_ui::BackstageAction::ConfirmStop => {
                    if let Some(net) = self.net.as_ref().filter(|n| n.hosting) {
                        members_ui::confirm_stop_in_panel(ctx, self.doc_uid, net.handle_id());
                        self.dialogs.collab_chart_app.members_open = true;
                    }
                }
                backstage_ui::BackstageAction::OpenNewWindow => {
                    match collab_session::spawn_new_window() {
                        Ok(()) => self.status = "已启动新的独立窗口".into(),
                        Err(e) => self.set_status_warn(e),
                    }
                }
                backstage_ui::BackstageAction::CopyShareInvite(msg) => {
                    ctx.copy_text(msg);
                    self.status = if i18n::is_en() {
                        "Invite copied. Paste it on Home to join."
                    } else {
                        "已复制邀请消息，其他用户粘贴即可加入"
                    }
                    .into();
                }
                backstage_ui::BackstageAction::LeaveSession => {
                    if self.net.as_ref().is_some_and(|n| !n.hosting) {
                        self.leave_session_when_saved();
                    }
                }
                backstage_ui::BackstageAction::OpenFirewall => self.open_firewall_port(),
                backstage_ui::BackstageAction::CloseCurrentTab => {
                    let idx = self.workspace.active_tab;
                    self.request_close_tab(idx);
                }
            }
        }
        if close {
            self.app.backstage = false;
            self.chrome.ribbon_tab = 1;
        }
    }

    pub(crate) fn open_wb_slimmer_dialog(&mut self) {
        if !self.finish_pending_edit() {
            return;
        }
        self.dialogs.data.wb_slimmer_dlg = Some(Box::new(
            wb_slimmer::WbSlimmerDialog::new_pending_scan(self.doc_uid, self.workspace.wb_epoch),
        ));
    }

    fn draw_wb_slimmer_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.dialogs.data.wb_slimmer_dlg.take() else {
            return;
        };
        if dlg.doc_uid != self.doc_uid {
            self.app.backup_center.clear_pre_slim_backup(dlg.doc_uid);
            return;
        }
        if dlg.is_backing_up() {
            if let Some(outcome) = self
                .app
                .backup_center
                .take_pre_slim_backup_outcome(self.doc_uid)
            {
                let current = dlg.protects(self.backup_restore_version(), self.wb.path.as_deref());
                let snap = (outcome.is_ok() && current).then(|| self.wb.clone());
                dlg.on_pre_slim_backup_outcome(
                    outcome,
                    self.doc_uid,
                    self.workspace.wb_epoch,
                    snap,
                    ctx,
                );
            } else {
                ctx.request_repaint_after(wb_slimmer::POLL_INTERVAL);
            }
        }
        let view = wb_slimmer::WbSlimmerView {
            doc_uid: self.doc_uid,
            wb_epoch: self.workspace.wb_epoch,
            coord_epoch: self.wb.coord_epoch(),
            title: self.tab_title(self.workspace.active_tab),
            is_collab: self.net.is_some() || self.doc.collab.room_lost,
            load_incomplete: self.wb.load_incomplete,
        };
        let events = dlg.poll_and_draw(ctx, &view);
        let mut keep_open = true;
        for ev in events {
            match ev {
                wb_slimmer::WbSlimmerEvent::StartScan => {
                    let snap = self.wb.clone();
                    dlg.begin_scan(self.doc_uid, self.workspace.wb_epoch, snap, ctx);
                }
                wb_slimmer::WbSlimmerEvent::StartApply { analysis, opts } => {
                    let snap = self.wb.clone();
                    dlg.begin_apply(
                        self.doc_uid,
                        self.workspace.wb_epoch,
                        snap,
                        *analysis,
                        opts,
                        None,
                        ctx,
                    );
                }
                wb_slimmer::WbSlimmerEvent::RequestPreSlimBackup => {
                    dlg.bind_pre_slim_source(self.backup_restore_version(), self.wb.path.as_deref());
                    let title = self.tab_title(self.workspace.active_tab);
                    self.app.backup_center.note_edit_revision(self.doc_uid, self.doc_gen);
                    let _ = self.app.backup_center.trigger_pre_slim_backup(
                        Some(ctx),
                        self.doc_uid,
                        title,
                        &self.wb,
                        &self.app.prefs,
                    );
                    ctx.request_repaint_after(wb_slimmer::POLL_INTERVAL);
                }
                wb_slimmer::WbSlimmerEvent::CancelPreSlimBackup => {
                    self.app.backup_center.clear_pre_slim_backup(self.doc_uid);
                }
                wb_slimmer::WbSlimmerEvent::CommitSlim { backup_receipt: Some(_), .. }
                    if !dlg.protects(self.backup_restore_version(), self.wb.path.as_deref()) =>
                {
                    dlg.on_commit_failed(crate::i18n::pick(
                        "备份后工作簿已切换或修改，请重新扫描后再瘦身",
                        "The workbook changed after backup. Scan again before optimizing.",
                    ).into());
                }
                wb_slimmer::WbSlimmerEvent::CommitSlim {
                    intent,
                    expected_doc_uid,
                    expected_wb_epoch,
                    before_bytes_ref,
                    before_is_exact_disk,
                    images_skipped_not_smaller,
                    backup_receipt,
                } => match self.execute_workbook_slim_tx(
                    *intent,
                    expected_doc_uid,
                    expected_wb_epoch,
                ) {
                    Ok(summary) => {
                        if summary.is_noop() {
                            self.status = crate::i18n::pick(
                                "未发现需要清理的冗余内容",
                                "No redundant items found to clean",
                            )
                            .into();
                        } else {
                            self.status = crate::i18n::pick(
                                "工作簿瘦身完成（可 Ctrl+Z 单步撤销，保存后释放磁盘体积）",
                                "Workbook slimming complete (Ctrl+Z to undo; save to shrink file on disk)",
                            )
                            .into();
                        }
                        dlg.on_commit_succeeded(wb_slimmer::SlimCompletionReport {
                            summary,
                            before_bytes_ref,
                            before_is_exact_disk,
                            images_skipped_not_smaller,
                            backup_receipt: backup_receipt.map(|permit| permit.receipt),
                        });
                    }
                    Err(err) => {
                        let msg = err.message().to_owned();
                        self.status = msg.clone();
                        dlg.on_commit_failed(msg);
                    }
                },
                wb_slimmer::WbSlimmerEvent::OpenBackupCenter => {
                    self.open_backup_center(Some(
                        backup_center::types::BackupCenterTab::CurrentDoc,
                    ));
                }
                wb_slimmer::WbSlimmerEvent::Close => {
                    self.app.backup_center.clear_pre_slim_backup(self.doc_uid);
                    keep_open = false;
                }
            }
        }
        if keep_open {
            self.dialogs.data.wb_slimmer_dlg = Some(dlg);
        }
    }

    /// 「选项」统一偏好设置对话框（主题 / 自动保存与恢复 / 公式与错误检查 / 编辑与滚动 / 协作与更新）
    fn options_dialog(&mut self, ctx: &egui::Context) {
        if !self.dialogs.collab_chart_app.options_dlg_open {
            return;
        }
        let before_calc = self.wb.capture_calc_settings();
        let before_autosave = self.app.autosave;
        let actions = {
            let mut octx = backstage_ui::OptionsCtx {
                open: &mut self.dialogs.collab_chart_app.options_dlg_open,
                tab: &mut self.dialogs.collab_chart_app.options_dlg_tab,
                prefs: &mut self.app.prefs,
                autosave: &mut self.app.autosave,
                ec: &mut self.app.ec,
                manual_calc: &mut self.doc.calc.manual_calc,
                wb_calc_manual: &mut self.wb.calc_manual,
                calc_iterate: &mut self.wb.calc_iterate,
                calc_max_iterations: &mut self.wb.calc_max_iterations,
                calc_max_change: &mut self.wb.calc_max_change,
                my_name: &self.app.my_name,
                wheel_scroll_lines: self.app.wheel_scroll_lines,
                has_wb_path: self.workspace.has_open_workbook && self.wb.path.is_some(),
            };
            backstage_ui::show_options_dialog(ctx, &mut octx)
        };
        if before_autosave != self.app.autosave {
            frame_pipeline::sync_autosave_defaults(&self.workspace, self.net.as_ref(), &self.tasks, self.app.autosave);
        }
        for act in actions {
            match act {
                backstage_ui::OptionsAction::SavePrefs => {
                    self.app.prefs.save();
                    ctx.request_repaint();
                }
                backstage_ui::OptionsAction::SaveErrorCheck => {
                    self.app.ec.save();
                    self.caches.diagnostics.reset_marks();
                    if self.dialogs.formula.error_dlg {
                        self.open_error_check();
                    }
                }
                backstage_ui::OptionsAction::ResetIgnoredErrors => {
                    small_dialogs::review_security::reset_ignored_errors(self);
                }
                backstage_ui::OptionsAction::CalcSettingsChanged => {
                    let after_calc = self.wb.capture_calc_settings();
                    let restore = sheetcore::sync::SheetMetaKind::CalcSettings {
                        before: Box::new(after_calc.clone()),
                        after: Box::new(before_calc.clone()),
                    };
                    let _ = self.wb.apply_remote_peer_eq_meta(0, &restore);
                    self.doc.calc.manual_calc = before_calc.calc_manual;
                    let _ = self.commit_peer_eq_meta(
                        0,
                        "更改计算设置",
                        sheetcore::sync::SheetMetaKind::CalcSettings {
                            before: Box::new(before_calc.clone()),
                            after: Box::new(after_calc),
                        },
                    );
                }
                backstage_ui::OptionsAction::RecalcAll => self.recalc_all_async(),
                backstage_ui::OptionsAction::CheckUpdate => self.check_update(),
                backstage_ui::OptionsAction::RegisterFileAssoc => {
                    self.register_file_association(true);
                }
                backstage_ui::OptionsAction::OpenBackupCenter => {
                    self.open_backup_center(Some(backup_center::types::BackupCenterTab::Settings));
                }
                backstage_ui::OptionsAction::OpenRecovery => {
                    self.open_backup_center(Some(backup_center::types::BackupCenterTab::CrashRecovery));
                }
                backstage_ui::OptionsAction::OpenVersionHistory => {
                    if let Some(path) = self.wb.path.clone() {
                        self.open_version_history_sidebar(ctx, &path);
                    }
                }
                backstage_ui::OptionsAction::OpenProfileDialog => {
                    self.dialogs.collab_chart_app.profile_draft = self.app.my_name.clone();
                    self.dialogs.collab_chart_app.profile_msg.clear();
                    self.dialogs.collab_chart_app.profile_open = true;
                }
            }
        }
    }

    /// 追踪引用单元格：给选区里的公式格画「来源 → 本格」的箭头（含跨工作表虚线箭头与可跳转图标）
    fn trace_precedents(&mut self) {
        recalc_sched::trace_precedents(self);
    }

    /// 追踪从属单元格：找出本表及其他工作表中哪些公式引用了选区，画「本格 → 它们」的箭头（含跨表虚线图标）
    fn trace_dependents(&mut self) {
        recalc_sched::trace_dependents(self);
    }

    /// 取（或新建）一个 dxf 索引；所有表保持同一份 dxfs，保证索引一致
    /// 当前选区所在的表格（用于上下文“表设计”页签）
    fn table_at_sel(&self) -> Option<sheetcore::table::Table> {
        structural_ops::table_at_sel(&self.wb, self.sheet_idx, self.sel)
    }

    /// 表设计页的“填充计算列”：把当前选区所在列已有的计算列公式
    /// 填到该表其余数据行。是明确的生产入口，不是只有测试调用。
    fn fill_table_calculated_column(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        structural_ops::fill_table_calculated_column(self);
    }


    fn chart_at_sel(&self) -> Option<&sheetcore::charts::Chart> {
        let i = self.interaction.selected_chart()?;
        self.wb.sheet(self.sheet_idx).charts.get(i)
    }

    fn picture_at_sel(&self) -> Option<&sheetcore::pic::Picture> {
        let i = self.interaction.selected_picture()?;
        self.wb.sheet(self.sheet_idx).pictures.get(i)
    }

    fn shape_at_sel(&self) -> Option<&sheetcore::textbox::TextBox> {
        let i = self.interaction.selected_shape()?;
        self.wb.sheet(self.sheet_idx).textboxes.get(i)
    }

    /// 读取当前唯一画布对象焦点真源。
    pub(crate) fn canvas_focus(&self) -> &app_state::CanvasFocus {
        self.interaction.canvas_focus()
    }

    /// 唯一画布对象焦点切换入口：自动收口旧对象的原地编辑/待提交撤销/拖拽态/冲突侧边栏，
    /// 并同步失效的上下文功能区页签，确保不留任何残余状态。
    pub(crate) fn set_canvas_focus(&mut self, next: app_state::CanvasFocus) {
        use crate::app_state::{CanvasFocus, CloseReason, RightSidebarSlot};

        let keep_inline = matches!(
            (&self.interaction.tb_inline_edit, &next),
            (Some((edit_idx, _, _)), CanvasFocus::Shape { primary, selected })
                if primary == edit_idx && selected.len() == 1
        );
        if self.interaction.tb_inline_edit.is_some() && !keep_inline {
            self.tb_commit_inline_edit();
        }

        let keep_chart_title = matches!(
            (&self.chart_studio.inline_title_modal, next.chart()),
            (Some(d), Some(next_ci)) if d.index == next_ci
        );
        let keep_chart_popover = matches!(
            (&self.chart_studio.active_popover, next.chart()),
            (Some(pop), Some(next_ci)) if pop.chart_idx == next_ci
        );
        if let Some(prev_ci) = self.interaction.selected_chart()
            && next.chart() != Some(prev_ci)
        {
            self.flush_chart_pending_undo();
            if !keep_chart_title {
                self.chart_studio.inline_title_modal = None;
            }
            if !keep_chart_popover {
                self.chart_studio.active_popover = None;
            }
            if self
                .chart_studio
                .template_save_modal
                .as_ref()
                .is_some_and(|m| next.chart() != Some(m.chart_idx))
            {
                self.chart_studio.template_save_modal = None;
            }
            // 调整层级也会改变下标。图表之间切换时由编辑器按实际对象身份决定是否重载。
            if next.chart().is_none() {
                self.chart_studio.clear_source_editor();
            }
        } else if !keep_chart_popover {
            self.chart_studio.active_popover = None;
        }
        if let Some(prev_ti) = self.interaction.selected_shape()
            && next.shape_primary() != Some(prev_ti)
        {
            self.flush_shape_studio_pending_undo();
        }

        if next.chart().is_none() {
            self.close_non_ai_sidebar(RightSidebarSlot::ChartStudio, CloseReason::Preempted);
        }
        if next.shape_primary().is_none() {
            self.close_non_ai_sidebar(RightSidebarSlot::ShapeStudio, CloseReason::Preempted);
        }
        if !next.is_grid() {
            // 画布对象（图表 / 形状 / 图片）接管焦点时，若透视表字段侧栏处于展开态，以 Preempted 让位，
            // 绝不写入 sidebar_dismissed_id / dismissed_table，确保点回透视表可零滞后恢复展开。
            self.close_non_ai_sidebar(RightSidebarSlot::PivotFields, CloseReason::Preempted);
        }

        let _ = self.interaction.replace_canvas_focus(next);
        self.sync_contextual_ribbon_tab();
    }

    /// 清空画布浮层对象焦点，回到单元格网格。
    pub(crate) fn clear_canvas_focus(&mut self) {
        self.set_canvas_focus(app_state::CanvasFocus::Grid);
    }

    /// 多选形状统一焦点入口：自动排序去重并保证 `primary` 恒在集合内，空集自动回退为 `Grid`。
    pub(crate) fn focus_shape_multi(&mut self, primary: Option<usize>, selected: Vec<usize>) {
        let next = app_state::CanvasFocus::from_shape_selection(primary, selected);
        self.set_canvas_focus(next);
    }

    /// 校验画布焦点索引未因撤销/删除/远端同步越界；越界时收敛回有效集合或 `Grid`。
    pub(crate) fn sanitize_canvas_focus(&mut self) {
        use crate::app_state::CanvasFocus;
        let sh = self.wb.sheet(self.sheet_idx);
        let tb_len = sh.textboxes.len();
        let ch_len = sh.charts.len();
        let pic_len = sh.pictures.len();
        if self
            .interaction
            .tb_inline_edit
            .as_ref()
            .is_some_and(|(i, _, _)| *i >= tb_len)
        {
            self.interaction.tb_inline_edit = None;
        }
        if self
            .dialogs
            .collab_chart_app
            .tb_dlg
            .as_ref()
            .is_some_and(|d| d.index >= tb_len)
        {
            self.dialogs.collab_chart_app.tb_dlg = None;
        }
        if self
            .dialogs
            .collab_chart_app
            .pic_crop_dlg
            .is_some_and(|i| i >= pic_len)
        {
            self.dialogs.collab_chart_app.pic_crop_dlg = None;
        }
        if self
            .interaction
            .pic_ctx_menu
            .is_some_and(|(i, _)| i >= pic_len)
        {
            self.interaction.pic_ctx_menu = None;
        }
        if self.dialogs.data.image_viewer.as_ref().is_some_and(|v| {
            matches!(
                v.target,
                crate::cell_images::viewer::ImageViewerTarget::Floating { sheet, index, .. }
                    if sheet == self.sheet_idx && index >= pic_len
            )
        }) {
            self.dialogs.data.image_viewer = None;
        }
        if self
            .chart_studio
            .inline_title_modal
            .as_ref()
            .is_some_and(|d| d.index >= ch_len)
        {
            self.chart_studio.inline_title_modal = None;
        }
        if self
            .chart_studio
            .template_save_modal
            .as_ref()
            .is_some_and(|m| {
                m.chart_idx >= ch_len
                    || self.wb.sheet(self.sheet_idx).charts[m.chart_idx].uid.raw() != m.chart_uid
            })
        {
            self.chart_studio.template_save_modal = None;
        }
        if self
            .interaction
            .chart_ctx_menu
            .as_ref()
            .is_some_and(|m| {
                m.chart_idx >= ch_len
                    || self.wb.sheet(self.sheet_idx).charts[m.chart_idx].uid.raw() != m.chart_uid
            })
        {
            self.interaction.chart_ctx_menu = None;
        }
        if self
            .chart_studio
            .active_popover
            .as_ref()
            .is_some_and(|pop| {
                pop.chart_idx >= ch_len
                    || sh.charts.get(pop.chart_idx).is_none_or(|c| c.uid.raw() != pop.chart_uid)
            })
        {
            self.chart_studio.active_popover = None;
        }
        let stale = match self.interaction.canvas_focus() {
            CanvasFocus::Grid => None,
            CanvasFocus::Chart(ci) => (*ci >= ch_len).then_some(CanvasFocus::Grid),
            CanvasFocus::Picture(pi) => (*pi >= pic_len).then_some(CanvasFocus::Grid),
            CanvasFocus::Shape { primary, selected } => {
                let valid: Vec<usize> = selected.iter().copied().filter(|&i| i < tb_len).collect();
                if valid.len() != selected.len() || *primary >= tb_len {
                    let next_primary = (*primary < tb_len).then_some(*primary);
                    Some(CanvasFocus::from_shape_selection(next_primary, valid))
                } else {
                    None
                }
            }
            CanvasFocus::Objects {
                charts,
                pictures,
                shapes,
            } => {
                let in_range = |v: &[usize], len: usize| v.iter().copied().filter(|&i| i < len).collect::<Vec<_>>();
                let (c, p, s) = (in_range(charts, ch_len), in_range(pictures, pic_len), in_range(shapes, tb_len));
                (c.len() != charts.len() || p.len() != pictures.len() || s.len() != shapes.len())
                    .then(|| CanvasFocus::from_objects(c, p, s))
            }
        };
        if let Some(next) = stale {
            if next.chart().is_none()
                && self
                    .chart_studio
                    .pending_undo
                    .as_ref()
                    .is_some_and(|(si, ..)| *si == self.sheet_idx)
            {
                self.chart_studio.pending_undo = None;
            }
            if next.shape_primary().is_none()
                && self
                    .dialogs
                    .collab_chart_app
                    .shape_studio_pending_undo
                    .as_ref()
                    .is_some_and(|(si, ..)| *si == self.sheet_idx)
            {
                self.dialogs.collab_chart_app.shape_studio_pending_undo = None;
            }
            self.set_canvas_focus(next);
        }
    }

    /// 切工作表时清理旧表上的画布对象焦点与对象专属侧边栏（后台协作轮询停放标签时保持隔离不动）。
    pub(crate) fn clear_canvas_focus_on_sheet_switch(&mut self) {
        if self.workspace.polling_parked_collab {
            return;
        }
        self.clear_flash_ghost();
        self.editor.flash_pending = None;
        self.editor.flash_job = None;
        self.dismiss_last_paste();
        self.dialogs.collab_chart_app.tb_dlg = None;
        self.dialogs.collab_chart_app.pic_crop_dlg = None;
        self.dialogs.data.image_viewer = None;
        self.interaction.pic_ctx_menu = None;
        self.chart_studio.inline_title_modal = None;
        self.chart_studio.template_save_modal = None;
        self.chart_studio.active_popover = None;
        self.print_studio.clear_sheet_drafts();
        if let Some(ctx) = self.caches.ui_ctx.as_ref() {
            frame_pipeline::close_status_zoom_popover(ctx);
        }
        self.interaction.chart_ctx_menu = None;
        self.clear_canvas_focus();
    }

    /// 当焦点/选区变化使当前停留的上下文页签（100..=105）失效时，立即切回合法页签（消除 1 帧滞后）。
    pub(crate) fn sync_contextual_ribbon_tab(&mut self) {
        if self.tasks.open_rx.is_some() {
            return;
        }
        let ctx_set = match self.chrome.ribbon_tab {
            100 => Some("TabSetTableTools"),
            101 => Some("TabSetChartTools"),
            102 => Some("TabSetSparklineTools"),
            103 => Some("TabSetPivotAnalyze"),
            104 => Some("TabSetPivotDesign"),
            105 => Some("TabSetDrawingTools"),
            _ => None,
        };
        if let Some(set_id) = ctx_set
            && !crate::ribbon::ui::context_tab_visible(self, set_id)
        {
            self.chrome.ribbon_tab = if self.chart_at_sel().is_some() {
                101
            } else if self.shape_at_sel().is_some() {
                105
            } else {
                1
            };
        }
    }

    /// 给选区加一条条件格式规则（支持完整 Undo/Redo 与权限保护）
    fn add_cf(&mut self, kind: sheetcore::cf::CfKind) {
        let ranges = crate::data_dialogs_ui::coalesce_cf_ranges(&self.sel_rects());
        let _ = self.add_cf_with_opts(ranges, kind, false);
    }

    pub(crate) fn add_cf_with_opts(
        &mut self,
        ranges: Vec<(u32, u32, u32, u32)>,
        kind: sheetcore::cf::CfKind,
        stop: bool,
    ) -> bool {
        if ranges.is_empty() {
            return false;
        }
        let ok = self.mutate_cf("添加条件格式", |cf| {
            let next = cf
                .blocks
                .iter()
                .flat_map(|b| b.rules.iter().map(|r| r.priority))
                .max()
                .unwrap_or(0)
                + 1;
            cf.blocks.push(sheetcore::cf::CfBlock {
                ranges,
                rules: vec![sheetcore::cf::CfRule { kind, stop, priority: next }],
                pivot: false,
            });
            true
        });
        if ok && self.net.is_none() {
            self.status = "已添加条件格式".into();
        }
        ok
    }

    pub(crate) fn subtract_cf_selection(
        cf: &mut sheetcore::cf::CfSheet,
        cuts: &[(u32, u32, u32, u32)],
    ) -> bool {
        let mut any = false;
        let mut next_blocks = Vec::with_capacity(cf.blocks.len());
        for mut blk in cf.blocks.drain(..) {
            let before = blk.ranges.clone();
            let mut rem = blk.ranges;
            for &cut in cuts {
                rem = sheetcore::cf::subtract_rect(&rem, cut);
            }
            if rem != before {
                any = true;
                // Expr/CellIs fill forward from the first area. A CFVO threshold is a block constant.
                if let (Some(&(r, c, ..)), Some(&(nr, nc, ..))) = (before.first(), rem.first())
                    && (r, c) != (nr, nc)
                {
                    let (dr, dc) = (i64::from(nr) - i64::from(r), i64::from(nc) - i64::from(c));
                    for rule in &mut blk.rules {
                        use sheetcore::cf::CfKind;
                        if matches!(rule.kind, CfKind::Expr { .. } | CfKind::CellIs { .. }) {
                            rule.kind.rewrite_formulas(|f| sheetcore::refs::translate(f, dr, dc, ""));
                        }
                    }
                }
            }
            blk.ranges = rem;
            if !blk.ranges.is_empty() {
                next_blocks.push(blk);
            }
        }
        cf.blocks = next_blocks;
        any
    }

    /// 精确清除所选矩形（含多选区）内的条件格式：对部分相交的规则自动按上下左右拆保留未选区域！
    /// Returns `true` on success or harmless no-op (no CF rules in selection), `false` on rejection/submit failure.
    pub(crate) fn clear_cf(&mut self) -> bool {
        if !self.finish_edit_for_selection_command() {
            return false;
        }
        let cuts = self.sel_rects();
        let mut ran = false;
        let mut any = false;
        let ok = self.mutate_cf("清除条件格式", |cf| {
            ran = true;
            any = Self::subtract_cf_selection(cf, &cuts);
            any
        });
        if ok {
            if self.net.is_none() {
                self.status = "已清除所选范围的条件格式".into();
            }
            true
        } else if ran && !any {
            self.status = "所选范围没有条件格式".into();
            true
        } else {
            false
        }
    }

    /// 条件格式菜单
    fn toolbar_cf(&mut self, ui: &mut egui::Ui) {
        ui.menu_button("条件格式", |ui| self.toolbar_cf_items(ui));
    }

    fn toolbar_cf_items(&mut self, ui: &mut egui::Ui) {
        small_dialogs::cell_sheet::toolbar_cf_items(self, ui);
    }

    /// 数据验证菜单
    fn toolbar_dv(&mut self, ui: &mut egui::Ui) {
        ui.menu_button("数据验证", |ui| self.toolbar_dv_items(ui));
    }

    fn toolbar_dv_items(&mut self, ui: &mut egui::Ui) {
        small_dialogs::cell_sheet::toolbar_dv_items(self, ui);
    }

    pub(crate) fn open_dv_dialog(&mut self) {
        small_dialogs::cell_sheet::open_dv_dialog(self);
    }

    #[cfg(test)]
    fn resolve_dv_dialog_target_rects(
        &self,
        meta: &DvEditMeta,
        draft_ranges: &[(u32, u32, u32, u32)],
    ) -> Vec<(u32, u32, u32, u32)> {
        small_dialogs::cell_sheet::resolve_dv_dialog_target_rects(
            &self.wb,
            self.sheet_idx,
            self.sel_rects(),
            meta,
            draft_ranges,
        )
    }

    #[cfg(test)]
    fn normalize_dv_list_source(&self, raw: &str) -> String {
        small_dialogs::cell_sheet::normalize_dv_list_source(&self.wb, raw)
    }

    /// 数据验证对话框
    fn dv_dialog(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::dv_dialog(self, ctx);
    }




    /// 就地便签式批注与线程会话编辑器（紧贴目标单元格右上角弹出，可拖拽缩放；
    /// 支持 Esc 取消、Ctrl+Enter 快速保存、Alt+↑/↓ 连续审阅、回复框 Enter 提交、一键删除/复制、完整撤销与协作广播）
    fn note_dialog(&mut self, ctx: &egui::Context) {
        let Some((r, c, mut text)) = self.dialogs.note.note_edit.take() else {
            return;
        };
        // A removed sheet leaves a detached draft. Keep the window available
        // for copying or cancelling without borrowing a replacement sheet.
        let source = self.resolve_note_editor_sheet();
        let target_sheet = self.dialogs.note.note_edit_sheet;
        let (r, c) = source
            .and_then(|si| self.wb.sheet(si).merge_at(r, c))
            .map(|(mr1, mc1, _, _)| (mr1, mc1))
            .unwrap_or((r, c));
        let key = sheetcore::model::CellRef::new(r, c);
        let has_nav = !self.app.update_ui.required()
            && source.is_some_and(|si| self.sheet_has_other_comment(si, r, c));
        self.comments_panel.ensure_phrases_loaded();
        let default_author_for_stamp = self.comment_author_default();
        let target = note_editor_dialog::NoteDialogTarget {
            sheet_idx: target_sheet,
            row: r,
            col: c,
        };
        let actions = {
            let sh = source.map(|si| self.wb.sheet(si));
            let thread_snap = sh.and_then(|s| s.threads.get(&key));
            let fallback_author = {
                let trimmed = self.app.my_name.trim();
                if trimmed.is_empty() { "CELLAN" } else { trimmed }
            };
            let note = sh.and_then(|s| s.notes.get(&key));
            let existing_author = thread_snap.map(|t| t.root_author()).filter(|a| !a.is_empty())
                .or_else(|| note.map(|n| n.author.as_str()).filter(|a| !a.is_empty()))
                .unwrap_or(fallback_author);
            let has_existing = thread_snap.is_some() || note.is_some();
            note_editor_dialog::show_note_dialog(
                ctx,
                &mut note_editor_dialog::NoteDialogUiCtx {
                    target,
                    text: &mut text,
                    thread_snap,
                    existing_author,
                    has_existing,
                    source_missing: source.is_none(),
                    has_nav,
                    default_author_for_stamp: &default_author_for_stamp,
                    note_focus_requested: &mut self.dialogs.note.note_focus_requested,
                    note_edit_anchor: self.dialogs.note.note_edit_anchor,
                    note_editor_ui: &mut self.dialogs.note.note_editor_ui,
                    note_reply_buf: &mut self.dialogs.note.note_reply_buf,
                    comments_panel: &mut self.comments_panel,
                    show_all_comments: &mut self.app.show_all_comments,
                    auto_show_selected_comment: &mut self.app.auto_show_selected_comment,
                },
            )
        };
        if actions.iter().any(|a| matches!(a, note_editor_dialog::NoteDialogAction::DeleteNote))
            && source.is_none_or(|si| self.dialogs.note.note_editor_ui.origin.as_ref().is_some_and(|origin| {
                !origin.still_current(self.wb.sheet(si), key, true)
            }))
        {
            self.dialogs.note.note_edit = Some((r, c, text));
            self.status = note_editor_dialog::draft_conflict();
            return;
        }
        let keep_open = actions
            .iter()
            .any(|a| matches!(a, note_editor_dialog::NoteDialogAction::KeepOpen));
        note_editor_dialog::apply_note_dialog_actions(self, Some(ctx), target, actions);
        if keep_open {
            self.dialogs.note.note_edit = Some((r, c, text));
        }
    }
    /// 画一个单元格：底色、条件格式、文字、边框、批注标记。
    /// 冻结窗格要复用它，所以单独拎出来。
    /// Excel 的文本溢出规则：常规/左对齐向右延伸，右对齐向左延伸，居中两侧；
    /// 遇到第一个非空单元格、别的合并区或隐藏列就停在边界上。
    /// 裁剪区永远从本格左边界开始（左对齐时文字起点始终可见）。
    #[cfg(test)]
    fn spill_clip(&self, r: u32, c: u32, rect: Rect, align: egui::Align2) -> Rect {
        let mut merges = sheetcore::merges::MergeIndex::default();
        merges.refresh_merges(&self.wb.sheet(self.sheet_idx).merges);
        self.spill_clip_indexed(r, c, rect, align, &merges, Rect::EVERYTHING)
    }

    fn spill_clip_indexed(&self, r: u32, c: u32, rect: Rect, align: egui::Align2, merges: &sheetcore::merges::MergeIndex, pane: Rect) -> Rect {
        let sh = self.wb.sheet(self.sheet_idx);
        let scale = self.interaction.paint_scale;
        let (mr1, mc1, mr2, mc2) = merges.at(r, c).unwrap_or((r, c, r, c));
        let zoom_scale = self.doc.view.zoom * scale;
        let blocked_right = |cc: u32| -> bool {
            if sh.hidden_cols.contains(&cc) {
                return true;
            }
            for rr in mr1..=mr2 {
                if let Some((_, a, _, b)) = merges.at(rr, cc) {
                    // 本格右侧的合并区（锚点不在本格）会挡住溢出
                    if !(a == mc1 && b == mc2) {
                        return true;
                    }
                }
                if sh.get(rr, cc).is_some_and(|x| !x.is_blank()) {
                    return true;
                }
            }
            false
        };
        let blocked_left = |cc: u32| -> bool {
            if sh.hidden_cols.contains(&cc) {
                return true;
            }
            for rr in mr1..=mr2 {
                if let Some((_, a, _, b)) = merges.at(rr, cc) {
                    if !(a == mc1 && b == mc2) {
                        return true;
                    }
                }
                if sh.get(rr, cc).is_some_and(|x| !x.is_blank()) {
                    return true;
                }
            }
            false
        };
        let mut left = rect.min.x;
        let mut right = rect.max.x;
        if align != egui::Align2::RIGHT_CENTER {
            let mut cc = mc2 + 1;
            while right < pane.right() && cc < mc2.saturating_add(64) && !blocked_right(cc) {
                right += sh.cols.size(cc) * zoom_scale;
                cc += 1;
            }
        }
        if align == egui::Align2::RIGHT_CENTER || align == egui::Align2::CENTER_CENTER {
            let mut cc = mc1;
            let min_col = mc1.saturating_sub(64);
            while left > pane.left() && cc > min_col && !blocked_left(cc - 1) {
                cc -= 1;
                left -= sh.cols.size(cc) * zoom_scale;
            }
        }
        Rect::from_min_max(
            egui::pos2(left, rect.min.y),
            egui::pos2(right.max(left + rect.width()), rect.max.y),
        )
    }

}

impl note_editor_dialog::NoteDialogHost for SheetApp {
    fn ctx_mut(&mut self) -> note_editor_dialog::NoteDialogMutationCtx<'_> {
        note_editor_dialog::NoteDialogMutationCtx {
            wb: &mut self.wb,
            sheet_idx: self.sheet_idx,
            status: &mut self.status,
            my_name: &self.app.my_name,
            note_edit: &mut self.dialogs.note.note_edit,
            note_focus_requested: &mut self.dialogs.note.note_focus_requested,
            note_reply_buf: &mut self.dialogs.note.note_reply_buf,
            note_edit_anchor: &mut self.dialogs.note.note_edit_anchor,
            note_editor_ui: &mut self.dialogs.note.note_editor_ui,
            pinned_comments: &mut self.doc.comments.pinned_comments,
            comment_card_offsets: &mut self.doc.comments.comment_card_offsets,
        }
    }

    fn write_preflight_on(&mut self, sheet: usize, keys: &[(u32, u32)], what: &str) -> bool {
        SheetApp::write_preflight_on(self, sheet, keys, what)
    }

    fn comment_write_preflight_on(
        &mut self,
        sheet: usize,
        keys: &[(u32, u32)],
        what: &str,
    ) -> bool {
        SheetApp::preflight_comment_write_on(self, sheet, keys, what)
    }

    fn open_comments_sidebar(&mut self) {
        self.open_non_ai_sidebar(app_state::RightSidebarSlot::Comments);
    }

    fn thread_change_allowed(&mut self, needed: bool) -> bool {
        SheetApp::thread_change_allowed(self, needed)
    }

    fn validate_thread_limits(
        &self,
        total_entries: usize,
        texts: &[&str],
        authors: &[&str],
    ) -> Result<(), String> {
        SheetApp::validate_thread_limits(total_entries, texts, authors)
    }

    fn set_comment_resolved(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        resolved: bool,
    ) -> Result<bool, String> {
        SheetApp::set_comment_resolved(self, sheet, r, c, resolved)
    }

    fn broadcast_thread_reply_meta(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        seed_root: Option<sheetcore::notes::ThreadEntry>,
        entry: sheetcore::notes::ThreadEntry,
    ) -> bool {
        SheetApp::broadcast_thread_reply_meta(self, sheet, r, c, seed_root, entry)
    }

    fn submit_dialog_comment(
        &mut self,
        label: &str,
        change: note_editor_dialog::DialogComment,
    ) -> bool {
        self.commit_dialog_comment(label, change)
    }

    fn commit_meta_tx(
        &mut self,
        label: &str,
        focus: (usize, u32, u32),
        edit: sheetcore::undo::MetaEdit,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
        sync_kinds: Vec<(usize, sheetcore::sync::SheetMetaKind)>,
    ) {
        SheetApp::commit_meta_tx(
            self,
            label,
            focus,
            edit,
            recalc,
            invalidate_render_caches,
            sync_kinds,
        );
    }

    fn note_step(&mut self, forward: bool) {
        SheetApp::note_step(self, forward);
    }

    fn open_note_editor_at(&mut self, ctx: Option<&egui::Context>, anchor: Option<egui::Pos2>) {
        SheetApp::open_note_editor_at(self, ctx, anchor);
    }
}

impl SheetApp {
    fn saved_macro_receipt(exit_ok: bool, text: &str) -> bool {
        exit_ok && text.trim() == "CELLAN_MACRO_COPY_SAVED"
    }

    fn macro_timeout_message(macro_trimmed: &str, copy: &std::path::Path) -> String {
        format!(
            "{}宏 {macro_trimmed} 已等待 60 秒，Excel 是否已退出尚未确认。仍在等待，请勿重复运行。隔离副本位于 {}",
            doc_io::export_import::MACRO_STILL_PENDING, copy.display()
        )
    }

    /// 用本机 Excel 跑宏。
    ///
    /// 我们不做 VBA 解释器（那是一个编译器的工程量），但用户的宏本来就在 Excel 里
    /// 能跑：这里把已保存文件复制到隔离临时副本交给本机 Excel 的 COM 接口执行，
    /// 跑完保留副本并提示用户可在新标签页打开结果副本（原文件不改动）。
    fn run_macro_via_excel(&mut self, macro_name: &str) {
        if self.app.macro_run_rx.is_some() {
            self.status = "上一个宏仍在后台执行中，请稍候…".into();
            return;
        }
        if self.wb.dirty {
            self.status = "当前有未保存修改，请先保存后再用 Excel 运行宏，以免在旧磁盘版本上执行".into();
            return;
        }
        let Some(path) = self.wb.path.clone() else {
            self.status = "先保存文件，再运行宏".into();
            return;
        };
        let macro_trimmed = macro_name.trim().to_string();
        if macro_trimmed.is_empty() {
            self.status = "宏名不能为空（形如 Module1.MyMacro）".into();
            return;
        }
        // 契约要求：宏只在隔离副本上跑，绝不改用户当前文件。
        let copy = std::env::temp_dir().join(format!(
            "sc_macro_run_{}_{}{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0),
            path.extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_else(|| ".xlsm".into())
        ));
        let ps = format!(
            "$ErrorActionPreference='Stop'; $xl=New-Object -ComObject Excel.Application; $xl.Visible=$false; $xl.DisplayAlerts=$false; try {{ $wb=$xl.Workbooks.Open('{p}'); $null=$xl.Run('{m}'); $null=$wb.Save(); if (-not $wb.Saved) {{ throw 'Excel did not confirm the save' }}; $null=$wb.Close($false) }} finally {{ $null=$xl.Quit() }}; Write-Output 'CELLAN_MACRO_COPY_SAVED'",
            p = copy.to_string_lossy().replace('\'', "''"),
            m = macro_trimmed.replace('\'', "''")
        );
        let (tx, rx) = std::sync::mpsc::channel();
        self.app.macro_run_rx = Some(rx);
        self.status = format!("正在后台隔离副本中执行宏 {macro_trimmed}（等待超过 60 秒将提示）…");
        bg_gate::spawn_named("cellan-excel-macro", move || {
            if let Err(e) = std::fs::copy(&path, &copy) {
                // 没复制完的副本不能留给用户当结果打开
                let _ = std::fs::remove_file(&copy);
                let _ = tx.send(Err(format!("复制隔离副本失败：{e}")));
                return;
            }
            let result: Result<(String, PathBuf), String> = match hidden_console_cmd("powershell")
                .args(["-NoProfile", "-NonInteractive", "-InputFormat", "None", "-Command", &ps])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
            {
                Ok(mut child) => {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                    // The script owns a separate Excel instance. Keep waiting for
                    // its cleanup and the final receipt, even after the UI timeout.
                    while let Ok(None) = child.try_wait() {
                        if std::time::Instant::now() >= deadline {
                            let _ = tx.send(Err(Self::macro_timeout_message(&macro_trimmed, &copy)));
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    if let Ok(out) = child.wait_with_output() {
                        let text = String::from_utf8_lossy(&out.stdout).to_string();
                        if Self::saved_macro_receipt(out.status.success(), &text) {
                            Ok((
                                format!(
                                    "宏 {macro_trimmed} 已在隔离副本上执行完毕，原文件未改动：{}",
                                    copy.display()
                                ),
                                copy,
                            ))
                        } else {
                            let err = String::from_utf8_lossy(&out.stderr).to_string();
                            let low = err.to_lowercase();
                            let no_excel = low.contains("80040154")
                                || low.contains("class not registered")
                                || err.contains("无法创建")
                                || err.contains("ActiveX");
                            if no_excel {
                                Err("本机未安装 Microsoft Excel，无法直接运行宏（可导出宏代码至安装 Excel 的设备上执行）".into())
                            } else {
                                Err(format!(
                                    "宏执行失败（{}），副本未确认保存 {}，{}",
                                    out.status, copy.display(),
                                    err.lines().next().unwrap_or("未收到保存回执")
                                ))
                            }
                        }
                    } else {
                        Err(format!("未能读取宏执行回执，Excel 退出状态未知，请检查隔离副本 {}", copy.display()))
                    }
                }
                Err(e) => Err(format!("无法启动 PowerShell：{e}")),
            };
            let _ = tx.send(result);
        });
    }

    /// 运行宏的输入框
    fn macro_run_dialog(&mut self, ctx: &egui::Context) {
        if let Some(name) = small_dialogs::what_if_formula::macro_run_dialog_with_dirty(
            ctx,
            &mut self.dialogs.collab_chart_app.macro_run_dlg,
            self.wb.dirty,
        ) {
            self.run_macro_via_excel(&name);
        }
        if let Some(action) = small_dialogs::what_if_formula::macro_result_dialog(
            ctx,
            &mut self.dialogs.collab_chart_app.macro_result_dlg,
        ) {
            match action {
                small_dialogs::what_if_formula::MacroResultAction::OpenInNewTab(path) => {
                    self.open_in_new_tab(path);
                }
                small_dialogs::what_if_formula::MacroResultAction::RevealFile(path) => {
                    ai_agent::reveal_file_in_explorer(&path);
                }
            }
        }
    }


    /// 自检：用本机 Excel 跑一个宏
    fn macro_run_probe(&mut self) {
        headless_probes::macro_run_probe(self);
    }


    /// 把导入的 CSV 挂成 Excel 原生查询表（数据 → 查询和连接 里能看到）
    fn attach_query_tables(&mut self) {
        let Some(path) = self.wb.path.clone() else {
            self.status = "先保存文件，才能挂查询表".into();
            return;
        };
        let mut ok = 0;
        let mut fail = 0;
        for src in self.wb.sources.clone() {
            if let sheetcore::external::Kind::Csv { path: csv, header, delim } = &src.kind {
                let real = sheetcore::external::resolve_path(&self.wb, csv);
                if sheetcore::qtable::attach_csv(
                    &path,
                    &self.wb.sheet(self.sheet_idx).name,
                    src.at,
                    src.rows.max(1),
                    src.cols.max(1),
                    &real,
                    *header,
                    *delim,
                )
                .is_ok()
                {
                    ok += 1;
                } else {
                    fail += 1;
                }
            }
        }
        self.status = if fail == 0 {
            format!("已挂 {ok} 个 Excel 查询表（数据 → 查询和连接）")
        } else {
            format!("挂查询表：成功 {ok}，失败 {fail}")
        };
    }



    pub(crate) fn sort_expand_candidate(
        &self,
        current_rect: (u32, u32, u32, u32),
        seed_cell: (u32, u32),
    ) -> Option<(u32, u32, u32, u32)> {
        structural_ops::sort_expand_candidate(&self.wb, self.sheet_idx, current_rect, seed_cell)
    }

    fn sort_warn_candidates(&self) -> Option<((u32, u32, u32, u32), (u32, u32, u32, u32))> {
        structural_ops::sort_warn_candidates(&self.wb, self.sheet_idx, self.sel, self.sel_rect())
    }

    pub(crate) fn apply_sort_warn(&mut self, dlg: SortWarnDlg) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        structural_ops::apply_sort_warn(self, dlg);
    }

    fn check_sort_outside_pivots(&mut self, sheet: usize, rect: (u32, u32, u32, u32)) -> bool {
        structural_ops::check_sort_outside_pivots(self, sheet, rect)
    }

    /// UI 入口（功能区/右键菜单）：局部列周围有相邻数据时按 WPS 弹出「排序提醒」，否则直接排序。
    pub(crate) fn request_sort(&mut self, col: u32, asc: bool) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        structural_ops::request_sort(self, col, asc);
    }

    /// UI 入口（功能区/右键菜单「自定义排序…」）：局部列周围有相邻数据时先弹 WPS「排序提醒」。
    pub(crate) fn request_multi_sort(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        structural_ops::request_multi_sort(self);
    }

    fn do_sort(&mut self, col: u32, asc: bool) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        structural_ops::do_sort(self, col, asc);
    }

    fn sort_region(&mut self, region: (u32, u32, u32, u32), col: u32, asc: bool) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        structural_ops::sort_region(self, region, col, asc);
    }

    pub(crate) fn sort_region_data_only(&mut self, data_region: (u32, u32, u32, u32), col: u32, asc: bool) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        structural_ops::sort_region_data_only(self, data_region, col, asc);
    }

    fn selected_filter(&self) -> Option<&sheetcore::sort_filter::Filter> {
        structural_ops::selected_filter(&self.wb, self.sheet_idx, self.sel)
    }

    fn table_filter_sync_unavailable(&mut self) -> bool {
        structural_ops::table_filter_sync_unavailable(self)
    }

    fn sheet_filter_sync_unavailable(&mut self) -> bool {
        structural_ops::sheet_filter_sync_unavailable(self)
    }

    fn block_unsynced_filter_edit(&mut self, range: grid::CellRect, label: &str) -> bool {
        structural_ops::block_unsynced_filter_edit(self, range, label)
    }

    fn clear_filter_criteria(&mut self) -> bool {
        if !self.finish_edit_for_selection_command() {
            return false;
        }
        structural_ops::clear_filter_criteria(self)
    }

    fn record_filter_undo_for_range(
        &mut self,
        label: &str,
        before: Option<sheetcore::sort_filter::Filter>,
        before_hidden: sheetcore::layout::HiddenIndices,
        before_filter_dirty: bool,
        explicit_hidden: bool,
        range: grid::CellRect,
    ) -> bool {
        structural_ops::record_filter_undo_for_range(
            self,
            label,
            before,
            before_hidden,
            before_filter_dirty,
            explicit_hidden,
            range,
        )
    }

    /// 统一可撤销工作表筛选事务：支持普通自动筛选与原地高级筛选同步、回滚及 Ctrl+Z 恢复。
    fn record_sheet_filter_undo(
        &mut self,
        label: &str,
        before_filter: Option<sheetcore::sort_filter::Filter>,
        before_hidden: sheetcore::layout::HiddenIndices,
        before_filter_dirty: bool,
        explicit_hidden: bool,
    ) -> bool {
        structural_ops::record_sheet_filter_undo(
            self,
            label,
            before_filter,
            before_hidden,
            before_filter_dirty,
            explicit_hidden,
        )
    }

    /// 格式化当前筛选统计：「已筛选：找到 X / Y 条记录」
    fn filter_match_summary_for_range(&self, range: grid::CellRect) -> Option<String> {
        structural_ops::filter_match_summary_for_range(&self.wb, self.sheet_idx, range)
    }

    /// 关闭筛选：移除筛选器和箭头，只恢复筛选隐藏行，不动手动隐藏行。
    fn disable_filter(&mut self) -> bool {
        if !self.finish_edit_for_selection_command() {
            return false;
        }
        structural_ops::disable_filter(self)
    }

    /// 按当前条件重新计算筛选隐藏行，不动手动隐藏行。
    fn reapply_filter(&mut self) -> bool {
        if !self.finish_edit_for_selection_command() {
            return false;
        }
        structural_ops::reapply_filter(self)
    }

    fn start_filter(&mut self) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        structural_ops::start_filter(self);
    }

    /// 按当前规则重算筛选隐藏的行（使用零分配原生 `Value` 匹配与多核分块求值，消除百万行 `display()` 阻塞；含日期分组或颜色筛选时自动走样式感知路径）
    fn recalc_filter_hidden(&mut self) {
        recalc_sched::recalc_filter_hidden(self);
    }

    pub(crate) fn recalc_filter_hidden_on(&mut self, sheet_idx: usize) {
        recalc_sched::recalc_filter_hidden_on(self, sheet_idx);
    }

    /// 筛选隐藏行集合变化后立即重算 `SUBTOTAL` / `AGGREGATE` 等可见性敏感公式（自动筛选与高级筛选共用）。
    fn recalc_after_filter_visibility_change(&mut self, sheet_idx: usize) {
        recalc_sched::recalc_after_filter_visibility_change(self, sheet_idx);
    }





    /// 打开智能图表创建向导（自动扩选当前数据区并推荐最佳图型，支持未保存空白工作簿）
    fn insert_chart_from_selection(&mut self) {
        self.open_chart_create_wizard(None);
    }

    /// 真的写文件
    fn commit_chart(&mut self, ch: sheetcore::charts::Chart) {
        let Some(path) = self.wb.path.clone() else {
            self.status = "请先保存文件再插入图表".into();
            return;
        };
        if self.tasks.open_rx.is_some() || self.tasks.saving.is_some() {
            self.status = "正在加载或保存文件，请稍后再插入图表".into();
            return;
        }
        // 若存在尚未完成的后台/延迟重算，在写盘前先收口；绝不把过期计算值以高 calcId 写入文件。
        if self.tasks.recalc_pending() || self.doc.calc.bg_recalc_rx.is_some() {
            self.cancel_silent_recalc();
            let total_formulas: usize = self
                .wb
                .sheets
                .iter()
                .map(|s| s.formula_count())
                .sum();
            if !self.doc.calc.manual_calc && !self.wb.calc_manual && total_formulas <= 50_000 {
                if !self.tasks.needs_full
                    && self.doc.calc.deps_built
                    && !self.wb.calc_iterate
                    && self.flush_pending_dep_updates()
                {
                    let seeds: Vec<_> = std::mem::take(&mut self.tasks.dirty_recalc_seeds)
                        .into_iter()
                        .collect();
                    if !seeds.is_empty() {
                        sheetcore::formula::recalc_dirty(&mut self.wb, &self.doc.calc.deps, &seeds);
                    }
                } else {
                    sheetcore::formula::recalc_all(&mut self.wb);
                    self.set_deps(sheetcore::formula::deps::Deps::build(&self.wb).into());
                    self.doc.calc.deps_built = true;
                    self.tasks.needs_full = false;
                    self.tasks.dirty_recalc_seeds.clear();
                }
                self.wb.calc_pending = false;
                self.wb.calc_pending_sheets.clear();
                self.wb.mark_recalc_synced();
                self.doc_gen = self.doc_gen.wrapping_add(1);
            } else {
                // 超大模型或手动计算模式下无法立即算完：标记 calc_pending，使写出的文件带 fullCalcOnLoad="1"
                self.wb.calc_pending = true;
            }
        }
        let name = self.wb.sheet(self.sheet_idx).name.clone();
        // 逐系列引用可能被手改过：先按引用重读缓存，引用不合法就拒绝写出
        let mut ch = ch;
        if let Err(e) = sheetcore::chart_write::refresh_series_from_refs(&self.wb, &name, &mut ch) {
            self.status = format!("图表引用无效：{e}");
            return;
        }
        // Commit the chart and pending cell edits in one verified package replacement.
        let mut snapshot = self.wb.clone();
        let sheet = snapshot.sheet_mut(self.sheet_idx);
        let inserted = ch.part.is_empty();
        let description = format!("{}（{} 个系列）", ch.kind.label(), ch.series.len());
        if inserted {
            sheet.charts.push(ch);
        } else if let Some(existing) = sheet.charts.iter_mut().find(|old| old.part == ch.part) {
            ch.content_dirty = true;
            *existing = ch;
        } else {
            self.status = "图表不存在，请重新选择图表".into();
            return;
        }
        sheet.charts_dirty = true;
        match sheetcore::xlsx::save_atomic_with_receipt(&path, &snapshot) {
            Ok(receipt) => {
                receipt.adopt_document(&mut snapshot, &path, true);
                self.wb = snapshot;
                self.status = format!("已{}{description}", if inserted { "插入" } else { "更新" });
            }
            Err(e) => self.status = format!("写图表失败：{e}"),
        }
    }

    fn reload_charts(&mut self) {
        if let Some(path) = self.wb.path.clone() {
            if let Ok(all) = sheetcore::charts::load_charts_all_in(
                &path,
                &self.wb.sheets,
                Some(&self.wb.styles),
                self.wb.date_system,
            ) {
                for (idx, sh) in self.wb.sheets.iter_mut().enumerate() {
                    sh.charts = all.get(&(idx as u32)).cloned().unwrap_or_default();
                }
            }
        }
    }


    /// 把比较工作簿临时换进状态里画一帧，再换回来（主/副窗格各自持久化 cf_stats、cf_cache 与 Rules，不再每帧清空）
    fn draw_compare_pane(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        small_dialogs::workspace_info::draw_compare_pane(self, ui, ctx);
    }

    /// 导入、合并、对比时读到带密码的文件，问用户要密码。
    fn file_password_ui(&mut self, ctx: &egui::Context) {
        use file_password::Reader;
        let passwords = &self.dialogs.security.file_passwords;
        passwords.prune(
            self.doc_uid,
            |reader| match reader {
                Reader::Import => self.tasks.import_wb_rx.is_some(),
                Reader::Compare => self.doc.compare.loading.is_some(),
                Reader::Consolidate => {
                    self.doc.calc.bg_consolidate_rx.is_some()
                        || self.dialogs.data.cs_dlg.as_ref().is_some_and(|d| d.ext_load.is_some())
                }
                Reader::DataTool => self
                    .dialogs
                    .data
                    .wps_data_dialog
                    .as_ref()
                    .is_some_and(|d| d.has_uncancelled_external_reader()),
            },
            |uid| doc_io::tabs::find_tab_by_uid(self, uid).is_some(),
        );
        passwords.show(ctx, self.doc_uid);
    }

    /// 独立窗口里的比较视图
    fn show_compare_window(&mut self, ctx: &egui::Context) {
        small_dialogs::workspace_info::show_compare_window(self, ctx);
    }

    /// 选一个文件放到右半边
    fn open_compare(&mut self) {
        small_dialogs::workspace_info::open_compare(
            &mut self.doc.compare,
            &mut self.status,
            self.dialogs.security.file_passwords.asker(
                self.doc_uid,
                file_password::Reader::Compare,
                self.caches.ui_ctx.clone(),
            ),
            self.caches.ui_ctx.clone(),
        );
    }

    fn set_page<F: Fn(&mut sheetcore::page::PageSetup)>(&mut self, f: F) {
        if !self.finish_edit_for_selection_command() {
            return;
        }
        let si = self.sheet_idx;
        let Some(before) = self.wb.capture_page_setup(si) else {
            return;
        };
        let mut after = before.clone();
        f(&mut after);
        let _ = self.commit_peer_eq_meta(
            si,
            "页面设置",
            sheetcore::sync::SheetMetaKind::PageSetup {
                before: Box::new(before),
                after: Box::new(after),
            },
        );
    }



    /// 插入/删除行列：结构 + 撤销 + 协作广播
    fn structural(&mut self, op: sheetcore::structural::Structural) {
        structural_ops::structural(self, op);
    }

    fn apply_local_structural(&mut self, idx: usize, op: sheetcore::structural::Structural) {
        structural_ops::apply_local_structural(self, idx, op);
    }

    /// 删除工作表行区间 `[r1..=r2]`：当存在自动筛选隐藏行（`!sh.hidden_rows.is_empty()`）且与选区相交时，
    /// 仅删除可见行闭区间并保留中间被筛选隐藏的行，在单人模式下合并为单条 Undo 记录。
    pub(crate) fn delete_rows_range(&mut self, r1: u32, r2: u32) {
        structural_ops::delete_rows_range(self, r1, r2);
    }

    /// 整行/整列拖拽移动（统一走结构快照、全簿重算与渲染/验证缓存失效）。
    pub(crate) fn move_axis_headers(
        &mut self,
        is_rows: bool,
        from: u32,
        n: u32,
        drop: u32,
    ) -> bool {
        structural_ops::move_axis_headers(self, is_rows, from, n, drop)
    }

    /// 读宏代码，开窗口
    fn open_macro_view(&mut self) {
        small_dialogs::what_if_formula::open_macro_view(
            self.wb.path.as_deref(),
            &mut self.dialogs.collab_chart_app.macro_win,
            &mut self.status,
        );
    }

    /// 统一编辑与防篡改记录窗口：单页展示待保存修改与已签名不可篡改提交，支持动态用户下拉筛选、跳转单元格、撤回与导出
    fn revision_panel(&mut self, ctx: &egui::Context) {
        small_dialogs::review_security::revision_panel(self, ctx);
    }

    /// 撤回一条本地修订：先确认这些格子还是它改成的样子，再按 before 写回
    fn revert_revision(&mut self, idx: usize) {
        small_dialogs::review_security::revert_revision(self, idx);
    }

    /// UI-11.4：把向导拼好的公式插到当前编辑光标处（没有编辑会话就从当前格新起）。
    fn insert_formula_at_caret(&mut self, formula: &str) -> bool {
        if self.editing.is_none() {
            // 不在编辑态时向导是「替换当前格」，不能把已有单元格文本当成前缀。
            self.begin_edit(Some(String::new()));
        }
        let Some(ed) = self.editing.as_mut() else {
            return false;
        };
        let chars: Vec<char> = ed.buf.chars().collect();
        let caret = ed.caret.min(chars.len());
        // 光标左边正在输入的标识符整段替换（和点选引用同一手感）
        let mut s = caret;
        while s > 0 && (chars[s - 1].is_ascii_alphanumeric() || matches!(chars[s - 1], '_' | '.')) {
            s -= 1;
        }
        let mut out: String = chars[..s].iter().collect();
        // 已经在一段公式里：只插函数本身，不再叠一个等号
        let mut text = formula.to_string();
        if ed.buf.trim_start().starts_with('=') && text.starts_with('=') && (s > 0 || !ed.buf.is_empty()) {
            text.remove(0);
        }
        out.push_str(&text);
        out.extend(chars[caret..].iter());
        let mut caret_new = s + text.chars().count();
        if formula.ends_with("()") {
            // 没填参数：光标停在括号里，等用户去点区域
            caret_new -= 1;
        }
        ed.buf = out;
        ed.caret = caret_new;
        ed.caret_override = Some(caret_new);
        ed.focus_requested = true;
        true
    }

    /// UI-11.4：将当前编辑缓冲中的字符区间 `[start, end)` 原地替换为向导生成的公式（避免重复拼接）。
    /// 当 `span.0 > 0` 时表示替换复合公式中的嵌套函数调用，自动去掉多余的前导 `=`。
    fn replace_formula_span(&mut self, span: (usize, usize), formula: &str) -> bool {
        if self.editing.is_none() {
            return self.insert_formula_at_caret(formula);
        }
        let Some(ed) = self.editing.as_mut() else {
            return false;
        };
        let chars: Vec<char> = ed.buf.chars().collect();
        let s = span.0.min(chars.len());
        let e = span.1.max(s).min(chars.len());
        let mut text = formula.to_string();
        if s > 0 && text.starts_with('=') {
            text.remove(0);
        }
        let mut out: String = chars[..s].iter().collect();
        out.push_str(&text);
        out.extend(chars[e..].iter());
        let mut caret_new = s + text.chars().count();
        if text.ends_with("()") {
            caret_new -= 1;
        }
        ed.buf = out;
        ed.caret = caret_new;
        ed.caret_override = Some(caret_new);
        ed.focus_requested = true;
        self.editor.pick_span = None;
        true
    }

    /// 收集可用于自动匹配外部链接源文件的候选路径（同窗口已打开标签页 + 最近打开记录）
    fn xlink_file_targets(workbook: Option<&std::path::Path>, source: &std::path::Path) -> Option<(String, String)> { doc_io::xlinks::xlink_file_targets(workbook, source) }
    pub(crate) fn xlink_hint_paths(&self) -> Vec<PathBuf> { doc_io::xlinks::xlink_hint_paths(self) }
    fn paths_match_for_xlink(a: &std::path::Path, b: &std::path::Path) -> bool { doc_io::xlinks::paths_match_for_xlink(a, b) }
    fn normalize_path_lexical(path: &std::path::Path) -> PathBuf { doc_io::xlinks::normalize_path_lexical(path) }
    fn find_open_tab_for_link(&self, link: &sheetcore::xlinks::ExternalBook) -> Option<usize> { doc_io::xlinks::find_open_tab_for_link(self, link) }
    fn sync_xlinks_from_open_tabs_inline_with_filters(&mut self, filters: &[sheetcore::xlinks::BookFilter]) -> Vec<String> { doc_io::xlinks::sync_xlinks_from_open_tabs_inline_with_filters(self, filters) }
    pub(crate) fn sync_xlinks_from_open_tabs_inline(&mut self) -> Vec<String> { doc_io::xlinks::sync_xlinks_from_open_tabs_inline(self) }
    pub(crate) fn sync_xlinks_from_open_tabs(&mut self, ctx: Option<&egui::Context>) -> Vec<String> { doc_io::xlinks::sync_xlinks_from_open_tabs(self, ctx) }
    fn apply_open_tab_xlink_changes(&mut self, changed_names: Vec<String>, ctx: Option<&egui::Context>) -> Vec<String> { doc_io::xlinks::apply_open_tab_xlink_changes(self, changed_names, ctx) }
    pub(crate) fn register_external_books_for_formula(&mut self, formula: &str) -> usize { doc_io::xlinks::register_external_books_for_formula(self, formula) }
    fn xlink_hint_paths_cached_only(&self) -> (Vec<PathBuf>, bool) { doc_io::xlinks::xlink_hint_paths_cached_only(self) }
    fn spawn_xlink_bg_watch(&mut self, filters: &[sheetcore::xlinks::BookFilter], wake: Option<egui::Context>) { doc_io::xlinks::spawn_xlink_bg_watch(self, filters, wake); }
    pub(crate) fn sync_external_links_after_formula_write(&mut self) { doc_io::xlinks::sync_external_links_after_formula_write(self); }
    fn maybe_show_untrusted_xlink_banner_with_hint(&mut self, worker_hint: u8) { doc_io::xlinks::maybe_show_untrusted_xlink_banner_with_hint(self, worker_hint); }
    fn trust_and_refresh_xlinks(&mut self, ctx: &egui::Context) { doc_io::xlinks::trust_and_refresh_xlinks(self, ctx); }
    pub(crate) fn poll_auto_xlinks(&mut self, ctx: &egui::Context) { doc_io::xlinks::poll_auto_xlinks(self, ctx); }

    fn format_dialog(&mut self, ctx: &egui::Context) {
        self.draw_format_dialog_wps(ctx);
    }

    fn rename_dialog(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::rename_dialog(self, ctx);
    }

    /// 查找/替换窗口薄适配器（UI 渲染委派至 `find_replace::show_find_dialog`，返回动作后派发）
    fn find_dialog(&mut self, ctx: &egui::Context) {
        if self.dialogs.cell_sheet.goto_dlg.is_some() {
            self.draw_goto_dlg(ctx);
            return;
        }
        if !self.find.open {
            return;
        }
        // The review owns keyboard input. Do not step through results behind it.
        if let Some(scan) = self.find_jobs.find_scan.as_mut()
            && let Some((total, impact)) = scan.formula_review()
        {
            match find_replace::formula_review_dialog(ctx, &self.wb, total, impact) {
                Some(true) => {
                    scan.confirm_formula_review();
                    ctx.request_repaint();
                }
                Some(false) => self.cancel_find_scan(),
                None => {}
            }
            return;
        }
        self.sync_find_scope_with_grid_selection();
        if let Some(hits) = self.current_find_hits().filter(|h| !h.is_empty())
            && let Some(up) =
                find_replace::consume_find_result_step_key(ctx, self.editing.is_some(), &self.find)
        {
            self.step_find_result_list(&hits, up);
        }
        let now = ctx.input(|i| i.time);
        let has_hits_now = self.current_find_hits().is_some();
        let is_indexing_now = self.is_find_indexing();
        if find_replace::should_refresh_inline_hits(
            ctx,
            &mut self.find,
            &self.find_jobs,
            now,
            has_hits_now,
            is_indexing_now,
        ) {
            self.refresh_inline_find_hits();
        }
        let current_hits = if self.find.has_query() {
            self.current_find_hits()
        } else {
            None
        };
        let is_indexing = self.is_find_indexing();
        let indexing_summary = self.indexing_find_summary();
        let sel_rect = self.sel_rect();
        let actions = {
            let mut ui_ctx = find_replace::FindUiCtx {
                is_editing: self.editing.is_some(),
                wb: &self.wb,
                sheet_idx: self.sheet_idx,
                sel: self.sel,
                sel_rect,
                extra_sel: &self.doc.view.extra_sel,
                find: &mut self.find,
                find_jobs: &mut self.find_jobs,
                current_hits,
                is_indexing,
                indexing_summary,
            };
            find_replace::show_find_dialog(ctx, &mut ui_ctx)
        };
        self.dispatch_find_ui_actions(ctx, actions);
    }

    /// “查找全部”独立结果列表薄适配器
    fn find_all_window(&mut self, ctx: &egui::Context) {
        if !self.find.find_all_open || self.find.open {
            return;
        }
        let sel_rect = self.sel_rect();
        let actions = {
            let mut ui_ctx = find_replace::FindAllWindowCtx {
                wb: &self.wb,
                sheet_idx: self.sheet_idx,
                sel: self.sel,
                sel_rect,
                extra_sel: &self.doc.view.extra_sel,
                find: &mut self.find,
            };
            find_replace::show_find_all_window(ctx, &mut ui_ctx)
        };
        self.dispatch_find_ui_actions(ctx, actions);
    }

    fn dispatch_find_ui_actions(
        &mut self,
        ctx: &egui::Context,
        actions: Vec<find_replace::FindUiAction>,
    ) {
        for action in actions {
            match action {
                find_replace::FindUiAction::OpenGoto => self.open_goto_dlg(0),
                find_replace::FindUiAction::FindNext { backwards } => self.find_next(backwards),
                find_replace::FindUiAction::ReplaceCurrent => {
                    self.replace_current();
                    self.find.results_dirty = self.find.has_query();
                }
                find_replace::FindUiAction::ReplaceAll => self.replace_all(),
                find_replace::FindUiAction::CountSummary => self.find_summary(false),
                find_replace::FindUiAction::FindAllList => self.start_scan(0),
                find_replace::FindUiAction::SelectAllHits => {
                    let _ = self.select_all_find_hits();
                }
                find_replace::FindUiAction::CancelScan => self.cancel_find_scan(),
                find_replace::FindUiAction::PickHit { hit, index, total } => {
                    self.jump_to_find_hit(hit, Some((index, total)));
                }
                find_replace::FindUiAction::RefreshInlineHits => {
                    self.refresh_inline_find_hits();
                    ctx.request_repaint();
                }
            }
        }
    }

    fn macro_window(&mut self, ctx: &egui::Context) {
        small_dialogs::what_if_formula::macro_window(
            ctx,
            &mut self.dialogs.collab_chart_app.macro_win,
            &mut self.status,
        );
    }



    /// 把 vbaProject.bin 导出来
    fn export_macro_part(&mut self) {
        let Some(src) = self.wb.path.clone() else {
            self.status = "先保存文件".into();
            return;
        };
        let Some(bytes) = sheetcore::vba::read_vba(&src) else {
            self.status = "这个文件里没有 VBA 宏".into();
            return;
        };
        let Some(out) = crate::native_dialog::FileDialog::new()
            .set_file_name("vbaProject.bin")
            .add_filter("VBA 工程", &["bin"])
            .save_file()
        else {
            return;
        };
        let Some(target) = self.selected_export_target(&out) else { return };
        match target.write_export(|stage| Ok(std::fs::write(stage, &bytes)?)) {
            Ok(()) => {
                self.status = format!("已导出 {} 字节到 {}", bytes.len(), out.display());
            }
            Err(e) => self.status = format!("导出失败：{e}"),
        }
    }

    fn outline_groups(&mut self) -> std::sync::Arc<OutlineGroups> {
        structural_ops::outline_groups(self)
    }

    /// 选区是不是「整列」（点列标选出来的：从第 1 行贯穿到末行且非全表）
    fn selection_is_columns(&self) -> bool {
        structural_ops::selection_is_columns(self)
    }

    /// 自动分级显示：扫描当前区域内的 SUBTOTAL/SUM 汇总行与汇总列，自动建立行/列分级大纲。
    fn auto_outline(&mut self) {
        structural_ops::auto_outline(self);
    }

    /// 清除工作表全部分级显示（支持 Ctrl+Z 撤销）
    fn clear_outline(&mut self) {
        structural_ops::clear_outline(self);
    }

    /// 组合：整列选区组合列，其余组合行
    fn group_selection(&mut self) {
        structural_ops::group_selection(self);
    }

    fn ungroup_selection(&mut self) {
        structural_ops::ungroup_selection(self);
    }

    fn group_cols(&mut self) {
        structural_ops::group_cols(self);
    }

    fn ungroup_cols(&mut self) {
        structural_ops::ungroup_cols(self);
    }

    /// 组合：把选区整体升一级（Excel 的「组合」）
    fn group_rows(&mut self) {
        structural_ops::group_rows(self);
    }

    /// 取消组合：选区降一级，级别归零就从表里删掉
    fn ungroup_rows(&mut self) {
        structural_ops::ungroup_rows(self);
    }

    /// 隐藏/显示明细：选区落在哪个分级区域里，就收起/展开那个区域的明细行
    fn toggle_detail(&mut self, hide: bool) {
        structural_ops::toggle_detail(self, hide);
    }

    /// 按工作表状态与版本缓存就地高级筛选判定，避免右键菜单/UI 悬停每帧重算全表 `filtered_rows()`。
    pub(crate) fn has_in_place_advanced_filter_cached(&self) -> bool {
        use std::hash::{Hash, Hasher};
        let sh = self.wb.sheet(self.sheet_idx);
        if sh.ordinary_filter().is_some() || sh.hidden_rows.is_empty() {
            return false;
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        sh.identity.hash(&mut h);
        self.doc_uid.hash(&mut h);
        self.workspace.wb_epoch.hash(&mut h);
        self.doc_gen.hash(&mut h);
        sh.hidden_rows.revision().hash(&mut h);
        sh.in_place_advanced_filter.hash(&mut h);
        sh.cell_revision().hash(&mut h);
        sh.display_style_revision().hash(&mut h);
        sh.tables.len().hash(&mut h);
        sh.filter.is_some().hash(&mut h);
        sh.filter_dirty.hash(&mut h);
        (self.wb.date_system as u8).hash(&mut h);
        let key = h.finish();
        if let Some((prev, val)) = self.caches.cf_inputs.extra_selection_preds.borrow().has_adv_filter
            && prev == key
        {
            return val;
        }
        let val = self.wb.has_in_place_advanced_filter(self.sheet_idx);
        self.caches.cf_inputs.extra_selection_preds.borrow_mut().has_adv_filter = Some((key, val));
        val
    }

    /// 动态计算单元格右键菜单各行灰态（委托至 `ctx_menu_ops::build_cell_ctx_menu_rows`）
    pub(crate) fn cell_ctx_menu_rows(&self) -> Vec<CtxRow> {
        let current = self.selected_filter();
        let has_adv_filter = current.is_none() && self.has_in_place_advanced_filter_cached();
        let blocked = self.is_edit_blocked();
        let doc_blocked = self.doc.calc.deps_pending
            || self.net.as_ref().is_some_and(net::Net::pending_structure);
        let can_filter = !doc_blocked && self.prot_can(sheetcore::protection::ProtOp::AutoFilter);
        let can_sort = !doc_blocked && self.prot_can(sheetcore::protection::ProtOp::Sort);
        let is_native_pivot = self.pivot_at_sel().is_some();
        let input = ctx_menu_ops::CellCtxMenuInput {
            has_filter: current.is_some() || has_adv_filter,
            filter_has_criteria: current.is_some_and(|f| f.has_any_active()) || has_adv_filter,
            blocked,
            can_filter,
            can_sort,
            paste_ok: self.has_pasteable_clip() && !blocked,
            merge_ok: self.can_merge_selection() && !blocked,
            unmerge_ok: self.selection_has_merge() && !blocked,
            del_note_ok: self.selection_has_comment() && !blocked,
            del_dv_ok: self.selection_has_dv() && !blocked,
            open_link_ok: self
                .hyperlink_at_cell(self.merge_anchor_at(self.sel.0, self.sel.1))
                .is_some(),
            del_link_ok: self.selection_has_hyperlink() && !blocked,
            del_obj_ok: self.selection_has_pictures_or_textboxes() && !blocked,
            is_native_pivot,
            is_ext_pivot: !is_native_pivot && self.external_pivot_at(self.sel).is_some(),
            pivot_sidebar_open: self.is_external_pivot_sidebar_open(),
            audit_active: self.doc.audit.audit_state.tracking_active(&self.wb),
            has_formula: crate::ai_quick_actions::can_explain_formula(&self.wb, self.sheet_idx, self.sel),
            formula_is_error: crate::ai_quick_actions::active_cell_is_formula_error(&self.wb, self.sheet_idx, self.sel),
            cell_image_kind: self.cell_image_ctx_kind_at_sel(),
            can_edit_objects: !doc_blocked && self.prot_can(sheetcore::protection::ProtOp::EditObjects),
            in_collab: self.net.is_some(),
            can_float_cells: self.can_float_cell_images(),
            room_lost: self.doc.collab.room_lost,
        };
        let native_rows = is_native_pivot.then(|| self.pivot_ctx_menu_rows());
        ctx_menu_ops::build_cell_ctx_menu_rows(&input, native_rows)
    }

    /// 动态计算行号/列标右键菜单各行灰态（默认以活动格所在行/列作为右击目标）。
    pub(crate) fn head_ctx_menu_rows(&self, is_col: bool) -> Vec<CtxRow> {
        let clicked_idx = if is_col { self.sel.1 } else { self.sel.0 };
        self.head_ctx_menu_rows_at(is_col, clicked_idx)
    }

    /// 动态计算行号/列标右键菜单各行灰态（显式传入右击的行号/列号，委托至 `ctx_menu_ops::build_head_ctx_menu_rows`）。
    pub(crate) fn head_ctx_menu_rows_at(&self, is_col: bool, clicked_idx: u32) -> Vec<CtxRow> {
        let blocked = self.is_edit_blocked();
        let doc_blocked = self.doc.calc.deps_pending
            || self.net.as_ref().is_some_and(net::Net::pending_structure);
        let can_filter = !doc_blocked && self.prot_can(sheetcore::protection::ProtOp::AutoFilter);
        let can_sort = !doc_blocked && self.prot_can(sheetcore::protection::ProtOp::Sort);
        let rects = self.sel_rects();
        let sh = self.wb.sheet(self.sheet_idx);
        let (can_hide, can_unhide) =
            ctx_menu_ops::compute_head_hide_caps_multi(sh, &rects, is_col, blocked);
        let (has_selected_outline, has_any_outline) =
            ctx_menu_ops::head_selection_outline_caps(sh, &rects, is_col);
        let intervals = ctx_menu_ops::selected_axis_intervals(&rects, is_col);
        let axis_limit = if is_col {
            sheetcore::sync::MAX_COLS
        } else {
            sheetcore::sync::MAX_ROWS
        };
        let can_insert_after = intervals
            .last()
            .is_some_and(|&(_, hi)| hi.saturating_add(1) < axis_limit);
        let active_filter = self.selected_filter().or_else(|| sh.ordinary_filter());
        let input = ctx_menu_ops::HeadCtxMenuInput {
            is_col,
            clicked_idx,
            blocked,
            can_filter,
            can_sort,
            paste_ok: self.has_pasteable_clip() && !blocked,
            del_note_ok: self.selection_has_comment() && !blocked,
            del_dv_ok: self.selection_has_dv() && !blocked,
            del_link_ok: self.selection_has_hyperlink() && !blocked,
            del_obj_ok: self.selection_has_pictures_or_textboxes() && !blocked,
            can_hide,
            can_unhide,
            clip_insert: self.head_clip_insert_kind(is_col),
            current_freeze: sh.freeze,
            has_filter: active_filter.is_some(),
            filter_has_criteria: active_filter.is_some_and(|f| f.has_any_active()),
            has_selected_outline,
            has_any_outline,
            can_insert_after,
            summary: self.head_selection_stats_snapshot(is_col),
        };
        ctx_menu_ops::build_head_ctx_menu_rows(&input)
    }

    /// 动态计算工作表标签右键菜单各行灰态（委托至 `ctx_menu_ops::build_tab_ctx_menu_rows_with_group`）
    pub(crate) fn tab_ctx_menu_rows(&self, _idx: usize) -> Vec<CtxRow> {
        let vis_ok = structural_ops::sheet_visibility_unavailable_reason(
            &self.wb,
            self.doc.collab.room_lost,
            self.net.as_ref().is_none_or(|n| n.supports_sheet_tab_tx()),
            self.tasks.open_rx.is_some(),
        )
        .is_none();
        ctx_menu_ops::build_tab_ctx_menu_rows_with_group(
            &self.wb,
            self.sheet_structure_unavailable_reason().is_none(),
            vis_ok,
            self.interaction.selected_sheets.len() > 1,
        )
    }

    /// 执行右键菜单动作（委托至 `ctx_menu_ops::run_ctx_menu_action`）
    fn ctx_menu_run(&mut self, act: CtxAct, idx: usize, ctx: &egui::Context) {
        let before = self.doc_gen;
        ctx_menu_ops::run_ctx_menu_action(self, act, idx, ctx);
        // Structural inserts do not retain their originating side/spacing.
        // Keep the actual menu command only for a successful transaction.
        if self.doc_gen != before
            && matches!(
                act,
                CtxAct::InsertRows
                    | CtxAct::InsertRowsCount(_)
                    | CtxAct::InsertRowsBelow
                    | CtxAct::InsertRowsBelowCount(_)
                    | CtxAct::InsertInterleavedRows
                    | CtxAct::InsertCols
                    | CtxAct::InsertColsCount(_)
                    | CtxAct::InsertColsRight
                    | CtxAct::InsertColsRightCount(_)
                    | CtxAct::InsertInterleavedCols
            )
        {
            self.set_repeat_action(RepeatAction::InsertAxis(act));
        }
    }
    /// 窗口标题：文件名 + 未保存 + 谁在编辑
    fn update_window_title(&mut self, ctx: &egui::Context) { doc_io::tabs::update_window_title(self, ctx); }
    fn sync_instance_state(&mut self, ctx: &egui::Context) { doc_io::tabs::sync_instance_state(self, ctx); }
    fn poll_open_requests(&mut self, ctx: &egui::Context) { doc_io::tabs::poll_open_requests(self, ctx); }
    fn register_file_association(&mut self, make_default: bool) { doc_io::tabs::register_file_association(self, make_default); }



    /// 自检：多标签
    fn tabs_probe(&mut self) {
        headless_probes::tabs_probe(self);
    }

/// 路径太长时中间省略，卡片上不至于溢出
fn elide(s: &str, max_chars: usize) -> String {
    let n = s.chars().count();
    if n <= max_chars {
        return s.to_string();
    }
    let head: String = s.chars().take(max_chars / 2).collect();
    let tail: String = s.chars().skip(n - max_chars / 2).collect();
    format!("{head}…{tail}")
}

    /// 载入并缓存最近文件列表及文件元信息；打开/保存文件时失效重刷，网络共享盘跳过阻塞 stat。
    fn ensure_recent_cache(&mut self) -> &[HomeRecentEntry] {
        doc_io::tabs::populate_recent_cache_if_needed(self);
        self.app.recent_cache.as_deref().unwrap_or(&[])
    }
    fn create_from_template(&mut self, k: usize) { doc_io::tabs::create_from_template(self, k); }

    /// 首页显示最近与固定文件，以及可恢复的草稿和仍在打开的协作工作簿。
    fn home_page(&mut self, ui: &mut egui::Ui) {
        use doc_io::tabs::recent_rename;
        use frame_pipeline::push_floating_toast;
        use i18n::pick;
        use ui_kit::ToastLevel;
        let renaming = recent_rename::is_open(ui.ctx());
        self.app.my_templates.ensure_listed(ui.ctx());
        let _ = self.ensure_recent_cache();
        let actions = {
            // 与标题栏共用协作判定。未连接的共享盘文件没有会话，不能只凭路径推断。
            let mut sessions = Vec::new();
            if self.workspace.has_open_workbook {
                for (index, tab) in self.workspace.tabs.iter().enumerate() {
                    let (net, collab) = match tab {
                        TabSlot::Active => (self.net.as_ref(), &self.doc.collab),
                        TabSlot::Parked(d) => (d.core.net.as_ref(), &d.state.collab),
                    };
                    let badge = collab_session::tab_collab_badge(
                        net, collab.room_lost, collab.peers_list.len(),
                    );
                    if badge.is_active() && let Some(uid) = self.tab_uid(index) {
                        sessions.push(home_page::HomeSession { uid, title: self.tab_title(index), badge });
                    }
                }
            }
            let recent_entries = self.app.recent_cache.as_deref().unwrap_or(&[]);
            let active_doc_name = self
                .workspace
                .has_open_workbook
                .then(|| self.tab_title(self.workspace.active_tab));
            let mut hctx = home_page::HomePageCtx {
                has_open_workbook: self.workspace.has_open_workbook,
                active_doc_name: active_doc_name.as_deref(),
                modal_blocking_escape: renaming || self.chrome.dialog_modal
                    || self.app.my_templates.dialog_open()
                    || ui_kit::is_dialog_blocking(ui.ctx())
                    || self.app.backup_center.open
                    || self.dialogs.collab_chart_app.options_dlg_open
                    || self.dialogs.collab_chart_app.about_open
                    || self.dialogs.collab_chart_app.help_open
                    || self.dialogs.collab_chart_app.profile_open,
                crash_draft_count: self.app.recovery_orphans.len(),
                sessions: &sessions,
                home_query: &mut self.app.home_query,
                recent_entries,
                home_thumbs: &mut self.app.home_thumbs,
                thumb_worker: self.app.recent_metadata.thumbnail_worker_mut(),
                my_templates: self.app.my_templates.items(),
                templates_busy: self.app.my_templates.busy(),
            };
            home_page::show_home_page(ui, &mut hctx)
        };
        let ctx = ui.ctx();
        if renaming {
            if let Some((old, new)) = recent_rename::show(self, ctx) {
                self.app.backup_center.on_doc_renamed(Some(ctx), old, new);
            }
            return;
        }
        if self.app.my_templates.dialog_open() {
            return;
        }
        for act in actions {
            match act {
                home_page::HomePageAction::OpenAbout => {
                    self.dialogs.collab_chart_app.about_open = true;
                }
                home_page::HomePageAction::OpenOptions => {
                    self.dialogs.collab_chart_app.options_dlg_tab = 0;
                    self.dialogs.collab_chart_app.options_dlg_open = true;
                }
                home_page::HomePageAction::OpenBackupCenter => {
                    self.open_backup_center(None);
                }
                home_page::HomePageAction::ReviewDrafts => {
                    self.open_backup_center(Some(backup_center::types::BackupCenterTab::CrashRecovery));
                }
                home_page::HomePageAction::SearchBackups(path) => {
                    self.open_backup_center(Some(backup_center::types::BackupCenterTab::AllBackups));
                    self.app.backup_center.search_recent_file(&path);
                }
                home_page::HomePageAction::RecentShell(path, command) => command.launch(ctx, path),
                home_page::HomePageAction::RenameRecent(path) => recent_rename::start(self, ctx, path),
                home_page::HomePageAction::CopyRecentText(text) => {
                    if !text.is_empty() {
                        selection_stats::copy_status_bar_text(ctx, &mut self.clipboard, &text);
                        push_floating_toast(ctx, pick("已复制到剪贴板", "Copied to clipboard"), ToastLevel::Success, 1.5);
                    }
                }
                home_page::HomePageAction::CopyRecentFile(path) => {
                    if office_clipboard::copy_file_reference(&path) {
                        self.clipboard.replace_with_plain_text();
                        push_floating_toast(ctx, pick("已复制文件，可在文件夹中粘贴", "File copied. Paste in a folder."), ToastLevel::Success, 2.0);
                    } else {
                        push_floating_toast(ctx, pick("无法将文件复制到剪贴板", "Could not copy file to clipboard"), ToastLevel::Warn, 2.0);
                    }
                }
                home_page::HomePageAction::RelinkRecent(path) => {
                    match doc_io::open::relink_recent(&path) {
                        Ok(false) => continue,
                        Ok(true) => push_floating_toast(ctx, pick("已更新文件位置", "File location updated"), ToastLevel::Success, 1.8),
                        Err(e) => {
                            let message = match e.kind() {
                                std::io::ErrorKind::AlreadyExists => pick("所选文件已在最近列表中", "This file is already in the list"),
                                std::io::ErrorKind::InvalidInput => pick("请选择支持的电子表格文件", "Choose a supported spreadsheet"),
                                _ => pick("无法更新最近记录，请刷新后重试", "Could not update this entry. Refresh and try again."),
                            };
                            push_floating_toast(ctx, message, ToastLevel::Warn, 2.5);
                        }
                    }
                    self.app.recent_cache = None;
                    self.app.tree.set_recent(recent::load());
                }
                home_page::HomePageAction::ConvertXls(p) => self.app.my_templates.convert_recent(ctx, p),
                home_page::HomePageAction::TogglePin(p) => {
                    if let Some(row) = self.app.recent_cache.as_deref().unwrap_or_default()
                        .iter().find(|row| row.path == p)
                    {
                        recent::set_existing_pin(&p, !row.pinned);
                    }
                    self.app.recent_cache = None;
                    self.app.tree.set_recent(recent::load());
                }
                home_page::HomePageAction::RemoveRecent(p) => {
                    recent::forget(&p);
                    self.app.recent_cache = None;
                    self.app.tree.set_recent(recent::load());
                }
                home_page::HomePageAction::PruneMissingRecent => {
                    self.start_prune_missing_recent(ui.ctx());
                }
                home_page::HomePageAction::OpenAiFromHome => {
                    if !self.workspace.has_open_workbook {
                        self.new_document();
                    } else {
                        self.workspace.show_start = false;
                    }
                    if self.toggle_ai_assistant(Some(true)) {
                        ui_kit::workspace_panels::reveal(ui.ctx(), self.doc_uid, true);
                    }
                }
                home_page::HomePageAction::OpenMembersFromHome => {
                    self.dialogs.collab_chart_app.members_open = true;
                }
                home_page::HomePageAction::ReturnToWorkbook => {
                    self.workspace.show_start = false;
                }
                home_page::HomePageAction::ResumeSession(uid) => {
                    if let Some(index) = self.find_tab_by_uid(uid) {
                        self.switch_tab(index);
                        if self.doc_uid == uid {
                            self.workspace.show_start = false;
                        }
                    }
                }
                home_page::HomePageAction::OpenRecent(path) => {
                    if self.workspace.has_open_workbook {
                        self.open_any(path);
                    } else {
                        self.workspace.tabs = vec![TabSlot::Active];
                        self.workspace.active_tab = 0;
                        self.open_path(path);
                    }
                }
                home_page::HomePageAction::Preset(command) => self.app.my_templates.ask_preset(ctx, command),
                home_page::HomePageAction::CreateFromTemplate(k) => {
                    self.create_from_template(k);
                }
                home_page::HomePageAction::MyTemplate(event) => match event {
                    my_templates::Event::Use(file) => self.app.my_templates.create(ctx, &file),
                    my_templates::Event::Convert(file) => self.app.my_templates.convert_template(ctx, &file),
                    my_templates::Event::Rename(file) => self.app.my_templates.ask_rename(&file),
                    my_templates::Event::Delete(file) => self.app.my_templates.ask_delete(&file),
                },
                home_page::HomePageAction::AddTemplateFiles => {
                    let picked = crate::native_dialog::FileDialog::new()
                        .add_filter(pick("Excel 或 WPS 表格", "Excel or WPS workbooks"), my_templates::store::EXTENSIONS)
                        .pick_files();
                    self.app.my_templates.add_files(ctx, picked.unwrap_or_default());
                }
                home_page::HomePageAction::OpenDialog => {
                    self.open_dialog();
                }
            }
        }
    }

    /// 「我的模板」的弹窗与后台结果。新建的副本等当前编辑和弹窗结束后再打开。
    fn show_my_templates(&mut self, ctx: &egui::Context) {
        if let Some(request) = self.app.my_templates.show_dialog(ctx, self.doc_uid)
            && self.finish_pending_edit()
        {
            let book = self.wb.clone();
            self.app.my_templates.save(ctx, book, request);
        }
        let can_open = !doc_io::DocIoHost::is_modal_blocking_open(self)
            && !self.app.my_templates.dialog_open()
            && (self.editing.is_none() || self.workspace.show_start);
        let opened = self.app.my_templates.poll(ctx, can_open);
        if self.app.my_templates.take_new_recent() {
            self.app.recent_cache = None;
            self.app.tree.set_recent(recent::load());
        }
        if self.app.my_templates.take_failure() {
            doc_io::save::keep_window_open_after_failure(self);
        }
        if let Some(opened) = opened {
            let status = if i18n::is_en() {
                format!("Created from template \"{}\"", opened.name)
            } else {
                format!("已从模板「{}」新建", opened.name)
            };
            doc_io::tabs::open_detached_workbook_in_new_tab(self, *opened.book, status, None);
        }
    }

    /// 检查更新（手动点击入口）：零弹窗选目录，后台异步探测发版源，发现签名新版则打开一键更新面板
    fn check_update(&mut self) { doc_io::tabs::check_update(self); }
    fn spawn_update_check(&mut self, manual: bool, wake: Option<egui::Context>) { doc_io::tabs::spawn_update_check(self, manual, wake); }
    fn start_update_install(&mut self, ctx: &egui::Context) { doc_io::tabs::start_update_install(self, ctx); }
    fn safe_to_restart_after_update(&self) -> bool { doc_io::tabs::safe_to_restart_after_update(self) }
    fn can_manual_restart_after_update(&self) -> bool { doc_io::tabs::can_manual_restart_after_update(self) }
    fn restore_restart_session(&mut self) -> bool { doc_io::tabs::restore_restart_session(self) }
    fn save_restart_session(&self) -> bool { doc_io::tabs::save_restart_session(self) }
    /// 当前占据单一非 AI 侧边栏槽位的面板标识。
    pub(crate) fn active_non_ai_sidebar(&self) -> Option<app_state::RightSidebarSlot> {
        self.app.non_ai_sidebar()
    }

    /// 判断指定非 AI 侧边栏是否处于当前单一槽位中。
    pub(crate) fn is_non_ai_sidebar_open(&self, slot: app_state::RightSidebarSlot) -> bool {
        self.app.is_non_ai_sidebar_open(slot)
    }

    /// 唯一打开非 AI 侧边栏入口：自动以 `CloseReason::Preempted` 顶掉原有占槽侧边栏，
    /// 绝不将被动让位的透视表写入 `sidebar_dismissed_id` / `dismissed_table`。
    pub(crate) fn open_non_ai_sidebar(&mut self, slot: app_state::RightSidebarSlot) {
        use crate::app_state::{CloseReason, RightSidebarSlot};
        if let Some(prev) = self.app.non_ai_sidebar()
            && prev != slot
        {
            self.close_non_ai_sidebar(prev, CloseReason::Preempted);
        }
        match slot {
            RightSidebarSlot::Comments => {
                self.comments_panel.confirm_batch_delete.clear();
                self.comments_panel.confirm_delete_one = None;
                self.comments_panel.ensure_phrases_loaded();
            }
            RightSidebarSlot::PivotFields => {
                if let Some(pid) = self
                    .pivot_ui
                    .active_pivot_id
                    .or_else(|| self.active_pivot().map(|p| p.id))
                    && self.pivot_ui.sidebar_dismissed_id == Some(pid)
                {
                    self.pivot_ui.sidebar_dismissed_id = None;
                }
                if let Some(ext) = self.external_pivot_at(self.sel) {
                    let key = (self.doc_uid, ext.part.clone());
                    self.pivot_ui.clear_desktop_dismissed_if(&key);
                }
            }
            RightSidebarSlot::Files
            | RightSidebarSlot::ChartStudio
            | RightSidebarSlot::ShapeStudio
            | RightSidebarSlot::VersionHistory
            | RightSidebarSlot::Recovery => {}
        }
        self.app.set_non_ai_sidebar_raw(Some(slot));
    }

    /// 唯一关闭非 AI 侧边栏入口，显式区分 `CloseReason::UserDismiss` 与 `CloseReason::Preempted`：
    /// - `UserDismiss`（用户手动点 `×` 或切换关闭）：记录透视表单次抑制，离开透视表或切文档后清除；
    /// - `Preempted`（被其他侧边栏、画布对象、离开目标区域或切文档顶掉）：绝不写入抑制标记。
    pub(crate) fn close_non_ai_sidebar(
        &mut self,
        slot: app_state::RightSidebarSlot,
        reason: app_state::CloseReason,
    ) {
        use crate::app_state::{CloseReason, RightSidebarSlot};
        if self.app.non_ai_sidebar() != Some(slot) {
            return;
        }
        self.app.set_non_ai_sidebar_raw(None);
        match slot {
            RightSidebarSlot::Files
            | RightSidebarSlot::VersionHistory
            | RightSidebarSlot::Recovery => {}
            RightSidebarSlot::Comments => {
                self.comments_panel.confirm_batch_delete.clear();
                self.comments_panel.confirm_delete_one = None;
            }
            RightSidebarSlot::ChartStudio => {
                self.flush_chart_pending_undo();
            }
            RightSidebarSlot::ShapeStudio => {
                self.flush_shape_studio_pending_undo();
            }
            RightSidebarSlot::PivotFields => {
                self.pivot_ui.sidebar_pinned = false;
                if reason == CloseReason::UserDismiss {
                    if let Some(pid) = self
                        .pivot_ui
                        .active_pivot_id
                        .or_else(|| self.active_pivot().map(|p| p.id))
                    {
                        self.pivot_ui.sidebar_dismissed_id = Some(pid);
                    } else {
                        let fallback = self
                            .external_pivot_at(self.sel)
                            .map(|ext| (self.doc_uid, ext.part.clone()));
                        self.pivot_ui.dismiss_desktop_table(fallback);
                    }
                }
            }
        }
    }

    /// 校验单一非 AI 侧边栏槽位的目标有效性（清理因撤销/删对象失效的侧边栏），
    /// 并返回当前是否处于「AI 助手 + 1 个非 AI 侧边栏」双开状态。
    pub(crate) fn enforce_sidebar_slots(&mut self) -> bool {
        use crate::app_state::{CloseReason, RightSidebarSlot};
        if self.workspace.show_start || self.app.backstage {
            return false;
        }
        self.sanitize_canvas_focus();
        if let Some(slot) = self.app.non_ai_sidebar() {
            let target_valid = match slot {
                RightSidebarSlot::ChartStudio => self.chart_at_sel().is_some(),
                RightSidebarSlot::ShapeStudio => self.shape_at_sel().is_some(),
                RightSidebarSlot::PivotFields => {
                    let has_native = self.active_pivot_index().is_some();
                    let has_ext = !has_native && self.external_pivot_at(self.sel).is_some();
                    has_native || has_ext
                }
                RightSidebarSlot::Files
                | RightSidebarSlot::Comments
                | RightSidebarSlot::VersionHistory
                | RightSidebarSlot::Recovery => true,
            };
            if !target_valid {
                self.close_non_ai_sidebar(slot, CloseReason::Preempted);
            }
        }
        self.ai.open && self.app.non_ai_sidebar().is_some()
    }

    fn restart_for_update_now(&mut self, ctx: &egui::Context) { doc_io::tabs::restart_for_update_now(self, ctx); }
    fn trigger_restart_into_updated_exe(&mut self, ctx: &egui::Context) { doc_io::tabs::trigger_restart_into_updated_exe(self, ctx); }
    fn update_probe(&mut self, ctx: &egui::Context) { doc_io::tabs::update_probe(self, ctx); }
    fn update_dialog(&mut self, ctx: &egui::Context) { doc_io::dialogs::update_dialog(self, ctx); }


    /// 用全新空白文档状态替换活动工作簿，保留跨标签全局通知（`target_doc_uid == None`）。
    pub(crate) fn install_blank_doc_state(&mut self, wb: Workbook) { doc_io::tabs::install_blank_doc_state(self, wb); }

    /// 切换文档或重置工作簿时统一清理全部单文档瞬态 UI、对象选区、重复动作、对话框与查找任务。
    /// `preserve_edit == true` 用于跨工作簿公式点选 / 函数向导区域拾取，必须保留 `editing`、`edit_*` 与 `fn_wizard`/`wiz_pick*`。
    pub(crate) fn clear_transient_state_on_doc_switch(&mut self, preserve_edit: bool) {
        // 先丢弃旧文档未落盘的滑块预览撤销草稿，再关闭文档绑定侧边栏：
        // `close_tab` / `new_from_template` / `open_transferred_workbook_in_new_tab` 等路径会先用新工作簿替换 `self.wb`
        // 再调用本方法；若先调用 `close_non_ai_sidebar` 触发 flush，会把旧文档快照误写入新工作簿撤销栈并置脏 `wb.dirty`。
        self.chart_studio.pending_undo = None;
        self.restore_pick_before_doc_switch();
        self.chart_studio.wizard = None;
        self.chart_studio.inline_title_modal = None;
        self.chart_studio.template_save_modal = None;
        self.chart_studio.active_popover = None;
        self.interaction.chart_ctx_menu = None;
        self.chart_studio.last_selected_chart_rect = None;
        self.chart_studio.last_side_bar_rect = None;
        self.chart_studio.clear_source_editor();
        self.dialogs.collab_chart_app.shape_studio_pending_undo = None;
        if let Some(slot) = self.app.non_ai_sidebar()
            && slot.is_doc_bound()
        {
            self.close_non_ai_sidebar(slot, app_state::CloseReason::Preempted);
        }
        self.pivot_ui.clear_transient_on_doc_switch();
        self.print_studio.on_doc_switch_reset();
        if let Some(ctx) = self.caches.ui_ctx.as_ref() {
            frame_pipeline::close_status_zoom_popover(ctx);
        }
        self.cancel_layout_drags();
        self.drop_merge_confirmation();
        self.interaction.on_doc_switch_reset();
        self.editor.on_doc_switch_reset(preserve_edit);
        self.clipboard.on_doc_switch_reset();
        // Drain at most one bounded frame (<= 8,192 ops) when switching away from a live session
        // so normal edits flush cleanly while huge 100k+ batches never stall `switch_tab` (any
        // remaining ops stay on the parked `DocSession` for subsequent frames' bounded drain).
        // Still discard stale unsendable outbox entries when no live session owns the tab.
        if self.net.is_none() || self.doc.collab.room_lost {
            self.doc.collab.outbox.clear();
        } else if !self.doc.collab.outbox.is_empty() {
            let _ = self.drain_collab_outbox_frame();
        }
        self.find_jobs.on_doc_switch_reset();
        self.find.clear_session_transient();
        self.chrome.on_doc_switch_reset();
        self.dialogs.close_doc_bound_on_switch(preserve_edit);
        self.on_doc_switch_clear_ai();
    }

    /// 切换文档或重置工作簿时统一失效所有派生渲染、布局、条件格式与校验缓存。
    pub(crate) fn invalidate_caches_on_doc_switch(&mut self) {
        self.caches.invalidate_on_doc_switch();
    }

    /// 把当前文档从 self 上"取下来"，打包为统一 `DocSession`。
    fn park_current(&mut self) -> Box<DocSession> { doc_io::tabs::park_current(self) }
    fn park_current_inner(&mut self, preserve_edit: bool) -> Box<DocSession> { doc_io::tabs::park_current_inner(self, preserve_edit) }
    fn activate_parked(&mut self, doc: Box<DocSession>) { doc_io::tabs::activate_parked(self, doc); }
    fn activate_parked_inner(&mut self, doc: Box<DocSession>, preserve_edit: bool) { doc_io::tabs::activate_parked_inner(self, doc, preserve_edit); }
    pub(crate) fn swap_active_tab_preserving_edit(&mut self, idx: usize) -> bool { doc_io::tabs::swap_active_tab_preserving_edit(self, idx) }
    pub(crate) fn switch_tab_for_ref(&mut self, idx: usize) { doc_io::tabs::switch_tab_for_ref(self, idx); }

    /// 切到某个标签
    /// 切标签/开新标签前把还在跑的「重算全部」取消：结果属于旧文档，
    /// 不能等它回来再靠 epoch 撞运气（epoch 是每个文档各自计数，可能撞上）。
    fn cancel_bg_recalc_on_switch(&mut self) {
        if self.tasks.cancel_manual_recalc() {
            self.status = "切换文档，已取消未完成的重算".into();
        }
        crate::recalc_sched::cancel_document_recalc(&mut self.doc.calc);
        self.doc.calc.clear_transient_interactive_jobs();
        self.doc.calc.bg_recalc_concurrent_edits.clear();
        self.doc.calc.bg_recalc_first_dirty = None;
        if !self.doc.calc.pending_dep_updates.is_empty() && !self.flush_pending_dep_updates() {
            self.doc.calc.pending_dep_updates.clear();
            self.doc.calc.deps_built = false;
            self.tasks.needs_full = true;
        }
        if self.tasks.open_rx.is_some()
            && (!self.doc.calc.open_edited_keys.is_empty() || self.doc.calc.open_edited_keys_overflow)
        {
            self.tasks.open_tracked_revs.clear();
            self.tasks.open_baseline_fp = None;
        }
        self.doc.calc.open_edited_keys.clear();
        self.doc.calc.open_edited_keys_overflow = false;
    }

    fn switch_tab(&mut self, idx: usize) { doc_io::tabs::switch_tab(self, idx); }
    fn tab_title(&self, idx: usize) -> String { doc_io::tabs::tab_title(self, idx) }
    pub(crate) fn tab_uid(&self, idx: usize) -> Option<u64> { doc_io::tabs::tab_uid(self, idx) }
    pub(crate) fn can_rename_doc_tab(&self, uid: u64) -> Result<(), String> {
        doc_io::tabs::can_rename_tab(self, uid)
    }
    pub(crate) fn initial_tab_rename_draft(&self, uid: u64) -> Option<String> {
        doc_io::tabs::initial_tab_rename_draft(self, uid)
    }
    pub(crate) fn rename_doc_tab_by_uid(
        &mut self,
        uid: u64,
        raw_input: &str,
    ) -> Result<doc_io::tabs::TabRenameOutcome, String> {
        doc_io::tabs::rename_tab_by_uid(self, uid, raw_input)
    }
    pub(crate) fn move_tab(&mut self, from: usize, to: usize) -> bool { doc_io::tabs::move_tab(self, from, to) }
    pub(crate) fn is_doc_tab_pinned(&self, uid: u64) -> bool { doc_io::tabs::is_tab_pinned(self, uid) }
    pub(crate) fn toggle_pin_doc_tab(&mut self, uid: u64) -> bool { doc_io::tabs::toggle_pin_tab(self, uid) }
    pub(crate) fn doc_tab_file_path(&self, uid: u64) -> Option<PathBuf> { doc_io::tabs::tab_file_path(self, uid) }
    pub(crate) fn doc_tab_display_name(&self, uid: u64) -> Option<String> { doc_io::tabs::tab_display_name(self, uid) }
    pub(crate) fn open_new_tab_right_of(&mut self, anchor_uid: u64) { doc_io::tabs::open_new_tab_right_of(self, anchor_uid); }
    pub(crate) fn request_close_tabs_batch(&mut self, kind: doc_io::tabs::BatchCloseKind) {
        if !self.defer_close_for_cell_input(|app, uid| {
            doc_io::tabs::collect_batch_close_targets(app, kind).contains(&uid)
        }) {
            doc_io::tabs::request_close_tabs_batch(self, kind);
        }
    }
    pub(crate) fn reopen_last_closed_tab(&mut self) -> bool { doc_io::tabs::reopen_last_closed_tab(self) }
    pub(crate) fn reload_doc_tab_from_disk(&mut self, uid: u64) -> bool { doc_io::tabs::reload_tab_from_disk(self, uid) }
    pub(crate) fn save_all_open_tabs(&mut self) { doc_io::save::save_all_open_tabs(self); }
    pub(crate) fn build_doc_tab_menu_snapshot(
        &self,
        target: doc_tab_menu::DocTabMenuTarget,
    ) -> doc_tab_menu::DocTabMenuSnapshot {
        doc_io::tabs::build_doc_tab_menu_snapshot(self, target)
    }
    fn open_in_new_tab(&mut self, path: PathBuf) { doc_io::tabs::open_in_new_tab(self, path); }
    fn find_tab_by_uid(&self, uid: u64) -> Option<usize> { doc_io::tabs::find_tab_by_uid(self, uid) }
    pub(crate) fn request_close_tab(&mut self, idx: usize) {
        if !self.defer_close_for_cell_input(|app, uid| app.tab_uid(idx) == Some(uid)) {
            doc_io::tabs::request_close_tab(self, idx);
        }
    }
    #[cfg(test)]
    fn close_tab(&mut self, idx: usize) { doc_io::tabs::close_tab(self, idx); }
    pub(crate) fn force_close_tab(&mut self, idx: usize) { doc_io::tabs::force_close_tab(self, idx); }

    /// 合并确认与格式对话框里的待执行合并都不能跨文档/表/操作残留。
    fn drop_merge_confirmation(&mut self) {
        self.editor.merge_pending = None;
        self.dialogs.format.fmt_merge_pending = None;
    }

}

fn rand_site() -> u32 {
    if let Ok(r) = getrandom::u32() {
        return (r % 900_000_000) + 1;
    }
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(1);
    (nanos % 900_000_000) + 1
}

/// 修订记录和最近文件共用的相对时间，按当前界面语言显示。
pub(crate) fn rel_time(ts: u64) -> String {
    let now = sheetcore::revision::now_ms();
    let d = now.saturating_sub(ts) / 1000;
    let (value, zh, en) = match d {
        0..=59 => return i18n::pick("刚刚", "Just now").to_owned(),
        60..=3599 => (d / 60, "分钟", "minute"),
        3600..=86399 => (d / 3600, "小时", "hour"),
        _ => (d / 86400, "天", "day"),
    };
    if i18n::is_en() {
        let plural = if value == 1 { "" } else { "s" };
        format!("{value} {en}{plural} ago")
    } else {
        format!("{value} {zh}前")
    }
}

/// 账户名只能是单行、有限长度；UI/协作/占用卡共用同一份清洗逻辑。
fn clean_user_name(raw: &str) -> String {
    let mut out: String = raw.chars().filter(|c| !c.is_control()).collect();
    out = out.trim().chars().take(32).collect();
    out
}

/// 首次启动的默认名：用户名 + 计算机名。
///
/// 只显示 Windows 用户名时，克隆镜像/共用 Administrator 的机器会全部显示成
/// 同一个名字；带机器名后，即使账号相同也能在协作列表里区分。用户可在右上角
/// 账户窗口改成自己的真实姓名，改动只保存在本机。
fn default_name() -> String {
    if let Some(v) = debug_flags::var("SC_USER_NAME") {
        let v = clean_user_name(&v);
        if !v.is_empty() {
            return v;
        }
    }
    let user = clean_user_name(&std::env::var("USERNAME").unwrap_or_else(|_| "用户".into()));
    let user = if user.is_empty() { "用户".to_string() } else { user };
    let host = clean_user_name(
        &std::env::var("COMPUTERNAME").unwrap_or_else(|_| String::new()),
    );
    if host.is_empty() {
        user
    } else {
        format!("{user}@{host}")
    }
}

/// 从已读取的 `UiPrefs.user_name` 计算显示名，避免启动时重复读取 `prefs.json`。
fn load_display_name_from(saved_user_name: &str) -> String {
    if let Some(v) = debug_flags::var("SC_USER_NAME") {
        let v = clean_user_name(&v);
        if !v.is_empty() {
            return v;
        }
    }
    let saved = clean_user_name(saved_user_name);
    if saved.is_empty() {
        default_name()
    } else {
        saved
    }
}

/// 已保存的显示名优先；没有保存过才用系统默认名。
#[allow(dead_code)]
fn load_display_name() -> String {
    load_display_name_from(&ui_prefs::UiPrefs::load().user_name)
}

pub(crate) struct HostHeartbeatStatus {
    pub(crate) conflict_winner: Option<session_lock::LockInfo>,
    pub(crate) fw_blocked_update: Option<Option<String>>,
    /// WPS/Excel 正在编辑原文件时为 `Some(Some(占用者))`，恢复占用后为 `Some(None)`；无变化为 `None`。
    pub(crate) office_editor_update: Option<Option<String>>,
    /// 共享盘 `.lock` 状态卡持续写入失败时为 `Some(Some(错误))`，恢复成功后为 `Some(None)`；无变化为 `None`。
    pub(crate) lock_publish_error_update: Option<Option<String>>,
    /// 共享盘租约持续续期失败超过 `STALE_SECS` 或遭遇不可达但新鲜的外主接管时自我隔离降级的原因。
    pub(crate) lease_lost: Option<String>,
}

struct HostHeartbeatShared {
    stopped: bool,
    wake_now: bool,
    user_name: String,
    wake_ctx: Option<egui::Context>,
    conflict_winner: Option<session_lock::LockInfo>,
    fw_blocked_update: Option<Option<String>>,
    office_editor_update: Option<Option<String>>,
    lock_publish_error_update: Option<Option<String>>,
    lease_lost: Option<String>,
    lease: host_lease::LeaseClock,
    /// Real time of the last renewal. Unlike `lease`, it keeps counting while the machine sleeps.
    renewed_at: std::time::Instant,
    /// Whether another machine could have written the file while this one was away.
    on_network_share: bool,
}

impl HostHeartbeatShared {
    fn finish_renewal(&mut self, now: std::time::Instant, awake: std::time::Duration) -> bool {
        if self.on_network_share && host_lease::may_have_successor(now.saturating_duration_since(self.renewed_at)) {
            return false;
        }
        self.renewed_at = now;
        self.lease.renewed(awake);
        true
    }

    fn stop_if_stuck(&mut self, now: std::time::Duration) {
        if !self.stopped && self.lease_lost.is_none() && self.conflict_winner.is_none()
            && self.lease.stuck(now)
        {
            self.stopped = true;
            self.lease_lost = Some("共享盘长时间没有响应，已自动退出主持以防止双主冲突".into());
        }
    }
}

/// 把写入占用的检查结果转成「谁正在用 WPS/Excel 编辑」，有变化时通知界面。
/// 替换原文件期间的暂停不算变化；占用者没写名字（WPS）时为空串。
fn report_office_editor(
    shared: &std::sync::Arc<(std::sync::Mutex<HostHeartbeatShared>, std::sync::Condvar)>,
    last: &mut Option<String>,
    state: sheetcore::write_guard::GuardState,
) {
    use sheetcore::write_guard::GuardState;
    let editor = match state {
        GuardState::Paused => return,
        GuardState::Blocked { office: Some(name) } => Some(name),
        GuardState::Held | GuardState::Blocked { office: None } | GuardState::Unavailable => None,
    };
    if editor == *last {
        return;
    }
    last.clone_from(&editor);
    let wake = {
        let mut g = shared.0.lock().unwrap_or_else(|e| e.into_inner());
        if g.stopped {
            return;
        }
        g.office_editor_update = Some(editor);
        g.wake_ctx.clone()
    };
    if let Some(ctx) = wake {
        ctx.request_repaint();
    }
}

/// 独立宿主后台心跳线程：与活动标签页渲染解耦，即使切到其他标签页（`TabSlot::Parked`）、
/// 窗口最小化或弹出系统阻塞对话框，仍每 5 秒续期 `.lock`/`.elect` 并执行双宿主脑裂裁决；
/// `stop()` 会先同步唤醒并回收后台线程，杜绝退出/关闭/降级后“复活”已删除的 `.lock`；
/// 共享盘断线时线程可能卡在系统文件调用里，此时最多等 [`HostHeartbeat::STOP_WAIT`] 就放手，
/// 线程恢复后会自行撤掉本会话刚写下的卡片再退出。
pub(crate) struct HostHeartbeat {
    pub(crate) path: PathBuf,
    pub(crate) session_id: String,
    shared: std::sync::Arc<(std::sync::Mutex<HostHeartbeatShared>, std::sync::Condvar)>,
    #[allow(dead_code)]
    beat_count: std::sync::Arc<std::sync::atomic::AtomicU64>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// 线程退出时断开，用来限时等待回收。
    exited: std::sync::mpsc::Receiver<()>,
    stop_deadline: Option<std::time::Instant>,
}

impl HostHeartbeat {
    pub(crate) const DEFAULT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
    /// `stop()` 在界面线程上最多等待的时间。
    pub(crate) const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        path: PathBuf,
        port: u16,
        user_name: String,
        session_id: String,
        started_ms: u64,
        lock_secret: String,
        peer_counter: Option<std::sync::Arc<dyn Fn() -> u32 + Send + Sync>>,
        net_alive: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        wake_ctx: Option<egui::Context>,
        initial_write_immediately: bool,
    ) -> Self {
        Self::start_with_interval(
            path,
            port,
            user_name,
            session_id,
            started_ms,
            lock_secret,
            peer_counter,
            net_alive,
            wake_ctx,
            initial_write_immediately,
            Self::DEFAULT_INTERVAL,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_with_interval(
        path: PathBuf,
        port: u16,
        user_name: String,
        session_id: String,
        started_ms: u64,
        lock_secret: String,
        peer_counter: Option<std::sync::Arc<dyn Fn() -> u32 + Send + Sync>>,
        net_alive: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        wake_ctx: Option<egui::Context>,
        initial_write_immediately: bool,
        interval: std::time::Duration,
    ) -> Self {
        // Tests shorten the interval; real sessions always use STALE_SECS.
        let lease_timeout = (interval * 8)
            .min(std::time::Duration::from_secs(session_lock::STALE_SECS));
        let shared = std::sync::Arc::new((
            std::sync::Mutex::new(HostHeartbeatShared {
                stopped: false,
                wake_now: false,
                user_name,
                wake_ctx,
                conflict_winner: None,
                fw_blocked_update: None,
                office_editor_update: None,
                lock_publish_error_update: None,
                lease_lost: None,
                lease: host_lease::LeaseClock::start_with_file_access(lease_timeout, host_lease::awake_now()),
                renewed_at: std::time::Instant::now(),
                on_network_share: session_lock::is_remote_network_share(&path),
            }),
            std::sync::Condvar::new(),
        ));
        let beat_count = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let worker_shared = shared.clone();
        let worker_beats = beat_count.clone();
        let worker_path = path.clone();
        let worker_session = session_id.clone();
        let is_stopped = |sh: &std::sync::Arc<(std::sync::Mutex<HostHeartbeatShared>, std::sync::Condvar)>,
                          alive: &Option<std::sync::Arc<std::sync::atomic::AtomicBool>>| {
            sh.0.lock().unwrap_or_else(|e| e.into_inner()).stopped
                || alive
                    .as_ref()
                    .is_some_and(|a| !a.load(std::sync::atomic::Ordering::Acquire))
        };
        let (exit_tx, exited) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            // 最先声明、最后析构：写入占用等都释放完才算退出。
            let _exit_signal = exit_tx;
            let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
            let mut do_beat_now = initial_write_immediately;
            let mut last_blocked: Option<String> = None;
            let mut first_publish_err: Option<std::time::Instant> = None;
            let mut reported_publish_err: Option<String> = None;
            let mut retry_soon = false;
            // 主持期间占住原文件的写入权：WPS/Excel 只能只读打开，CELLAN 访客照常读取入房。
            // 每次心跳确认仍占着当前文件；先被 WPS/Excel 占用时提示主持人，对方关闭后自动接管。
            let stop_after_access = |finished: bool| {
                let mut g = worker_shared.0.lock().unwrap_or_else(|e| e.into_inner());
                g.stop_if_stuck(host_lease::awake_now());
                if finished {
                    g.lease.finish_file_access();
                }
                let stopped = g.stopped;
                let wake = g.wake_ctx.clone();
                drop(g);
                if stopped && let Some(ctx) = wake {
                    ctx.request_repaint();
                }
                stopped
            };
            #[cfg(test)]
            m5p2b_history::pause_guard(&worker_path, false);
            let write_guard = sheetcore::write_guard::WriteGuard::hold(&worker_path);
            if stop_after_access(false) {
                return;
            }
            let mut last_office: Option<String> = None;
            #[cfg(test)]
            m5p2b_history::pause_guard(&worker_path, true);
            let initial_editor = write_guard.refresh();
            if stop_after_access(true) {
                return;
            }
            report_office_editor(&worker_shared, &mut last_office, initial_editor);
            let self_fence_and_wait = |write_guard: sheetcore::write_guard::WriteGuard,
                                       reason: String,
                                       had_blocked: bool,
                                       had_publish_err: bool| {
                // Tell the UI first: the clean-up below may hang on the same dead share.
                let wake = {
                    let (lock, _) = &*worker_shared;
                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    g.lease.end_beat();
                    if g.stopped
                        || net_alive
                            .as_ref()
                            .is_some_and(|a| !a.load(std::sync::atomic::Ordering::Acquire))
                    {
                        None
                    } else {
                        g.lease_lost = Some(reason);
                        if had_blocked {
                            g.fw_blocked_update = Some(None);
                        }
                        if had_publish_err {
                            g.lock_publish_error_update = Some(None);
                        }
                        g.wake_ctx.clone()
                    }
                };
                if let Some(ctx) = wake {
                    ctx.request_repaint();
                }
                drop(write_guard);
                // Both calls touch only this session's own card and election record.
                session_lock::remove_for_session(&worker_path, &worker_session);
                session_lock::release_election_for(&worker_path, &worker_session);
                let (lock, cvar) = &*worker_shared;
                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !g.stopped
                    && !net_alive
                        .as_ref()
                        .is_some_and(|a| !a.load(std::sync::atomic::Ordering::Acquire))
                {
                    let (g2, _) = cvar
                        .wait_timeout(g, std::time::Duration::from_millis(250))
                        .unwrap_or_else(|e| e.into_inner());
                    g = g2;
                }
            };
            loop {
                let user_name = {
                    let (lock, cvar) = &*worker_shared;
                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    let dead_net = net_alive
                        .as_ref()
                        .is_some_and(|a| !a.load(std::sync::atomic::Ordering::Acquire));
                    let wait_from = host_lease::awake_now();
                    let wait = if retry_soon {
                        std::time::Duration::from_millis(500).min(interval)
                    } else {
                        interval
                    };
                    if !do_beat_now && !g.stopped && !dead_net && !g.wake_now {
                        let (g2, _) = cvar
                            .wait_timeout(g, wait)
                            .unwrap_or_else(|e| e.into_inner());
                        g = g2;
                    }
                    if g.stopped
                        || net_alive
                            .as_ref()
                            .is_some_and(|a| !a.load(std::sync::atomic::Ordering::Acquire))
                    {
                        return;
                    }
                    g.wake_now = false;
                    do_beat_now = false;
                    let now = host_lease::awake_now();
                    g.lease.begin_beat(now, now.saturating_sub(wait_from), wait);
                    g.user_name.clone()
                };

                let peer_count = peer_counter.as_ref().map(|f| f().max(1)).unwrap_or(1);

                // Peers count real time, sleep included. After that long they may have elected a
                // successor, so this host yields to any live one instead of using the tiebreak.
                let (last_renewal, on_network_share) = {
                    let g = worker_shared.0.lock().unwrap_or_else(|e| e.into_inner());
                    (g.renewed_at, g.on_network_share)
                };
                // Reading and probing the other card can span a sleep, too.
                let superseded = || host_lease::may_have_successor(last_renewal.elapsed());

                // 1) 双宿主脑裂检测：绝不因跨机时钟偏差（!is_fresh）忽视存活的 TCP 可达宿主，
                //    也绝不覆写外部 `UnreachableButFresh` 占用卡；按房间人数优先 + 确定性时间/会话号裁决。
                let mut probe_cache = session_lock::ProbeCache::new();
                let observed = session_lock::read_for_coordination(&worker_path, &mut probe_cache);
                let mut won_tiebreak = false;
                let mut skip_publish_reason: Option<String> = None;
                if let Some(existing) = observed.as_ref().filter(|existing| {
                    !session_lock::is_owned_by_session(existing, Some(&worker_session))
                }) {
                    match probe_cache.probe_host_for_file(&worker_path, existing) {
                        session_lock::HostLiveness::Reachable => {
                            if superseded() || !session_lock::wins_tiebreak_with_peers(
                                started_ms,
                                &worker_session,
                                Some(peer_count),
                                existing,
                            ) {
                                let wake = {
                                    let (lock, _) = &*worker_shared;
                                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                                    if g.stopped
                                        || net_alive.as_ref().is_some_and(|a| {
                                            !a.load(std::sync::atomic::Ordering::Acquire)
                                        })
                                    {
                                        return;
                                    }
                                    g.lease.end_beat();
                                    g.conflict_winner = Some(existing.clone());
                                    if last_blocked.is_some() {
                                        g.fw_blocked_update = Some(None);
                                    }
                                    g.wake_ctx.clone()
                                };
                                if let Some(ctx) = wake {
                                    ctx.request_repaint();
                                }
                                // 裁决落败后立即停止覆写 `.lock`/`.elect` 并放开写入占用，等待 UI 完成降级并调用 `stop()`
                                drop(write_guard);
                                let (lock, cvar) = &*worker_shared;
                                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                                while !g.stopped
                                    && !net_alive.as_ref().is_some_and(|a| {
                                        !a.load(std::sync::atomic::Ordering::Acquire)
                                    })
                                {
                                    let (g2, _) = cvar
                                        .wait_timeout(g, std::time::Duration::from_millis(250))
                                        .unwrap_or_else(|e| e.into_inner());
                                    g = g2;
                                }
                                return;
                            }
                            won_tiebreak = true;
                        }
                        session_lock::HostLiveness::UnreachableButFresh => {
                            let foreign_owns_elect =
                                session_lock::election_owned_by_card(&worker_path, existing);
                            let foreign_wins_tiebreak = superseded() || !session_lock::wins_tiebreak_with_peers(
                                started_ms,
                                &worker_session,
                                Some(peer_count),
                                existing,
                            );
                            let who = if !existing.user.is_empty() {
                                existing.user.as_str()
                            } else if !existing.machine.is_empty() {
                                existing.machine.as_str()
                            } else {
                                existing.host.as_str()
                            };
                            let detail = format!(
                                "检测到另一位主持人「{who}」（{}）正在共享目录活跃主持但网络暂不可达，已自动退出主持以防止双主冲突",
                                existing.host
                            );
                            if foreign_owns_elect || foreign_wins_tiebreak {
                                self_fence_and_wait(
                                    write_guard,
                                    detail,
                                    last_blocked.is_some(),
                                    reported_publish_err.is_some(),
                                );
                                return;
                            }
                            skip_publish_reason = Some(detail);
                        }
                        session_lock::HostLiveness::Dead => {}
                    }
                }

                if is_stopped(&worker_shared, &net_alive) {
                    return;
                }

                // H1（仅网络共享）：一旦真实墙钟失联达到 STALE_SECS，期间可能已有接任者保存后退出/崩溃，
                // 或被外部程序（如 Excel/WPS）改写原文件；即使此刻未发现存活的外部卡，也必须
                // 立即自围栏并交由 HostResume 在 `.elect` 保护下重验磁盘摘要，绝不静默续卡或重持 WriteGuard。
                // 本机磁盘上的 WriteGuard 在休眠期间一直有效，没有人能改写文件，继续主持即可。
                if on_network_share && superseded() {
                    self_fence_and_wait(
                        write_guard,
                        "协作主持租约在休眠或长时间中断期间已超过有效期，已自动退出主持以便重新核验原文件后再恢复共享"
                            .to_string(),
                        last_blocked.is_some(),
                        reported_publish_err.is_some(),
                    );
                    return;
                }

                // 2) 刷新 `.lock`（含实时人数）与 `.elect`，双向核验租约续期成功；
                //    持续超过 `lease_timeout`（默认 20s == STALE_SECS）即自我隔离并释放 `WriteGuard`。
                let skip_publish = skip_publish_reason.is_some();
                let (publish_ok, publish_err_msg) = if let Some(reason) = skip_publish_reason {
                    (false, Some(reason))
                } else {
                    let ips = session_lock::local_lan_ips();
                    let addr = format!("{}:{port}", ips[0]);
                    let hosts: Vec<String> = ips.iter().map(|ip| format!("{ip}:{port}")).collect();
                    match session_lock::publish_session_card(
                        &worker_path,
                        &addr,
                        &hosts,
                        &user_name,
                        &worker_session,
                        started_ms,
                        &lock_secret,
                        Some(peer_count),
                        session_lock::DiscoveryWrite::Heartbeat {
                            observed: observed.as_ref(),
                            won_tiebreak,
                        },
                        &mut probe_cache,
                    ) {
                        Ok(()) => (true, None),
                        Err(err) => (false, Some(err.to_string())),
                    }
                };
                session_lock::invalidate_read_cache(&worker_path);
                if is_stopped(&worker_shared, &net_alive) {
                    session_lock::remove_for_session(&worker_path, &worker_session);
                    session_lock::release_election_for(&worker_path, &worker_session);
                    return;
                }
                let elect_ok = if skip_publish || (on_network_share && superseded()) {
                    false
                } else {
                    session_lock::refresh_election_checked(&worker_path, &worker_session)
                };
                if is_stopped(&worker_shared, &net_alive) {
                    session_lock::remove_for_session(&worker_path, &worker_session);
                    session_lock::release_election_for(&worker_path, &worker_session);
                    return;
                }
                let mut publish_err_update: Option<Option<String>> = None;
                if publish_ok && elect_ok {
                    {
                        let mut g = worker_shared.0.lock().unwrap_or_else(|e| e.into_inner());
                        let awake = host_lease::awake_now();
                        if !g.finish_renewal(std::time::Instant::now(), awake) {
                            drop(g);
                            self_fence_and_wait(
                                write_guard,
                                "共享盘在续期期间长时间中断，已停止主持，请重新核验原文件后恢复共享".into(),
                                last_blocked.is_some(),
                                reported_publish_err.is_some(),
                            );
                            return;
                        }
                    }
                    first_publish_err = None;
                    retry_soon = false;
                    if reported_publish_err.take().is_some() {
                        publish_err_update = Some(None);
                    }
                } else {
                    let err_msg = publish_err_msg
                        .unwrap_or_else(|| "无法续期共享目录选主租约（.elect）".to_string());
                    let expired = worker_shared
                        .0
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .lease
                        .expired(host_lease::awake_now());
                    if expired || (on_network_share && superseded()) {
                        let reason = if skip_publish {
                            err_msg
                        } else {
                            format!(
                                "共享盘协作租约连续续期失败已超时（{err_msg}），已自动退出主持以防止双主冲突"
                            )
                        };
                        self_fence_and_wait(
                            write_guard,
                            reason,
                            last_blocked.is_some(),
                            reported_publish_err.is_some(),
                        );
                        return;
                    }
                    retry_soon = true;
                    let since = *first_publish_err.get_or_insert_with(std::time::Instant::now);
                    let threshold = (interval * 3).min(std::time::Duration::from_secs(12));
                    if since.elapsed() >= threshold {
                        if reported_publish_err.as_deref() != Some(err_msg.as_str()) {
                            reported_publish_err = Some(err_msg.clone());
                            publish_err_update = Some(Some(err_msg));
                        }
                    }
                }
                report_office_editor(&worker_shared, &mut last_office, write_guard.refresh());
                worker_beats.fetch_add(1, std::sync::atomic::Ordering::Release);

                // 3) 轮询防火墙受阻提示 `.fw` 与状态卡发布告警
                let blocked = session_lock::read_join_blocked_hint(&worker_path);
                let wake = {
                    let (lock, _) = &*worker_shared;
                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if g.stopped
                        || net_alive
                            .as_ref()
                            .is_some_and(|a| !a.load(std::sync::atomic::Ordering::Acquire))
                    {
                        return;
                    }
                    g.lease.end_beat();
                    let mut changed = false;
                    if blocked != last_blocked {
                        last_blocked = blocked.clone();
                        g.fw_blocked_update = Some(blocked);
                        changed = true;
                    }
                    if let Some(upd) = publish_err_update {
                        g.lock_publish_error_update = Some(upd);
                        changed = true;
                    }
                    if changed {
                        g.wake_ctx.clone()
                    } else {
                        None
                    }
                };
                if let Some(ctx) = wake {
                    ctx.request_repaint();
                }
            }
        });
        Self {
            path,
            session_id,
            shared,
            beat_count,
            handle: Some(handle),
            exited,
            stop_deadline: None,
        }
    }

    pub(crate) fn set_wake_ctx(&self, ctx: &egui::Context) {
        let (lock, _) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.wake_ctx.is_none() {
            g.wake_ctx = Some(ctx.clone());
        }
    }

    pub(crate) fn update_user_name(&self, name: String) {
        let (lock, cvar) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.user_name = name;
        g.wake_now = true;
        cvar.notify_all();
    }

    pub(crate) fn trigger_now(&self) {
        let (lock, cvar) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.wake_now = true;
        cvar.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn beats(&self) -> u64 {
        self.beat_count.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn take_status(&self) -> HostHeartbeatStatus {
        self.take_status_at(host_lease::awake_now())
    }

    fn take_status_at(&self, now: std::time::Duration) -> HostHeartbeatStatus {
        let (lock, _) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        // A late reply must not let a stopped heartbeat publish another card.
        g.stop_if_stuck(now);
        HostHeartbeatStatus {
            conflict_winner: g.conflict_winner.take(),
            fw_blocked_update: g.fw_blocked_update.take(),
            office_editor_update: g.office_editor_update.take(),
            lock_publish_error_update: g.lock_publish_error_update.take(),
            lease_lost: g.lease_lost.take(),
        }
    }

    /// Delay until the UI thread must check again for a renewal stuck in a network call.
    pub(crate) fn next_lease_check(&self) -> std::time::Duration {
        self.shared
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lease
            .next_check(host_lease::awake_now())
    }

    /// 只发停止信号、不等待。关窗时先通知全部心跳，再逐个 `stop()`，等待时间就不会按标签数累加。
    pub(crate) fn request_stop(&mut self) {
        if self.stop_deadline.is_some() {
            return;
        }
        self.stop_deadline = Some(std::time::Instant::now() + Self::STOP_WAIT);
        let (lock, cvar) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.stopped = true;
        cvar.notify_all();
    }

    pub(crate) fn stop(&mut self) {
        self.request_stop();
        let Some(handle) = self.handle.take() else { return };
        let wait = self
            .stop_deadline
            .map(|end| end.saturating_duration_since(std::time::Instant::now()))
            .unwrap_or_default();
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = self.exited.recv_timeout(wait) {
            eprintln!("[net] 共享盘无响应，不再等待心跳线程退出");
            return;
        }
        let _ = handle.join();
    }
}

impl Drop for HostHeartbeat {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
struct SessionMonitorConfig {
    doc_uid: u64,
    editor: collab_session::EditorSnapshot,
    path: Option<PathBuf>,
    auto_share: bool,
    auto_share_forced: bool,
    connected: bool,
    hosting: bool,
    room_lost: bool,
    my_session: Option<String>,
    cur_addr: String,
    cur_room_id: String,
    my_name: String,
    failover_nonce: u64,
    host_closed_gracefully: bool,
    prev_host_session: Option<String>,
}

impl SessionMonitorConfig {
    /// 校验后台发现事件是否仍属于目标文档与连接态（忽略显示名 `my_name` 与顺延唤醒序号 `failover_nonce`）。
    fn matches_session_context(&self, other: &Self) -> bool {
        self.doc_uid == other.doc_uid
            && self.path == other.path
            && self.auto_share == other.auto_share
            && self.auto_share_forced == other.auto_share_forced
            && self.connected == other.connected
            && self.hosting == other.hosting
            && self.room_lost == other.room_lost
            && self.my_session == other.my_session
            && self.cur_addr == other.cur_addr
            && self.cur_room_id == other.cur_room_id
    }

    fn reset_needed(&self, next: &Self) -> bool {
        self.path != next.path
            || self.room_lost != next.room_lost
            || self.connected != next.connected
            || self.cur_room_id != next.cur_room_id
            || self.failover_nonce != next.failover_nonce
            || self.host_closed_gracefully != next.host_closed_gracefully
    }
}

enum SessionMonitorCmd {
    Update(SessionMonitorConfig, Vec<SessionMonitorConfig>),
    Stop,
}

enum SessionMonitorEvent {
    RemoteEditor(Option<collab_session::ObservedEditor>),
    FailoverPromote { expected_dead: Option<String> },
    FailoverJoin(session_lock::LockInfo),
    JoinDiscovered(session_lock::LockInfo),
    ProbeFailed(collab_session::ObservedEditor),
    AutoHost { prev_expired: Option<String> },
    InitialDiscoveryDone,
}

fn evaluate_failover_probe(
    path: &std::path::Path,
    cfg: &SessionMonitorConfig,
    can_auto: bool,
    probe_cache: &mut session_lock::ProbeCache,
) -> (Option<SessionMonitorEvent>, bool) {
    let prev_sess = cfg
        .prev_host_session
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| (!cfg.cur_room_id.is_empty()).then_some(cfg.cur_room_id.as_str()));
    match session_lock::probe_failover_with_cache(
        path,
        cfg.my_session.as_deref(),
        prev_sess,
        &cfg.cur_addr,
        cfg.host_closed_gracefully,
        probe_cache,
    ) {
        session_lock::FailoverProbe::PromoteNow { expected_dead } => {
            if can_auto {
                (
                    Some(SessionMonitorEvent::FailoverPromote { expected_dead }),
                    false,
                )
            } else {
                (None, false)
            }
        }
        session_lock::FailoverProbe::WaitElection => (None, true),
        session_lock::FailoverProbe::JoinNewHost(info) => {
            (Some(SessionMonitorEvent::FailoverJoin(info)), false)
        }
        session_lock::FailoverProbe::OldHostAlive(_)
        | session_lock::FailoverProbe::UnreachableButFresh(_) => (None, false),
    }
}

pub(crate) struct SessionMonitor {
    cmd_tx: std::sync::mpsc::Sender<SessionMonitorCmd>,
    evt_rx: std::sync::mpsc::Receiver<(SessionMonitorConfig, SessionMonitorEvent)>,
    last_cfg: SessionMonitorConfig,
    last_parked: Vec<SessionMonitorConfig>,
    #[cfg(test)]
    cycles: std::sync::Arc<(std::sync::Mutex<usize>, std::sync::Condvar)>,
    #[cfg(test)]
    worker: Option<std::thread::JoinHandle<()>>,
}

impl SessionMonitor {
    fn start(
        initial: SessionMonitorConfig,
        initial_parked: Vec<SessionMonitorConfig>,
        wake: egui::Context,
    ) -> Self {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (evt_tx, evt_rx) = std::sync::mpsc::channel();
        let worker_cfg = initial.clone();
        let worker_parked = initial_parked.clone();
        #[cfg(test)]
        let cycles = std::sync::Arc::new((
            std::sync::Mutex::new(0usize),
            std::sync::Condvar::new(),
        ));
        #[cfg(test)]
        let cycles_bg = cycles.clone();
        let _worker = std::thread::spawn(move || {
            let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
            let mut cfg = worker_cfg;
            let mut parked = worker_parked;
            // Seed from this document. An empty first read can retire an old
            // displayed name, but is not by itself a host departure.
            let mut last_editor = cfg.editor.observed();
            let mut active_discovery_settled: Option<(u64, PathBuf)> = None;
            // 按 doc_uid 记录 `(last_auto_check, fast_retry)`，支持活动与多后台标签独立节流与快速重试
            let mut timing: HashMap<u64, (Option<std::time::Instant>, bool)> = HashMap::new();
            let apply_update = |cfg: &mut SessionMonitorConfig,
                                parked: &mut Vec<SessionMonitorConfig>,
                                timing: &mut HashMap<u64, (Option<std::time::Instant>, bool)>,
                                active_discovery_settled: &mut Option<(u64, PathBuf)>,
                                last_editor: &mut Option<collab_session::ObservedEditor>,
                                next_active: SessionMonitorConfig,
                                next_parked: Vec<SessionMonitorConfig>| {
                if !cfg.matches_session_context(&next_active) || cfg.editor != next_active.editor {
                    *last_editor = next_active.editor.observed();
                    // An earlier completion may have been refused as stale.
                    *active_discovery_settled = None;
                }
                if cfg.doc_uid != next_active.doc_uid
                    || cfg.reset_needed(&next_active)
                    || cfg.auto_share != next_active.auto_share
                    || cfg.auto_share_forced != next_active.auto_share_forced
                {
                    timing.remove(&next_active.doc_uid);
                    *active_discovery_settled = None;
                }
                for np in &next_parked {
                    let prev = parked.iter().find(|p| p.doc_uid == np.doc_uid);
                    if prev.is_none_or(|p| p.reset_needed(np)) {
                        timing.remove(&np.doc_uid);
                    }
                }
                *cfg = next_active;
                *parked = next_parked;
                timing.retain(|uid, _| {
                    *uid == cfg.doc_uid || parked.iter().any(|p| p.doc_uid == *uid)
                });
            };
            loop {
                let active_path = if !cfg.connected || cfg.room_lost {
                    cfg.path.clone()
                } else {
                    None
                };
                let any_parked = parked.iter().any(|p| {
                    p.path.is_some()
                        && ((p.room_lost && p.connected)
                            || (!p.connected && !p.hosting && p.auto_share))
                });
                let mut any_fast_retry = false;

                if active_path.is_some() || any_parked {
                    if let Some(ref path) = active_path {
                        let send_event = |event| evt_tx.send((cfg.clone(), event));
                        let (last_auto_check, fast_retry) =
                            timing.get(&cfg.doc_uid).copied().unwrap_or((None, false));
                        let mut probe_cache = session_lock::ProbeCache::new();
                        let info = session_lock::read_for_coordination(path, &mut probe_cache);
                        let foreign_info = info.as_ref().filter(|i| {
                            !session_lock::is_owned_by_session(i, cfg.my_session.as_deref())
                        });
                        let due_interval = if fast_retry {
                            std::time::Duration::from_millis(150)
                        } else {
                            std::time::Duration::from_millis(1900)
                        };
                        let auto_due = last_auto_check
                            .map(|t| t.elapsed() >= due_interval)
                            .unwrap_or(true);
                        let mut probed_liveness: Option<session_lock::HostLiveness> = None;
                        let mut next_fast_retry = false;
                        let mut next_last_check = last_auto_check;

                        if cfg.auto_share && !cfg.hosting && auto_due {
                            next_last_check = Some(std::time::Instant::now());
                            let can_auto = cfg.auto_share
                                && (cfg.auto_share_forced || session_lock::is_network_path(path));
                            if cfg.room_lost && cfg.connected {
                                let (ev_opt, want_fast_retry) =
                                    evaluate_failover_probe(path, &cfg, can_auto, &mut probe_cache);
                                next_fast_retry |= want_fast_retry;
                                if let Some(ev) = ev_opt {
                                    if send_event(ev).is_err() {
                                        break;
                                    }
                                    wake.request_repaint();
                                }
                            } else if !cfg.connected {
                                if let Some(i) = foreign_info {
                                    let liveness = probe_cache.probe_host_for_file(path, i);
                                    probed_liveness = Some(liveness);
                                    match liveness {
                                        session_lock::HostLiveness::Reachable => {
                                            active_discovery_settled = None;
                                            let join_target = match session_lock::read_for_coordination(path, &mut probe_cache) {
                                                Some(i2)
                                                    if !session_lock::is_owned_by_session(
                                                        &i2,
                                                        cfg.my_session.as_deref(),
                                                    ) && (i2.session == i.session
                                                        || i2.join_spec() == i.join_spec()) =>
                                                {
                                                    Some(i2)
                                                }
                                                Some(i2)
                                                    if !session_lock::is_owned_by_session(
                                                        &i2,
                                                        cfg.my_session.as_deref(),
                                                    ) && probe_cache.probe_host_for_file(
                                                        path, &i2,
                                                    ) == session_lock::HostLiveness::Reachable =>
                                                {
                                                    Some(i2)
                                                }
                                                None => Some(i.clone()),
                                                _ => None,
                                            };
                                            if let Some(target) = join_target {
                                                eprintln!("[net] 探测通过，加入 {}", target.host);
                                                if send_event(SessionMonitorEvent::JoinDiscovered(
                                                    target,
                                                ))
                                                .is_err()
                                                {
                                                    break;
                                                }
                                                wake.request_repaint();
                                            }
                                        }
                                        session_lock::HostLiveness::UnreachableButFresh => {
                                            active_discovery_settled = None;
                                            let spec = i.join_spec();
                                            session_lock::write_join_blocked_hint(
                                                path,
                                                &cfg.my_name,
                                            );
                                            eprintln!("[net] 探测失败 {spec}");
                                            if send_event(SessionMonitorEvent::ProbeFailed(i.into()))
                                            .is_err()
                                            {
                                                break;
                                            }
                                            wake.request_repaint();
                                        }
                                        session_lock::HostLiveness::Dead => {
                                            if can_auto {
                                                active_discovery_settled = None;
                                                if send_event(SessionMonitorEvent::AutoHost {
                                                    prev_expired: None,
                                                })
                                                .is_err()
                                                {
                                                    break;
                                                }
                                                wake.request_repaint();
                                            } else if active_discovery_settled
                                                .as_ref()
                                                .is_none_or(|(uid, p)| {
                                                    *uid != cfg.doc_uid || p != path
                                                })
                                            {
                                                active_discovery_settled =
                                                    Some((cfg.doc_uid, path.clone()));
                                                if send_event(
                                                    SessionMonitorEvent::InitialDiscoveryDone,
                                                )
                                                .is_err()
                                                {
                                                    break;
                                                }
                                                wake.request_repaint();
                                            }
                                        }
                                    }
                                } else if can_auto {
                                    active_discovery_settled = None;
                                    if session_lock::has_fresh_election(path) {
                                        next_fast_retry = true;
                                    } else {
                                        if send_event(SessionMonitorEvent::AutoHost {
                                            prev_expired: None,
                                        })
                                        .is_err()
                                        {
                                            break;
                                        }
                                        wake.request_repaint();
                                    }
                                } else if active_discovery_settled
                                    .as_ref()
                                    .is_none_or(|(uid, p)| *uid != cfg.doc_uid || p != path)
                                {
                                    active_discovery_settled = Some((cfg.doc_uid, path.clone()));
                                    if send_event(SessionMonitorEvent::InitialDiscoveryDone)
                                        .is_err()
                                    {
                                        break;
                                    }
                                    wake.request_repaint();
                                }
                            }
                        }

                        if !cfg.connected {
                            let ed_update: Option<Option<collab_session::ObservedEditor>> = match foreign_info {
                                None => Some(None),
                                Some(i) => {
                                    let live = match probed_liveness {
                                        Some(session_lock::HostLiveness::Reachable)
                                        | Some(session_lock::HostLiveness::UnreachableButFresh) => {
                                            Some(true)
                                        }
                                        Some(session_lock::HostLiveness::Dead) => Some(false),
                                        None if auto_due => {
                                            next_last_check = Some(std::time::Instant::now());
                                            Some(
                                                probe_cache.probe_host_for_file(path, i)
                                                    != session_lock::HostLiveness::Dead,
                                            )
                                        }
                                        // 节流窗口内不回落到未探活的 `is_fresh(i)`，保持 `last_editor` 不变，
                                        // 防止刚崩溃或端口复用的旧卡在 150ms 唤醒时闪出假 `RemoteEditor(Some)`。
                                        None => None,
                                    };
                                    live.map(|is_live| is_live.then(|| i.into()))
                                }
                            };
                            if let Some(ed) = ed_update && last_editor != ed {
                                last_editor = ed.clone();
                                if send_event(SessionMonitorEvent::RemoteEditor(ed)).is_err() {
                                    break;
                                }
                                wake.request_repaint();
                            }
                        } else if last_editor.is_some() {
                            last_editor = None;
                        }

                        timing.insert(cfg.doc_uid, (next_last_check, next_fast_retry));
                        any_fast_retry |= next_fast_retry;
                    } else {
                        last_editor = None;
                        active_discovery_settled = None;
                    }

                    // 后台挂起标签页的无感顺延监控与首次共享盘发现（宿主退出或崩溃后后台访客自动接任/转连，以及后台加载完成后的共享盘自动发现）
                    let mut send_broken = false;
                    for p_cfg in &parked {
                        let Some(ref path) = p_cfg.path else {
                            continue;
                        };
                        let is_failover = p_cfg.auto_share
                            && !p_cfg.hosting
                            && p_cfg.room_lost
                            && p_cfg.connected;
                        let is_initial_discover =
                            p_cfg.auto_share && !p_cfg.hosting && !p_cfg.connected;
                        if !is_failover && !is_initial_discover {
                            continue;
                        }
                        let (last_auto_check, fast_retry) =
                            timing.get(&p_cfg.doc_uid).copied().unwrap_or((None, false));
                        let due_interval = if fast_retry {
                            std::time::Duration::from_millis(150)
                        } else {
                            std::time::Duration::from_millis(1900)
                        };
                        let auto_due = last_auto_check
                            .map(|t| t.elapsed() >= due_interval)
                            .unwrap_or(true);
                        if !auto_due {
                            any_fast_retry |= fast_retry;
                            continue;
                        }
                        let next_last_check = Some(std::time::Instant::now());
                        let can_auto = p_cfg.auto_share
                            && (p_cfg.auto_share_forced || session_lock::is_network_path(path));
                        let mut probe_cache = session_lock::ProbeCache::new();
                        let (ev_opt, next_fast_retry) = if is_failover {
                            evaluate_failover_probe(path, p_cfg, can_auto, &mut probe_cache)
                        } else {
                            let info = session_lock::read_for_coordination(path, &mut probe_cache);
                            let foreign_info = info.as_ref().filter(|i| {
                                !session_lock::is_owned_by_session(i, p_cfg.my_session.as_deref())
                            });
                            if let Some(i) = foreign_info {
                                match probe_cache.probe_host_for_file(path, i) {
                                    session_lock::HostLiveness::Reachable => {
                                        (Some(SessionMonitorEvent::JoinDiscovered(i.clone())), false)
                                    }
                                    session_lock::HostLiveness::UnreachableButFresh => {
                                        session_lock::write_join_blocked_hint(path, &p_cfg.my_name);
                                        (Some(SessionMonitorEvent::ProbeFailed(i.into())), false)
                                    }
                                    session_lock::HostLiveness::Dead => {
                                        if can_auto {
                                            (
                                                Some(SessionMonitorEvent::AutoHost {
                                                    prev_expired: None,
                                                }),
                                                false,
                                            )
                                        } else {
                                            (Some(SessionMonitorEvent::InitialDiscoveryDone), false)
                                        }
                                    }
                                }
                            } else if can_auto {
                                if session_lock::has_fresh_election(path) {
                                    (None, true)
                                } else {
                                    (
                                        Some(SessionMonitorEvent::AutoHost { prev_expired: None }),
                                        false,
                                    )
                                }
                            } else {
                                (Some(SessionMonitorEvent::InitialDiscoveryDone), false)
                            }
                        };
                        if let Some(ev) = ev_opt {
                            if evt_tx.send((p_cfg.clone(), ev)).is_err() {
                                send_broken = true;
                                break;
                            }
                            wake.request_repaint();
                        }
                        timing.insert(p_cfg.doc_uid, (next_last_check, next_fast_retry));
                        any_fast_retry |= next_fast_retry;
                    }
                    if send_broken {
                        break;
                    }
                    #[cfg(test)]
                    {
                        let (lock, cvar) = &*cycles_bg;
                        let mut n = lock.lock().unwrap_or_else(|e| e.into_inner());
                        *n += 1;
                        cvar.notify_all();
                    }

                    let wait_dur = if any_fast_retry {
                        std::time::Duration::from_millis(150)
                    } else {
                        std::time::Duration::from_secs(2)
                    };
                    match cmd_rx.recv_timeout(wait_dur) {
                        Ok(SessionMonitorCmd::Update(next, next_p)) => {
                            apply_update(
                                &mut cfg,
                                &mut parked,
                                &mut timing,
                                &mut active_discovery_settled,
                                &mut last_editor,
                                next,
                                next_p,
                            );
                            while let Ok(cmd) = cmd_rx.try_recv() {
                                match cmd {
                                    SessionMonitorCmd::Update(n, np) => {
                                        apply_update(
                                            &mut cfg,
                                            &mut parked,
                                            &mut timing,
                                            &mut active_discovery_settled,
                                            &mut last_editor,
                                            n,
                                            np,
                                        );
                                    }
                                    SessionMonitorCmd::Stop => return,
                                }
                            }
                        }
                        Ok(SessionMonitorCmd::Stop) => return,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                } else {
                    last_editor = None;
                    active_discovery_settled = None;
                    match cmd_rx.recv() {
                        Ok(SessionMonitorCmd::Update(next, next_p)) => {
                            apply_update(
                                &mut cfg,
                                &mut parked,
                                &mut timing,
                                &mut active_discovery_settled,
                                &mut last_editor,
                                next,
                                next_p,
                            );
                            while let Ok(cmd) = cmd_rx.try_recv() {
                                match cmd {
                                    SessionMonitorCmd::Update(n, np) => {
                                        apply_update(
                                            &mut cfg,
                                            &mut parked,
                                            &mut timing,
                                            &mut active_discovery_settled,
                                            &mut last_editor,
                                            n,
                                            np,
                                        );
                                    }
                                    SessionMonitorCmd::Stop => return,
                                }
                            }
                        }
                        Ok(SessionMonitorCmd::Stop) | Err(_) => return,
                    }
                }
            }
        });
        Self {
            cmd_tx,
            evt_rx,
            last_cfg: initial,
            last_parked: initial_parked,
            #[cfg(test)]
            cycles,
            #[cfg(test)]
            worker: Some(_worker),
        }
    }

    fn stop(self) {
        let _ = self.cmd_tx.send(SessionMonitorCmd::Stop);
    }

    #[cfg(test)]
    fn completed_cycles(&self) -> usize {
        *self.cycles.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    fn wait_completed_cycles(&self, target: usize, timeout: std::time::Duration) -> usize {
        let (lock, cvar) = &*self.cycles;
        let deadline = std::time::Instant::now() + timeout;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *guard < target {
            if self.worker.as_ref().is_some_and(|h| h.is_finished()) {
                break;
            }
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                break;
            };
            let wait_slice = rem.min(std::time::Duration::from_millis(50));
            let (g, _) = cvar
                .wait_timeout(guard, wait_slice)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
        *guard
    }

    #[cfg(test)]
    fn stop_and_join(mut self) {
        let _ = self.cmd_tx.send(SessionMonitorCmd::Stop);
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .expect("SessionMonitor worker thread must exit cleanly");
        }
    }
}

fn local_ip_hint() -> String {
    session_lock::local_lan_ips()
        .into_iter()
        .next()
        .unwrap_or_else(|| "127.0.0.1".into())
}

impl Drop for SheetApp {
    fn drop(&mut self) {
        open_positions::save_workspace_tabs(
            self.workspace.has_open_workbook,
            &self.workspace.tabs,
            &self.wb,
            self.sheet_idx,
            self.sel,
            self.doc.view.scroll,
            &self.doc.view.sheet_views,
            self.tasks.open_rx.is_some() || self.tasks.open_path.is_some(),
        );
        if let Some(mon) = self.app.session_monitor.take() {
            mon.stop();
        }
        if let Some(hb) = self.doc.collab.host_heartbeat.as_mut() {
            hb.request_stop();
        }
        for tab in &mut self.workspace.tabs {
            if let TabSlot::Parked(doc) = tab
                && let Some(hb) = doc.state.collab.host_heartbeat.as_mut()
            {
                hb.request_stop();
            }
        }
        // 统一走五类主动退出状态机（CloseWindow）：先排空 CollabOutbox -> Net -> 访客 ACK，
        // 仅撤掉归属自身的占用卡与选主卡，绝不误删其他宿主的活跃卡片。
        let _ = self.exit_collab_session(collab_outbox::SessionExitReason::CloseWindow);
        // 同时停掉并清理所有后台挂起标签页的协作会话、宿主心跳与占用卡，防止关窗残留死卡或线程泄漏
        for tab in &mut self.workspace.tabs {
            if let TabSlot::Parked(doc) = tab {
                let source = doc.core.wb.path.clone();
                let _ = Self::exit_parked_collab_session(
                    doc,
                    collab_outbox::SessionExitReason::CloseWindow,
                    source.as_deref(),
                    collab_outbox::DEFAULT_EXIT_FLUSH_TIMEOUT,
                );
            }
        }
        // Drain any queued async session_lock withdrawals/writes before process teardown
        // so closed tabs never leave stale `.lock`/`.elect` files behind.
        session_lock::flush_io_queue_bounded();
    }
}

impl SheetApp {
    /// 无边框窗口的边缘缩放：四周 5px 内按下就交给系统拖动改大小
    fn window_resize_edges(&self, ctx: &egui::Context) {
        #[cfg(windows)]
        if win_chrome::handles_native_resize() {
            return;
        }
        if ctx.input(|i| i.viewport().maximized.unwrap_or(false)) {
            return;
        }
        let Some(p) = ctx.input(|i| i.pointer.hover_pos()) else { return };
        let r = ctx.screen_rect();
        let m = 5.0;
        let left = p.x <= r.left() + m;
        let right = p.x >= r.right() - m;
        let top = p.y <= r.top() + m;
        let bottom = p.y >= r.bottom() - m;
        let dir = match (left, right, top, bottom) {
            (true, _, true, _) => Some(egui::ResizeDirection::NorthWest),
            (_, true, true, _) => Some(egui::ResizeDirection::NorthEast),
            (true, _, _, true) => Some(egui::ResizeDirection::SouthWest),
            (_, true, _, true) => Some(egui::ResizeDirection::SouthEast),
            (true, _, _, _) => Some(egui::ResizeDirection::West),
            (_, true, _, _) => Some(egui::ResizeDirection::East),
            (_, _, true, _) => Some(egui::ResizeDirection::North),
            (_, _, _, true) => Some(egui::ResizeDirection::South),
            _ => None,
        };
        let Some(dir) = dir else { return };
        let cursor = match dir {
            egui::ResizeDirection::North | egui::ResizeDirection::South => {
                egui::CursorIcon::ResizeVertical
            }
            egui::ResizeDirection::East | egui::ResizeDirection::West => {
                egui::CursorIcon::ResizeHorizontal
            }
            egui::ResizeDirection::NorthWest | egui::ResizeDirection::SouthEast => {
                egui::CursorIcon::ResizeNwSe
            }
            _ => egui::CursorIcon::ResizeNeSw,
        };
        ctx.set_cursor_icon(cursor);
        if ctx.input(|i| i.pointer.primary_pressed()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
        }
    }

    /// 紧凑枚举所有对话框、浮窗、菜单、侧边栏与 KeyTips 状态，用于 `CenterChromeKey` 检测快捷键或网格交互在
    /// `CentralPanel` 内切开/切关任意浮层，以及判断当前是否处于纯净网格打字热路径。
    fn has_any_non_grid_overlay(&self) -> bool {
        self.workspace.show_start
            || self.app.backstage
            || self.app.backup_center.open
            || self.chrome.dialog_modal
            || self.dialogs.page_setup.print_preview
            || self.chrome.palette_open
            || self.chrome.keytips
            || self.chrome.file_menu_open
            || self.workspace.doc_tab_menu.is_some()
            || self.chrome.ribbon_popup.is_some()
            || self.chrome.ribbon_sub.is_some()
            || self.interaction.ctx_menu.is_some()
            || self.interaction.dv_open.is_some()
            || self.dialogs.data.filter_popup.is_some()
            || self.chrome.color_popup.is_some()
            || self.chrome.undo_history_popup.is_some()
            || self.editor.name_dropdown
            || self.editor.name_edit
            || self.editor.name_focus_request
            || self.chrome.font_menu
            || self.chrome.size_menu
            || self.chrome.error_badge_open
            || self.find.open
            || self.find.find_all_open
            || self.ai.attach_menu_open
            || self.ai.confirm_new_chat
            || self.ai.pending_turbo_confirm.is_some()
            || self.pivot_ui.grid_filter.is_some()
            || self.pivot_ui.create_wizard.is_some()
            || self.pivot_ui.change_source.is_some()
            || self.pivot_ui.field_settings.is_some()
            || self.pivot_ui.options_pivot_id.is_some()
            || self.pivot_ui.group_dialog.is_some()
            || self.pivot_ui.more_sort.is_some()
            || self.pivot_ui.calc_field_dialog.is_some()
            || self.pivot_ui.calc_item_dialog.is_some()
            || self.pivot_ui.solve_order_dialog.is_some()
            || self.pivot_ui.slicer_settings_dialog.is_some()
            || self.pivot_ui.report_connections_dialog.is_some()
            || self.pivot_ui.slicer_picker_pivot_id.is_some()
            || self.chart_studio.wizard.is_some()
            || self.chart_studio.active_popover.is_some()
            || self.chart_studio.template_save_modal.is_some()
            || self.app.my_templates.dialog_open()
            || self.interaction.chart_ctx_menu.is_some()
            || self.dialogs.collab_chart_app.chart_edit.is_some()
            || self.dialogs.collab_chart_app.chart_mgr
            || self.doc.compare.compare.is_some()
            || self.dialogs.format.fmt_dlg
            || self.dialogs.cell_sheet.paste_special
            || self.dialogs.formula.name_mgr
            || self.dialogs.page_setup.page_setup_open
            || self.dialogs.collab_chart_app.members_open
            || self.dialogs.formula.watch_open
            || self.dialogs.review.rev_open
            || self.dialogs.review.a11y_open
            || self.dialogs.cell_sheet.views_open
            || self.dialogs.cell_sheet.view_new.is_some()
            || self.dialogs.cell_sheet.unhide_open
            || self.dialogs.cell_sheet.sheet_list_open
            || self.dialogs.cell_sheet.sheet_move_dlg.is_some()
            || self.dialogs.collab_chart_app.options_dlg_open
            || self.dialogs.collab_chart_app.about_open
            || self.dialogs.collab_chart_app.help_open
            || self.dialogs.collab_chart_app.profile_open
            || self.app.recovery_pw.is_some()
            || self.doc.load.show_load_diag
            || self.dialogs.formula.xlink_dlg
            || self.dialogs.cell_sheet.cf_mgr
            || self.dialogs.cell_sheet.cf_quick
            || self.dialogs.data.dv_quick
            || self.dialogs.data.dv_edit.is_some()
            || self.editor.dv_alert.is_some()
            || self.editor.flash_pending.as_ref().is_some_and(|p| p.ask())
            || self.dialogs.cell_sheet.symbol_dlg
            || self.dialogs.formula.error_dlg
            || self.dialogs.review.proof_dlg
            || self.dialogs.formula.ec_options
            || self.dialogs.review.zh_preview_dlg
            || self.dialogs.formula.outline_set_dlg
            || self.dialogs.what_if.goal_dlg
            || self.dialogs.what_if.solver.is_some()
            || self.dialogs.what_if.scen_dlg
            || self.dialogs.what_if.dtable_dlg
            || self.dialogs.page_setup.hf_dlg
            || self.dialogs.cell_sheet.zoom_dlg.is_some()
            || self.dialogs.cell_sheet.size_dlg.is_some()
            || self.dialogs.note.note_edit.is_some()
            || self.dialogs.formula.link_dlg.is_some()
            || self.dialogs.cell_sheet.hyper_dlg.is_some()
            || self.dialogs.cell_sheet.hyper_confirm_dlg.is_some()
            || self.dialogs.cell_sheet.goto_dlg.is_some()
            || self.dialogs.cell_sheet.shift_cells_dlg.is_some()
            || self.dialogs.formula.eval_formula_dlg.is_some()
            || self.doc.analysis.cross_trace_popup.is_some()
            || self.dialogs.review.audit_blame_popup.is_some()
            || self.dialogs.formula.fn_wizard.is_some()
            || self.dialogs.data.data_dlg.is_some()
            || self.dialogs.data.sort_warn_dlg.is_some()
            || self.dialogs.data.dedup_dlg.is_some()
            || self.dialogs.data.adv_filter_dlg.is_some()
            || self.dialogs.cell_sheet.spark_dlg.is_some()
            || self.dialogs.collab_chart_app.tb_dlg.is_some()
            || self.interaction.tb_inline_edit.is_some()
            || self.interaction.tb_ctx_menu.is_some()
            || self.interaction.pic_ctx_menu.is_some()
            || self.interaction.tb_change_picker.is_some()
            || self.dialogs.data.fc_dlg.is_some()
            || self.dialogs.data.st_dlg.is_some()
            || self.dialogs.data.ff_dlg.is_some()
            || self.dialogs.data.cs_dlg.is_some()
            || self.dialogs.security.protect_dlg.is_some()
            || self.dialogs.security.pw_prompt.is_some()
            || self.dialogs.security.modify_password_prompt.is_some()
            || self.dialogs.security.enc_dlg.is_some()
            || self.dialogs.security.file_sharing_dlg.is_some()
            || self.dialogs.security.file_passwords.asking(self.doc_uid)
            || self.dialogs.cell_sheet.rich_dlg.is_some()
            || self.dialogs.security.resign_dialog.is_some()
            || self.dialogs.security.native_edit_dialog.is_some()
            || self.data_tool_modal_open()
            || self.dialogs.data.batch_image_tools.is_some()
            || self.dialogs.data.image_viewer.is_some()
            || self.dialogs.data.wb_slimmer_dlg.is_some()
            || self.dialogs.data.cascade_dv_wizard.is_some()
            || self.print_studio.has_open_image_export_dialog()
            || self.dialogs.data.csv_dlg.is_some()
            || self.dialogs.data.csv_export_dlg.is_some()
            || self.dialogs.collab_chart_app.pic_crop_dlg.is_some()
            || self.dialogs.collab_chart_app.macro_run_dlg.is_some()
            || self.dialogs.collab_chart_app.macro_result_dlg.is_some()
            || self.dialogs.collab_chart_app.macro_win.is_some()
            || self.dialogs.cell_sheet.rename_sheet.is_some()
            || self.dialogs.cell_sheet.fill_series_dlg.is_some()
            || self.dialogs.cell_sheet.cf_rule_dlg.is_some()
            || self.workspace.tab_close_confirm.is_some()
            || self.editor.merge_pending.is_some()
            || self.dialogs.collab_chart_app.delete_sheet_confirm.is_some()
            || self.dialogs.collab_chart_app.embed_prompt.is_some()
            || self.dialogs.collab_chart_app.name_onboarding.is_some()
            || self.app.status_history_open
            || self.app.update_ui.dialog_open
            || (self.tasks.busy && self.tasks.open_rx.is_some())
    }

    /// 计算所有对话框、浮窗、菜单、KeyTips 与侧边栏开关状态的 64 位指纹，
    /// 使 `CentralPanel` 内任意快捷键切开/切换的界面（如 `Ctrl+F`、`Ctrl+1`、`Alt` KeyTips、`F5`、`Ctrl+P`、
    /// `Ctrl+Shift+A` 等）都能在同帧二次 pass 立刻同步呈现。
    fn overlay_state_fingerprint(&self) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        let mut mix = |v: u64| {
            h ^= v;
            h = h.wrapping_mul(0x100000001b3);
        };
        let bits1: u64 = (self.dialogs.page_setup.print_preview as u64)
            | ((self.chrome.palette_open as u64) << 1)
            | ((self.chrome.keytips as u64) << 2)
            | ((self.chrome.file_menu_open as u64) << 3)
            | ((self.chrome.ribbon_popup.is_some() as u64) << 4)
            | ((self.chrome.ribbon_sub.is_some() as u64) << 5)
            | ((self.interaction.ctx_menu.is_some() as u64) << 6)
            | ((self.interaction.dv_open.is_some() as u64) << 7)
            | ((self.dialogs.data.filter_popup.is_some() as u64) << 8)
            | ((self.chrome.color_popup.is_some() as u64) << 9)
            | ((self.chrome.undo_history_popup.is_some() as u64) << 10)
            | ((self.editor.name_dropdown as u64) << 11)
            | ((self.editor.name_edit as u64) << 12)
            | ((self.editor.name_focus_request as u64) << 13)
            | ((self.chrome.font_menu as u64) << 14)
            | ((self.chrome.size_menu as u64) << 15)
            | ((self.chrome.error_badge_open as u64) << 16)
            | ((self.find.open as u64) << 17)
            | ((self.find.find_all_open as u64) << 18)
            | ((self.ai.open as u64) << 19)
            | ((self.pivot_ui.grid_filter.is_some() as u64) << 23)
            | ((self.pivot_ui.create_wizard.is_some() as u64) << 24)
            | ((self.pivot_ui.change_source.is_some() as u64) << 25)
            | ((self.pivot_ui.field_settings.is_some() as u64) << 26)
            | ((self.pivot_ui.options_pivot_id.is_some() as u64) << 27)
            | ((self.pivot_ui.group_dialog.is_some() as u64) << 28)
            | ((self.pivot_ui.more_sort.is_some() as u64) << 29)
            | ((self.pivot_ui.calc_field_dialog.is_some() as u64) << 30)
            | ((self.pivot_ui.calc_item_dialog.is_some() as u64) << 31)
            | ((self.pivot_ui.solve_order_dialog.is_some() as u64) << 32)
            | ((self.pivot_ui.slicer_settings_dialog.is_some() as u64) << 33)
            | ((self.pivot_ui.report_connections_dialog.is_some() as u64) << 34)
            | ((self.pivot_ui.slicer_picker_pivot_id.is_some() as u64) << 35)
            | ((self.chart_studio.active_popover.is_some() as u64) << 36)
            | ((self.chart_studio.wizard.is_some() as u64) << 37)
            | ((self.dialogs.collab_chart_app.chart_edit.is_some() as u64) << 38)
            | ((self.dialogs.collab_chart_app.chart_mgr as u64) << 39)
            | ((self.doc.compare.compare.is_some() as u64) << 40)
            | ((self.dialogs.format.fmt_dlg as u64) << 41)
            | ((self.dialogs.cell_sheet.paste_special as u64) << 42)
            | ((self.dialogs.formula.name_mgr as u64) << 43)
            | ((self.dialogs.page_setup.page_setup_open as u64) << 44)
            | ((self.dialogs.collab_chart_app.members_open as u64) << 45)
            | ((self.dialogs.formula.watch_open as u64) << 46)
            | ((self.dialogs.review.rev_open as u64) << 47)
            | ((self.dialogs.review.a11y_open as u64) << 48)
            | ((self.dialogs.cell_sheet.views_open as u64) << 49)
            | ((self.dialogs.cell_sheet.view_new.is_some() as u64) << 50)
            | ((self.dialogs.cell_sheet.unhide_open as u64) << 51)
            | ((self.dialogs.cell_sheet.sheet_list_open as u64) << 52)
            | ((self.dialogs.cell_sheet.sheet_move_dlg.is_some() as u64) << 53)
            | ((self.dialogs.collab_chart_app.options_dlg_open as u64) << 54)
            | ((self.dialogs.collab_chart_app.about_open as u64) << 55)
            | ((self.dialogs.collab_chart_app.help_open as u64) << 56)
            | ((self.dialogs.collab_chart_app.profile_open as u64) << 57)
            | ((self.app.recovery_pw.is_some() as u64) << 59)
            | ((self.doc.load.show_load_diag as u64) << 60)
            | ((self.dialogs.formula.xlink_dlg as u64) << 61)
            | ((self.dialogs.cell_sheet.cf_mgr as u64) << 62)
            | ((self.dialogs.cell_sheet.cf_quick as u64) << 63);
        mix(bits1);
        let bits2: u64 = (self.dialogs.data.dv_quick as u64)
            | ((self.dialogs.data.dv_edit.is_some() as u64) << 1)
            | (((self.editor.dv_alert.is_some() || self.editor.flash_pending.as_ref().is_some_and(|p| p.ask())) as u64) << 2)
            | ((self.dialogs.cell_sheet.symbol_dlg as u64) << 3)
            | ((self.dialogs.formula.error_dlg as u64) << 4)
            | ((self.dialogs.review.proof_dlg as u64) << 5)
            | ((self.dialogs.formula.ec_options as u64) << 6)
            | ((self.dialogs.review.zh_preview_dlg as u64) << 7)
            | ((self.dialogs.formula.outline_set_dlg as u64) << 8)
            | ((self.dialogs.what_if.goal_dlg as u64) << 9)
            | ((self.dialogs.what_if.solver.is_some() as u64) << 10)
            | ((self.dialogs.what_if.scen_dlg as u64) << 11)
            | ((self.dialogs.what_if.dtable_dlg as u64) << 12)
            | ((self.dialogs.page_setup.hf_dlg as u64) << 13)
            | ((self.dialogs.cell_sheet.zoom_dlg.is_some() as u64) << 14)
            | ((self.dialogs.cell_sheet.size_dlg.is_some() as u64) << 15)
            | ((self.dialogs.note.note_edit.is_some() as u64) << 16)
            | ((self.dialogs.formula.link_dlg.is_some() as u64) << 17)
            | ((self.dialogs.cell_sheet.hyper_dlg.is_some() as u64) << 18)
            | ((self.dialogs.cell_sheet.goto_dlg.is_some() as u64) << 19)
            | ((self.dialogs.cell_sheet.shift_cells_dlg.is_some() as u64) << 20)
            | ((self.dialogs.formula.eval_formula_dlg.is_some() as u64) << 21)
            | ((self.doc.analysis.cross_trace_popup.is_some() as u64) << 22)
            | ((self.dialogs.review.audit_blame_popup.is_some() as u64) << 23)
            | ((self.dialogs.formula.fn_wizard.is_some() as u64) << 24)
            | ((self.dialogs.data.data_dlg.is_some() as u64) << 25)
            | ((self.dialogs.data.sort_warn_dlg.is_some() as u64) << 26)
            | ((self.dialogs.data.dedup_dlg.is_some() as u64) << 27)
            | ((self.dialogs.data.adv_filter_dlg.is_some() as u64) << 28)
            | ((self.dialogs.cell_sheet.spark_dlg.is_some() as u64) << 29)
            | ((self.dialogs.collab_chart_app.tb_dlg.is_some() as u64) << 30)
            | ((self.dialogs.data.fc_dlg.is_some() as u64) << 31)
            | ((self.dialogs.data.st_dlg.is_some() as u64) << 32)
            | ((self.dialogs.data.ff_dlg.is_some() as u64) << 33)
            | ((self.dialogs.data.cs_dlg.is_some() as u64) << 34)
            | ((self.dialogs.security.protect_dlg.is_some() as u64) << 35)
            | (((self.dialogs.security.pw_prompt.is_some()
                || self.dialogs.security.file_passwords.asking(self.doc_uid)) as u64) << 36)
            | ((self.dialogs.security.modify_password_prompt.is_some() as u64) << 37)
            | (((self.dialogs.security.enc_dlg.is_some()
                || self.dialogs.security.file_sharing_dlg.is_some()) as u64) << 38)
            | ((self.dialogs.cell_sheet.rich_dlg.is_some() as u64) << 39)
            | ((self.dialogs.security.resign_dialog.is_some() as u64) << 40)
            | ((self.dialogs.security.native_edit_dialog.is_some() as u64) << 41)
            | ((self.data_tool_modal_open() as u64) << 42)
            | ((self.dialogs.data.csv_dlg.is_some() as u64) << 43)
            | ((self.dialogs.data.csv_export_dlg.is_some() as u64) << 44)
            | ((self.dialogs.collab_chart_app.pic_crop_dlg.is_some() as u64) << 45)
            | ((self.dialogs.collab_chart_app.macro_run_dlg.is_some() as u64) << 46)
            | ((self.dialogs.collab_chart_app.macro_win.is_some() as u64) << 47)
            | ((self.dialogs.cell_sheet.rename_sheet.is_some() as u64) << 48)
            | ((self.dialogs.cell_sheet.fill_series_dlg.is_some() as u64) << 49)
            | ((self.dialogs.cell_sheet.cf_rule_dlg.is_some() as u64) << 50)
            | ((self.workspace.tab_close_confirm.is_some() as u64) << 51)
            | ((self.app.update_ui.dialog_open as u64) << 52)
            | ((self.editor.merge_pending.is_some() as u64) << 53)
            | ((self.dialogs.collab_chart_app.delete_sheet_confirm.is_some() as u64) << 54)
            | ((self.dialogs.collab_chart_app.name_onboarding.is_some() as u64) << 55)
            | ((self.app.status_history_open as u64) << 56)
            | ((self.dialogs.collab_chart_app.macro_result_dlg.is_some() as u64) << 57)
            | ((self.interaction.chart_ctx_menu.is_some() as u64) << 58)
            | ((self.interaction.tb_inline_edit.is_some() as u64) << 59)
            | ((self.interaction.tb_ctx_menu.is_some() as u64) << 60)
            | ((self.interaction.tb_change_picker.is_some() as u64) << 61)
            | ((self.workspace.doc_tab_menu.is_some() as u64) << 62)
            | ((self.chart_studio.template_save_modal.is_some() as u64) << 63);
        mix(bits2);
        let bits3: u64 = (self.print_studio.has_open_image_export_dialog() as u64)
            | ((self.dialogs.data.batch_image_tools.is_some() as u64) << 1)
            | ((self.dialogs.data.cascade_dv_wizard.is_some() as u64) << 2)
            | ((self.dialogs.data.wb_slimmer_dlg.is_some() as u64) << 3)
            | ((self.dialogs.cell_sheet.hyper_confirm_dlg.is_some() as u64) << 4)
            | ((self.dialogs.data.image_viewer.is_some() as u64) << 5)
            | ((self.interaction.pic_ctx_menu.is_some() as u64) << 6);
        mix(bits3);
        mix(self.dialogs.collab_chart_app.embed_prompt.is_some() as u64);
        mix(self
            .app
            .non_ai_sidebar()
            .map_or(0, |slot| slot.fingerprint_code()));
        mix(self.pivot_ui.active_pivot_id.unwrap_or(0));
        mix(self.find.tab as u64);
        mix(self.app.backstage_page as u64);
        mix(self.chrome.keytip_tab.map_or(u64::MAX, |t| t as u64));
        for &b in self.chrome.keytip_prefix.as_bytes() {
            mix(b as u64);
        }
        if let Some((r, c)) = self.interaction.dv_open {
            mix(((r as u64) << 32) | (c as u64));
            mix(self.interaction.dv_hilite as u64);
        }
        h
    }

    fn center_chrome_key(&self) -> CenterChromeKey {
        CenterChromeKey {
            doc_uid: self.doc_uid,
            sheet_idx: self.sheet_idx,
            sel: self.sel,
            sel_end: self.sel_end,
            extra_sel_len: self.doc.view.extra_sel.len(),
            doc_gen: self.doc_gen,
            edit_spot: self.editing.as_ref().map(|e| e.spot),
            edit_mode: self.editing.as_ref().map(|e| e.mode),
            ribbon_tab: self.chrome.ribbon_tab,
            ribbon_collapsed: self.chrome.ribbon_collapsed,
            show_start: self.workspace.show_start,
            show_formulas: self.doc.view.show_formulas,
            backstage: self.app.backstage,
            dialog_modal: self.chrome.dialog_modal,
            canvas_focus: self.interaction.canvas_focus_key(),
            non_ai_sidebar: self.app.non_ai_sidebar(),
            overlay_fp: self.overlay_state_fingerprint(),
        }
    }

}

impl eframe::App for SheetApp {
    /// 背景清屏色：仅当 Win11 Mica 已真实激活且进程视口以透明交换链创建（且非高对比）时返回透明，
    /// 其余情况一律返回不透明面板底色，确保无半透明漏底或 ClearType 退化。
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        let resolved = theme::AppTheme::from_u8(self.app.prefs.theme).resolve();
        let mica_transparent = self.app.prefs.mica_backdrop
            && resolved != theme::AppTheme::HighContrast
            && win_chrome::is_mica_active()
            && win_chrome::is_viewport_transparent();
        if mica_transparent {
            return egui::Rgba::TRANSPARENT.to_array();
        }
        let c = visuals.panel_fill;
        [
            c.r() as f32 / 255.0,
            c.g() as f32 / 255.0,
            c.b() as f32 / 255.0,
            1.0,
        ]
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        frame_pipeline::inject_probe_raw_input(self, ctx, raw_input);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        frame_pipeline::run_frame(self, ctx, _frame.info().cpu_usage);
        if let Some(field) = ui_kit::finish_pick_frame(ctx) {
            self.start_field_pick(ctx, field);
        }
        self.sync_host_overlay_fingerprints();
    }

    #[cfg(feature = "glow")]
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        win_chrome::uninstall_snap_layouts();
    }

    #[cfg(not(feature = "glow"))]
    fn on_exit(&mut self) {
        win_chrome::uninstall_snap_layouts();
    }
}

impl frame_pipeline::FramePipelineHost for SheetApp {
    fn commit_probe_cell(&mut self, r: u32, c: u32, cell: Cell) -> bool {
        use sheetcore::tx::{CellBatchIntent, CellWrite};
        let si = self.sheet_idx;
        let intent = CellBatchIntent::new(si, vec![CellWrite::cell(r, c, cell)]);
        self.execute_cell_batch_edit(intent, "写入单元格", (si, r, c))
            .is_ok_and(|outcome| outcome.entry_id != 0 && self.net.is_some() && self.doc.collab.peer.is_some())
    }

    fn ctx(&self) -> frame_pipeline::FramePipelineRef<'_> {
        frame_pipeline::FramePipelineRef {
            wb: &self.wb,
            sheet_idx: self.sheet_idx,
            sel: self.sel,
            sel_end: self.sel_end,
            doc_gen: self.doc_gen,
            doc_uid: self.doc_uid,
            tasks: &self.tasks,
            net: &self.net,
            doc: &self.doc,
            status: &self.status,
            editing: &self.editing,
            ai: &self.ai,
            workspace: &self.workspace,
            app: &self.app,
            editor: &self.editor,
            find_jobs: &self.find_jobs,
            interaction: &self.interaction,
            chrome: &self.chrome,
            caches: &self.caches,
            probes: &self.probes,
        }
    }

    fn ctx_mut(&mut self) -> frame_pipeline::FramePipelineCtx<'_> {
        frame_pipeline::FramePipelineCtx {
            wb: &mut self.wb,
            undo: &mut self.undo,
            sheet_idx: &mut self.sheet_idx,
            sel: &mut self.sel,
            sel_end: &mut self.sel_end,
            doc_uid: self.doc_uid,
            doc_gen: &mut self.doc_gen,
            tasks: &mut self.tasks,
            net: &self.net,
            doc: &mut self.doc,
            status: &mut self.status,
            editing: &mut self.editing,
            find: &mut self.find,
            ai: &mut self.ai,
            pivot_ui: &mut self.pivot_ui,
            workspace: &mut self.workspace,
            app: &mut self.app,
            editor: &mut self.editor,
            clipboard: &mut self.clipboard,
            interaction: &mut self.interaction,
            chrome: &mut self.chrome,
            dialogs: &mut self.dialogs,
            caches: &mut self.caches,
            probes: &mut self.probes,
        }
    }

    fn open_dropped_workbooks(&mut self, ctx: &egui::Context) { SheetApp::open_dropped_workbooks(self, ctx); }
    fn begin_edit(&mut self, initial: Option<String>) { SheetApp::begin_edit(self, initial); }
    fn switch_sheet_for_ref(&mut self, idx: usize) { SheetApp::switch_sheet_for_ref(self, idx); }
    fn goto_cycle_target(&mut self, sheet: usize, cell: (u32, u32)) {
        if let Err(msg) = self.apply_goto_ranges(Some(sheet), &[(cell, cell)]) {
            self.status = msg;
        }
    }
    fn insert_pick_reference(&mut self, r: u32, c: u32) -> String { SheetApp::insert_pick_reference(self, r, c) }
    fn commit_edit(&mut self, advance: Option<(i32, i32)>) -> bool { SheetApp::commit_edit(self, advance) }
    fn ribbon_action(&mut self, cmd: &str, ctx: &egui::Context) { SheetApp::ribbon_action(self, cmd, ctx); }
    fn open_pivot_grid_filter(&mut self, pivot_id: u64, target: sheetcore::pivot_engine::PivotFilterTarget, pos: egui::Pos2) {
        SheetApp::open_pivot_grid_filter(self, pivot_id, target, pos);
    }
    fn view_axes(&self) -> (std::sync::Arc<sheetcore::layout::Axis>, std::sync::Arc<sheetcore::layout::Axis>) {
        SheetApp::view_axes(self)
    }
    fn run_tb_drag_step(&mut self, start: egui::Pos2, end: egui::Pos2, rects: &[(usize, (f32, f32, f32, f32))], tbs: &[sheetcore::textbox::TextBox]) -> bool {
        if let Some(mut d) = self.tb_drag_begin(start, rects, tbs) {
            self.tb_drag_update(&mut d, end);
            self.tb_drag_end(d);
            true
        } else {
            false
        }
    }
    fn autofit_col(&mut self, ctx: &egui::Context, col: u32) { SheetApp::autofit_col(self, ctx, col); }
    fn autofit_row(&mut self, ctx: &egui::Context, row: u32) { SheetApp::autofit_row(self, ctx, row); }
    fn run_phase1_async_polls(&mut self, ctx: &egui::Context, times: &mut slow_frame::Timings) {
        let t = std::time::Instant::now();
        self.poll_silent_recalc();
        times.calc += t.elapsed();
        self.refresh_diagnostics(ctx);
        if self.app.update_ui.required()
            && (self.app.update_ui.downloading || self.dialogs.note.note_edit.is_some())
            && ctx.input(|i| i.viewport().close_requested())
        {
            // 原地替换期间不能让窗口关闭中断安装线程。
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        } else {
            self.commit_edit_before_close(ctx);
        }
        let t = std::time::Instant::now();
        self.poll_net_frame(ctx);
        times.sync = t.elapsed();
        self.poll_queued_paste();
        let t = std::time::Instant::now();
        self.poll_open();
        times.open = t.elapsed();
        self.poll_reorder();
        self.poll_long_edit();
        self.show_long_edit_progress(ctx);
        self.sync_history();
        self.sync_coord_epoch_side_effects();
        let t = std::time::Instant::now();
        self.poll_save();
        self.poll_audit_async_with_ctx(Some(ctx));
        self.tick_autosave(Some(ctx));
        times.save = t.elapsed();
        let t = std::time::Instant::now();
        self.poll_auto_xlinks(ctx);
        times.links = t.elapsed();
        self.poll_bg_import_and_macro(ctx);
        let t = std::time::Instant::now();
        self.start_silent_recalc(ctx);
        times.calc += t.elapsed();
    }

    fn run_mandatory_update(&mut self, ctx: &egui::Context) -> bool {
        self.update_probe(ctx);
        if !self.app.update_ui.required() {
            return false;
        }
        self.renew_lock_if_needed();
        self.tick_session_monitor(ctx);
        let _ = self.drain_collab_outbox_frame();
        self.poll_bg_panic();
        self.poll_async_ui_jobs();
        if self.ai.busy && self.ai.pending_approval.is_some() {
            self.stop_ai_generation();
        }
        self.poll_ai(ctx);
        self.poll_pivot_model_bg();
        self.poll_parked_pivot_refreshes(ctx);
        self.tick_recovery(ctx);
        self.poll_copy_exports(ctx);
        self.show_my_templates(ctx);
        self.advance_save_and_exit(ctx);
        mandatory_update::expire_unconfirmed_saves(
            self.doc_uid, &mut self.doc.collab, &mut self.doc.load, &mut self.workspace.tabs, &mut self.status,
        );
        ctx.request_repaint_after(std::time::Duration::from_millis(250));

        if self.editing.is_none() || self.editor.dv_alert.is_some() {
            egui::CentralPanel::default().show(ctx, |_| {});
        }
        let style = self.editing.as_ref().map(|_| self.editing_cell_style());
        if self.editor.dv_alert.is_some() {
            self.dv_alert_window(ctx);
        } else if let Some((edit, style)) = self.editing.as_mut().zip(style.as_ref()) {
            match mandatory_update::finish_edit(ctx, edit, style, &self.status) {
                mandatory_update::EditDecision::Confirm => { self.finish_pending_edit(); }
                mandatory_update::EditDecision::Discard => self.cancel_edit(),
                mandatory_update::EditDecision::Wait => {}
            }
        } else if self.dialogs.note.note_edit.is_some() {
            self.note_dialog(ctx);
        } else if self.workbook_draft_window(None).is_some() {
            self.show_workbook_windows(ctx);
            if let Some(id) = self.workbook_draft_window(None) {
                mandatory_update::show_draft_prompt(ctx, id);
            }
        } else if self.dialogs.security.modify_password_prompt.is_some()
            || self.dialogs.security.pw_prompt.is_some()
        {
            self.password_prompt_ui(ctx);
        } else if self.dialogs.security.file_passwords.asking(self.doc_uid) {
            self.file_password_ui(ctx);
        } else if self.dialogs.security.enc_dlg.is_some() {
            self.encrypt_dialog_ui(ctx);
        } else if self.dialogs.security.resign_dialog.is_some() {
            self.draw_resign_dialog(ctx);
        } else if self.workspace.tab_close_confirm.is_some() {
            self.tab_close_confirm_dialog(ctx);
        } else if let Some(idx) =
            (0..self.workspace.tabs.len()).find(|&i| self.tab_has_queued_edits(i))
        {
            if self.workspace.active_tab != idx {
                self.switch_tab(idx);
            }
            mandatory_update::show_queued_edits(ctx, &self.tab_title(idx), |ui| self.show_queued_paste(ui));
        } else {
            // Pending writes that need the owning tab must continue to make progress.
            if !mandatory_update::needs_active_tab(&self.tasks, &self.doc)
                && let Some(idx) = self.workspace.tabs.iter().position(|tab| {
                    matches!(tab, crate::TabSlot::Parked(d) if mandatory_update::needs_active_tab(&d.core.tasks, &d.state))
                })
            {
                self.switch_tab(idx);
            }
            self.update_dialog(ctx);
        }
        true
    }
    fn run_phase2_pre_probe_dialogs(&mut self, ctx: &egui::Context) {
        self.update_field_pick(ctx);
        if self.dialogs.field_pick.is_none() {
            self.dv_dialog(ctx);
            self.hyperlink_dialog(ctx);
        }
        self.xlink_dialog(ctx);
        self.link_dialog(ctx);
        self.fn_wizard_dialog(ctx);
        self.revision_panel(ctx);
        self.draw_audit_dialogs(ctx);
        self.note_dialog(ctx);
        self.csv_export_dialog(ctx);
        self.pic_crop_dialog(ctx);
        self.macro_run_dialog(ctx);
        self.tick_session_monitor(ctx);
        self.poll_open_requests(ctx);
        self.update_window_title(ctx);
        self.filter_dialog(ctx);
        self.dedup_dialog(ctx);
        self.selection_edit_dialog(ctx);
        self.command_palette(ctx);
        self.renew_lock_if_needed();
    }
    fn run_phase2_sc_probes(&mut self, ctx: &egui::Context) {
        self.macro_run_probe();
        self.tabs_probe();
        self.paste_probe();
        self.lock_probe(ctx);
        self.undo_probe();
        self.style_probe();
        self.ribbon_probe(ctx);
        self.struct_probe();
        self.macro_probe();
        self.a_group_probe(ctx);
        self.b5_probe();
        self.b6_probe(ctx);
        self.c2_probe();
        self.b3_probe();
        self.b1_probe();
        self.d3_probe();
        self.b4_probe();
    }
    fn run_phase2_chart_and_find_scan(&mut self, ctx: &egui::Context) {
        self.chart_dialog(ctx);
        if self.dialogs.field_pick.is_none() {
            self.show_wps_data_tools(ctx);
        }
        self.draw_file_sharing_dialog(ctx);
        self.draw_modern_chart_manager(ctx);
        if self.dialogs.field_pick.is_none() {
            self.draw_chart_create_wizard(ctx);
        }
        self.draw_chart_inline_title_modal(ctx);
        self.draw_chart_template_save_modal(ctx);
        self.show_my_templates(ctx);
        self.draw_chart_popover(ctx);
        small_dialogs::workspace_info::poll_compare_load(
            &mut self.doc.compare,
            &mut self.caches,
            &mut self.status,
        );
        self.show_compare_window(ctx);
        self.show_workbook_windows(ctx);
        self.macro_window(ctx);
        // A synchronous find can run again from a dialog. Drain only at the window boundary.
        let _ = self.drain_collab_outbox_frame();
        self.poll_find_scan();
    }
    fn run_phase2_find_and_data_dialogs(&mut self, ctx: &egui::Context) {
        self.poll_navigation(ctx);
        self.find_dialog(ctx);
        self.find_all_window(ctx);
        self.sort_warn_dialog(ctx);
        if self.dialogs.field_pick.is_none() {
            self.data_dialog(ctx);
        }
        self.cf_manager(ctx);
        self.cf_quick_window(ctx);
        self.dv_quick_window(ctx);
        self.draw_batch_image_tools_dialog(ctx);
        self.draw_image_viewer_modal(ctx);
        self.draw_wb_slimmer_dialog(ctx);
        if self.dialogs.field_pick.is_none() {
            self.draw_cascade_dv_wizard(ctx);
        }
    }
    fn run_phase2_post_preview_dialogs_and_pivot_polls(&mut self, ctx: &egui::Context) {
        self.print_preview_window(ctx);
        self.page_setup_dialog(ctx);
        self.members_window(ctx);
        self.refresh_invalid(ctx);
        self.rename_dialog(ctx);
        self.format_dialog(ctx);
        self.rich_dialog(ctx);
        self.paste_special_dialog(ctx);
        self.draw_fill_series_dlg(ctx);
        self.draw_cf_rule_dlg(ctx);
        self.account_window(ctx);
        self.name_onboarding_dialog(ctx);
        self.merge_confirm_dialog(ctx);
        self.embed_prompt_dialog(ctx);
        self.delete_sheet_confirm_dialog(ctx);
        self.about_window(ctx);
        self.help_window(ctx);
        self.tab_close_confirm_dialog(ctx);
        self.poll_bg_panic();
        self.poll_async_ui_jobs();
        if self.clipboard.bg_paste.as_ref().is_some_and(|p| p.is_pending()) {
            ctx.request_repaint_after(std::time::Duration::from_millis(30));
        }
        self.tick_recovery(ctx);
        self.zoom_dialog(ctx);
        self.watch_window(ctx);
        self.header_footer_dialog(ctx);
        self.spark_dialog(ctx);
        self.tb_dialog(ctx);
        self.poll_pivot_model_bg();
        self.poll_parked_pivot_refreshes(ctx);
        self.tick_pivot_auto_refresh_with_ctx(Some(ctx));
        self.sync_pivot_sidebar_selection();
    }
    fn has_active_or_external_pivot_at_sel(&self) -> bool {
        self.active_pivot().is_some() || self.external_pivot_at(self.sel).is_some()
    }
    fn run_phase2_pivot_dialogs(&mut self, ctx: &egui::Context, show_slicers: bool) {
        self.draw_pivot_create_wizard(ctx);
        self.draw_pivot_field_settings_popup(ctx);
        self.draw_pivot_filter_pages(ctx);
        self.draw_pivot_change_source_dialog(ctx);
        self.draw_pivot_options_dialog(ctx);
        self.draw_pivot_calc_field_dialog(ctx);
        self.draw_pivot_calc_item_dialog(ctx);
        self.draw_pivot_solve_order_dialog(ctx);
        self.draw_pivot_slicer_settings_dialog(ctx);
        self.draw_pivot_report_connections_dialog(ctx);
        self.draw_pivot_group_dialog(ctx);
        self.draw_pivot_more_sort_dialog(ctx);
        self.draw_pivot_grid_filter_popup(ctx);
        self.draw_pivot_slicer_picker(ctx);
        if show_slicers {
            self.draw_modern_pivot_slicers(ctx);
        } else {
            self.pivot_ui.finish_slicer_displays();
            self.poll_bg_distinct_items();
            self.pivot_ui.slicer_drag_before = None;
        }
    }
    fn run_phase2_tool_and_overlay_dialogs(&mut self, ctx: &egui::Context) {
        self.poll_flash_fill(ctx);
        if self.dialogs.field_pick.is_none() {
            self.forecast_dialog(ctx);
            self.subtotal_dialog(ctx);
            self.flashfill_dialog(ctx);
            self.consolidate_dialog(ctx);
        }
        self.a11y_window(ctx);
        self.ctx_menu_window(ctx);
        self.view_new_dialog(ctx);
        self.views_window(ctx);
        self.unhide_window(ctx);
        self.sheet_list_window(ctx);
        self.sheet_move_window(ctx);
        self.symbol_window(ctx);
        self.error_window(ctx);
        self.proof_window(ctx);
        self.outline_settings_window(ctx);
        self.zh_preview_window(ctx);
        self.ec_options_window(ctx);
        if self.dialogs.field_pick.is_none() {
            self.goal_window(ctx);
            self.solver_window(ctx);
            self.dtable_window(ctx);
            self.adv_filter_dialog(ctx);
            self.scenario_window(ctx);
            self.name_manager_window(ctx);
        }
        self.protect_dialog(ctx);
        self.load_diag_ui(ctx);
        self.draw_resign_dialog(ctx);
        self.draw_native_edit_dialog(ctx);
        self.csv_dlg_ui(ctx);
        self.csv_job_ui(ctx);
        self.password_prompt_ui(ctx);
        self.encrypt_dialog_ui(ctx);
        self.file_password_ui(ctx);
        self.size_dialog(ctx);
        self.options_dialog(ctx);
        self.shift_cells_dialog(ctx);
        self.eval_formula_dialog(ctx);
        self.draw_cross_trace_popup(ctx);
        self.draw_undo_history_popup(ctx);
        self.draw_status_history_popup(ctx);
        self.color_popup_window(ctx);
        self.dv_alert_window(ctx);
    }

    fn set_zoom(&mut self, zoom: f32) { SheetApp::set_zoom(self, zoom); }
    fn window_resize_edges(&mut self, ctx: &egui::Context) { SheetApp::window_resize_edges(self, ctx); }
    fn draw_wps_title_bar(&mut self, ctx: &egui::Context) { SheetApp::draw_wps_title_bar(self, ctx); }
    fn draw_file_menu(&mut self, ctx: &egui::Context) { SheetApp::draw_file_menu(self, ctx); }
    fn draw_ribbon_tab_file(&mut self, ui: &mut egui::Ui) { ribbon::ui::tab_file(self, ui); }
    fn draw_ribbon_tabs(&mut self, ui: &mut egui::Ui) { ribbon::ui::tabs(self, ui); }
    fn draw_ribbon_body(&mut self, ui: &mut egui::Ui) { ribbon::ui::body(self, ui); }
    fn draw_compact_ribbon_bar(&mut self, ui: &mut egui::Ui) { ribbon::ui::draw_compact_ribbon_bar(self, ui); }
    fn is_delegated_collab_client(&self) -> bool { SheetApp::is_delegated_collab_client(self) }
    fn command_enabled(&self, action: &str) -> bool { SheetApp::command_enabled(self, action) }
    fn command_exec(&mut self, action: &str, ctx: &egui::Context) { SheetApp::command_exec(self, action, ctx); }
    fn toggle_comments_panel(&mut self, ctx: &egui::Context) { SheetApp::toggle_comments_panel(self, ctx); }
    fn toggle_ai_from_ui(&mut self, ctx: &egui::Context) { SheetApp::toggle_ai_from_ui(self, ctx); }
    fn open_firewall_port(&mut self) { SheetApp::open_firewall_port(self); }
    fn matching_defined_name_for_sel(&self) -> Option<String> { SheetApp::matching_defined_name_for_sel(self) }
    fn sel_rect(&self) -> (u32, u32, u32, u32) { SheetApp::sel_rect(self) }
    fn goto_name(&mut self) { SheetApp::goto_name(self); }
    fn goto_name_box_pick(&mut self, pick: frame_pipeline::NameBoxPick) {
        SheetApp::goto_name_box_pick(self, pick);
    }
    fn is_on_edit_origin(&self) -> bool { SheetApp::is_on_edit_origin(self) }
    fn lock_holder(&self, row: u32, col: u32) -> Option<String> { SheetApp::lock_holder(self, row, col) }
    fn format_cell_edit_text(&self, r: u32, c: u32) -> String { SheetApp::format_cell_edit_text(self, r, c) }
    fn focus_edit(&mut self, spot: EditSpot) { SheetApp::focus_edit(self, spot); }
    fn clear_formula_pick_interaction(&mut self) { SheetApp::clear_formula_pick_interaction(self); }
    fn clear_formula_pick_state(&mut self) { SheetApp::clear_formula_pick_state(self); }
    fn ensure_recent_fns(&mut self) { SheetApp::ensure_recent_fns(self); }
    fn recent_fns_slice(&self) -> &[String] { SheetApp::recent_fns_slice(self) }
    fn apply_formula_help_pick_and_sync(&mut self, ctx: &egui::Context, edit_id: egui::Id, help: &formula_edit::FormulaHelp, idx: usize, before_text_edit: bool) {
        SheetApp::apply_formula_help_pick_and_sync(self, ctx, edit_id, help, idx, before_text_edit);
    }
    fn step_formula_point_ref(&mut self, dr: i32, dc: i32, shift: bool, ctrl: bool) { SheetApp::step_formula_point_ref(self, dr, dc, shift, ctrl); }
    fn select_formula_help_arg(&mut self, ctx: &egui::Context, edit_id: egui::Id, arg_idx: usize) { SheetApp::select_formula_help_arg(self, ctx, edit_id, arg_idx); }
    fn commit_edit_fill_selection(&mut self) { SheetApp::commit_edit_fill_selection(self); }
    fn cancel_edit(&mut self) { SheetApp::cancel_edit(self); }
    fn open_fn_wizard(&mut self) { SheetApp::open_fn_wizard(self); }
    fn draw_notice_banner(&mut self, ctx: &egui::Context) { SheetApp::draw_notice_banner(self, ctx); }

    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> { SheetApp::sel_rects(self) }
    fn selection_stats_label_cached(&mut self, ctx: &egui::Context, mask: u8) -> (String, u64) {
        SheetApp::selection_stats_label_cached_with_area(self, ctx, mask)
    }
    fn set_zoom_interactive(&mut self, zoom: f32, ctx: &egui::Context) { SheetApp::set_zoom_interactive(self, zoom, ctx); }
    fn zoom_to_selection(&mut self, ctx: &egui::Context) { self.ribbon_action("ZoomToSelection", ctx); }
    fn toggle_spotlight(&mut self) { SheetApp::toggle_spotlight(self); }
    fn draw_audit_status_pill(&mut self, ui: &mut egui::Ui) { SheetApp::draw_audit_status_pill(self, ui); }
    fn draw_backup_status_pill(&mut self, ui: &mut egui::Ui) { SheetApp::draw_backup_status_pill(self, ui); }
    fn tick_backup_center(&mut self, ctx: &egui::Context) { SheetApp::tick_backup_center(self, ctx); }
    fn draw_backup_center(&mut self, ctx: &egui::Context) { SheetApp::draw_backup_center(self, ctx); }
    fn is_biff8_compat_inplace_open(&self, diag: &sheetcore::xlsx::LoadDiag) -> bool {
        SheetApp::is_biff8_compat_inplace_open(&self.wb, diag)
    }
    fn conflict_drafts_button_label(&self) -> String { SheetApp::conflict_drafts_button_label(self) }
    fn copy_cancelled_offline_drafts_to_clipboard(&mut self) { SheetApp::copy_cancelled_offline_drafts_to_clipboard(self); }
    fn clear_cancelled_offline_drafts(&mut self) { SheetApp::clear_cancelled_offline_drafts(self); }
    fn recalc_all_async(&mut self) { SheetApp::recalc_all_async(self); }
    fn ensure_visible(&mut self) { SheetApp::ensure_visible(self); }
    fn show_queued_paste(&mut self, ui: &mut egui::Ui) { SheetApp::show_queued_paste(self, ui); }
    fn draw_wps_bottom_bar(&mut self, ctx: &egui::Context) { SheetApp::draw_wps_bottom_bar(self, ctx); }
    fn poll_ai(&mut self, ctx: &egui::Context) { SheetApp::poll_ai(self, ctx); }
    fn open_any(&mut self, path: PathBuf) { SheetApp::open_any(self, path); }
    fn recovery_dialog(&mut self, ctx: &egui::Context) { SheetApp::recovery_dialog(self, ctx); }
    fn enforce_sidebar_slots(&mut self) -> bool { SheetApp::enforce_sidebar_slots(self) }
    fn set_canvas_focus(&mut self, focus: app_state::CanvasFocus) { SheetApp::set_canvas_focus(self, focus); }
    fn close_non_ai_sidebar(&mut self, slot: app_state::RightSidebarSlot, reason: app_state::CloseReason) { SheetApp::close_non_ai_sidebar(self, slot, reason); }
    fn draw_version_history_sidebar(&mut self, ctx: &egui::Context) { SheetApp::draw_version_history_sidebar(self, ctx); }
    fn poll_external_pivot_pending(&mut self, ctx: &egui::Context) { SheetApp::poll_external_pivot_pending(self, ctx); }
    fn draw_ai_panel(&mut self, ctx: &egui::Context) { SheetApp::draw_ai_panel(self, ctx); }
    fn draw_comments_panel(&mut self, ctx: &egui::Context) { SheetApp::draw_comments_panel(self, ctx); }
    fn draw_pivot_sidebar(&mut self, ctx: &egui::Context) { SheetApp::draw_pivot_sidebar(self, ctx); }
    fn draw_chart_studio_sidebar(&mut self, ctx: &egui::Context) { SheetApp::draw_chart_studio_sidebar(self, ctx); }
    fn draw_shape_studio_sidebar(&mut self, ctx: &egui::Context) { SheetApp::draw_shape_studio_sidebar(self, ctx); }

    fn has_any_non_grid_overlay(&self) -> bool { SheetApp::has_any_non_grid_overlay(self) }
    fn center_chrome_key(&self) -> CenterChromeKey { SheetApp::center_chrome_key(self) }
    fn handle_command_keys(&mut self, ctx: &egui::Context) -> bool { SheetApp::handle_command_keys(self, ctx) }
    fn home_page(&mut self, ui: &mut egui::Ui) { SheetApp::home_page(self, ui); }
    fn handle_keys(&mut self, ctx: &egui::Context) { SheetApp::handle_keys(self, ctx); }
    fn draw_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) { SheetApp::draw_grid(self, ui, ctx); }
    fn sync_pivot_sidebar_selection(&mut self) { SheetApp::sync_pivot_sidebar_selection(self); }
    fn backstage_ui(&mut self, ctx: &egui::Context) { SheetApp::backstage_ui(self, ctx); }

    fn commit_edit_before_close(&mut self, ctx: &egui::Context) { SheetApp::commit_edit_before_close(self, ctx); }
    fn advance_save_and_exit(&mut self, ctx: &egui::Context) { SheetApp::advance_save_and_exit(self, ctx); }
    fn start_silent_recalc(&mut self, ctx: &egui::Context) { SheetApp::start_silent_recalc(self, ctx); }
    fn recalc_async(&mut self, sheet: Option<usize>) { SheetApp::recalc_async(self, sheet); }
    fn save(&mut self, force_dialog: bool) { SheetApp::save(self, force_dialog); }
}

/// 滚动条扩展选项：支持末尾箭头按需步进外扩，以及拖拽期间的实时行列悬浮提示。
#[derive(Default)]
pub(crate) struct ScrollbarOptions<'a> {
    /// 已在内容边缘时点击右/下箭头允许继续步进到的硬上限（例如 16,384 列 / 1,048,576 行）。
    pub(crate) hard_max: Option<f32>,
    /// 拖拽滑块期间生成实时悬浮提示文本的回调 `(当前滚动像素, 是否处于 Shift 精细模式)`。
    pub(crate) drag_tooltip: Option<&'a mut dyn FnMut(f32, bool) -> String>,
}

/// 滚动条交互结果。
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ScrollbarResult {
    pub(crate) changed: bool,
    pub(crate) dragging: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct ScrollbarDragLatch {
    latched_total: f32,
    anchor_along: f32,
    anchor_thumb_pos: f32,
    last_along: f32,
    shift_active: bool,
}

/// `Shift` 精细拖拽速度缩放因子（1/5 速）。
const SCROLLBAR_FINE_SCRUB_SCALE: f32 = 0.2;

/// 现代极简胶囊滚动条：默认纤细胶囊，悬停时平滑舒展并浮现微弱折线箭头，保留拖拽锁存、窄窗防崩溃与高对比度强可见性。
fn scrollbar(
    ui: &mut egui::Ui,
    id: &str,
    rect: Rect,
    horizontal: bool,
    scroll: &mut f32,
    total: f32,
    view: f32,
) {
    let _ = scrollbar_ex(
        ui,
        id,
        rect,
        horizontal,
        scroll,
        total,
        view,
        ScrollbarOptions::default(),
    );
}

/// 带 `Shift` 1/5 精细拖拽、实时行列浮层提示与边缘箭头按需扩展的现代胶囊滚动条。
pub(crate) fn scrollbar_ex(
    ui: &mut egui::Ui,
    id: &str,
    rect: Rect,
    horizontal: bool,
    scroll: &mut f32,
    total: f32,
    view: f32,
    mut opts: ScrollbarOptions<'_>,
) -> ScrollbarResult {
    if rect.width() < 12.0 || rect.height() < 12.0 {
        return ScrollbarResult::default();
    }
    let sb_id = egui::Id::new(("scrollbar", id));
    let latch_id = sb_id.with("latch_v2");
    let resp = ui.interact(rect, sb_id, Sense::click_and_drag());
    let pal = theme::palette();
    let is_hc = pal.theme == theme::AppTheme::HighContrast;
    let hov_t = ui_kit::anim_hover(ui.ctx(), sb_id.with("sb_hov"), resp.hovered() || resp.dragged());
    let drag_t = ui_kit::anim_hover(ui.ctx(), sb_id.with("sb_drag"), resp.dragged());
    let base_track = if is_hc { pal.header_bg } else { pal.page_bg };
    let track_bg = if is_hc {
        base_track
    } else {
        ui_kit::lerp_color(base_track, pal.hover_on_page, hov_t * 0.45)
    };
    let p = ui.painter();
    p.rect_filled(rect, if horizontal { 6.0 } else { 0.0 }, track_bg);
    if !horizontal && is_hc {
        p.line_segment([rect.left_top(), rect.left_bottom()], Stroke::new(1.0_f32, pal.card_border));
    }
    // 两端微折线箭头：高对比度常亮；常态下低扰弱显，悬停/拖拽时平滑浮现，与 ui_kit::caret 统一 1.25px 折线字重
    let arrow = if horizontal { 14.0 } else { 15.0 };
    let (a1, a2) = if horizontal {
        (
            Rect::from_min_size(rect.min, Vec2::new(arrow, rect.height())),
            Rect::from_min_size(
                egui::pos2(rect.right() - arrow, rect.top()),
                Vec2::new(arrow, rect.height()),
            ),
        )
    } else {
        (
            Rect::from_min_size(rect.min, Vec2::new(rect.width(), arrow)),
            Rect::from_min_size(
                egui::pos2(rect.left(), rect.bottom() - arrow),
                Vec2::new(rect.width(), arrow),
            ),
        )
    };
    let hover_pt = resp.hover_pos();
    for (i, ar) in [a1, a2].iter().enumerate() {
        let btn_hot = !resp.dragged() && hover_pt.is_some_and(|pt| ar.contains(pt));
        let btn_t = ui_kit::anim_hover(ui.ctx(), sb_id.with(("sb_arr", i as u8)), btn_hot);
        if btn_t > 0.01 {
            let pill_bg = ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, btn_t);
            p.rect_filled(ar.shrink(1.5), 3.5, pill_bg);
        }
        let arrow_col = if is_hc {
            if btn_hot { pal.accent } else { pal.text }
        } else {
            let vis_alpha = 0.24 + 0.76 * hov_t;
            let base_fg = ui_kit::lerp_color(track_bg, pal.text_weak, vis_alpha);
            ui_kit::lerp_color(base_fg, pal.text, btn_t)
        };
        let arrow_st = Stroke::new(ui_kit::CARET_STROKE_W, arrow_col);
        let c = ar.center();
        let dir = if i == 0 { -1.0 } else { 1.0 };
        let pts = if horizontal {
            vec![
                egui::pos2(c.x - dir * 1.4, c.y - 2.8),
                egui::pos2(c.x + dir * 1.6, c.y),
                egui::pos2(c.x - dir * 1.4, c.y + 2.8),
            ]
        } else {
            vec![
                egui::pos2(c.x - 2.8, c.y - dir * 1.4),
                egui::pos2(c.x, c.y + dir * 1.6),
                egui::pos2(c.x + 2.8, c.y - dir * 1.4),
            ]
        };
        p.add(egui::Shape::line(pts, arrow_st));
    }
    let inner = if horizontal {
        Rect::from_min_max(
            egui::pos2(a1.right() + 2.0, rect.top()),
            egui::pos2(a2.left() - 2.0, rect.bottom()),
        )
    } else {
        Rect::from_min_max(
            egui::pos2(rect.left(), a1.bottom() + 2.0),
            egui::pos2(rect.right(), a2.top() - 2.0),
        )
    };
    let span = if horizontal { inner.width() } else { inner.height() };
    if span <= 8.0 {
        return ScrollbarResult::default();
    }
    // 拖拽期间锁存按下时的 `total`（防止滑块在往返拖拽中因外部总长回缩而反向漂移）
    let eff_total = if resp.dragged() && !resp.drag_started() {
        ui.ctx()
            .data(|d| d.get_temp::<ScrollbarDragLatch>(latch_id))
            .map(|l| l.latched_total)
            .unwrap_or(total)
    } else {
        total
    };
    let max_scroll = (eff_total - view).max(0.0);
    let frac = (view / eff_total.max(1.0)).clamp(0.0, 1.0);
    // 窄窗口下 span 可能小于 24：clamp(24.0, span) 会 min>max panic（QA-05.2 在 960×600@1.5 抓到）
    let thumb_len = if span <= 24.0 {
        span
    } else {
        (span * frac).max(24.0).min(span)
    };
    let cross_max = (if horizontal { inner.height() } else { inner.width() } - 2.0).max(4.0);
    let (rest_thick, hov_thick) = if is_hc { (7.0_f32, 9.0_f32) } else { (4.5_f32, 8.0_f32) };
    let thick = egui::lerp(rest_thick..=hov_thick, hov_t).min(cross_max);
    let base = if horizontal { inner.left() } else { inner.top() };
    let travel = (span - thumb_len).max(0.0);
    let denom = travel.max(1.0);
    let make_thumb = |scroll_val: f32| -> (f32, Rect) {
        let cur_t = if max_scroll > 0.0 {
            (scroll_val / max_scroll).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let p_along = base + cur_t * travel;
        let r = if horizontal {
            Rect::from_min_size(
                egui::pos2(p_along, inner.center().y - thick * 0.5),
                Vec2::new(thumb_len, thick),
            )
        } else {
            Rect::from_min_size(
                egui::pos2(inner.center().x - thick * 0.5, p_along),
                Vec2::new(thick, thumb_len),
            )
        };
        (p_along, r)
    };
    let (pos, mut thumb) = make_thumb(*scroll);
    let mut changed = false;
    let shift_now = ui.ctx().input(|i| i.modifiers.shift);

    if resp.drag_started() {
        let press = ui
            .ctx()
            .input(|i| i.pointer.press_origin())
            .or_else(|| resp.interact_pointer_pos());
        let press_along = press
            .map(|pt| if horizontal { pt.x } else { pt.y })
            .unwrap_or(pos + thumb_len * 0.5);
        let start_thumb_pos = if press_along >= pos && press_along <= pos + thumb_len {
            pos
        } else {
            (press_along - thumb_len * 0.5).clamp(base, base + travel)
        };
        let latch = ScrollbarDragLatch {
            latched_total: total,
            anchor_along: press_along,
            anchor_thumb_pos: start_thumb_pos,
            last_along: press_along,
            shift_active: shift_now,
        };
        ui.ctx().data_mut(|d| d.insert_temp(latch_id, latch));
    }
    if resp.dragged() {
        if let Some(pt) = resp.interact_pointer_pos() {
            let along = if horizontal { pt.x } else { pt.y };
            let mut latch = ui
                .ctx()
                .data(|d| d.get_temp::<ScrollbarDragLatch>(latch_id))
                .unwrap_or(ScrollbarDragLatch {
                    latched_total: eff_total,
                    anchor_along: along,
                    anchor_thumb_pos: pos,
                    last_along: along,
                    shift_active: shift_now,
                });
            if shift_now != latch.shift_active {
                let old_scale = if latch.shift_active {
                    SCROLLBAR_FINE_SCRUB_SCALE
                } else {
                    1.0
                };
                let cur_thumb = (latch.anchor_thumb_pos
                    + (latch.last_along - latch.anchor_along) * old_scale)
                    .clamp(base, base + travel);
                latch.anchor_along = latch.last_along;
                latch.anchor_thumb_pos = cur_thumb;
                latch.shift_active = shift_now;
            }
            let scale = if latch.shift_active {
                SCROLLBAR_FINE_SCRUB_SCALE
            } else {
                1.0
            };
            let raw_thumb = latch.anchor_thumb_pos + (along - latch.anchor_along) * scale;
            latch.last_along = along;
            ui.ctx().data_mut(|d| d.insert_temp(latch_id, latch));
            let new_t = ((raw_thumb - base) / denom).clamp(0.0, 1.0);
            let next_scroll = new_t * max_scroll;
            if (next_scroll - *scroll).abs() > 1e-4 {
                changed = true;
            }
            *scroll = next_scroll;
            thumb = make_thumb(*scroll).1;
        }
    } else {
        if resp.drag_stopped() {
            ui.ctx()
                .data_mut(|d| d.remove_temp::<ScrollbarDragLatch>(latch_id));
        }
        if resp.clicked() {
            if let Some(pt) = resp.interact_pointer_pos() {
                let step = if horizontal { 144.0 } else { 57.0 };
                let prev = *scroll;
                if a1.contains(pt) {
                    *scroll = (*scroll - step).max(0.0);
                } else if a2.contains(pt) {
                    let limit = if *scroll >= max_scroll - 1.0 {
                        opts.hard_max.unwrap_or(max_scroll).max(max_scroll)
                    } else {
                        max_scroll
                    };
                    *scroll = (*scroll + step).min(limit);
                } else {
                    let along = if horizontal { pt.x } else { pt.y };
                    let click_t = ((along - base - thumb_len / 2.0) / denom).clamp(0.0, 1.0);
                    *scroll = click_t * max_scroll;
                }
                if (*scroll - prev).abs() > 1e-4 {
                    changed = true;
                }
                thumb = make_thumb(*scroll).1;
            }
        }
    }

    let thumb_hot = hover_pt.is_some_and(|pt| thumb.expand(2.5).contains(pt));
    let thumb_hov_t = ui_kit::anim_hover(ui.ctx(), sb_id.with("sb_thumb_hov"), thumb_hot);
    let thumb_col = if is_hc {
        if resp.dragged() {
            pal.accent
        } else if thumb_hot {
            pal.text
        } else {
            pal.text_weak
        }
    } else {
        let rest_col = ui_kit::lerp_color(track_bg, pal.text_muted, 0.62);
        let track_hov_col = ui_kit::lerp_color(rest_col, pal.text_muted, hov_t);
        let direct_hov_col = ui_kit::lerp_color(track_hov_col, pal.text_weak, thumb_hov_t);
        ui_kit::lerp_color(direct_hov_col, pal.accent, drag_t)
    };
    let thumb_r = thick * 0.5;
    p.rect_filled(thumb, thumb_r, thumb_col);
    if is_hc {
        p.rect_stroke(
            thumb,
            thumb_r,
            Stroke::new(1.0_f32, if resp.dragged() { pal.accent } else { pal.text }),
            egui::StrokeKind::Inside,
        );
    }

    if resp.dragged()
        && let Some(tooltip_fn) = opts.drag_tooltip.as_deref_mut()
    {
        let label = tooltip_fn(*scroll, shift_now);
        grid::scroll_bounds::paint_scrollbar_drag_tooltip(
            ui.ctx(),
            sb_id,
            horizontal,
            rect,
            thumb,
            &label,
        );
    }

    ScrollbarResult {
        changed,
        dragging: resp.dragged(),
    }
}

/// 按实际字形宽度省略，确保长标签不越过列边界。
fn paint_fitted_label(p: &egui::Painter, rect: Rect, text: &str, font: FontId, color: Color32) {
    if rect.width() <= 0.0 {
        return;
    }
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width());
    let galley = p.layout_job(job);
    let top = egui::pos2(rect.left(), rect.center().y - galley.size().y * 0.5);
    p.with_clip_rect(rect.intersect(p.clip_rect())).galley(top, galley, color);
}

impl find_replace::FindReplaceHost for SheetApp {
    fn ctx_mut(&mut self) -> find_replace::FindReplaceCtx<'_> {
        find_replace::FindReplaceCtx {
            wb: &mut self.wb,
            sheet_idx: self.sheet_idx,
            sel: self.sel,
            find: &mut self.find,
            status: &mut self.status,
            has_net: self.net.is_some(),
        }
    }

    fn plan_single_replace(
        &self,
        sheet: usize,
        r: u32,
        c: u32,
    ) -> find_navigation::SingleReplacePlan {
        SheetApp::plan_single_replace(self, sheet, r, c)
    }

    fn find_next(&mut self, backwards: bool) {
        SheetApp::find_next(self, backwards);
    }

    fn write_preflight_on(&mut self, sheet: usize, keys: &[(u32, u32)], action: &str) -> bool {
        if keys.is_empty() {
            return SheetApp::write_preflight_on(self, sheet, keys, action);
        }
        let mut req = tx_exec::AccessRequirements::for_sheet(sheet);
        req.content_cells.extend_from_slice(keys);
        self.preflight_access(&req, action).is_ok()
    }

    fn comment_write_preflight_on(
        &mut self,
        sheet: usize,
        keys: &[(u32, u32)],
        action: &str,
    ) -> bool {
        SheetApp::preflight_comment_write_on(self, sheet, keys, action)
    }

    fn execute_single_replace(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        new_cell: sheetcore::Cell,
        new_style: Option<u16>,
    ) -> Result<bool, sheetcore::tx::TxError> {
        SheetApp::execute_single_replace_tx(self, sheet, r, c, new_cell, new_style)
    }

    fn start_replace_scan(&mut self) {
        SheetApp::start_replace_scan(self);
    }

    fn replace_comment_text_at(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        needle: &str,
        replace: &str,
        whole_cell: bool,
        match_case: bool,
    ) -> Result<bool, String> {
        SheetApp::replace_comment_text_at(self, sheet, r, c, needle, replace, whole_cell, match_case)
    }

    fn replace_all_comments_with_opts(&mut self) -> usize {
        SheetApp::replace_all_comments_with_opts(self)
    }

    fn thread_change_allowed(&mut self, needed: bool) -> bool {
        SheetApp::thread_change_allowed(self, needed)
    }

    fn validate_thread_limits(
        &self,
        total_entries: usize,
        texts: &[&str],
        authors: &[&str],
    ) -> Result<(), String> {
        SheetApp::validate_thread_limits(total_entries, texts, authors)
    }

    fn submit_comment_replacement(&mut self, change: find_replace::CommentReplacement) -> bool {
        self.commit_comment_replacement(change)
    }
}

fn zoom_step_button(ui: &mut egui::Ui, increase: bool, enabled: bool) -> egui::Response {
    ui_kit::zoom_step_btn(ui, increase, enabled, if increase { i18n::pick("放大", "Zoom In") } else { i18n::pick("缩小", "Zoom Out") })
}

fn zoom_bar(ui: &mut egui::Ui, zoom: &mut f32) -> bool {
    ui_kit::vector_zoom_slider(ui, "status_zoom_slider", zoom, 96.0, i18n::pick("工作表缩放百分比", "Zoom percentage"))
}

/// 绝对路径，并且去掉 Windows 的 `\?\` 前缀（`canonicalize` 会加，加了就和盘符根对不上）
fn plain_path(p: &std::path::Path) -> std::path::PathBuf {
    // 共享盘可能没有响应，只按文字补成绝对路径
    if !recent::is_on_local_disk(p) {
        return std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    }
    let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = c.to_string_lossy();
    if let Some(rest) = s.strip_prefix("\\\\?\\") {
        return std::path::PathBuf::from(rest);
    }
    c
}

impl small_dialogs::cell_sheet::CellSheetHost for SheetApp {
    fn send_ordered_sheet_meta(&mut self, si: usize, kind: sheetcore::sync::SheetMetaKind) -> bool {
        SheetApp::send_ordered_sheet_meta(self, si, kind)
    }

    fn ctx_mut(&mut self) -> small_dialogs::cell_sheet::CellSheetCtx<'_> {
        small_dialogs::cell_sheet::CellSheetCtx {
            wb: &mut self.wb,
            sheet_idx: &mut self.sheet_idx,
            doc_uid: self.doc_uid,
            doc_gen: &mut self.doc_gen,
            sel: &mut self.sel,
            sel_end: &mut self.sel_end,
            status: &mut self.status,
            editing_active: self.editing.is_some(),
            dv_open: &mut self.interaction.dv_open,
            cell_sheet: &mut self.dialogs.cell_sheet,
            data_dlg: &mut self.dialogs.data,
            formula_dlg: &mut self.dialogs.formula,
            view: &mut self.doc.view,
            analysis: &mut self.doc.analysis,
            collab: &mut self.doc.collab,
            caches: &mut self.caches,
            tabs: &self.workspace.tabs,
            active_tab: self.workspace.active_tab,
            net: self.net.as_ref(),
        }
    }
    fn sel_rect(&self) -> (u32, u32, u32, u32) {
        SheetApp::sel_rect(self)
    }
    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> {
        SheetApp::sel_rects(self)
    }
    fn edit_blocked(&mut self) -> bool {
        SheetApp::edit_blocked(self)
    }
    fn prot_denied(&mut self, op: sheetcore::protection::ProtOp, label: &str) -> bool {
        SheetApp::prot_denied(self, op, label)
    }
    fn write_preflight(&mut self, keys: &[(u32, u32)], label: &str) -> bool {
        SheetApp::write_preflight(self, keys, label)
    }
    fn commit_hyperlinks(
        &mut self,
        at: (usize, u32, u32),
        text: Option<String>,
        links: Vec<((u32, u32), Option<sheetcore::hyperlinks::Hyperlink>)>,
        label: &str,
    ) -> Option<crate::tx_exec::ValuesBatchOutcome> {
        SheetApp::commit_hyperlinks(self, at, text, links, label)
    }
    fn commit_meta_tx(
        &mut self,
        label: &str,
        anchor: (usize, u32, u32),
        edit: sheetcore::undo::MetaEdit,
        recalc: sheetcore::tx::RecalcScope,
        clear_grid_press: bool,
        broadcast_keys: Vec<(usize, sheetcore::sync::SheetMetaKind)>,
    ) {
        SheetApp::commit_meta_tx(
            self,
            label,
            anchor,
            edit,
            recalc,
            clear_grid_press,
            broadcast_keys,
        );
    }
    fn recalc_and_broadcast(&mut self, keys: &[(usize, u32, u32)]) {
        SheetApp::recalc_and_broadcast(self, keys);
    }
    fn room_paste_original(&self, carry: bool) -> Option<Workbook> {
        SheetApp::room_paste_original(self, carry)
    }
    fn submit_room_paste(&mut self, original: Workbook, values_only: bool, carry: bool) -> bool {
        SheetApp::submit_room_paste(self, original, values_only, carry)
    }
    fn ensure_visible(&mut self) {
        SheetApp::ensure_visible(self);
    }
    fn sel_blocked_on(&self, sheet: usize, r: u32, c: u32) -> bool {
        SheetApp::sel_blocked_on(self, sheet, r, c)
    }
    fn apply_selection_span(&mut self, anchor: (u32, u32), target: (u32, u32)) -> bool {
        SheetApp::apply_selection_span(self, anchor, target, false)
    }
    fn block_selection(&mut self) {
        SheetApp::block_selection(self);
    }
    fn switch_sheet_view(&mut self, idx: usize) -> bool {
        SheetApp::switch_sheet_view(self, idx)
    }
    fn auto_outline(&mut self) {
        SheetApp::auto_outline(self);
    }
    fn clear_outline(&mut self) {
        SheetApp::clear_outline(self);
    }
    fn insert_symbol(&mut self, ch: char) -> bool {
        SheetApp::insert_symbol(self, ch)
    }
    fn shift_cells(&mut self, insert: bool, right_or_left: bool) {
        SheetApp::shift_cells(self, insert, right_or_left);
    }
    fn structural(&mut self, op: sheetcore::structural::Structural) {
        SheetApp::structural(self, op);
    }
    fn delete_rows_range(&mut self, r1: u32, r2: u32) {
        SheetApp::delete_rows_range(self, r1, r2);
    }
    fn move_sheet_to(&mut self, from: usize, target: usize) -> bool {
        SheetApp::move_sheet_to(self, from, target)
    }
    fn copy_sheet_to(&mut self, from: usize, target: usize) -> bool {
        SheetApp::copy_sheet_to(self, from, target)
    }
    fn transfer_sheet_to_workbook(&mut self, from: usize, target_doc: usize, copy: bool) -> bool {
        SheetApp::transfer_sheet_to_workbook(self, from, target_doc, copy)
    }
    fn unhide_sheet(&mut self, idx: usize) -> bool {
        SheetApp::unhide_sheet(self, idx)
    }
    fn activate_sheet_tab(&mut self, idx: usize) -> bool {
        SheetApp::activate_sheet_tab(self, idx)
    }
    fn set_zoom(&mut self, zoom: f32) {
        SheetApp::set_zoom(self, zoom);
    }
    fn set_cols_hidden_undoable(&mut self, lo: u32, hi: u32, hide: bool) {
        SheetApp::set_cols_hidden_undoable(self, lo, hi, hide);
    }
    fn set_rows_hidden_undoable(&mut self, lo: u32, hi: u32, hide: bool) {
        SheetApp::set_rows_hidden_undoable(self, lo, hi, hide);
    }
    fn only_shared_cell_edits(&self) -> bool {
        SheetApp::only_shared_cell_edits(self)
    }
    fn is_delegated_collab_client(&self) -> bool {
        SheetApp::is_delegated_collab_client(self)
    }
    fn sheet_layout_is_synced(&self, si: usize) -> bool {
        SheetApp::sheet_layout_is_synced(self, self.wb.sheet(si))
    }
    fn mark_sheet_layout_synced(&mut self, si: usize, layout_was_clean_or_synced: bool) {
        SheetApp::mark_sheet_layout_synced(self, si, layout_was_clean_or_synced);
    }
    fn add_cf(&mut self, kind: sheetcore::cf::CfKind) {
        SheetApp::add_cf(self, kind);
    }
    fn add_cf_with_dxf(&mut self, want: sheetcore::cf::Dxf, kind: sheetcore::cf::CfKind) {
        SheetApp::add_cf_with_dxf(self, want, kind);
    }
    fn open_cf_new_rule_dlg(&mut self) {
        SheetApp::open_cf_new_rule_dlg(self);
    }
    fn clear_cf(&mut self) {
        let _ = SheetApp::clear_cf(self);
    }
    fn show_invalid(&mut self, ctx: &egui::Context) {
        SheetApp::show_invalid(self, ctx);
    }
    fn pick_excel_multiselect_copy_path(&mut self) -> Option<PathBuf> {
        SheetApp::pick_excel_multiselect_copy_path(self)
    }
    fn start_excel_multiselect_copy(&mut self, path: PathBuf) {
        SheetApp::start_excel_multiselect_copy(self, path);
    }
    fn clear_dv_in_sel(&mut self) {
        SheetApp::clear_dv_in_sel(self);
    }
    fn open_cascade_dv_wizard(&mut self) {
        SheetApp::open_cascade_dv_wizard(self);
    }
    fn replace_validation_rules(
        &mut self,
        rects: &[(u32, u32, u32, u32)],
        rule: Option<sheetcore::dv::DataValidation>,
        source: Option<&sheetcore::dv::DataValidation>,
    ) -> bool {
        if let Some(source) = source {
            SheetApp::replace_dialog_validation_rules(self, rects, rule, source)
        } else {
            SheetApp::replace_validation_rules(self, rects, rule)
        }
    }
    fn set_sheet_name(&mut self, idx: usize, name: &str) -> bool {
        SheetApp::set_sheet_name(self, idx, name)
    }
    fn commit_peer_eq_meta(
        &mut self,
        sheet: usize,
        label: &str,
        kind: sheetcore::sync::SheetMetaKind,
    ) -> Result<bool, String> {
        SheetApp::commit_peer_eq_meta(self, sheet, label, kind)
    }
    fn top_undo_id(&self) -> Option<u64> {
        self.undo.top_undo_id()
    }
    fn visibility_scope_for_sheet(&self, sheet: usize) -> sheetcore::tx::RecalcScope {
        SheetApp::visibility_scope_for_sheet(self, sheet)
    }
    fn sync_wrap_rows_for_cols(&mut self, cols: &[u32], attach_to_undo: Option<u64>) {
        SheetApp::sync_wrap_rows_for_cols(self, cols, None, attach_to_undo);
    }
}

impl small_dialogs::what_if_formula::WhatIfFormulaHost for SheetApp {
    fn ctx_mut(&mut self) -> small_dialogs::what_if_formula::WhatIfFormulaCtx<'_> {
        small_dialogs::what_if_formula::WhatIfFormulaCtx {
            wb: &mut self.wb,
            sheet_idx: &mut self.sheet_idx,
            doc_uid: self.doc_uid,
            wb_epoch: self.workspace.wb_epoch,
            doc_gen: &mut self.doc_gen,
            sel: &mut self.sel,
            sel_end: &mut self.sel_end,
            status: &mut self.status,
            calc: &mut self.doc.calc,
            view: &mut self.doc.view,
            analysis: &mut self.doc.analysis,
            formula_dlg: &mut self.dialogs.formula,
            what_if: &mut self.dialogs.what_if,
            has_net: self.net.is_some(),
        }
    }
    fn sel_rect(&self) -> (u32, u32, u32, u32) {
        SheetApp::sel_rect(self)
    }
    fn cell_in_any_pivot(&self, sheet: usize, r: u32, c: u32) -> bool {
        SheetApp::cell_in_any_pivot(self, sheet, r, c)
    }
    fn is_editing(&self) -> bool {
        self.editing.is_some()
    }
    fn commit_edit(&mut self) {
        SheetApp::commit_edit(self, None);
    }
    fn write_preflight(&mut self, keys: &[(u32, u32)], label: &str) -> bool {
        SheetApp::write_preflight(self, keys, label)
    }
    fn write_preflight_on(&mut self, sheet: usize, keys: &[(u32, u32)], label: &str) -> bool {
        SheetApp::write_preflight_on(self, sheet, keys, label)
    }
    fn write_preflight_op(
        &mut self,
        keys: &[(u32, u32)],
        label: &str,
        op: sheetcore::protection::ProtOp,
    ) -> bool {
        SheetApp::write_preflight_op(self, keys, label, op)
    }
    fn commit_goal_seek_value(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        val: f64,
        label: &str,
    ) -> Result<bool, String> {
        let intent = sheetcore::tx::CellBatchIntent::new(
            sheet,
            vec![sheetcore::tx::CellWrite::cell(
                r,
                c,
                sheetcore::model::Cell {
                    value: sheetcore::model::Value::Number(val),
                    formula: None,
                },
            )],
        );
        self.execute_cell_batch_edit(intent, label, (sheet, r, c))
            .map(|_| true)
            .map_err(|_| self.status.clone())
    }
    fn rect_sel_blocked_on(&self, sheet: usize, a: (u32, u32), b: (u32, u32)) -> bool {
        SheetApp::rect_sel_blocked_on(self, sheet, a, b)
    }
    fn apply_selection_span(&mut self, anchor: (u32, u32), target: (u32, u32)) -> bool {
        SheetApp::apply_selection_span(self, anchor, target, false)
    }
    fn block_selection(&mut self) {
        SheetApp::block_selection(self);
    }
    fn txn_begin(&self, keys: &[(u32, u32)]) -> Vec<sheetcore::undo::CellDelta> {
        SheetApp::txn_begin(self, keys)
    }
    fn record_deltas(&mut self, label: &str, deltas: Vec<sheetcore::undo::CellDelta>) {
        SheetApp::record_deltas(self, label, deltas);
    }
    fn recalc_and_broadcast(&mut self, keys: &[(usize, u32, u32)]) {
        SheetApp::recalc_and_broadcast(self, keys);
    }
    fn switch_sheet_view(&mut self, idx: usize) -> bool {
        SheetApp::switch_sheet_view(self, idx)
    }
    fn ensure_visible(&mut self) {
        SheetApp::ensure_visible(self);
    }
    fn valid_defined_name_and_refers(&self, name: &str, refers: &str) -> bool {
        Self::valid_defined_name(name) && self.valid_name_refers(refers)
    }
    fn submit_defined_name_intent(
        &mut self,
        intent: sheetcore::tx::DefinedNameIntent,
        label: &str,
        focus: (usize, u32, u32),
    ) -> Result<bool, sheetcore::tx::TxError> {
        SheetApp::submit_defined_name_intent(self, intent, label, focus)
    }
    fn can_change_sheets(&mut self) -> bool {
        SheetApp::can_change_sheets(self)
    }
    fn append_sheet_tab(
        &mut self,
        sheet: sheetcore::model::Sheet,
        label: &str,
        focus: (usize, u32, u32),
    ) -> Result<bool, String> {
        let was_collab = self.net.is_some();
        let intent = sheetcore::tx::TxIntent::from_sheet_tab(
            sheetcore::tx::SheetTabIntent::Append { sheet: Box::new(sheet) },
        );
        self.execute_local_tx(intent, Some(label.to_owned()), focus)
            .map_err(|_| {
                if !was_collab {
                    self.status = crate::i18n::pick("新建工作表失败", "Failed to create sheet").into();
                }
                self.status.clone()
            })?;
        Ok(!was_collab)
    }
    fn commit_peer_eq_meta(
        &mut self,
        sheet: usize,
        label: &str,
        kind: sheetcore::sync::SheetMetaKind,
    ) -> Result<bool, String> {
        SheetApp::commit_peer_eq_meta(self, sheet, label, kind)
    }
    fn fresh_deps_for_worker(&mut self) -> Option<std::sync::Arc<sheetcore::formula::deps::Deps>> {
        crate::recalc_sched::fresh_deps_for_worker(self)
    }
    fn execute_data_table_tx(
        &mut self,
        sheet: usize,
        out_rect: (u32, u32, u32, u32),
        cells: Vec<((u32, u32), sheetcore::model::Cell)>,
        label: &str,
    ) -> Result<bool, String> {
        SheetApp::execute_data_table_tx(self, sheet, out_rect, cells, label)
    }
}

impl small_dialogs::review_security::ReviewSecurityHost for SheetApp {
    fn ctx_mut(&mut self) -> small_dialogs::review_security::ReviewSecurityCtx<'_> {
        small_dialogs::review_security::ReviewSecurityCtx {
            wb: &mut self.wb,
            sheet_idx: &mut self.sheet_idx,
            doc_uid: self.doc_uid,
            doc_gen: &mut self.doc_gen,
            sel: &mut self.sel,
            sel_end: &mut self.sel_end,
            status: &mut self.status,
            review: &mut self.dialogs.review,
            formula_dlg: &mut self.dialogs.formula,
            security: &mut self.dialogs.security,
            ec: &mut self.app.ec,
            prefs: &mut self.app.prefs,
            caches: &mut self.caches,
            error_badge_open: &mut self.chrome.error_badge_open,
            last_edit: &mut self.tasks.last_edit,
            range_grants: &mut self.doc.analysis.range_grants,
            rev: &self.doc.audit.rev,
        }
    }
    fn sel_rect(&self) -> (u32, u32, u32, u32) {
        SheetApp::sel_rect(self)
    }
    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> {
        SheetApp::sel_rects(self)
    }
    fn visible_rects_for_filter(&self, rects: &[(u32, u32, u32, u32)]) -> Vec<(u32, u32, u32, u32)> {
        SheetApp::visible_rects_for_filter(self, rects)
    }
    fn focus_error_cell(&mut self, row: u32, col: u32) {
        let target = (row, col);
        if self.apply_selection_span(target, target, false) {
            self.doc.view.extra_sel.clear();
            self.ensure_visible();
        }
    }
    fn trim_error_whitespace(&mut self) -> bool {
        self.trim_selected_error_whitespace()
    }
    fn edit_blocked(&mut self) -> bool {
        SheetApp::edit_blocked(self)
    }
    fn edit_blocked_non_lock(&mut self) -> bool {
        SheetApp::edit_blocked_non_lock(self)
    }
    fn write_preflight(&mut self, keys: &[(u32, u32)], label: &str) -> bool {
        SheetApp::write_preflight(self, keys, label)
    }
    fn write_preflight_on(&mut self, sheet: usize, keys: &[(u32, u32)], label: &str) -> bool {
        SheetApp::write_preflight_on(self, sheet, keys, label)
    }
    fn write_preflight_on_op(
        &mut self,
        sheet: usize,
        keys: &[(u32, u32)],
        label: &str,
        op: sheetcore::protection::ProtOp,
    ) -> bool {
        SheetApp::write_preflight_on_op(self, sheet, keys, label, Some(op))
    }
    fn is_cell_locked_on(&self, sheet: usize, r: u32, c: u32) -> bool {
        self.wb
            .sheets
            .get(sheet)
            .and_then(|s| s.protection.as_ref())
            .is_some_and(|p| p.sheet)
            && SheetApp::cell_locked_on(self, sheet, r, c)
    }
    fn sel_blocked_on(&self, sheet: usize, r: u32, c: u32) -> bool {
        SheetApp::sel_blocked_on(self, sheet, r, c)
    }
    fn block_selection(&mut self) {
        SheetApp::block_selection(self);
    }
    fn execute_sheet_batches(
        &mut self,
        batches: Vec<sheetcore::tx::CellBatchIntent>,
        label: &str,
        focus: (usize, u32, u32),
    ) -> Result<bool, String> {
        match self.prepare_sheet_batches(batches, label) {
            Ok(Some(prepared)) => self
                .commit_sheet_batches(prepared, label, focus)
                .map(|_| true)
                .map_err(|_| self.status.clone()),
            Ok(None) => Ok(false),
            Err(_) => Err(self.status.clone()),
        }
    }
    fn keys_overlap_any_pivot(&self, sheet: usize, keys: &[(u32, u32)]) -> bool {
        SheetApp::keys_overlap_any_pivot(self, sheet, keys)
    }
    fn cell_in_any_pivot(&self, sheet: usize, r: u32, c: u32) -> bool {
        SheetApp::cell_in_any_pivot(self, sheet, r, c)
    }
    fn txn_begin(&self, keys: &[(u32, u32)]) -> Vec<sheetcore::undo::CellDelta> {
        SheetApp::txn_begin(self, keys)
    }
    fn txn_end(&mut self, label: &str, before: Vec<sheetcore::undo::CellDelta>) {
        SheetApp::txn_end(self, label, before);
    }
    fn broadcast_style(&mut self, sheet: usize, items: Vec<(u32, u32, sheetcore::style::CellStyle)>) {
        let _ = self.enqueue_collab_styles(sheet, items);
    }
    fn recalc_and_broadcast(&mut self, keys: &[(usize, u32, u32)]) {
        SheetApp::recalc_and_broadcast(self, keys);
    }
    fn fast_recalc_cells(&mut self, keys: &[(usize, u32, u32)]) {
        SheetApp::fast_recalc_cells(self, keys);
    }
    fn ensure_visible(&mut self) {
        SheetApp::ensure_visible(self);
    }
    fn switch_sheet_view(&mut self, idx: usize) -> bool {
        SheetApp::switch_sheet_view(self, idx)
    }
    fn range_edit_allowed(
        &self,
        identity: u64,
        pr: &sheetcore::protection::ProtectedRange,
    ) -> bool {
        SheetApp::range_edit_allowed(self, identity, pr)
    }
    fn draw_unified_audit_panel(
        &mut self,
        ui: &mut egui::Ui,
        jump: &mut Option<(String, u32, u32)>,
        revert: &mut Option<(usize, sheetcore::revision::RevisionKey)>,
    ) {
        SheetApp::draw_unified_audit_panel(self, ui, jump, revert);
    }
    fn finish_revision_revert(&mut self) {
        self.app.revision_writer.flush();
    }
    fn commit_peer_eq_meta(
        &mut self,
        sheet: usize,
        label: &str,
        kind: sheetcore::sync::SheetMetaKind,
    ) -> Result<bool, String> {
        SheetApp::commit_peer_eq_meta(self, sheet, label, kind)
    }
    fn request_protected_range_unlock(
        &mut self,
        sheet: usize,
        title: &str,
        password: &str,
    ) -> Result<bool, String> {
        SheetApp::request_protected_range_unlock(self, sheet, title, password)
    }
}

impl small_dialogs::workspace_info::CompareWindowHost for SheetApp {
    fn compare_ctx_mut(&mut self) -> small_dialogs::workspace_info::CompareWindowCtx<'_> {
        small_dialogs::workspace_info::CompareWindowCtx {
            wb: &mut self.wb,
            sheet_idx: &mut self.sheet_idx,
            scroll: &mut self.doc.view.scroll,
            sel: &mut self.sel,
            sel_end: &mut self.sel_end,
            compare: &mut self.doc.compare,
            caches: &mut self.caches,
            status: &mut self.status,
        }
    }

    fn draw_comparison_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        SheetApp::draw_comparison_grid(self, ui, ctx);
    }
}

/// 把 egui 的 framebuffer 存成 PNG（image 已经带 png feature）
fn save_color_image(path: &std::path::Path, img: &egui::ColorImage) -> anyhow::Result<()> {
    let (w, h) = (img.size[0] as u32, img.size[1] as u32);
    let mut buf = Vec::with_capacity((w * h * 4) as usize);
    for px in &img.pixels {
        let [r, g, b, a] = px.to_array();
        buf.extend_from_slice(&[r, g, b, a]);
    }
    image::save_buffer(path, &buf, w, h, image::ColorType::Rgba8)?;
    Ok(())
}

/// 内嵌字体（SIL OFL 1.1）：思源黑体、Inter、JetBrains Mono。
///
/// 原始 ttf 不入库，子集由 scripts/subset_fonts.py 重建（GB2312 + 拉丁 + 常用符号）。
/// 衬线字体（宋体）优先零拷贝 `MapViewOfFile` 挂载 Windows 系统宋体（`simsun.ttc` / `simsunb.ttf` / `georgia.ttf`），
/// 不再内嵌 ~11.8 MB 的思源宋体子集；缺失系统衬线字体时无缝回退至内嵌 `noto-sans` / `inter`。
pub(crate) const FONT_SANS: &[u8] = include_bytes!("../../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf");
pub(crate) const FONT_LATIN: &[u8] = include_bytes!("../../../assets/fonts/subset/Inter-Regular.subset.ttf");
const FONT_MONO: &[u8] = include_bytes!("../../../assets/fonts/subset/JetBrainsMono-Regular.subset.ttf");
/// 真 700 字面（SIL OFL，来自 Google Fonts 可变字体实例化后裁子集）。
/// 粗体优先用它们，而不是把常规字面放大 —— 后者在 100% 缩放下会被像素对齐吃掉。
pub(crate) const FONT_SANS_BOLD: &[u8] =
    include_bytes!("../../../assets/fonts/subset/NotoSansSC-Bold.subset.ttf");
pub(crate) const FONT_LATIN_BOLD: &[u8] =
    include_bytes!("../../../assets/fonts/subset/Inter-Bold.subset.ttf");
const FONT_MONO_BOLD: &[u8] =
    include_bytes!("../../../assets/fonts/subset/JetBrainsMono-Bold.subset.ttf");

/// 零分配 ASCII 快路径大小写不敏感子串匹配（非 ASCII 文本按需回退 Unicode `to_lowercase`）。
#[inline]
fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let n = needle_lower.len();
    if n == 0 {
        return true;
    }
    if haystack.len() < n {
        return false;
    }
    let first = needle_lower[0];
    let limit = haystack.len() - n;
    let mut i = 0usize;
    while i <= limit {
        if haystack[i].to_ascii_lowercase() == first
            && haystack[i..i + n].eq_ignore_ascii_case(needle_lower)
        {
            return true;
        }
        i += 1;
    }
    false
}

/// UI-19：序列下拉的大小写不敏感子串过滤（空白查询返回全部；ASCII 走零分配快路径并保持 Unicode 语义一致）。
fn dv_matching_indices(items: &[String], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return (0..items.len()).collect();
    }
    if query.is_ascii() {
        let q_lower = query.to_ascii_lowercase();
        let q_bytes = q_lower.as_bytes();
        return items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                if contains_ascii_ci(item.as_bytes(), q_bytes) {
                    return Some(i);
                }
                if item.is_ascii() {
                    return None;
                }
                // 仅当含可能小写化为 ASCII 的非 CJK 非 ASCII 字符（如 İ/K）时才回退 Unicode `to_lowercase`
                let needs_unicode = item
                    .chars()
                    .any(|c| !c.is_ascii() && !('\u{3400}'..='\u{9FFF}').contains(&c));
                (needs_unicode && item.to_lowercase().contains(&q_lower)).then_some(i)
            })
            .collect();
    }
    let q = query.to_lowercase();
    let q_is_ascii = q.is_ascii();
    items
        .iter()
        .enumerate()
        .filter_map(|(i, item)| {
            if !q_is_ascii && item.is_ascii() {
                return None;
            }
            item.to_lowercase().contains(&q).then_some(i)
        })
        .collect()
}

#[cfg(test)]
fn filter_dv_items(items: &[String], query: &str) -> Vec<String> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return items.to_vec();
    }
    dv_matching_indices(items, &q).into_iter().map(|index| items[index].clone()).collect()
}

#[cfg(test)]
mod dv_matching_fast_tests {
    use super::dv_matching_indices;

    #[test]
    fn dv_matching_indices_ascii_fast_path_matches_unicode_reference() {
        let items: Vec<String> = vec![
            "Alpha".into(),
            "beta_ITEM".into(),
            "财务部门ABC".into(),
            "İstanbul".into(),
            "Ωmega".into(),
            "plain".into(),
        ];
        for q in ["", "a", "ABC", "item", "财务", "ω", "i"] {
            let ql = q.to_lowercase();
            let expected: Vec<usize> = items
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.to_lowercase().contains(&ql).then_some(i))
                .collect();
            assert_eq!(dv_matching_indices(&items, q), expected, "query={q:?}");
        }
    }
}

/// 自定义 family 名（和 `sheetcore::style::FontClass::key()` 一一对应）
fn family_named(key: &str) -> egui::FontFamily {
    egui::FontFamily::Name(key.into())
}

/// 单元格字体族：按 style.font 选内嵌 family，未知字体回退默认
fn resolved_family(name: &str, bold: bool) -> egui::FontFamily {
    type Families = std::collections::HashMap<String, [Option<egui::FontFamily>; 2]>;
    thread_local! { static CACHE: std::cell::RefCell<(u64, Families)> = Default::default(); }
    CACHE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let generation = system_fonts::generation();
        if slot.0 != generation {
            slot.0 = generation;
            slot.1.clear();
        }
        let idx = usize::from(bold);
        if let Some(family) = slot.1.get(name).and_then(|f| f[idx].as_ref()) { return family.clone(); }
        let family = if bold && system_fonts::is_bold_loaded(name) {
            family_named(&system_fonts::bold_family_key(name))
        } else if bold {
            family_named(&format!("{}-bold",sheetcore::style::font_class(name).key()))
        } else { regular_family(name) };
        if slot.1.len() >= 256 { slot.1.clear(); }
        slot.1.entry(name.to_owned()).or_default()[idx] = Some(family.clone());
        family
    })
}

fn cell_family(name: &str) -> egui::FontFamily { resolved_family(name, false) }

fn regular_family(name: &str) -> egui::FontFamily {
    // UI-14.1：工作簿用到且本机装了的字体走真实字形，否则按四族回退。
    if debug_flags::font_log() {
        static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, bool>>> =
            std::sync::OnceLock::new();
        let m = SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
        let now = system_fonts::is_loaded(name);
        if let Ok(mut m) = m.lock() {
            if m.get(name) != Some(&now) {
                m.insert(name.to_string(), now);
                eprintln!("[fonts] cell {:?} sys={}", name, now);
            }
        }
    }
    if system_fonts::is_loaded(name) {
        return family_named(&system_fonts::family_key(name));
    }
    family_named(sheetcore::style::font_class(name).key())
}

/// 已安装的工作簿字体优先用真实粗体，只有常规字面时在字形缓存中加粗。
/// 缺失的字体沿用分类粗体回退。字号保持不变，调用方只需绘制一次。
fn bold_font(name: &str, size: f32) -> (egui::FontFamily, f32, bool) {
    (resolved_family(name, true), size, false)
}


/// Excel 的 General 对齐：文本靠左，数字（含日期）靠右，布尔和错误居中。
/// 显式 halign 覆盖 General；1/2/3 分别对应左/中/右。
fn cell_text_align(halign: u8, value: &Value) -> egui::Align2 {
    let general_center = matches!(value, Value::Bool(_) | Value::Error(_));
    if halign == 2 || halign == 4 || halign == 5 || (halign == 0 && general_center) {
        egui::Align2::CENTER_CENTER
    } else if halign == 3 || (halign == 0 && matches!(value, Value::Number(_))) {
        egui::Align2::RIGHT_CENTER
    } else {
        egui::Align2::LEFT_CENTER
    }
}

/// 注册四套内嵌字体，并把自定义 family 都绑上——
/// 少绑一个，遇到该字体的格子 egui 会直接 panic（FontFamily not bound）。
fn install_fonts(ctx: &egui::Context) {
    // Snapshot `loaded_version()` BEFORE `font_defs()` reads `LOADED` so any concurrent background
    // font insert after this snapshot remains visible as `applied_ver != cur` on the next frame.
    let loaded_ver = system_fonts::loaded_version();
    let mut defs = font_defs();
    install_ui_system_fonts(&mut defs, ctx);
    if system_fonts::install_if_changed_at_version(ctx, defs, Some(loaded_ver)) {
        ui_kit::notify_fonts_changed();
    }
    if !debug_flags::dump() {
        system_fonts::request_default_workbook_fonts_async(ctx);
        ui_icons::prewarm_async();
    }
}

/// 挂载 Windows 原生屏幕 UI 字体：
/// - 轻量西文字体（Segoe UI Regular/Semibold/Bold/Symbol）首帧同步映射挂载；
/// - 体积较大的中文字体与系统衬线字体（`msyh.ttc` / `msyhbd.ttc` / `simsun.ttc` / `georgia*.ttf`，约 53 MiB）
///   采用 `MapViewOfFile` 零拷贝映射；常规启动先用轻量 `segoeui` + 内嵌 `noto-sans` 完成首帧，
///   由后台字体线程映射、校验并预热 `ab_glyph`/DirectWrite 后唤醒下一帧通过 `update_definitions_in_place` 无损切换；
///   无头截图/转储（`SC_DUMP`/`SC_SHOT`）仍同步等待，保持截图一致性。
/// 挂在 `install_fonts` 而非 `font_defs()` 内，使 `font_defs()` 的内嵌字族契约单测保持稳定。
fn should_load_ui_cjk_sync() -> bool {
    debug_flags::dump() || debug_flags::shot()
}

fn install_ui_system_fonts(fonts: &mut egui::FontDefinitions, ctx: &egui::Context) {
    let cjk = if let Some(ready) = system_fonts::ui_cjk_cached() {
        Some(ready)
    } else if should_load_ui_cjk_sync() {
        Some(system_fonts::load_ui_cjk_sync())
    } else {
        system_fonts::request_ui_cjk_async(ctx);
        None
    };
    install_ui_system_fonts_with_cjk(fonts, cjk);
}

fn install_ui_system_fonts_with_cjk(
    fonts: &mut egui::FontDefinitions,
    cjk: Option<&'static system_fonts::UiCjkFonts>,
) {
    use std::sync::{Arc, OnceLock};
    struct UiLatinFonts {
        segoe: Option<Arc<egui::FontData>>,
        segoe_sb: Option<Arc<egui::FontData>>,
        segoe_b: Option<Arc<egui::FontData>>,
        segoe_sym: Option<Arc<egui::FontData>>,
    }
    static LATIN_CACHE: OnceLock<UiLatinFonts> = OnceLock::new();
    let latin = LATIN_CACHE.get_or_init(|| {
        let load_ttf = |file: &'static str, idx: u32| -> Option<Arc<egui::FontData>> {
            let bytes = system_fonts::file_bytes(file)?;
            let n = ttf_parser::fonts_in_collection(bytes).unwrap_or(1);
            let index = if idx < n { idx } else { 0 };
            ttf_parser::Face::parse(bytes, index).ok()?;
            Some(Arc::new(egui::FontData {
                synthetic_bold: false,
                font: std::borrow::Cow::Borrowed(bytes),
                index,
                tweak: Default::default(),
            }))
        };
        UiLatinFonts {
            segoe: load_ttf("segoeui.ttf", 0),
            segoe_sb: load_ttf("seguisb.ttf", 0),
            segoe_b: load_ttf("segoeuib.ttf", 0),
            segoe_sym: load_ttf("seguisym.ttf", 0),
        }
    });

    let mut prop_head = Vec::new();
    if let Some(f) = &latin.segoe {
        fonts.font_data.insert("sys-ui-segoe".to_owned(), f.clone());
        prop_head.push("sys-ui-segoe".to_owned());
    }
    if let Some(f) = cjk.and_then(|c| c.msyh_ui.as_ref()) {
        fonts.font_data.insert("sys-ui-msyh".to_owned(), f.clone());
        prop_head.push("sys-ui-msyh".to_owned());
    }
    if let Some(f) = &latin.segoe_sym {
        fonts.font_data.insert("sys-ui-symbol".to_owned(), f.clone());
    }
    let has_sym = fonts.font_data.contains_key("sys-ui-symbol");
    if !prop_head.is_empty() {
        let prop = fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default();
        for (i, k) in prop_head.into_iter().enumerate() {
            prop.insert(i, k);
        }
    }
    if has_sym {
        let prop = fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default();
        if !prop.iter().any(|x| x == "sys-ui-symbol") {
            prop.push("sys-ui-symbol".to_owned());
        }
    }

    let mut med = Vec::new();
    if let Some(f) = &latin.segoe_sb {
        fonts.font_data.insert("sys-ui-segoe-sb".to_owned(), f.clone());
        med.push("sys-ui-segoe-sb".to_owned());
    } else {
        med.push("inter".to_owned());
    }
    if cjk.and_then(|c| c.msyh_ui.as_ref()).is_some() {
        med.push("sys-ui-msyh".to_owned());
    }
    med.push("inter".to_owned());
    med.push("noto-sans".to_owned());
    if has_sym {
        med.push("sys-ui-symbol".to_owned());
    }
    fonts.families.insert(family_named("ui-medium"), med);

    let mut uib = Vec::new();
    if let Some(f) = &latin.segoe_b {
        fonts.font_data.insert("sys-ui-segoe-b".to_owned(), f.clone());
        uib.push("sys-ui-segoe-b".to_owned());
    }
    if let Some(f) = cjk.and_then(|c| c.msyh_ui_b.as_ref()) {
        fonts.font_data.insert("sys-ui-msyh-b".to_owned(), f.clone());
        uib.push("sys-ui-msyh-b".to_owned());
    }
    uib.push("inter-bold".to_owned());
    uib.push("noto-sans-bold".to_owned());
    uib.push("noto-sans".to_owned());
    if has_sym {
        uib.push("sys-ui-symbol".to_owned());
    }
    fonts.families.insert(family_named("ui-bold"), uib);

    // 为所有单元格西文字族及动态挂载的 sys:* / sysbold:* 注入完整系统微软雅黑中文回退及 Segoe UI Symbol 兜底
    let has_msyh = fonts.font_data.contains_key("sys-ui-msyh");
    let has_msyh_b = fonts.font_data.contains_key("sys-ui-msyh-b");
    if has_msyh || has_msyh_b || has_sym {
        for (fam, list) in fonts.families.iter_mut() {
            if let egui::FontFamily::Name(nm) = fam {
                let s = nm.as_ref();
                if matches!(s, "cjk-serif" | "cjk-serif-bold") {
                    continue;
                }
                let is_bold_fam = s.starts_with("sysbold:") || s.ends_with("-bold");
                let is_cell_fam = s.starts_with("sys:")
                    || is_bold_fam
                    || matches!(s, "default" | "latin" | "cjk-sans");
                if is_cell_fam {
                    if is_bold_fam && has_msyh_b && !list.iter().any(|x| x == "sys-ui-msyh-b") {
                        let pos = list
                            .iter()
                            .position(|x| x == "noto-sans-bold" || x == "noto-sans")
                            .unwrap_or(list.len());
                        list.insert(pos, "sys-ui-msyh-b".to_owned());
                    }
                    if has_msyh && !list.iter().any(|x| x == "sys-ui-msyh") {
                        let pos = list
                            .iter()
                            .position(|x| x == "noto-sans")
                            .unwrap_or(list.len());
                        list.insert(pos, "sys-ui-msyh".to_owned());
                    }
                    if has_sym && !list.iter().any(|x| x == "sys-ui-symbol") {
                        list.push("sys-ui-symbol".to_owned());
                    }
                }
            }
        }
    }

    // 系统衬线字体族：Windows 优先挂载零拷贝映射的系统宋体（simsun.ttc / simsunb.ttf）与 Georgia，
    // 缺失系统衬线字体时回退到已注册的 sys-ui-msyh / noto-sans / noto-sans-bold + inter。
    apply_serif_system_fonts(
        fonts,
        cjk.and_then(|c| c.serif_cjk.clone()),
        cjk.and_then(|c| c.serif_latin.clone()),
        cjk.and_then(|c| c.serif_latin_b.clone()),
    );
}

fn apply_serif_system_fonts(
    fonts: &mut egui::FontDefinitions,
    serif_cjk: Option<std::sync::Arc<egui::FontData>>,
    serif_latin: Option<std::sync::Arc<egui::FontData>>,
    serif_latin_b: Option<std::sync::Arc<egui::FontData>>,
) {
    if let Some(f) = serif_cjk {
        fonts.font_data.insert("sys-serif-cjk".to_owned(), f);
    }
    if let Some(f) = serif_latin {
        fonts.font_data.insert("sys-serif-latin".to_owned(), f);
    }
    if let Some(f) = serif_latin_b {
        fonts.font_data.insert("sys-serif-latin-b".to_owned(), f);
    }

    let build_chain = |candidates: &[&str]| -> Vec<String> {
        let mut chain = Vec::with_capacity(candidates.len());
        for &k in candidates {
            if fonts.font_data.contains_key(k) && !chain.iter().any(|x| x == k) {
                chain.push(k.to_owned());
            }
        }
        chain
    };

    let serif_chain = build_chain(&[
        "sys-serif-cjk",
        "sys-serif-latin",
        "sys-ui-msyh",
        "noto-sans",
        "inter",
        "sys-ui-symbol",
    ]);
    if !serif_chain.is_empty() {
        fonts.families.insert(family_named("cjk-serif"), serif_chain);
    }

    // 粗体衬线：西文优先真 700 字面 Georgia Bold，中文优先真 700 字面雅黑粗体 / 思源黑体粗体，
    // 末级保留宋体/常规字面兜底避免生僻字变豆腐块。
    let serif_bold_chain = build_chain(&[
        "sys-serif-latin-b",
        "sys-ui-msyh-b",
        "noto-sans-bold",
        "inter-bold",
        "sys-serif-cjk",
        "sys-ui-msyh",
        "noto-sans",
        "sys-ui-symbol",
    ]);
    if !serif_bold_chain.is_empty() {
        fonts
            .families
            .insert(family_named("cjk-serif-bold"), serif_bold_chain);
    }
}

fn font_defs() -> egui::FontDefinitions {
    // Reuse stable `Arc<FontData>` pointers across mid-session `install_fonts` calls so
    // `epaint::Fonts::update_definitions_in_place` matches unchanged embedded/default fonts
    // via O(1) `Arc::ptr_eq` instead of byte-comparing megabytes of font data on the UI thread.
    static BASE_DEFS: std::sync::OnceLock<egui::FontDefinitions> = std::sync::OnceLock::new();
    let mut fonts = BASE_DEFS
        .get_or_init(|| {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("noto-sans".to_owned(), egui::FontData::from_static(FONT_SANS).into());
            fonts
                .font_data
                .insert("inter".to_owned(), egui::FontData::from_static(FONT_LATIN).into());
            fonts
                .font_data
                .insert("mono".to_owned(), egui::FontData::from_static(FONT_MONO).into());
            fonts.font_data.insert(
                "noto-sans-bold".to_owned(),
                egui::FontData::from_static(FONT_SANS_BOLD).into(),
            );
            fonts.font_data.insert(
                "inter-bold".to_owned(),
                egui::FontData::from_static(FONT_LATIN_BOLD).into(),
            );
            fonts.font_data.insert(
                "mono-bold".to_owned(),
                egui::FontData::from_static(FONT_MONO_BOLD).into(),
            );

            // 界面默认：拉丁走 Inter，中文回退思源黑体，再往后是 egui 自带的字体/emoji
            let prop = fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default();
            prop.insert(0, "noto-sans".to_owned());
            prop.insert(0, "inter".to_owned());
            let mono = fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default();
            mono.insert(0, "noto-sans".to_owned());
            mono.insert(0, "mono".to_owned());

            // 单元格可选的 family
            let sans = vec!["inter".to_owned(), "noto-sans".to_owned()];
            fonts.families.insert(family_named("default"), sans.clone());
            fonts.families.insert(family_named("cjk-sans"), sans);
            // 宋体基线回退：Windows 上由 install_ui_system_fonts 优先挂接零拷贝系统宋体（simsun.ttc / georgia.ttf），
            // 无系统衬线字体时无缝回退至内嵌 noto-sans + inter，确保 egui 永远不会 FontFamily not bound panic。
            fonts.families.insert(
                family_named("cjk-serif"),
                vec!["noto-sans".to_owned(), "inter".to_owned()],
            );
            fonts.families.insert(
                family_named("latin"),
                vec!["inter".to_owned(), "noto-sans".to_owned()],
            );
            // 粗体族：拉丁用 Inter Bold，中文回退思源黑体 700；末尾再挂常规字面，
            // 子集里没有的字至少还能显示（否则 egui 画成豆腐块）。
            fonts.families.insert(
                family_named("default-bold"),
                vec![
                    "inter-bold".to_owned(),
                    "noto-sans-bold".to_owned(),
                    "noto-sans".to_owned(),
                ],
            );
            fonts.families.insert(
                family_named("cjk-sans-bold"),
                vec![
                    "inter-bold".to_owned(),
                    "noto-sans-bold".to_owned(),
                    "noto-sans".to_owned(),
                ],
            );
            fonts.families.insert(
                family_named("cjk-serif-bold"),
                vec![
                    "noto-sans-bold".to_owned(),
                    "inter-bold".to_owned(),
                    "noto-sans".to_owned(),
                ],
            );
            fonts.families.insert(
                family_named("latin-bold"),
                vec![
                    "inter-bold".to_owned(),
                    "noto-sans-bold".to_owned(),
                    "inter".to_owned(),
                ],
            );
            fonts.families.insert(
                family_named("mono-bold"),
                vec!["mono-bold".to_owned(), "mono".to_owned(), "noto-sans".to_owned()],
            );
            fonts.families.insert(
                family_named("mono"),
                vec!["mono".to_owned(), "noto-sans".to_owned()],
            );
            fonts
        })
        .clone();
    system_fonts::apply(&mut fonts);
    fonts
}

static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// QA-07.2 滚动探针状态：把滚动位置往前推一屏，量「改滚动位置 → 下一帧开始」的墙钟。
struct ScrollProbe {
    active: bool,
    /// 上一帧注入时刻，用来量「注入 → 下一帧开始」
    pending: Option<std::time::Instant>,
    /// 本帧 update() 起点，用来量纯构建耗时
    build: Option<std::time::Instant>,
    times: Vec<f64>,
    builds: Vec<f64>,
    frames: usize,
}
static SCROLL_PROBE: std::sync::Mutex<Option<ScrollProbe>> = std::sync::Mutex::new(None);

/// QA-07.3 重算探针：发起后台重算、按时间取消、报告进度与收尾
struct RecalcProbe {
    start: std::time::Instant,
    last_frame: std::time::Instant,
    frames: usize,
    gaps: Vec<f64>,
}
static RECALC_PROBE: std::sync::Mutex<Option<RecalcProbe>> = std::sync::Mutex::new(None);
/// QA-07.3 保存探针：保存期间窗口是否还能画
static SAVE_PROBE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// 距进程启动的秒数（SC_LOAD_PROF 探针用）
fn since_start() -> f64 {
    START.get().map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0)
}

impl headless_probes::HeadlessProbeHost for SheetApp {
    fn core_mut(&mut self) -> headless_probes::ProbeCore<'_> {
        let has_net = self.net.is_some();
        let has_open_rx = self.tasks.open_rx.is_some();
        let app_t0 = self.app.t0;
        headless_probes::ProbeCore {
            wb: &mut self.wb,
            undo: &mut self.undo,
            sheet_idx: &mut self.sheet_idx,
            sel: &mut self.sel,
            sel_end: &mut self.sel_end,
            doc_gen: &mut self.doc_gen,
            status: &mut self.status,
            has_net,
            has_open_rx,
            app_t0,
        }
    }

    fn doc_mut(&mut self) -> &mut DocState {
        &mut self.doc
    }

    fn probes_mut(&mut self) -> &mut ProbeState {
        &mut self.probes
    }

    fn ensure_textbox_focus(&mut self) -> usize {
        if let Some(i) = self.interaction.selected_shape() {
            i
        } else {
            self.set_canvas_focus(app_state::CanvasFocus::shape_single(0));
            0
        }
    }

    fn canvas_focus(&self) -> &app_state::CanvasFocus {
        SheetApp::canvas_focus(self)
    }

    fn set_canvas_focus(&mut self, focus: app_state::CanvasFocus) {
        SheetApp::set_canvas_focus(self, focus);
    }

    fn workspace_tabs_mut(&mut self) -> (&mut Option<usize>, usize, usize) {
        let active_tab = self.workspace.active_tab;
        let tab_count = self.workspace.tabs.len();
        (&mut self.workspace.pending_tab_switch, active_tab, tab_count)
    }

    fn tab_title(&self, idx: usize) -> String {
        SheetApp::tab_title(self, idx)
    }

    fn set_cse_pending(&mut self, pending: bool) {
        self.editor.cse_pending = pending;
    }

    fn clip_slot_mut(&mut self) -> &mut Option<Clip> {
        &mut self.clipboard.clip
    }

    fn set_find_replace_terms(&mut self, find: String, replace: String) {
        self.find.find = find;
        self.find.replace = replace;
    }

    fn invalid_cache_mut(&mut self) -> (&mut u64, &std::collections::BTreeSet<(u32, u32)>) {
        (&mut self.caches.invalid_gen, &self.caches.invalid_cells)
    }

    fn set_ribbon_tab(&mut self, tab: usize) {
        self.chrome.ribbon_tab = tab;
    }

    fn open_ribbon_dropdown(&mut self, id: &str, pos: egui::Pos2) -> bool {
        if let Some(items) = self.chrome.ribbon.find_dropdown(id) {
            self.chrome.ribbon_popup = Some(ribbon::ui::Popup {
                kind: ribbon::ui::PopupKind::Items(items),
                pos,
                opened_at: 0.0,
            });
            true
        } else {
            false
        }
    }

    fn open_ribbon_menu(&mut self, menu_id: &str, pos: egui::Pos2, sub_id: Option<&str>) -> bool {
        if let Some(menu) = self.chrome.ribbon.find_menu(menu_id) {
            self.chrome.ribbon_popup = Some(ribbon::ui::Popup {
                kind: ribbon::ui::PopupKind::Menu(menu),
                pos,
                opened_at: 0.0,
            });
            if let Some(sub_id) = sub_id {
                if let Some(sub_menu) = self.chrome.ribbon.find_menu(sub_id) {
                    self.chrome.ribbon_sub = Some((
                        menu_id.to_string(),
                        sub_menu,
                        egui::pos2(pos.x + 220.0, pos.y + 4.0),
                    ));
                }
            }
            true
        } else {
            false
        }
    }

    fn clone_spark_dlg(&self) -> Option<spark_edit::SparkDlg> {
        self.dialogs.cell_sheet.spark_dlg.as_deref().cloned()
    }

    fn clear_spark_dlg(&mut self) {
        self.dialogs.cell_sheet.spark_dlg = None;
    }

    fn set_unhide_open(&mut self, open: bool) {
        self.dialogs.cell_sheet.unhide_open = open;
    }

    fn set_fmt_tab(&mut self, tab: u8) {
        self.dialogs.format.fmt_tab = tab;
    }

    fn set_rev_open(&mut self, open: bool) {
        self.dialogs.review.rev_open = open;
    }

    fn set_xlink_dlg(&mut self, open: bool) {
        self.dialogs.formula.xlink_dlg = open;
    }

    fn set_cf_mgr(&mut self, open: bool) {
        self.dialogs.cell_sheet.cf_mgr = open;
    }

    fn set_chart_mgr(&mut self, open: bool) {
        self.dialogs.collab_chart_app.chart_mgr = open;
    }

    fn set_paste_special(&mut self, open: bool) {
        self.dialogs.cell_sheet.paste_special = open;
    }

    fn set_about_open(&mut self, open: bool) {
        self.dialogs.collab_chart_app.about_open = open;
    }

    fn set_members_open(&mut self, open: bool) {
        self.dialogs.collab_chart_app.members_open = open;
    }

    fn set_a11y_open(&mut self, open: bool) {
        self.dialogs.review.a11y_open = open;
    }

    fn a11y_issues(&self) -> &[sheetcore::a11y::Issue] {
        &self.dialogs.review.a11y_list
    }

    fn set_symbol_dlg(&mut self, open: bool) {
        self.dialogs.cell_sheet.symbol_dlg = open;
    }

    fn set_ec_options(&mut self, open: bool) {
        self.dialogs.formula.ec_options = open;
    }

    fn error_list_mut(&mut self) -> &mut Vec<sheetcore::errors::Issue> {
        &mut self.dialogs.formula.error_list
    }

    fn configure_zh_preview(
        &mut self,
        all_sheets: bool,
        sheet: Option<usize>,
        variant: Option<sheetcore::zhconv::Variant>,
    ) {
        self.dialogs.review.zh_preview_all_sheets = all_sheets;
        self.dialogs.review.zh_preview_sheet = sheet;
        if let Some(v) = variant {
            self.dialogs.review.zh_preview_variant = v;
        }
    }

    fn open_zh_preview_dlg(&mut self) -> (usize, sheetcore::zhconv::Variant) {
        self.dialogs.review.zh_preview_dlg = true;
        (
            self.dialogs.review.zh_preview.len(),
            self.dialogs.review.zh_preview_variant,
        )
    }

    fn set_outline_set_dlg(&mut self, open: bool) {
        self.dialogs.formula.outline_set_dlg = open;
    }

    fn set_proof_only_sel(&mut self, only_sel: bool) {
        self.dialogs.review.proof_only_sel = only_sel;
    }

    fn proof_issues(&self) -> &[sheetcore::proof::ProofIssue] {
        &self.dialogs.review.proof_list
    }

    fn set_scen_dlg(&mut self, open: bool) {
        self.dialogs.what_if.scen_dlg = open;
    }

    fn scen_msg(&self) -> &str {
        &self.dialogs.what_if.scen_msg
    }

    fn set_print_job(&mut self, printer: String, copies: Option<u32>) {
        self.dialogs.page_setup.page_setup_printer = printer;
        if let Some(c) = copies {
            self.dialogs.page_setup.print_copies = c;
        }
    }

    fn macro_modules(&self) -> Option<&[sheetcore::vba_src::VbaModule]> {
        self.dialogs
            .collab_chart_app
            .macro_win
            .as_ref()
            .map(|(mods, _)| mods.as_slice())
    }

    fn trace_precedents(&mut self) {
        SheetApp::trace_precedents(self);
    }

    fn trace_dependents(&mut self) {
        SheetApp::trace_dependents(self);
    }

    fn start_filter(&mut self) {
        SheetApp::start_filter(self);
    }

    fn selected_filter_range(&self) -> Option<(u32, u32, u32, u32)> {
        self.selected_filter().map(|f| f.range)
    }

    fn spark_open_create(&mut self, kind: sheetcore::sparkline::SparkKind) {
        SheetApp::spark_open_create(self, kind);
    }

    fn spark_commit(&mut self, dlg: &spark_edit::SparkDlg) -> Result<usize, String> {
        SheetApp::spark_commit(self, dlg)
    }

    fn spark_open_edit(&mut self) {
        SheetApp::spark_open_edit(self);
    }

    fn tb_create(&mut self, x: f32, y: f32, w: f32, h: f32) {
        SheetApp::tb_create(self, x, y, w, h);
    }

    fn tb_commit(&mut self, idx: usize, draft: sheetcore::textbox::TextBox) {
        SheetApp::tb_commit(self, idx, draft);
    }

    fn tb_open_edit(&mut self, idx: usize) {
        SheetApp::tb_open_edit(self, idx);
    }

    fn insert_picture_file(&mut self, path: &std::path::Path) {
        SheetApp::insert_picture_file(self, path);
    }

    fn pic_commit(&mut self, label: &str, before: Vec<sheetcore::pic::Picture>) {
        SheetApp::pic_commit(self, label, before);
    }

    fn view_axes(
        &self,
    ) -> (
        std::sync::Arc<sheetcore::layout::Axis>,
        std::sync::Arc<sheetcore::layout::Axis>,
    ) {
        SheetApp::view_axes(self)
    }

    fn hide_current_sheet(&mut self) {
        SheetApp::hide_current_sheet(self);
    }

    fn view_capture(&self, name: &str) -> ui_prefs::SavedView {
        SheetApp::view_capture(self, name)
    }

    fn views_key(&self) -> String {
        SheetApp::views_key(self)
    }

    fn view_apply(&mut self, idx: usize) {
        SheetApp::view_apply(self, idx);
    }

    fn forecast_run(&mut self, range: &str, periods: u32) -> Result<String, String> {
        SheetApp::forecast_run(self, range, periods)
    }

    fn subtotal_run(
        &mut self,
        range: &str,
        key: &str,
        value_cols: &str,
        f: sheetcore::subtotal::SubFn,
    ) -> Result<String, String> {
        SheetApp::subtotal_run(self, range, key, value_cols, f)
    }

    fn flashfill_run(
        &mut self,
        range: &str,
        src: &str,
        dst: &str,
        aux: &str,
    ) -> Result<String, String> {
        SheetApp::flashfill_run(self, range, src, dst, aux)
    }

    fn consolidate_run(
        &mut self,
        sources: &str,
        f: sheetcore::consolidate::ConsFn,
        row_labels: bool,
        col_labels: bool,
    ) -> Result<String, String> {
        SheetApp::consolidate_run(self, sources, f, row_labels, col_labels)
    }

    fn open_format_dialog(&mut self) {
        SheetApp::open_format_dialog(self);
    }

    fn open_protect_sheet_dialog(&mut self) {
        SheetApp::open_protect_sheet_dialog(self);
    }

    fn find_open_new_session(&mut self) {
        SheetApp::find_open_new_session(self);
    }

    fn open_dv_dialog(&mut self) {
        SheetApp::open_dv_dialog(self);
    }

    fn reload_charts(&mut self) {
        SheetApp::reload_charts(self);
    }

    fn start_host(&mut self) {
        SheetApp::start_host(self);
    }

    fn a11y_scan(&mut self) {
        SheetApp::a11y_scan(self);
    }

    fn open_error_check(&mut self) {
        SheetApp::open_error_check(self);
    }

    fn goal_seek_run(
        &mut self,
        tr: u32,
        tc: u32,
        goal: f64,
        vr: u32,
        vc: u32,
    ) -> Result<f64, String> {
        SheetApp::goal_seek_run(self, tr, tc, goal, vr, vc)
    }

    fn toggle_detail(&mut self, hide: bool) {
        SheetApp::toggle_detail(self, hide);
    }

    fn zh_preview_scan(&mut self) {
        SheetApp::zh_preview_scan(self);
    }

    fn set_outline_level(&mut self, rows: bool, level: u8) {
        SheetApp::set_outline_level(self, rows, level);
    }

    fn recalc_filter_hidden(&mut self) {
        SheetApp::recalc_filter_hidden(self);
    }

    fn open_probe_filter_popup(
        &mut self,
        range: (u32, u32, u32, u32),
        col: u32,
        anchor: egui::Pos2,
        search: String,
        ops_open: bool,
        ops_anchor: egui::Pos2,
    ) {
        self.dialogs.data.filter_popup = FilterPopup::open_for_range_in_workbook(
            &self.wb,
            self.sheet_idx,
            self.doc_gen,
            range,
            col,
            anchor,
            None,
        );
        if let Some(st) = self.dialogs.data.filter_popup.as_mut() {
            st.search = search;
            st.ops_open = ops_open;
            st.ops_anchor = ops_anchor;
        }
    }

    fn open_proof(&mut self) {
        SheetApp::open_proof(self);
    }

    fn proof_fix_cells(&mut self, cells: Vec<(u32, u32)>) {
        SheetApp::proof_fix_cells(self, cells);
    }

    fn proof_apply_fix(&mut self, only_sel: bool) {
        SheetApp::proof_apply_fix(self, only_sel);
    }

    fn zh_convert(&mut self, to_trad: bool, variant: sheetcore::zhconv::Variant) {
        SheetApp::zh_convert(self, to_trad, variant);
    }

    fn group_selection(&mut self) {
        SheetApp::group_selection(self);
    }

    fn finish_sheet_change(&mut self) {
        SheetApp::finish_sheet_change(self);
    }

    fn show_scenario(&mut self, idx: usize) {
        SheetApp::show_scenario(self, idx);
    }

    fn build_scenario_summary(&mut self, results: &str) -> Result<String, String> {
        SheetApp::build_scenario_summary(self, results)
    }

    fn data_table_run(
        &mut self,
        row_in: Option<(u32, u32)>,
        col_in: Option<(u32, u32)>,
    ) -> Result<(String, usize), String> {
        SheetApp::data_table_run(self, row_in, col_in)
    }

    fn revert_revision(&mut self, idx: usize) {
        SheetApp::revert_revision(self, idx);
    }

    fn apply_style_probe(&mut self, f: &dyn Fn(&mut sheetcore::style::CellStyle)) {
        self.apply_style(|st| f(st));
    }

    fn current_style(&self) -> sheetcore::style::CellStyle {
        SheetApp::current_style(self)
    }

    fn copy_selection_by(&mut self, dr: i64, dc: i64) {
        SheetApp::copy_selection_by(self, dr, dc);
    }

    fn shift_insert_by(&mut self, dr: i64, dc: i64) {
        SheetApp::shift_insert_by(self, dr, dc);
    }

    fn move_selection_by(&mut self, dr: i64, dc: i64) {
        SheetApp::move_selection_by(self, dr, dc);
    }

    fn print_to_printer(&mut self) {
        SheetApp::print_to_printer(self);
    }

    fn export_pdf_to(&mut self, path: &std::path::Path) {
        SheetApp::export_pdf_to(self, path);
    }

    fn release_lock(&mut self) {
        SheetApp::release_lock(self);
    }

    fn begin_edit_for_lease_probe(&mut self) {
        self.begin_edit(None);
        self.editing = None; // 只验租约，不开编辑框
    }

    fn import_csv_from(&mut self, path: &std::path::Path) {
        SheetApp::import_csv_from(self, path);
    }

    fn finish_csv_probe(&mut self) {
        SheetApp::finish_csv_probe(self);
    }

    fn refresh_import(&mut self) {
        SheetApp::refresh_import(self);
    }

    fn attach_query_tables(&mut self) {
        SheetApp::attach_query_tables(self);
    }

    fn commit_chart(&mut self, ch: sheetcore::charts::Chart) {
        SheetApp::commit_chart(self, ch);
    }

    fn make_table(&mut self) {
        SheetApp::make_table(self);
    }

    fn begin_edit_with(&mut self, init: Option<String>) {
        self.begin_edit(init);
    }

    fn set_editing_buf(&mut self, text: String) {
        self.editing = Some(EditState::new(text));
    }

    fn commit_edit(&mut self, advance: Option<(i32, i32)>) {
        SheetApp::commit_edit(self, advance);
    }

    fn compute_invalid(&mut self) {
        SheetApp::compute_invalid(self);
    }

    fn clip_copy(&mut self, cut: bool, ctx: &egui::Context) {
        SheetApp::clip_copy(self, cut, ctx);
    }

    fn clip_paste(&mut self, values_only: bool, text: Option<String>) {
        SheetApp::clip_paste(self, values_only, text);
    }

    fn replace_all(&mut self) {
        SheetApp::replace_all(self);
    }

    fn add_sheet(&mut self) {
        SheetApp::add_sheet(self);
    }

    fn move_sheet(&mut self, idx: usize, delta: i32) {
        SheetApp::move_sheet(self, idx, delta);
    }

    fn delete_sheet(&mut self, idx: usize) {
        SheetApp::delete_sheet(self, idx);
    }

    fn run_probe_sort(&mut self) {
        let dlg = DataDlg {
            tab: 0,
            keys: vec![(1, true, true), (2, false, true)],
            header: true,
            delim: ",".into(),
            sort_mode: 0,
            custom: String::new(),
            merge_consecutive: false,
            sort_by_row: false,
            split_fixed: false,
            widths: String::new(),
            col_modes: String::new(),
            quote: true,
            detect_types: true,
            ..Default::default()
        };
        self.run_sort(&dlg);
    }

    fn run_dedup(&mut self) {
        SheetApp::run_dedup(self);
    }

    fn run_probe_split(&mut self) {
        let dlg = DataDlg {
            tab: 1,
            keys: Vec::new(),
            header: false,
            delim: ",".into(),
            sort_mode: 0,
            custom: String::new(),
            merge_consecutive: false,
            sort_by_row: false,
            split_fixed: false,
            widths: String::new(),
            col_modes: String::new(),
            quote: true,
            detect_types: true,
            ..Default::default()
        };
        self.run_split(&dlg);
    }

    fn fill_to(&mut self, target_row: u32, vertical: bool) {
        SheetApp::fill_to(self, target_row, vertical);
    }

    fn autofit_col(&mut self, ctx: &egui::Context, col: u32) {
        SheetApp::autofit_col(self, ctx, col);
    }

    fn open_macro_view(&mut self) {
        SheetApp::open_macro_view(self);
    }

    fn structural(&mut self, op: sheetcore::structural::Structural) {
        SheetApp::structural(self, op);
    }

    fn ribbon_action(&mut self, action: &str, ctx: &egui::Context) {
        SheetApp::ribbon_action(self, action, ctx);
    }

    fn clear_selection(&mut self) {
        SheetApp::clear_selection(self);
    }

    fn do_undo(&mut self, redo: bool) {
        SheetApp::do_undo(self, redo);
    }

    fn run_macro_via_excel(&mut self, name: &str) {
        SheetApp::run_macro_via_excel(self, name);
    }

    fn switch_tab(&mut self, idx: usize) {
        SheetApp::switch_tab(self, idx);
    }

    fn open_in_new_tab(&mut self, path: PathBuf) {
        SheetApp::open_in_new_tab(self, path);
    }
}

impl doc_io::DocIoHost for SheetApp {
    fn io_mut(&mut self) -> (doc_io::DocIoCore<'_>, doc_io::DocIoAppRefs<'_>) {
        (
            doc_io::DocIoCore {
                wb: &mut self.wb,
                undo: &mut self.undo,
                sheet_idx: &mut self.sheet_idx,
                sel: &mut self.sel,
                sel_end: &mut self.sel_end,
                doc_gen: &mut self.doc_gen,
                doc_uid: &mut self.doc_uid,
                tasks: &mut self.tasks,
                net: &mut self.net,
                doc: &mut self.doc,
                status: &mut self.status,
                workspace: &mut self.workspace,
            },
            doc_io::DocIoAppRefs {
                t0: self.app.t0,
                prefs: &mut self.app.prefs,
                my_name: &self.app.my_name,
                autosave: self.app.autosave,
                show_formula_bar: self.app.show_formula_bar,
                last_title: &mut self.app.last_title,
                win_geom_dirty_at: &mut self.app.win_geom_dirty_at,
                last_typing_input: self.app.last_typing_input,
                open_requests: &self.app.open_requests,
                shared_instance_state: &self.app.shared_instance_state,
                allow_instance_handoff: self.app.allow_instance_handoff,
                last_instance_fp: &mut self.app.last_instance_fp,
                update_done: &mut self.app.update_done,
                update_ui: &mut self.app.update_ui,
                update_ready_restart: &mut self.app.update_ready_restart,
                audit_keypair: &mut self.app.audit_keypair,
                backstage: &mut self.app.backstage,
                recent_cache: &mut self.app.recent_cache,
                recovery_worker: self.app.recovery_worker.as_ref(),
                recovery_saved_gen: &mut self.app.recovery_saved_gen,
                recovery_inflight_gen: &mut self.app.recovery_inflight_gen,
                xlink_last_check: &mut self.app.xlink_last_check,
                xlink_stamps: &mut self.app.xlink_stamps,
                xlink_resolved: &mut self.app.xlink_resolved,
                xlink_tab_gens: &mut self.app.xlink_tab_gens,
                xlink_tab_uids: &mut self.app.xlink_tab_uids,
                xlink_ref_history: &mut self.app.xlink_ref_history,
                xlink_bg_rx: &mut self.app.xlink_bg_rx,
                xlinks_trusted_docs: &mut self.app.xlinks_trusted_docs,
                outputs: &mut self.app.outputs,
                macro_run_rx: &mut self.app.macro_run_rx,
                macro_result_dlg: &mut self.dialogs.collab_chart_app.macro_result_dlg,
                has_csv_job: self.app.csv_job.is_some(),
            },
        )
    }

    fn io_ref(&self) -> (doc_io::DocIoCoreRef<'_>, doc_io::DocIoAppRead<'_>) {
        (
            doc_io::DocIoCoreRef {
                wb: &self.wb,
                doc_uid: self.doc_uid,
                tasks: &self.tasks,
                net: &self.net,
                doc: &self.doc,
                workspace: &self.workspace,
            },
            doc_io::DocIoAppRead {
                recent_cache: &self.app.recent_cache,
                xlink_resolved: &self.app.xlink_resolved,
                xlink_tab_uids: &self.app.xlink_tab_uids,
            },
        )
    }

    fn is_editing(&self) -> bool { self.editing.is_some() }
    fn is_note_editing(&self) -> bool { self.dialogs.note.note_edit.is_some() }
    fn has_uncommitted_save_input(&self) -> bool {
        !self.workspace.polling_parked_collab
            && (self.editor.dv_alert.is_some()
                || (self.editing.is_some()
                    && self.editor.edit_doc_uid.is_none_or(|uid| uid == self.doc_uid)))
    }
    fn has_pending_join_input(&self) -> bool {
        self.editor.dv_alert.is_some() || self.editor.idle_ime_composing
            || self.caches.ui_ctx.as_ref().is_some_and(Self::incoming_cell_text)
    }
    fn foreground_action_pending(&self) -> bool {
        self.caches.ui_ctx.as_ref().is_some_and(|ctx| ctx.input(|input| {
            use egui::Event;
            input.pointer.any_down() || input.events.iter().any(|e| matches!(e,
                Event::Key { pressed: true, .. } | Event::Cut | Event::Copy
                | Event::PointerButton { .. } | Event::Touch { .. }
                | Event::MouseWheel { .. } | Event::Zoom(_) | Event::AccessKitActionRequest(_)
            ))
        }))
    }
    fn editing_is_formula(&self) -> bool {
        self.can_switch_target_for_formula_ref()
    }
    fn focus_editing_for_cross_book_ref(&mut self, move_to_fx: bool) {
        if let Some(ed) = self.editing.as_mut() {
            if move_to_fx && ed.spot == EditSpot::Grid {
                ed.clear_prediction();
                ed.spot = EditSpot::FormulaBar;
            }
            ed.focus_requested = true;
            ed.caret_override = Some(ed.caret);
        }
    }
    fn ai_is_busy(&self) -> bool { self.ai.busy }
    fn has_pending_update_writes(&self) -> bool {
        self.clipboard.bg_paste.as_ref().is_some_and(|p| p.is_pending())
            || self.dialogs.security.modify_password_prompt.is_some()
    }
    fn ai_sync_sandbox_mounts(&mut self, doc_uid: u64) { self.ai.sync_sandbox_mounts_for_doc(doc_uid); }
    fn on_workbook_replaced_in_place(&mut self) {
        self.doc.bump_instance_epoch();
        self.on_ai_session_boundary_changed(
            "工作簿已从恢复副本替换，当前 AI 会话已重置。",
        );
        self.ai.clear_sandbox_mounts();
    }
    fn abort_ai_for_reload(&mut self) {
        self.on_ai_session_boundary_changed(
            "正在从磁盘重新加载工作簿，当前 AI 会话已终止。",
        );
    }
    fn ai_recalculated(&mut self, previous_gen: u64) { SheetApp::ai_recalculated(self, previous_gen); }
    fn ai_drop_target(&self, pos: Option<egui::Pos2>) -> doc_io::path_checks::AiDropTarget {
        doc_io::path_checks::AiDropTarget {
            session: self.ai_session_binding_key(),
            epoch: self.ai.sandbox_drop_epoch,
            on_panel: self.ai.open
                && self.ai.ai_panel_rect.is_some_and(|r| pos.is_some_and(|p| r.contains(p))),
        }
    }
    fn try_drop_on_ai_panel(
        &mut self,
        drop_pos: Option<egui::Pos2>,
        dirs: &[PathBuf],
        images: &[PathBuf],
        files: &[PathBuf],
    ) -> bool {
        if !self.ai_drop_target(drop_pos).on_panel {
            return false;
        }
        let mut ai_paths = Vec::with_capacity(dirs.len() + images.len() + files.len());
        ai_paths.extend(dirs.iter().cloned());
        ai_paths.extend(images.iter().cloned());
        ai_paths.extend(files.iter().cloned());
        if self.ai.busy {
            self.ai.status_hint = "AI 正在执行任务，请等待完成后再拖入文件或文件夹".into();
        } else if !ai_paths.is_empty() {
            let count = ai_paths.len();
            let first_name = ai_paths[0]
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("已选项目")
                .to_owned();
            if ai_paths.len() > 8 {
                self.queue_read_only_attachments(ai_paths);
                return true;
            }
            let mounted = self.ai.mount_dropped_sandbox_dirs(self.doc_uid, ai_paths);
            if !mounted.is_empty() {
                self.ai.status_hint = if count == 1 {
                    format!("已附带只读：{first_name}（不会修改原文件）")
                } else {
                    format!("已附带 {count} 个只读文件/文件夹（不会修改原文件）")
                };
            }
        }
        true
    }
    fn try_drop_dirs_to_ai(&mut self, ctx: &egui::Context, dirs: Vec<PathBuf>, only_dirs: bool) -> bool {
        let visible = self.ai.open && !self.workspace.show_start && !self.app.backstage
            && ui_kit::workspace_panels::visible(ctx, self.doc_uid, true);
        if !visible {
            if !only_dirs {
                return false;
            }
            self.ai.open = true;
            self.workspace.show_start = false;
            self.app.backstage = false;
            self.workspace.has_open_workbook = true;
            ui_kit::workspace_panels::reveal(ctx, self.doc_uid, true);
        }
        if self.ai.busy {
            self.ai.status_hint = "AI 正在执行任务，请等待完成后再拖入文件夹".into();
        } else {
            let count = dirs.len();
            let first_name = dirs[0]
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("文件夹")
                .to_owned();
            if dirs.len() > 8 {
                self.queue_read_only_attachments(dirs);
                return true;
            }
            let mounted = self.ai.mount_dropped_sandbox_dirs(self.doc_uid, dirs);
            if !mounted.is_empty() {
                self.ai.status_hint = if count == 1 {
                    format!("已附带只读文件夹：{first_name}（不会修改原文件）")
                } else {
                    format!("已附带 {count} 个只读文件夹（不会修改原文件）")
                };
            }
        }
        true
    }
    fn pivot_bg_running(&self) -> bool { self.pivot_ui.bg_rx.is_some() }
    fn pivot_has_save_after_refresh(&self) -> bool { self.pivot_ui.save_after_refresh.is_some() }
    fn has_pending_file_output(&self) -> bool {
        self.app.outputs.writes_files()
            || self.app.my_templates.busy()
            || self.chart_studio.bg_svg_export_rx.is_some()
            || self.tasks.has_pending_copy()
            || self.workspace.tabs.iter().any(|tab| {
                matches!(tab, TabSlot::Parked(doc) if doc.core.tasks.has_pending_copy())
            })
    }
    fn undo_goes_before_save(&mut self) -> bool { SheetApp::undo_goes_before_save(self) }
    fn set_pivot_save_after_refresh(
        &mut self,
        doc_uid: u64,
        force_dialog: bool,
        cert: Option<document_sign_ui::SignatureChoice>,
    ) {
        self.pivot_ui.save_after_refresh = Some((doc_uid, force_dialog, cert));
    }
    fn finish_pivot_refreshes_before_park(&mut self) { SheetApp::finish_pivot_refreshes_before_park(self); }
    fn park_pivot_refreshes(&mut self) { SheetApp::park_pivot_refreshes(self); }
    fn restore_pivot_refreshes(&mut self) { SheetApp::restore_pivot_refreshes(self); }
    fn poll_pivot_model_bg(&mut self) { SheetApp::poll_pivot_model_bg(self); }

    fn editor_has_dv_alert(&self) -> bool { self.editor.dv_alert.is_some() }
    fn edit_doc_uid(&self) -> Option<u64> { self.editor.edit_doc_uid }
    fn set_edit_origin(&mut self, uid: u64, sheet: usize, sel: (u32, u32)) {
        self.editor.edit_doc_uid = Some(uid);
        self.editor.edit_sheet = Some(sheet);
        self.editor.edit_sel = Some(sel);
    }
    fn get_or_insert_edit_origin(&mut self, uid: u64, sheet: usize, sel: (u32, u32)) {
        self.editor.edit_doc_uid.get_or_insert(uid);
        self.editor.edit_sheet.get_or_insert(sheet);
        self.editor.edit_sel.get_or_insert(sel);
    }
    fn save_edit_origin_locks(
        &mut self,
        my_lock: Option<(usize, u32, u32)>,
        req_lock: Option<(usize, u32, u32)>,
    ) {
        self.editor.edit_origin_locks = Some((my_lock, req_lock));
    }
    fn take_edit_origin_locks(
        &mut self,
    ) -> Option<(Option<(usize, u32, u32)>, Option<(usize, u32, u32)>)> {
        self.editor.edit_origin_locks.take()
    }
    fn edit_picked_book(&self, name_lower: &str) -> Option<&doc_io::xlinks::PickedBook> {
        self.editor.edit_picked_books.get(name_lower)
    }

    fn discard_source_links(&mut self, idx: usize) { self.discard_unsaved_source_links(idx); }
    fn remember_closing_picks(&mut self, idx: usize) {
        use doc_io::xlinks::PickedBook;
        let Some(TabSlot::Parked(source)) = self.workspace.tabs.get(idx) else { return; };
        let tasks = &source.core.tasks;
        let calc = &source.state.calc;
        if tasks.open_rx.is_some() || tasks.saving.is_some() || tasks.has_unfinished_edit()
            || tasks.has_pending_calculation(calc.bg_recalc_rx.is_some())
            || calc.parked_pivot.is_some() || !calc.waiting_undo.is_empty()
        {
            return;
        }
        let uid = source.core.doc_uid;
        let wb = &source.core.wb;
        if let Some(ed) = &self.editing {
            PickedBook::remember_closing_source(&mut self.editor.edit_picked_books, &ed.buf, uid, wb);
        }
        if let Some(w) = self.dialogs.formula.fn_wizard.as_mut() {
            let text = w.as_formula();
            PickedBook::remember_closing_source(&mut w.picked_books, &text, uid, wb);
        }
    }
    fn wiz_pick_active(&self) -> bool { self.editor.wiz_pick.is_some() }
    fn fn_wizard_orig_doc_uid(&self) -> Option<u64> {
        self.dialogs.formula.fn_wizard.as_ref().map(|w| w.orig_doc_uid)
    }
    fn clear_fn_wizard(&mut self) {
        self.dialogs.formula.fn_wizard = None;
        self.editor.wiz_pick = None;
        self.editor.wiz_pick_armed = false;
    }

    fn is_modal_blocking_open(&self) -> bool {
        self.chrome.dialog_modal
            || self.dialogs.data.csv_dlg.is_some()
            || self.app.csv_job.is_some()
            || self.dialogs.security.pw_prompt.is_some()
            || self.editor.dv_alert.is_some()
            || self.editor.flash_pending.is_some()
            || self.editor.merge_pending.is_some()
            || self.dialogs.collab_chart_app.delete_sheet_confirm.is_some()
            || self.dialogs.collab_chart_app.embed_prompt.is_some()
            || self.dialogs.collab_chart_app.name_onboarding.is_some()
            || self.workspace.tab_close_confirm.is_some()
    }
    fn has_sort_warn_dlg(&self) -> bool { self.dialogs.data.sort_warn_dlg.is_some() }
    fn has_resign_dialog(&self) -> bool { self.dialogs.security.resign_dialog.is_some() }
    fn clear_print_preview(&mut self) { self.dialogs.page_setup.print_preview = false; }
    #[cfg(test)]
    fn print_range_config(&self) -> (u8, usize, u32, u32) {
        (
            self.dialogs.page_setup.print_range,
            self.dialogs.page_setup.preview_page,
            self.dialogs.page_setup.print_from,
            self.dialogs.page_setup.print_to,
        )
    }
    fn take_member_password(&mut self, addr: &str) -> String {
        let form = &mut self.dialogs.collab_chart_app;
        if form.join_addr.trim() == addr {
            std::mem::take(&mut form.join_password)
        } else {
            String::new()
        }
    }
    fn set_join_addr(&mut self, addr: String) { self.dialogs.collab_chart_app.join_addr = addr; }
    fn set_join_addr_if_empty(&mut self, addr: String) {
        if self.dialogs.collab_chart_app.join_addr.trim().is_empty() {
            self.dialogs.collab_chart_app.join_addr = addr;
        }
    }
    fn clear_audit_archive_msg(&mut self) { self.dialogs.review.audit_archive_msg = None; }
    fn security_dialogs_mut(
        &mut self,
    ) -> (
        &mut Option<(u64, String, bool)>,
        &mut Option<(PathBuf, String, String)>,
        &mut Option<doc_io::dialogs::EncryptDialog>,
    ) {
        (
            &mut self.dialogs.security.modify_password_prompt,
            &mut self.dialogs.security.pw_prompt,
            &mut self.dialogs.security.enc_dlg,
        )
    }
    fn file_password_asker(&self, reader: file_password::Reader) -> file_password::Asker {
        self.dialogs.security.file_passwords.asker(self.doc_uid, reader, self.caches.ui_ctx.clone())
    }
    fn take_csv_export_dlg(&mut self) -> Option<CsvExportDlg> { self.dialogs.data.csv_export_dlg.take() }
    fn put_csv_export_dlg(&mut self, dlg: CsvExportDlg) { self.dialogs.data.csv_export_dlg = Some(dlg); }
    fn take_csv_dlg(&mut self) -> Option<CsvDlg> { self.dialogs.data.csv_dlg.take() }
    fn put_csv_dlg(&mut self, dlg: CsvDlg) { self.dialogs.data.csv_dlg = Some(dlg); }
    fn csv_dlg_is_valid(&self, dlg: &CsvDlg) -> bool { dlg.valid(self) }
    fn invalidate_cf_stats(&mut self) { self.caches.cf_stats_gen = u64::MAX; }
    fn commit_link_cache_change(&mut self) {
        self.finish_post_mutation_effects(&sheetcore::tx::RecalcScope::None, false, true, false, None);
    }
    fn only_shared_cell_edits(&self) -> bool {
        SheetApp::only_shared_cell_edits(self)
    }
    fn shares_link_changes(&self) -> bool {
        self.net.is_some()
    }
    fn sync_external_links_meta(
        &mut self,
        before: (Vec<sheetcore::xlinks::ExternalBook>, bool),
        was_shared_only: bool,
    ) {
        let _ = SheetApp::sync_external_links_meta(self, before, was_shared_only);
    }
    fn on_first_source_path(&mut self, uid: u64, path: &std::path::Path) {
        self.bind_first_saved_source(uid, path);
    }
    fn forget_closed_doc_caches(&mut self, doc_uid: u64) {
        self.on_closed_doc_clear_ai(doc_uid);
        self.app.backup_center.forget_draft_id(doc_uid);
        self.caches.image_links.forget(doc_uid);
        self.caches.img_cache.forget_document(doc_uid);
        self.caches.cf_inputs.forget_document(doc_uid);
        self.caches.normal_page_breaks.forget_document(doc_uid);
        self.caches.diagnostics.forget_document(doc_uid);
        self.print_studio.forget_document(doc_uid);
        crate::recalc_sched::collect_current_thread_heap_light();
    }
    fn set_reveal_probe_selection(&mut self, reveal: bool) { self.probes.reveal_probe_selection = reveal; }

    fn revision_barrier(&self) -> RevisionBarrier { self.app.revision_writer.barrier() }
    fn tree_set_recent(&mut self, paths: Vec<PathBuf>) { self.app.tree.set_recent(paths); }
    fn tree_locate_current(&mut self, abs: PathBuf) {
        self.app.tree.set_current(Some(abs.clone()));
        self.app.tree.locate(&abs);
    }
    fn request_recent_metadata(&mut self, path: &std::path::Path) { self.app.recent_metadata.request(path); }

    fn ensure_audit_keypair(&mut self) -> Result<sheetcore::audit::AuditKeyPair, String> {
        SheetApp::ensure_audit_keypair(self)
    }
    fn sync_audit_undo_steps(
        wb: &Workbook,
        undo: &sheetcore::undo::UndoStack,
        audit_state: &mut audit_ui::DocAuditState,
        my_name: &str,
        keypair_cache: Option<&sheetcore::audit::AuditKeyPair>,
    ) {
        SheetApp::audit_sync_undo_steps_for(wb, undo, audit_state, my_name, keypair_cache);
    }
    fn prepare_audit_save_ctx(
        wb: &Workbook,
        audit_state: &audit_ui::DocAuditState,
        tasks: &mut DocumentTasks,
        net: Option<&net::Net>,
        my_name: &str,
        keypair_cache: &mut Option<sheetcore::audit::AuditKeyPair>,
        rev_len: usize,
    ) {
        SheetApp::prepare_audit_save_ctx_for(wb, audit_state, tasks, net, my_name, keypair_cache, rev_len);
    }
    fn on_audit_save_completed(
        wb: &Workbook,
        audit_state: &mut audit_ui::DocAuditState,
        tasks: &mut DocumentTasks,
        net: Option<&net::Net>,
        saved_path: &std::path::Path,
        my_pubkey: Option<&str>,
    ) -> (Option<String>, bool) {
        SheetApp::on_audit_save_completed_for(wb, audit_state, tasks, net, saved_path, my_pubkey)
    }
    fn stop_parked_doc_session(doc: &mut DocSession) { SheetApp::stop_parked_doc_session(doc); }
    fn stop_parked_doc_session_at(doc: &mut DocSession, source: Option<&std::path::Path>) {
        SheetApp::stop_parked_doc_session_at(doc, source);
    }
    fn apply_recalculated_workbook(wb: &mut Workbook, calculated: Workbook) {
        SheetApp::apply_recalculated_workbook(wb, calculated);
    }

    fn reload_revisions_after_open(&mut self) { self.read_revision_log(); }
    fn on_workbook_loaded_audit(&mut self) { SheetApp::on_workbook_loaded_audit(self); }
    fn views_key(&self) -> String { SheetApp::views_key(self) }
    fn set_notice(&mut self, banner: NoticeBanner) { SheetApp::set_notice(self, banner); }
    fn set_notice_quiet(&mut self, banner: NoticeBanner) { SheetApp::set_notice_quiet(self, banner); }
    fn clear_notice_tag(&mut self, tag: &str) { SheetApp::clear_notice_tag(self, tag); }
    fn run_post_load_probes(&mut self) { headless_probes::run_post_load_probes(self); }
    fn start_host(&mut self) { SheetApp::start_host(self); }
    fn join_shared_in_place(&mut self) { SheetApp::join_shared_in_place(self); }
    fn try_auto_join(&mut self) { SheetApp::try_auto_join(self); }
    fn try_auto_join_parked(&mut self, doc_uid: u64) {
        if let Some(idx) = self.find_tab_by_uid(doc_uid)
            && idx != self.workspace.active_tab
        {
            let _ = self.with_parked_doc_shielded(idx, |app| {
                if app
                    .wb
                    .path
                    .as_deref()
                    .is_some_and(session_lock::is_unc_path)
                {
                    app.doc.collab.auto_tick = None;
                } else {
                    app.try_auto_join();
                }
            });
        }
    }
    fn start_filter(&mut self) { SheetApp::start_filter(self); }

    fn set_deps(&mut self, deps: std::sync::Arc<sheetcore::formula::deps::Deps>) { SheetApp::set_deps(self, deps); }
    fn fresh_deps_for_worker(&mut self) -> Option<std::sync::Arc<sheetcore::formula::deps::Deps>> {
        SheetApp::fresh_deps_for_worker(self)
    }
    fn request_silent_bg_recalc(&mut self) { SheetApp::request_silent_bg_recalc(self); }
    fn cancel_silent_recalc(&mut self) { SheetApp::cancel_silent_recalc(self); }
    fn cancel_bg_recalc_on_switch(&mut self) { SheetApp::cancel_bg_recalc_on_switch(self); }
    fn flush_pending_dep_updates(&mut self) -> bool { SheetApp::flush_pending_dep_updates(self) }

    fn is_delegated_collab_client(&self) -> bool { SheetApp::is_delegated_collab_client(self) }
    fn host_receipt_covers_workbook(&self) -> bool { SheetApp::host_receipt_covers_workbook(self) }
    fn drain_collab_outbox_all(&mut self) { let _ = SheetApp::drain_collab_outbox_all(self); }
    fn poll_pending_host_writes(&mut self) {
        if self
            .net
            .as_ref()
            .is_some_and(|n| n.hosting && n.has_pending_host_writes())
        {
            self.poll_net();
        }
    }
    fn shared_source_requires_host(&self) -> bool { SheetApp::shared_source_requires_host(self) }
    fn guest_send_audit_attest_before_save(&mut self) { SheetApp::guest_send_audit_attest_before_save(self); }
    fn save_parked_room_original(&mut self, idx: usize) -> bool {
        self.with_parked_doc_shielded(idx, |app| doc_io::save::request_host_save(app)).unwrap_or(false)
    }
    fn leave_session_at(&mut self, source: Option<&std::path::Path>) { SheetApp::leave_session_at(self, source); }
    fn detach_session_for_navigation(&mut self) { SheetApp::detach_session_for_navigation(self); }
    fn release_lock(&mut self) { SheetApp::release_lock(self); }
    fn open_resign_dialog(&mut self) { SheetApp::open_resign_dialog(self); }
    fn poll_history_warnings(&mut self) {
        SheetApp::poll_history_warnings(self);
        let failed = self.app.revision_writer.take_write_failures();
        if failed > 0 {
            self.set_notice(NoticeBanner {
                level: NoticeLevel::Warn,
                title: crate::i18n::pick("修订记录未能写入", "Revision log write failed").into(),
                detail: if crate::i18n::is_en() {
                    format!("{failed} revision entries could not be written. Check disk space and permissions.")
                } else {
                    format!("有 {failed} 条修订记录未能写入，请检查磁盘空间和写入权限。")
                },
                actions: Vec::new(),
                tag: Some("revision_write"),
                target_doc_uid: None,
            });
        }
    }
    fn backup_busy(&self) -> bool { self.app.backup_center.is_busy() }
    fn on_backup_doc_saved(&mut self, doc_uid: u64, old_path: Option<PathBuf>, new_path: PathBuf) {
        SheetApp::on_backup_doc_saved(self, doc_uid, old_path, new_path);
    }
    fn on_doc_renamed(&mut self, doc_uid: u64, old_path: PathBuf, new_path: PathBuf) {
        self.app
            .backup_center
            .on_doc_renamed(None, old_path.clone(), new_path.clone());
        if self.doc_uid == doc_uid {
            let is_open =
                self.app.non_ai_sidebar() == Some(app_state::RightSidebarSlot::VersionHistory);
            self.app
                .version_history
                .sync_source_path(is_open, Some(new_path.as_path()));
            audit_ui::move_audit_watermark(
                &self.wb, &self.doc.audit.audit_state, old_path, new_path,
            );
        } else if let Some(TabSlot::Parked(doc)) = self
            .workspace
            .tabs
            .iter()
            .find(|t| matches!(t, TabSlot::Parked(d) if d.core.doc_uid == doc_uid))
        {
            audit_ui::move_audit_watermark(
                &doc.core.wb, &doc.state.audit.audit_state, old_path, new_path,
            );
        }
    }
    fn poll_reorder(&mut self) {
        SheetApp::poll_reorder(self);
        self.poll_long_edit();
    }
    fn set_workbook_open_password(&mut self, password: String) { SheetApp::set_workbook_open_password(self, password); }
    fn clear_workbook_open_password(&mut self) { SheetApp::clear_workbook_open_password(self); }

    fn finish_pending_edit(&mut self) -> bool { SheetApp::finish_pending_edit(self) }
    fn finish_edit_for_close(&mut self) -> bool {
        if self.has_shape_text_draft() {
            self.status = i18n::pick(
                "请先确认或取消正在编辑的形状文字。按 Ctrl+Enter 确认，按 Esc 取消",
                "Finish editing the shape text first. Press Ctrl+Enter to apply it or Esc to cancel",
            )
            .into();
            return false;
        }
        !self.editing.as_ref().is_some_and(|ed| ed.ime_composing)
            && self.finish_pending_edit()
    }
    fn cancel_edit(&mut self) { SheetApp::cancel_edit(self); }
    fn reset_editor_state(&mut self) { SheetApp::reset_editor_state(self); }
    fn clear_formula_pick_state(&mut self) { SheetApp::clear_formula_pick_state(self); }
    fn is_on_edit_origin(&self) -> bool { SheetApp::is_on_edit_origin(self) }
    fn is_on_edit_origin_doc(&self) -> bool { SheetApp::is_on_edit_origin_doc(self) }
    fn edit_origin_label(&self) -> String { SheetApp::edit_origin_label(self) }
    fn return_to_edit_origin(&mut self) { SheetApp::return_to_edit_origin(self); }
    fn copy_cancelled_offline_drafts_to_clipboard(&mut self) -> bool { SheetApp::copy_cancelled_offline_drafts_to_clipboard(self) }
    fn clear_cancelled_offline_drafts(&mut self) { SheetApp::clear_cancelled_offline_drafts(self); }
    fn drop_merge_confirmation(&mut self) { SheetApp::drop_merge_confirmation(self); }
    fn clear_transient_on_doc_switch(&mut self, preserve_edit: bool) {
        SheetApp::clear_transient_state_on_doc_switch(self, preserve_edit);
    }
    fn invalidate_caches_on_doc_switch(&mut self) { SheetApp::invalidate_caches_on_doc_switch(self); }

    fn workbook_draft_window(&self, doc: Option<u64>) -> Option<egui::ViewportId> {
        SheetApp::workbook_draft_window(self, doc)
    }
    fn has_shape_text_draft(&self) -> bool { SheetApp::has_shape_text_draft(self) }
    fn tab_has_queued_edits(&self, idx: usize) -> bool { SheetApp::tab_has_queued_edits(self, idx) }
    fn grid_cell_at_pos(&self, pos: egui::Pos2) -> Option<(u32, u32)> { SheetApp::grid_cell_at_pos(self, pos) }
    fn over_comparison_pane(&self, pos: egui::Pos2) -> bool { SheetApp::over_comparison_pane(self, pos) }
    fn insert_cell_image_files_at(&mut self, paths: &[PathBuf], anchor: (u32, u32)) {
        SheetApp::insert_cell_image_files_at(self, paths, anchor);
    }
    fn insert_picture_files_at(&mut self, paths: &[PathBuf], anchor: (u32, u32)) {
        SheetApp::insert_picture_files_at(self, paths, anchor);
    }

    fn draw_print_preview_wps(&mut self, ctx: &egui::Context) { SheetApp::draw_print_preview_wps(self, ctx); }
    fn print_to_printer_native(&mut self) { SheetApp::print_to_printer_native(self); }
    fn switch_sheet_view(&mut self, idx: usize) -> bool { SheetApp::switch_sheet_view(self, idx) }
    fn finish_sheet_change(&mut self) { SheetApp::finish_sheet_change(self); }
    fn submit_room_sheet_tab_ops(
        &mut self,
        ops: Vec<sheetcore::tx::SheetTabOp>,
        label: Option<&str>,
    ) -> Result<(), String> {
        SheetApp::submit_room_sheet_tab_ops(self, ops, label)
    }
    fn open_csv_dialog(&mut self, path: &std::path::Path) { SheetApp::open_csv_dialog(self, path); }
    fn confirm_csv(&mut self, dlg: CsvDlg) { SheetApp::confirm_csv(self, dlg); }
    fn import_csv_choice(
        &mut self,
        path: &std::path::Path,
        delim: char,
        header: bool,
        enc: Option<sheetcore::csv::Encoding>,
        quote: char,
        text_cols: &[u32],
    ) {
        SheetApp::import_csv_choice(self, path, delim, header, enc, quote, text_cols);
    }
}

pub(crate) fn about_version_pill_text() -> String {
    format!("v{}", update::VERSION)
}

pub(crate) fn about_version_detail_text() -> String {
    let version = format!("版本 {}", update::FULL_VERSION);
    match option_env!("CELLAN_BUILD_COMMIT") {
        Some(rev) => format!("{version} · Git {}", &rev[..12]),
        None => version, // Source archives may lack Git. Signed builds require it in build.rs.
    }
}

pub(crate) fn append_crash_log(kind: &str, detail: &str) -> Option<PathBuf> {
    use std::io::Write;
    let dir = debug_flags::app_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("crash.log");
    if let Ok(md) = std::fs::metadata(&path) {
        if md.len() > 512 * 1024 {
            let prev = dir.join("crash.prev.log");
            let _ = std::fs::remove_file(&prev);
            let _ = std::fs::rename(&path, &prev);
        }
    }
    let thread_name = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_string();
    let ts = session_lock::now_secs();
    let entry = format!(
        "[{ts}] {} v{} [{kind}] thread={thread_name}\n{}\n\n",
        update::APP_NAME,
        update::VERSION,
        detail.trim()
    );
    let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    else {
        return None;
    };
    if f.write_all(entry.as_bytes()).is_ok() {
        let _ = f.flush();
        Some(path)
    } else {
        None
    }
}

fn show_fatal_error_box(title: &str, message: &str) {
    if is_headless_probe_env() {
        return;
    }
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn MessageBoxW(
                hwnd: *mut core::ffi::c_void,
                text: *const u16,
                caption: *const u16,
                utype: u32,
            ) -> i32;
        }
        const MB_OK_ICONERROR: u32 = 0x0000_0010;
        let msg_w: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
        let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let _ = MessageBoxW(
                core::ptr::null_mut(),
                msg_w.as_ptr(),
                title_w.as_ptr(),
                MB_OK_ICONERROR,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (title, message);
    }
}

fn install_crash_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "未知异常（panic）".to_string()
        };
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "未知位置".to_string());
        let detail = format!("{payload}\n位置：{loc}");
        let log_path = append_crash_log("PANIC", &detail);
        prev(info);
        // 主线程弹出致命提示框；后台线程在 panic=unwind 下不终止整个进程，写日志并投递主线程持久化告警条。
        let log_hint = log_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "%LOCALAPPDATA%\\CELLAN\\crash.log".to_string());
        if std::thread::current().name() == Some("main") {
            show_fatal_error_box(
                "CELLAN 运行异常",
                &format!(
                    "程序发生未预期异常并即将退出。\n\n详情：{payload}\n位置：{loc}\n\n诊断日志已写入：\n{log_hint}"
                ),
            );
        } else if let Ok(mut slot) = BG_PANIC_NOTICE.lock() {
            *slot = Some(format!(
                "请用“另存备份”保存到新文件，再与原文件或历史版本核对。{payload}（{loc}）。诊断日志已写入 {log_hint}。"
            ));
        }
    }));
}

fn main() -> eframe::Result<()> {
    // 独立 Python 沙箱子进程入口：在任何 GUI / 单实例锁 / %LOCALAPPDATA% / 崩溃弹窗初始化前直接运行并退出
    if std::env::args_os().any(|a| a == ai_sandbox::SANDBOX_WORKER_FLAG) {
        std::process::exit(ai_sandbox::run_worker_stdio());
    }
    sheetcore::office_compat::enable();
    sheetcore::formula::set_worker_idle_hook(recalc_sched::collect_current_thread_heap);
    // QA-07：进程起点，用于量「冷启动 → 首帧」「打开 → 可编辑」
    let _ = START.set(std::time::Instant::now());
    install_crash_hook();
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let mut initial_paths: Vec<PathBuf> = Vec::new();
    let mut auto_host = false;
    let mut auto_join: Option<String> = None;
    let mut auto_pass: Option<String> = None;
    let mut serve_updates_dir: Option<PathBuf> = None;
    let mut serve_updates_port: u16 = update::DEFAULT_UPDATE_PORT;
    let mut after_update_pid: Option<u32> = None;
    let mut i = 0usize;
    while i < raw_args.len() {
        let a = &raw_args[i];
        if a == "--host" {
            auto_host = true;
        } else if let Some(addr) = a.strip_prefix("--join=") {
            auto_join = Some(addr.to_string());
        } else if let Some(pw) = a.strip_prefix("--pass=") {
            auto_pass = Some(pw.to_string());
        } else if let Some(d) = a.strip_prefix("--serve-updates=") {
            serve_updates_dir = Some(PathBuf::from(d));
        } else if a == "--serve-updates" {
            if let Some(next) = raw_args.get(i + 1) {
                serve_updates_dir = Some(PathBuf::from(next));
                i += 1;
            }
        } else if let Some(p) = a.strip_prefix("--port=") {
            if let Ok(port_num) = p.trim().parse::<u16>() {
                if port_num > 0 {
                    serve_updates_port = port_num;
                }
            }
        } else if let Some(pid_s) = a.strip_prefix("--after-update=") {
            after_update_pid = pid_s.trim().parse::<u32>().ok();
        } else if !a.starts_with("--") {
            let p = single_instance::normalize_forward_path(PathBuf::from(a));
            // The open worker checks filesystem aliases before reading each workbook.
            if !initial_paths.contains(&p) {
                initial_paths.push(p);
            }
        }
        i += 1;
    }
    if let Some(dir) = serve_updates_dir {
        let _ = update::serve_updates_blocking(&dir, serve_updates_port);
        return Ok(());
    }
    if after_update_pid.is_some() {
        update::wait_for_old_process_and_cleanup(after_update_pid);
    }
    // 命令行注册关联：打包脚本/安装器可以直接调用
    if std::env::args().any(|a| a == "--register-assoc") {
        let Ok(exe) = std::env::current_exe() else { return Ok(()) };
        match single_instance::register_association(&exe) {
            Ok(_) => println!("已加入“打开方式”列表"),
            Err(e) => println!("注册失败：{e}"),
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--set-default") {
        let Ok(exe) = std::env::current_exe() else { return Ok(()) };
        match single_instance::set_default(&exe) {
            Ok(report) => println!("{}", report.format_status_message()),
            Err(e) => println!("设置失败：{e}"),
        }
        return Ok(());
    }

    // 单实例：双击或批量打开多个文件时统一并入同一窗口的多标签页，重复打开则聚焦到原标签页
    // 用 Rc<RefCell<..>> 是因为渲染后端重试时闭包会被构造多次
    let allow_handoff = !auto_host && auto_join.is_none();
    let instance_state = std::sync::Arc::new(std::sync::Mutex::new(
        single_instance::InstanceState {
            open_files: initial_paths.clone(),
            accept_new_tab: allow_handoff,
            wake_ctx: None,
        },
    ));
    let role = if allow_handoff && !is_headless_probe_env() {
        single_instance::claim_pending_with_port(
            single_instance::port(), &mut initial_paths, instance_state.clone(),
        )
    } else {
        single_instance::claim_paths(Vec::new(), instance_state.clone())
    };
    let open_requests = match role {
        single_instance::Role::FocusedExisting => {
            println!("已在此窗口中打开");
            return Ok(());
        }
        single_instance::Role::Primary(rx) => Some(rx),
        single_instance::Role::Standalone => None,
    };
    let open_requests = std::rc::Rc::new(std::cell::RefCell::new(open_requests));

    // 渲染后端：--renderer=wgpu|glow|auto 优先，其次 SC_BACKEND / SC_RENDERER，默认 auto：
    // Windows 本地桌面优先 wgpu 原生适配器，远程桌面优先 glow，启动失败时尝试另一个后端，
    // 并将探测成功的后端持久化到 profile ui.ini，避免后续启动重复探测。
    let cli_renderer = std::env::args()
        .skip(1)
        .filter_map(|a| a.strip_prefix("--renderer=").map(str::to_string))
        .last();
    let sc_backend = std::env::var("SC_BACKEND").ok();
    let sc_renderer = std::env::var("SC_RENDERER").ok();
    let want = ui_prefs::resolve_backend_request(
        cli_renderer.as_deref(),
        sc_backend.as_deref(),
        sc_renderer.as_deref(),
    );
    let boot_prefs = ui_prefs::UiPrefs::load();
    let win_w = std::env::var("SC_WIN_W")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .or_else(|| boot_prefs.win_w.filter(|&w| w >= 760.0))
        .unwrap_or(1440.0);
    let win_h = std::env::var("SC_WIN_H")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .or_else(|| boot_prefs.win_h.filter(|&h| h >= 420.0))
        .unwrap_or(900.0);
    let mut vp = egui::ViewportBuilder::default()
        .with_drag_and_drop(true)
        .with_inner_size([win_w, win_h])
        .with_min_inner_size([760.0, 420.0])
        .with_decorations(false)
        // 任务栏/Alt-Tab 图标：和 exe 里的 app.ico 同一张图
        .with_icon(std::sync::Arc::new(
            eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/app64.png"))
                .unwrap_or_default(),
        ))
        .with_title("CELLAN");
    let boot_theme = theme::AppTheme::from_u8(boot_prefs.theme).resolve();
    let enable_transparent_vp = !is_headless_probe_env()
        && win_chrome::should_enable_transparent_viewport(
            boot_prefs.mica_backdrop,
            boot_theme == theme::AppTheme::HighContrast,
            win_chrome::supports_win11_mica(),
        );
    win_chrome::set_viewport_transparent(enable_transparent_vp);
    if enable_transparent_vp {
        vp = vp.with_transparent(true);
    }
    if !is_headless_probe_env() {
        if let (Some(x), Some(y)) = (boot_prefs.win_x, boot_prefs.win_y) {
            if let Some((vx, vy)) = win_chrome::validate_window_position(x, y, win_w, win_h) {
                vp = vp.with_position([vx, vy]);
            }
        }
        if boot_prefs.win_maximized {
            vp = vp.with_maximized(true);
        }
    }
    let mut opts = eframe::NativeOptions {
        viewport: vp,
        ..Default::default()
    };
    #[cfg(feature = "wgpu")]
    {
        let present_policy = ui_prefs::wgpu_present_policy(ui_prefs::is_remote_desktop_session());
        opts.wgpu_options.present_mode = match present_policy.strategy {
            ui_prefs::WgpuPresentStrategy::VsyncLowLatency => {
                eframe::wgpu::PresentMode::AutoVsync
            }
            ui_prefs::WgpuPresentStrategy::RemoteDesktopNoVsync => {
                eframe::wgpu::PresentMode::AutoNoVsync
            }
        };
        opts.wgpu_options.desired_maximum_frame_latency =
            Some(present_policy.desired_maximum_frame_latency);
        win_chrome::install_surface_diag_logger(|detail| {
            let _ = append_crash_log("WGPU_SURFACE", detail);
        });
        opts.wgpu_options.on_surface_error =
            std::sync::Arc::new(win_chrome::handle_wgpu_surface_error);
        opts.wgpu_options.on_surface_present =
            Some(std::sync::Arc::new(win_chrome::note_wgpu_surface_present_ok));
        if let eframe::egui_wgpu::WgpuSetup::CreateNew(ref mut setup) = opts.wgpu_options.wgpu_setup
        {
            // wgpu 24 在 Windows 上总是编译 Vulkan，DX12 则取决于 Cargo feature。
            // 交给 wgpu 在已编译的原生后端中选择可呈现到当前窗口的适配器。
            #[cfg(windows)]
            if std::env::var_os("WGPU_BACKEND").is_none() {
                let native = eframe::wgpu::Instance::enabled_backend_features()
                    & (eframe::wgpu::Backends::DX12 | eframe::wgpu::Backends::VULKAN);
                if !native.is_empty() {
                    setup.instance_descriptor.backends = native;
                }
            }
            // 请求硬件 Dual-Source Blending（启用 DirectWrite ClearType 3×1 亚像素渲染）
            let prev_desc = setup.device_descriptor.clone();
            setup.device_descriptor = std::sync::Arc::new(move |adapter| {
                let mut desc = prev_desc(adapter);
                if adapter
                    .features()
                    .contains(eframe::wgpu::Features::DUAL_SOURCE_BLENDING)
                {
                    desc.required_features |= eframe::wgpu::Features::DUAL_SOURCE_BLENDING;
                }
                desc
            });
        }
    }
    let wgpu_api_requested = std::env::var("WGPU_BACKEND").is_ok_and(|s| !s.trim().is_empty());
    let (env_fp, auto_order) = ui_prefs::gpu_environment(wgpu_api_requested);
    let cached_backend = if !matches!(want.as_str(), "wgpu" | "glow") {
        ui_prefs::UiPrefs::load().cached_gpu_backend(&env_fp)
    } else {
        None
    };
    let plan = ui_prefs::plan_gpu_backends(
        &want,
        cached_backend,
        cfg!(feature = "wgpu"),
        cfg!(feature = "glow"),
        auto_order,
    );
    let candidates = plan.candidates;
    eprintln!(
        "[renderer] 候选 {:?}（请求 {want}，缓存 {:?}）",
        candidates,
        if plan.used_cache { cached_backend } else { None }
    );
    let force_fail = std::env::var("SC_FORCE_FAIL").ok();
    let grid_paste = std::rc::Rc::new(office_clipboard::shortcut::GridPaste::default());
    let mut attempt = 0usize;
    let mut failed_backends: Vec<String> = Vec::new();
    let result = loop {
        let which = candidates[attempt.min(candidates.len() - 1)];
        #[cfg(all(feature = "wgpu", feature = "glow"))]
        {
            opts.renderer = if which == "wgpu" {
                eframe::Renderer::Wgpu
            } else {
                eframe::Renderer::Glow
            };
        }
        #[cfg(all(feature = "wgpu", not(feature = "glow")))]
        {
            let _ = which;
            opts.renderer = eframe::Renderer::Wgpu;
        }
        #[cfg(all(not(feature = "wgpu"), feature = "glow"))]
        {
            let _ = which;
            opts.renderer = eframe::Renderer::Glow;
        }
        #[cfg(not(any(feature = "wgpu", feature = "glow")))]
        {
            let _ = which;
        }
        eprintln!("[renderer] 尝试 {which}");
        // 自检用：强制某个后端失败，验证回退路径
        if force_fail.as_deref() == Some(which) {
            let e = eframe::Error::AppCreation(Box::new(std::io::Error::other("forced")));
            eprintln!("[renderer] {which} 启动失败: forced");
            failed_backends.push(format!("{which}: forced"));
            if attempt + 1 >= candidates.len() {
                break Err(e);
            }
            attempt += 1;
            continue;
        }
        let persist_backend = if plan.is_auto && !wgpu_api_requested && force_fail.is_none() {
            Some((which, env_fp.clone()))
        } else {
            None
        };
        let r = run_app(
            &mut opts,
            grid_paste.clone(),
            initial_paths.clone(),
            auto_host,
            auto_join.clone(),
            auto_pass.clone(),
            open_requests.clone(),
            instance_state.clone(),
            persist_backend,
        );
        match r {
            Ok(()) => break Ok(()),
            Err(e) => {
                eprintln!("[renderer] {which} 启动失败: {e}");
                failed_backends.push(format!("{which}: {e}"));
                if plan.is_auto && plan.used_cache && attempt == 0 && force_fail.is_none() {
                    ui_prefs::reset_cached_gpu_backend();
                }
                if attempt + 1 >= candidates.len() {
                    break Err(e);
                }
                attempt += 1;
            }
        }
    };
    if result.is_err() {
        let summary = failed_backends.join("\n");
        let log_path = append_crash_log("STARTUP_ERROR", &summary);
        let log_display = log_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "%LOCALAPPDATA%\\CELLAN\\crash.log".to_string());
        let msg = format!(
            "CELLAN 无法初始化图形界面（已自动尝试 DirectX 12 / WARP 与 OpenGL 3.3 渲染后端）。\n\n错误详情：\n{summary}\n\n建议更新显卡驱动后重试；诊断日志已写入：\n{log_display}"
        );
        show_fatal_error_box("CELLAN 启动失败", &msg);
    }
    // run_native has returned. The workbook and its file locks are gone.
    // Do not accept file-open forwards while finishing delayed clipboard formats.
    if let Ok(mut state) = instance_state.lock() {
        state.accept_new_tab = false;
        state.open_files.clear();
        state.wake_ctx = None;
    }
    // Saves report "已保存" before their version-history copy is written; finish those first.
    document_tasks::drain_async_legacy_timeline(document_tasks::LEGACY_TIMELINE_EXIT_DRAIN);
    office_clipboard::delayed::finish_after_gui_exit();
    result
}

#[allow(clippy::too_many_arguments)]
fn run_app(
    opts: &mut eframe::NativeOptions,
    grid_paste: std::rc::Rc<office_clipboard::shortcut::GridPaste>,
    initial_paths: Vec<PathBuf>,
    auto_host: bool,
    auto_join: Option<String>,
    auto_pass: Option<String>,
    open_requests: std::rc::Rc<std::cell::RefCell<Option<std::sync::mpsc::Receiver<PathBuf>>>>,
    instance_state: std::sync::Arc<std::sync::Mutex<single_instance::InstanceState>>,
    persist_backend: Option<(&'static str, String)>,
) -> Result<(), eframe::Error> {
    let mut options = opts.clone();
    grid_paste.install(&mut options);
    eframe::run_native(
        "cellan",
        options,
        {
            let initial_paths = initial_paths.clone();
            let auto_join = auto_join.clone();
            let open_requests = open_requests.clone();
            Box::new(move |cc| {
                // 到达 AppCreator 说明窗口与图形上下文已初始化成功；在 SheetApp 加载 UiPrefs 前持久化，
                // 避免后续保存偏好时覆盖已探测成功的后端。
                if let Some((backend, fp)) = persist_backend.as_ref() {
                    ui_prefs::persist_probed_gpu_backend(backend, fp);
                }
                let first_initial = initial_paths.first().cloned();
                let mut app = SheetApp::new_with_paths(cc, initial_paths.clone());
                grid_paste.attach(cc);
                win_chrome::install_snap_layouts(cc);
                app.clipboard.grid_paste = Some(grid_paste);
                app.app.open_requests = open_requests.borrow_mut().take();
                app.app.allow_instance_handoff = !auto_host && auto_join.is_none();
                app.apply_cold_start_mode(first_initial.as_deref(), auto_host, auto_join.is_some());
                if std::env::var("SC_SHOW_HOME").is_ok() {
                    app.wb = templates::build(0);
                    app.doc.calc.deps = sheetcore::formula::deps::Deps::build(&app.wb).into();
                    app.workspace.has_open_workbook = true;
                    app.workspace.show_start = true;
                }
                if let Ok(mut st) = instance_state.lock() {
                    st.wake_ctx = Some(cc.egui_ctx.clone());
                }
                app.app.shared_instance_state = Some(instance_state.clone());
                if let Some(pw) = auto_pass.clone() {
                    app.doc.collab.room_password = pw;
                }
                // 打开文件是异步的：共享/加入要等表读进来再执行，
                // 否则宿主快照是空的（客户端只会收到 0 条操作）
                if first_initial.is_some() {
                    app.tasks.pending_host = auto_host;
                    app.tasks.pending_join = auto_join.clone();
                } else if auto_host {
                    app.start_host();
                } else if let Some(addr) = auto_join.clone() {
                    app.dialogs.collab_chart_app.join_addr = addr;
                    app.join_shared();
                }
                Ok(app)
            })
        },
    )
}

/// 画一条边框线（支持双线/虚线/点线）
fn accounting_underlines(rect: Rect, double: bool, color: Color32) -> impl Iterator<Item = egui::Shape> {
    (0..=u8::from(double)).filter(move |_| rect.width() > 6.0).map(move |i| {
        let y = rect.bottom() - 2.0 - f32::from(i) * 2.0;
        egui::Shape::line_segment([egui::pos2(rect.left() + 3.0, y), egui::pos2(rect.right() - 3.0, y)], Stroke::new(1.0_f32, color))
    })
}

fn draw_edge(painter: &egui::Painter, a: egui::Pos2, b: egui::Pos2, bd: &sheetcore::style::Border) {
    border_lines::paint(painter, a, b, bd.style, egui::Color32::from_rgb(bd.color[0], bd.color[1], bd.color[2]), 1.0);
}

/// 把 "alt+down" / "ctrl+s" 这类写法转成（修饰键，按键）（验收探针用）。
fn char_to_key(ch: char) -> Option<egui::Key> {
    Some(match ch.to_ascii_uppercase() {
        '0' => egui::Key::Num0,
        '1' => egui::Key::Num1,
        '2' => egui::Key::Num2,
        '3' => egui::Key::Num3,
        '4' => egui::Key::Num4,
        '5' => egui::Key::Num5,
        '6' => egui::Key::Num6,
        '7' => egui::Key::Num7,
        '8' => egui::Key::Num8,
        '9' => egui::Key::Num9,
        'A' => egui::Key::A,
        'B' => egui::Key::B,
        'C' => egui::Key::C,
        'D' => egui::Key::D,
        'E' => egui::Key::E,
        'F' => egui::Key::F,
        'G' => egui::Key::G,
        'H' => egui::Key::H,
        'I' => egui::Key::I,
        'J' => egui::Key::J,
        'K' => egui::Key::K,
        'L' => egui::Key::L,
        'M' => egui::Key::M,
        'N' => egui::Key::N,
        'O' => egui::Key::O,
        'P' => egui::Key::P,
        'Q' => egui::Key::Q,
        'R' => egui::Key::R,
        'S' => egui::Key::S,
        'T' => egui::Key::T,
        'U' => egui::Key::U,
        'V' => egui::Key::V,
        'W' => egui::Key::W,
        'X' => egui::Key::X,
        'Y' => egui::Key::Y,
        'Z' => egui::Key::Z,
        _ => return None,
    })
}

fn parse_key_spec(spec: &str) -> Option<(egui::Modifiers, egui::Key)> {
    let mut mods = egui::Modifiers::default();
    let mut key = None;
    for part in spec.split('+') {
        match part.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods.ctrl = true,
            "alt" => mods.alt = true,
            "shift" => mods.shift = true,
            "down" => key = Some(egui::Key::ArrowDown),
            "up" => key = Some(egui::Key::ArrowUp),
            "enter" | "return" => key = Some(egui::Key::Enter),
            "escape" | "esc" => key = Some(egui::Key::Escape),
            "s" => key = Some(egui::Key::S),
            "a" => key = Some(egui::Key::A),
            "tab" => key = Some(egui::Key::Tab),
            "pagedown" | "page_down" => key = Some(egui::Key::PageDown),
            "pageup" | "page_up" => key = Some(egui::Key::PageUp),
            "home" => key = Some(egui::Key::Home),
            "end" => key = Some(egui::Key::End),
            "space" => key = Some(egui::Key::Space),
            "f2" => key = Some(egui::Key::F2),
            "f4" => key = Some(egui::Key::F4),
            "f10" => key = Some(egui::Key::F10),
            "left" => key = Some(egui::Key::ArrowLeft),
            "right" => key = Some(egui::Key::ArrowRight),
            "delete" => key = Some(egui::Key::Delete),
            "backspace" => key = Some(egui::Key::Backspace),
            "z" => key = Some(egui::Key::Z),
            "f" => key = Some(egui::Key::F),
            "h" => key = Some(egui::Key::H),
            "g" => key = Some(egui::Key::G),
            "v" => key = Some(egui::Key::V),
            "w" => key = Some(egui::Key::W),
            "c" => key = Some(egui::Key::C),
            "q" => key = Some(egui::Key::Q),
            "x" => key = Some(egui::Key::X),
            "b" => key = Some(egui::Key::B),
            "i" => key = Some(egui::Key::I),
            "u" => key = Some(egui::Key::U),
            "o" => key = Some(egui::Key::O),
            "n" => key = Some(egui::Key::N),
            "p" => key = Some(egui::Key::P),
            other => eprintln!("[keyseq] 未知按键 {other}"),
        }
    }
    // Windows 上 winit 会同时给出 ctrl 和 command；探针也照这个约定来，
    // 否则 Ctrl+S 这类用 modifiers.command 判断的快捷键收不到。
    if mods.ctrl {
        mods.command = true;
    }
    key.map(|k| (mods, k))
}


impl ctx_menu_ops::CtxMenuHost for SheetApp {
    fn ctx_mut(&mut self) -> ctx_menu_ops::CtxMenuCtx<'_> {
        ctx_menu_ops::CtxMenuCtx {
            wb: &mut self.wb,
            sheet_idx: self.sheet_idx,
            sel: self.sel,
            status: &mut self.status,
            cell_sheet: &mut self.dialogs.cell_sheet,
            audit_blame_popup: &mut self.dialogs.review.audit_blame_popup,
            fmt_tab: &mut self.dialogs.format.fmt_tab,
        }
    }

    fn sel_rect(&self) -> (u32, u32, u32, u32) {
        SheetApp::sel_rect(self)
    }

    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> {
        SheetApp::sel_rects(self)
    }

    fn switch_sheet_view(&mut self, idx: usize) -> bool {
        SheetApp::switch_sheet_view(self, idx)
    }

    fn commit_peer_eq_meta(
        &mut self,
        sheet: usize,
        label: &str,
        kind: sheetcore::sync::SheetMetaKind,
    ) -> Result<bool, String> {
        SheetApp::commit_peer_eq_meta(self, sheet, label, kind)
    }

    fn exec_op(&mut self, op: ctx_menu_ops::CtxHostOp, ctx: &egui::Context) {
        use ctx_menu_ops::CtxHostOp as Op;
        match op {
            Op::ClipCopy { cut } => self.clip_copy(cut, ctx),
            Op::ClipPaste => self.paste_clipboard(false, None),
            Op::PasteSpecialApply => self.paste_special_apply(ctx),
            Op::PasteValuesVisible => self.paste_values_visible(ctx),
            Op::PasteAsPicture => self.paste_as_picture(ctx),
            Op::Structural(s) => {
                let repeat_act = match &s {
                    sheetcore::structural::Structural::InsertRows { .. } => RepeatAction::InsertRows,
                    sheetcore::structural::Structural::DeleteRows { .. } => RepeatAction::DeleteRows,
                    sheetcore::structural::Structural::InsertCols { .. } => RepeatAction::InsertCols,
                    sheetcore::structural::Structural::DeleteCols { .. } => RepeatAction::DeleteCols,
                };
                let gen_before = self.doc_gen;
                self.structural(s);
                if self.doc_gen != gen_before {
                    self.set_repeat_action(repeat_act);
                }
            }
            Op::InsertAxisMulti { is_col, after, count } => {
                let gen_before = self.doc_gen;
                structural_ops::insert_axis_multi(self, is_col, after, count);
                if self.doc_gen != gen_before {
                    self.set_repeat_action(if is_col {
                        RepeatAction::InsertCols
                    } else {
                        RepeatAction::InsertRows
                    });
                }
            }
            Op::InsertInterleavedAxis { is_col } => {
                let gen_before = self.doc_gen;
                structural_ops::insert_interleaved_axis(self, is_col);
                if self.doc_gen != gen_before {
                    self.set_repeat_action(if is_col {
                        RepeatAction::InsertCols
                    } else {
                        RepeatAction::InsertRows
                    });
                }
            }
            Op::InsertCopiedAxis { is_col } => self.insert_copied_axis(is_col),
            Op::ShiftCells { insert, shift_left } => self.shift_cells(insert, shift_left),
            Op::DeleteRowsRange { r1, r2 } => {
                let gen_before = self.doc_gen;
                self.delete_rows_range(r1, r2);
                if self.doc_gen != gen_before {
                    self.set_repeat_action(RepeatAction::DeleteRows);
                }
            }
            Op::DeleteAxisIntervals { is_col, intervals } => {
                let gen_before = self.doc_gen;
                structural_ops::delete_axis_intervals(self, is_col, intervals);
                if self.doc_gen != gen_before {
                    self.set_repeat_action(if is_col {
                        RepeatAction::DeleteCols
                    } else {
                        RepeatAction::DeleteRows
                    });
                }
            }
            Op::DeleteEmptyRowsInSel => self.delete_empty_rows_in_sel(),
            Op::DeleteEmptyColsInSel => self.delete_empty_cols_in_sel(),
            Op::ClearValues => self.clear_values(),
            Op::ClearAll => self.clear_all(),
            Op::ClearFormats => self.clear_formats(),
            Op::ClearDataKeepFormulas => self.clear_data_keep_formulas(),
            Op::ClearFormulasKeepValues => self.clear_formulas_keep_values(),
            Op::OpenDedupDialog => self.open_dedup_dialog(),
            Op::ClearErrorsInSel => self.clear_errors_in_sel(),
            Op::ClearDvInSel => self.clear_dv_in_sel(),
            Op::ClearCommentsInSel => self.clear_comments_in_sel(),
            Op::ClearHyperlinksInSel => self.clear_hyperlinks_in_sel(),
            Op::DeletePicturesAndTextBoxesInSel => self.delete_pictures_and_textboxes_in_sel(),
            Op::StartFilter => self.start_filter(),
            Op::ClearFilterCriteria => { self.clear_filter_criteria(); }
            Op::ReapplyFilter => { self.reapply_filter(); }
            Op::DisableFilter => { self.disable_filter(); }
            Op::RequestSort { col, asc } => self.request_sort(col, asc),
            Op::RequestMultiSort => { self.request_multi_sort(); }
            Op::OpenFormatDialog => self.open_format_dialog(),
            Op::OpenDataTool(action) => self.open_data_tool(action),
            Op::InvokeAiQuickAction(kind) => self.invoke_ai_quick_action(kind),
            Op::OpenHyperlinkAtSel => self.open_hyperlink_at_sel(),
            Op::OpenHyperlinkDialog => { self.open_hyperlink_dialog(); }
            Op::PreviewCellImageAtSel => {
                self.open_image_viewer_for_cell(
                    self.sheet_idx,
                    self.sel.0,
                    self.sel.1,
                    ctx.cumulative_pass_nr(),
                );
            }
            Op::FloatCellImagesInSel { clear_source } => {
                self.float_selected_cell_images(clear_source);
            }
            Op::SaveCellImageAtSel => self.save_cell_image_at_sel(),
            Op::OpenBatchImageConvert => {
                self.open_batch_image_tools(crate::cell_images::batch_ui::BatchImageTab::Convert);
            }
            Op::ToggleMerge(m) => self.toggle_merge(m),
            Op::OpenNoteEditor => self.open_note_editor(Some(ctx)),
            Op::DeleteComments(lbl) => self.delete_comments_in_selection(lbl),
            Op::FilterByCellValue => self.filter_by_cell_value(),
            Op::FilterByCellFillColor => self.filter_by_cell_fill_color(),
            Op::FilterByCellFontColor => self.filter_by_cell_font_color(),
            Op::AutofitSelRows => self.autofit_sel_rows(ctx),
            Op::AutofitSelCols => self.autofit_sel_cols(ctx),
            Op::SetRowsHiddenUndoable { r1, r2, hidden } => self.set_rows_hidden_undoable(r1, r2, hidden),
            Op::SetColsHiddenUndoable { c1, c2, hidden } => self.set_cols_hidden_undoable(c1, c2, hidden),
            Op::SetAxisHiddenIntervals { is_col, intervals, hidden } => {
                if is_col {
                    structural_ops::set_cols_hidden_intervals_undoable(self, &intervals, hidden);
                } else {
                    structural_ops::set_rows_hidden_intervals_undoable(self, &intervals, hidden);
                }
            }
            Op::FreezeToAxis { is_col, idx } => structural_ops::freeze_to_axis(self, is_col, idx),
            Op::UnfreezePanes => structural_ops::unfreeze_panes(self),
            Op::GroupAxis { is_col } => {
                if is_col {
                    self.group_cols();
                } else {
                    self.group_rows();
                }
            }
            Op::UngroupAxis { is_col } => {
                if is_col {
                    self.ungroup_cols();
                } else {
                    self.ungroup_rows();
                }
            }
            Op::ClearOutline => self.clear_outline(),
            Op::HeadCopyStat { is_col, bit } => self.copy_head_stat(ctx, is_col, bit),
            Op::HeadStatFormula { target, func } => self.apply_head_stat_formula(target, func),
            Op::InsertSheetAfter(i) => self.insert_sheet_after(i),
            Op::DeleteSheet(i) => self.delete_sheet(i),
            Op::DuplicateSheet(i) => self.duplicate_sheet(i),
            Op::HideCurrentSheet => self.hide_current_sheet(),
            Op::SelectAllSheets => {
                if !self.finish_pending_edit() {
                    return;
                }
                let visible: Vec<usize> = self
                    .wb
                    .sheets
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !s.is_hidden())
                    .map(|(i, _)| i)
                    .collect();
                self.interaction.selected_sheets.clear();
                if visible.len() > 1 {
                    self.interaction.selected_sheets.extend(visible);
                    self.status = format!(
                        "[工作组] 已选中 {} 张工作表（同步编辑）",
                        self.interaction.selected_sheets.len()
                    );
                }
            }
            Op::UngroupSheets => {
                self.interaction.clear_sheet_group();
                self.status = crate::i18n::pick("已取消工作表成组", "Sheets ungrouped").into();
            }
            Op::OpenProtectSheetDialog => self.open_protect_sheet_dialog(),
            Op::RunPivotCommand(cmd) => { self.run_pivot_command(cmd); }
            Op::PivotQuickSort(m) => { self.pivot_quick_sort(m); }
            Op::PivotOpenMoreSortDialog => { self.pivot_open_more_sort_dialog(); }
            Op::PivotQuickSetAgg(a) => { self.pivot_quick_set_agg(a); }
            Op::PivotQuickSetShowAs(sa) => { self.pivot_quick_set_show_as(sa); }
            Op::PivotExpandOrCollapse { collapse, entire_field } => { self.pivot_expand_or_collapse_at_sel(collapse, entire_field); }
            Op::PivotExpandToLevel { is_row, depth } => { self.pivot_expand_to_level_at_sel(is_row, depth); }
            Op::PivotFilterKeepOrHide(keep) => { self.pivot_filter_keep_or_hide_selected(keep); }
            Op::PivotClearActiveFieldFilter => { self.pivot_clear_active_field_filter(); }
            Op::PivotOpenFilterPopup(mode) => { self.pivot_open_filter_popup_for_sel(mode); }
            Op::PivotMoveSelectedItem(dir) => { self.pivot_move_selected_item(dir); }
            Op::PivotMoveActiveField(op) => { self.pivot_move_active_field(op); }
            Op::PivotToggleSubtotalAtSel => { self.pivot_toggle_subtotal_at_sel(); }
            Op::PivotToggleSubtotalAxisField { is_row, field_idx } => { self.pivot_toggle_subtotal_for_axis_field(is_row, field_idx); }
            Op::PivotSetSubtotalAuto(auto) => { self.pivot_set_subtotal_mode_at_sel(auto); }
            Op::PivotToggleSubtotalCustomAgg(agg) => { self.pivot_toggle_subtotal_custom_agg_at_sel(agg); }
            Op::PivotRemoveActiveField => { self.pivot_remove_active_field(); }
            Op::PivotRemoveGrandTotalAtSel => { self.pivot_remove_grand_total_at_sel(); }
            Op::PivotOpenFieldSettingsAtSel => { self.pivot_open_field_settings_at_sel(); }
        }
    }
}

#[cfg(test)]
mod wave5_ui_tests;

#[cfg(test)]
mod perf_typing_input_tests;

#[cfg(test)]
mod shared_perf_tests;

#[cfg(test)]
mod perf_blindspot_tests;

#[cfg(test)]
mod m41_integrity_tests;

#[cfg(test)]
mod m5_equivalence_tests;

#[cfg(test)]
mod edit_contract_tests;

#[cfg(test)]
mod m5p1_canvas;

#[cfg(test)]
mod m5p1_edit_tests;

#[cfg(test)]
mod aesthetics_settings_tests;

fn notice_tag_preserved_across_save_as(tag: Option<&str>) -> bool {
    matches!(
        tag,
        Some(
            "collab_fw_blocked"
                | "collab_join_blocked_dirty"
                | "collab_join_denied"
                | "collab_lease_lost"
        )
    )
}

#[cfg(test)]
mod lock_host_ocr_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn host_heartbeat_self_fences_and_drops_write_guard_after_sustained_lease_failure() {
        let env = test_env::TestEnv::new("h10-heartbeat-self-fence");
        let path = env.path("hb-fence/ledger.xlsx");
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(&path, b"workbook").unwrap();

        // Block `.~CELLAN` with a regular file so every `.lock`/`.elect` renewal fails.
        let blocker = dir.join(".~CELLAN");
        std::fs::write(&blocker, b"block-sidecar-dir").unwrap();

        let mut hb = HostHeartbeat::start_with_interval(
            path.clone(),
            7878,
            "主持人".into(),
            "sess-h10-fence".into(),
            session_lock::now_ms(),
            "sec".into(),
            None,
            None,
            None,
            true,
            Duration::from_millis(25),
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut lease_lost = None;
        while Instant::now() < deadline {
            if let Some(reason) = hb.take_status().lease_lost {
                lease_lost = Some(reason);
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let reason = lease_lost.expect("HostHeartbeat must emit lease_lost after sustained failure");
        assert!(!reason.is_empty());

        // The signal comes before any clean-up I/O, so the guard follows a moment later.
        let writable = |path: &std::path::Path| {
            let end = Instant::now() + Duration::from_secs(5);
            loop {
                if std::fs::OpenOptions::new().write(true).open(path).is_ok() {
                    return true;
                }
                if Instant::now() >= end {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        assert!(writable(&path), "WriteGuard must be released upon lease self-fence");

        // Even after the filesystem recovers and trigger_now() is called, the self-fenced
        // heartbeat must never resurrect `.lock` or `.elect`.
        std::fs::remove_file(&blocker).unwrap();
        hb.trigger_now();
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            session_lock::read(&path).is_none(),
            "self-fenced HostHeartbeat must never rewrite .lock after recovery"
        );
        assert!(!session_lock::elect_path(&path).exists());
        hb.stop();
    }

    #[test]
    fn host_waking_after_its_lease_lapsed_yields_to_the_live_successor() {
        let env = test_env::TestEnv::new("n2-successor-after-sleep");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        for lapsed in [false, true] {
            let path = env.path(if lapsed { "lapsed.xlsx" } else { "current.xlsx" });
            std::fs::write(&path, b"workbook").unwrap();
            // The other card started later, so the plain tiebreak would favour this host.
            session_lock::write_session(&path, &addr, "successor", "sess-new", 2000).unwrap();
            let mut hb = HostHeartbeat::start_with_interval(
                path.clone(), 7878, "old host".into(), "sess-old".into(), 1000,
                "s".into(), None, None, None, false, Duration::from_secs(3600),
            );
            if lapsed {
                hb.shared.0.lock().unwrap().renewed_at = Instant::now() - Duration::from_secs(60);
            }
            hb.trigger_now();
            let end = Instant::now() + Duration::from_secs(10);
            let mut yielded = false;
            while !yielded && hb.beats() == 0 {
                assert!(Instant::now() < end);
                yielded = hb.take_status().conflict_winner.is_some();
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(yielded, lapsed);
            let owner = session_lock::read(&path).unwrap().session;
            assert_eq!(owner, if lapsed { "sess-new" } else { "sess-old" });
            hb.stop();
        }
    }

    #[test]
    fn stuck_renewal_is_reported_by_the_ui_thread_and_stops_the_heartbeat() {
        let env = test_env::TestEnv::new("n6-stuck-renewal");
        let path = env.path("n6.xlsx");
        std::fs::write(&path, b"workbook").unwrap();
        let mut hb = HostHeartbeat::start_with_interval(
            path.clone(), 7878, "host".into(), "sess-n6".into(), session_lock::now_ms(),
            "s".into(), None, None, None, false, Duration::from_secs(3600),
        );
        let now = host_lease::awake_now();
        // The thread sits in a renewal that never returned.
        hb.shared.0.lock().unwrap().lease.begin_beat(now, Duration::ZERO, Duration::ZERO);
        assert!(hb.take_status_at(now + Duration::from_secs(19)).lease_lost.is_none());
        assert!(hb.take_status_at(now + Duration::from_secs(21)).lease_lost.is_some());
        assert!(hb.shared.0.lock().unwrap().stopped, "a late reply must not publish the card again");
        assert!(hb.take_status_at(now + Duration::from_secs(60)).lease_lost.is_none());
        hb.stop();
        assert!(session_lock::read(&path).is_none());
    }

    #[test]
    fn host_heartbeat_self_fences_on_foreign_unreachable_fresh_without_clobbering_lock() {
        let env = test_env::TestEnv::new("h11-heartbeat-unreachable-fresh");
        let path = env.path("hb-uf/ledger.xlsx");
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(&path, b"workbook").unwrap();

        // Foreign host holds both `.elect` and an `UnreachableButFresh` `.lock` card.
        assert!(session_lock::claim_election_for(&path, "sess-foreign"));
        session_lock::write_session_full(
            &path,
            "office.test:7878",
            &[],
            "新主持人",
            "sess-foreign",
            2000,
            "",
            Some(1),
        )
        .unwrap();

        // Zombie host wakes with an earlier started_ms (1000 < 2000) and equal peer count (1):
        // because the foreign host is UnreachableButFresh AND owns `.elect`, zombie host must
        // immediately self-fence via `lease_lost` (not `conflict_winner`) and never overwrite `.lock`.
        let mut hb = HostHeartbeat::start_with_interval(
            path.clone(),
            7879,
            "旧主持人".into(),
            "sess-zombie".into(),
            1000,
            "sec".into(),
            None,
            None,
            None,
            true,
            Duration::from_millis(30),
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got_lease_lost = None;
        let mut got_conflict_winner = None;
        while Instant::now() < deadline {
            let st = hb.take_status();
            if st.conflict_winner.is_some() {
                got_conflict_winner = st.conflict_winner;
            }
            if st.lease_lost.is_some() {
                got_lease_lost = st.lease_lost;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            got_conflict_winner.is_none(),
            "unreachable firewalled foreign host must demote via lease_lost, not conflict_winner"
        );
        let reason = got_lease_lost.expect("expected immediate lease_lost on foreign UnreachableButFresh");
        assert!(reason.contains("新主持人"), "reason should name foreign host: {reason}");
        assert_eq!(
            session_lock::read(&path).unwrap().session,
            "sess-foreign",
            "foreign .lock must remain intact"
        );
        // stop() joins the thread, which releases the guard before it exits.
        hb.stop();
        assert!(
            std::fs::OpenOptions::new().write(true).open(&path).is_ok(),
            "WriteGuard must be released on foreign UnreachableButFresh self-fence"
        );
    }

    #[test]
    fn session_monitor_emits_initial_discovery_done_for_local_active_tab() {
        let env = test_env::TestEnv::new("h8-active-local-discovery");
        let path = env.path("local.xlsx");
        std::fs::write(&path, b"workbook").unwrap();

        let cfg = SessionMonitorConfig {
            doc_uid: 42,
            path: Some(path),
            auto_share: true,
            auto_share_forced: false,
            connected: false,
            hosting: false,
            room_lost: false,
            ..Default::default()
        };
        let mon = SessionMonitor::start(cfg, Vec::new(), egui::Context::default());
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_done = false;
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            match mon.evt_rx.recv_timeout(rem) {
                Ok((_, SessionMonitorEvent::InitialDiscoveryDone)) => {
                    saw_done = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        mon.stop();
        assert!(
            saw_done,
            "SessionMonitor must emit InitialDiscoveryDone for local active tab when !can_auto"
        );
    }

    #[test]
    fn backup_restore_current_guard_and_save_as_notice_preservation() {
        let env = test_env::TestEnv::new("c2-m3-backup-and-notice-guards");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        let path = env.path("shared.xlsx");
        app.wb.path = Some(path.clone());

        let fire_restore = |app: &mut SheetApp| {
            app.apply_backup_host_effects(
                &ctx,
                vec![backup_center::BackupHostEffect::RequestRestoreCurrent {
                    doc_id: "doc-1".into(),
                    snap_id: "snap-1".into(),
                    password: None,
                }],
            );
        };

        // 1. room_lost blocks RequestRestoreCurrent even when net is None
        app.doc.collab.room_lost = true;
        fire_restore(&mut app);
        assert_eq!(app.app.backup_center.pending_job_count_for_test(), 0);
        app.doc.collab.room_lost = false;

        // 2. shared_client_source (shared_source_requires_host) blocks RequestRestoreCurrent
        app.doc.collab.shared_client_source = Some((app.doc_uid, path.clone()));
        assert!(app.shared_source_requires_host());
        fire_restore(&mut app);
        assert_eq!(app.app.backup_center.pending_job_count_for_test(), 0);
        app.doc.collab.shared_client_source = None;

        // 3. awaiting_initial_discovery blocks RequestRestoreCurrent
        app.doc.collab.awaiting_initial_discovery = true;
        fire_restore(&mut app);
        assert_eq!(app.app.backup_center.pending_job_count_for_test(), 0);
        app.doc.collab.awaiting_initial_discovery = false;

        // 4. pending_host_start blocks RequestRestoreCurrent
        let (_tx, rx) = std::sync::mpsc::channel();
        app.doc.collab.pending_host_start = Some(doc_session::PendingHostStart {
            doc_uid: app.doc_uid,
            wb_epoch: app.workspace.wb_epoch,
            path: Some(path.clone()),
            kind: doc_session::HostStartKind::AutoJoin,
            allow_auto_join: true,
            cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            rx,
        });
        fire_restore(&mut app);
        assert_eq!(app.app.backup_center.pending_job_count_for_test(), 0);
        app.doc.collab.pending_host_start = None;

        // 5. ready_host_start blocks RequestRestoreCurrent
        app.doc.collab.ready_host_start = Some(doc_session::ReadyHostStart {
            session_id: "sess-ready".into(),
            started_ms: 100,
            election: None,
            is_remote_share: true,
            is_promotion: false,
            wake_ctx: None,
        });
        fire_restore(&mut app);
        assert_eq!(app.app.backup_center.pending_job_count_for_test(), 0);
        app.doc.collab.ready_host_start = None;

        // M3: NoticeAction::SaveAs preserves all four persistent collab notice tags
        for tag in [
            "collab_fw_blocked",
            "collab_join_blocked_dirty",
            "collab_join_denied",
            "collab_lease_lost",
        ] {
            assert!(
                notice_tag_preserved_across_save_as(Some(tag)),
                "tag {tag} must stay visible if user cancels Save As"
            );
        }
        assert!(!notice_tag_preserved_across_save_as(Some("save_failed")));
        assert!(!notice_tag_preserved_across_save_as(None));
    }

    #[test]
    fn h10_request_restore_current_blocks_signed_file_sharing_and_plaintext_downgrade() {
        let env = test_env::TestEnv::new("h10-request-restore-ui-guards");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        let path = env.path("guarded.xlsx");
        app.wb.path = Some(path.clone());

        let fire = |app: &mut SheetApp| {
            app.apply_backup_host_effects(
                &ctx,
                vec![backup_center::BackupHostEffect::RequestRestoreCurrent {
                    doc_id: "doc-guard".into(),
                    snap_id: "snap-plain".into(),
                    password: None,
                }],
            );
        };

        // (a) Digitally signed workbook is rejected before dispatching worker job.
        app.wb.document_signature_source = Some([0x22; 32]);
        fire(&mut app);
        assert_eq!(app.app.backup_center.pending_job_count_for_test(), 0);
        let (msg_a, err_a) = app.app.backup_center.last_feedback_for_test().unwrap();
        assert!(err_a && msg_a.contains("数字签名") && msg_a.contains("在新标签打开"), "{msg_a}");
        app.wb.document_signature_source = None;

        // (b) Unauthorized write-reservation (`file_sharing.requires_password()`) is rejected.
        let mut sharing = sheetcore::file_sharing::FileSharing::new(
            false,
            "Owner".into(),
            Some(sheetcore::protection::legacy_hash("modpw")),
        );
        assert!(sharing.requires_password());
        app.wb.file_sharing = Some(sharing.clone());
        fire(&mut app);
        assert_eq!(app.app.backup_center.pending_job_count_for_test(), 0);
        let (msg_b, err_b) = app.app.backup_center.last_feedback_for_test().unwrap();
        assert!(err_b && msg_b.contains("修改密码") && msg_b.contains("在新标签打开"), "{msg_b}");
        assert!(sharing.authorize("modpw"));
        app.wb.file_sharing = None;

        // (c) Encrypted workbook refuses known same-extension plaintext snapshot in catalog.
        app.wb.encryption = Some(sheetcore::crypto::EncryptionSettings {
            password: "open-pw".into(),
            spin: 1000,
        });
        app.app
            .backup_center
            .seed_current_doc_snapshots_for_test(vec![
                backup_center::types::BackupSnapshotItem {
                    doc_id: "doc-guard".into(),
                    snap_id: "snap-plain".into(),
                    ext: "xlsx".into(),
                    is_encrypted: false,
                    ..Default::default()
                },
            ]);
        fire(&mut app);
        assert_eq!(app.app.backup_center.pending_job_count_for_test(), 0);
        let (msg_c, err_c) = app.app.backup_center.last_feedback_for_test().unwrap();
        assert!(err_c && msg_c.contains("明文") && msg_c.contains("在新标签打开"), "{msg_c}");
    }

    #[test]
    fn h13_set_workbook_open_password_invalidates_recovery_and_overwrites_plaintext_draft() {
        let env = test_env::TestEnv::new("h13-open-pw-recovery-encrypt");
        let saved_path = env.path("payroll.xlsx");
        let seed = sheetcore::Workbook::new_blank();
        sheetcore::xlsx::save_atomic(&saved_path, &seed).unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.wb = sheetcore::xlsx::load(&saved_path).unwrap();
        app.app.autosave = false;
        app.app.prefs.autorecover = true;
        app.app.prefs.autorecover_secs = 60;
        let uid = app.doc_uid;
        let entry = recovery::build_entry(uid, "payroll.xlsx", Some(&saved_path), false);

        // 1. Edit workbook and let AutoRecover write a plaintext draft on disk.
        app.wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::text("机密工资单"),
                formula: None,
            },
        );
        app.wb.dirty = true;
        app.doc_gen = app.doc_gen.wrapping_add(1);
        app.app.recovery_last_tick =
            std::time::Instant::now() - std::time::Duration::from_secs(130);

        let wait_saved = |app: &mut SheetApp, expected_gen: u64| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while app.app.recovery_saved_gen.get(&uid) != Some(&expected_gen) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "recovery snapshot for gen {expected_gen} timed out (saved={:?}, inflight={:?})",
                    app.app.recovery_saved_gen.get(&uid),
                    app.app.recovery_inflight_gen.get(&uid)
                );
                app.tick_recovery(&ctx);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };

        let gen1 = app.doc_gen;
        wait_saved(&mut app, gen1);
        assert!(entry.snapshot_path().is_file());
        assert!(
            !sheetcore::crypto::needs_password(&entry.snapshot_path()),
            "initial draft before encryption should be plaintext"
        );

        // Arm autosave_paused_for_format to verify set_workbook_open_password clears it.
        app.tasks.arm_format_pause(&app.wb, app.doc_gen);
        assert!(app.tasks.autosave_paused_for_format.is_some());

        // 2. Set open password: must bump doc_gen, evict recovery_saved_gen, clear format pause,
        //    and cause tick_recovery to immediately overwrite the plaintext draft with encrypted bytes.
        app.set_workbook_open_password("FirstPass#1".into());
        assert!(app.doc_gen > gen1, "set_workbook_open_password must increment doc_gen");
        assert!(
            !app.app.recovery_saved_gen.contains_key(&uid),
            "set_workbook_open_password must invalidate recovery_saved_gen"
        );
        assert!(
            app.tasks.autosave_paused_for_format.is_none(),
            "set_workbook_open_password must clear autosave_paused_for_format"
        );
        // Use fast spin for test speed while keeping the newly set password.
        app.wb.encryption.as_mut().unwrap().spin = 1000;

        let gen2 = app.doc_gen;
        wait_saved(&mut app, gen2);
        assert!(
            sheetcore::crypto::needs_password(&entry.snapshot_path()),
            "recovery draft on disk must now be encrypted"
        );
        assert!(
            sheetcore::xlsx::load(&entry.snapshot_path()).is_err(),
            "plaintext load must fail after open password is set"
        );
        assert_eq!(
            sheetcore::xlsx::load_with_password(&entry.snapshot_path(), "FirstPass#1")
                .unwrap()
                .sheets[0]
                .value(0, 0),
            sheetcore::Value::text("机密工资单")
        );
        assert!(
            !entry.wal_path().exists(),
            "no plaintext WAL sidecar may remain after encrypted compaction"
        );

        // 3. Changing the open password again must also overwrite the old-password recovery draft.
        app.set_workbook_open_password("SecondPass#2".into());
        app.wb.encryption.as_mut().unwrap().spin = 1000;
        let gen3 = app.doc_gen;
        assert!(gen3 > gen2);
        wait_saved(&mut app, gen3);
        assert!(
            sheetcore::xlsx::load_with_password(&entry.snapshot_path(), "FirstPass#1").is_err(),
            "old password must no longer unlock updated recovery draft"
        );
        assert_eq!(
            sheetcore::xlsx::load_with_password(&entry.snapshot_path(), "SecondPass#2")
                .unwrap()
                .sheets[0]
                .value(0, 0),
            sheetcore::Value::text("机密工资单")
        );
    }

    #[test]
    fn h2_set_workbook_open_password_immediately_retires_plaintext_draft_even_when_autorecover_off() {
        let env = test_env::TestEnv::new("h2-immediate-retire-plaintext");
        let saved_path = env.path("board_pack.xlsx");
        let seed = sheetcore::Workbook::new_blank();
        sheetcore::xlsx::save_atomic(&saved_path, &seed).unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.wb = sheetcore::xlsx::load(&saved_path).unwrap();
        app.app.autosave = false;
        app.app.prefs.autorecover = true;
        app.app.prefs.autorecover_secs = 60;
        let uid = app.doc_uid;
        let entry = recovery::build_entry(uid, "board_pack.xlsx", Some(&saved_path), false);

        app.wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::text("未加密草稿"),
                formula: None,
            },
        );
        app.wb.dirty = true;
        app.doc_gen = app.doc_gen.wrapping_add(1);
        app.app.recovery_last_tick =
            std::time::Instant::now() - std::time::Duration::from_secs(130);

        let gen1 = app.doc_gen;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while app.app.recovery_saved_gen.get(&uid) != Some(&gen1) {
            assert!(std::time::Instant::now() < deadline);
            app.tick_recovery(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(entry.snapshot_path().is_file());
        assert!(!sheetcore::crypto::needs_password(&entry.snapshot_path()));

        // Disable AutoRecover BEFORE setting open password and do NOT call tick_recovery again.
        app.app.prefs.autorecover = false;
        app.set_workbook_open_password("BoardSecret#9".into());

        // Prior plaintext draft MUST be immediately retired/deleted from disk.
        assert!(
            !entry.snapshot_path().exists()
                && !entry.wal_path().exists()
                && !entry.meta_path().exists(),
            "set_workbook_open_password must immediately delete prior plaintext recovery files"
        );
    }

    #[test]
    fn h3_synced_wb_protection_requires_matching_file_sharing_policy() {
        let _env = test_env::TestEnv::new("h3-synced-wb-prot-file-sharing");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        let uid = app.doc_uid;

        let prot = Some(sheetcore::protection::WorkbookProtection::new_with_password(
            "wb-struct",
            true,
            false,
        ));
        let fs_v1 = sheetcore::file_sharing::FileSharing::new(
            false,
            "Alice".into(),
            Some(sheetcore::protection::legacy_hash("mod-1")),
        );
        let mut fs_v1_auth = fs_v1.clone();
        assert!(fs_v1_auth.authorize("mod-1"));
        let fs_v2 = sheetcore::file_sharing::FileSharing::with_sha512_password(
            true,
            "Alice".into(),
            "mod-2",
        );

        app.wb.dirty = true;
        app.wb.protection = prot.clone();
        app.wb.file_sharing = Some(fs_v2);
        app.wb.protection_dirty = true;
        app.doc.collab.shared_cell_generation = Some((uid, app.doc_gen));
        // Synced protection matches `wb.protection`, but `file_sharing` is stale (`fs_v1` != `fs_v2`).
        app.doc.collab.synced_wb_protection =
            Some(Box::new((uid, prot.clone(), Some(fs_v1.clone()))));
        assert!(
            !crate::collab_session::doc_host_receipt_covers_workbook(
                uid,
                app.doc_gen,
                &app.wb,
                &app.doc.collab,
            ),
            "stale file_sharing policy must prevent host receipt from covering protection_dirty"
        );

        // Matching persistent file_sharing policy (even when runtime `authorized` differs) IS covered.
        app.wb.file_sharing = Some(fs_v1_auth);
        assert!(
            crate::collab_session::doc_host_receipt_covers_workbook(
                uid,
                app.doc_gen,
                &app.wb,
                &app.doc.collab,
            ),
            "matching persistent file_sharing policy should allow host receipt coverage"
        );

        // Keep `fs_v1` alive for readability assertions.
        assert!(fs_v1.requires_password());
    }

    #[test]
    fn h1_host_waking_after_lease_lapse_self_fences_without_live_successor_and_blocks_modified_disk()
    {
        let env = test_env::TestEnv::new("h1-superseded-self-fence");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        env.sc("SC_AUTO_SHARE", "1");

        // Subcases: (a) observed == None (successor saved & exited),
        // (b) observed == Dead foreign card (successor saved & crashed),
        // (c) observed == own stale card (Excel/WPS modified disk during sleep).
        for case in ["none", "dead_foreign", "own_stale"] {
            let path = env.path(&format!("h1_{case}.xlsx"));
            let mut wb = Workbook::new_blank();
            wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
            sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

            match case {
                "none" => {}
                "dead_foreign" => {
                    let dead_port = {
                        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                        l.local_addr().unwrap().port()
                    };
                    let addr = format!("127.0.0.1:{dead_port}");
                    session_lock::write_session(&path, &addr, "successor", "sess-dead-succ", 2000)
                        .unwrap();
                }
                "own_stale" => {
                    assert!(session_lock::claim_election_for(&path, "sess-h1-self"));
                    session_lock::write_session(
                        &path,
                        "127.0.0.1:7878",
                        "self",
                        "sess-h1-self",
                        1000,
                    )
                    .unwrap();
                }
                _ => unreachable!(),
            }

            let mut hb = HostHeartbeat::start_with_interval(
                path.clone(),
                7878,
                "self".into(),
                "sess-h1-self".into(),
                1000,
                "sec".into(),
                None,
                None,
                None,
                false,
                Duration::from_secs(3600),
            );
            {
                let mut g = hb.shared.0.lock().unwrap();
                g.renewed_at = Instant::now() - Duration::from_secs(60);
                g.on_network_share = true;
            }
            hb.trigger_now();

            let deadline = Instant::now() + Duration::from_secs(10);
            let mut got_lease_lost = None;
            while Instant::now() < deadline {
                let st = hb.take_status();
                assert!(
                    st.conflict_winner.is_none(),
                    "case={case}: must self-fence via lease_lost, not conflict_winner"
                );
                if st.lease_lost.is_some() {
                    got_lease_lost = st.lease_lost;
                    break;
                }
                assert_eq!(
                    hb.beats(),
                    0,
                    "case={case}: superseded host must NEVER silently complete a renewal beat"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                got_lease_lost.is_some(),
                "case={case}: superseded host must unconditionally self-fence via lease_lost"
            );
            assert_eq!(hb.beats(), 0);
            hb.stop();

            // WriteGuard must be released and own card must not have been republished.
            assert!(
                std::fs::OpenOptions::new().write(true).open(&path).is_ok(),
                "case={case}: WriteGuard must be released on superseded self-fence"
            );
            let card_after = session_lock::read(&path);
            assert!(
                card_after.as_ref().is_none_or(|c| c.session != "sess-h1-self"),
                "case={case}: superseded host must not leave or republish its own lock card: {card_after:?}"
            );
        }

        // On a local disk the write guard has kept everyone out, so the host just carries on.
        let local = env.path("h1_local.xlsx");
        sheetcore::xlsx::save_atomic(&local, &Workbook::new_blank()).unwrap();
        let mut hb = HostHeartbeat::start_with_interval(
            local,
            7878,
            "self".into(),
            "sess-h1-local".into(),
            1000,
            "sec".into(),
            None,
            None,
            None,
            false,
            Duration::from_secs(3600),
        );
        hb.shared.0.lock().unwrap().renewed_at = Instant::now() - Duration::from_secs(60);
        hb.trigger_now();
        let deadline = Instant::now() + Duration::from_secs(10);
        while hb.beats() == 0 && Instant::now() < deadline {
            assert!(hb.take_status().lease_lost.is_none());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(hb.beats() > 0, "a local host must renew after the machine wakes up");
        hb.stop();

        // End-to-end check: after H1 self-fence triggers `demote_lost_lease_host`, if disk was
        // modified while asleep, `HostResume` MUST verify `file_base_hash` under `.elect` and refuse to re-host.
        let e2e_path = env.path("h1_e2e_modified.xlsx");
        let mut orig = Workbook::new_blank();
        orig.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        sheetcore::xlsx::save_atomic(&e2e_path, &orig).unwrap();

        let ctx = egui::Context::default();
        let mut host = SheetApp::new_with_context(&ctx, None);
        host.workspace.show_start = false;
        host.workspace.has_open_workbook = true;
        host.wb = sheetcore::xlsx::load(&e2e_path).unwrap();
        host.doc.collab.auto_share = true;
        host.start_host_auto(&e2e_path);
        assert!(host.net.as_ref().is_some_and(|n| n.hosting));

        // Simulate >20s sleep lapse on the live HostHeartbeat while an external editor modifies disk.
        let hb = host.doc.collab.host_heartbeat.as_ref().expect("host heartbeat");
        {
            let mut g = hb.shared.0.lock().unwrap();
            g.renewed_at = Instant::now() - Duration::from_secs(60);
            g.on_network_share = true;
        }
        hb.trigger_now();

        let dl = Instant::now() + Duration::from_secs(10);
        while host.net.is_some() && Instant::now() < dl {
            host.tick_session_monitor(&ctx);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            host.net.is_none() && host.doc.collab.host_resume.is_some(),
            "superseded heartbeat must demote host into HostResume"
        );
        session_lock::flush_io_queue_bounded_for_path(&e2e_path);

        // External save overwrote the file while host slept.
        let mut modified = Workbook::new_blank();
        modified.sheets[0].set(0, 0, Cell { value: Value::Number(999.0), formula: None });
        sheetcore::xlsx::save_atomic(&e2e_path, &modified).unwrap();

        let dl2 = Instant::now() + Duration::from_secs(10);
        while !host
            .doc
            .collab
            .host_resume
            .as_ref()
            .is_some_and(|r| r.disk_changed)
            && Instant::now() < dl2
        {
            host.tick_session_monitor(&ctx);
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            host.doc
                .collab
                .host_resume
                .as_ref()
                .is_some_and(|r| r.disk_changed),
            "HostResume must detect external disk modification and refuse re-hosting"
        );
        assert!(host.net.is_none());
        assert_eq!(
            sheetcore::xlsx::load(&e2e_path).unwrap().sheet(0).value(0, 0),
            Value::Number(999.0)
        );
    }

    #[test]
    fn h4_session_monitor_remote_editor_ignores_skewed_dead_card_on_reused_port() {
        struct StoppableGreetingServer {
            addr: std::net::SocketAddr,
            stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
            probes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
            handle: Option<std::thread::JoinHandle<()>>,
        }

        impl StoppableGreetingServer {
            fn start(greeting: String) -> Self {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let probes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let stop_bg = stop.clone();
                let probes_bg = probes.clone();
                let handle = std::thread::spawn(move || {
                    let mut held = Vec::new();
                    loop {
                        let Ok((mut stream, _)) = listener.accept() else {
                            break;
                        };
                        if stop_bg.load(std::sync::atomic::Ordering::Acquire) {
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                            let mut sink = [0u8; 16];
                            let _ = std::io::Read::read(&mut stream, &mut sink);
                            break;
                        }
                        probes_bg.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                        use std::io::Write;
                        let _ = writeln!(stream, "{greeting}");
                        let _ = stream.flush();
                        held.push(stream);
                    }
                    drop(held);
                    drop(listener);
                });
                Self {
                    addr,
                    stop,
                    probes,
                    handle: Some(handle),
                }
            }

            fn addr(&self) -> std::net::SocketAddr {
                self.addr
            }

            fn probe_count(&self) -> usize {
                self.probes.load(std::sync::atomic::Ordering::Acquire)
            }

            fn shutdown(&mut self) -> std::thread::Result<()> {
                self.stop.store(true, std::sync::atomic::Ordering::Release);
                if let Ok(wake) =
                    std::net::TcpStream::connect_timeout(&self.addr, Duration::from_millis(200))
                {
                    let _ = wake.shutdown(std::net::Shutdown::Both);
                    drop(wake);
                }
                if let Some(handle) = self.handle.take() {
                    handle.join()?;
                }
                Ok(())
            }
        }

        impl Drop for StoppableGreetingServer {
            fn drop(&mut self) {
                let _ = self.shutdown();
            }
        }

        let drain_assert_no_remote_editor =
            |rx: &std::sync::mpsc::Receiver<(SessionMonitorConfig, SessionMonitorEvent)>,
             phase: &str| loop {
                match rx.try_recv() {
                    Ok((_, SessionMonitorEvent::RemoteEditor(Some(who)))) => {
                        panic!("{phase}: must not report RemoteEditor({who:?})");
                    }
                    Ok(_) => {}
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        panic!("{phase}: SessionMonitor event channel disconnected prematurely");
                    }
                }
            };

        let env = test_env::TestEnv::new("h4-monitor-remote-editor");
        let path = env.path("remote_ed.xlsx");
        std::fs::write(&path, b"workbook").unwrap();

        // Another room reuses the old port and answers with a different room_tag.
        let greeting = serde_json::to_string(&sheetcore::sync::Msg::ChallengeSalt {
            nonce: 1,
            salt: sheetcore::wire::b64_encode(&[1; 16]),
            room_salt: sheetcore::wire::b64_encode(&[2; 16]),
            protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
            min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            room_tag: session_lock::room_tag("sess-different-room"),
        })
        .unwrap();
        let mut server = StoppableGreetingServer::start(greeting);
        let reused_addr = server.addr();
        let addr = reused_addr.to_string();

        session_lock::ensure_sidecar_dir(&path).unwrap();
        let card = session_lock::lock_path(&path);
        // Forward-skewed +1h beat on an aged crashed card whose port is reused by another room.
        let future_beat = session_lock::now_secs() + 3600;
        std::fs::write(
            &card,
            format!(
                "version=2\nfile=remote_ed.xlsx\nhost={addr}\nhosts={addr}\nuser=崩溃旧主持\nmachine=OLDPC\npid=88\nbeat={future_beat}\nsession=sess-crashed-host\nstarted_ms=1000\nproto_gen={}\nmin_proto_gen={}\n",
                sheetcore::sync::PROTOCOL_GEN_CURRENT,
                sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            ),
        )
        .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&card)
            .unwrap()
            .set_modified(
                std::time::SystemTime::now()
                    - Duration::from_secs(session_lock::STALE_SECS + 60),
            )
            .unwrap();

        let cfg = SessionMonitorConfig {
            doc_uid: 99,
            path: Some(path.clone()),
            auto_share: false,
            auto_share_forced: false,
            connected: false,
            hosting: false,
            room_lost: false,
            ..Default::default()
        };
        let mon = SessionMonitor::start(cfg.clone(), Vec::new(), egui::Context::default());
        let c1 = mon.wait_completed_cycles(1, Duration::from_secs(5));
        assert!(
            c1 >= 1,
            "SessionMonitor must complete initial probe cycle before negative assertion (got {c1})"
        );
        assert!(
            server.probe_count() >= 1,
            "SessionMonitor must actually probe reused port before rejecting dead skewed card"
        );
        drain_assert_no_remote_editor(&mon.evt_rx, "dead skewed card on reused port");

        // Also verify a freshly-written crashed card (TCP RST -> Dead, yet `is_fresh == true`)
        // does NOT flap `RemoteEditor(Some)` when woken within 1900ms (`!auto_due`) by an Update cmd.
        let dead_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let dead_addr = format!("127.0.0.1:{dead_port}");
        std::fs::write(
            &card,
            format!(
                "version=2\nfile=remote_ed.xlsx\nhost={dead_addr}\nhosts={dead_addr}\nuser=刚崩溃主持\nmachine=OLDPC\npid=89\nbeat={}\nsession=sess-just-crashed\nstarted_ms=2000\nproto_gen={}\nmin_proto_gen={}\n",
                session_lock::now_secs(),
                sheetcore::sync::PROTOCOL_GEN_CURRENT,
                sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            ),
        )
        .unwrap();
        let cycles_before_wake = mon.completed_cycles();
        let mut wake_cfg = cfg;
        wake_cfg.my_name = "trigger-non-reset-update".into();
        mon.cmd_tx
            .send(SessionMonitorCmd::Update(wake_cfg.clone(), Vec::new()))
            .expect("SessionMonitor command channel must remain connected");
        let c2 = mon.wait_completed_cycles(cycles_before_wake + 1, Duration::from_secs(5));
        assert!(
            c2 >= cycles_before_wake + 1,
            "SessionMonitor must complete !auto_due wake cycle before negative assertion (before={cycles_before_wake}, after={c2})"
        );
        drain_assert_no_remote_editor(&mon.evt_rx, "!auto_due wake with dead fresh card");

        mon.stop_and_join();
        server
            .shutdown()
            .expect("mock listener thread must exit cleanly on shutdown");
        let rebound = std::net::TcpListener::bind(reused_addr)
            .expect("mock listener port must be released after clean thread exit");
        drop(rebound);
    }
}

#[cfg(test)]
mod home_options_wiring_tests {
    use super::*;
    use egui::accesskit::Role;

    #[test]
    fn home_settings_opens_options_syncs_accent_and_esc_closes_options_before_returning() {
        let _env = test_env::TestEnv::new("home-options-esc");
        i18n::set_current_lang(i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = true;
        app.app.prefs.theme = theme::AppTheme::Light as u8;
        app.app.prefs.accent = theme::AppAccent::Cobalt as u8;
        app.app.theme_applied = None;
        let mut frame = eframe::Frame::_new_kittest();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));

        let mut step = |app: &mut SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut frame),
            )
        };
        let click = |pos| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        let _ = step(&mut app, Vec::new());
        let out = step(&mut app, Vec::new());
        assert_eq!(theme::current_accent(), theme::AppAccent::Cobalt);
        let tree = out.platform_output.accesskit_update.as_ref().unwrap();
        let settings_btn = tree
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| n.role() == Role::Button && n.label() == Some("设置"))
            .expect("Home page must expose 设置 button");
        let b = settings_btn.bounds().unwrap();
        let settings_pos = egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32);

        // 1. Clicking Settings on Home opens Options dialog while staying on Home
        let _ = step(&mut app, click(settings_pos));
        assert!(app.dialogs.collab_chart_app.options_dlg_open);
        assert!(app.workspace.show_start);

        // 2. Render Options dialog on Home and switch Accent to Aurora Teal
        let _ = step(&mut app, Vec::new());
        let out_opt = step(&mut app, Vec::new());
        let opt_tree = out_opt.platform_output.accesskit_update.as_ref().unwrap();
        let teal_btn = opt_tree
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| n.role() == Role::Button && n.label() == Some("极光青碧"))
            .expect("Options dialog rendered on Home must expose 极光青碧 swatch");
        let tb = teal_btn.bounds().unwrap();
        let teal_pos = egui::pos2(((tb.x0 + tb.x1) * 0.5) as f32, ((tb.y0 + tb.y1) * 0.5) as f32);
        let _ = step(&mut app, click(teal_pos));
        let _ = step(&mut app, Vec::new());
        assert_eq!(app.app.prefs.accent, theme::AppAccent::Teal as u8);
        assert_eq!(theme::current_accent(), theme::AppAccent::Teal);
        assert_eq!(theme::palette().accent, Color32::from_rgb(15, 118, 110));

        // 3. First Esc closes Options dialog cleanly WITHOUT leaving Home (show_start stays true)
        let esc = vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        let _ = step(&mut app, esc.clone());
        assert!(!app.dialogs.collab_chart_app.options_dlg_open);
        assert!(
            app.workspace.show_start,
            "Esc closing Options dialog must NOT return to workbook on the same frame"
        );

        // 4. Second Esc (now that Options is closed) returns to workbook
        let _ = step(&mut app, esc);
        assert!(!app.workspace.show_start);

        theme::set_current_accent(theme::AppAccent::Cobalt);
        theme::set_current_theme(theme::AppTheme::Light);
    }
}

#[cfg(test)]
mod m5p2a_l;
#[cfg(test)]
mod m5p2a_r;

#[cfg(test)]
#[path = "m5p2c_m_main.rs"]
mod m5p2c_m;

#[cfg(test)]
mod m5p2b_history;
#[cfg(test)]
mod m5p2b_s_view;
#[cfg(test)]
mod m5p2b_s_work;

#[cfg(test)]
mod m5p2c_o_tabs;

#[cfg(test)]
mod m5p2c_o_unicode_io;

#[cfg(test)]
mod m5p2c_q;

#[cfg(test)]
mod m5p2d_height_dialog;

#[cfg(test)]
mod m5p2d_calc;

#[cfg(test)]
mod m5p2d_input;

#[cfg(test)]
mod m5p2d_trace;

#[cfg(test)]
mod m5p3a_io_tests;

#[cfg(test)]
mod m5p3a_pivot_ui_tests;

#[cfg(test)]
mod m5p3a_ui_tests;

#[cfg(test)]
mod m5p3b_sparse_ui_tests;

#[cfg(test)]
mod m5p3b_ai_tests;

#[cfg(test)]
mod m5p3b_backup_io_tests;

#[cfg(test)]
mod m5p3b_feedback_ui_tests;

#[cfg(test)]
mod m5p3c_print_split_tests;

#[cfg(test)]
mod m5p3c_grid_render_tests;

#[cfg(test)]
mod m5p3c_canvas_export_tests;

#[cfg(test)]
mod m5p3c_ai_backstage_tests;

#[cfg(test)]
mod m5p3c_ui_controls_tests;

#[cfg(test)]
mod m5p3d1_app_tests;

#[cfg(test)]
mod m5p3d2_probes_tests;
