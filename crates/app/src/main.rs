#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

#[cfg(all(windows, not(debug_assertions)))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod files;
mod csv_import;
mod bg_gate;
mod sheet_edit_target;
use csv_import::CsvDlg;
mod document_tasks;
mod doc_session;
mod app_state;
use app_state::{
    AppRuntimeState, AppWorkspaceState, CellSheetDialogsState, ChromeState, ClipboardState,
    CollabChartAppDialogsState, DataDialogsState, DialogsState, EditorSessionState,
    FindJobsState, FormatDialogState, FormulaDialogsState, GridInteractionState,
    NoteDialogState, PageSetupDialogState, ProbeState, RenderCacheState,
    ReviewDialogsState, SecurityDialogsState, WhatIfDialogsState,
};
use doc_session::{DocCore, DocSession, DocState, SheetViewState, TabSlot, default_auto_share, opening_zoom};
mod open_formulas;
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
    formula_arg_char_span, formula_expects_ref_at_caret, formula_help_at_with_recent,
    formula_help_keys_ext, formula_layout_job_with_caret, formula_signature, function_desc,
    help_url, intercept_formula_smart_edit, parse_formula_call_at_caret, parse_outer_formula_call,
    pointer_over_formula_help, sync_text_edit_cursor,
};
use formula_edit::references::{
    abs_cell_name, abs_range_label, abs_whole_col_label, abs_whole_row_label,
    cycle_formula_ref_at, cycle_formula_ref_span, external_sheet_ref_name,
    foreign_ref_highlights, formula_layout_job, insert_reference, insert_reference_ctrl,
    parse_local_ref_token, pick_header_label, pick_qualified_header_label,
    pick_qualified_range_label, pick_range_label, range_label, ref_byte_spans, ref_color,
    ref_spans, replace_char_span, sheet_ref_name, whole_col_label, whole_row_label,
    wiz_range_label, wiz_range_label_with_abs,
};
#[cfg(test)]
use formula_edit::{
    formula_help, formula_help_at, formula_help_keys, references::cycle_formula_ref,
};
mod grid;
use grid::CellRenderCtx;
mod cell_edit;
mod cell_edit_ops;
mod canvas_objects;
mod app_dialogs;
mod collaboration;
mod grid_render_cache;
mod autofit;
mod image_cache;
use image_cache::{ImgCache, ImgTexState};
mod debug_flags;
mod diagnostic_cache;
mod filter_choices;
mod selection_stats;
use selection_stats::{StatsJob, StatsKey, StatsWorker, stats_hidden_rows, stats_mask_menu};
#[cfg(test)]
use selection_stats::{StatsAcc, collect_stats_values, status_stats_rects, status_stats_text};
mod fill_seq;
mod fill_ops;
pub(crate) use fill_ops::LastFillState;
mod ai_agent;
mod ai_sandbox;
mod comments_panel;
mod command_palette;
mod note_editor_dialog;
mod members_ui;
mod data_dialogs_ui;
mod small_dialogs;
pub(crate) use small_dialogs::{dlg_cell_label, dlg_col, dlg_section};
#[cfg(test)]
use small_dialogs::elide_middle;
mod context_menu;
mod ctx_menu_ops;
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
mod wps_data_tools;
mod cell_images;
mod excel_multiselect_addin;

mod excel_multiselect_export;
mod document_sign_ui;
mod native_edit_ui;
mod wps_menus;
mod pivot_ui;
mod chart_ui;
mod native_print;
mod page_setup;
mod workbook_views;
mod layout_drag;
mod print_studio;
mod audit_store;
mod audit_ui;
mod home_page;
mod backstage_ui;
mod headless_probes;
mod doc_io;
pub(crate) use home_page::home_rail_width;
pub(crate) use headless_probes::{is_headless_probe_env, probe_stats};

use document_tasks::{CalculatedSnapshot, DocumentTasks};
use error_opts::ErrorCheckOptions;

#[cfg(test)]
mod document_tests;
#[cfg(test)]
mod multi_table_filter_tests;
#[cfg(test)]
mod pivot_collab_sync_tests;
#[cfg(test)]
mod open_formula_tests;
#[cfg(test)]
mod xls_perf_ux_tests;
#[cfg(test)]
mod edit_regression_tests;
#[cfg(test)]
mod wps_regression_tests;
#[cfg(test)]
mod audit_fix_tests;
#[cfg(test)]
mod arch_guard_tests;
#[cfg(test)]
mod test_env;
#[cfg(test)]
mod perf_wave_bench;
#[cfg(test)]
mod perf_app_probe_tests;
mod net;
mod protected_axis;
mod net_sort;
mod office_clipboard;
mod recent;
mod templates;
mod cmdusage;
mod fnrecent;
mod update;
mod error_opts;
mod ui_prefs;
mod command;
mod key_dispatch;
mod frame_pipeline;
mod palette;
mod ribbon;
mod system_fonts;
mod session_lock;
mod single_instance;
mod recovery;
mod version_history;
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
    RestartForUpdate,
    OpenAudit,
    TrustExternalLinks,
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
    InsertRows,
    DeleteRows,
    InsertCols,
    DeleteCols,
    MergeToggle,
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
    RibbonCmd(String),
    CommitText(String),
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
use spark_edit::SparkDlg;
mod spark_view;
mod icons;
mod ui_icons;
mod tokens;
mod ui_kit;
mod border_lines;
mod ui_png;

use ui_icons::Icon;
use files::FileTree;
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
    cached_dup: Option<((bool, Vec<bool>, u64, u64), usize)>,
    preview: Option<std::sync::mpsc::Receiver<((bool, Vec<bool>, u64, u64), usize)>>,
}

#[derive(Clone, Default)]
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

/// 合并丢内容的待确认状态。绑定文档、表、矩形与待删内容快照；
/// 任何一项变化都要求重新提示，不能靠一次旧确认删掉别处的内容。
#[derive(Clone)]
pub(crate) struct MergePending {
    wb_epoch: u64,
    doc_gen: u64,
    sheet: usize,
    rect: (u32, u32, u32, u32),
    anchor: sheetcore::model::Cell,
    removed: Vec<(u32, u32, sheetcore::model::Cell)>,
    across: bool,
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
    rotation: i16,
    size: f32,
    color: [u8; 3],
    fill: Option<[u8; 3]>,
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
    rotation: bool,
    color: bool,
    fill: bool,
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
    rotation: bool,
    color: bool,
    fill: bool,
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
    rich: std::cell::RefCell<Option<Vec<sheetcore::richtext::RichRun>>>,
    rich_color: [u8; 3],
    rich_format_changed: bool,
    spot: EditSpot,
    /// 自动补全当前高亮项；缓冲区/候选变化时会被夹到范围内。
    complete_idx: usize,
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
    /// 仅在进入编辑 / 切换编辑栏 / 选引用回焦时主动夺回键盘焦点，避免每帧抢走侧栏 AI 输入框焦点
    focus_requested: bool,
    /// 编辑子模式（输入 / 编辑 / 点选引用）
    mode: EditMode,
    /// 记忆式键入的候选后缀（在光标处虚显，按 Enter/Tab 接受，按 Backspace 放弃）
    autocomplete_suffix: Option<String>,
    /// 记忆式键入匹配的完整原文（保留列中原有大小写，接受补全时整串替换）
    autocomplete_full: Option<String>,
    /// 当前是否处于输入法组合态（收到非空 Preedit 置 true，Commit/空 Preedit/Disabled 清 false），
    /// 防止中文 IME 按 ↑↓ 选候选词的中间帧误触发方向键提交拼音。
    ime_composing: bool,
    /// 最近一次被数据验证「停止」样式拦截时的错误提示，在编辑格旁醒目展示，修改内容后自动清除。
    dv_error: Option<String>,
    /// 缓存公式/文本排版 `Galley` `(buf, caret_if_formula, color_rgba, font_size_bits, wrap_w_bits, Arc<Galley>)`，
    /// 避免光标闪烁帧重复解析着色，同时在公式光标移动时即时刷新匹配括号高亮。
    /// 使用 `Rc<RefCell<...>>` 确保 `layouter` 闭包共享同一缓存单元，而非克隆出局部副本在帧末丢弃。
    cached_galley: std::rc::Rc<
        std::cell::RefCell<
            Option<(String, Option<usize>, [u8; 4], u32, u32, std::sync::Arc<egui::Galley>)>,
        >,
    >,
    /// 格内编辑时顶部编辑栏只读预览的 `Galley` 缓存 `(buf, caret_if_formula, color_rgba, font_size_bits, max_w_bits, Arc<Galley>)`。
    cached_fx_preview_galley: std::rc::Rc<
        std::cell::RefCell<
            Option<(String, Option<usize>, [u8; 4], u32, u32, std::sync::Arc<egui::Galley>)>,
        >,
    >,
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

impl EditState {
    fn new(buf: String) -> Self {
        let caret = buf.chars().count();
        Self {
            buf,
            spot: EditSpot::Grid,
            rich: Default::default(),
            rich_color: [0; 3],
            rich_format_changed: false,
            complete_idx: 0,
            alt_frame: u64::MAX,
            caret,
            text_selection: None,
            caret_override: None,
            selection_override: None,
            help_dismissed_at: None,
            focus_requested: true,
            mode: EditMode::Edit,
            autocomplete_suffix: None,
            autocomplete_full: None,
            ime_composing: false,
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
            let mut active = self.ime_composing;
            let mut saw_preedit = false;
            let mut saw_plain_text = false;
            for event in &input.events {
                match event {
                    egui::Event::Ime(ime) => {
                        match ime {
                            egui::ImeEvent::Preedit(text) => {
                                saw_preedit = !text.is_empty();
                                self.ime_composing = saw_preedit;
                            }
                            egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled => {
                                self.ime_composing = false;
                                active = true;
                            }
                            egui::ImeEvent::Enabled => {}
                        }
                        active |= self.ime_composing;
                    }
                    egui::Event::Text(text) if !text.is_empty() => {
                        saw_plain_text = true;
                    }
                    _ => {}
                }
            }
            // If OS IME dropped composition silently during a focus/layout switch,
            // subsequent ordinary Event::Text must unlock `ime_composing`.
            if saw_plain_text && !saw_preedit && self.ime_composing {
                self.ime_composing = false;
                active = false;
            }
            if active {
                input.events.retain(|event| !matches!(event,
                    egui::Event::Key {
                        key: Key::Enter | Key::Escape | Key::Tab | Key::Backspace
                            | Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight,
                        ..
                    }
                    | egui::Event::Key { repeat: true, .. }
                ));
            }
            active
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
        self.help_dismissed_at
            .as_ref()
            .is_some_and(|(b, c)| *c == self.caret && b == &self.buf)
    }

    fn dismiss_help(&mut self) {
        self.help_dismissed_at = Some((self.buf.clone(), self.caret));
    }

    fn sync_help_dismissed(&mut self) {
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
        if let Some((ref c_txt, cc, ccol, cf, cw, ref g)) = *self.cached_galley.borrow() {
            if cc == caret_key && ccol == color_key && cf == f_bits && cw == w_bits && c_txt == text
            {
                return g.clone();
            }
        }
        let mut job = formula_layout_job_with_caret(text, caret_key, font, color);
        job.wrap.max_width = wrap_width;
        let g = ui.fonts(|f| f.layout_job(job));
        *self.cached_galley.borrow_mut() =
            Some((text.to_owned(), caret_key, color_key, f_bits, w_bits, g.clone()));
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
    query: String,
    name: String,
    args: Vec<String>,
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
    picked_books: std::collections::HashMap<String, u64>,
    /// 编辑已有公式打开向导时，当前函数调用在缓冲里的字符区间 `[start, end)`，确认时原地替换避免重复拼接
    replace_span: Option<(usize, usize)>,
}

/// 「常规,文本,日期,跳过」→ Vec<ColMode>；空串返回 None（=全部常规）
fn parse_col_modes(s: &str) -> Option<Vec<sheetcore::data_tools::ColMode>> {
    use sheetcore::data_tools::ColMode;
    let mut out = Vec::new();
    for part in s.split([',', '，']).map(|x| x.trim()).filter(|x| !x.is_empty()) {
        out.push(match part {
            "常规" | "常规格式" => ColMode::General,
            "文本" => ColMode::Text,
            "日期" => ColMode::Date,
            "跳过" | "不导入" => ColMode::Skip,
            _ => return None,
        });
    }
    if out.is_empty() { None } else { Some(out) }
}

/// 数据验证的警告/信息提示框（Excel 的「是/否/取消」与「确定」）。
/// 停止样式不弹这个框：它留在编辑框里让用户重试。
#[derive(Clone)]
pub(crate) struct DvAlert {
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
    let t: String = s.chars().filter(|c| *c != '$').collect();
    let mut col = 0u32;
    let mut i = 0usize;
    let bytes = t.as_bytes();
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        col = col * 26 + (bytes[i].to_ascii_uppercase() - b'A' + 1) as u32;
        i += 1;
    }
    if i == 0 || i == bytes.len() {
        return None;
    }
    let row = t[i..].parse::<u32>().ok()?;
    if row == 0 || col == 0 {
        return None;
    }
    Some((row - 1, col - 1))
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
    r: u32,
    c: u32,
    runs: Vec<sheetcore::richtext::RichRun>,
    sel: (usize, usize),
    color: [u8; 3],
    size: f32,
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
    list_range: String,
    criteria_range: String,
    copy_to: String,
    in_place: bool,
    unique_only: bool,
    msg: String,
}

/// 快速填充对话框
#[derive(Clone)]
pub(crate) struct FlashDlg {
    range: String,
    src_col: String,
    dst_col: String,
    aux_col: String,
    msg: String,
}

/// 最近一次 Ctrl+E 智能填充会话：记录示例行与本次写入行，
/// 当用户修改任一已填充结果并再次按 Ctrl+E 时自动合并为多示例重新推断并更新其余行。
#[derive(Clone, Debug)]
pub(crate) struct FlashFillSession {
    sheet_id: u64,
    dst_col: u32,
    r1: u32,
    r2: u32,
    example_rows: Vec<u32>,
    filled_rows: Vec<(u32, String)>,
}

/// 合并计算对话框
#[derive(Clone)]
pub(crate) struct ConsDlg {
    funcs: sheetcore::consolidate::ConsFn,
    sources: String,
    row_labels: bool,
    col_labels: bool,
    msg: String,
}

/// 文本框拖动/缩放：记下按下时的矩形与动作前的模型（松手时进撤销栈）
#[derive(Clone)]
pub(crate) struct TbDrag {
    idx: usize,
    /// 0 = 移动，1..8 = 八个手柄（顺序同 chart_handle_at）
    mode: u8,
    start: egui::Pos2,
    rect: (f32, f32, f32, f32),
    before: Vec<sheetcore::textbox::TextBox>,
}

#[derive(Clone)]
pub(crate) struct ChartDrag {
    idx: usize,
    /// 0=移动，1..8=八个手柄（顺时针，从左上开始）
    mode: u8,
    start: egui::Pos2,
    rect: (f32, f32, f32, f32),
    anchor: (u32, u32, u32, u32),
    uid: u64,
    preview: Option<(u32, u32, u32, u32)>,
}

/// 图片拖动/缩放：松手才进撤销栈
pub(crate) struct PicDrag {
    idx: usize,
    /// 0=移动，5=右下角缩放（图片只给右下角一个手柄，和 Excel 一致）
    mode: u8,
    start: egui::Pos2,
    rect: (f32, f32, f32, f32),
    before: sheetcore::pic::Picture,
    preview: Option<((u32, u32, u32, u32), [i64; 4])>,
}

#[derive(Default)]
pub(crate) struct OutlineGroups {
    rows: Vec<(u32, u32, u8)>,
    cols: Vec<(u32, u32, u8)>,
    row_buttons_below: std::collections::HashMap<u32, Vec<(u32, u32, u8)>>,
    row_buttons_above: std::collections::HashMap<u32, Vec<(u32, u32, u8)>>,
    col_buttons_right: std::collections::HashMap<u32, Vec<(u32, u32, u8)>>,
    col_buttons_left: std::collections::HashMap<u32, Vec<(u32, u32, u8)>>,
}

impl OutlineGroups {
    fn from_sheet(sheet: &sheetcore::model::Sheet) -> Self {
        let rows = Self::axis(&sheet.row_levels);
        let cols = Self::axis(&sheet.col_levels);
        let mut row_buttons_below: std::collections::HashMap<u32, Vec<(u32, u32, u8)>> =
            std::collections::HashMap::new();
        let mut row_buttons_above: std::collections::HashMap<u32, Vec<(u32, u32, u8)>> =
            std::collections::HashMap::new();
        for &(gs, ge, glv) in &rows {
            row_buttons_below
                .entry(ge.saturating_add(1).min(sheetcore::sync::MAX_ROWS - 1))
                .or_default()
                .push((gs, ge, glv));
            row_buttons_above.entry(gs.saturating_sub(1)).or_default().push((gs, ge, glv));
        }
        let mut col_buttons_right: std::collections::HashMap<u32, Vec<(u32, u32, u8)>> =
            std::collections::HashMap::new();
        let mut col_buttons_left: std::collections::HashMap<u32, Vec<(u32, u32, u8)>> =
            std::collections::HashMap::new();
        for &(gs, ge, glv) in &cols {
            col_buttons_right
                .entry(ge.saturating_add(1).min(sheetcore::sync::MAX_COLS - 1))
                .or_default()
                .push((gs, ge, glv));
            col_buttons_left.entry(gs.saturating_sub(1)).or_default().push((gs, ge, glv));
        }
        Self {
            rows,
            cols,
            row_buttons_below,
            row_buttons_above,
            col_buttons_right,
            col_buttons_left,
        }
    }

    #[inline]
    fn max_row_level(&self) -> u8 {
        self.rows.last().map_or(0, |g| g.2)
    }

    #[inline]
    fn max_col_level(&self) -> u8 {
        self.cols.last().map_or(0, |g| g.2)
    }

    #[inline]
    fn row_buttons_for(&self, r: u32, summary_below: bool) -> Option<&[(u32, u32, u8)]> {
        let map = if summary_below { &self.row_buttons_below } else { &self.row_buttons_above };
        map.get(&r).map(Vec::as_slice)
    }

    #[inline]
    fn col_buttons_for(&self, c: u32, summary_right: bool) -> Option<&[(u32, u32, u8)]> {
        let map = if summary_right { &self.col_buttons_right } else { &self.col_buttons_left };
        map.get(&c).map(Vec::as_slice)
    }

    #[inline]
    fn has_row_button_at(&self, r: u32, level: u8, summary_below: bool) -> bool {
        self.row_buttons_for(r, summary_below)
            .is_some_and(|btns| btns.iter().any(|&(_, _, lv)| lv == level))
    }

    #[inline]
    fn has_col_button_at(&self, c: u32, level: u8, summary_right: bool) -> bool {
        self.col_buttons_for(c, summary_right)
            .is_some_and(|btns| btns.iter().any(|&(_, _, lv)| lv == level))
    }

    fn axis(levels: &std::collections::HashMap<u32, u8>) -> Vec<(u32, u32, u8)> {
        let mut occupied: Vec<_> = levels.iter().map(|(&i, &depth)| (i, depth)).collect();
        occupied.sort_unstable();
        let mut groups: Vec<(u32, u32, u8)> = Vec::new();
        for k in 1..=levels.values().copied().max().unwrap_or(0) {
            for &(i, _) in occupied.iter().filter(|(_, depth)| *depth >= k) {
                if let Some((_, last, depth)) = groups.last_mut() {
                    if *depth == k && last.checked_add(1) == Some(i) {
                        *last = i;
                        continue;
                    }
                }
                groups.push((i, i, k));
            }
        }
        groups
    }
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

pub(crate) type NameBoxMatchKey = (u64, u64, u64, usize, (u32, u32, u32, u32), usize);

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

pub(crate) fn axis_has_zero_in_range(axis: &sheetcore::layout::Axis, lo: u32, hi: u32) -> bool {
    if lo > hi {
        return false;
    }
    let spans = axis.spans();
    let k = spans.partition_point(|s| s.end < lo);
    if axis.default_size() > 0.0 {
        for s in &spans[k..] {
            if s.start > hi {
                break;
            }
            if s.size <= 0.0 {
                return true;
            }
        }
        false
    } else {
        let mut cur = lo;
        for s in &spans[k..] {
            if s.start > hi {
                break;
            }
            if s.start > cur || s.size <= 0.0 {
                return true;
            }
            if s.end >= hi {
                return false;
            }
            cur = s.end.saturating_add(1);
        }
        cur <= hi
    }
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

/// SC_SEL_STEP="1500:0,0;1,1;2,2"：启动 1.5s 后每 1.5s 移到下一个单元格，
/// 仅用于无界面/UI Automation 验收选中事件，正常启动不生效。
pub(crate) struct A11yStep {
    t0: std::time::Instant,
    idx: usize,
    path: Vec<(u32, u32)>,
    ms: u64,
}

pub(crate) struct ViewAxesCache {
    revisions: [u64; 6],
    cols: std::sync::Arc<sheetcore::layout::Axis>,
    rows: std::sync::Arc<sheetcore::layout::Axis>,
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
    InstalledInPlace {
        version: String,
    },
    Failed(String),
}

#[derive(Default)]
pub(crate) struct UpdateUiState {
    rx: Option<std::sync::mpsc::Receiver<UpdateWorkerMsg>>,
    checking: bool,
    downloading: bool,
    progress: Option<(u64, u64)>,
    available: Option<update::AvailableUpdate>,
    installed_ready_version: Option<String>,
    error: Option<String>,
    dialog_open: bool,
    dismissed_version: Option<String>,
}

enum StructuralRecalc {
    Full,
    Local(Vec<sheetcore::formula::deps::CellKey>),
    Background(usize, sheetcore::structural::Structural, bool),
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
    overlay_fp: u64,
}

/// 拖入的图片批次（若当前处于模态框或未提交的数据验证草稿中，先排队待完成后再插入）。
pub(crate) struct PendingImageDrop {
    paths: Vec<PathBuf>,
    target: Option<(u32, u32)>,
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
    tasks: DocumentTasks,
    net: Option<net::Net>,
    // ---- 统一单文档生命周期状态域（切文档标签原子换入换出）----
    pub(crate) doc: DocState,
    // ---- 既有 8 个高频子域/核心状态 ----
    status: String,
    editing: Option<EditState>,
    find: FindState,
    ai: ai_agent::AiState,
    pivot_ui: pivot_ui::PivotUiState,
    chart_studio: chart_ui::ChartStudioState,
    comments_panel: comments_panel::CommentsPanelState,
    print_studio: print_studio::PrintStudioState,
    // ---- 按生命周期收敛的 10 个独立子状态域（原生字段级 split-borrow）----
    pub(crate) workspace: AppWorkspaceState,
    pub(crate) app: AppRuntimeState,
    pub(crate) editor: EditorSessionState,
    pub(crate) clipboard: ClipboardState,
    pub(crate) find_jobs: FindJobsState,
    pub(crate) interaction: GridInteractionState,
    pub(crate) chrome: ChromeState,
    pub(crate) dialogs: DialogsState,
    pub(crate) caches: RenderCacheState,
    pub(crate) probes: ProbeState,
}

impl fill_ops::FillOpHost for SheetApp {
    fn ctx_mut(&mut self) -> fill_ops::FillOpCtx<'_> {
        fill_ops::FillOpCtx {
            wb: &mut self.wb,
            undo: &mut self.undo,
            sheet_idx: self.sheet_idx,
            sel: &mut self.sel,
            sel_end: &mut self.sel_end,
            doc_gen: &mut self.doc_gen,
            status: &mut self.status,
            extra_sel: &self.doc.view.extra_sel,
            selected_sheets: &self.interaction.selected_sheets,
            last_fill: &mut self.editor.last_fill,
            invalid_gen: &mut self.caches.invalid_gen,
            last_edit: &mut self.tasks.last_edit,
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

    fn commit_edit(&mut self) {
        SheetApp::commit_edit(self, None);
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

    fn write_preflight(&mut self, keys: &[(u32, u32)], what: &str) -> bool {
        SheetApp::write_preflight(self, keys, what)
    }

    fn write_preflight_on(&mut self, sheet: usize, keys: &[(u32, u32)], what: &str) -> bool {
        SheetApp::write_preflight_on(self, sheet, keys, what)
    }

    fn check_sparse_rect_preflight(
        &mut self,
        si: usize,
        rect: (u32, u32, u32, u32),
        sparse_keys: &[(u32, u32)],
        op: &str,
    ) -> bool {
        SheetApp::check_sparse_rect_preflight(self, si, rect, sparse_keys, op)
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

    fn push_leased_cells_for_shift(
        &self,
        sheet: usize,
        vertical: bool,
        boundary: u32,
        out: &mut Vec<(u32, u32)>,
    ) {
        for ((si, r, c), _) in self.doc.collab.locks.iter() {
            if si == sheet && ((vertical && r >= boundary) || (!vertical && c >= boundary)) {
                out.push((r, c));
            }
        }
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

    fn submit_room_drag(&mut self, original: Workbook, keys: Vec<(u32, u32)>) -> bool {
        SheetApp::submit_room_drag(self, original, keys)
    }

    fn broadcast_style_if_connected(
        &self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    ) {
        if let Some(net) = self.net.as_ref() {
            if !items.is_empty() {
                net.broadcast_style(sheet, items);
            }
        }
    }

    fn queue_or_broadcast_style(
        &mut self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    ) {
        SheetApp::queue_or_broadcast_style(self, sheet, items);
    }

    fn broadcast_note_undo_edit(&self, edit: &sheetcore::undo::NoteUndoEdit) {
        SheetApp::broadcast_note_undo_edit(self, edit);
    }

    fn txn_end(&mut self, label: &str, before: Vec<sheetcore::undo::CellDelta>) {
        SheetApp::txn_end(self, label, before);
    }

    fn record_deltas(&mut self, label: &str, deltas: Vec<sheetcore::undo::CellDelta>) {
        SheetApp::record_deltas(self, label, deltas);
    }

    fn record_revision(&mut self, label: &str, deltas: &[sheetcore::undo::CellDelta]) {
        SheetApp::record_revision(self, label, deltas);
    }

    fn record_revision_sample(
        &mut self,
        label: &str,
        deltas: &[sheetcore::undo::CellDelta],
        total: usize,
    ) {
        SheetApp::record_revision_sample(self, label, deltas, total);
    }

    fn commit_cow_batch_tx(
        &mut self,
        label: &str,
        sheet_idx: usize,
        before_sheet: &sheetcore::Sheet,
        focus: (usize, u32, u32),
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
    ) {
        SheetApp::commit_cow_batch_tx(
            self,
            label,
            sheet_idx,
            before_sheet,
            focus,
            recalc,
            invalidate_render_caches,
        );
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

    fn recalc_and_broadcast(&mut self, keys: &[(usize, u32, u32)]) {
        SheetApp::recalc_and_broadcast(self, keys);
    }

    fn fast_recalc_cells(&mut self, keys: &[(usize, u32, u32)]) {
        SheetApp::fast_recalc_cells(self, keys);
    }

    fn recalc_all_and_deps_adaptive(&mut self) {
        SheetApp::recalc_all_and_deps_adaptive(self);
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
    pub(crate) mtime_txt: String,
    pub(crate) pinned: bool,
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
            Vec<(String, Option<usize>, String)>,
        ),
    )>,
}

enum RevisionWriteCmd {
    Append {
        path: PathBuf,
        entry: sheetcore::revision::Entry,
        legacy: bool,
    },
    Flush(std::sync::mpsc::SyncSender<()>),
}

/// Dedicated single-thread background writer for per-edit revision logs (`add_revision`).
/// Keeps single-cell Enter/Tab commits free of synchronous disk I/O while guaranteeing
/// linearizability via `flush()` before `reload_revisions()` or `Drop`.
#[derive(Default)]
pub(crate) struct RevisionLogWriter {
    tx: Option<std::sync::mpsc::Sender<RevisionWriteCmd>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl RevisionLogWriter {
    fn spawn_worker(&mut self) {
        let (tx, rx) = std::sync::mpsc::channel::<RevisionWriteCmd>();
        let handle = std::thread::spawn(move || {
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    RevisionWriteCmd::Append { path, entry, legacy } => {
                        if legacy {
                            let _ = sheetcore::revision::append(&path, &entry);
                        } else {
                            let _ = sheetcore::revision::append_audit(&path, &entry);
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

    fn flush(&self) {
        if let Some(tx) = &self.tx {
            let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(0);
            if tx.send(RevisionWriteCmd::Flush(ack_tx)).is_ok() {
                let _ = ack_rx.recv();
            }
        }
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
    ctrl.stage_label()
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
    let title = stage.unwrap_or("正在打开");
    let short_name = open_display_name(label);
    let detail = match prog {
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
    fn new_with_paths(cc: &eframe::CreationContext<'_>, initial_paths: Vec<PathBuf>) -> Self {
        let app = Self::new_with_context_paths(&cc.egui_ctx, initial_paths);
        #[cfg(feature = "glow")]
        if cc.gl.is_some() && (app.tasks.open_rx.is_some() || app.wb.path.is_some()) {
            let mut app = app;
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
            SessionMonitor::start(SessionMonitorConfig::default(), ctx.clone())
        });
        self.app.tree.prepare_readers(ctx);
    }

    fn new_with_context_paths(ctx: &egui::Context, initial_paths: Vec<PathBuf>) -> Self {
        let mut iter = initial_paths.into_iter();
        let first = iter.next();
        let mut app = Self::new_with_context(ctx, first);
        let rest: Vec<PathBuf> = iter.collect();
        if !rest.is_empty() {
            app.open_multiple_paths(rest);
        }
        app
    }

    fn new_with_context(ctx: &egui::Context, initial: Option<PathBuf>) -> Self {
        Self::new_with_prefs(ctx,initial,None)
    }

    fn new_with_prefs(ctx:&egui::Context, initial:Option<PathBuf>, view_prefs:Option<ui_prefs::UiPrefs>) -> Self {
        let canvas_only = view_prefs.is_some();
        if !canvas_only {
            install_fonts(ctx);
            ui_kit::apply_theme(ctx);
        }
        // 截图时关掉淡入动画，否则会抓到窗口半透明的中间帧
        if debug_flags::shot() {
            ctx.style_mut(|s| s.animation_time = 0.0);
        }
        // 启动期只读一次 UiPrefs，同时服务 zh_preview_variant / prefs / my_name，避免 3 次重复读盘。
        let mut loaded_prefs = view_prefs.unwrap_or_else(ui_prefs::UiPrefs::load);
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
                initial_doc.compare.compare = Some((wb, 0, Vec2::ZERO));
            }
        }
        initial_doc.compare.compare_window = debug_flags::is_set("SC_WIN");
        let mut app = Self {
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
            tasks: DocumentTasks::default(),
            net: None,
            doc: initial_doc,
            status: "就绪".into(),
            editing: None,
            find: FindState::default(),
            ai: ai_agent::AiState::default(),
            pivot_ui: pivot_ui::PivotUiState::default(),
            chart_studio: chart_ui::ChartStudioState::default(),
            comments_panel: comments_panel::CommentsPanelState::default(),
            print_studio: print_studio::PrintStudioState::default(),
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
                detached_canvas: false,
                detached_pick: None,
                workbook_windows: Vec::new(),
                split_grids: HashMap::new(),
            },
            app: AppRuntimeState {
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
                status_seen: String::new(),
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
                tree_open: false,
                home_query: String::new(),
                home_thumbs: std::collections::HashMap::new(),
                recent_cache: None,
                recent_fns_cache: None,
                recent_metadata: recent::MetadataWorker::new(ctx),
                recent_prune_rx: recent_prune_rx,
                recovery_worker: None,
                recovery_last_tick: std::time::Instant::now(),
                recovery_saved_gen: std::collections::HashMap::new(),
                recovery_inflight_gen: std::collections::HashMap::new(),
                recovery_orphans: Vec::new(),
                recovery_dlg_open: false,
                recovery_pw: None,
                recovery_open: None,
                version_history: Default::default(),
                xlink_last_check: None,
                xlink_stamps: std::collections::HashMap::new(),
                xlink_resolved: std::collections::HashMap::new(),
                xlink_tab_gens: std::collections::HashMap::new(),
                xlink_tab_uids: std::collections::HashMap::new(),
                xlink_bg_rx: None,
                xlinks_trusted_docs: std::collections::HashSet::new(),
                bg_print_rx: None,
                bg_printers_rx: None,
                macro_run_rx: None,
                import_wb_rx: None,
                csv_job: None,
            },
            editor: EditorSessionState {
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
                fx_expanded: false,
                name_buf: String::new(),
                name_edit: false,
                name_dropdown: false,
                name_focus_request: false,
                last_fill: None,
                last_paste: None,
                last_flash_fill: None,
                last_repeat_action: None,
                merge_pending: None,
                dv_alert: None,
                dv_force_once: false,
            },
            clipboard: ClipboardState {
                clip: None,
                clip_notes: Vec::new(),
                clip_threads: Vec::new(),
                clip_metadata_captured: false,
                clip_cf: Default::default(),
                clip_dv: Default::default(),
                clip_dynamic: Default::default(),
                clip_pic: None,
                pic_clip_obj: None,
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
            },
            find_jobs: FindJobsState {
                find_scan: None,
                find_navigation: None,
                replace_broadcast: std::collections::VecDeque::new(),
            },
            interaction: GridInteractionState {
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
                layout_drag_target: None,
                split_drag: None,
                tb_sel: None,
                tb_drag: None,
                tb_insert: false,
                chart_sel: None,
                chart_drag: None,
                pic_sel: None,
                pic_drag: None,
                ctx_menu: None,
                ctx_rects: Vec::new(),
                dv_open: None,
                dv_query: String::new(),
                dv_hilite: 0,
                note_hover_hold: None,
                last_comment_callout_rects: Vec::new(),
                callout_scroll_cmds: std::collections::HashMap::new(),
                last_view: Vec2::new(800.0, 600.0),
                last_pane: egui::Pos2::ZERO,
                last_grid_hit: None,
                last_sel_cell_rect: None,
                scroll_target: None,
                paint_scale: 1.0,
            },
            chrome: ChromeState {
                ribbon: ribbon::load(),
                ribbon_tab: debug_flags::var("SC_TAB").and_then(|v| v.parse().ok()).unwrap_or(1),
                ribbon_popup: None,
                ribbon_sub: None,
                ribbon_collapsed: debug_flags::is_set("SC_RIB_COLLAPSE"),
                ribbon_group_w: std::collections::HashMap::new(),
                ribbon_compact: false,
                keytips: debug_flags::is_set("SC_KEYTIPS"),
                keytip_tab: None,
                keytip_prefix: String::new(),
                alt_down: false,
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
            caches: RenderCacheState {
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
                validation_gen: 0,
                invalid_gen: u64::MAX,
                stats_job: None,
                stats_worker: None,
                img_cache: ImgCache::default(),
                image_links: Default::default(),
            },
            probes: ProbeState {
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
            dialogs: DialogsState {
                format: FormatDialogState {
                    fmt_dlg: false,
                    fmt_pending: false,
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
                },
                note: NoteDialogState {
                    note_edit: None,
                    note_edit_sheet: 0,
                    note_focus_requested: false,
                    note_edit_anchor: None,
                    note_editor_ui: comments_panel::NoteEditorUiState::default(),
                    note_reply_buf: String::new(),
                },
                data: DataDialogsState {
                    filter_popup: None,
                    filter_expanded_years: std::collections::HashSet::new(),
                    filter_expanded_months: std::collections::HashSet::new(),
                    data_dlg: None,
                    sort_warn_dlg: None,
                    split_confirm: None,
                    dedup_dlg: None,
                    adv_filter_dlg: None,
                    st_dlg: None,
                    ff_dlg: None,
                    cs_dlg: None,
                    fc_dlg: None,
                    wps_data_dialog: None,
                    csv_dlg: None,
                    csv_export_dlg: None,
                    dv_edit: None,
                    dv_edit_meta: DvEditMeta::default(),
                    dv_quick: false,
                },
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
                    audit_blame_popup: None,
                    audit_archive_msg: None,
                    zh_preview_dlg: false,
                    zh_preview: Vec::new(),
                    zh_preview_all_sheets: false,
                    zh_preview_sheet: None,
                    zh_preview_variant: init_zh_variant,
                    proof_dlg: false,
                    proof_list: Vec::new(),
                    proof_rules: sheetcore::proof::ProofRules::default(),
                    proof_only_sel: false,
                    a11y_open: false,
                    a11y_list: Vec::new(),
                },
                security: SecurityDialogsState {
                    protect_dlg: None,
                    pw_prompt: None,
                    modify_password_prompt: None,
                    resign_dialog: None,
                    native_edit_dialog: None,
                    enc_dlg: None,
                },
                collab_chart_app: CollabChartAppDialogsState {
                    members_open: false,
                    members_join_error: None,
                    join_addr: String::new(),
                    chart_edit: None,
                    chart_src: String::new(),
                    chart_reload_src: false,
                    chart_mgr: false,
                    tb_dlg: None,
                    pic_crop_dlg: None,
                    macro_win: None,
                    macro_run_dlg: None,
                    about_open: false,
                    help_open: false,
                    profile_open: false,
                    profile_draft: String::new(),
                    profile_msg: String::new(),
                    options_dlg_open: false,
                    options_dlg_tab: 0,
                },
            },
        };
        if canvas_only {
            app.workspace.show_start=false;
            app.workspace.has_open_workbook=true;
            app.workspace.detached_canvas=true;
            return app;
        }
        app.app.autosave = app.app.prefs.autosave;
        theme::set_current_theme(theme::AppTheme::from_u8(app.app.prefs.theme));
        if !debug_flags::has_any_sc() && !cfg!(test) {
            let orphans = recovery::scan_orphaned_entries();
            if !orphans.is_empty() {
                let count = orphans.len();
                app.app.recovery_orphans = orphans;
                app.app.recovery_dlg_open = true;
                app.set_notice(NoticeBanner {
                    level: NoticeLevel::Warn,
                    title: format!("检测到 {count} 份未正常保存的自动恢复草稿"),
                    detail: "程序上次异常退出前已在独立恢复区保存副本，点击查看可恢复或清理。".into(),
                    actions: vec![("查看恢复文件".into(), NoticeAction::OpenRecovery)],
                    tag: Some("recovery"),
                    target_doc_uid: None,
                });
            }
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
                            ext: "xlsx".into(),
                        },
                        recovery::RecoveryEntry {
                            token: "rec-0-102".into(),
                            title: "未命名工作簿 2".into(),
                            original_path: None,
                            saved_unix_secs: now.saturating_sub(2400),
                            pid: 0,
                            doc_uid: 102,
                            ext: "xlsx".into(),
                        },
                    ];
                    app.app.recovery_dlg_open = true;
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
                    app.app.tree_open = true;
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
    fn open_dropped_workbooks(&mut self, ctx: &egui::Context) { doc_io::open::open_dropped_workbooks(self, ctx); }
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
        self.recalc_async(None);
    }

    /// “计算工作表”：只把当前表及其下游拉进重算范围。
    fn recalc_sheet_async(&mut self, sheet: usize) {
        self.recalc_async(Some(sheet));
    }

    fn recalc_async(&mut self, sheet: Option<usize>) {
        if self.tasks.open_rx.is_some() || self.tasks.busy {
            self.status = "正在加载或重算，稍后再试".into();
            return;
        }
        let wb = self.wb.clone();
        self.tasks.open_recalc_revs = wb.sheets.iter().map(|s| s.cell_revision()).collect();
        let epoch = self.workspace.wb_epoch;
        let doc_gen = self.doc_gen;
        let (tx, rx) = std::sync::mpsc::channel();
        self.tasks.open_rx = Some(rx);
        self.tasks.busy = true;
        self.status = match sheet {
            Some(_) => "正在后台重算当前工作表…".into(),
            None => "正在后台重算全部公式…".into(),
        };
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let total = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        self.tasks.recalc_cancel = Some(cancel.clone());
        self.tasks.recalc_done = Some(done.clone());
        self.tasks.recalc_total = Some(total.clone());
        open_formulas::spawn_calculation(tx.clone(), move || {
            #[cfg(panic = "unwind")]
            let tx2 = tx.clone();
            let run_recalc = move || {
            use std::sync::atomic::Ordering;
            let mut wb = wb;
            let manual = wb.calc_manual;
            wb.calc_manual = false;
            let finished_all = match sheet {
                Some(si) => sheetcore::formula::recalc_sheet_with_progress(
                    &mut wb,
                    si,
                    Some(&cancel),
                    Some((&done, &total)),
                )
                .is_some(),
                None => sheetcore::formula::recalc_all_force_impl(
                    &mut wb,
                    Some(&cancel),
                    Some((&done, &total)),
                ),
            };
            if !finished_all || cancel.load(Ordering::Relaxed) {
                let _ = tx.send(OpenMsg::RecalcCancelled);
                return;
            }
            wb.calc_manual = manual;
            // 单表重算只清该表；全量重算由 recalc_all_force 清空。
            let deps = if sheet.is_none() { sheetcore::formula::deps::Deps::build_after_recalc(&wb) }
                else { sheetcore::formula::deps::Deps::build(&wb) };
            let _ = tx.send(OpenMsg::RecalcedWb(Box::new(wb), Box::new(deps), epoch, doc_gen, sheet.is_none()));
            };
            #[cfg(panic = "unwind")]
            if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run_recalc)) {
                let msg = p
                    .downcast_ref::<&str>()
                    .map(|x| x.to_string())
                    .or_else(|| p.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "未知 panic".to_string());
                let _ = tx2.send(OpenMsg::Failed(format!(
                    "后台重算异常退出（panic）：{msg}"
                )));
            }
            #[cfg(not(panic = "unwind"))]
            run_recalc();
        });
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

    // The legacy room protocol acknowledges cell clocks. Other workbook edits can
    // coexist with a cell generation, including metadata handlers which don't bump it.
    pub(crate) fn block_unsynced_guest_edit(&mut self, what: &str) -> bool {
        if self.is_collab_guest() {
            self.status = format!("协同访客暂不支持同步「{what}」，请由宿主操作，或先「断开协作」/「另存为」本地副本");
            return true;
        }
        false
    }

    fn sheet_layout_revs(sh: &sheetcore::model::Sheet) -> (u64, u64, u64, u64) {
        (
            sh.cols.revision(),
            sh.rows.revision(),
            sh.hidden_rows_user.revision(),
            sh.hidden_cols.revision(),
        )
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
            .is_some_and(|(tables, filter)| *tables == sh.tables && *filter == sh.filter)
    }

    fn validations_synced(&self, sh: &sheetcore::Sheet) -> bool {
        !sh.dv_dirty
            || self
                .doc.collab.synced_validations
                .get(&(self.doc_uid, sh.identity))
                .is_some_and(|dv| *dv == sh.dv)
    }

    fn host_receipt_covers_workbook(&self) -> bool {
        let wb = &self.wb;
        let pivots_covered = self.doc.collab.shift_intro.synced_pivots_digest
            == Some(sheetcore::pivot_sync::pivots_digest(wb))
            || (!wb.pivots.iter().any(|p| p.needs_rebuild(wb))
                && wb.pivots_removed_parts.is_empty()
                && wb.pivot_calc_fields.is_empty()
                && wb.pivot_shifts.is_empty());
        !wb.dirty || (self.only_shared_cell_edits() && !wb.names_dirty
            && pivots_covered
            && wb.chart_edits.is_empty() && !wb.links.iter().any(|l| l.refreshed)
            && wb.encryption.as_ref().map(|e| (&e.password, e.spin))
                == wb.source_encryption.as_ref().map(|e| (&e.password, e.spin))
            && !wb.sheets.iter().any(|sh| sh.page_dirty || sh.pictures_dirty
                || sh.col_styles_dirty || sh.row_styles_dirty || sh.cf_dirty || !self.validations_synced(sh)
                || sh.freeze_dirty || (sh.layout_dirty && !self.sheet_layout_is_synced(sh))
                || sh.scenarios_dirty || sh.ignored_errors_dirty
                || sh.outline_pr_dirty || !self.tables_and_filter_synced(sh) || sh.charts_dirty || sh.tab_color_dirty
                || sh.protect_dirty || ((sh.notes_dirty || sh.rich_dirty || sh.hyperlinks_dirty)
                    && !self.doc.collab.synced_record_metadata.get(&(self.doc_uid,sh.identity)).is_some_and(|m| m.covers(sh)))
                || sh.sparklines_dirty || sh.textboxes_dirty || sh.hidden_dirty))
    }

    #[cfg(test)]
    fn receive_host_save(&mut self, clock: u64) { doc_io::save::receive_host_save(self, clock); }
    fn receive_host_save_with_watermark(&mut self, clock: u64, watermark_seq: Option<u64>) { doc_io::save::receive_host_save_with_watermark(self, clock, watermark_seq); }
    fn format_save_error_detail(wb: &Workbook, error: String) -> String { doc_io::save::format_save_error_detail(wb, error) }
    fn save(&mut self, force_dialog: bool) { doc_io::save::save(self, force_dialog); }
    fn save_with_certificate(&mut self, force_dialog: bool, certificate: Option<document_sign_ui::SignatureChoice>) { doc_io::save::save_with_certificate(self, force_dialog, certificate); }
    fn save_host(&self) -> Option<(String, u64, Option<(u64, usize)>)> { doc_io::save::save_host(self) }
    fn check_save_host(path: &std::path::Path, my_session: Option<&str>) -> Option<String> { doc_io::save::check_save_host(path, my_session) }
    fn other_document_paths(&self, owner: usize) -> Vec<PathBuf> { doc_io::save::other_document_paths(self, owner) }
    pub(crate) fn confirm_export_path(path: &std::path::Path) -> anyhow::Result<Option<sheetcore::xlsx::SaveTarget>> { doc_io::save::confirm_export_path(path) }
    fn confirm_bound_export(target: sheetcore::xlsx::SaveTarget) -> Option<sheetcore::xlsx::SaveTarget> { doc_io::save::confirm_bound_export(target) }
    fn pick_save_path(wb: &Workbook, offer_text: bool) -> Result<Option<sheetcore::xlsx::SaveTarget>, String> { doc_io::save::pick_save_path(wb, offer_text) }
    fn start_document_save(
        wb: &mut Workbook,
        tasks: &mut DocumentTasks,
        diagnostic: Option<&sheetcore::xlsx::LoadDiag>,
        force_dialog: bool,
        other_paths: &[PathBuf],
        host: Option<(String, u64, Option<(u64, usize)>)>,
        generation: u64,
        deps: Option<std::sync::Arc<sheetcore::formula::deps::Deps>>,
    ) -> Result<String, String> {
        doc_io::save::start_document_save(wb, tasks, diagnostic, force_dialog, other_paths, host, generation, deps)
    }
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
    fn poll_save(&mut self) { doc_io::save::poll_save(self); }
    fn has_pending_save(&self) -> bool { doc_io::save::has_pending_save(self) }
    fn guest_can_save_local_copy(&self) -> bool { doc_io::save::guest_can_save_local_copy(self) }
    pub(crate) fn tick_autosave(&mut self, ctx: Option<&egui::Context>) { doc_io::save::tick_autosave(self, ctx); }
    fn closing_document(&self, uid: u64) -> bool { doc_io::save::closing_document(self, uid) }
    fn commit_edit_before_close(&mut self, ctx: &egui::Context) { doc_io::save::commit_edit_before_close(self, ctx); }
    fn pause_close(&mut self, uid: u64, error: Option<String>) { doc_io::save::pause_close(self, uid, error); }
    fn tab_close_confirm_dialog(&mut self, ctx: &egui::Context) { doc_io::dialogs::tab_close_confirm_dialog(self, ctx); }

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
    fn poll_async_ui_jobs(&mut self) {
        if let Some(rx) = &self.app.bg_print_rx {
            match rx.try_recv() {
                Ok(Ok(msg)) => {
                    self.app.bg_print_rx = None;
                    self.status = msg;
                }
                Ok(Err(err)) => {
                    self.app.bg_print_rx = None;
                    self.set_notice(NoticeBanner {
                        level: NoticeLevel::Error,
                        title: "打印失败".into(),
                        detail: err,
                        actions: Vec::new(),
                        tag: Some("print_err"),
                        target_doc_uid: Some(self.doc_uid),
                    });
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.app.bg_print_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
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
                Ok((uid, si, tr, tc, vr, vc, res)) => {
                    self.doc.calc.bg_goal_seek_rx = None;
                    if uid == self.doc_uid && si < self.wb.sheets.len() {
                        match res {
                            Ok(x) => {
                                let saved_si = self.sheet_idx;
                                self.sheet_idx = si;
                                let txn = self.txn_begin(&[(vr, vc)]);
                                self.wb.sheet_mut(si).set(
                                    vr,
                                    vc,
                                    Cell {
                                        value: Value::Number(x),
                                        formula: None,
                                    },
                                );
                                self.txn_end("单变量求解", txn);
                                self.fast_recalc_cells(&[(si, vr, vc), (si, tr, tc)]);
                                self.wb.dirty = true;
                                self.doc_gen = self.doc_gen.wrapping_add(1);
                                self.sheet_idx = saved_si;
                                self.dialogs.what_if.goal_msg = format!(
                                    "求解成功：{} = {:.6}",
                                    sheetcore::model::cell_name(vr, vc),
                                    x
                                );
                                self.status = self.dialogs.what_if.goal_msg.clone();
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
        self.poll_background_paste();
    }


    pub(crate) fn draw_notice_banner(&mut self, ctx: &egui::Context) {
        if self.workspace.show_start {
            return;
        }
        let Some(banner) = self.doc.load.notice.clone() else { return };
        let pal = theme::palette();
        let (bg, border, accent) = match banner.level {
            NoticeLevel::Info => (pal.info_bg, pal.info_border(), pal.info_fg),
            NoticeLevel::Warn => (pal.warn_bg, pal.warn_border(), pal.warn_fg),
            NoticeLevel::Error => (pal.err_bg, pal.err_border(), pal.err_fg),
        };
        let mut clicked_action: Option<NoticeAction> = None;
        let mut dismissed = false;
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
                let card = egui::Frame::NONE
                    .fill(bg)
                    .stroke(Stroke::new(1.0, border))
                    .corner_radius(8.0)
                    .inner_margin(egui::Margin {
                        left: 13,
                        right: 8,
                        top: 5,
                        bottom: 5,
                    })
                    .show(ui, |ui| {
                        // 先在右侧分配关闭与操作按钮，再在剩余左侧空间截断正文，避免窄窗/高缩放下操作按钮被长提示文字挤出可视区。
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if ui_kit::close_icon_button(ui, "关闭提示").clicked() {
                                dismissed = true;
                            }
                            for (label, act) in banner.actions.iter().rev() {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new(label)
                                                .font(ui_kit::medium_in(ui.ctx(), 11.5))
                                                .color(accent),
                                        )
                                        .fill(pal.card_bg)
                                        .stroke(Stroke::new(1.0, border))
                                        .corner_radius(6.0),
                                    )
                                    .clicked()
                                {
                                    clicked_action = Some(act.clone());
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
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&banner.detail)
                                                .size(11.5)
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
            });
        if dismissed {
            self.doc.load.notice = None;
        }
        if let Some(act) = clicked_action {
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
                    self.doc.load.notice = None;
                    if switch_to_target(self) {
                        self.save(false);
                    }
                }
                NoticeAction::SaveAs => {
                    self.doc.load.notice = None;
                    if switch_to_target(self) {
                        self.save(true);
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
                    self.app.recovery_dlg_open = true;
                }
                NoticeAction::RestartForUpdate => {
                    self.doc.load.notice = None;
                    self.restart_for_update_now(ctx);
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
        self.doc.collab.history_planted = self.doc.collab.struct_history.len();
        self.doc.collab.history_last_epoch = self.workspace.wb_epoch;
    }

    fn reset_struct_history(&mut self) {
        self.doc.collab.struct_history.clear();
        self.doc.collab.history_planted = 0;
        self.doc.collab.history_last_epoch = self.workspace.wb_epoch;
    }

    /// 把远端做过的结构改动套到当前工作簿上。
    /// 文件每次重新读入（Loaded/Recalced）都会得到「未改结构」的版本，
    /// 所以换过一次就要从头再套一遍。
    /// 快照接收期间（`self.in_snapshot`）暂不执行，交由 `SnapshotDone` 统一按权威边界结算。
    fn sync_history(&mut self) {
        if self.doc.collab.in_snapshot || self.doc.collab.struct_history.is_empty() {
            return;
        }
        if self.workspace.wb_epoch != self.doc.collab.history_last_epoch {
            self.doc.collab.history_planted = 0;
            self.doc.collab.history_last_epoch = self.workspace.wb_epoch;
        }
        if self.doc.collab.history_planted >= self.doc.collab.struct_history.len() {
            return;
        }
        let items: Vec<(usize, sheetcore::structural::Structural)> =
            self.doc.collab.struct_history[self.doc.collab.history_planted..].to_vec();
        for (sheet, op) in items.iter() {
            if *sheet < self.wb.sheets.len() {
                // 格子由快照给（已经是新坐标），这里只搬合并/条件格式等结构
                self.wb
                    .sheet_mut(*sheet)
                    .apply_structural_structure_only(op);
            }
        }
        for sheet in items.iter().map(|(sheet, _)| *sheet).collect::<std::collections::HashSet<_>>() {
            self.wb.refresh_table_filter_rows(sheet);
        }
        self.doc.collab.history_planted = self.doc.collab.struct_history.len();
        self.doc_gen = self.doc_gen.wrapping_add(1);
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
        if self.doc.collab.locks.is_locked_by_other(sheet, row, col, site) {
            self.doc.collab.locks
                .holder(sheet, row, col)
                .map(|h| h.name.clone())
        } else {
            None
        }
    }

    /// 开始编辑：没联网直接开；联网先申请租约，批准后才开
    /// 工作表受保护时阻止一切改内容的操作
    /// 只读查询：当前选区是否因后台构图或工作表保护而被禁止编辑（供菜单/功能区灰态判定，不改 status）
    pub(crate) fn is_edit_blocked(&self) -> bool {
        if self.doc.calc.deps_pending || self.net.as_ref().is_some_and(net::Net::pending_structure) {
            return true;
        }
        if self.wb.sheet(self.sheet_idx).protection.is_some() {
            let rects = self.sel_rects();
            if self.rects_have_locked(&rects) {
                return true;
            }
        }
        false
    }

    fn waiting_for_shared_snapshot(&mut self) -> bool {
        if self.is_collab_guest() && !self.doc.collab.joined_doc && !self.doc.collab.room_lost {
            self.status = "正在接收共享工作簿，完成同步后即可编辑".into();
            return true;
        }
        false
    }

    fn edit_blocked(&mut self) -> bool {
        if self.waiting_for_shared_snapshot() {
            return true;
        }
        if self.net.as_ref().is_some_and(net::Net::pending_structure) {
            self.status = "正在等待宿主确认插删操作".into();
            return true;
        }
        if self.doc.calc.deps_pending {
            self.status = "大型工作簿正在后台构建依赖图，请稍候再编辑".into();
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
        !pr.has_password() || (self.net.is_none() && !self.doc.collab.room_lost &&
            self.doc.analysis.range_grants.iter().any(|(doc,sheet,grant)| *doc==self.doc_uid && *sheet==identity && grant==pr))
    }

    fn local_locked_count(&self, sh:&sheetcore::Sheet, rect:(u32,u32,u32,u32)) -> u64 {
        column_clip::locked_count_with_ranges(&self.wb,sh,rect,|pr|self.range_edit_allowed(sh.identity,pr))
    }

    /// 受保护表的选择权限：Excel 的「选定锁定单元格 / 选定未锁定单元格」被关掉时点不进去。
    fn sel_blocked_at(&self, r: u32, c: u32) -> bool {
        let Some(p) = self.wb.sheet(self.sheet_idx).protection.as_ref() else {
            return false;
        };
        if !p.sheet {
            return false;
        }
        if self.cell_locked_on(self.sheet_idx, r, c) {
            !p.perms.select_locked
        } else {
            !p.perms.select_unlocked
        }
    }

    /// 整块选区门禁：名称框、鼠标拖选、Shift+点击、Shift+方向键都走这里；
    /// 走稀疏样式分层索引精确判定任意大小选区（消除 200k 逐格循环与超大选区误判）。
    fn rect_sel_blocked(&self, a: (u32, u32), b: (u32, u32)) -> bool {
        let sh = self.wb.sheet(self.sheet_idx);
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
            self.local_locked_count(sh, rect)>0
        } else {
            self.local_locked_count(sh,rect) < u64::from(rect.2-rect.0+1)*u64::from(rect.3-rect.1+1)
        }
    }

    fn block_selection(&mut self) {
        self.status = "工作表受保护：不允许选择该区域的单元格（审阅 → 撤销保护后可改）".into();
    }

    /// 选区里是否含锁定单元格；走稀疏样式分层索引精确判定，消除 200k 逐格扫描与大区域误报。
    fn rects_have_locked(&self, rects: &[(u32, u32, u32, u32)]) -> bool {
        let sh = self.wb.sheet(self.sheet_idx);
        rects
            .iter()
            .any(|&r| self.local_locked_count(sh,r)>0)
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
        if self.net.as_ref().is_some_and(net::Net::pending_structure) {
            self.status = "正在等待宿主确认插删操作".into();
            return false;
        }
        if self.doc.calc.deps_pending {
            self.status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
            return false;
        }
        if let Some(p) = self.wb.sheet(sheet).protection.as_ref() {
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
        self.wb
            .sheet(self.sheet_idx)
            .merges
            .iter()
            .copied()
            .find(|&(r1, c1, r2, c2)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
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

    /// 推送顶部可关闭分级消息条，并同步写入 `self.status`（保持既有诊断与测试契约兼容）。
    fn set_notice(&mut self, banner: NoticeBanner) {
        if banner.detail.is_empty() {
            self.status = banner.title.clone();
        } else {
            self.status = format!("{}：{}", banner.title, banner.detail);
        }
        self.doc.load.notice = Some(banner);
    }

    fn clear_notice_tag(&mut self, tag: &str) {
        if self.doc.load.notice.as_ref().is_some_and(|n| n.tag == Some(tag)) {
            self.doc.load.notice = None;
        }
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
        let old_sid = self.wb.sheet(sheet_idx).style_of(r, c);
        let old_st = self.wb.styles.get(old_sid).clone();
        let old_quote = self.wb.styles.quote_of(old_sid);
        let parsed = sheetcore::input_parse::parse_cell_input(raw, &old_st.format, self.wb.date_system);
        let wants_fmt = parsed.auto_format.filter(|_| {
            old_st.format.is_empty() || old_st.format.eq_ignore_ascii_case("General")
        });
        let quote_changed = parsed.quote_prefix != old_quote;
        let style_update = if wants_fmt.is_some() || quote_changed {
            let mut next_st = old_st;
            if let Some(fmt) = wants_fmt {
                next_st.format = fmt.into();
            }
            let new_sid = self.wb.styles.intern_with_quote(next_st.clone(), parsed.quote_prefix);
            (new_sid != old_sid).then_some((new_sid, next_st))
        } else {
            None
        };
        (parsed.value, style_update)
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
        self.wb.encryption.is_some() || self.wb.source_encryption.is_some()
    }

    fn apply_recalculated_workbook(wb: &mut Workbook, mut calculated: Workbook) {
        // The callers have checked the document generation. A save can still
        // acknowledge sheet edits and adopt a new path during that generation.
        for (live, result) in wb.sheets.iter_mut().zip(&mut calculated.sheets) {
            if live.identity == result.identity {
                live.take_calculation(result);
                std::mem::swap(live, result);
            }
        }
        wb.sheets = calculated.sheets;
        // The open worker also refreshes external link caches before evaluation.
        wb.links = calculated.links;
        wb.calc_pending = calculated.calc_pending;
        wb.calc_pending_sheets = calculated.calc_pending_sheets;
    }

    fn set_workbook_open_password(&mut self, password: String) {
        let shared = self.net.is_some();
        if shared {
            self.leave_session();
        }
        self.wb.encryption = Some(sheetcore::crypto::EncryptionSettings::new(password));
        self.wb.dirty = true;
        self.status = if shared {
            "已断开协作并设置打开密码，保存后生效"
        } else {
            "已设置打开密码，保存后生效"
        }.into();
    }

    fn reload_revisions(&mut self) {
        self.app.revision_writer.flush();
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

    fn add_revision(&mut self, path: &std::path::Path, entry: sheetcore::revision::Entry) {
        if !self.protected_workbook() {
            let legacy = !entry.remote && debug_flags::is_set("SC_REV_REVERT");
            self.app.revision_writer
                .enqueue(path.to_path_buf(), entry.clone(), legacy);
        }
        self.doc.audit.rev.push(entry);
        if self.doc.audit.rev.len() > 500 {
            let overflow = self.doc.audit.rev.len() - 500;
            self.doc.audit.rev.drain(0..overflow);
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
        let Some(path) = self.wb.path.clone() else {
            return;
        };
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
                        self.add_revision(&path, entry);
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
                self.add_revision(&path, entry);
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
        let Some(path) = self.wb.path.clone() else {
            return;
        };
        let Some(sheet) = self.wb.sheets.get(sheet_idx) else {
            return;
        };
        let who = self.peer_display_name(site);
        let mut e = sheetcore::revision::Entry::new(&who, site, label, &sheet.name);
        e.remote = true;
        e.note = note;
        self.add_revision(&path, e);
    }

    /// 把一次动作写进修订日志（本地动作）
    fn record_revision(&mut self, label: &str, deltas: &[sheetcore::undo::CellDelta]) {
        self.record_revision_sample(label, deltas, deltas.len());
    }

    fn record_revision_sample(&mut self, label: &str, deltas: &[sheetcore::undo::CellDelta], total: usize) {
        self.audit_note_local_deltas(label, deltas);
        let Some(path) = self.wb.path.clone() else {
            return; // 没保存过的新文件还不知道日志放哪
        };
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
        self.add_revision(&path, e);
    }

    fn ensure_deps_ready_or_bg(&mut self) {
        let total_cells: usize = self.wb.sheets.iter().map(|s| s.len()).sum();
        if total_cells <= 1_200 {
            if !self.doc.calc.deps_built || self.doc.calc.deps.is_empty() {
                let has_formula = self
                    .wb
                    .sheets
                    .iter()
                    .any(|s| s.has_formulas());
                if has_formula {
                    self.set_deps(sheetcore::formula::deps::Deps::build(&self.wb).into());
                }
                self.doc.calc.deps_built = true;
                self.doc.calc.bg_deps_rx = None;
            }
            return;
        }
        if self.doc.calc.deps_built {
            return;
        }
        // The open worker is already building the dependency graph in the background;
        // never spawn a second redundant full-workbook `Deps::build` competing for CPU/RAM.
        if self.tasks.open_rx.is_some() && !self.doc.collab.joined_doc && !self.doc.collab.in_snapshot {
            return;
        }
        let has_any_formula = self
            .wb
            .sheets
            .iter()
            .any(|s| s.has_formulas());
        if !has_any_formula {
            self.set_deps(sheetcore::formula::deps::Deps::empty().into());
            self.doc.calc.deps_built = true;
            self.doc.calc.bg_deps_rx = None;
            return;
        }
        if self.doc.calc.bg_deps_rx.is_none() {
            let sk = self.wb.clone();
            let uid = self.doc_uid;
            let epoch = self.workspace.wb_epoch;
            let generation = self.doc_gen;
            let (tx, rx) = std::sync::mpsc::channel();
            self.doc.calc.bg_deps_rx = Some(rx);
            std::thread::spawn(move || {
                let deps = sheetcore::formula::deps::Deps::build(&sk);
                let _ = tx.send((uid, epoch, generation, Box::new(deps)));
            });
        }
    }

    pub(crate) fn set_deps(&mut self, new_deps: std::sync::Arc<sheetcore::formula::deps::Deps>) {
        replace_deps(&mut self.doc.calc.deps, new_deps);
        self.doc.calc.pending_dep_updates.clear();
    }

    /// Return `Some(Arc<Deps>)` for a save/AI background worker ONLY when `deps_built` is true and
    /// all queued `pending_dep_updates` have been flushed into `self.deps`. Returns `None` if an
    /// active worker still holds an `Arc<Deps>` while formula edits are pending so saves/AI never
    /// compute with a stale dependency graph.
    pub(crate) fn fresh_deps_for_worker(
        &mut self,
    ) -> Option<std::sync::Arc<sheetcore::formula::deps::Deps>> {
        (self.doc.calc.deps_built && self.flush_pending_dep_updates()).then(|| self.doc.calc.deps.clone())
    }

    fn request_silent_bg_recalc(&mut self) {
        if self.tasks.open_rx.is_some() {
            self.doc.calc.open_edited_keys_overflow = true;
        }
        self.tasks.structural_recalc = None;
        self.tasks.needs_full = true;
        self.tasks.dirty_recalc_seeds.clear();
        self.cancel_silent_recalc();
    }

    fn update_dependency(&mut self, key: sheetcore::formula::deps::CellKey) {
        if !self.doc.calc.deps.cell_needs_update(&self.wb, key) {
            return;
        }
        if std::sync::Arc::strong_count(&self.doc.calc.deps) > 1 {
            self.doc.calc.pending_dep_updates.push(key);
        } else {
            std::sync::Arc::make_mut(&mut self.doc.calc.deps).update_cell(&self.wb, key);
        }
    }

    /// Flush queued incremental dependency updates once no background worker shares `Arc<Deps>`.
    /// Returns `true` when `self.deps` is fully up to date (or empty), `false` if a worker still holds it.
    fn flush_pending_dep_updates(&mut self) -> bool {
        if self.doc.calc.pending_dep_updates.is_empty() {
            return true;
        }
        if !self.doc.calc.deps_built {
            self.doc.calc.pending_dep_updates.clear();
            return true;
        }
        if std::sync::Arc::strong_count(&self.doc.calc.deps) > 1 {
            return false;
        }
        let mut pending = std::mem::take(&mut self.doc.calc.pending_dep_updates);
        pending.sort_unstable();
        pending.dedup();
        let deps = std::sync::Arc::make_mut(&mut self.doc.calc.deps);
        for key in pending {
            if deps.cell_needs_update(&self.wb, key) {
                deps.update_cell(&self.wb, key);
            }
            let has_spill = self
                .wb
                .sheets
                .get(key.0)
                .is_some_and(|sh| {
                    sh.spill_shapes
                        .contains_key(&sheetcore::model::CellRef::new(key.1, key.2))
                });
            if has_spill || deps.tracks_spill(key) {
                deps.refresh_spill_watch(&self.wb, key);
            }
        }
        true
    }

    fn cancel_silent_recalc(&mut self) {
        if let Some(c) = self.doc.calc.bg_recalc_cancel.take() {
            c.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.doc.calc.bg_recalc_rx = None;
    }

    fn poll_silent_recalc(&mut self) {
        self.flush_pending_dep_updates();
        if self.tasks.saving.is_some() && self.tasks.recalc_pending() {
            self.cancel_silent_recalc();
        }
        if let Some(rx) = &self.doc.calc.bg_deps_rx {
            match rx.try_recv() {
                Ok((uid, epoch, _generation, mut deps)) => {
                    if uid == self.doc_uid && epoch == self.workspace.wb_epoch {
                        // 即使期间有小批量编辑或改格式，只增量更新并发改动过的单元，绝不丢弃整份依赖图
                        for &k in &self.doc.calc.bg_recalc_concurrent_edits {
                            if deps.cell_needs_update(&self.wb, k) {
                                deps.update_cell(&self.wb, k);
                            }
                        }
                        for k in std::mem::take(&mut self.doc.calc.pending_dep_updates) {
                            if deps.cell_needs_update(&self.wb, k) {
                                deps.update_cell(&self.wb, k);
                            }
                        }
                        replace_deps(&mut self.doc.calc.deps, deps.into());
                        self.doc.calc.deps_built = true;
                    } else {
                        drop_large_deps_and_collect(deps.into());
                    }
                    self.doc.calc.bg_deps_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.doc.calc.bg_deps_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.doc.calc.bg_recalc_rx {
            match rx.try_recv() {
                Ok((uid, epoch, gen_at, calculated, d)) => {
                    self.doc.calc.bg_recalc_rx = None;
                    self.doc.calc.bg_recalc_cancel = None;
                    let concurrent = std::mem::take(&mut self.doc.calc.bg_recalc_concurrent_edits);
                    // 按单元版本与依赖闭包增量采纳：纯格式变更与无关单元格的并发编辑不再丢弃整份后台重算结果！
                    if uid == self.doc_uid && epoch == self.workspace.wb_epoch {
                        let graph_ref = d.as_deref().or_else(|| self.doc.calc.deps_built.then_some(self.doc.calc.deps.as_ref()));
                        let outcome = calculated.apply_with_deps_and_edits(
                            &mut self.wb,
                            graph_ref,
                            &concurrent,
                        );
                        if let Some(mut d) = d {
                            for &k in &concurrent {
                                if d.cell_needs_update(&self.wb, k) {
                                    d.update_cell(&self.wb, k);
                                }
                            }
                            for k in std::mem::take(&mut self.doc.calc.pending_dep_updates) {
                                if d.cell_needs_update(&self.wb, k) {
                                    d.update_cell(&self.wb, k);
                                }
                            }
                            replace_deps(&mut self.doc.calc.deps, d.into());
                            self.doc.calc.deps_built = true;
                        } else {
                            self.flush_pending_dep_updates();
                        }
                        match outcome {
                            document_tasks::ApplyOutcome::FullySynced => {
                                self.tasks.needs_full = false;
                                self.tasks.structural_recalc = None;
                                self.tasks.dirty_recalc_seeds.clear();
                                self.doc.calc.bg_recalc_first_dirty = None;
                                self.doc.calc.deps_built = true;
                                self.caches.cf_stats_gen = u64::MAX;
                                let same_gen = gen_at == self.doc_gen;
                                self.doc_gen = self.doc_gen.wrapping_add(1);
                                if same_gen {
                                    self.ai_recalculated(gen_at);
                                }
                            }
                            document_tasks::ApplyOutcome::PartialUntaintedAdopted
                                if !concurrent.is_empty() && self.doc.calc.deps_built =>
                            {
                                // 其余工作表与无关单元格已完成写回，仅对并发编辑过的种子运行带时间预算的
                                // `recalc_interactive_plan`；超预算或闭包过大时立刻派发后台增量重算，绝不在 UI 线程卡死。
                                let mut seeds = concurrent;
                                seeds.extend(self.tasks.dirty_recalc_seeds.iter().copied());
                                seeds.sort_unstable();
                                seeds.dedup();
                                let deps_fresh = self.flush_pending_dep_updates();
                                if self.doc.calc.manual_calc || self.wb.calc_manual {
                                    self.wb.calc_manual = true;
                                    self.tasks.needs_full = !deps_fresh;
                                    self.tasks.structural_recalc = None;
                                    self.tasks.dirty_recalc_seeds.clear();
                                    self.doc.calc.bg_recalc_first_dirty = None;
                                    if deps_fresh {
                                        sheetcore::formula::mark_pending(
                                            &mut self.wb,
                                            &self.doc.calc.deps,
                                            &seeds,
                                        );
                                    } else {
                                        self.wb.calc_pending = true;
                                        self.wb.calc_pending_sheets.extend(0..self.wb.sheets.len());
                                    }
                                } else {
                                    let plan = if deps_fresh {
                                        sheetcore::formula::recalc_interactive_plan(
                                            &mut self.wb,
                                            &self.doc.calc.deps,
                                            &seeds,
                                            true,
                                        )
                                    } else {
                                        sheetcore::formula::InteractiveRecalc::BackgroundDirty
                                    };
                                    match plan {
                                        sheetcore::formula::InteractiveRecalc::Complete => {
                                            self.tasks.needs_full = false;
                                            self.tasks.structural_recalc = None;
                                            self.tasks.dirty_recalc_seeds.clear();
                                            self.doc.calc.bg_recalc_first_dirty = None;
                                            self.wb.calc_pending = false;
                                            self.wb.calc_pending_sheets.clear();
                                            self.wb.mark_recalc_synced();
                                        }
                                        sheetcore::formula::InteractiveRecalc::BackgroundDirty => {
                                            self.tasks.needs_full = false;
                                            self.tasks.structural_recalc = None;
                                            self.tasks.dirty_recalc_seeds.extend(seeds);
                                            self.wb.calc_pending = true;
                                            self.doc.calc.bg_recalc_first_dirty = Some(std::time::Instant::now());
                                            if self.doc.calc.bg_recalc_rx.is_none()
                                                && !self.tasks.busy
                                                && self.tasks.saving.is_none()
                                                && !self.doc.calc.manual_calc
                                                && !self.wb.calc_manual
                                                && self.flush_pending_dep_updates()
                                            {
                                                let wake = self.doc.calc.bg_recalc_wake.clone();
                                                self.spawn_silent_recalc_worker(wake);
                                            }
                                        }
                                        sheetcore::formula::InteractiveRecalc::BackgroundFull => {
                                            self.tasks.needs_full = true;
                                            self.tasks.structural_recalc = None;
                                            self.wb.calc_pending = true;
                                            self.doc.calc.bg_recalc_first_dirty = Some(std::time::Instant::now());
                                            if self.doc.calc.bg_recalc_rx.is_none()
                                                && !self.tasks.busy
                                                && self.tasks.saving.is_none()
                                                && !self.doc.calc.manual_calc
                                                && !self.wb.calc_manual
                                            {
                                                let wake = self.doc.calc.bg_recalc_wake.clone();
                                                self.spawn_silent_recalc_worker(wake);
                                            }
                                        }
                                    }
                                }
                                self.caches.cf_stats_gen = u64::MAX;
                                self.doc_gen = self.doc_gen.wrapping_add(1);
                            }
                            _ => {
                                // 未能覆盖全部工作表（含动态数组溢出/迭代计算/未知动态依赖或并发结构变更）：
                                // 绝不清掉 needs_full，确保继续后台全算且期间保存仍写 fullCalcOnLoad="1"。
                                self.tasks.needs_full = true;
                                self.wb.calc_pending = true;
                                self.doc.calc.bg_recalc_first_dirty = Some(std::time::Instant::now());
                                if gen_at == self.doc_gen {
                                    self.doc.calc.deps_built = false;
                                    self.request_silent_bg_recalc();
                                }
                                self.caches.cf_stats_gen = u64::MAX;
                                self.doc_gen = self.doc_gen.wrapping_add(1);
                            }
                        }
                    } else {
                        drop_large_workbook_and_collect(*calculated.workbook);
                        if let Some(d) = d {
                            drop_large_deps_and_collect(d.into());
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.doc.calc.bg_recalc_rx = None;
                    self.doc.calc.bg_recalc_cancel = None;
                    self.doc.calc.bg_recalc_concurrent_edits.clear();
                }
            }
        }
    }

    /// Formulas done / total of the running full background recalculation, if known.
    fn silent_recalc_progress(&self) -> Option<(usize, usize)> {
        use std::sync::atomic::Ordering;
        let total = self.doc.calc.bg_recalc_progress.1.load(Ordering::Relaxed);
        (self.doc.calc.bg_recalc_rx.is_some() && total > 0)
            .then(|| (self.doc.calc.bg_recalc_progress.0.load(Ordering::Relaxed), total))
    }

    fn spawn_silent_recalc_worker(&mut self, wake: Option<egui::Context>) {
        self.doc.calc.bg_recalc_concurrent_edits.clear();
        self.doc.calc.bg_recalc_first_dirty = None;
        let wb_now = self.wb.clone();
        let revisions = wb_now.sheets.iter().map(|sh| sh.cell_revision()).collect();
        let incremental = (!self.tasks.needs_full && self.doc.calc.deps_built).then(|| {
            let seeds: Vec<_> = self.tasks.dirty_recalc_seeds.iter().copied().collect();
            (self.doc.calc.deps.clone(), seeds)
        });
        let structure = self
            .tasks
            .structural_recalc
            .as_ref()
            .filter(|s| s.generation == self.doc_gen)
            .cloned();
        let uid = self.doc_uid;
        let epoch = self.workspace.wb_epoch;
        let doc_gen = self.doc_gen;
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.doc.calc.bg_recalc_cancel = Some(cancel.clone());
        let progress: std::sync::Arc<(
            std::sync::atomic::AtomicUsize,
            std::sync::atomic::AtomicUsize,
        )> = Default::default();
        self.doc.calc.bg_recalc_progress = progress.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.doc.calc.bg_recalc_rx = Some(rx);
        std::thread::spawn(move || {
            use std::sync::atomic::Ordering;
            let mut wb2 = wb_now;
            let rebuilt = if let Some((deps, seeds)) = incremental {
                if !sheetcore::formula::recalc_dirty_cancelable(&mut wb2, &deps, &seeds, &cancel) {
                    return;
                }
                None
            } else if let Some(structure) = structure {
                match structure.apply(&mut wb2, &cancel) {
                    Some(index) => Some(Box::new(index)),
                    None if cancel.load(Ordering::Relaxed) => return,
                    None => {
                        let (done, total): &(
                            std::sync::atomic::AtomicUsize,
                            std::sync::atomic::AtomicUsize,
                        ) = &progress;
                        if !sheetcore::formula::recalc_all_force_impl(
                            &mut wb2,
                            Some(&cancel),
                            Some((done, total)),
                        ) {
                            return;
                        }
                        Some(Box::new(sheetcore::formula::deps::Deps::build_after_recalc(
                            &wb2,
                        )))
                    }
                }
            } else {
                let (done, total): &(
                    std::sync::atomic::AtomicUsize,
                    std::sync::atomic::AtomicUsize,
                ) = &progress;
                if !sheetcore::formula::recalc_all_force_impl(
                    &mut wb2,
                    Some(&cancel),
                    Some((done, total)),
                ) || cancel.load(Ordering::Relaxed)
                {
                    return;
                }
                Some(Box::new(sheetcore::formula::deps::Deps::build_after_recalc(
                    &wb2,
                )))
            };
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send((
                    uid,
                    epoch,
                    doc_gen,
                    CalculatedSnapshot {
                        revisions,
                        workbook: Box::new(wb2),
                    },
                    rebuilt,
                ));
                if let Some(wake) = wake {
                    wake.request_repaint();
                }
            }
        });
    }

    fn start_silent_recalc(&mut self, ctx: &egui::Context) {
        self.doc.calc.bg_recalc_wake = Some(ctx.clone());
        // The open worker owns the first calculation. Edits made meanwhile remain pending.
        if self.tasks.open_path.is_some() && !self.doc.collab.joined_doc && !self.doc.collab.in_snapshot {
            return;
        }
        // The assistant waits for this job instead of calculating its own copy.
        let pending_recalc = !self.doc.calc.manual_calc && !self.wb.calc_manual && self.tasks.recalc_pending();
        if pending_recalc && self.doc.calc.bg_recalc_first_dirty.is_none() {
            self.doc.calc.bg_recalc_first_dirty = Some(std::time::Instant::now());
        }
        let debounce_ready = self
            .tasks
            .last_edit
            .map(|t| t.elapsed().as_millis() >= 250)
            .unwrap_or(true)
            || self
                .doc.calc.bg_recalc_first_dirty
                .is_some_and(|t| t.elapsed().as_millis() >= 1_500);
        if pending_recalc
            && self.doc.calc.bg_recalc_rx.is_none()
            && !self.tasks.busy
            && self.tasks.saving.is_none()
            && debounce_ready
        {
            if !self.tasks.needs_full && self.doc.calc.deps_built && !self.flush_pending_dep_updates() {
                // Previous cancelled worker is still unwinding its `Arc<Deps>`; wait briefly so
                // pending incremental updates apply in-place without cloning `Deps` on UI thread.
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                return;
            }
            self.spawn_silent_recalc_worker(Some(ctx.clone()));
        } else if pending_recalc && self.doc.calc.bg_recalc_rx.is_none() {
            ctx.request_repaint_after(std::time::Duration::from_millis(260));
        }
    }

    fn fast_recalc_cells(&mut self, keys: &[(usize, u32, u32)]) {
        self.fast_recalc_cells_with_deadline(
            keys,
            std::time::Instant::now() + sheetcore::formula::INTERACTIVE_FRAME_BUDGET,
            false,
            false,
        );
    }

    pub(crate) fn fast_recalc_cells_with_deadline(
        &mut self,
        keys: &[(usize, u32, u32)],
        deadline: std::time::Instant,
        seeds_already_evaluated: bool,
        deps_already_updated: bool,
    ) {
        if keys.is_empty() {
            return;
        }
        if !self.wb.links.is_empty() {
            let _ = self.sync_xlinks_from_open_tabs_inline();
        }
        if self.tasks.open_rx.is_some() && !self.doc.calc.deps_built && !self.doc.collab.joined_doc && !self.doc.collab.in_snapshot {
            if !self.doc.calc.open_edited_keys_overflow {
                // Verify no untracked mutation occurred on any sheet outside `keys`, then advance
                // `open_tracked_revs` for the sheets touched by this `fast_recalc_cells` call.
                let mut touched_sheets = Vec::new();
                for &(si, _, _) in keys {
                    if !touched_sheets.contains(&si) {
                        touched_sheets.push(si);
                    }
                }
                let other_sheets_clean = self.tasks.open_tracked_revs.len() == self.wb.sheets.len()
                    && self.wb.sheets.iter().enumerate().all(|(si, sh)| {
                        touched_sheets.contains(&si)
                            || sh.cell_revision() == self.tasks.open_tracked_revs[si]
                    });
                if !other_sheets_clean
                    || self.doc.calc.open_edited_keys.len().saturating_add(keys.len()) > 2_048
                {
                    self.doc.calc.open_edited_keys.clear();
                    self.doc.calc.open_edited_keys_overflow = true;
                } else {
                    self.doc.calc.open_edited_keys.extend(keys.iter().copied());
                    for si in touched_sheets {
                        if let Some(sh) = self.wb.sheets.get(si) {
                            self.tasks.open_tracked_revs[si] = sh.cell_revision();
                        }
                    }
                }
            }
        }
        self.flush_pending_dep_updates();
        // Bulk edits (> 2,000 cells): batch-update dependencies and dispatch incremental dirty recalc
        // instead of throwing away the graph and degrading to a full-workbook recalculation.
        if keys.len() > 2_000 {
            let needs_full_for_spills_or_formulas = !self.doc.calc.deps_built
                || self.doc.calc.deps.requires_full_recalc()
                || bulk_edit_touches_spill_or_array_footprint(&self.wb, keys)
                || keys
                    .iter()
                    .filter(|&&k| self.doc.calc.deps.cell_needs_update(&self.wb, k))
                    .take(513)
                    .count()
                    > 512;
            if self.doc.calc.manual_calc || self.wb.calc_manual || needs_full_for_spills_or_formulas {
                self.wb.calc_manual |= self.doc.calc.manual_calc;
                self.recalc_all_and_deps_adaptive();
            } else {
                for &k in keys {
                    self.update_dependency(k);
                }
                if !self.doc.calc.deps.is_empty() && !self.tasks.needs_full {
                    self.tasks.dirty_recalc_seeds.extend(keys.iter().copied());
                    self.cancel_silent_recalc();
                }
            }
            return;
        }
        if !deps_already_updated {
            self.ensure_deps_ready_or_bg();
            if self.doc.calc.deps_built {
                for k in keys {
                    self.update_dependency(*k);
                }
            }
        }
        if self.doc.calc.manual_calc {
            self.wb.calc_manual = true;
            if self.doc.calc.deps_built && self.doc.calc.pending_dep_updates.is_empty() {
                sheetcore::formula::mark_pending(&mut self.wb, &self.doc.calc.deps, keys);
            } else {
                self.wb.calc_pending = true;
                self.wb.calc_pending_sheets.extend(0..self.wb.sheets.len());
            }
            self.status = "手动计算：已标记待计算（按 F9 或“开始计算”重算）".into();
            return;
        }
        // If a background worker still holds `Arc<Deps>` and formula dependencies are queued in
        // `pending_dep_updates`, avoid mutating/cloning `Deps` on UI thread: defer to incremental BG dirty recalc.
        if !self.doc.calc.pending_dep_updates.is_empty() {
            if self.doc.calc.bg_recalc_rx.is_some() && keys.len() <= 64 {
                self.doc.calc.bg_recalc_concurrent_edits.extend(keys.iter().copied());
            } else {
                self.cancel_silent_recalc();
            }
            if !self.tasks.needs_full {
                self.tasks.dirty_recalc_seeds.extend(keys.iter().copied());
                self.wb.calc_pending = true;
            }
            return;
        }
        // Guard UI thread when pasting many complex formula seeds into a large workbook:
        // `recalc_interactive_plan` evaluates all edited formula seeds synchronously before budgeting.
        let total_cells: usize = self.wb.sheets.iter().map(|s| s.len()).sum();
        if total_cells > 1_200
            && self.doc.calc.deps_built
            && !self.tasks.needs_full
            && !self.wb.calc_manual
        {
            let formula_seeds = keys
                .iter()
                .filter(|&&(si, r, c)| {
                    self.wb
                        .sheets
                        .get(si)
                        .and_then(|s| s.get(r, c))
                        .is_some_and(|cell| cell.formula.is_some())
                })
                .take(65)
                .count();
            if formula_seeds > 64 {
                self.tasks.dirty_recalc_seeds.extend(keys.iter().copied());
                self.cancel_silent_recalc();
                return;
            }
        }
        // 后台重算进行中遇到小批量编辑：记录并发编辑坐标以供返回时增量部分采纳，不再立刻取消并浪费已有进度
        if self.doc.calc.bg_recalc_rx.is_some() && keys.len() <= 64 {
            self.doc.calc.bg_recalc_concurrent_edits.extend(keys.iter().copied());
        }
        let plan = sheetcore::formula::recalc_interactive_plan_with_deadline(
            &mut self.wb,
            &self.doc.calc.deps,
            keys,
            self.doc.calc.deps_built,
            deadline,
            seeds_already_evaluated,
        );
        use sheetcore::formula::InteractiveRecalc;
        match plan {
            InteractiveRecalc::BackgroundFull => {
                if self.tasks.open_rx.is_some() && !self.doc.calc.deps_built && !self.doc.calc.open_edited_keys_overflow {
                    // `keys` were already tracked in `open_edited_keys` / `open_tracked_revs`;
                    // keep `open_edited_keys_overflow = false` so `OpenMsg::DepsReady`/`Recalced`
                    // can still patch loaded `Deps` incrementally once the open worker returns.
                    self.tasks.structural_recalc = None;
                    self.tasks.needs_full = true;
                    self.tasks.dirty_recalc_seeds.clear();
                    self.cancel_silent_recalc();
                } else if self.doc.calc.bg_recalc_rx.is_none() || keys.len() > 64 {
                    self.request_silent_bg_recalc();
                } else {
                    self.tasks.needs_full = true;
                }
            }
            InteractiveRecalc::BackgroundDirty if !self.tasks.needs_full => {
                self.tasks.dirty_recalc_seeds.extend(keys.iter().copied());
                if self.doc.calc.bg_recalc_rx.is_none() || keys.len() > 64 {
                    self.cancel_silent_recalc();
                }
            }
            _ => {}
        }
    }

    fn broadcast_cells(&mut self, keys: &[(usize, u32, u32)]) {
        if let (Some(peer), Some(net)) = (self.doc.collab.peer.as_mut(), self.net.as_ref()) {
            let blank = sheetcore::Cell::default();
            for chunk in keys.chunks(sheetcore::sync::LIVE_OP_BATCH) {
                let ops = chunk.iter().map(|&(si, r, c)| {
                    let cell = self.wb.sheet(si).get(r, c);
                    peer.local_set_shared(si, r, c, cell.as_deref().unwrap_or(&blank))
                }).collect();
                net.broadcast_shared_ops(ops);
            }
        }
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
        let coord = self.current_outbox_coord();
        self.doc.collab.rejoin_style_outbox.push(cell_shift::RejoinStyleEntry {
            doc_uid: self.doc_uid,
            coord,
            sheet,
            items,
        });
    }

    fn push_rejoin_merge(&mut self, sheet: usize, rect: (u32, u32, u32, u32), on: bool) {
        let coord = self.current_outbox_coord();
        self.doc.collab.rejoin_merge_outbox.push(cell_shift::RejoinMergeEntry {
            doc_uid: self.doc_uid,
            coord,
            sheet,
            rect,
            on,
        });
    }

    fn queue_or_broadcast_style(
        &mut self,
        sheet: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    ) {
        if items.is_empty() {
            return;
        }
        if let Some(net) = self.net.as_ref().filter(|n| n.is_live() && !self.doc.collab.room_lost) {
            net.broadcast_style(sheet, items);
        } else if self.should_queue_rejoin_outbox() {
            self.push_rejoin_style(sheet, items);
        }
    }

    fn queue_or_broadcast_merge(&mut self, sheet: usize, rect: (u32, u32, u32, u32), on: bool) {
        if let Some(net) = self.net.as_ref().filter(|n| n.is_live() && !self.doc.collab.room_lost) {
            net.broadcast_merge(sheet, rect, on);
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
        self.fast_recalc_cells(keys);
        self.broadcast_cells(keys);
    }

    /// 双击填充柄时的终点：看左右相邻列谁有连续数据（自动跳过筛选隐藏行）
    fn fill_down_limit(&self, c1: u32, c2: u32) -> u32 {
        let (_, _, r2, _) = self.sel_rect();
        fill_ops::fill_down_limit(self.wb.sheet(self.sheet_idx), r2, c1, c2)
    }

    /// Ctrl+D / Ctrl+R：用选区首行（首列）填满整个选区，公式按位移调整（自动跳过筛选隐藏行）；
    /// 单行按 Ctrl+D 时从上方最近可见行复制到当前行，单列按 Ctrl+R 时从左侧一列复制到当前列（Excel 同款）。
    fn fill_cmd(&mut self, down: bool) {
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
            self.caches.dv_filtered = Some((query.to_owned(), dv_matching_indices(&self.caches.dv_cache, query)));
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

    /// 零分配大小写不敏感前缀匹配：要求 `text` 严格长于 `prefix` 且忽略大小写以 `prefix` 开头。
    #[inline]
    fn text_starts_with_ignore_case_longer(text: &str, prefix: &str, pref_low: Option<&str>) -> bool {
        if prefix.is_ascii() {
            // UTF-8 保证任意 ASCII 字节 (< 0x80) 绝不会匹配多字节字符的首字节或续字节，
            // 故此快路径对纯 ASCII 及「ASCII 前缀 + 中文/Unicode 后缀」（如 "2026" 匹配 "2026年预算"）均严格正确且零分配。
            return text.len() > prefix.len()
                && text.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes());
        }
        let Some(pref_low) = pref_low else {
            return false;
        };
        let mut t_iter = text.chars().flat_map(char::to_lowercase);
        for pc in pref_low.chars() {
            if t_iter.next() != Some(pc) {
                return false;
            }
        }
        t_iter.next().is_some()
    }

    /// 零分配大小写不敏感相等比较。
    #[inline]
    fn text_eq_ignore_case(a: &str, b: &str) -> bool {
        if a.is_ascii() && b.is_ascii() {
            return a.eq_ignore_ascii_case(b);
        }
        a.chars()
            .flat_map(char::to_lowercase)
            .eq(b.chars().flat_map(char::to_lowercase))
    }

    /// 记忆式键入（AutoComplete）核心逻辑（与 `self.editing` 借用解耦，便于在 `draw_cell_editor` 绘制虚显后缀前当帧求值）：
    /// 扫描同列连续非空区域，存在唯一前缀匹配时返回 `(完整原文, 待虚显后缀)`，遇第二个不同候选立刻提前退出。
    pub(crate) fn autocomplete_column_match_in(
        enabled: bool,
        sh: &sheetcore::model::Sheet,
        r: u32,
        c: u32,
        prefix: &str,
    ) -> Option<(String, String)> {
        if !enabled || prefix.is_empty() || prefix.starts_with('=') || prefix.contains('\n') {
            return None;
        }
        let pref_low_owned = (!prefix.is_ascii()).then(|| prefix.to_lowercase());
        let pref_low = pref_low_owned.as_deref();
        let mut found: Option<&str> = None;
        enum ScanStep {
            Continue,
            BlankStop,
            Ambiguous,
        }
        let mut scan_cell = |rr: u32| -> ScanStep {
            let Some(view) = sh.get_view(rr, c) else {
                return ScanStep::BlankStop;
            };
            let is_blank = match view {
                sheetcore::store::CellView::Number(_) => false,
                sheetcore::store::CellView::Value(v) => v.is_empty(),
                sheetcore::store::CellView::Cell(cell) => cell.is_blank(),
            };
            if is_blank {
                return ScanStep::BlankStop;
            }
            if let Some(t) = view.as_str() {
                if Self::text_starts_with_ignore_case_longer(t, prefix, pref_low) {
                    if let Some(prev) = found {
                        if !Self::text_eq_ignore_case(prev, t) {
                            // 存在多个不同候选时立刻提前中止扫描（与 Excel 行为一致，杜绝继续扫满 4096 行）
                            return ScanStep::Ambiguous;
                        }
                    } else {
                        found = Some(t);
                    }
                }
            }
            ScanStep::Continue
        };
        let mut up = r;
        let mut steps = 0usize;
        while up > 0 && steps < 2048 {
            up -= 1;
            steps += 1;
            match scan_cell(up) {
                ScanStep::Continue => {}
                ScanStep::BlankStop => break,
                ScanStep::Ambiguous => return None,
            }
        }
        let mut dn = r;
        steps = 0;
        while dn + 1 < 1_048_576 && steps < 2048 {
            dn += 1;
            steps += 1;
            match scan_cell(dn) {
                ScanStep::Continue => {}
                ScanStep::BlankStop => break,
                ScanStep::Ambiguous => return None,
            }
        }
        let full = found?;
        let prefix_chars = prefix.chars().count();
        let suffix: String = full.chars().skip(prefix_chars).collect();
        (!suffix.is_empty()).then_some((full.to_string(), suffix))
    }

    /// 记忆式键入（AutoComplete）：扫描同列连续文本区域，若存在唯一前缀匹配则返回 `(完整原文, 待虚显后缀)`。
    fn autocomplete_column_match(&self, r: u32, c: u32, prefix: &str) -> Option<(String, String)> {
        Self::autocomplete_column_match_in(
            self.app.prefs.autocomplete,
            self.wb.sheet(self.sheet_idx),
            r,
            c,
            prefix,
        )
    }

    /// Alt+↓ / 点击箭头：打开序列下拉，并把高亮放在当前值上（Excel 的行为）。
    fn dv_open_for_selection(&mut self) {
        let (r, c) = self.sel;
        if self.editing.is_some() {
            return;
        }
        self.refresh_dv_source(r, c);
        if self.caches.dv_cache.is_empty() {
            self.status = "当前单元格没有可用的序列来源".into();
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
            let text = if !items.is_empty() && !sheetcore::dv::valid_selected_items(&items,|s|source.contains(s)) {
                if !replace_stale { self.status = "列表来源已更改，请在下拉面板中确认替换失效项".into(); return false; }
                let mut seen = std::collections::HashSet::new();
                items.retain(|s| !s.is_empty() && source.contains(s) && seen.insert(s.clone()));
                if !items.iter().any(|s|s==v){items.push(v.to_owned());}
                sheetcore::dv::encode_selected(items)
            } else { sheetcore::dv::toggle_selected(&old, v) };
            if text.is_empty() && !rule.allow_blank {
                self.status = "此列表至少需要选中一项".into();
                return false;
            }
            (if text.is_empty() { Value::Empty } else { Value::Text(text.into()) }, None)
        } else { self.parse_input_for_cell(self.sheet_idx, dr, dc, v) };
        let cell = Cell {
            value,
            formula: None,
        };
        let key = (self.sheet_idx, dr, dc);
        let txn = self.txn_begin(&[(dr, dc)]);
        self.wb.sheet_mut(self.sheet_idx).set(dr, dc, cell.clone());
        if let Some((new_sid, _)) = &style_update {
            self.wb.sheet_mut(self.sheet_idx).set_style(dr, dc, *new_sid);
        }
        self.caches.cf_inputs.grid.mark_cells_dirty([(dr, dc)]);
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.txn_end("选择验证下拉值", txn);
        self.fast_recalc_cells(&[key]);
        if let (Some(peer), Some(net)) = (self.doc.collab.peer.as_mut(), self.net.as_ref()) {
            let op = peer.local_set(self.sheet_idx, dr, dc, &cell);
            net.broadcast_op(op);
            if let Some((_, st)) = style_update {
                net.broadcast_style(self.sheet_idx, vec![(dr, dc, st)]);
            }
        }
        self.status = format!("已选择 {v}");
        true
    }

    /// 填充柄：委托给 4 向智能填充引擎（保留原有签名）
    fn fill_to(&mut self, target_row: u32, vertical: bool) {
        fill_ops::fill_to(self, target_row, vertical);
    }

    fn fill_to_checked(&mut self, target_row: u32, vertical: bool) -> bool {
        fill_ops::fill_to_checked(self, target_row, vertical)
    }

    pub(crate) fn apply_col_widths_undoable(&mut self, updates: Vec<(u32, f32)>, status_msg: String) {
        if self.prot_denied(sheetcore::protection::ProtOp::FormatColumns, "调整列宽") {
            return;
        }
        if updates.is_empty() {
            return;
        }
        let idx = self.sheet_idx;
        let mut changed_updates: Vec<(u32, f32)> = Vec::new();
        let mut meta_diffs: Vec<(u32, Option<f32>, Option<f32>)> = Vec::new();
        {
            let sh = self.wb.sheet(idx);
            for (c, w) in updates {
                let before = sh.cols.size(c);
                if (before - w).abs() > 0.01 {
                    changed_updates.push((c, w));
                    if self.net.is_none() {
                        meta_diffs.push((c, Some(before), Some(w)));
                    }
                }
            }
        }
        if changed_updates.is_empty() {
            self.status = status_msg;
            return;
        }
        let layout_ok_before = {
            let sh = self.wb.sheet(idx);
            !sh.layout_dirty || self.sheet_layout_is_synced(sh)
        };
        {
            let sh = self.wb.sheet_mut(idx);
            sh.cols.set_many(changed_updates.iter().copied());
            sh.layout_dirty = true;
        }
        let was_shared_only = self.only_shared_cell_edits();
        if let Some(net) = self.net.as_ref() {
            let synced = net.broadcast_sheet_meta(
                idx,
                sheetcore::sync::SheetMetaKind::ColWidths(changed_updates),
            );
            self.mark_sheet_layout_synced(idx, synced && layout_ok_before);
            let effects = sheetcore::tx::TxEffects {
                touched_sheets: vec![idx],
                ..Default::default()
            };
            self.apply_tx_effects("自动调整列宽", &effects);
        } else {
            let edit = sheetcore::undo::MetaEdit {
                sheet: idx,
                col_widths: meta_diffs,
                ..Default::default()
            };
            self.commit_meta_tx(
                "自动调整列宽",
                (idx, self.sel.0, self.sel.1),
                edit,
                sheetcore::tx::RecalcScope::None,
                false,
                Vec::new(),
            );
        }
        if was_shared_only && self.is_delegated_collab_client() {
            self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
        }
        self.status = status_msg;
    }

    pub(crate) fn apply_row_heights_undoable(&mut self, updates: Vec<(u32, f32)>, status_msg: String) {
        if self.prot_denied(sheetcore::protection::ProtOp::FormatRows, "调整行高") {
            return;
        }
        if updates.is_empty() {
            return;
        }
        let idx = self.sheet_idx;
        let mut filtered_updates: Vec<(u32, f32)> = Vec::new();
        let mut meta_diffs: Vec<(u32, Option<f32>, Option<f32>)> = Vec::new();
        {
            let sh = self.wb.sheet(idx);
            for (r, h) in updates {
                let before = sh.rows.size(r);
                if (before - h).abs() > 0.01 {
                    filtered_updates.push((r, h));
                    if self.net.is_none() {
                        meta_diffs.push((r, Some(before), Some(h)));
                    }
                }
            }
        }
        if filtered_updates.is_empty() {
            self.status = status_msg;
            return;
        }
        if self.net.is_some() && filtered_updates.len() > 100_000 {
            self.status = "协作模式下单次最多调整 100,000 行行高，请缩小选区后分批操作".into();
            return;
        }
        let layout_ok_before = {
            let sh = self.wb.sheet(idx);
            !sh.layout_dirty || self.sheet_layout_is_synced(sh)
        };
        {
            let sh = self.wb.sheet_mut(idx);
            sh.rows.set_many(filtered_updates.iter().copied());
            sh.layout_dirty = true;
        }
        let was_shared_only = self.only_shared_cell_edits();
        if let Some(net) = self.net.as_ref() {
            let synced = net.broadcast_sheet_meta(
                idx,
                sheetcore::sync::SheetMetaKind::RowHeights(filtered_updates),
            );
            self.mark_sheet_layout_synced(idx, synced && layout_ok_before);
            let effects = sheetcore::tx::TxEffects {
                touched_sheets: vec![idx],
                ..Default::default()
            };
            self.apply_tx_effects("自动调整行高", &effects);
        } else {
            let edit = sheetcore::undo::MetaEdit {
                sheet: idx,
                row_heights: meta_diffs,
                ..Default::default()
            };
            self.commit_meta_tx(
                "自动调整行高",
                (idx, self.sel.0, self.sel.1),
                edit,
                sheetcore::tx::RecalcScope::None,
                false,
                Vec::new(),
            );
        }
        if was_shared_only && self.is_delegated_collab_client() {
            self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
        }
        self.status = status_msg;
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
        let orig_col = preferred_col.unwrap_or(self.sel.1);
        let raw = self.sel_rect();
        let table = (tab == 0).then(|| self.selected_table_sort_range()).flatten();
        let (r1, c1, r2, c2) =
            if let Some(reg) = table {
                self.sel = (reg.0, reg.1);
                self.sel_end = (reg.2, reg.3);
                reg
            } else if tab == 0 && raw.0 == raw.2 && raw.1 == raw.3 {
                let reg = sheetcore::sort_filter::current_region(
                    self.wb.sheet(self.sheet_idx),
                    raw.0,
                    raw.1,
                );
                if reg.2 > reg.0 || reg.3 > reg.1 {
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
        let cf_book = (matches!(dlg.sort_mode,4..=6) && !self.wb.sheet(self.sheet_idx).cf.blocks.is_empty())
            .then(||std::sync::Arc::new(self.wb.clone()));
        if dlg.sort_by_row {
            let row = self.sel.0.clamp(r1, r2);
            let asc = dlg.keys.first().map(|(_, a, _)| *a).unwrap_or(true);
            let header_col = dlg.header
                || sheetcore::sort_filter::has_header_col(
                    self.wb.sheet(self.sheet_idx),
                    r1,
                    c1,
                    r2,
                    c2,
                );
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
                    header: header_col,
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

    /// UI-22：Ctrl+Q 命令搜索（数据来自 ribbon 控件，执行走同一 ribbon_action）。
    fn command_palette(&mut self, ctx: &egui::Context) {
        let shortcut = ctx.input(|i| i.modifiers.ctrl && i.key_pressed(Key::Q));
        if shortcut {
            self.chrome.palette_open = true;
            self.chrome.palette_q.clear();
            self.chrome.palette_idx = 0;
        }
        if !self.chrome.palette_open {
            return;
        }
        let all = palette::entries(self);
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
                    self.ribbon_action(&action, ctx);
                }
            }
        }
    }
    fn run_split(&mut self, dlg: &DataDlg) {
        let Some((r1, c1, r2, c2)) = self.clamp_rect_to_used(self.sel_rect()) else {
            self.status = "选区内没有可分列的数据".into();
            return;
        };
        let fixed = if dlg.split_fixed {
            match sheetcore::data_tools::parse_fixed_widths(&dlg.widths) {
                Some(w) => Some(w),
                None => {
                    self.status = "固定宽度要写正整数，逗号分隔，如 10,20,15".into();
                    return;
                }
            }
        } else {
            None
        };
        let destination = if dlg.destination.trim().is_empty() {
            None
        } else {
            match Self::parse_addr(dlg.destination.trim()) {
                Some(rc) => Some(rc),
                None => {
                    self.status = format!("目标区域「{}」无效，请写成如 D1", dlg.destination.trim());
                    return;
                }
            }
        };
        let extra_delims: Vec<char> = dlg.extra_delims.chars().collect();
        let opts = sheetcore::data_tools::SplitOpts {
            delim: dlg.delim.chars().next().unwrap_or(','),
            extra_delims,
            destination,
            merge_consecutive: dlg.merge_consecutive && fixed.is_none(),
            quote: dlg.quote && fixed.is_none(),
            detect_types: dlg.detect_types,
            date_system: self.wb.date_system,
            fixed_widths: fixed,
            col_modes: parse_col_modes(&dlg.col_modes),
        };
        let dry = sheetcore::data_tools::text_to_columns_ex(
            self.wb.sheet_mut(self.sheet_idx),
            (r1, c1, r2, c2),
            &opts,
            true,
        );
        // 分列会向右写出 width 列：权限门禁和撤销都必须覆盖选区与目标展开后的区域
        let (dst_r1, dst_c1) = destination.unwrap_or((r1, c1));
        let dst_r2 = (dst_r1 + (r2 - r1)).min(1_048_575);
        let expanded_c2 = dst_c1 + dry.width.max(1) as u32 - 1;
        let dst_c2 = if destination.is_none() {
            expanded_c2.max(c2)
        } else {
            expanded_c2
        }
        .min(16_383);
        if (dst_r2 - dst_r1 + 1) as u64 * (dst_c2 - dst_c1 + 1) as u64 > 200_000 {
            self.status = "分列展开后超过 20 万格，请分批处理".into();
            return;
        }
        if self.rect_overlaps_any_pivot(self.sheet_idx, (dst_r1, dst_c1, dst_r2, dst_c2)) {
            self.status = "分列目标区域包含数据透视表，无法执行".into();
            return;
        }
        let keys = sheetcore::undo::rect_keys(dst_r1, dst_c1, dst_r2, dst_c2);
        if !self.write_preflight(&keys, "分列") {
            return;
        }
        if dry.overwritten > 0 && self.dialogs.data.split_confirm != Some((self.doc_gen, dry.overwritten)) {
            self.dialogs.data.split_confirm = Some((self.doc_gen, dry.overwritten));
            self.status = format!(
                "分列会覆盖右侧 {} 个非空格子，再点一次「执行」确认",
                dry.overwritten
            );
            return;
        }
        self.dialogs.data.split_confirm = None;
        let txn = self.txn_begin(&keys);
        let report = sheetcore::data_tools::text_to_columns_ex(
            self.wb.sheet_mut(self.sheet_idx),
            (r1, c1, r2, c2),
            &opts,
            false,
        );
        let n = report.width;
        if !report.date_cells.is_empty() {
            let mut st = sheetcore::style::CellStyle::default();
            st.format = "yyyy-mm-dd".into();
            let id = self.wb.styles.intern(st);
            for (r, c) in &report.date_cells {
                self.wb.sheet_mut(self.sheet_idx).set_style(*r, *c, id);
            }
        }
        self.txn_end("分列", txn);
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.recalc_all_and_deps_adaptive();
        self.status = if n <= 1 {
            "没有找到分隔符".into()
        } else {
            format!("已分成 {n} 列")
        };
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
        self.dialogs.data.csv_dlg = Some(CsvDlg::new(path, sheet_edit_target::SheetEditTarget::current(self, self.sel), self.wb.sheet(self.sheet_idx).reorder_snapshot()));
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
        let (r1, c1, r2, c2) = rect;
        let overlaps = |a: (u32, u32, u32, u32)| a.0 <= r2 && r1 <= a.2 && a.1 <= c2 && c1 <= a.3;
        let contains = |a: (u32, u32, u32, u32)| r1 <= a.0 && c1 <= a.1 && r2 >= a.2 && c2 >= a.3;
        for &(_, arr_rect) in &sheet.arrays {
            if overlaps(arr_rect) && !contains(arr_rect) {
                return true;
            }
        }
        false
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
        if Self::rect_has_protected_locked_cell(&self.wb, self.wb.sheet(si), rect) {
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
        if self.prot_denied(sheetcore::protection::ProtOp::FormatCells, "创建表格")
            || self.block_unsynced_guest_edit("创建表格")
        {
            return;
        }
        let raw = self.sel_rect();
        let (r1, c1, r2, c2) = self
            .clamp_rect_to_used(raw)
            .unwrap_or((raw.0, raw.1, raw.2.min(raw.0 + 1), raw.3.min(raw.1 + 1)));
        if r2 - r1 < 1 || c2 == c1 {
            self.status = "表格至少要两行两列（首行是列名）".into();
            return;
        }
        if c2 - c1 + 1 > 512 {
            self.status = "表格列数过多（最多支持 512 列），请缩小选区".into();
            return;
        }
        let mut names: Vec<String> = Vec::new();
        for c in c1..=c2 {
            let v = self.wb.display_cell(self.sheet_idx, r1, c);
            names.push(if v.trim().is_empty() {
                format!("列{}", c - c1 + 1)
            } else {
                v
            });
        }
        // 名字不能重复，Excel 也不允许
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for i in 0..names.len() {
            let mut base = names[i].clone();
            let mut k = 2;
            while seen.contains(&base.to_lowercase()) {
                base = format!("{}_{k}", names[i]);
                k += 1;
            }
            seen.insert(base.to_lowercase());
            names[i] = base;
        }
        let sh = self.wb.sheet(self.sheet_idx);
        let overlaps = |(a, b, d, e)| a <= r2 && b <= c2 && d >= r1 && e >= c1;
        if sh.tables.iter().any(|t| overlaps(t.range))
            || sh.filter.as_ref().is_some_and(|f| overlaps(f.range) && f.range != (r1, c1, r2, c2))
        {
            self.status = "新表格不能与现有表格或其他筛选区域重叠".into();
            return;
        }
        let existing: std::collections::HashSet<String> = self
            .wb.sheets.iter()
            .flat_map(|sh| sh.tables.iter())
            .flat_map(|t| [t.name.to_lowercase(), t.display.to_lowercase()])
            .collect();
        let mut n = 1usize;
        while existing.contains(&format!("table{n}")) {
            n += 1;
        }
        let name = format!("Table{n}");
        let t = sheetcore::table::Table {
            column_ids: (1..=names.len() as u32).collect(),
            name: name.clone(),
            display: name.clone(),
            range: (r1, c1, r2, c2),
            columns: names,
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            totals_fns: Vec::new(),
            calculated_columns: Default::default(),
            filter: None,
        };
        let si = self.sheet_idx;
        let before_tables = self.wb.sheet(si).tables.clone();
        let before_filter = self.wb.sheet(si).filter.clone();
        let before_hidden = self.wb.sheet(si).hidden_rows.clone();
        {
            let sh = self.wb.sheet_mut(si);
            sh.separate_table_filter();
            sh.tables.push(t);
            sh.tables_dirty = true;
            let range = (r1, c1, r2, c2);
            if sh.filter_for_range(range).is_none() {
                sh.set_table_filter(&name, range, Some(sheetcore::sort_filter::Filter::new(r1, c1, r2, c2)));
            }
            sh.filter_dirty = true;
            sh.bump_display_style_revision();
        }
        let after_tables = self.wb.sheet(si).tables.clone();
        let after_filter = self.wb.sheet(si).filter.clone();
        let after_hidden = self.wb.sheet(si).hidden_rows.clone();
        self.commit_meta_tx(
            "创建表格",
            (si, self.sel.0, self.sel.1),
            sheetcore::undo::MetaEdit {
                sheet: si,
                tables: Some((before_tables, after_tables)),
                filter: Some((before_filter, after_filter, before_hidden, after_hidden)),
                ..Default::default()
            },
            sheetcore::tx::RecalcScope::None,
            false,
            Vec::new(),
        );
        self.status = format!("已创建表格 {}（{}）", name, sheetcore::table::a1((r1, c1, r2, c2)));
    }

    fn active_share_addr_and_secret(&self) -> (Option<String>, String) {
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
                    self.wb
                        .path
                        .as_ref()
                        .and_then(|p| session_lock::read(p))
                        .map(|i| i.host)
                })
                .or_else(|| {
                    let a = self.dialogs.collab_chart_app.join_addr.trim();
                    (!a.is_empty()).then(|| a.to_string())
                })
        };
        (addr, net.share_secret.clone())
    }

    /// 局域网实时协作中心：单文件一键局域网共享（不暴露同目录其他文件）、粘贴邀请码秒加、在线成员与锁定定位
    fn members_window(&mut self, ctx: &egui::Context) {
        if !self.dialogs.collab_chart_app.members_open {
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
        let (active_addr, share_secret) = self.active_share_addr_and_secret();
        let host_addr = active_addr.or(cached_lock_host);
        let current_doc_name = self.tab_title(self.workspace.active_tab);
        let remote_doc_name = self
            .net
            .as_ref()
            .filter(|n| !n.hosting)
            .and_then(|n| n.connected_doc_title())
            .unwrap_or_else(|| current_doc_name.clone());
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

        let actions = members_ui::show(
            ctx,
            &mut members_ui::MembersWindowCtx {
                open: &mut self.dialogs.collab_chart_app.members_open,
                join_addr: &mut self.dialogs.collab_chart_app.join_addr,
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
                peers,
            },
        );

        let mut do_join = false;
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
                        match session_lock::set_dir_marked_shared(&path, en) {
                            Ok(()) => {
                                if en {
                                    self.doc.collab.auto_share = true;
                                    if self.net.is_none() && self.can_auto_share(&path) {
                                        self.start_host_auto(&path);
                                    }
                                }
                                self.status = if en {
                                    "已标记为协作目录，其他用户打开同一文件即可自动进入实时协作"
                                        .into()
                                } else {
                                    "已取消当前目录的协同共享标记".into()
                                };
                            }
                            Err(e) => self.status = format!("设置协同目录失败：{e}"),
                        }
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
                    self.start_host();
                }
                members_ui::MembersUiAction::PasteAndJoin => {
                    let clip = arboard::Clipboard::new()
                        .ok()
                        .and_then(|mut cb| cb.get_text().ok())
                        .unwrap_or_default();
                    if clip.trim().is_empty() {
                        let msg = "剪贴板为空，请先复制其他用户发来的邀请消息或邀请码".to_string();
                        self.status = msg.clone();
                        self.dialogs.collab_chart_app.members_join_error = Some(msg);
                    } else {
                        self.dialogs.collab_chart_app.join_addr = clip;
                        do_join = true;
                    }
                }
                members_ui::MembersUiAction::ClosedWhileHomeJoining => {
                    self.leave_session();
                    self.revert_pending_home_join(None);
                }
                members_ui::MembersUiAction::JoinShared => {
                    do_join = true;
                }
                members_ui::MembersUiAction::LeaveSession => {
                    self.leave_session();
                }
                members_ui::MembersUiAction::OpenFirewallPort => {
                    self.open_firewall_port();
                }
                members_ui::MembersUiAction::JumpToCell {
                    sheet_idx: sh,
                    row: r,
                    col: c,
                } => {
                    if sh < self.wb.sheets.len() && sh != self.sheet_idx {
                        let _ = self.switch_sheet_view(sh);
                    }
                    self.sel = (r, c);
                    self.sel_end = (r, c);
                    self.ensure_visible();
                    self.status = format!("已定位到 {}", cell_name(r, c));
                }
            }
        }
        if do_join {
            self.join_shared();
            if self.net.is_none() && self.dialogs.collab_chart_app.members_join_error.is_none() {
                self.dialogs.collab_chart_app.members_join_error = Some(self.status.clone());
            }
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

    /// 统一条件格式写事务：权限校验 + 协作访客门控 + MetaEdit 撤销记录 + 脏标记 + 缓存失效。
    pub(crate) fn mutate_cf<F>(&mut self, label: &str, f: F) -> bool
    where
        F: FnOnce(&mut sheetcore::cf::CfSheet) -> bool,
    {
        if self.prot_denied(sheetcore::protection::ProtOp::FormatCells, label)
            || self.block_unsynced_guest_edit("条件格式")
        {
            return false;
        }
        let si = self.sheet_idx;
        let before = self.wb.sheet(si).cf.clone();
        let changed = {
            let sh = self.wb.sheet_mut(si);
            let ok = f(&mut sh.cf);
            if ok {
                sh.cf_dirty = true;
                sh.bump_display_style_revision();
            }
            ok
        };
        if !changed {
            return false;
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
            true,
            Vec::new(),
        );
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
        let sh = self.wb.sheet(self.sheet_idx);
        let blocks = sh.cf.blocks.clone();
        let unknown_ext = sh.cf.unknown_ext;
        let dxf_unsupported = sh.cf.dxf_unsupported;
        let sh_id = sh.identity;
        let actions = data_dialogs_ui::show_cf_manager(
            ctx,
            &mut data_dialogs_ui::CfManagerCtx {
                open: &mut self.dialogs.cell_sheet.cf_mgr,
                sheet_id: sh_id,
                blocks: &blocks,
                unknown_ext,
                dxf_unsupported,
            },
        );
        for action in actions {
            match action {
                data_dialogs_ui::CfManagerAction::NewRule => self.open_cf_new_rule_dlg(),
                data_dialogs_ui::CfManagerAction::ClearSelection => self.clear_cf(),
                data_dialogs_ui::CfManagerAction::ClearAll => self.apply_cf_preset("CfClearSheet"),
                data_dialogs_ui::CfManagerAction::EditRule { block_idx, rule_idx } => {
                    self.open_cf_edit_rule_dlg(block_idx, rule_idx);
                }
                data_dialogs_ui::CfManagerAction::ToggleStop {
                    block_idx,
                    rule_idx,
                    stop,
                } => {
                    if self.mutate_cf("切换条件格式命中即停", |cf| {
                        if let Some(rule) = cf
                            .blocks
                            .get_mut(block_idx)
                            .and_then(|b| b.rules.get_mut(rule_idx))
                        {
                            rule.stop = stop;
                            true
                        } else {
                            false
                        }
                    }) {
                        self.status = if stop {
                            "已开启「命中即停」".into()
                        } else {
                            "已关闭「命中即停」".into()
                        };
                    }
                }
                data_dialogs_ui::CfManagerAction::ApplyRange { block_idx, sqref } => {
                    let parsed = sheetcore::cf::parse_sqref(&sqref);
                    if parsed.is_empty() {
                        self.status = "条件格式区域无效，请使用 A1:B10 形式".into();
                    } else if self.mutate_cf("修改条件格式区域", |cf| {
                        if let Some(blk) = cf.blocks.get_mut(block_idx) {
                            blk.ranges = parsed;
                            true
                        } else {
                            false
                        }
                    }) {
                        self.status = format!("已更新规则区域为 {sqref}");
                    }
                }
                data_dialogs_ui::CfManagerAction::DeleteRule { block_idx, rule_idx } => {
                    if self.mutate_cf("删除条件格式规则", |cf| {
                        if let Some(blk) = cf.blocks.get_mut(block_idx) {
                            if rule_idx < blk.rules.len() {
                                blk.rules.remove(rule_idx);
                            }
                            if blk.rules.is_empty() {
                                cf.blocks.remove(block_idx);
                            }
                            Self::renumber_cf_sheet(cf);
                            true
                        } else {
                            false
                        }
                    }) {
                        self.status = "已删除一条条件格式规则".into();
                    }
                }
                data_dialogs_ui::CfManagerAction::MoveBlockUp(bi) => {
                    if bi > 0
                        && self.mutate_cf("上移条件格式规则", |cf| {
                            if bi < cf.blocks.len() {
                                cf.blocks.swap(bi, bi - 1);
                                Self::renumber_cf_sheet(cf);
                                true
                            } else {
                                false
                            }
                        })
                    {
                        self.status = "规则已上移（优先级更高）".into();
                    }
                }
                data_dialogs_ui::CfManagerAction::MoveBlockDown(bi) => {
                    if self.mutate_cf("下移条件格式规则", |cf| {
                        if bi + 1 < cf.blocks.len() {
                            cf.blocks.swap(bi, bi + 1);
                            Self::renumber_cf_sheet(cf);
                            true
                        } else {
                            false
                        }
                    }) {
                        self.status = "规则已下移".into();
                    }
                }
                data_dialogs_ui::CfManagerAction::GotoRect((r1, c1, r2, c2)) => {
                    self.sel = (r1, c1);
                    self.sel_end = (r2, c2);
                    self.ensure_visible();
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
        match data_dialogs_ui::show_data_dialog(
            ctx,
            &mut data_dialogs_ui::DataDialogCtx {
                dlg: &mut dlg,
                wb: &self.wb,
                sheet_idx: self.sheet_idx,
                sel: self.sel,
                sel_rect,
            },
        ) {
            data_dialogs_ui::DataDialogAction::RunSort => self.run_sort(&dlg),
            data_dialogs_ui::DataDialogAction::RunSplit => self.run_split(&dlg),
            data_dialogs_ui::DataDialogAction::KeepOpen => {
                self.dialogs.data.data_dlg = Some(dlg);
            }
            data_dialogs_ui::DataDialogAction::Close => {}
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
        if self.wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
            Some("工作簿结构已受保护，无法增删、改名、移动或隐藏工作表")
        } else if self.net.is_some() {
            Some("协作期间暂不支持增删、改名或移动工作表，请先断开协作")
        } else if self.tasks.open_rx.is_some() {
            Some("正在加载或重算，完成后再调整工作表")
        } else {
            None
        }
    }

    pub(crate) fn pivot_new_sheet_unavailable_reason(&self) -> Option<&'static str> {
        if self.wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
            Some("工作簿结构已受保护，无法新建透视报表工作表")
        } else if self.tasks.open_rx.is_some() {
            Some("正在加载或重算，完成后再新建工作表")
        } else {
            None
        }
    }

    fn can_change_sheets(&mut self) -> bool {
        if let Some(reason) = self.sheet_structure_unavailable_reason() {
            self.status = reason.into();
            return false;
        }
        self.finish_pending_edit()
    }

    fn structural_updates(&self, sheet: usize, op: &sheetcore::structural::Structural) -> StructuralRecalc {
        if !self.doc.calc.deps_built || self.doc.calc.deps_pending || self.tasks.recalc_pending() || self.wb.calc_pending
            || !self.doc.calc.deps.can_reuse_calculated_sheets(&self.wb) {
            return StructuralRecalc::Full;
        }
        if !self.doc.calc.deps.supports_structural(&self.wb) {
            return StructuralRecalc::Background(sheet,op.clone(),true);
        }
        match self.doc.calc.deps.structural_updates(&self.wb,sheet,op,2_000) {
            Some(keys) => StructuralRecalc::Local(keys),
            None if self.wb.calc_manual || self.doc.calc.manual_calc => StructuralRecalc::Full,
            None => StructuralRecalc::Background(sheet,op.clone(),false),
        }
    }

    fn recalc_after_structural(&mut self, updates: StructuralRecalc) {
        if self.tasks.open_rx.is_some() {
            self.doc.calc.open_edited_keys_overflow = true;
        }
        let keys = match updates {
            StructuralRecalc::Local(keys) => keys,
            StructuralRecalc::Full => { self.recalc_all_and_deps_adaptive(); return; }
            StructuralRecalc::Background(sheet, op, complex) => {
                let deps_fresh = self.doc.calc.deps_built && self.flush_pending_dep_updates();
                if deps_fresh && complex && self.wb.sheets.iter().map(|s| s.len()).sum::<usize>() <= 2_000 {
                    if let Some(graph) = self.doc.calc.deps.recalc_structural_sheets(&mut self.wb,sheet,&false.into()) {
                        self.set_deps(graph.into());
                        return;
                    }
                }
                self.request_silent_bg_recalc();
                if deps_fresh {
                    self.tasks.structural_recalc = Some(document_tasks::StructuralCalculation {
                        generation:self.doc_gen, sheet, op, complex, graph:self.doc.calc.deps.clone(),
                    });
                }
                self.doc.calc.deps_built = false;
                return;
            }
        };
        if keys.is_empty() { return; }
        for &key in &keys { self.update_dependency(key); }
        let deps_fresh = self.doc.calc.deps_built && self.flush_pending_dep_updates();
        if self.wb.calc_manual || self.doc.calc.manual_calc {
            self.wb.calc_manual = true;
            if deps_fresh {
                sheetcore::formula::mark_pending(&mut self.wb, &self.doc.calc.deps, &keys);
            } else {
                self.wb.calc_pending = true;
                self.wb.calc_pending_sheets.extend(0..self.wb.sheets.len());
            }
        } else if deps_fresh && self.wb.sheets.iter().map(|s| s.len()).sum::<usize>() <= 2_000 {
            sheetcore::formula::recalc_dirty(&mut self.wb, &self.doc.calc.deps, &keys);
            for &key in &keys {
                let has_spill = self
                    .wb
                    .sheets
                    .get(key.0)
                    .is_some_and(|sh| sh.spill_shapes.contains_key(&sheetcore::model::CellRef::new(key.1, key.2)));
                if has_spill || self.doc.calc.deps.tracks_spill(key) {
                    if std::sync::Arc::strong_count(&self.doc.calc.deps) > 1 {
                        self.doc.calc.pending_dep_updates.push(key);
                    } else {
                        std::sync::Arc::make_mut(&mut self.doc.calc.deps).refresh_spill_watch(&self.wb, key);
                    }
                }
            }
            self.wb.mark_recalc_synced();
        } else {
            self.tasks.dirty_recalc_seeds.extend(keys);
            self.wb.calc_pending = true;
            self.cancel_silent_recalc();
        }
    }

    /// Choosing synchronous or background recalculation only reads per-sheet counts.
    fn recalc_all_and_deps_adaptive(&mut self) {
        if self.tasks.open_rx.is_some() {
            self.doc.calc.open_edited_keys_overflow = true;
        }
        self.tasks.structural_recalc = None;
        self.cancel_silent_recalc();
        self.doc.calc.bg_deps_rx = None;
        self.doc.calc.pending_dep_updates.clear();
        self.tasks.dirty_recalc_seeds.clear();
        self.tasks.needs_full = false;
        if self.wb.sheets.iter().all(|s| !s.has_formulas() && s.arrays.is_empty()
            && s.spilled.is_empty() && s.spill_shapes.is_empty()) {
            self.wb.calc_pending = false;
            self.wb.calc_pending_sheets.clear();
            self.set_deps(Default::default());
            self.doc.calc.deps_built = true;
            return;
        }
        if self.wb.sheets.iter().map(|sh| sh.len()).sum::<usize>() <= 2_000 {
            sheetcore::formula::recalc_all(&mut self.wb);
            self.set_deps(sheetcore::formula::deps::Deps::build_after_recalc(&self.wb).into());
            self.doc.calc.deps_built = true;
        } else if self.wb.calc_manual {
            sheetcore::formula::recalc_all(&mut self.wb); // Manual mode only marks sheets that contain formulas.
            self.doc.calc.deps_built = false;
        } else {
            self.doc.calc.deps_built = false;
            self.request_silent_bg_recalc();
        }
    }

    fn finish_sheet_change(&mut self) {
        // Operations without an inverse can invalidate indices and old formula qualifiers.
        self.interaction.selected_sheets.clear();
        self.undo = sheetcore::undo::UndoStack::new();
        self.refresh_after_sheet_change();
    }

    fn refresh_after_sheet_change(&mut self) {
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.tasks.last_edit = Some(std::time::Instant::now());
        self.clear_internal_clip();
        self.recalc_all_and_deps_adaptive();
        self.caches.cf_stats_gen = u64::MAX;
        self.caches.invalid_gen = u64::MAX;
    }

    fn set_sheet_name(&mut self, idx: usize, name: &str) -> bool {
        if !self.can_change_sheets() {
            return false;
        }
        let trimmed = name.trim();
        if self.wb.sheets.get(idx).is_some_and(|sheet| sheet.name == trimmed) {
            return true;
        }
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let intent = sheetcore::tx::TxIntent::from_sheet_tab(
            sheetcore::tx::SheetTabIntent::Rename {
                index: idx,
                name: name.to_string(),
            },
        );
        match self.execute_local_tx(intent, None, focus) {
            Ok(_) => {
                self.status = format!("已重命名为 {trimmed}");
                true
            }
            Err(sheetcore::tx::TxError::NoOp) => true,
            Err(_) => {
                self.status = "工作表名称无效或已存在".into();
                false
            }
        }
    }

    fn add_sheet(&mut self) {
        if !self.can_change_sheets() {
            return;
        }
        let prev_focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let n = self.wb.sheets.len() + 1;
        let mut name = format!("Sheet{n}");
        let mut k = n;
        while self.wb.sheets.iter().any(|s| s.name.eq_ignore_ascii_case(&name)) {
            k += 1;
            name = format!("Sheet{k}");
        }
        let intent = sheetcore::tx::TxIntent::from_sheet_tab(
            sheetcore::tx::SheetTabIntent::Append {
                sheet: sheetcore::model::Sheet::new(&name),
            },
        );
        if self.execute_local_tx(intent, None, prev_focus).is_err() {
            self.status = "无法创建工作表：名称无效或已存在".into();
            return;
        }
        self.status = format!("已新建 {name}");
    }

    fn delete_sheet(&mut self, idx: usize) {
        if idx >= self.wb.sheets.len() || !self.can_change_sheets() {
            return;
        }
        if self.wb.sheets.len() <= 1 {
            self.status = "至少保留一张工作表".into();
            return;
        }
        let name = self.wb.sheets[idx].name.clone();
        let prev_focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let intent = sheetcore::tx::TxIntent::from_sheet_tab(
            sheetcore::tx::SheetTabIntent::Delete { index: idx },
        );
        if self.execute_local_tx(intent, None, prev_focus).is_err() {
            return;
        }
        self.status = format!("已删除 {name}（可 Ctrl+Z 撤销）");
    }

    fn move_sheet(&mut self, idx: usize, delta: i32) {
        let to = idx as i32 + delta;
        if to < 0 || to as usize >= self.wb.sheets.len() {
            return;
        }
        if self.swap_sheet_positions(idx, to as usize) {
            self.sheet_idx = to as usize;
        }
    }

    fn swap_sheet_positions(&mut self, from: usize, to: usize) -> bool {
        if from == to || from >= self.wb.sheets.len() || to >= self.wb.sheets.len()
            || !self.can_change_sheets()
        {
            return false;
        }
        let prev_focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let intent = sheetcore::tx::TxIntent::from_sheet_tab(
            sheetcore::tx::SheetTabIntent::Move { from, to },
        );
        self.execute_local_tx(intent, None, prev_focus).is_ok()
    }

    /// 撤销 / 重做
    /// QA-04.1：文件级快捷键。实测发现 Ctrl+S / Ctrl+Z / Ctrl+Y 此前完全没绑键，
    /// 只有功能区和快速访问按钮能点到（`grep "Key::Z"` 只命中自动化按键解析）。
    /// 返回 true 表示这一帧的按键已被消费。
    fn handle_file_shortcuts(&mut self, ctx: &egui::Context) -> bool {
        if self.editing.is_some() {
            return false; // 编辑态交给 TextEdit 自己处理文本级撤销
        }
        let (save, undo, redo_y, shift) = ctx.input(|i| {
            (
                i.modifiers.command && i.key_pressed(Key::S),
                i.modifiers.command && i.key_pressed(Key::Z),
                i.modifiers.command && i.key_pressed(Key::Y),
                i.modifiers.shift,
            )
        });
        if save {
            self.save(shift);
            return true;
        }
        if undo {
            self.do_undo(shift);
            return true;
        }
        if redo_y {
            if self.undo.can_redo() {
                self.do_undo(true);
            } else {
                self.repeat_last_action(ctx);
            }
            return true;
        }
        false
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
            RepeatAction::InsertRows => {
                let (r1, _, r2, _) = self.sel_rect();
                self.structural(sheetcore::structural::Structural::InsertRows {
                    at: r1,
                    n: r2 - r1 + 1,
                });
                self.set_repeat_action(RepeatAction::InsertRows);
            }
            RepeatAction::DeleteRows => {
                let (r1, _, r2, _) = self.sel_rect();
                self.delete_rows_range(r1, r2);
                self.set_repeat_action(RepeatAction::DeleteRows);
            }
            RepeatAction::InsertCols => {
                let (_, c1, _, c2) = self.sel_rect();
                self.structural(sheetcore::structural::Structural::InsertCols {
                    at: c1,
                    n: c2 - c1 + 1,
                });
                self.set_repeat_action(RepeatAction::InsertCols);
            }
            RepeatAction::DeleteCols => {
                let (_, c1, _, c2) = self.sel_rect();
                self.structural(sheetcore::structural::Structural::DeleteCols {
                    at: c1,
                    n: c2 - c1 + 1,
                });
                self.set_repeat_action(RepeatAction::DeleteCols);
            }
            RepeatAction::MergeToggle => self.merge_toggle(),
            RepeatAction::MergeAcross => self.merge_across(),
            RepeatAction::MergeContents => self.merge_contents(),
            RepeatAction::UnmergeFill => self.unmerge_and_fill(),
            RepeatAction::NumberFormat(fmt) => {
                let fmt2 = fmt.clone();
                self.apply_style(move |s| s.format = fmt2.clone());
                self.set_repeat_action(RepeatAction::NumberFormat(fmt));
            }
            RepeatAction::ToggleBold => self.ribbon_action("Bold", ctx),
            RepeatAction::ToggleItalic => self.ribbon_action("Italic", ctx),
            RepeatAction::ToggleUnderline => self.ribbon_action("Underline", ctx),
            RepeatAction::ToggleStrike => self.ribbon_action("StrikeThrough", ctx),
            RepeatAction::ToggleWrap => self.ribbon_action("WrapText", ctx),
            RepeatAction::FillColor(col) => {
                self.apply_style(move |s| s.fill = col);
                self.set_repeat_action(RepeatAction::FillColor(col));
            }
            RepeatAction::FontColor(col) => {
                self.apply_style(move |s| s.color = col);
                self.set_repeat_action(RepeatAction::FontColor(col));
            }
            RepeatAction::RibbonCmd(cmd) => self.ribbon_action(&cmd, ctx),
            RepeatAction::CommitText(txt) => {
                self.begin_edit(Some(txt));
                self.commit_edit(None);
            }
        }
    }

    fn do_undo(&mut self, redo: bool) {
        if self.tasks.open_rx.is_some() {
            self.doc.calc.open_edited_keys_overflow = true;
        }
        self.apply_undo(redo);
    }

    /// 连续撤销或重做指定步数（供 QAT 历史下拉菜单一键回退多步）
    fn apply_undo_steps(&mut self, redo: bool, count: usize) -> usize {
        let mut done = 0usize;
        for _ in 0..count {
            if !self.apply_undo(redo) {
                break;
            }
            done += 1;
        }
        if done > 1 {
            self.status = if redo {
                format!("已重做 {done} 步操作")
            } else {
                format!("已撤销 {done} 步操作")
            };
        }
        done
    }

    /// True when the complete entry was applied without a conflict.
    fn apply_undo(&mut self, redo: bool) -> bool {
        if self.editing.is_some() || self.waiting_for_shared_snapshot() {
            return false;
        }
        if self.undo.next_changes_table_filter(redo) && self.table_filter_sync_unavailable() {
            return false;
        }
        if redo && (self.net.is_some() || self.doc.collab.room_lost) {
            if let Some(submitted) = self.replay_local_image_in_room() { return submitted; }
        }
        let next_label = if redo { self.undo.redo_label() } else { self.undo.undo_label() };
        if (self.net.is_some() || self.doc.collab.room_lost) && next_label == Some(protected_axis::UNDO_LABEL) {
            self.status = "协作期间无法同步撤销或重做受保护行生成的交点格式，请先退出共享".into();
            return false;
        }
        if let Some(net) = &self.net
            && let Some(reason) = self.undo.next_thread_sync_error(redo, net.supports_thread_changes()) {
            self.status = reason.into();
            return false;
        }
        if self.net.as_ref().is_some_and(net::Net::pending_structure) {
            self.status = "正在等待宿主确认上一项插删操作".into();
            return false;
        }
        if let Some((id, patch)) = self.undo.next_room_tx_patch(redo) {
            return match patch.as_ref() {
                sheetcore::tx::TxPatch::CellShift(cs) => {
                    self.request_room_shift_replay(id, std::sync::Arc::new(cs.clone()), redo)
                }
                other => self.request_room_tx_replay(
                    id,
                    std::sync::Arc::new(sheetcore::tx::RoomTxPatch::from(other.clone())),
                    redo,
                ),
            };
        }
        let changes_dv = self.undo.next_changes_pasted_validation(redo);
        if changes_dv && (self.net.is_some() || self.doc.collab.room_lost) {
            self.status = "协作房间暂不支持同步数据验证，请在本地副本中撤销或重做".into();
            return false;
        }
        let changes_cf = self.undo.next_changes_conditional_formats(redo);
        if changes_cf && (self.net.is_some() || self.doc.collab.room_lost) {
            self.status = "此条条件格式历史来自本地编辑，尚无宿主事务记录，请在本地副本中撤销或重做".into();
            return false;
        }
        let moves_references = self.undo.next_moves_references(redo);
        if moves_references && self.net.is_some() {
            self.status = "此条名称或图表引用历史来自本地剪切，尚无宿主事务记录，请在本地副本中撤销或重做".into();
            return false;
        }
        let structural = if redo { self.undo.redo_is_structure() } else { self.undo.undo_is_structure() };
        let cell_shift = self.undo.next_is_cell_shift(redo);
        let is_pivot = self.undo.next_is_pivot(redo);
        if self.net.is_some() && structural && !is_pivot {
            self.status = "协作期间不能撤销或重做整表结构，请先断开协作".into();
            return false;
        }
        let was_shared_only = self.only_shared_or_pending_pivot_edits();
        let pivot_undo_snapshot = (is_pivot && (self.net.is_some() || self.doc.collab.room_lost))
            .then(|| {
                let (lbl, edit) = self.undo.peek_pivot_undo(redo)?;
                let base_sheets: Vec<String> =
                    self.wb.sheets.iter().map(|s| s.name.clone()).collect();
                Some((lbl.to_string(), edit.clone(), base_sheets))
            })
            .flatten();
        // Multi-peer / offline safety: `PivotUndoEdit::apply` replaces whole `wb.pivots`
        // and `wb.pivots_removed_parts` lists and removes/inserts sheets by index.
        // Pre-validate that current workbook pivot state & sheet layout still match the
        // undo/redo precondition before mutating `self.wb` or popping undo history.
        if let Some((_, ref edit, _)) = pivot_undo_snapshot {
            let expected_models = if redo {
                &edit.pivots_before
            } else {
                &edit.pivots_after
            };
            let expected_removed = if redo {
                &edit.removed_before
            } else {
                &edit.removed_after
            };
            let expected_digest = sheetcore::pivot_sync::pivots_digest_parts(
                expected_models,
                expected_removed,
                &self.wb.pivot_calc_fields,
                &self.wb.pivot_shifts,
                &self.wb,
                &edit.inserted_sheets,
            );
            let digest_ok = expected_digest == sheetcore::pivot_sync::pivots_digest(&self.wb);
            let sheets_ok = if !edit.inserted_sheets.is_empty() {
                let structure_locked = self
                    .wb
                    .protection
                    .as_ref()
                    .is_some_and(|p| p.lock_structure);
                if structure_locked {
                    false
                } else if !redo {
                    edit.inserted_sheets.len() < self.wb.sheets.len()
                        && edit.inserted_sheets.iter().all(|(idx, sh)| {
                            self.wb
                                .sheets
                                .get(*idx)
                                .is_some_and(|cur| {
                                    use sheetcore::pivot_sync::pivot_sheet_removal_digest;
                                    cur.identity == sh.identity
                                        && pivot_sheet_removal_digest(&self.wb, *idx, sh)
                                            .is_some_and(|expected| {
                                                pivot_sheet_removal_digest(&self.wb, *idx, cur)
                                                    == Some(expected)
                                            })
                                })
                        })
                } else {
                    let mut sim: Vec<String> = self
                        .wb
                        .sheets
                        .iter()
                        .map(|s| s.name.to_ascii_lowercase())
                        .collect();
                    let mut ok = true;
                    for (idx, sh) in &edit.inserted_sheets {
                        let lower = sh.name.to_ascii_lowercase();
                        if *idx > sim.len() || sim.contains(&lower) {
                            ok = false;
                            break;
                        }
                        sim.insert(*idx, lower);
                    }
                    ok
                }
            } else {
                edit.target_sheet < self.wb.sheets.len()
                    && edit.deltas.iter().all(|d| d.sheet < self.wb.sheets.len())
            };
            let prot_ok = if edit.inserted_sheets.is_empty() {
                let mut touched_sheets = std::collections::BTreeSet::new();
                touched_sheets.insert(edit.target_sheet);
                for d in &edit.deltas {
                    touched_sheets.insert(d.sheet);
                }
                touched_sheets.into_iter().all(|si| {
                    self.wb.sheets.get(si).is_none_or(|sh| {
                        sh.protection
                            .as_ref()
                            .is_none_or(|p| p.can(sheetcore::protection::ProtOp::PivotTables))
                    })
                })
            } else {
                true
            };
            if !digest_ok || !sheets_ok || !prot_ok {
                self.status = format!(
                    "无法{}透视表操作：工作表或透视表已由其他成员更新，已保留当前内容和历史记录",
                    if redo { "重做" } else { "撤销" }
                );
                return false;
            }
        }
        // 协作时：只回退仍然是我改成的样子的格子
        let site = self.net.as_ref().map(|n| n.site);
        let owner = self.doc.collab.peer.as_ref();
        let permutation = site.and_then(|_| self.undo.next_sort_permutation(redo));
        let my_site = site.unwrap_or(0);
        let locks = &self.doc.collab.locks;
        let net_ref = self.net.as_ref();
        let guard = |sheet: usize, row: u32, col: u32, _cur: &sheetcore::model::Cell| {
            if locks.is_locked_by_other(sheet, row, col, my_site) {
                return false;
            }
            if let Some(n) = net_ref {
                if n.host_lock_conflict_cells(sheet, &[(row, col)]).is_some() {
                    return false;
                }
            }
            site.is_none() || owner.and_then(|p| p.cells.get(&(sheet,row,col))).is_some_and(|op| op.site == my_site)
        };
        let undo_entry_id = if redo {
            self.undo.top_redo_id()
        } else {
            self.undo.top_undo_id()
        };
        let prev_sheet_id = self.wb.sheets.get(self.sheet_idx).map(|s| s.identity);
        let applied = if redo {
            self.undo.redo_workbook(&mut self.wb, guard)
        } else {
            self.undo.undo_workbook(&mut self.wb, guard)
        };
        let Some(applied) = applied else {
            self.status = if changes_dv {
                "粘贴涉及的单元格或数据验证已变更，已保留历史记录".into()
            } else if changes_cf {
                "粘贴涉及的单元格或条件格式已变更，已保留历史记录".into()
            } else if moves_references {
                "剪切涉及的单元格、名称或图表引用已变更，已保留历史记录".into()
            } else if structural {
                format!("无法{}结构操作：工作表或相关引用已变更，已保留当前内容和历史记录",
                    if redo { "重做" } else { "撤销" })
            } else if redo { "没有可重做的操作".into() } else { "没有可撤销的操作".into() };
            return false;
        };
        if applied.merge_conflict {
            self.status = format!(
                "{}：合并结构与当前表冲突或区域内有他人改动，已整体放弃（结构、内容和广播均未改动）",
                if redo { "重做" } else { "撤销" }
            );
            return false;
        }
        if applied.skipped > 0 && applied.touched_count() == 0 && applied.refresh_sizes.is_none() {
            self.status = if cell_shift {
                format!("关联单元格已更改或被锁定，无法整体{}，已保留历史记录", if redo { "重做" } else { "撤销" })
            } else {
                format!("{}：{} 格已被其他用户修改，已跳过", applied.label, applied.skipped)
            };
            return false;
        }
        if let Some(eid) = undo_entry_id {
            if redo {
                self.audit_on_redo(eid);
            } else {
                self.audit_on_undo(eid);
            }
        }
        // 刷新类动作撤销/重做时把外源源尺寸一起还原
        if let Some(sizes) = &applied.refresh_sizes {
            for (name, rows, cols) in sizes {
                if let Some(src) = self.wb.sources.iter_mut().find(|s| &s.name == name) {
                    src.rows = *rows;
                    src.cols = *cols;
                }
            }
        };
        let meta_sync = self.undo.take_meta_sync();
        let meta_recalc = self.undo.take_needs_recalc();
        // 回到出事的格（先恢复工作表索引与选区，再由共享后处理统一刷新透视侧栏与缓存）
        let (sheet, row, col) = applied.focus;
        let target = sheet.min(self.wb.sheets.len().saturating_sub(1));
        let cur_sheet_id = self.wb.sheets.get(target).map(|s| s.identity);
        let idx_still_prev = prev_sheet_id.is_some()
            && self.wb.sheets.get(self.sheet_idx).map(|s| s.identity) == prev_sheet_id;
        if idx_still_prev {
            if target != self.sheet_idx {
                self.switch_sheet_view(target);
            }
        } else if prev_sheet_id.is_some() && cur_sheet_id == prev_sheet_id {
            // 原活动表因撤销/重做移动了索引但仍是同一张表：保留其活动视图，仅同步索引。
            self.sheet_idx = target;
        } else {
            // 当前 `self.sheet_idx` 上已换成了其他表或越界：若原活动表仍在工作簿中，
            // 必须按其自身 `prev_sheet_id` 保存视图，不能借 `switch_sheet_view` 误写到新占位的表上。
            if let Some(prev_id) = prev_sheet_id {
                if self.wb.sheets.iter().any(|s| s.identity == prev_id) {
                    self.remember_sheet_view_for(prev_id);
                }
            }
            self.drop_merge_confirmation();
            self.load_sheet_view(target);
        }
        // 目标表自己的多选区不能带进这次撤销的落点；否则后续清除/格式会误伤远端区域。
        self.doc.view.extra_sel.clear();
        self.sel = (row, col);
        self.sel_end = (row, col);
        self.interaction.nav_rect = None;

        if applied.touched_count() > 0 && self.wb.sheets.get(sheet).is_some_and(|sh| {
            !sh.tables.is_empty() && sh.filters().any(|f| f.has_any_active())
        }) {
            self.recalc_filter_hidden_on(sheet);
        }
        // 重算受影响格子（纯行高/列宽调整无公式与数值变化，无需重算整簿）并走统一后处理
        let pure_size_undo = applied.structural
            && applied.touched_count() == 0
            && !meta_recalc
            && (applied.label == "自动调整列宽" || applied.label == "自动调整行高");
        let (recalc_scope, invalidate_deps) = if pure_size_undo {
            (sheetcore::tx::RecalcScope::None, false)
        } else if applied.structural || meta_recalc || applied.touched_count() > 2_000 {
            (sheetcore::tx::RecalcScope::Full, true)
        } else {
            let mut keys = applied.touched.clone();
            keys.sort_unstable();
            keys.dedup();
            (sheetcore::tx::RecalcScope::Cells(keys), false)
        };
        self.finish_post_mutation_effects(&recalc_scope, invalidate_deps, true, true, None);

        // 协作广播
        if let Some((pivot_label, pivot_edit, base_sheets)) = pivot_undo_snapshot {
            let patch = sheetcore::pivot_sync::PivotSyncPatch::from_undo_edit(
                &pivot_label,
                &pivot_edit,
                &self.wb,
                redo,
            );
            self.broadcast_pivot_sync(patch, base_sheets, was_shared_only);
        } else {
            if applied.skipped == 0 && let Some(order) = permutation {
                let sheet = applied.focus.0;
                let styles: std::collections::HashSet<_> = applied.style_changes.iter().copied().collect();
                let mut keys = applied.touched.clone();
                if order.1 { keys.sort_unstable_by_key(|&(_,r,c)| (c,r)); } else { keys.sort_unstable(); }
                if let Some(ts) = self.broadcast_line_permutation(sheet,order,keys.iter().map(|k| (k.1,k.2,styles.contains(k)))) {
                    self.undo.track_sort(ts,Some(redo));
                }
            } else {
                self.broadcast_cells(&applied.touched);
                let changed_styles = if applied.structural { &applied.touched } else { &applied.style_changes };
                self.broadcast_cell_styles(changed_styles);
            }
            if let Some(net) = &self.net {
                // 合并结构与工作表元数据撤销也要同步；避免对端留下旧轮廓或旧列宽/批注/筛选。
                for (sheet, rect, on) in applied.merge_changes.iter() {
                    net.broadcast_merge(*sheet, *rect, *on);
                }
            }
            for (sheet, kind) in meta_sync {
                let table = match &kind {
                    sheetcore::sync::SheetMetaKind::TableFilter { name, range, .. } => Some((name.clone(), *range)),
                    _ => None,
                };
                if self.net.as_ref().is_some_and(|n| n.broadcast_sheet_meta(sheet, kind))
                    && let Some((name, range)) = table
                {
                    self.mark_table_filter_synced(sheet, &name, range);
                    if was_shared_only && self.is_delegated_collab_client() {
                        self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
                    }
                }
            }
        }
        self.ensure_visible();
        self.status = if redo {
            format!("重做：{}", applied.label)
        } else {
            format!("撤销：{}", applied.label)
        };
        if applied.skipped > 0 {
            self.status.push_str(&format!("（{} 格已被其他用户修改，已跳过）", applied.skipped));
        }
        applied.skipped == 0
    }

    /// 复制工作表：插到原表后面，名字自动去重
    fn duplicate_sheet(&mut self, i: usize) {
        if i >= self.wb.sheets.len() || !self.can_change_sheets() {
            return;
        }
        let mut copy = self.wb.sheets[i].clone();
        let base = copy.name.clone();
        let copy_name = |n| {
            let suffix = format!(" ({n})");
            let prefix: String = base.chars().take(31usize.saturating_sub(suffix.chars().count())).collect();
            format!("{prefix}{suffix}")
        };
        let mut n = 2;
        let mut name = copy_name(n);
        while self.wb.sheets.iter().any(|s| s.name.eq_ignore_ascii_case(&name)) {
            n += 1;
            name = copy_name(n);
        }
        copy.name = name;
        Self::prepare_cloned_sheet_objects(&self.wb, &mut copy, &base);
        // Keep spill ownership so the next recalc clears and rebuilds its tail.
        if sheetcore::sheet_ops::insert_sheet(&mut self.wb, i + 1, copy) {
            self.switch_sheet_view(i + 1);
            self.finish_sheet_change();
        }
    }

    /// 已用区域的右下角
    fn used_end(&self) -> (u32, u32) {
        self.wb.sheet(self.sheet_idx).used_bounds()
            .map_or((0, 0), |(_, _, last_row, last_col)| (last_row, last_col))
    }

    /// Ctrl+方向：沿方向跳过空白，停在连续数据块的边缘（Excel 语义，跳过隐藏行列且无 4096 行截断）
    fn jump_edge(&self, dr: i64, dc: i64) -> (u32, u32) {
        self.jump_edge_from(self.sel, dr, dc)
    }

    /// 从任意起点 `(r, c)` 执行 Ctrl+方向跳边（支持 Ctrl+Shift+方向从 `sel_end` 扩选）。
    fn jump_edge_from(&self, from: (u32, u32), dr: i64, dc: i64) -> (u32, u32) {
        let sheet = self.wb.sheet(self.sheet_idx);
        let (cols, rows) = self.view_axes();
        let (mut r, mut c) = from;
        let occupied = |rr: u32, cc: u32| -> bool {
            sheet.get(rr, cc).is_some_and(|x| !x.is_blank())
        };

        if dr != 0 {
            let down = dr > 0;
            let next1 = if down {
                (r < 1_048_575)
                    .then(|| rows.next_visible(r + 1).filter(|&i| i <= 1_048_575))
                    .flatten()
            } else {
                Self::axis_prev_visible(&rows, r)
            };
            if let Some(n1) = next1 {
                if occupied(r, c) && occupied(n1, c) {
                    if down {
                        let mut cells = sheet
                            .iter_rect((n1, c, 1_048_575, c))
                            .filter(|(_, cell)| !cell.is_blank())
                            .peekable();
                        let mut last = n1;
                        for vr in rows.visible_indices(n1..1_048_576) {
                            while cells.peek().is_some_and(|(k, _)| k.row < vr) {
                                cells.next();
                            }
                            if cells.peek().is_some_and(|(k, _)| k.row == vr) {
                                last = vr;
                                cells.next();
                            } else {
                                break;
                            }
                        }
                        r = last;
                    } else {
                        let mut cur = n1;
                        while let Some(prev) = Self::axis_prev_visible(&rows, cur) {
                            if occupied(prev, c) {
                                cur = prev;
                            } else {
                                break;
                            }
                        }
                        r = cur;
                    }
                } else if down {
                    r = sheet
                        .iter_rect((n1, c, 1_048_575, c))
                        .find(|(k, cell)| !cell.is_blank() && rows.size(k.row) > 0.0)
                        .map(|(k, _)| k.row)
                        .unwrap_or_else(|| Self::axis_prev_visible(&rows, 1_048_576).unwrap_or(r));
                } else {
                    let mut found = None;
                    let mut hi = n1;
                    let mut span = 256u32;
                    loop {
                        let lo = hi.saturating_sub(span - 1);
                        for (k, cell) in sheet.iter_rect((lo, c, hi, c)) {
                            if !cell.is_blank() && rows.size(k.row) > 0.0 {
                                found = Some(k.row);
                            }
                        }
                        if found.is_some() || lo == 0 {
                            break;
                        }
                        hi = lo - 1;
                        span = span.saturating_mul(8);
                    }
                    r = found.unwrap_or_else(|| {
                        rows.next_visible(0).filter(|&i| i <= 1_048_575).unwrap_or(r)
                    });
                }
            } else {
                r = Self::axis_step_visible(&rows, r, 1_048_575, down);
            }
        }

        if dc != 0 {
            let right = dc > 0;
            let next1 = if right {
                (c < 16_383)
                    .then(|| cols.next_visible(c + 1).filter(|&i| i <= 16_383))
                    .flatten()
            } else {
                Self::axis_prev_visible(&cols, c)
            };
            if let Some(n1) = next1 {
                if occupied(r, c) && occupied(r, n1) {
                    if right {
                        let mut cells = sheet
                            .iter_rect((r, n1, r, 16_383))
                            .filter(|(_, cell)| !cell.is_blank())
                            .peekable();
                        let mut last = n1;
                        for vc in cols.visible_indices(n1..16_384) {
                            while cells.peek().is_some_and(|(k, _)| k.col < vc) {
                                cells.next();
                            }
                            if cells.peek().is_some_and(|(k, _)| k.col == vc) {
                                last = vc;
                                cells.next();
                            } else {
                                break;
                            }
                        }
                        c = last;
                    } else {
                        let mut cur = n1;
                        while let Some(prev) = Self::axis_prev_visible(&cols, cur) {
                            if occupied(r, prev) {
                                cur = prev;
                            } else {
                                break;
                            }
                        }
                        c = cur;
                    }
                } else if right {
                    c = sheet
                        .iter_rect((r, n1, r, 16_383))
                        .find(|(k, cell)| !cell.is_blank() && cols.size(k.col) > 0.0)
                        .map(|(k, _)| k.col)
                        .unwrap_or_else(|| Self::axis_prev_visible(&cols, 16_384).unwrap_or(c));
                } else {
                    let mut found = None;
                    for (k, cell) in sheet.iter_rect((r, 0, r, n1)) {
                        if !cell.is_blank() && cols.size(k.col) > 0.0 {
                            found = Some(k.col);
                        }
                    }
                    c = found.unwrap_or_else(|| {
                        cols.next_visible(0).filter(|&i| i <= 16_383).unwrap_or(c)
                    });
                }
            } else {
                c = Self::axis_step_visible(&cols, c, 16_383, right);
            }
        }

        (r, c)
    }

    /// 打开单元格格式对话框，先读选区左上角的样式
    fn open_format_dialog(&mut self) {
        cell_edit_ops::open_format_dialog(self);
    }

    /// 打开单元格格式对话框并直接切到指定的数字分类（如 `2`=货币、`3`=会计专用）。
    pub(crate) fn open_format_dialog_on_cat(&mut self, cat: u8) {
        cell_edit_ops::open_format_dialog_on_cat(self, cat);
    }

    /// 格式对话框的“当前值”预览：用活动格真实值和草稿格式渲染。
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
        if let Some(rest) = s.strip_prefix('=') {
            let r = rest.trim();
            if r.starts_with('{') {
                return r.ends_with('}');
            }
            if r.contains('(') {
                return r.ends_with(')');
            }
            if r.parse::<f64>().is_ok() {
                return true;
            }
        }
        let (sheet_part, range_part) = match s.rsplit_once('!') {
            Some((sheet, range)) => (Some(sheet), range),
            None => (None, s),
        };
        if let Some(sheet) = sheet_part {
            let nm = sheet.trim_matches(|c| c == '\'');
            if !self
                .wb
                .sheets
                .iter()
                .any(|sh| sh.name.eq_ignore_ascii_case(nm))
            {
                return false;
            }
        }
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
            (1..=1_048_576).contains(&r1).then_some(r1 - 1)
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
        if self.doc.analysis.goto_history.last() == Some(&(si, r, c)) {
            return;
        }
        self.doc.analysis.goto_history.push((si, r, c));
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
        let prev = (self.sheet_idx, self.sel.0, self.sel.1);
        if let Some(idx) = sheet_opt {
            if idx != self.sheet_idx && !self.switch_sheet_view(idx) {
                return Err("目标工作表已隐藏或不可访问".into());
            }
        }
        self.commit_edit(None);
        for &(a, b) in ranges {
            if self.rect_sel_blocked(a, b) {
                self.block_selection();
                return Err(self.status.clone());
            }
        }
        if prev != (self.sheet_idx, first_a.0, first_a.1) {
            self.push_goto_history(prev.0, prev.1, prev.2);
        }
        self.sel = first_a;
        self.sel_end = first_b;
        self.doc.view.extra_sel = ranges
            .iter()
            .skip(1)
            .map(|&(a, b)| (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1)))
            .collect();
        self.ensure_visible();
        Ok(())
    }

    /// 定位对话框专属跳转：支持单格/区域/多区域（逗号分隔）/R1C1/跨表/已定义名称/表格名；
    /// 不会把拼写错误静默当成“新建定义名称”。
    pub(crate) fn goto_ref_from_dialog(&mut self, raw: &str) -> Result<(), String> {
        let text = raw.trim().to_string();
        if text.is_empty() {
            return Err("请输入引用位置、名称或表名".into());
        }
        self.interaction.nav_rect = None;
        if !self.finish_pending_edit() {
            return Err("当前单元格编辑尚未完成".into());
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
        // 已定义名称（本表局部优先，其次工作簿全局）
        let mut local = None;
        let mut global = None;
        for (n, sh, body) in self.wb.names.iter() {
            if !n.eq_ignore_ascii_case(&text) {
                continue;
            }
            match *sh {
                Some(si) if si == self.sheet_idx => {
                    local = Some((*sh, body.clone()));
                    break;
                }
                Some(_) => {}
                None => global = Some((*sh, body.clone())),
            }
        }
        if let Some((_sh, body)) = local.or(global) {
            if let Some((sheet_opt, ranges)) = self.parse_goto_targets(&body) {
                self.apply_goto_ranges(sheet_opt, &ranges)?;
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
        let cache_key: NameBoxMatchKey = (
            self.doc_uid,
            self.workspace.wb_epoch,
            self.doc_gen,
            self.sheet_idx,
            cur,
            self.wb.names.len(),
        );
        if let Some((k, cached)) = self.caches.name_box_match_cache.borrow().as_ref() {
            if *k == cache_key {
                return cached.clone();
            }
        }
        let mut global_hit: Option<String> = None;
        let mut local_hit: Option<String> = None;
        for (n, sh, body) in &self.wb.names {
            let scope_ok = match *sh {
                Some(si) => si == self.sheet_idx,
                None => true,
            };
            if !scope_ok {
                continue;
            }
            let Some((target_sh, a, b)) = self.parse_goto_target(body) else {
                continue;
            };
            let resolved_sh = target_sh.or(*sh).unwrap_or(self.sheet_idx);
            if resolved_sh != self.sheet_idx {
                continue;
            }
            let rect = (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1));
            if rect == cur {
                if sh.is_some() {
                    local_hit = Some(n.clone());
                    break;
                }
                if global_hit.is_none() {
                    global_hit = Some(n.clone());
                }
            }
        }
        let hit = local_hit.or(global_hit);
        *self.caches.name_box_match_cache.borrow_mut() = Some((cache_key, hit.clone()));
        hit
    }

    /// 名称框：支持 `$A$1`、`$A$1:$B$2`、`Sheet2!A1`、`A:C`、`1:5`、已有定义名称，
    /// 以及输入合法新标识符时直接为当前选区新建工作簿定义名称（支持撤销）。
    fn goto_name(&mut self) {
        let text = self.editor.name_buf.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.interaction.nav_rect = None;
        if !self.finish_pending_edit() {
            return;
        }
        if let Some((sheet_opt, ranges)) = self.parse_goto_targets(&text) {
            let _ = self.apply_goto_ranges(sheet_opt, &ranges);
            return;
        }
        // 同名时当前表的局部名称优先，其次工作簿名称
        let mut local = None;
        let mut global = None;
        for (n, sh, body) in self.wb.names.iter() {
            if !n.eq_ignore_ascii_case(&text) {
                continue;
            }
            match *sh {
                Some(si) if si == self.sheet_idx => {
                    local = Some((*sh, body.clone()));
                    break;
                }
                Some(_) => {}
                None => global = Some((*sh, body.clone())),
            }
        }
        let hit = local.or(global);
        if let Some((_sh, body)) = hit {
            if let Some((sheet_opt, ranges)) = self.parse_goto_targets(&body) {
                let _ = self.apply_goto_ranges(sheet_opt, &ranges);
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
        // 非法引用但属于合法新定义名称标识符：按 Excel 习惯直接为当前选区新建工作簿名称（可撤销）
        if Self::valid_defined_name(&text) {
            let (r1, c1, r2, c2) = self.sel_rect();
            let sref = sheet_ref_name(&self.wb.sheet(self.sheet_idx).name);
            let abs_cell = |rr: u32, cc: u32| format!("${}${}", col_label(cc), rr + 1);
            let refers = if (r1, c1) == (r2, c2) {
                format!("{sref}!{}", abs_cell(r1, c1))
            } else {
                format!("{sref}!{}:{}", abs_cell(r1, c1), abs_cell(r2, c2))
            };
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
                        .unwrap_or_else(|| doc.title.clone()),
                );
            }
        }
        None
    }

    pub(crate) fn note_current_picked_book(&mut self) {
        if !self.is_on_edit_origin_doc() {
            let book = self.current_doc_book_name();
            self.editor.edit_picked_books.insert(book.to_lowercase(), self.doc_uid);
        }
    }

    pub(crate) fn current_ref_prefix(&self) -> (Option<String>, bool) {
        if !self.is_on_edit_origin_doc() {
            let book = self.current_doc_book_name();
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

    /// UI-11.6：公式编辑中切工作表只换视图、不提交（Excel 里点另一张表页是接着取引用）。
    fn switch_sheet_for_ref(&mut self, idx: usize) -> bool {
        if self.wb.sheets.get(idx).is_none_or(|sh| sh.hidden) { return false; }
        if idx == self.sheet_idx {
            return true;
        }
        let formula_edit = self
            .editing
            .as_ref()
            .is_some_and(|ed| ed.buf.starts_with('='));
        if !formula_edit {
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
                ed.spot = EditSpot::FormulaBar;
            }
            ed.focus_requested = true;
            ed.caret_override = Some(ed.caret);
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
            ed.autocomplete_full = None;
            ed.autocomplete_suffix = None;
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

    /// 公式点选引用（支持 `ctrl = true` 时自动补 `,` 追加非连续引用段，如 `=SUM(A1:A3,C1:C3`）。
    fn insert_pick_reference_with_ctrl(&mut self, r: u32, c: u32, ctrl: bool) -> String {
        let label = self
            .is_on_edit_origin_doc()
            .then(|| self.build_getpivotdata_formula_at(r, c))
            .flatten()
            .unwrap_or_else(|| self.qualify_pick_cell(r, c));
        let mut span = None;
        if let Some(ed) = self.editing.as_mut() {
            let char_len = ed.buf.chars().count();
            let active_sel = (!ctrl)
                .then_some(ed.text_selection)
                .flatten()
                .filter(|&(s, e)| s < e && e <= char_len && (ed.caret == s || ed.caret == e));
            let (buf, caret) = if let Some(sel_span) = active_sel {
                replace_char_span(&ed.buf, sel_span, &label)
            } else if ctrl {
                insert_reference_ctrl(&ed.buf, ed.caret, &label)
            } else {
                insert_reference(&ed.buf, ed.caret, &label)
            };
            ed.buf = buf;
            ed.caret = caret;
            ed.text_selection = None;
            ed.caret_override = Some(caret);
            ed.focus_requested = true;
            span = Some((caret.saturating_sub(label.chars().count()), caret));
        }
        self.editor.pick_anchor = Some((r, c));
        self.editor.pick_header_axis = None;
        self.editor.pick_span = span;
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
            if let Some((start, end)) = self.editor.pick_span {
                let chars: Vec<char> = ed.buf.chars().collect();
                let s = start.min(chars.len());
                let e = end.min(chars.len());
                let mut out: String = chars[..s].iter().collect();
                out.push_str(&ref_txt);
                let new_caret = s + ref_txt.chars().count();
                out.extend(chars[e..].iter());
                ed.buf = out;
                ed.caret = new_caret;
                ed.caret_override = Some(new_caret);
                ed.mode = EditMode::Point;
                self.editor.pick_span = Some((s, new_caret));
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
        let sh = self.wb.sheet(self.sheet_idx);
        let non_empty = |rr: u32, cc: u32| sh.get(rr, cc).is_some_and(|x| !x.is_blank());
        let mut r1 = r;
        let mut r2 = r;
        let mut c1 = c;
        let mut c2 = c;
        for _ in 0..256 {
            let mut grew = false;
            if r1 > 0 && (c1..=c2).any(|cc| non_empty(r1 - 1, cc)) {
                r1 -= 1;
                grew = true;
            }
            if r2 < 1_048_575 && (c1..=c2).any(|cc| non_empty(r2 + 1, cc)) {
                r2 += 1;
                grew = true;
            }
            if c1 > 0 && (r1..=r2).any(|rr| non_empty(rr, c1 - 1)) {
                c1 -= 1;
                grew = true;
            }
            if c2 < 16_383 && (r1..=r2).any(|rr| non_empty(rr, c2 + 1)) {
                c2 += 1;
                grew = true;
            }
            if !grew {
                break;
            }
        }
        (r1, c1, r2, c2)
    }

    /// Ctrl+[ / Ctrl+]（含 Ctrl+Shift+[ / ]）及定位条件「引用/从属单元格」：
    /// 支持单格或多格选区，追踪直接或所有级别引用/从属（支持跨表并写入返回栈）。
    pub(crate) fn jump_precedents_or_dependents(&mut self, precedents: bool, all_levels: bool) {
        let si = self.sheet_idx;
        let (ar, ac) = self.sel;
        // 收集当前选区内所有种子单元格（单格时即 self.sel，多格时上限 4096 格防整列卡死）
        let mut seeds: Vec<(u32, u32)> = Vec::new();
        let rects = self.sel_rects();
        let sh_used = self.wb.sheet(si).used_bounds();
        'seed_loop: for (mut r1, mut c1, mut r2, mut c2) in rects {
            if (r1 == 0 && r2 >= 1_048_000) || (c1 == 0 && c2 >= 16_000) {
                if let Some((ur1, uc1, ur2, uc2)) = sh_used {
                    r1 = r1.max(ur1);
                    c1 = c1.max(uc1);
                    r2 = r2.min(ur2);
                    c2 = c2.min(uc2);
                    if r1 > r2 || c1 > c2 {
                        continue;
                    }
                } else {
                    continue;
                }
            }
            for r in r1..=r2 {
                for c in c1..=c2 {
                    seeds.push((r, c));
                    if seeds.len() >= 4096 {
                        break 'seed_loop;
                    }
                }
            }
        }
        if seeds.is_empty() {
            seeds.push((ar, ac));
        }
        let mut targets: Vec<(usize, u32, u32, u32, u32)> = Vec::new();
        if precedents {
            let mut formulas_found = 0usize;
            let push_refs = |wb: &Workbook,
                             src_si: usize,
                             formula: &str,
                             out: &mut Vec<(usize, u32, u32, u32, u32)>| {
                for rr in sheetcore::formula::deps::refs_of(wb, src_si, formula) {
                    if rr.r1 < 0 || rr.c1 < 0 {
                        continue;
                    }
                    let t = (
                        rr.sheet,
                        rr.r1 as u32,
                        rr.c1 as u32,
                        rr.r2.max(rr.r1) as u32,
                        rr.c2.max(rr.c1) as u32,
                    );
                    if !out.contains(&t) {
                        out.push(t);
                    }
                }
            };
            for &(sr, sc) in &seeds {
                if let Some(f) = self.wb.sheet(si).get(sr, sc).and_then(|x| x.formula.clone()) {
                    formulas_found += 1;
                    push_refs(&self.wb, si, &f, &mut targets);
                    if targets.len() > 4096 {
                        break;
                    }
                }
            }
            if formulas_found == 0 {
                self.status = "选中单元格没有公式".into();
                return;
            }
            if all_levels {
                let mut seen: std::collections::HashSet<(usize, u32, u32)> =
                    std::collections::HashSet::new();
                let mut queue: std::collections::VecDeque<(usize, u32, u32)> =
                    std::collections::VecDeque::new();
                for &(tsi, r1, c1, r2, c2) in &targets {
                    if u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1) <= 256 {
                        for rr in r1..=r2 {
                            for cc in c1..=c2 {
                                if seen.insert((tsi, rr, cc)) {
                                    queue.push_back((tsi, rr, cc));
                                }
                            }
                        }
                    }
                }
                while let Some((qsi, qr, qc)) = queue.pop_front() {
                    if targets.len() > 4096 {
                        break;
                    }
                    if let Some(qf) = self
                        .wb
                        .sheets
                        .get(qsi)
                        .and_then(|s| s.get(qr, qc))
                        .and_then(|x| x.formula.clone())
                    {
                        let prev_len = targets.len();
                        push_refs(&self.wb, qsi, &qf, &mut targets);
                        for t in targets[prev_len..].to_vec() {
                            if u64::from(t.3 - t.1 + 1) * u64::from(t.4 - t.2 + 1) <= 64 {
                                for rr in t.1..=t.3 {
                                    for cc in t.2..=t.4 {
                                        if seen.insert((t.0, rr, cc)) {
                                            queue.push_back((t.0, rr, cc));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        } else {
            if !self.doc.calc.deps_built {
                self.set_deps(sheetcore::formula::deps::Deps::build(&self.wb).into());
                self.doc.calc.deps_built = true;
            } else {
                let _ = self.flush_pending_dep_updates();
            }
            let seed_keys: Vec<(usize, u32, u32)> = seeds.iter().map(|&(r, c)| (si, r, c)).collect();
            let seed_set: std::collections::HashSet<(usize, u32, u32)> =
                seed_keys.iter().copied().collect();
            let dep_cells = self.doc.calc.deps.edit_closure(&seed_keys);
            for (tsi, tr, tc) in dep_cells {
                if seed_set.contains(&(tsi, tr, tc)) {
                    continue;
                }
                if !all_levels {
                    let is_direct = self
                        .wb
                        .sheets
                        .get(tsi)
                        .and_then(|s| s.get(tr, tc))
                        .and_then(|x| x.formula.clone())
                        .is_some_and(|f| {
                            sheetcore::formula::deps::refs_of(&self.wb, tsi, &f)
                                .iter()
                                .any(|rr| {
                                    rr.sheet == si
                                        && seeds.iter().any(|&(sr, sc)| {
                                            rr.r1 <= sr as i64
                                                && rr.r2 >= sr as i64
                                                && rr.c1 <= sc as i64
                                                && rr.c2 >= sc as i64
                                        })
                                })
                        });
                    if !is_direct {
                        continue;
                    }
                }
                targets.push((tsi, tr, tc, tr, tc));
                if targets.len() > 4096 {
                    break;
                }
            }
        }
        if targets.is_empty() {
            self.status = if precedents {
                "选中的单元格未引用其他单元格".into()
            } else {
                "没有其他单元格引用选中的单元格".into()
            };
            return;
        }
        self.push_goto_history(si, ar, ac);
        let target_sheet = targets
            .iter()
            .find(|t| t.0 == si)
            .map(|t| t.0)
            .unwrap_or(targets[0].0);
        if target_sheet != self.sheet_idx {
            self.switch_sheet_view(target_sheet);
        }
        let on_sheet: Vec<(u32, u32, u32, u32)> = targets
            .iter()
            .filter(|t| t.0 == target_sheet)
            .map(|&(_, a, b, c2, d)| (a, b, c2, d))
            .collect();
        let first = on_sheet[0];
        self.sel = (first.0, first.1);
        self.sel_end = (first.2, first.3);
        self.doc.view.extra_sel = on_sheet.into_iter().skip(1).take(1024).collect();
        self.interaction.nav_rect = None;
        self.ensure_visible();
        self.status = format!(
            "已跳转到{}{} {}（按 Ctrl+G / F5 回车可返回原位）",
            if all_levels { "所有级别" } else { "直接" },
            if precedents { "引用单元格" } else { "从属单元格" },
            cell_name(first.0, first.1)
        );
    }

    /// 让活动格留在可视范围内（列宽行高不统一，只能按实际位置算）
    fn ensure_visible(&mut self) {
        let (r, c) = self.sel;
        self.ensure_cell_visible(r, c);
    }

    /// 让指定单元格 `(r, c)` 留在可视范围内（Shift+方向扩选时追踪 `sel_end`）。
    fn ensure_cell_visible(&mut self, r: u32, c: u32) {
        self.ensure_row_visible(r);
        self.ensure_col_visible(c);
    }

    /// 仅在纵向滚动使第 `r` 行留在可视范围内（整行 Shift 扩选时不碰水平滚动，防止跳到 XFD 列）。
    fn ensure_row_visible(&mut self, r: u32) {
        self.interaction.scroll_target = None;
        let (_, rows) = self.view_axes();
        let view_h = (self.interaction.last_view.y - HEAD_H).max(44.0);
        let top = rows.pos(r);
        let bot = top + rows.size(r);
        if top < self.doc.view.scroll.y {
            self.doc.view.scroll.y = top;
        } else if bot > self.doc.view.scroll.y + view_h {
            self.doc.view.scroll.y = bot - view_h;
        }
    }

    /// 仅在横向滚动使第 `c` 列留在可视范围内（整列 Shift 扩选时不碰纵向滚动，防止跳到 1048576 行）。
    fn ensure_col_visible(&mut self, c: u32) {
        self.interaction.scroll_target = None;
        let (cols, _) = self.view_axes();
        let view_w = (self.interaction.last_view.x - HEAD_W).max(64.0);
        let left = cols.pos(c);
        let right = left + cols.size(c);
        if left < self.doc.view.scroll.x {
            self.doc.view.scroll.x = left;
        } else if right > self.doc.view.scroll.x + view_w {
            self.doc.view.scroll.x = right - view_w;
        }
    }

    /// O(log spans) 查找 `< from` 的最近可见行/列（直接调用区间段表 `Axis::prev_visible`）。
    #[inline]
    pub(crate) fn axis_prev_visible(axis: &sheetcore::layout::Axis, from: u32) -> Option<u32> {
        if from == 0 {
            None
        } else {
            axis.prev_visible(from - 1)
        }
    }

    #[inline]
    pub(crate) fn axis_step_visible(
        axis: &sheetcore::layout::Axis,
        from: u32,
        max_idx: u32,
        forward: bool,
    ) -> u32 {
        let clamped = from.min(max_idx);
        if forward {
            if clamped < max_idx {
                if let Some(n) = axis.next_visible(clamped + 1).filter(|&i| i <= max_idx) {
                    return n;
                }
            }
            if axis.size(clamped) > 0.0 {
                return clamped;
            }
            if let Some(p) = Self::axis_prev_visible(axis, clamped) {
                return p;
            }
        } else {
            if let Some(p) = Self::axis_prev_visible(axis, clamped) {
                return p;
            }
            if axis.size(clamped) > 0.0 {
                return clamped;
            }
            if clamped < max_idx {
                if let Some(n) = axis.next_visible(clamped + 1).filter(|&i| i <= max_idx) {
                    return n;
                }
            }
        }
        from
    }

    /// 当前视口实际可见的数据行数（跳过隐藏行；含底部部分可见行）。
    fn visible_page_rows(&self) -> u32 {
        let (_, rows) = self.view_axes();
        let view_h = (self.interaction.last_view.y - HEAD_H).max(44.0);
        let top = self.doc.view.scroll.y;
        let start = rows.index_at(top);
        let n = rows
            .visible_indices(start..1_048_576)
            .take_while(|&r| rows.pos(r) < top + view_h)
            .take(8192)
            .count() as u32;
        n.max(1)
    }

    /// 下一个可见行/列，跳过隐藏（尺寸为 0）的行/列。
    /// 到首/末边界且边界本身隐藏时，停在该方向最近的可见行；只有全表都隐藏才返回原值。
    fn next_visible_row(&self, from: u32, down: bool) -> u32 {
        let (_, rows) = self.view_axes();
        Self::axis_step_visible(&rows, from, 1_048_575, down)
    }

    /// 当前视口首/末可见数据行；和活动格无关，用来按原视口边界翻页。
    fn visible_page_bounds(&self) -> (u32, u32) {
        let (_, rows) = self.view_axes();
        let view_h = (self.interaction.last_view.y - HEAD_H).max(44.0);
        let top = self.doc.view.scroll.y;
        let start = rows.index_at(top);
        let mut first = None;
        let mut last = self.sel.0;
        for r in rows
            .visible_indices(start..1_048_576)
            .take_while(|&r| rows.pos(r) < top + view_h)
            .take(8192)
        {
            first.get_or_insert(r);
            last = r;
        }
        (first.unwrap_or(self.sel.0), last)
    }

    /// PageUp/PageDown：按原视口边界翻页（保留一行重叠），同时保持活动格
    /// 在页内的相对位置；按住 Shift 时从 `sel_end` 沿纵向扩选（支持整行选区）。
    fn page_move(&mut self, down: bool, extend: bool) {
        let whole_cols = extend
            && self.sel.0 == 0
            && self.sel_end.0 == sheetcore::sync::MAX_ROWS - 1;
        if whole_cols {
            return;
        }
        let whole_rows = extend
            && self.sel.1 == 0
            && self.sel_end.1 == sheetcore::sync::MAX_COLS - 1;
        let step = self.visible_page_rows().saturating_sub(1).max(1);
        let (first, _last) = self.visible_page_bounds();
        let (_, rows) = self.view_axes();
        let (mut r, c) = if extend { self.sel_end } else { self.sel };
        let mut moved = 0u32;
        for _ in 0..step {
            let nr = Self::axis_step_visible(&rows, r, 1_048_575, down);
            if nr == r {
                break;
            }
            r = nr;
            moved += 1;
        }
        if extend {
            if self.rect_sel_blocked(self.sel, (r, c)) {
                self.block_selection();
                return;
            }
        } else if self.sel_blocked_at(r, c) {
            self.block_selection();
            return;
        }
        if moved > 0 {
            // 视口首行跟着移动同样的可见行数，而不是贴着新活动格。
            let mut top = first;
            for _ in 0..moved {
                let nt = Self::axis_step_visible(&rows, top, 1_048_575, down);
                if nt == top {
                    break;
                }
                top = nt;
            }
            self.doc.view.scroll.y = rows.pos(top);
        }
        self.interaction.nav_rect = None;
        if extend {
            self.sel_end = (r, c);
            if whole_rows {
                self.ensure_row_visible(r);
            } else {
                self.ensure_cell_visible(r, c);
            }
        } else {
            self.sel = (r, c);
            self.sel_end = (r, c);
            self.doc.view.extra_sel.clear();
            self.ensure_visible();
        }
    }

    /// UI-16：把当前表的选区/滚动/缩放存到该表的 identity 下。
    fn remember_sheet_view(&mut self) {
        let Some(id) = self.wb.sheets.get(self.sheet_idx).map(|sh| sh.identity) else {
            return;
        };
        self.remember_sheet_view_for(id);
    }

    fn remember_sheet_view_for(&mut self, id: u64) {
        self.doc.view.sheet_views.insert(
            id,
            SheetViewState {
                sel: self.sel,
                sel_end: self.sel_end,
                extra_sel: self.doc.view.extra_sel.clone(),
                scroll: self.doc.view.scroll,
                zoom: self.doc.view.zoom,
                view_mode: self.doc.view.view_mode,
                split_panes: self.doc.view.split_panes,
                split_scroll: self.doc.view.split_scroll,
            },
        );
    }

    /// UI-16：切到 idx 前先保存当前表视图；目标表没有记录时用新表默认视图。
    fn switch_sheet_view(&mut self, idx: usize) -> bool {
        if self.wb.sheets.get(idx).is_none_or(|sh| sh.hidden) {
            return false;
        }
        if idx == self.sheet_idx {
            return true;
        }
        if !self.finish_pending_edit() {
            return false;
        }
        self.remember_sheet_view();
        self.drop_merge_confirmation();
        // 保留跨表格式刷（同工作簿内切换页签不应取消格式刷；切换文档时由 wb_epoch 自动失效）
        self.load_sheet_view(idx);
        true
    }

    /// 把目标表自己的视图装回活动字段；调用方负责 sheet_idx 边界。
    fn load_sheet_view(&mut self, idx: usize) {
        if idx != self.sheet_idx { self.cancel_layout_drags(); }
        self.sheet_idx = idx;
        let (id, persisted_zoom, persisted_grid, persisted_head) = {
            let sh = self.wb.sheet(idx);
            (
                sh.identity,
                (sh.zoom_scale.clamp(10, 400) as f32) / 100.0,
                sh.show_gridlines,
                sh.show_headings,
            )
        };
        let view = self
            .doc.view.sheet_views
            .get(&id)
            .cloned()
            .unwrap_or_else(|| SheetViewState {
                zoom: persisted_zoom,
                ..Default::default()
            });
        self.sel = view.sel;
        self.sel_end = view.sel_end;
        self.doc.view.extra_sel = view.extra_sel;
        self.doc.view.scroll = view.scroll;
        self.doc.view.zoom = view.zoom.clamp(0.1, 4.0);
        self.doc.view.view_mode = view.view_mode;
        self.doc.view.split_panes = view.split_panes;
        self.doc.view.split_scroll = view.split_scroll;
        self.doc.view.show_gridlines = persisted_grid;
        self.doc.view.show_headings = persisted_head;
        self.interaction.nav_rect = None;
        self.interaction.dv_open = None;
    }

    /// Ctrl+PageUp/PageDown：在当前文档内切换可见工作表，跳过隐藏表。
    fn switch_sheet_relative(&mut self, delta: i32) {
        let n = self.wb.sheets.len();
        if n < 2 {
            return;
        }
        self.commit_edit(None);
        let mut i = self.sheet_idx as i32;
        for _ in 0..n {
            i = (i + delta).rem_euclid(n as i32);
            if !self.wb.sheets[i as usize].hidden {
                if self.switch_sheet_view(i as usize) {
                    self.status = format!("当前工作表：{}", self.wb.sheet(self.sheet_idx).name);
                }
                return;
            }
        }
    }

    /// 开始区域的 Tab/Enter 循环：多格选区记下原始矩形，单格不启用。
    fn begin_nav_rect(&mut self) {
        if let Some((r1, c1, r2, c2)) = self.interaction.nav_rect {
            if self.sel.0 < r1 || self.sel.0 > r2 || self.sel.1 < c1 || self.sel.1 > c2 {
                self.interaction.nav_rect = None;
            }
        }
        if self.interaction.nav_rect.is_none() {
            let rect = self.sel_rect();
            if rect.0 < rect.2 || rect.1 < rect.3 {
                self.interaction.nav_rect = Some(rect);
            }
        }
    }

    /// 列方向的下一个可见列：与 next_visible_row 相同的边界回退语义。
    fn next_visible_col(&self, from: u32, right: bool) -> u32 {
        let (cols, _) = self.view_axes();
        Self::axis_step_visible(&cols, from, 16_383, right)
    }

    /// Enter/Tab 的活动格推进：多格选区在区域内循环，单格跳到下一个可见行/列。
    fn advance_active(&mut self, dr: i32, dc: i32) {
        self.begin_nav_rect();
        if let Some((r1, c1, r2, c2)) = self.interaction.nav_rect {
            if dr == 0 && dc == 0 {
                return;
            }
            let (cols, rows) = self.view_axes();
            let Some(first_vis_r) = rows.next_visible(r1).filter(|&r| r <= r2) else {
                return;
            };
            let Some(first_vis_c) = cols.next_visible(c1).filter(|&c| c <= c2) else {
                return;
            };
            let last_vis_r = Self::axis_prev_visible(&rows, r2 + 1)
                .filter(|&r| r >= r1)
                .unwrap_or(first_vis_r);
            let last_vis_c = Self::axis_prev_visible(&cols, c2 + 1)
                .filter(|&c| c >= c1)
                .unwrap_or(first_vis_c);
            let (mut r, mut c) = self.sel;
            if r < r1 || r > r2 || c < c1 || c > c2 {
                r = r1;
                c = c1;
            }
            let start = (r, c);
            for guard in 0..20_000usize {
                if dc > 0 {
                    if rows.size(r) <= 0.0 {
                        r = rows.next_visible(r).filter(|&nr| nr <= r2).unwrap_or(first_vis_r);
                        c = first_vis_c;
                    } else if let Some(nc) = (c < c2)
                        .then(|| cols.next_visible(c + 1).filter(|&nc| nc <= c2))
                        .flatten()
                    {
                        c = nc;
                    } else {
                        r = (r < r2)
                            .then(|| rows.next_visible(r + 1).filter(|&nr| nr <= r2))
                            .flatten()
                            .unwrap_or(first_vis_r);
                        c = first_vis_c;
                    }
                } else if dc < 0 {
                    if rows.size(r) <= 0.0 {
                        r = Self::axis_prev_visible(&rows, r)
                            .filter(|&nr| nr >= r1)
                            .unwrap_or(last_vis_r);
                        c = last_vis_c;
                    } else if let Some(nc) = Self::axis_prev_visible(&cols, c).filter(|&nc| nc >= c1) {
                        c = nc;
                    } else {
                        r = Self::axis_prev_visible(&rows, r)
                            .filter(|&nr| nr >= r1)
                            .unwrap_or(last_vis_r);
                        c = last_vis_c;
                    }
                } else if dr > 0 {
                    if cols.size(c) <= 0.0 {
                        c = cols.next_visible(c).filter(|&nc| nc <= c2).unwrap_or(first_vis_c);
                        r = first_vis_r;
                    } else if let Some(nr) = (r < r2)
                        .then(|| rows.next_visible(r + 1).filter(|&nr| nr <= r2))
                        .flatten()
                    {
                        r = nr;
                    } else {
                        c = (c < c2)
                            .then(|| cols.next_visible(c + 1).filter(|&nc| nc <= c2))
                            .flatten()
                            .unwrap_or(first_vis_c);
                        r = first_vis_r;
                    }
                } else {
                    if cols.size(c) <= 0.0 {
                        c = Self::axis_prev_visible(&cols, c)
                            .filter(|&nc| nc >= c1)
                            .unwrap_or(last_vis_c);
                        r = last_vis_r;
                    } else if let Some(nr) = Self::axis_prev_visible(&rows, r).filter(|&nr| nr >= r1) {
                        r = nr;
                    } else {
                        c = Self::axis_prev_visible(&cols, c)
                            .filter(|&nc| nc >= c1)
                            .unwrap_or(last_vis_c);
                        r = last_vis_r;
                    }
                }
                if !self.sel_blocked_at(r, c) && self.merge_anchor_at(r, c) == (r, c) {
                    self.sel = (r, c);
                    self.ensure_visible();
                    return;
                }
                if guard > 0 && (r, c) == start {
                    return;
                }
            }
            return;
        }
        let cur_merge = self.merge_rect_at(self.sel.0, self.sel.1);
        let (mut nr, mut nc) = if dr != 0 {
            let base_r = match (cur_merge, dr > 0) {
                (Some((_, _, mr2, _)), true) => mr2,
                (Some((mr1, _, _, _)), false) => mr1,
                (None, _) => self.sel.0,
            };
            (self.next_visible_row(base_r, dr > 0), self.sel.1)
        } else if dc != 0 {
            let base_c = match (cur_merge, dc > 0) {
                (Some((_, _, _, mc2)), true) => mc2,
                (Some((_, mc1, _, _)), false) => mc1,
                (None, _) => self.sel.1,
            };
            (self.sel.0, self.next_visible_col(base_c, dc > 0))
        } else {
            return;
        };
        (nr, nc) = self.merge_anchor_at(nr, nc);
        let start = self.sel;
        let mut guard = 0;
        while self.sel_blocked_at(nr, nc) {
            let m = self.merge_rect_at(nr, nc);
            let next = if dr != 0 {
                let br = match (m, dr > 0) {
                    (Some((_, _, mr2, _)), true) => mr2,
                    (Some((mr1, _, _, _)), false) => mr1,
                    (None, _) => nr,
                };
                (self.next_visible_row(br, dr > 0), nc)
            } else {
                let bc = match (m, dc > 0) {
                    (Some((_, _, _, mc2)), true) => mc2,
                    (Some((_, mc1, _, _)), false) => mc1,
                    (None, _) => nc,
                };
                (nr, self.next_visible_col(bc, dc > 0))
            };
            let next = self.merge_anchor_at(next.0, next.1);
            if next == (nr, nc) || next == start || guard > 20_000 {
                self.block_selection();
                return;
            }
            nr = next.0;
            nc = next.1;
            guard += 1;
        }
        self.sel = (nr, nc);
        self.sel_end = (nr, nc);
        self.doc.view.extra_sel.clear();
        self.ensure_visible();
    }

    /// Ctrl+A：第一次选当前数据区域（落在透视表内时精准选中该透视表完整区域），第二次在已选整块时选全表（Excel 的两段行为）。
    fn select_region_or_all(&mut self) {
        self.commit_edit(None);
        let pivot_rect = self
            .pivot_at_sel()
            .map(|pi| self.wb.pivots[pi].rect)
            .or_else(|| {
                let sid = self.wb.sheet(self.sheet_idx).identity;
                let (r, c) = self.sel;
                self.wb
                    .external_pivots
                    .iter()
                    .find(|ep| {
                        ep.sheet_id == sid
                            && r >= ep.rect.0
                            && r <= ep.rect.2
                            && c >= ep.rect.1
                            && c <= ep.rect.3
                    })
                    .map(|ep| ep.rect)
            });
        let (r1, c1, r2, c2) = pivot_rect.unwrap_or_else(|| {
            Self::current_region_fast(self.wb.sheet(self.sheet_idx), self.sel.0, self.sel.1)
        });
        let cur = self.sel_rect();
        let already = cur == (r1, c1, r2, c2);
        self.doc.view.extra_sel.clear();
        self.interaction.nav_rect = None;
        if already {
            self.sel = (0, 0);
            self.sel_end = (1_048_575, 16_383);
            self.doc.view.scroll = Vec2::ZERO;
            self.status = "已选择整个工作表".into();
        } else {
            self.sel = (r1, c1);
            self.sel_end = (r2, c2);
            self.ensure_visible();
            self.status = if pivot_rect.is_some() {
                format!("已选择整个透视表 {}:{}", cell_name(r1, c1), cell_name(r2, c2))
            } else {
                format!("已选择当前区域 {}:{}", cell_name(r1, c1), cell_name(r2, c2))
            };
        }
    }

    fn select_whole_row(&mut self) {
        let (r1, _, r2, _) = self.sel_rect();
        self.doc.view.extra_sel.clear();
        self.interaction.nav_rect = None;
        self.sel = (r1, 0);
        self.sel_end = (r2, 16_383);
        self.ensure_visible();
        self.status = if r1 == r2 {
            format!("已选择第 {} 行", r1 + 1)
        } else {
            format!("已选择第 {}–{} 行", r1 + 1, r2 + 1)
        };
    }

    fn select_whole_col(&mut self) {
        let (_, c1, _, c2) = self.sel_rect();
        self.doc.view.extra_sel.clear();
        self.interaction.nav_rect = None;
        self.sel = (0, c1);
        self.sel_end = (1_048_575, c2);
        self.ensure_visible();
        self.status = if c1 == c2 {
            format!("已选择 {} 列", col_label(c1))
        } else {
            format!("已选择 {}–{} 列", col_label(c1), col_label(c2))
        };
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

    /// 键盘：方向键移动、回车/制表符提交并移动、直接键入进入编辑。
    /// 纯快捷键意图分类与 KeyTips 状态机已收敛至 `crate::key_dispatch`，此处仅做清晰动作派发。
    fn handle_keys(&mut self, ctx: &egui::Context) {
        use key_dispatch::{
            DvKeyIntent, EditKeyIntent, GridShortcutIntent, KeyDispatchContext, KeyFrameSnapshot,
            KeyTipsOutcome, KeyTipsState, PostKeyTipsIntent, PreModalAction,
        };

        let mut dispatch_ctx = KeyDispatchContext {
            editing: self.editing.is_some(),
            editing_is_formula: self.editing.as_ref().is_some_and(|ed| ed.buf.starts_with('=')),
            dialog_modal: self.chrome.dialog_modal,
            fmt_dlg: self.dialogs.format.fmt_dlg,
            profile_open: self.dialogs.collab_chart_app.profile_open,
            about_open: self.dialogs.collab_chart_app.about_open,
            help_open: self.dialogs.collab_chart_app.help_open,
            pivot_grid_filter_open: self.pivot_ui.grid_filter.is_some(),
            palette_open: self.chrome.palette_open,
            find_open: self.find.open,
            ai_open: self.ai.open,
            ctx_menu_open: self.interaction.ctx_menu.is_some(),
            has_active_drag: self.interaction.cell_move.is_some()
                || self.interaction.cell_move_armed.is_some()
                || self.interaction.fill_drag.is_some()
                || self.interaction.header_move.is_some(),
            has_painter_or_merge_pending: self.clipboard.format_painter.is_some()
                || self.editor.merge_pending.is_some()
                || self.dialogs.format.fmt_merge_pending.is_some(),
            has_extra_sel: !self.doc.view.extra_sel.is_empty(),
            has_clip: self.clipboard.clip.is_some(),
            has_tb_sel: self.interaction.tb_sel.is_some(),
            tabs_len: self.workspace.tabs.len(),
            wants_keyboard_input: ctx.wants_keyboard_input(),
        };
        let snap = KeyFrameSnapshot::from_egui(ctx);

        // 阶段 0：模态门禁前的全局高频键与焦点协调
        let pre = key_dispatch::classify_pre_modal(&dispatch_ctx, &snap);
        if pre.toggle_ribbon_collapsed {
            self.chrome.ribbon_collapsed = !self.chrome.ribbon_collapsed;
        }
        match pre.action {
            PreModalAction::EditF4 => {
                if self.handle_f4_in_edit() {
                    return;
                }
                if key_dispatch::is_toggle_ai_shortcut(&dispatch_ctx, &snap) {
                    self.toggle_ai_assistant(None);
                    return;
                }
            }
            PreModalAction::RepeatLastAction => {
                self.repeat_last_action(ctx);
                return;
            }
            PreModalAction::FindNext { backwards } => {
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
                self.recalc_sheet_async(self.sheet_idx);
                return;
            }
            PreModalAction::RecalcAll => {
                self.recalc_all_async();
                return;
            }
            PreModalAction::OpenNoteEditor => {
                self.open_note_editor(Some(ctx));
                return;
            }
            PreModalAction::AddSheet => {
                self.add_sheet();
                return;
            }
            PreModalAction::OpenCellContextMenu => {
                let pos = ctx
                    .input(|i| i.pointer.hover_pos())
                    .filter(|p| ctx.screen_rect().contains(*p))
                    .unwrap_or_else(|| ctx.screen_rect().center());
                self.chrome.keytips = false;
                self.chrome.keytip_tab = None;
                self.interaction.ctx_menu = Some(CtxMenuState {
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
            PreModalAction::BlockForContextMenu | PreModalAction::YieldToFocusedWidget => return,
            PreModalAction::CancelActiveDrag => {
                let msg = if self.interaction.cell_move.is_some() || self.interaction.cell_move_armed.is_some() {
                    "已取消移动单元格"
                } else if self.interaction.fill_drag.is_some() {
                    "已取消自动填充"
                } else {
                    "已取消移动行/列"
                };
                self.interaction.cell_move = None;
                self.interaction.cell_move_armed = None;
                self.interaction.fill_drag = None;
                self.interaction.header_move = None;
                self.clear_grid_press();
                if ctx.input(|i| i.pointer.any_down()) {
                    self.interaction.drag_cancelled_until_release = true;
                }
                self.status = msg.into();
                return;
            }
            PreModalAction::CancelPainterOrMergePending => {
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
                let had_clip = self.clipboard.clip.is_some();
                let had_extra = !self.doc.view.extra_sel.is_empty();
                if had_clip {
                    self.clear_internal_clip();
                    self.clipboard.clip_copied_at = None;
                    self.retire_previous_clipboard();
                }
                if had_extra {
                    self.doc.view.extra_sel.clear();
                }
                self.status = if had_clip {
                    "已退出复制/剪切状态".into()
                } else {
                    "已取消多块选区".into()
                };
                return;
            }
            PreModalAction::ToggleAiAssistant => {
                self.toggle_ai_assistant(None);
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
                        if dismiss_suggestions {
                            if let Some(ed) = self.editing.as_mut() {
                                ed.dismiss_help();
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
                            }
                            ctx.memory_mut(|m| m.stop_text_input());
                        }
                    }
                }
                EditKeyIntent::SwitchTabForRef { backwards } => {
                    if !self.editing.as_mut().is_some_and(|ed| ed.guard_ime_keys(ctx)) {
                        let n = self.workspace.tabs.len();
                        let next = (self.workspace.active_tab + if backwards { n - 1 } else { 1 }) % n;
                        ctx.input_mut(|i| {
                            i.events.retain(|ev| !matches!(ev, egui::Event::Key { key: Key::Tab, pressed: true, .. }));
                        });
                        self.switch_tab_for_ref(next);
                    }
                }
                EditKeyIntent::CommitAndFlashFill => {
                    if !self.editing.as_mut().is_some_and(|ed| ed.guard_ime_keys(ctx)) {
                        ctx.input_mut(|i| {
                            i.consume_key(egui::Modifiers::COMMAND, Key::E);
                            i.consume_key(egui::Modifiers::CTRL, Key::E);
                        });
                        self.commit_edit(None);
                        if self.editing.is_none() {
                            clear_formula_help_rect(ctx);
                        }
                        for id in [egui::Id::new("grid_edit"), egui::Id::new("fx_edit")] {
                            if ctx.memory(|m| m.has_focus(id)) {
                                ctx.memory_mut(|m| m.surrender_focus(id));
                            }
                        }
                        if self.editing.is_none() && self.editor.dv_alert.is_none() {
                            self.flash_fill_from_shortcut();
                        }
                    }
                }
                EditKeyIntent::None => {}
            }
            return;
        }

        if key_dispatch::is_modal_blocked(&dispatch_ctx) {
            return;
        }

        // 序列下拉打开时键盘接管：↑↓ 移动、Enter 选、Esc 关
        if let Some((dr, dc)) = self.interaction.dv_open {
            self.refresh_dv_source(dr, dc);
            self.refresh_dv_filter();
            let count = self.dv_item_count();
            if self.caches.dv_cache.is_empty() {
                self.interaction.dv_open = None;
            } else {
                match key_dispatch::classify_dv_dropdown_key(&snap, count) {
                    DvKeyIntent::Close => {
                        self.interaction.dv_open = None;
                        self.status = "已关闭序列下拉（未写入）".into();
                        return;
                    }
                    DvKeyIntent::MoveNext => {
                        self.interaction.dv_hilite = (self.interaction.dv_hilite + 1) % count;
                        return;
                    }
                    DvKeyIntent::MovePrev => {
                        self.interaction.dv_hilite = (self.interaction.dv_hilite + count - 1) % count;
                        return;
                    }
                    DvKeyIntent::Accept => {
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
        if snap.event_alt_down {
            if !self.try_open_pivot_filter_at_sel() {
                self.dv_open_for_selection();
            }
            return;
        }

        // 文件级快捷键（Ctrl+S / Ctrl+Z / Ctrl+Y）
        if self.handle_file_shortcuts(ctx) {
            return;
        }

        // 阶段 2：KeyTips 之前的常用格式 / 结构 / 分级显示 / 文本框快捷键
        match key_dispatch::classify_grid_shortcut(&dispatch_ctx, &snap) {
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
            GridShortcutIntent::DeleteCellsOrAxis => {
                ctx.input_mut(|i| {
                    i.consume_key(egui::Modifiers::COMMAND, Key::Minus);
                    i.consume_key(egui::Modifiers::CTRL, Key::Minus);
                });
                let (r1, c1, r2, c2) = self.sel_rect();
                if c1 == 0 && c2 >= 16_000 {
                    self.delete_rows_range(r1, r2);
                    self.set_repeat_action(RepeatAction::DeleteRows);
                } else if r1 == 0 && r2 >= 1_000_000 {
                    self.structural(sheetcore::structural::Structural::DeleteCols {
                        at: c1,
                        n: c2 - c1 + 1,
                    });
                    self.set_repeat_action(RepeatAction::DeleteCols);
                } else {
                    self.dialogs.cell_sheet.shift_cells_dlg =
                        Some(ShiftCellsDlg { insert: false, choice: 0 });
                }
                return;
            }
            GridShortcutIntent::InsertCellsOrAxis => {
                ctx.input_mut(|i| {
                    i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, Key::Equals);
                    i.consume_key(egui::Modifiers::COMMAND, Key::Plus);
                });
                let (r1, c1, r2, c2) = self.sel_rect();
                if c1 == 0 && c2 >= 16_000 {
                    self.structural(sheetcore::structural::Structural::InsertRows {
                        at: r1,
                        n: r2 - r1 + 1,
                    });
                    self.set_repeat_action(RepeatAction::InsertRows);
                } else if r1 == 0 && r2 >= 1_000_000 {
                    self.structural(sheetcore::structural::Structural::InsertCols {
                        at: c1,
                        n: c2 - c1 + 1,
                    });
                    self.set_repeat_action(RepeatAction::InsertCols);
                } else {
                    self.dialogs.cell_sheet.shift_cells_dlg =
                        Some(ShiftCellsDlg { insert: true, choice: 1 });
                }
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
                let (r1, _, r2, _) = self.sel_rect();
                self.set_rows_hidden_undoable(r1, r2, !unhide);
                return;
            }
            GridShortcutIntent::SetColsHidden { unhide } => {
                let (_, c1, _, c2) = self.sel_rect();
                self.set_cols_hidden_undoable(c1, c2, !unhide);
                return;
            }
            GridShortcutIntent::ApplyNumberFormat { format, label } => {
                let fmt_s = format.to_string();
                let fmt_apply = fmt_s.clone();
                self.apply_style(move |s| s.format = fmt_apply.clone());
                self.set_repeat_action(RepeatAction::NumberFormat(fmt_s));
                self.status = format!("已应用{label}");
                return;
            }
            GridShortcutIntent::DeleteSelectedTextbox => {
                if let Some(i) = self.interaction.tb_sel {
                    self.tb_delete(i);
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
        };
        let kt_outcome = key_dispatch::step_keytips(&mut kt, &snap, || self.keytip_actions());
        self.chrome.keytips = kt.active;
        self.chrome.keytip_tab = kt.tab;
        self.chrome.keytip_prefix = kt.prefix;
        self.chrome.alt_down = kt.alt_down;
        match kt_outcome {
            KeyTipsOutcome::Consumed => return,
            KeyTipsOutcome::OpenBackstage => {
                self.app.backstage = true;
                self.app.backstage_page = 0;
            }
            KeyTipsOutcome::SelectTab(idx) => {
                self.chrome.ribbon_tab = idx;
                self.chrome.ribbon_collapsed = false;
            }
            KeyTipsOutcome::TriggerRibbonAction(action) => {
                self.ribbon_action(&action, ctx);
                return;
            }
            KeyTipsOutcome::Continue => {}
        }
        if debug_flags::keytip_log() && (self.chrome.keytips || self.chrome.keytip_tab.is_some()) {
            eprintln!(
                "[keytip] active={} tab={:?} ribbon_tab={}",
                self.chrome.keytips, self.chrome.keytip_tab, self.chrome.ribbon_tab
            );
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
            self.clip_paste(values_only, None);
            return;
        }
        match post.intent {
            PostKeyTipsIntent::Copy => {
                if let Some(pi) = self.interaction.pic_sel {
                    if let Some(pic) = self.wb.sheet(self.sheet_idx).pictures.get(pi).cloned() {
                        self.clipboard.pic_clip_obj = Some(pic);
                        self.clear_internal_clip();
                        self.status = "已复制图片（Ctrl+V 可粘贴到当前单元格）".into();
                        return;
                    }
                }
                self.clipboard.pic_clip_obj = None;
                self.clip_copy(false, ctx);
                return;
            }
            PostKeyTipsIntent::Cut => {
                self.clipboard.pic_clip_obj = None;
                self.clip_copy(true, ctx);
                return;
            }
            PostKeyTipsIntent::Paste { values_only } => {
                if !values_only && self.clipboard.clip.is_none() {
                    if let Some(mut pic) = self.clipboard.pic_clip_obj.clone() {
                        if !self.prot_denied(sheetcore::protection::ProtOp::EditObjects, "粘贴图片")
                            && !self.block_unsynced_guest_edit("粘贴图片")
                        {
                            let dr = pic.rect.2.saturating_sub(pic.rect.0).max(2);
                            let dc = pic.rect.3.saturating_sub(pic.rect.1).max(2);
                            let (r, c) = self.sel;
                            pic.rect = (r, c, r.saturating_add(dr), c.saturating_add(dc));
                            let before = self.wb.sheet(self.sheet_idx).pictures.clone();
                            pic.name = format!("图片 {}", before.len() + 1);
                            let new_idx = {
                                let sh = self.wb.sheet_mut(self.sheet_idx);
                                sh.pictures.push(pic);
                                sh.pictures.len() - 1
                            };
                            self.interaction.pic_sel = Some(new_idx);
                            self.pic_commit("粘贴图片", before);
                            self.status = "已粘贴图片（可撤销）".into();
                        }
                        return;
                    }
                }
                let text = ctx.input(|i| {
                    i.events.iter().find_map(|e| match e {
                        egui::Event::Paste(t) => Some(t.clone()),
                        _ => None,
                    })
                });
                self.clip_paste(values_only, text);
                return;
            }
            PostKeyTipsIntent::OpenFind { replace } => {
                self.find.tab = if replace { 1 } else { 0 };
                self.find_open_new_session();
                return;
            }
            PostKeyTipsIntent::OpenPasteSpecial => {
                self.dialogs.cell_sheet.paste_special = true;
                return;
            }
            PostKeyTipsIntent::JumpUsedCorner { home, extend } => {
                self.commit_edit(None);
                let (r, c) = if home { (0u32, 0u32) } else { self.used_end() };
                if extend {
                    if self.rect_sel_blocked(self.sel, (r, c)) {
                        self.block_selection();
                    } else {
                        self.sel_end = (r, c);
                        self.ensure_cell_visible(r, c);
                    }
                } else if self.sel_blocked_at(r, c) {
                    self.block_selection();
                } else {
                    self.sel = (r, c);
                    self.sel_end = (r, c);
                    self.doc.view.extra_sel.clear();
                    self.ensure_visible();
                }
                return;
            }
            PostKeyTipsIntent::JumpRowStart { extend } => {
                self.commit_edit(None);
                let r = if extend { self.sel_end.0 } else { self.sel.0 };
                if extend {
                    if self.rect_sel_blocked(self.sel, (r, 0)) {
                        self.block_selection();
                    } else {
                        self.sel_end = (r, 0);
                        self.ensure_cell_visible(r, 0);
                    }
                } else {
                    self.sel = (r, 0);
                    self.sel_end = (r, 0);
                    self.doc.view.extra_sel.clear();
                    self.ensure_visible();
                }
                return;
            }
            PostKeyTipsIntent::SwitchSheetRelative { delta } => {
                self.switch_sheet_relative(delta);
                return;
            }
            PostKeyTipsIntent::PageMove { down, extend } => {
                self.commit_edit(None);
                self.page_move(down, extend);
                return;
            }
            PostKeyTipsIntent::JumpDataEdge { dr, dc, extend } => {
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
                if extend {
                    if self.rect_sel_blocked(self.sel, (r, c)) {
                        self.block_selection();
                    } else {
                        self.sel_end = (r, c);
                        if whole_rows {
                            self.ensure_row_visible(r);
                        } else if whole_cols {
                            self.ensure_col_visible(c);
                        } else {
                            self.ensure_cell_visible(r, c);
                        }
                    }
                } else if self.sel_blocked_at(r, c) {
                    self.block_selection();
                } else {
                    self.sel = (r, c);
                    self.sel_end = (r, c);
                    self.doc.view.extra_sel.clear();
                    self.ensure_visible();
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
                self.fill_cmd(down);
                return;
            }
            PostKeyTipsIntent::FlashFill => {
                self.flash_fill_from_shortcut();
                return;
            }
            PostKeyTipsIntent::None => {}
        }

        // 阶段 5：网格方向键 / Enter / Tab / Delete / Backspace / F2 与直接键入
        let motion = key_dispatch::classify_grid_motion(&snap);
        if motion.del_clear || motion.bksp_edit {
            if motion.del_clear && self.interaction.chart_sel.is_some() {
                self.delete_selected_chart();
            } else if let Some(i) = self.interaction.pic_sel {
                self.pic_delete(i);
            } else {
                let had_pivot = self.cell_in_any_pivot(self.sheet_idx, self.sel.0, self.sel.1);
                self.clear_values();
                if motion.bksp_edit {
                    if !had_pivot {
                        self.begin_edit(Some(String::new()));
                    }
                    return;
                }
            }
        }
        if motion.commit || motion.dr != 0 || motion.dc != 0 {
            if motion.commit {
                self.advance_active(motion.dr as i32, motion.dc as i32);
            } else {
                self.interaction.nav_rect = None;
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
                    let cur_merge = (!extend)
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
                    if !extend {
                        (nr, nc) = self.merge_anchor_at(nr, nc);
                    }
                    let blocked = if extend {
                        self.rect_sel_blocked(self.sel, (nr, nc))
                    } else {
                        self.sel_blocked_at(nr, nc)
                    };
                    if blocked {
                        self.block_selection();
                    } else if extend {
                        self.sel_end = (nr, nc);
                        if whole_rows {
                            self.ensure_row_visible(nr);
                        } else if whole_cols {
                            self.ensure_col_visible(nc);
                        } else {
                            self.ensure_cell_visible(nr, nc);
                        }
                    } else {
                        self.sel = (nr, nc);
                        self.sel_end = (nr, nc);
                        self.doc.view.extra_sel.clear();
                        self.ensure_visible();
                    }
                }
            }
        }
        if motion.start_edit {
            ctx.input_mut(|i| {
                i.consume_key(egui::Modifiers::NONE, Key::F2);
            });
            self.begin_edit(None);
        }
        // 直接打字（含中文输入法拼音 Preedit / 候选词 Commit）零延迟开启内联编辑，
        // 并就地消费已吸收的字符事件，杜绝同一帧后续 TextEdit 重复插入或首字母丢失。
        if self.editing.is_none() {
            let (typed, has_ime_preedit) = ctx.input_mut(|i| {
                let mut acc = String::new();
                let mut preedit = false;
                i.events.retain(|e| match e {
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
                });
                (acc, preedit)
            });
            if !typed.is_empty() {
                self.begin_edit(Some(typed));
            } else if has_ime_preedit {
                self.begin_edit(Some(String::new()));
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
        use sheetcore::sync::{MAX_COLS, MAX_ROWS};
        let (new_sel, new_end) = if extend {
            if columns {
                ((0, self.sel.1), (MAX_ROWS - 1, index))
            } else {
                ((self.sel.0, 0), (index, MAX_COLS - 1))
            }
        } else if columns {
            ((0, index), (MAX_ROWS - 1, index))
        } else {
            ((index, 0), (index, MAX_COLS - 1))
        };
        if self.rect_sel_blocked(new_sel, new_end) {
            self.block_selection();
            return false;
        }
        if add && !extend {
            let target = grid::normalize_cell_rect(new_sel, new_end);
            let before_rects = self.expanded_sel_rects();
            if grid::rect_fully_covered_by(target, &before_rects) {
                let before_sel = self.sel;
                let before_sel_end = self.sel_end;
                let before_extra = self.doc.view.extra_sel.clone();
                self.apply_deselect_from_snapshot(
                    &before_rects,
                    target,
                    before_sel,
                    before_sel_end,
                    self.interaction.nav_rect,
                    &before_extra,
                );
                return true;
            }
            let previous = self.expand_single_merge_rect(self.sel_rect());
            if !self.doc.view.extra_sel.contains(&previous) {
                self.doc.view.extra_sel.push(previous);
            }
        } else if !add {
            self.doc.view.extra_sel.clear();
        }
        self.interaction.nav_rect = None;
        self.sel = new_sel;
        self.sel_end = new_end;
        self.status = if columns {
            let (c1, c2) = (new_sel.1.min(new_end.1), new_sel.1.max(new_end.1));
            if c1 == c2 {
                format!("已选中 {} 列", col_label(c1))
            } else {
                format!("已选中 {}–{} 列", col_label(c1), col_label(c2))
            }
        } else {
            let (r1, r2) = (new_sel.0.min(new_end.0), new_sel.0.max(new_end.0));
            if r1 == r2 {
                format!("已选中第 {} 行", r1 + 1)
            } else {
                format!("已选中第 {}–{} 行", r1 + 1, r2 + 1)
            }
        };
        true
    }

    pub(crate) fn clear_grid_press(&mut self) {
        self.interaction.grid_press = None;
        self.interaction.grid_press_mode = grid::GridPressMode::None;
    }

    pub(crate) fn expand_single_merge_rect(&self, rect: grid::CellRect) -> grid::CellRect {
        if rect.0 == rect.2 && rect.1 == rect.3 {
            self.caches.cf_inputs
                .merges
                .at(rect.0, rect.1)
                .or_else(|| self.wb.sheet(self.sheet_idx).merge_at(rect.0, rect.1))
                .unwrap_or(rect)
        } else {
            rect
        }
    }

    pub(crate) fn expanded_sel_rects(&self) -> Vec<grid::CellRect> {
        self.sel_rects()
            .into_iter()
            .map(|r| self.expand_single_merge_rect(r))
            .collect()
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
        let mut remaining = grid::subtract_rect_from_all(before_rects, cut);
        if remaining.is_empty() {
            self.interaction.nav_rect = before_nav_rect;
            self.sel = before_sel;
            self.sel_end = before_sel_end;
            self.doc.view.extra_sel = before_extra.to_vec();
            return;
        }
        if remaining.len() <= 64 {
            let mut pruned = Vec::with_capacity(remaining.len());
            for (i, &r) in remaining.iter().enumerate() {
                let redundant = remaining.iter().enumerate().any(|(j, &o)| {
                    if i == j {
                        return false;
                    }
                    let contained = o.0 <= r.0 && o.1 <= r.1 && o.2 >= r.2 && o.3 >= r.3;
                    contained && (o != r || j < i)
                });
                if !redundant {
                    pruned.push(r);
                }
            }
            if !pruned.is_empty() {
                remaining = pruned;
            }
        }
        let active_idx = remaining
            .iter()
            .rposition(|&(r1, c1, r2, c2)| before_sel == (r1, c1) || before_sel == (r2, c2))
            .unwrap_or(remaining.len() - 1);
        let (r1, c1, r2, c2) = remaining.remove(active_idx);
        self.interaction.nav_rect = None;
        if before_sel == (r2, c2) {
            self.sel = (r2, c2);
            self.sel_end = (r1, c1);
        } else {
            self.sel = (r1, c1);
            self.sel_end = (r2, c2);
        }
        self.doc.view.extra_sel = remaining;
        if !self.doc.view.extra_sel.is_empty() {
            self.status = format!("已选 {} 块区域", self.doc.view.extra_sel.len() + 1);
        }
    }

    fn axis_drag_targets(
        &mut self,
        anchor: u32,
        columns: bool,
    ) -> Option<std::sync::Arc<[(u32, f32)]>> {
        use sheetcore::{
            protection::ProtOp,
            sync::{MAX_COLS, MAX_ROWS},
        };
        let (op, label) = if columns {
            (ProtOp::FormatColumns, "调整列宽")
        } else {
            (ProtOp::FormatRows, "调整行高")
        };
        if self.prot_denied(op, label) {
            return None;
        }
        let mut intervals = sheetcore::layout::HiddenIndices::from_intervals(
            self.sel_rects().into_iter().filter_map(|(r1, c1, r2, c2)| {
                if columns && r1 == 0 && r2 == MAX_ROWS - 1 {
                    Some((c1, c2))
                } else if !columns && c1 == 0 && c2 == MAX_COLS - 1 {
                    Some((r1, r2))
                } else {
                    None
                }
            }),
        );
        if !intervals.contains(&anchor) {
            if !self.select_axis_header(anchor, columns, false, false) {
                return None;
            }
            intervals = Default::default();
            intervals.insert_range(anchor, anchor);
        }
        if self.net.is_some() && intervals.len() > 100_000 {
            self.status = "协作模式下单次最多调整 100,000 行，请缩小选区后分批操作".into();
            return None;
        }
        let sheet = self.wb.sheet(self.sheet_idx);
        let axis = if columns { &sheet.cols } else { &sheet.rows };
        Some(
            intervals
                .intervals()
                .iter()
                .flat_map(|&(lo, hi)| lo..=hi)
                .map(|i| (i, axis.size(i)))
                .collect(),
        )
    }

    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> {
        let mut v: Vec<(u32, u32, u32, u32)> = self.doc.view.extra_sel.clone();
        v.push(self.sel_rect());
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

    /// 只清内容，保留格式/批注（Excel「清除内容」）
    fn clear_values(&mut self) {
        fill_ops::clear_values(self);
    }

    /// 清除格式（保留内容）
    fn clear_formats(&mut self) {
        fill_ops::clear_formats(self);
    }

    /// 清除全部（内容 + 格式），一次事务、一步撤销
    fn clear_all(&mut self) {
        fill_ops::clear_all(self);
    }

    /// 统一的 ClearContents/ClearFormats/ClearAll 命令：整列/整行/全表走 O(sparse) 路径避免爆内存
    fn clear_rects(&mut self, part: ClearPart) {
        fill_ops::clear_rects(self, part);
    }

    /// 单元格样式库的 5 个预设（真写入 CellStyle）
    fn apply_style_preset(&mut self, kind: &str) {
        fill_ops::apply_style_preset(self, kind);
    }

    /// 填充：把选区第一可见行复制到其余可见行（值、公式、样式、数据验证，自动跳过筛选隐藏行）
    fn fill_down(&mut self) {
        fill_ops::fill_down(self);
    }
    /// 表格汇总行：加一行 SUBTOTAL(109,…)，再点一次去掉
    fn toggle_totals_row(&mut self, table_name: &str) {
        if self.edit_blocked() {
            return;
        }
        let Some(t) = self
            .wb
            .sheet(self.sheet_idx)
            .tables
            .iter()
            .find(|t| t.name == table_name)
            .cloned()
        else {
            return;
        };
        let (r1, c1, r2, c2) = t.range;
        if !t.totals_row && r2 >= 1_048_575 {
            self.status = "表格已触及工作表最后一行，无法追加汇总行".into();
            return;
        }
        let target_row = if t.totals_row { r2 } else { r2 + 1 };
        let keys = sheetcore::undo::rect_keys(target_row, c1, target_row, c2);
        let si = self.sheet_idx;
        if !self.write_preflight_on(si, &keys, "表格汇总行") {
            return;
        }
        let txn = self.txn_begin(&keys);
        let before = t.clone();
        if t.totals_row {
            // 去掉：清掉汇总行，范围收回
            {
                let sh = self.wb.sheet_mut(si);
                for c in c1..=c2 {
                    sh.remove(r2, c);
                }
                if let Some(tb) = sh.tables.iter_mut().find(|x| x.name == table_name) {
                    tb.totals_row = false;
                    tb.range.2 = r2.saturating_sub(1);
                }
                sh.tables_dirty = true;
                sh.bump_display_style_revision();
                if let Some(f) = sh.filter.as_mut() {
                    if f.range.0 == r1 && f.range.1 == c1 {
                        f.range.2 = r2.saturating_sub(1);
                    }
                }
            }
            self.status = "已去掉汇总行".into();
        } else {
            let row = r2 + 1;
            let data_r1 = if t.header_row { r1 + 1 } else { r1 };
            {
                let sh = self.wb.sheet_mut(si);
                sh.set(
                    row,
                    c1,
                    sheetcore::model::Cell {
                        value: sheetcore::model::Value::Text("总计".into()),
                        formula: None,
                    },
                );
                let width = (c2 - c1 + 1) as usize;
                let mut fns = vec!["none".to_string(); width];
                for c in (c1 + 1)..=c2 {
                    let col_i = (c - c1) as usize;
                    let fn_name = t
                        .totals_fns
                        .get(col_i)
                        .filter(|s| !s.is_empty() && s.as_str() != "none")
                        .map(|s| s.as_str())
                        .unwrap_or("sum");
                    fns[col_i] = fn_name.to_string();
                    if let Some(code) = sheetcore::table::totals_fn_code(fn_name) {
                        let a = sheetcore::model::cell_name(data_r1, c);
                        let b = sheetcore::model::cell_name(r2, c);
                        sh.set(
                            row,
                            c,
                            sheetcore::model::Cell {
                                value: sheetcore::model::Value::Empty,
                                formula: Some(format!("=SUBTOTAL({code},{a}:{b})").into()),
                            },
                        );
                    }
                }
                if let Some(tb) = sh.tables.iter_mut().find(|x| x.name == table_name) {
                    tb.totals_row = true;
                    tb.range.2 = row;
                    tb.totals_fns = fns;
                }
                sh.tables_dirty = true;
                sh.bump_display_style_revision();
                if let Some(f) = sh.filter.as_mut() {
                    if f.range.0 == r1 && f.range.1 == c1 {
                        f.range.2 = r2;
                    }
                }
            }
            self.status = "已加汇总行（SUBTOTAL 109，忽略筛选掉的行）".into();
        }
        self.recalc_all_and_deps_adaptive();
        let deltas = sheetcore::undo::finish(txn, self.wb.sheet(si));
        if let Some(after) = self
            .wb
            .sheet(si)
            .tables
            .iter()
            .find(|tb| tb.name == table_name)
            .cloned()
        {
            self.record_table_edit("表格汇总行", deltas, Vec::new(), before, after, false);
        } else {
            self.doc_gen = self.doc_gen.wrapping_add(1);
            self.wb.dirty = true;
        }
    }

    /// 切换表格汇总行当前列的 SUBTOTAL 聚合函数（sum / average / count / countNums / max / min / stdDev / var / none）
    fn set_table_totals_fn(&mut self, fn_name: &str) {
        if self.edit_blocked() {
            return;
        }
        let Some(t) = self.table_at_sel() else {
            self.status = "请先将光标放在表格内".into();
            return;
        };
        if !t.totals_row {
            self.toggle_totals_row(&t.name);
        }
        let Some(t) = self.table_at_sel() else {
            return;
        };
        let (r1, c1, r2, c2) = t.range;
        let col = self.sel.1.clamp(c1, c2);
        let col_i = (col - c1) as usize;
        let data_r1 = if t.header_row { r1 + 1 } else { r1 };
        let data_r2 = r2.saturating_sub(1);
        if data_r2 < data_r1 {
            return;
        }
        let si = self.sheet_idx;
        if !self.write_preflight_on(si, &[(r2,col)], "更改表格汇总函数") { return; }
        if !sheetcore::table::TOTALS_FN_OPTIONS.iter().any(|(id,_)| *id == fn_name) {return;}
        let before = t.clone();
        let txn = self.txn_begin(&[(r2, col)]);
        {
            let sh = self.wb.sheet_mut(si);
            if fn_name == "none" {
                sh.remove(r2, col);
            } else if let Some(code) = sheetcore::table::totals_fn_code(fn_name) {
                let a = sheetcore::model::cell_name(data_r1, col);
                let b = sheetcore::model::cell_name(data_r2, col);
                sh.set(
                    r2,
                    col,
                    sheetcore::model::Cell {
                        value: sheetcore::model::Value::Empty,
                        formula: Some(format!("=SUBTOTAL({code},{a}:{b})").into()),
                    },
                );
            }
            if let Some(tb) = sh.tables.iter_mut().find(|x| x.name == t.name) {
                let width = (c2 - c1 + 1) as usize;
                if tb.totals_fns.len() < width {
                    tb.totals_fns.resize(width, "none".into());
                }
                tb.totals_fns[col_i] = fn_name.to_string();
            }
            sh.tables_dirty = true;
        }
        let after = self.wb.sheet(si).tables.iter().find(|tb| tb.name == before.name).cloned().unwrap();
        let deltas = sheetcore::undo::finish(txn, self.wb.sheet(si));
        self.record_table_edit("更改表格汇总函数", deltas, Vec::new(), before, after, false);
        self.recalc_all_and_deps_adaptive();
        let lbl = sheetcore::table::TOTALS_FN_OPTIONS
            .iter()
            .find(|(k, _)| *k == fn_name)
            .map(|(_, l)| *l)
            .unwrap_or(fn_name);
        self.status = format!("{} 列汇总行已切换为「{lbl}」", col_label(col));
    }

    /// 拖动选区移动（dr/dc 可正可负）：值、样式、批注、富文本、超链接一起搬
    fn move_selection_by(&mut self, dr: i64, dc: i64) {
        fill_ops::move_selection_by(self, dr, dc);
    }

    // An insert-and-move records its own combined structural history after this step.
    fn move_selection_with_history(&mut self, dr: i64, dc: i64, record_history: bool) -> bool {
        fill_ops::move_selection_with_history(self, dr, dc, record_history)
    }

    /// Shift+拖动：把选区「插」到目标位置（整行下移 / 整列右移），Excel 的 shift 拖放
    fn shift_insert_by(&mut self, dr: i64, dc: i64) {
        fill_ops::shift_insert_by(self, dr, dc);
    }

    /// Ctrl+拖动选区边框：复制到新位置（源保留）
    fn copy_selection_by(&mut self, dr: i64, dc: i64) {
        fill_ops::copy_selection_by(self, dr, dc);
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
        cell_edit_ops::apply_style(self, f);
    }

    /// 同上，但闭包能拿到格子坐标（画边框要用）
    fn apply_style_xy<F: Fn(&mut sheetcore::style::CellStyle, u32, u32)>(&mut self, f: F) -> bool {
        cell_edit_ops::apply_style_xy(self, f)
    }

    /// 只给选区外沿加边框（内部各格不重复画）
    fn outer_border(&mut self, style: u8, color: [u8; 3]) {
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
        &self,
        sheet_idx: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    ) {
        if let Some(net) = self.net.as_ref() {
            net.broadcast_style(sheet_idx, items);
        }
    }

    fn broadcast_net_merge(&self, sheet_idx: usize, rect: (u32, u32, u32, u32), on: bool) {
        if let Some(net) = self.net.as_ref() {
            net.broadcast_merge(sheet_idx, rect, on);
        }
    }

    fn queue_or_broadcast_style(
        &mut self,
        sheet_idx: usize,
        items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
    ) {
        SheetApp::queue_or_broadcast_style(self, sheet_idx, items);
    }

    fn queue_or_broadcast_merge(&mut self, sheet_idx: usize, rect: (u32, u32, u32, u32), on: bool) {
        SheetApp::queue_or_broadcast_merge(self, sheet_idx, rect, on);
    }

    fn sync_local_cell_ops_live(&mut self, sheet_idx: usize, cells: &[(u32, u32)]) {
        if let Some(peer) = self.doc.collab.peer.as_mut() {
            let live_net = self
                .net
                .as_ref()
                .filter(|n| n.is_live() && !self.doc.collab.room_lost);
            for &(r, c) in cells {
                let cell = self
                    .wb
                    .sheet(sheet_idx)
                    .get(r, c)
                    .map(|x| x.into_owned())
                    .unwrap_or_default();
                let op = peer.local_set(sheet_idx, r, c, &cell);
                if let Some(net) = live_net {
                    net.broadcast_op(op);
                }
            }
        }
    }

    fn broadcast_peer_cell_ops(&mut self, sheet_idx: usize, cells: &[(u32, u32)]) {
        if let (Some(peer), Some(net)) = (self.doc.collab.peer.as_mut(), self.net.as_ref()) {
            for &(r, c) in cells {
                let cell = self
                    .wb
                    .sheet(sheet_idx)
                    .get(r, c)
                    .map(|x| x.into_owned())
                    .unwrap_or_default();
                let op = peer.local_set(sheet_idx, r, c, &cell);
                net.broadcast_op(op);
            }
        }
    }

    fn record_deltas(&mut self, label: &str, deltas: Vec<sheetcore::undo::CellDelta>) {
        SheetApp::record_deltas(self, label, deltas);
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
    fn open_hyperlink(&mut self, link: &sheetcore::hyperlinks::Hyperlink) {
        small_dialogs::cell_sheet::open_hyperlink(self, link);
    }

    /// 插入/编辑超链接对话框（支持编辑预填、悬停提示 ScreenTip 与移除链接）
    fn hyperlink_dialog(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::hyperlink_dialog(self, ctx);
    }

    /// 关于窗口：版本、协作方式、常用快捷键、许可
    /// 把一个符号插进当前编辑框；没在编辑就先进入编辑、接在原内容后面
    fn insert_symbol(&mut self, ch: char) {
        if let Some(e) = self.editing.as_mut() {
            e.buf.push(ch);
            return;
        }
        let (r, c) = self.sel;
        let mut buf = self.format_cell_edit_text(r, c);
        buf.push(ch);
        self.editing = Some(EditState::new(buf));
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

    /// 按当前规则扫一遍：公式错误 / 数字存为文本 各自可以关掉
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
        if self.edit_blocked() {
            return;
        }
        if self.prot_denied(sheetcore::protection::ProtOp::FormatRows, "隐藏或取消隐藏行") {
            return;
        }
        let si = self.sheet_idx;
        let was_shared_only = self.only_shared_cell_edits();
        if hide {
            if r1 == 0 && r2 >= 1_048_575 {
                self.status = "不能隐藏工作表中的所有行".into();
                return;
            }
            let prev_len = self.wb.sheet(si).hidden_rows_user.len();
            let mut candidate = self.wb.sheet(si).hidden_rows_user.clone();
            candidate.insert_range(r1, r2);
            if candidate.len() >= 1_048_576 {
                self.status = "不能隐藏工作表中的所有行".into();
                return;
            }
            if candidate.len() == prev_len {
                self.status = "所选行已处于隐藏状态".into();
                return;
            }
            let mut diffs = Vec::new();
            if r2.saturating_sub(r1) <= 200_000 {
                let cur = &self.wb.sheet(si).hidden_rows_user;
                for r in r1..=r2 {
                    if !cur.contains(&r) {
                        diffs.push((r, false, true));
                    }
                }
            }
            if self.net.is_some() && (diffs.len() > 100_000 || r2.saturating_sub(r1) >= 200_000) {
                self.status = "协作模式下单次最多隐藏 100,000 行，请缩小选区后分批操作".into();
                return;
            }
            let layout_ok_before = {
                let sh = self.wb.sheet(si);
                !sh.layout_dirty || self.sheet_layout_is_synced(sh)
            };
            {
                let sh = self.wb.sheet_mut(si);
                sh.hidden_rows_user = candidate;
                sh.layout_dirty = true;
            }
            if let Some(net) = self.net.as_ref() {
                if !diffs.is_empty() {
                    let synced = net.broadcast_sheet_meta(
                        si,
                        sheetcore::sync::SheetMetaKind::HiddenRows(
                            diffs.iter().map(|&(r, _, _)| (r, true)).collect(),
                        ),
                    );
                    self.mark_sheet_layout_synced(si, synced && layout_ok_before);
                }
            }
            if !diffs.is_empty() {
                self.commit_meta_tx(
                    "隐藏行",
                    (si, self.sel.0, self.sel.1),
                    sheetcore::undo::MetaEdit {
                        sheet: si,
                        hidden_rows_user: diffs,
                        ..Default::default()
                    },
                    sheetcore::tx::RecalcScope::None,
                    false,
                    Vec::new(),
                );
            } else {
                self.wb.dirty = true;
                self.doc_gen = self.doc_gen.wrapping_add(1);
                self.tasks.last_edit = Some(std::time::Instant::now());
            }
            if was_shared_only && self.is_delegated_collab_client() {
                self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
            }
            self.status = format!("已隐藏 {} 行", r2 - r1 + 1);
        } else {
            let layout_ok_before = {
                let sh = self.wb.sheet(si);
                !sh.layout_dirty || self.sheet_layout_is_synced(sh)
            };
            let (removed_rows, restored_heights, fallback_h, total) = {
                let sh = self.wb.sheet_mut(si);
                let fallback_h = if sh.rows.default_size() > 0.0 {
                    sh.rows.default_size()
                } else {
                    sheetcore::layout::DEFAULT_ROW_H
                };
                let count_in = |lo: u32, hi: u32, sh: &sheetcore::Sheet| -> (usize, usize) {
                    let mut hid_n = 0usize;
                    for &(a, b) in sh.hidden_rows_user.intervals() {
                        if b < lo {
                            continue;
                        }
                        if a > hi {
                            break;
                        }
                        hid_n += (b.min(hi) - a.max(lo)) as usize + 1;
                    }
                    let mut zero_n = 0usize;
                    for sp in sh.rows.spans() {
                        if sp.size > 0.0 || sp.end < lo {
                            continue;
                        }
                        if sp.start > hi {
                            break;
                        }
                        let s = sp.start.max(lo);
                        let e = sp.end.min(hi);
                        for (c_lo, c_hi) in sh.hidden_rows.complement_in(s, e) {
                            zero_n += (c_hi - c_lo) as usize + 1;
                        }
                    }
                    (hid_n, zero_n)
                };
                let mut ranges: Vec<(u32, u32)> = Vec::new();
                let (h0, z0) = count_in(r1, r2, sh);
                if h0 > 0 || z0 > 0 {
                    ranges.push((r1, r2));
                } else {
                    let is_manual_or_zero = |r: u32| -> bool {
                        sh.hidden_rows_user.contains(&r)
                            || (sh.rows.size(r) <= 0.0 && !sh.hidden_rows.contains(&r))
                    };
                    let mut rr = r1;
                    while rr > 0 && is_manual_or_zero(rr - 1) {
                        rr -= 1;
                    }
                    if rr < r1 {
                        ranges.push((rr, r1 - 1));
                    }
                    let mut rr2 = r2;
                    while rr2 < 1_048_575 && is_manual_or_zero(rr2 + 1) {
                        rr2 += 1;
                    }
                    if rr2 > r2 {
                        ranges.push((r2 + 1, rr2));
                    }
                }
                let mut total_hid = 0usize;
                let mut total_zero = 0usize;
                for &(lo, hi) in &ranges {
                    let (h, z) = count_in(lo, hi, sh);
                    total_hid += h;
                    total_zero += z;
                }
                if total_hid == 0 && total_zero == 0 {
                    self.status = "所选区域没有隐藏行".into();
                    return;
                }
                let est_total = total_hid.saturating_add(total_zero);
                if self.net.is_some() && est_total > 100_000 {
                    self.status = "协作模式下单次最多取消隐藏 100,000 行，请缩小选区后分批操作".into();
                    return;
                }
                let mut hid_rows: Vec<u32> = Vec::new();
                let mut zero_rows: Vec<u32> = Vec::new();
                let track_detail = est_total <= 200_000;
                for &(lo, hi) in &ranges {
                    if track_detail {
                        for &(a, b) in sh.hidden_rows_user.intervals() {
                            if b < lo {
                                continue;
                            }
                            if a > hi {
                                break;
                            }
                            hid_rows.extend(a.max(lo)..=b.min(hi));
                        }
                    }
                    for sp in sh.rows.spans() {
                        if sp.size > 0.0 || sp.end < lo {
                            continue;
                        }
                        if sp.start > hi {
                            break;
                        }
                        let s = sp.start.max(lo);
                        let e = sp.end.min(hi);
                        for (c_lo, c_hi) in sh.hidden_rows.complement_in(s, e) {
                            zero_rows.extend(c_lo..=c_hi);
                        }
                    }
                }
                for &(lo, hi) in &ranges {
                    sh.hidden_rows_user.remove_range(lo, hi);
                }
                zero_rows.sort_unstable();
                zero_rows.dedup();
                let mut restored_heights: Vec<(u32, Option<f32>, Option<f32>)> = Vec::new();
                for &r in &zero_rows {
                    let cur = sh.rows.size(r);
                    if cur <= 0.0 {
                        restored_heights.push((r, Some(cur), Some(fallback_h)));
                    }
                }
                if !restored_heights.is_empty() {
                    sh.rows
                        .set_many(restored_heights.iter().map(|&(r, _, _)| (r, fallback_h)));
                }
                sh.layout_dirty = true;
                let total = if track_detail {
                    let mut uniq: Vec<u32> =
                        hid_rows.iter().copied().chain(zero_rows.iter().copied()).collect();
                    uniq.sort_unstable();
                    uniq.dedup();
                    uniq.len()
                } else {
                    total_hid.max(total_zero)
                };
                (hid_rows, restored_heights, fallback_h, total)
            };
            if let Some(net) = self.net.as_ref() {
                let mut synced = layout_ok_before;
                if !removed_rows.is_empty() {
                    synced &= net.broadcast_sheet_meta(
                        si,
                        sheetcore::sync::SheetMetaKind::HiddenRows(
                            removed_rows.iter().map(|&r| (r, false)).collect(),
                        ),
                    );
                }
                if !restored_heights.is_empty() {
                    synced &= net.broadcast_sheet_meta(
                        si,
                        sheetcore::sync::SheetMetaKind::RowHeights(
                            restored_heights.iter().map(|&(r, _, _)| (r, fallback_h)).collect(),
                        ),
                    );
                }
                self.mark_sheet_layout_synced(si, synced);
            }
            if total <= 200_000 && (!removed_rows.is_empty() || !restored_heights.is_empty()) {
                self.commit_meta_tx(
                    "取消隐藏行",
                    (si, self.sel.0, self.sel.1),
                    sheetcore::undo::MetaEdit {
                        sheet: si,
                        hidden_rows_user: removed_rows.into_iter().map(|r| (r, true, false)).collect(),
                        row_heights: restored_heights,
                        ..Default::default()
                    },
                    sheetcore::tx::RecalcScope::None,
                    false,
                    Vec::new(),
                );
            } else {
                self.wb.dirty = true;
                self.doc_gen = self.doc_gen.wrapping_add(1);
                self.tasks.last_edit = Some(std::time::Instant::now());
            }
            if was_shared_only && self.is_delegated_collab_client() {
                self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
            }
            self.status = format!("已取消隐藏 {total} 行");
        }
    }

    /// 可撤销的隐藏 / 取消隐藏列（记录 `MetaEdit`，支持 Ctrl+Z 恢复并实时协同同步）
    fn set_cols_hidden_undoable(&mut self, c1: u32, c2: u32, hide: bool) {
        if self.edit_blocked() {
            return;
        }
        if self.prot_denied(sheetcore::protection::ProtOp::FormatColumns, "隐藏或取消隐藏列") {
            return;
        }
        let si = self.sheet_idx;
        let was_shared_only = self.only_shared_cell_edits();
        if hide {
            if c1 == 0 && c2 >= 16_383 {
                self.status = "不能隐藏工作表中的所有列".into();
                return;
            }
            let prev_len = self.wb.sheet(si).hidden_cols.len();
            let mut candidate = self.wb.sheet(si).hidden_cols.clone();
            candidate.insert_range(c1, c2);
            if candidate.len() >= 16_384 {
                self.status = "不能隐藏工作表中的所有列".into();
                return;
            }
            if candidate.len() == prev_len {
                self.status = "所选列已处于隐藏状态".into();
                return;
            }
            let mut diffs = Vec::new();
            {
                let cur = &self.wb.sheet(si).hidden_cols;
                for c in c1..=c2 {
                    if !cur.contains(&c) {
                        diffs.push((c, false, true));
                    }
                }
            }
            let layout_ok_before = {
                let sh = self.wb.sheet(si);
                !sh.layout_dirty || self.sheet_layout_is_synced(sh)
            };
            {
                let sh = self.wb.sheet_mut(si);
                sh.hidden_cols = candidate;
                sh.layout_dirty = true;
            }
            if let Some(net) = self.net.as_ref() {
                if !diffs.is_empty() {
                    let synced = net.broadcast_sheet_meta(
                        si,
                        sheetcore::sync::SheetMetaKind::HiddenCols(
                            diffs.iter().map(|&(c, _, _)| (c, true)).collect(),
                        ),
                    );
                    self.mark_sheet_layout_synced(si, synced && layout_ok_before);
                }
            }
            if !diffs.is_empty() {
                self.commit_meta_tx(
                    "隐藏列",
                    (si, self.sel.0, self.sel.1),
                    sheetcore::undo::MetaEdit {
                        sheet: si,
                        hidden_cols: diffs,
                        ..Default::default()
                    },
                    sheetcore::tx::RecalcScope::None,
                    false,
                    Vec::new(),
                );
            } else {
                self.wb.dirty = true;
                self.doc_gen = self.doc_gen.wrapping_add(1);
                self.tasks.last_edit = Some(std::time::Instant::now());
            }
            if was_shared_only && self.is_delegated_collab_client() {
                self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
            }
            self.status = format!("已隐藏 {} 列", c2 - c1 + 1);
        } else {
            let layout_ok_before = {
                let sh = self.wb.sheet(si);
                !sh.layout_dirty || self.sheet_layout_is_synced(sh)
            };
            let (removed_cols, restored_widths, fallback_w, total) = {
                let sh = self.wb.sheet_mut(si);
                let fallback_w = if sh.cols.default_size() > 0.0 {
                    sh.cols.default_size()
                } else {
                    sheetcore::layout::DEFAULT_COL_W
                };
                let collect_in = |lo: u32, hi: u32, sh: &sheetcore::Sheet| -> (Vec<u32>, Vec<u32>) {
                    let mut hid = Vec::new();
                    for &(a, b) in sh.hidden_cols.intervals() {
                        if b < lo {
                            continue;
                        }
                        if a > hi {
                            break;
                        }
                        hid.extend(a.max(lo)..=b.min(hi));
                    }
                    let mut zeros = Vec::new();
                    for sp in sh.cols.spans() {
                        if sp.size > 0.0 || sp.end < lo {
                            continue;
                        }
                        if sp.start > hi {
                            break;
                        }
                        zeros.extend(sp.start.max(lo)..=sp.end.min(hi));
                    }
                    (hid, zeros)
                };
                let (mut hid_cols, mut zero_cols) = collect_in(c1, c2, sh);
                if hid_cols.is_empty() && zero_cols.is_empty() {
                    let is_hidden_or_zero =
                        |c: u32| -> bool { sh.hidden_cols.contains(&c) || sh.cols.size(c) <= 0.0 };
                    let mut cc = c1;
                    while cc > 0 && is_hidden_or_zero(cc - 1) {
                        cc -= 1;
                    }
                    if cc < c1 {
                        let (h, z) = collect_in(cc, c1 - 1, sh);
                        hid_cols.extend(h);
                        zero_cols.extend(z);
                    }
                    let mut cc2 = c2;
                    while cc2 < 16_383 && is_hidden_or_zero(cc2 + 1) {
                        cc2 += 1;
                    }
                    if cc2 > c2 {
                        let (h, z) = collect_in(c2 + 1, cc2, sh);
                        hid_cols.extend(h);
                        zero_cols.extend(z);
                    }
                }
                if hid_cols.is_empty() && zero_cols.is_empty() {
                    self.status = "所选区域没有隐藏列".into();
                    return;
                }
                let mut all_unhidden: Vec<u32> =
                    hid_cols.iter().copied().chain(zero_cols.iter().copied()).collect();
                all_unhidden.sort_unstable();
                all_unhidden.dedup();
                for &(lo, hi) in &[(c1, c2)] {
                    sh.hidden_cols.remove_range(lo, hi);
                }
                if hid_cols.iter().any(|&c| c < c1 || c > c2) {
                    let lo = hid_cols.iter().copied().min().unwrap_or(c1);
                    let hi = hid_cols.iter().copied().max().unwrap_or(c2);
                    sh.hidden_cols.remove_range(lo, hi);
                }
                let mut restored_widths: Vec<(u32, Option<f32>, Option<f32>)> = Vec::new();
                for &c in &all_unhidden {
                    let cur = sh.cols.size(c);
                    if cur <= 0.0 {
                        restored_widths.push((c, Some(cur), Some(fallback_w)));
                    }
                }
                if !restored_widths.is_empty() {
                    sh.cols
                        .set_many(restored_widths.iter().map(|&(c, _, _)| (c, fallback_w)));
                }
                sh.layout_dirty = true;
                (hid_cols, restored_widths, fallback_w, all_unhidden.len())
            };
            if let Some(net) = self.net.as_ref() {
                let mut synced = layout_ok_before;
                if !removed_cols.is_empty() {
                    synced &= net.broadcast_sheet_meta(
                        si,
                        sheetcore::sync::SheetMetaKind::HiddenCols(
                            removed_cols.iter().map(|&c| (c, false)).collect(),
                        ),
                    );
                }
                if !restored_widths.is_empty() {
                    synced &= net.broadcast_sheet_meta(
                        si,
                        sheetcore::sync::SheetMetaKind::ColWidths(
                            restored_widths.iter().map(|&(c, _, _)| (c, fallback_w)).collect(),
                        ),
                    );
                }
                self.mark_sheet_layout_synced(si, synced);
            }
            self.commit_meta_tx(
                "取消隐藏列",
                (si, self.sel.0, self.sel.1),
                sheetcore::undo::MetaEdit {
                    sheet: si,
                    hidden_cols: removed_cols.into_iter().map(|c| (c, true, false)).collect(),
                    col_widths: restored_widths,
                    ..Default::default()
                },
                sheetcore::tx::RecalcScope::None,
                false,
                Vec::new(),
            );
            if was_shared_only && self.is_delegated_collab_client() {
                self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
            }
            self.status = format!("已取消隐藏 {total} 列");
        }
    }

    /// 双击表头隐藏双线标记：一键展开该隐藏区间内的所有手动隐藏/零尺寸行列（筛选隐藏行保持不变并给出明确提示）。
    pub(crate) fn unhide_header_gap(&mut self, columns: bool, start: u32, end: u32) {
        if start > end {
            return;
        }
        if columns {
            self.set_cols_hidden_undoable(start, end, false);
        } else {
            let si = self.sheet_idx;
            let has_manual_or_zero = {
                let sh = self.wb.sheet(si);
                sh.hidden_rows_user.intersects_range(start, end)
                    || axis_has_zero_in_range(&sh.rows, start, end)
            };
            if !has_manual_or_zero {
                if self.wb.sheet(si).hidden_rows.intersects_range(start, end) {
                    self.status = "这些行由筛选隐藏，请通过筛选按钮恢复".into();
                }
                return;
            }
            self.set_rows_hidden_undoable(start, end, false);
        }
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

    /// 错误检查选项：背景检查开关、标记颜色、两条规则的开关（Excel「错误检查选项」那一页）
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
        let len = self.wb.sheets.len();
        if from >= len || target > len || from == target || from + 1 == target {
            return false;
        }
        if !self.can_change_sheets() {
            return false;
        }
        let prev_focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let mut dest = if target > from { target - 1 } else { target };
        dest = dest.min(len - 1);
        if dest == from {
            return false;
        }
        let intent = sheetcore::tx::TxIntent::from_sheet_tab(
            sheetcore::tx::SheetTabIntent::Move { from, to: dest },
        );
        if self.execute_local_tx(intent, None, prev_focus).is_err() {
            return false;
        }
        self.status = format!(
            "已移动「{}」到第 {} 位（可 Ctrl+Z 撤销）",
            self.wb.sheet(dest).name,
            dest + 1
        );
        true
    }

    /// UI-16：复制工作表到指定插入位置（0..=len，len 为末尾），可 Ctrl+Z 撤销。
    fn copy_sheet_to(&mut self, from: usize, target: usize) -> bool {
        let len = self.wb.sheets.len();
        if from >= len {
            return false;
        }
        if !self.can_change_sheets() {
            return false;
        }
        let prev_focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let mut copy = self.wb.sheets[from].clone();
        let base = copy.name.clone();
        let mut n = 2;
        let suffix = format!(" ({n})");
        let mut name = format!(
            "{}{suffix}",
            base.chars().take(31usize.saturating_sub(suffix.chars().count())).collect::<String>()
        );
        while self.wb.sheets.iter().any(|s| s.name.eq_ignore_ascii_case(&name)) {
            n += 1;
            let suffix = format!(" ({n})");
            name = format!(
                "{}{suffix}",
                base.chars().take(31usize.saturating_sub(suffix.chars().count())).collect::<String>()
            );
        }
        copy.name = name.clone();
        Self::prepare_cloned_sheet_objects(&self.wb, &mut copy, &base);
        copy.hidden = false;
        copy.very_hidden = false;
        let at = target.min(self.wb.sheets.len());
        let intent = sheetcore::tx::TxIntent::from_sheet_tab(
            sheetcore::tx::SheetTabIntent::Insert {
                index: at,
                sheet: copy,
            },
        );
        if self
            .execute_local_tx(intent, Some("复制工作表".into()), prev_focus)
            .is_err()
        {
            self.status = "复制工作表失败：名称无效或已存在".into();
            return false;
        }
        self.status = format!("已复制为「{name}」（可 Ctrl+Z 撤销）");
        true
    }

    /// 跨工作簿移动或复制工作表（目标可为另一个已打开标签或新建工作簿；完整重映射样式并克隆图表/表格）
    fn transfer_sheet_to_workbook(
        &mut self,
        from: usize,
        target_doc: usize,
        copy: bool,
    ) -> bool {
        if from >= self.wb.sheets.len() {
            return false;
        }
        if !copy {
            if self.wb.sheets.len() <= 1 {
                self.status = "无法移出最后一张工作表（至少保留一张，或勾选「建立副本」）".into();
                return false;
            }
            if !self.can_change_sheets() {
                return false;
            }
        }
        let src_sheet = self.wb.sheets[from].clone();
        let src_styles = self.wb.styles.clone();
        let orig_name = src_sheet.name.clone();
        let clone_into = |dst_wb: &mut Workbook| -> String {
            let mut sh = src_sheet.clone();
            let mut style_map: HashMap<u16, u16> = HashMap::new();
            let mut map_sid = |styles: &mut sheetcore::style::StyleTable, sid: u16| -> u16 {
                if sid == 0 {
                    return 0;
                }
                *style_map
                    .entry(sid)
                    .or_insert_with(|| styles.copy_from(&src_styles, sid))
            };
            let cell_styles: Vec<(sheetcore::CellRef, u16)> = sh
                .styles
                .iter()
                .map(|(k, &sid)| (k, map_sid(&mut dst_wb.styles, sid)))
                .collect();
            sh.styles = Default::default();
            for (k, sid) in cell_styles {
                if sid != 0 {
                    sh.styles.insert(k, sid);
                }
            }
            let row_st: Vec<(u32, u16)> = sh
                .row_styles
                .iter()
                .map(|(&r, &sid)| (r, map_sid(&mut dst_wb.styles, sid)))
                .collect();
            sh.row_styles.clear();
            for (r, sid) in row_st {
                if sid != 0 {
                    sh.row_styles.insert(r, sid);
                }
            }
            let col_st: Vec<(u32, u16)> = sh
                .col_styles
                .iter()
                .map(|(&c, &sid)| (c, map_sid(&mut dst_wb.styles, sid)))
                .collect();
            sh.col_styles.clear();
            for (c, sid) in col_st {
                if sid != 0 {
                    sh.col_styles.insert(c, sid);
                }
            }
            let mut name = orig_name.clone();
            let mut n = 2usize;
            while dst_wb.sheets.iter().any(|s| s.name.eq_ignore_ascii_case(&name)) {
                let suffix = format!(" ({n})");
                name = format!(
                    "{}{suffix}",
                    orig_name
                        .chars()
                        .take(31usize.saturating_sub(suffix.chars().count()))
                        .collect::<String>()
                );
                n += 1;
            }
            sh.name = name.clone();
            Self::prepare_cloned_sheet_objects(dst_wb, &mut sh, &orig_name);
            sh.hidden = false;
            sh.very_hidden = false;
            let idx = dst_wb.sheets.len();
            sheetcore::sheet_ops::insert_sheet(dst_wb, idx, sh);
            name
        };

        if target_doc == usize::MAX {
            // 移入新工作簿
            let mut new_wb = Workbook::new_blank();
            new_wb.sheets.clear();
            let placed = clone_into(&mut new_wb);
            new_wb.dirty = true;
            if !copy {
                self.delete_sheet(from);
            }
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
            self.status = format!("已将「{placed}」{}到新工作簿", if copy { "复制" } else { "移动" });
            return true;
        }
        if target_doc >= self.workspace.tabs.len() || target_doc == self.workspace.active_tab {
            return false;
        }
        if let TabSlot::Parked(doc) = &mut self.workspace.tabs[target_doc] {
            if doc.core.wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
                self.status = format!("目标工作簿「{}」结构已受保护，无法写入工作表", doc.title);
                return false;
            }
            let placed = clone_into(&mut doc.core.wb);
            doc.core.wb.dirty = true;
            doc.state.calc.deps_built = false;
            doc.core.doc_gen = doc.core.doc_gen.wrapping_add(1);
            let dst_title = doc.title.clone();
            if !copy {
                self.delete_sheet(from);
            }
            self.status = format!(
                "已将「{placed}」{}到「{dst_title}」",
                if copy { "复制" } else { "移动" }
            );
            return true;
        }
        false
    }

    /// UI-16：移动或复制工作表的对话框（支持当前工作簿、其他已打开工作簿及新工作簿）。
    fn sheet_move_window(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::sheet_move_window(self, ctx);
    }

    /// 标签栏和列表共用的单选行为。公式编辑与向导拾取保留原位置以便跨表取引用。
    fn activate_sheet_tab(&mut self, idx: usize) -> bool {
        if self.wb.sheets.get(idx).is_none_or(|sheet| sheet.hidden) {
            return false;
        }
        if self.editor.wiz_pick.is_some() {
            if idx != self.sheet_idx {
                self.remember_sheet_view();
                self.load_sheet_view(idx);
            }
            return true;
        }
        if self.editing.as_ref().is_some_and(|ed| ed.buf.starts_with('=')) {
            return self.switch_sheet_for_ref(idx);
        }
        if !self.finish_pending_edit() || !self.switch_sheet_view(idx) {
            return false;
        }
        if !self.interaction.selected_sheets.contains(&idx) {
            self.interaction.selected_sheets.clear();
        }
        true
    }

    /// UI-16：工作表列表的搜索过滤（隐藏表不参与）。
    fn sheet_list_matches(&self, query: &str) -> Vec<usize> {
        let q = query.trim().to_lowercase();
        self.wb
            .sheets
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.hidden)
            .filter(|(_, s)| q.is_empty() || s.name.to_lowercase().contains(&q))
            .map(|(i, _)| i)
            .collect()
    }

    /// UI-16：工作表列表，带搜索定位；大量工作表时不用横向找标签。
    fn sheet_list_window(&mut self, ctx: &egui::Context) {
        small_dialogs::cell_sheet::sheet_list_window(self, ctx);
    }

    /// 隐藏当前工作表（至少留一张可见）
    fn hide_current_sheet(&mut self) {
        if !self.can_change_sheets() {
            return;
        }
        // 隐藏会切表，必须先提交正在编辑的内容；验证拒绝时保留原表、编辑文本、选区。
        if !self.finish_pending_edit() {
            return;
        }
        let visible = self.wb.sheets.iter().filter(|s| !s.is_hidden()).count();
        if visible <= 1 {
            self.status = "至少要留一张可见的工作表".into();
            return;
        }
        let i = self.sheet_idx;
        let name = self.wb.sheet(i).name.clone();
        self.remember_sheet_view();
        let sh = self.wb.sheet_mut(i);
        sh.set_visibility(sheetcore::model::SheetVisibility::Hidden);
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        if let Some(net) = self.net.as_ref() {
            net.broadcast_sheet_meta(
                i,
                sheetcore::sync::SheetMetaKind::SheetTab(
                    sheetcore::sync::SheetTabSync::Visibility {
                        name: name.clone(),
                        hidden: true,
                        very_hidden: false,
                    },
                ),
            );
        }
        // 切到下一张可见表，走统一入口（提交/清格式刷/加载视图）。
        if let Some(next) = self
            .wb
            .sheets
            .iter()
            .enumerate()
            .position(|(k, s)| k != i && !s.is_hidden())
        {
            let _ = self.switch_sheet_view(next);
        }
        self.status = format!("已隐藏「{name}」；视图 → 取消隐藏 可以恢复");
    }

    // ---------------------------------------------------------------- 辅助功能 / 批注导航

    fn a11y_scan(&mut self) {
        small_dialogs::review_security::a11y_scan(self);
    }

    fn a11y_window(&mut self, ctx: &egui::Context) {
        small_dialogs::review_security::a11y_window(self, ctx);
    }

    fn broadcast_note_meta(
        &self,
        sheet: usize,
        r: u32,
        c: u32,
        note: Option<&sheetcore::notes::Note>,
    ) -> bool {
        let Some(net) = self.net.as_ref() else { return true };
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
        net.broadcast_sheet_meta(sheet, kind)
    }

    #[cfg(test)]
    fn broadcast_thread_meta(
        &self,
        sheet: usize,
        r: u32,
        c: u32,
        thread: Option<&sheetcore::notes::ThreadedComment>,
    ) -> bool {
        let Some(net) = self.net.as_ref() else { return true };
        net.broadcast_sheet_meta(
            sheet,
            sheetcore::sync::SheetMetaKind::Thread {
                row: r,
                col: c,
                thread: thread.cloned(),
            },
        )
    }

    fn broadcast_thread_reply_meta(
        &self,
        sheet: usize,
        r: u32,
        c: u32,
        seed_root: Option<sheetcore::notes::ThreadEntry>,
        entry: sheetcore::notes::ThreadEntry,
    ) -> bool {
        let Some(net) = self.net.as_ref() else { return true };
        net.broadcast_sheet_meta(
            sheet,
            sheetcore::sync::SheetMetaKind::ThreadReply {
                row: r,
                col: c,
                seed_root,
                entry,
            },
        )
    }

    fn broadcast_thread_resolve_meta(
        &self,
        sheet: usize,
        r: u32,
        c: u32,
        seed_root: Option<sheetcore::notes::ThreadEntry>,
        resolved: bool,
    ) -> bool {
        let Some(net) = self.net.as_ref() else { return true };
        net.broadcast_sheet_meta(
            sheet,
            sheetcore::sync::SheetMetaKind::ThreadResolve {
                row: r,
                col: c,
                seed_root,
                resolved,
            },
        )
    }

    pub(crate) fn broadcast_note_undo_edit(&self, edit: &sheetcore::undo::NoteUndoEdit) {
        let Some(net) = self.net.as_ref() else { return };
        for (sheet, kind) in edit.to_meta_sync(true) {
            net.broadcast_sheet_meta(sheet, kind);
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
        if !self.write_preflight(&gate, label) {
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
        let rects = self.sel_rects();
        let sh = self.wb.sheet(self.sheet_idx);
        let mut out: Vec<sheetcore::model::CellRef> = sh
            .notes
            .keys()
            .chain(sh.threads.keys())
            .copied()
            .filter(|k| {
                if rects
                    .iter()
                    .any(|&(r1, c1, r2, c2)| k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2)
                {
                    return true;
                }
                if let Some((mr1, mc1, mr2, mc2)) = sh.merge_at(k.row, k.col) {
                    if (k.row, k.col) == (mr1, mc1) {
                        return rects
                            .iter()
                            .any(|&(r1, c1, r2, c2)| mr1 <= r2 && mr2 >= r1 && mc1 <= c2 && mc2 >= c1);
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
        !self.comment_keys_in_sel().is_empty()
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
        let rects = self.sel_rects();
        if self.caches.cf_inputs.merges.matches(sh) {
            return rects
                .iter()
                .any(|&(sr1, sc1, sr2, sc2)| self.caches.cf_inputs.merges.has_overlap(sr1, sc1, sr2, sc2));
        }
        sh.merges.iter().any(|&(mr1, mc1, mr2, mc2)| {
            rects
                .iter()
                .any(|&(sr1, sc1, sr2, sc2)| mr1 <= sr2 && mr2 >= sr1 && mc1 <= sc2 && mc2 >= sc1)
        })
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
        if self.edit_blocked() {
            return;
        }
        if self.editing.is_some() && !self.finish_pending_edit() {
            return;
        }
        let (r, c) = self.note_anchor(self.sel.0, self.sel.1);
        if !self.write_preflight(&[(r, c)], "编辑批注") {
            return;
        }
        let key = sheetcore::model::CellRef::new(r, c);
        let sh = self.wb.sheet(self.sheet_idx);
        let cur = sh
            .threads
            .get(&key)
            .and_then(|tc| tc.entries.first().map(|e| e.text.clone()))
            .or_else(|| sh.notes.get(&key).map(|n| n.text.clone()))
            .unwrap_or_default();
        self.dialogs.note.note_edit = Some((r, c, cur));
        self.dialogs.note.note_edit_sheet = self.sheet_idx;
        self.dialogs.note.note_edit_anchor = anchor;
        self.dialogs.note.note_editor_ui.reset();
        self.dialogs.note.note_reply_buf.clear();
        self.dialogs.note.note_focus_requested = true;
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    }

    /// 上一条/下一条批注：按行列排序在当前表里找（涵盖传统批注与线程批注）
    fn note_step(&mut self, forward: bool) {
        let keys = self.sheet_comment_keys(self.sheet_idx);
        if keys.is_empty() {
            self.status = "当前表没有批注".into();
            return;
        }
        let cur = self.note_anchor(self.sel.0, self.sel.1);
        let target = if forward {
            keys.iter()
                .find(|k| **k > cur)
                .copied()
                .unwrap_or(keys[0])
        } else {
            keys.iter()
                .rev()
                .find(|k| **k < cur)
                .copied()
                .unwrap_or(*keys.last().unwrap())
        };
        self.sel = target;
        self.sel_end = target;
        self.ensure_visible();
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
            if self.app.show_all_comments {
                self.app.show_all_comments = false;
                let sid = self.wb.sheet(si).identity;
                self.doc.comments.pinned_comments.remove(&(sid, key));
                self.status = format!("已关闭全部显示并隐藏批注 {}", cell_name(r, c));
            } else {
                self.toggle_pin_comment(si, r, c);
            }
        } else {
            let keys = self.sheet_comment_keys(si);
            if keys.is_empty() {
                self.status = "当前表没有批注".into();
                return;
            }
            let t = keys[0];
            self.sel = t;
            self.sel_end = t;
            self.ensure_visible();
            let sid = self.wb.sheet(si).identity;
            self.doc.comments.pinned_comments.insert((sid, sheetcore::model::CellRef::new(t.0, t.1)));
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
        let Some(raw_rect) = Self::parse_rect(range) else {
            return Err(format!("区域「{range}」看不懂，写成 A1:B13 或 A1:A13"));
        };
        let Some((r1, c1, r2, c2)) = self.clamp_rect_to_used(raw_rect) else {
            return Err("选区内没有数据".into());
        };
        // 若选区有 >=2 列且第一列是日期/递增序号轴，则第一列作时间轴、第二列作数值列；否则取第一个数值列
        let sh_src = self.wb.sheet(self.sheet_idx);
        let mut date_col: Option<u32> = None;
        let mut val_col: Option<u32> = None;
        let mut num_cols: Vec<u32> = Vec::new();
        for c in c1..=c2 {
            let n = (r1..=r2)
                .filter(|r| matches!(sh_src.value(*r, c), Value::Number(_)))
                .count();
            if n >= 2 {
                num_cols.push(c);
            }
        }
        if num_cols.len() >= 2 {
            let c0 = num_cols[0];
            let looks_date = (r1..=r2).any(|r| {
                matches!(sh_src.value(r, c0), Value::Number(_))
                    && sheetcore::style::is_date_format(&self.wb.styles.get(sh_src.style_of(r, c0)).format)
            });
            if looks_date {
                date_col = Some(c0);
                val_col = Some(num_cols[1]);
            } else {
                date_col = Some(c0);
                val_col = Some(num_cols[1]);
            }
        } else if let Some(&c) = num_cols.first() {
            val_col = Some(c);
        }
        let Some(vc) = val_col else {
            return Err("选区内没有至少两个数字的列".into());
        };
        let mut xs: Vec<f64> = Vec::new();
        let mut ys: Vec<f64> = Vec::new();
        let mut date_fmt: Option<String> = None;
        for r in r1..=r2 {
            if let Value::Number(y) = sh_src.value(r, vc) {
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
        let conf = (confidence_pct.clamp(50, 99) as f64) / 100.0;
        let forced_season = (season_len >= 2).then_some(season_len);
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

        // 新建工作表
        let mut name = "预测".to_string();
        let mut k = 2;
        while self.wb.sheets.iter().any(|s| s.name == name) {
            name = format!("预测{k}");
            k += 1;
        }
        let mut sh = sheetcore::Sheet::new(name.clone());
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
        for i in 0..ys.len() {
            let r = i as u32 + 1;
            sh.set(r, 0, Cell { value: Value::Number(xs[i]), formula: None });
            if let Some(sid) = date_sid {
                sh.set_style(r, 0, sid);
            }
            sh.set(r, 1, Cell { value: Value::Number(ys[i]), formula: None });
            sh.set(r, 2, Cell { value: Value::Number(ets.fitted[i]), formula: None });
        }
        let n = ys.len() as u32;
        for k in 0..ets.future.len() {
            let r = n + 1 + k as u32;
            sh.set(r, 0, Cell { value: Value::Number(last_x + x_step * (k as f64 + 1.0)), formula: None });
            if let Some(sid) = date_sid {
                sh.set_style(r, 0, sid);
            }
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
        self.wb.sheets.push(sh);
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        let idx = self.wb.sheets.len() - 1;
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
        if self.net.is_some() {
            return Err("分类汇总会插入多行并更新全簿引用。请先断开协作再执行。".into());
        }
        if self.rect_overlaps_any_pivot(self.sheet_idx, rect) {
            return Err("不能在数据透视表区域内执行分类汇总".into());
        }
        if !self.write_preflight_op(&[], "分类汇总", sheetcore::protection::ProtOp::InsertRows) {
            return Err(self.status.clone());
        }
        let idx = self.sheet_idx;
        let earliest = sheetcore::structural::Structural::InsertRows { at: rect.0 + 1, n: 1 };
        let before = sheetcore::undo::snapshot_structure(&self.wb, idx, &earliest);
        let rep = sheetcore::subtotal::try_subtotal_workbook_opts(
            &mut self.wb,
            idx,
            rect,
            key_col,
            &cols,
            f,
            opts,
        )
        .map_err(|e| {
            self.status = e.into();
            e.to_string()
        })?;
        if rep.groups == 0 {
            return Err("选区内没有可分组的行".into());
        }
        sheetcore::formula::recalc_all(&mut self.wb);
        self.set_deps(sheetcore::formula::deps::Deps::build_after_recalc(&self.wb).into());
        self.doc.calc.deps_built = true;
        let after = before.capture_after(&self.wb);
        let effects = sheetcore::tx::TxEffects {
            invalidate_render_caches: true,
            coord_changed: true,
            structural: true,
            touched_sheets: vec![idx],
            ..Default::default()
        };
        self.commit_structure_tx(
            "分类汇总",
            (idx, self.sel.0, self.sel.1),
            before,
            after,
            effects,
        );
        self.status = format!("分类汇总：{} 组，插了 {} 行（{}）", rep.groups, rep.rows, f.label());
        Ok(self.status.clone())
    }

    /// 将快速填充规划应用到工作表（零整表克隆、单步撤销、保留数值/日期格式、触发重算与协作广播）
    fn apply_flash_fill_plan(
        &mut self,
        si: usize,
        plan: &sheetcore::flashfill::FlashFillPlan,
        label: &str,
    ) -> Result<usize, String> {
        let coords: Vec<(u32, u32)> = plan.writes.iter().map(|w| (w.row, w.col)).collect();
        if coords.is_empty() {
            return Ok(0);
        }
        if self.keys_overlap_any_pivot(si, &coords) {
            return Err("快速填充目标包含数据透视表单元格，操作已取消".into());
        }
        if !self.write_preflight(&coords, label) {
            return Err(self.status.clone());
        }
        let txn = self.txn_begin(&coords);
        for w in &plan.writes {
            self.wb.sheet_mut(si).set(w.row, w.col, w.cell.clone());
            if let Some(fmt) = &w.auto_format {
                let cur_sid = self.wb.sheet(si).style_of(w.row, w.col);
                let mut st = self.wb.styles.get(cur_sid).clone();
                st.format = fmt.clone();
                let new_sid = self.wb.styles.intern(st) as u16;
                self.wb.sheet_mut(si).set_style(w.row, w.col, new_sid);
            }
        }
        self.txn_end(label, txn);
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        let touched: Vec<(usize, u32, u32)> = coords.into_iter().map(|(r, c)| (si, r, c)).collect();
        self.recalc_and_broadcast(&touched);
        Ok(plan.writes.len())
    }

    /// 快速填充（显式区域与源/目标列，用于对话框与自动化探针）
    fn flashfill_run(
        &mut self,
        range: &str,
        src: &str,
        dst: &str,
        aux: &str,
    ) -> Result<String, String> {
        let Some(raw_rect) = Self::parse_rect(range) else {
            return Err(format!("区域「{range}」看不懂"));
        };
        let mut rect = raw_rect;
        if rect.2.saturating_sub(rect.0) > 200_000 {
            if let Some((_, _, ur2, _)) = self.wb.sheet(self.sheet_idx).used_bounds() {
                rect.2 = rect.2.min(ur2.max(rect.0));
            } else {
                return Err("选区内没有数据".into());
            }
        }
        if rect.2.saturating_sub(rect.0) > 200_000 {
            return Err("快速填充单次最多支持 20 万行，请缩小范围".into());
        }
        let src_col = Self::parse_col(src).ok_or_else(|| format!("源列「{src}」看不懂"))?;
        let dst_col = Self::parse_col(dst).ok_or_else(|| format!("目标列「{dst}」看不懂"))?;
        let aux_col = if aux.trim().is_empty() {
            None
        } else {
            Some(Self::parse_col(aux).ok_or_else(|| format!("辅助列「{aux}」看不懂"))?)
        };
        let si = self.sheet_idx;
        let plan = sheetcore::flashfill::plan_flash_fill_in_workbook(
            &self.wb,
            si,
            src_col,
            dst_col,
            rect.0,
            rect.2,
            aux_col,
        )?;
        let filled = self.apply_flash_fill_plan(si, &plan, "快速填充")?;
        self.editor.last_flash_fill = Some(FlashFillSession {
            sheet_id: self.wb.sheet(si).identity,
            dst_col: plan.dst_col,
            r1: plan.r1,
            r2: plan.r2,
            example_rows: plan.example_rows,
            filled_rows: plan.writes.iter().map(|w| (w.row, w.text.clone())).collect(),
        });
        self.status = format!("智能快速填充：{}（填充 {} 格）", plan.rule.label(), filled);
        Ok(self.status.clone())
    }

    /// 快捷键 `Ctrl+E`：纯即时执行，绝不弹出干扰打字的手动填列窗口（与 WPS / Excel 一致）。
    pub(crate) fn flash_fill_from_shortcut(&mut self) {
        self.flash_fill_exec(false);
    }

    /// Ribbon「快速填充」：优先一键智能填充；仅在周围完全没有相邻源列时弹出参数对话框以便手工指定非相邻列。
    pub(crate) fn flash_fill_instant_or_dialog(&mut self) {
        self.flash_fill_exec(true);
    }

    fn flash_fill_exec(&mut self, allow_dialog_fallback: bool) {
        if self.edit_blocked() {
            return;
        }
        self.commit_edit(None);
        let sel_rect = self.sel_rect();
        let anchor = self.sel;
        let si = self.sheet_idx;
        let sheet_id = self.wb.sheet(si).identity;

        // 1) 二次修正迭代：若用户改了上一次 Ctrl+E 填充出的某个单元格再按 Ctrl+E，
        //    自动把“原示例 + 用户修正格”合并为多示例重新推断，覆盖其余自动填充格。
        if let Some(sess) = self.editor.last_flash_fill.clone() {
            if sess.sheet_id == sheet_id
                && sess.dst_col == anchor.1
                && anchor.0 >= sess.r1
                && anchor.0 <= sess.r2
            {
                let mut corrected_rows: Vec<u32> = Vec::new();
                let mut overwrite_rows: std::collections::HashSet<u32> =
                    std::collections::HashSet::new();
                {
                    let sh = self.wb.sheet(si);
                    for (r, written_txt) in &sess.filled_rows {
                        let cur = sh
                            .get(*r, sess.dst_col)
                            .map(|cell| {
                                sheetcore::style::format_cell_value_display(
                                    &cell.value,
                                    sh.style_of(*r, sess.dst_col),
                                    &self.wb.styles,
                                    self.wb.date_system,
                                )
                            })
                            .unwrap_or_default();
                        if !cur.trim().is_empty() && cur != *written_txt {
                            corrected_rows.push(*r);
                        } else {
                            overwrite_rows.insert(*r);
                        }
                    }
                }
                if !corrected_rows.is_empty() {
                    let mut refined_examples = sess.example_rows.clone();
                    refined_examples.extend_from_slice(&corrected_rows);
                    refined_examples.sort_unstable();
                    refined_examples.dedup();
                    if let Ok(plan) = sheetcore::flashfill::plan_auto_flash_fill_in_workbook(
                        &self.wb,
                        si,
                        (sess.r1, sess.dst_col, sess.r2, sess.dst_col),
                        anchor,
                        Some(&refined_examples),
                        Some(&overwrite_rows),
                    ) {
                        if !plan.writes.is_empty() {
                            if let Ok(n) = self.apply_flash_fill_plan(si, &plan, "快速填充修正") {
                                let mut merged_filled: std::collections::HashMap<u32, String> =
                                    sess.filled_rows.into_iter().collect();
                                for r in &corrected_rows {
                                    merged_filled.remove(r);
                                }
                                for w in &plan.writes {
                                    merged_filled.insert(w.row, w.text.clone());
                                }
                                self.editor.last_flash_fill = Some(FlashFillSession {
                                    sheet_id,
                                    dst_col: plan.dst_col,
                                    r1: plan.r1,
                                    r2: plan.r2,
                                    example_rows: refined_examples,
                                    filled_rows: merged_filled.into_iter().collect(),
                                });
                                self.status = format!(
                                    "快速填充已按修正示例更新：{}（更新 {} 格）",
                                    plan.rule.label(),
                                    n
                                );
                                return;
                            }
                        }
                    }
                }
            }
        }

        // 2) 标准一键智能填充（零整表克隆）
        match sheetcore::flashfill::plan_auto_flash_fill_in_workbook(
            &self.wb, si, sel_rect, anchor, None, None,
        ) {
            Ok(plan) => {
                if plan.writes.is_empty() {
                    self.status =
                        "目标列已全部填充，无需重复操作（修改任一已填格后重按 Ctrl+E 可修正）"
                            .into();
                    return;
                }
                if let Ok(n) = self.apply_flash_fill_plan(si, &plan, "快速填充") {
                    self.editor.last_flash_fill = Some(FlashFillSession {
                        sheet_id,
                        dst_col: plan.dst_col,
                        r1: plan.r1,
                        r2: plan.r2,
                        example_rows: plan.example_rows,
                        filled_rows: plan
                            .writes
                            .iter()
                            .map(|w| (w.row, w.text.clone()))
                            .collect(),
                    });
                    self.status = format!(
                        "快速填充完成：{}（填充 {} 格）",
                        plan.rule.label(),
                        n
                    );
                }
            }
            Err(err) => {
                if allow_dialog_fallback && err.contains("相邻列没有") {
                    let (r1, c1, mut r2, mut c2) = sel_rect;
                    if (r2 - r1 + 1) as u64 > 200_000 {
                        if let Some((_, _, ur2, uc2)) = self.wb.sheet(si).used_bounds() {
                            r2 = r2.min(ur2.max(r1));
                            c2 = c2.min(uc2.max(c1));
                        }
                    }
                    self.dialogs.data.ff_dlg = Some(FlashDlg {
                        range: format!(
                            "{}:{}",
                            sheetcore::model::cell_name(r1, c1),
                            sheetcore::model::cell_name(r2, c2)
                        ),
                        src_col: sheetcore::model::col_label(
                            c1.saturating_sub(if c1 == c2 && c1 > 0 { 1 } else { 0 }),
                        ),
                        dst_col: sheetcore::model::col_label(if c1 == c2 && c1 > 0 {
                            c1
                        } else {
                            c1 + 1
                        }),
                        aux_col: if c2 > c1 + 1 {
                            sheetcore::model::col_label(c2)
                        } else {
                            String::new()
                        },
                        msg: "未检测到相邻数据列，请指定源列与目标列后点击「填充」".into(),
                    });
                } else {
                    self.status = err;
                }
            }
        }
    }

    /// 合并计算
    fn consolidate_run(
        &mut self,
        sources: &str,
        f: sheetcore::consolidate::ConsFn,
        row_labels: bool,
        col_labels: bool,
    ) -> Result<String, String> {
        let mut list: Vec<sheetcore::consolidate::Source> = Vec::new();
        for line in sources.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (sheet, rng) = match line.rsplit_once('!') {
                Some((s, r)) => {
                    let s = s.trim().trim_matches('\'').replace("''", "'");
                    (s, r.to_string())
                }
                None => (self.wb.sheet(self.sheet_idx).name.clone(), line.to_string()),
            };
            let Some(rect) = Self::parse_rect(&rng) else {
                return Err(format!("引用「{line}」的区域看不懂"));
            };
            list.push(sheetcore::consolidate::Source { sheet, rect });
        }
        if list.is_empty() {
            return Err("至少填一行引用位置，例如 一月!A1:B10".into());
        }
        let at = self.sel;
        let rep = sheetcore::consolidate::consolidate(
            &mut self.wb,
            self.sheet_idx,
            at,
            &list,
            f,
            row_labels,
            col_labels,
        )?;
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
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
        let t = s.trim().trim_end_matches("列");
        if t.is_empty() {
            return None;
        }
        if let Ok(n) = t.parse::<u32>() {
            return Some(n.saturating_sub(1));
        }
        let mut v = 0u32;
        for ch in t.chars() {
            if !ch.is_ascii_alphabetic() {
                return None;
            }
            v = v * 26 + (ch.to_ascii_uppercase() as u32 - 'A' as u32 + 1);
        }
        Some(v.saturating_sub(1))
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
                    .map(|row| row.size_txt.clone())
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
            self.net.as_ref().map(|net| {
                let hosting = net.hosting;
                let (addr, secret) = self.active_share_addr_and_secret();
                let doc_name = self.tab_title(self.workspace.active_tab);
                backstage_ui::BackstageShareInfo {
                    hosting,
                    peer_count: self.doc.collab.peers_list.len().max(1),
                    addr,
                    secret,
                    doc_name,
                }
            })
        } else {
            None
        };
        let bs = backstage_ui::BackstageCtx {
            page,
            wb_path,
            sheet_count: self.wb.sheets.len(),
            cell_count: self.wb.sheet(self.sheet_idx).len(),
            link_count: self.wb.links.len(),
            file_size_txt,
            has_encryption: self.wb.encryption.is_some(),
            recent_entries,
            share,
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
                backstage_ui::BackstageAction::OpenVersionHistory => {
                    if let Some(path) = self.wb.path.as_deref() {
                        self.app.version_history.open(ctx, path);
                    }
                }
                backstage_ui::BackstageAction::OpenRecovery => {
                    self.app.recovery_orphans = recovery::scan_orphaned_entries();
                    self.app.recovery_dlg_open = true;
                }
                backstage_ui::BackstageAction::SaveAs => self.save(true),
                backstage_ui::BackstageAction::ExportPdf => self.export_pdf_dialog(),
                backstage_ui::BackstageAction::ExportCleanCopy => self.export_clean_copy_dialog(),
                backstage_ui::BackstageAction::ProtectSheet => self.open_protect_sheet_dialog(),
                backstage_ui::BackstageAction::CheckUpdate => self.check_update(),
                backstage_ui::BackstageAction::RegisterFileAssoc => {
                    self.register_file_association(true);
                }
                backstage_ui::BackstageAction::ClearOpenPassword => {
                    self.wb.encryption = None;
                    self.wb.dirty = true;
                    self.status = "已取消打开密码，保存后生效".into();
                }
                backstage_ui::BackstageAction::OpenEncryptDialog => {
                    self.dialogs.security.enc_dlg =
                        Some((String::new(), String::new(), String::new()));
                }
                backstage_ui::BackstageAction::CreateFromTemplate(ti) => {
                    self.create_from_template(ti);
                }
                backstage_ui::BackstageAction::BrowseOpen => self.open(),
                backstage_ui::BackstageAction::OpenRecent(path) => self.open_any(path),
                backstage_ui::BackstageAction::PrintPreview => {
                    self.dialogs.page_setup.preview_page = 0;
                    self.dialogs.page_setup.print_preview = true;
                }
                backstage_ui::BackstageAction::StartHost => {
                    self.start_host();
                    self.dialogs.collab_chart_app.members_open = true;
                }
                backstage_ui::BackstageAction::OpenMembers => {
                    self.dialogs.collab_chart_app.members_open = true;
                }
                backstage_ui::BackstageAction::CopyShareInvite(msg) => {
                    ctx.copy_text(msg);
                    self.status = "已复制邀请消息，其他用户粘贴即可加入".into();
                }
                backstage_ui::BackstageAction::LeaveSession => self.leave_session(),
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

    /// 「选项」统一偏好设置对话框（主题 / 自动保存与恢复 / 公式与错误检查 / 编辑与滚动 / 协作与更新）
    fn options_dialog(&mut self, ctx: &egui::Context) {
        if !self.dialogs.collab_chart_app.options_dlg_open {
            return;
        }
        let actions = {
            let mut octx = backstage_ui::OptionsCtx {
                open: &mut self.dialogs.collab_chart_app.options_dlg_open,
                tab: &mut self.dialogs.collab_chart_app.options_dlg_tab,
                prefs: &mut self.app.prefs,
                autosave: &mut self.app.autosave,
                ec: &mut self.app.ec,
                manual_calc: &mut self.doc.calc.manual_calc,
                wb_calc_manual: &mut self.wb.calc_manual,
                my_name: &self.app.my_name,
                wheel_scroll_lines: self.app.wheel_scroll_lines,
                has_wb_path: self.wb.path.is_some(),
            };
            backstage_ui::show_options_dialog(ctx, &mut octx)
        };
        for act in actions {
            match act {
                backstage_ui::OptionsAction::SavePrefs => self.app.prefs.save(),
                backstage_ui::OptionsAction::SaveErrorCheck => {
                    self.app.ec.save();
                    self.doc_gen = self.doc_gen.wrapping_add(1);
                }
                backstage_ui::OptionsAction::RecalcAll => self.recalc_all_async(),
                backstage_ui::OptionsAction::CheckUpdate => self.check_update(),
                backstage_ui::OptionsAction::OpenRecovery => {
                    self.app.recovery_orphans = recovery::scan_orphaned_entries();
                    self.app.recovery_dlg_open = true;
                }
                backstage_ui::OptionsAction::OpenVersionHistory => {
                    if let Some(path) = self.wb.path.as_deref() {
                        self.app.version_history.open(ctx, path);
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
        let (r1, c1, r2, c2) = self.sel_rect();
        let used = self.wb.sheet(self.sheet_idx).used_bounds();
        let mut arrows: Vec<((u32, u32, u32, u32), (u32, u32))> = Vec::new();
        let mut cross_map: std::collections::BTreeMap<(u32, u32), Vec<(usize, u32, u32, u32, u32)>> =
            std::collections::BTreeMap::new();
        for r in r1..=r2.min(r1 + 20) {
            for c in c1..=c2.min(c1 + 20) {
                let Some(f) = self
                    .wb
                    .sheet(self.sheet_idx)
                    .get(r, c)
                    .and_then(|x| x.formula.clone())
                else {
                    continue;
                };
                for rect in sheetcore::formula::deps::refs_of(&self.wb, self.sheet_idx, &f) {
                    if rect.r1 < 0 || rect.c1 < 0 {
                        continue;
                    }
                    let (mut fr1, mut fc1) = (rect.r1 as u32, rect.c1 as u32);
                    let (mut fr2, mut fc2) = (rect.r2.max(0) as u32, rect.c2.max(0) as u32);
                    if rect.sheet != self.sheet_idx {
                        if let Some(target_sh) = self.wb.sheets.get(rect.sheet) {
                            if let Some((_, _, ur2, uc2)) = target_sh.used_bounds() {
                                fr2 = fr2.min(ur2);
                                fc2 = fc2.min(uc2);
                                if fr1 > fr2 {
                                    fr1 = fr2;
                                }
                                if fc1 > fc2 {
                                    fc1 = fc2;
                                }
                            }
                            let list = cross_map.entry((r, c)).or_default();
                            let item = (rect.sheet, fr1, fc1, fr2, fc2);
                            if !list.contains(&item) && list.len() < 64 {
                                list.push(item);
                            }
                        }
                        continue;
                    }
                    // 整列/整行引用会是巨大区域：裁到已用范围，否则箭头算到几千列外去
                    if let Some((_ur1, _uc1, ur2, uc2)) = used {
                        fr2 = fr2.min(ur2);
                        fc2 = fc2.min(uc2);
                        if fr1 > fr2 {
                            fr1 = fr2;
                        }
                        if fc1 > fc2 {
                            fc1 = fc2;
                        }
                    }
                    arrows.push(((fr1, fc1, fr2, fc2), (r, c)));
                    if arrows.len() >= 64 {
                        break;
                    }
                }
                if arrows.len() >= 64 {
                    break;
                }
            }
        }
        let cross: Vec<((u32, u32), Vec<(usize, u32, u32, u32, u32)>)> =
            cross_map.into_iter().collect();
        let cross_total: usize = cross.iter().map(|(_, v)| v.len()).sum();
        if arrows.is_empty() && cross.is_empty() {
            self.status = "选中的单元格没有公式引用".into();
        } else {
            let n = arrows.len();
            self.doc.analysis.trace_sheet_idx = self.sheet_idx;
            self.doc.analysis.trace_arrows = arrows;
            self.doc.analysis.cross_sheet_traces = cross;
            self.doc.analysis.cross_trace_popup = None;
            self.status = if cross_total > 0 {
                format!("已标出 {n} 条本表引用、{cross_total} 条跨表引用（点击虚线表图标可跳转，移去箭头可清除）")
            } else {
                format!("已标出 {n} 条引用（移去箭头可清除）")
            };
        }
    }

    /// 追踪从属单元格：找出本表及其他工作表中哪些公式引用了选区，画「本格 → 它们」的箭头（含跨表虚线图标）
    fn trace_dependents(&mut self) {
        let (r1, c1, r2, c2) = self.sel_rect();
        let mut arrows: Vec<((u32, u32, u32, u32), (u32, u32))> = Vec::new();
        let mut cross_targets: Vec<(usize, u32, u32, u32, u32)> = Vec::new();
        for si in 0..self.wb.sheets.len() {
            let keys: Vec<(u32, u32, String)> = self
                .wb
                .sheet(si)
                .formula_cells()
                .filter_map(|(k, cell)| cell.formula.as_deref().map(|f| (k.row, k.col, f.to_string())))
                .collect();
            for (r, c, f) in keys {
                let refs = sheetcore::formula::deps::refs_of(&self.wb, si, &f);
                let hit = refs.iter().any(|x| {
                    x.sheet == self.sheet_idx
                        && x.r1 <= r2 as i64
                        && x.r2 >= r1 as i64
                        && x.c1 <= c2 as i64
                        && x.c2 >= c1 as i64
                });
                if hit {
                    if si == self.sheet_idx {
                        if arrows.len() < 64 {
                            arrows.push(((r1, c1, r2, c2), (r, c)));
                        }
                    } else if cross_targets.len() < 64 {
                        cross_targets.push((si, r, c, r, c));
                    }
                }
            }
        }
        let cross = if cross_targets.is_empty() {
            Vec::new()
        } else {
            vec![((r1, c1), cross_targets)]
        };
        let cross_total: usize = cross.iter().map(|(_, v)| v.len()).sum();
        if arrows.is_empty() && cross.is_empty() {
            self.status = "没有公式引用选中的单元格".into();
        } else {
            let n = arrows.len();
            self.doc.analysis.trace_sheet_idx = self.sheet_idx;
            self.doc.analysis.trace_arrows = arrows;
            self.doc.analysis.cross_sheet_traces = cross;
            self.doc.analysis.cross_trace_popup = None;
            self.status = if cross_total > 0 {
                format!("已标出 {n} 个本表从属、{cross_total} 个跨表从属单元格（点击虚线表图标可跳转）")
            } else {
                format!("已标出 {n} 个从属单元格")
            };
        }
    }

    /// 取（或新建）一个 dxf 索引；所有表保持同一份 dxfs，保证索引一致
    /// 当前选区所在的表格（用于上下文“表设计”页签）
    fn table_at_sel(&self) -> Option<sheetcore::table::Table> {
        let (r, c) = self.sel;
        self.wb
            .sheet(self.sheet_idx)
            .tables
            .iter()
            .find(|t| r >= t.range.0 && r <= t.range.2 && c >= t.range.1 && c <= t.range.3)
            .cloned()
    }

    /// 表设计页的“填充计算列”：把当前选区所在列已有的计算列公式
    /// 填到该表其余数据行。是明确的生产入口，不是只有测试调用。
    fn fill_table_calculated_column(&mut self) {
        self.commit_edit(None);
        let Some(t) = self.table_at_sel() else {
            self.status = "先把光标放在表格里".into();
            return;
        };
        let Some(ci) = self.sel.1.checked_sub(t.range.1).map(|c| c as usize) else {
            self.status = "当前列不在表格中".into();
            return;
        };
        let Some(col_name) = t.columns.get(ci).cloned() else {
            self.status = "当前列不在表格中".into();
            return;
        };
        let data_start = if t.header_row { t.range.0 + 1 } else { t.range.0 };
        let data_end = if t.totals_row {
            t.range.2.saturating_sub(1)
        } else {
            t.range.2
        };
        if data_start > data_end {
            self.status = "表格没有数据行".into();
            return;
        }
        let keys: Vec<(u32, u32)> = (data_start..=data_end)
            .map(|r| (r, t.range.1 + ci as u32))
            .collect();
        if !self.write_preflight(&keys, "填充计算列") {
            return;
        }
        let txn = self.txn_begin(&keys);
        let n = sheetcore::table::fill_calculated_column(
            self.wb.sheet_mut(self.sheet_idx),
            &t.name,
            &col_name,
        );
        if n == 0 {
            self.txn_end("填充计算列", txn);
            self.status = format!("列 {col_name} 没有可复制的公式");
            return;
        }
        self.txn_end("填充计算列", txn);
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.status = format!("已填充 {n} 个计算列单元格");
        let keys: Vec<(usize, u32, u32)> =
            keys.into_iter().map(|(r, c)| (self.sheet_idx, r, c)).collect();
        self.recalc_and_broadcast(&keys);
    }


    fn chart_at_sel(&self) -> Option<&sheetcore::charts::Chart> {
        let i = self.interaction.chart_sel?;
        self.wb.sheet(self.sheet_idx).charts.get(i)
    }

    fn cf_dxf(&mut self, bold: bool, color: Option<[u8; 3]>, fill: Option<[u8; 3]>) -> usize {
        self.cf_dxf_ext(bold, false, color, fill)
    }

    pub(crate) fn cf_dxf_ext(
        &mut self,
        bold: bool,
        italic: bool,
        color: Option<[u8; 3]>,
        fill: Option<[u8; 3]>,
    ) -> usize {
        let want = sheetcore::cf::Dxf { bold, italic, color, fill, font: None, num_fmt: None, border: None };
        let sh = self.wb.sheet_mut(self.sheet_idx);
        if let Some(i) = sh.cf.dxfs.iter().position(|d| *d == want) {
            return i;
        }
        let i = sh.cf.dxfs.len();
        sh.cf.dxfs.push(want);
        i
    }

    /// 给选区加一条条件格式规则（支持完整 Undo/Redo 与权限保护）
    fn add_cf(&mut self, kind: sheetcore::cf::CfKind) {
        let rect = self.sel_rect();
        self.add_cf_with_opts(vec![rect], kind, false);
    }

    pub(crate) fn add_cf_with_opts(
        &mut self,
        ranges: Vec<(u32, u32, u32, u32)>,
        kind: sheetcore::cf::CfKind,
        stop: bool,
    ) {
        if ranges.is_empty() {
            return;
        }
        if self.mutate_cf("添加条件格式", |cf| {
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
            });
            true
        }) {
            self.status = "已添加条件格式".into();
        }
    }

    /// 精确清除所选矩形内的条件格式：对部分相交的规则自动按上下左右拆保留未选区域！
    fn clear_cf(&mut self) {
        let cut = self.sel_rect();
        let mut any = false;
        let ok = self.mutate_cf("清除条件格式", |cf| {
            let mut next_blocks = Vec::with_capacity(cf.blocks.len());
            for mut blk in cf.blocks.drain(..) {
                let before = blk.ranges.clone();
                blk.ranges = sheetcore::cf::subtract_rect(&blk.ranges, cut);
                if blk.ranges != before {
                    any = true;
                }
                if !blk.ranges.is_empty() {
                    next_blocks.push(blk);
                }
            }
            cf.blocks = next_blocks;
            any
        });
        if ok {
            self.status = "已清除所选范围的条件格式".into();
        } else if !any {
            self.status = "所选范围没有条件格式".into();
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
        let target_sheet = self.dialogs.note.note_edit_sheet;
        if target_sheet >= self.wb.sheets.len() {
            self.dialogs.note.note_focus_requested = false;
            self.dialogs.note.note_edit_anchor = None;
            return;
        }
        let (r, c) = self
            .wb
            .sheet(target_sheet)
            .merge_at(r, c)
            .map(|(mr1, mc1, _, _)| (mr1, mc1))
            .unwrap_or((r, c));
        let key = sheetcore::model::CellRef::new(r, c);
        let (thread_snap, existing_author, has_existing) = {
            let sh = self.wb.sheet(target_sheet);
            let tc = sh.threads.get(&key).cloned();
            let author = tc
                .as_ref()
                .map(|t| t.root_author().to_string())
                .filter(|a| !a.is_empty())
                .or_else(|| {
                    sh.notes
                        .get(&key)
                        .map(|n| n.author.clone())
                        .filter(|a| !a.is_empty())
                })
                .unwrap_or_else(|| {
                    if self.app.my_name.trim().is_empty() {
                        "CELLAN".to_string()
                    } else {
                        self.app.my_name.trim().to_string()
                    }
                });
            let exists = tc.is_some() || sh.notes.contains_key(&key);
            (tc, author, exists)
        };
        let all_comment_keys = self.sheet_comment_keys(target_sheet);
        let has_nav = !all_comment_keys.is_empty()
            && (all_comment_keys.len() > 1 || !all_comment_keys.contains(&(r, c)));
        self.comments_panel.ensure_phrases_loaded();
        let default_author_for_stamp = self.comment_author_default();
        let target = note_editor_dialog::NoteDialogTarget {
            sheet_idx: target_sheet,
            row: r,
            col: c,
        };
        let actions = note_editor_dialog::show_note_dialog(
            ctx,
            &mut note_editor_dialog::NoteDialogUiCtx {
                target,
                text: &mut text,
                thread_snap: thread_snap.as_ref(),
                existing_author: &existing_author,
                has_existing,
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
        );
        note_editor_dialog::apply_note_dialog_actions(self, Some(ctx), target, actions);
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
            comments_panel_open: &mut self.comments_panel.open,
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
        &self,
        sheet: usize,
        r: u32,
        c: u32,
        seed_root: Option<sheetcore::notes::ThreadEntry>,
        entry: sheetcore::notes::ThreadEntry,
    ) -> bool {
        SheetApp::broadcast_thread_reply_meta(self, sheet, r, c, seed_root, entry)
    }

    fn broadcast_comment_diffs(
        &self,
        sheet: usize,
        notes: &[((u32, u32), Option<sheetcore::notes::Note>, Option<sheetcore::notes::Note>)],
        threads: &[(
            (u32, u32),
            Option<sheetcore::notes::ThreadedComment>,
            Option<sheetcore::notes::ThreadedComment>,
        )],
    ) {
        SheetApp::broadcast_comment_diffs(self, sheet, notes, threads);
    }

    fn broadcast_thread_change(
        &self,
        sheet: usize,
        row: u32,
        col: u32,
        before: Option<&sheetcore::notes::ThreadedComment>,
        after: Option<&sheetcore::notes::ThreadedComment>,
        before_note: Option<&sheetcore::notes::Note>,
        legacy_note: Option<&sheetcore::notes::Note>,
    ) {
        let _ = SheetApp::broadcast_thread_change(
            self,
            sheet,
            row,
            col,
            before,
            after,
            before_note,
            legacy_note,
        );
    }

    fn broadcast_note_meta(
        &self,
        sheet: usize,
        r: u32,
        c: u32,
        note: Option<&sheetcore::notes::Note>,
    ) {
        SheetApp::broadcast_note_meta(self, sheet, r, c, note);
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
    /// 从另一张表取数：输入 "表名!A1:C10"，结果贴到当前选区左上角，
    /// 并登记成可刷新的数据源
    fn link_dialog(&mut self, ctx: &egui::Context) {
        let Some((target, mut text)) = self.dialogs.formula.link_dlg.take() else { return };
        if !target.valid(self) {
            self.status = "目标工作表已改变，请重新取数".into();
            return;
        }
        match small_dialogs::what_if_formula::draw_link_dialog(ctx, &mut text) {
            small_dialogs::what_if_formula::LinkDialogOutcome::Apply => {
                self.start_sheet_link(&text, target);
            }
            small_dialogs::what_if_formula::LinkDialogOutcome::KeepOpen => {
                self.dialogs.formula.link_dlg = Some((target, text));
            }
            small_dialogs::what_if_formula::LinkDialogOutcome::Close => {}
        }
    }


    /// 用本机 Excel 跑宏。
    ///
    /// 我们不做 VBA 解释器（那是一个编译器的工程量），但用户的宏本来就在 Excel 里
    /// 能跑：这里把文件交给本机 Excel 的 COM 接口执行，跑完把结果存回同一个文件。
    fn run_macro_via_excel(&mut self, macro_name: &str) {
        if self.app.macro_run_rx.is_some() {
            self.status = "上一个宏仍在后台执行中，请稍候…".into();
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
        if let Err(e) = std::fs::copy(&path, &copy) {
            self.status = format!("复制隔离副本失败：{e}");
            return;
        }
        let ps = format!(
            "$ErrorActionPreference='Stop'; $xl=New-Object -ComObject Excel.Application; $xl.Visible=$false; $xl.DisplayAlerts=$false; try {{ $wb=$xl.Workbooks.Open('{p}'); $xl.Run('{m}'); $wb.Save(); $wb.Close($false); Write-Output 'OK' }} finally {{ $xl.Quit() }}",
            p = copy.to_string_lossy().replace('\'', "''"),
            m = macro_trimmed.replace('\'', "''")
        );
        let (tx, rx) = std::sync::mpsc::channel();
        self.app.macro_run_rx = Some(rx);
        self.status = format!("正在后台隔离副本中执行宏 {macro_trimmed}（最长等待 60 秒）…");
        std::thread::spawn(move || {
            let msg = match hidden_console_cmd("powershell")
                .args(["-NoProfile", "-NonInteractive", "-InputFormat", "None", "-Command", &ps])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
            {
                Ok(mut child) => {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                    let timed_out = loop {
                        match child.try_wait() {
                            Ok(Some(_)) => break false,
                            Ok(None) => {
                                if std::time::Instant::now() >= deadline {
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    break true;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(100));
                            }
                            Err(_) => break false,
                        }
                    };
                    if timed_out {
                        format!(
                            "宏 {macro_trimmed} 执行超过 60 秒已强制中止（原文件未改动，隔离副本位于 {}）",
                            copy.display()
                        )
                    } else if let Ok(out) = child.wait_with_output() {
                        let text = String::from_utf8_lossy(&out.stdout).to_string();
                        if text.contains("OK") {
                            format!(
                                "宏 {macro_trimmed} 已在隔离副本上执行完毕，原文件未改动：{}",
                                copy.display()
                            )
                        } else {
                            let err = String::from_utf8_lossy(&out.stderr).to_string();
                            let low = err.to_lowercase();
                            let no_excel = low.contains("80040154")
                                || low.contains("class not registered")
                                || err.contains("无法创建")
                                || err.contains("ActiveX");
                            if no_excel {
                                "本机未安装 Microsoft Excel，无法直接运行宏（可导出宏代码至安装 Excel 的设备上执行）".into()
                            } else {
                                format!("宏执行失败：{}", err.lines().next().unwrap_or("未知错误"))
                            }
                        }
                    } else {
                        "读取宏执行输出失败".into()
                    }
                }
                Err(e) => format!("无法启动 PowerShell：{e}"),
            };
            let _ = tx.send(msg);
        });
    }

    /// 运行宏的输入框
    fn macro_run_dialog(&mut self, ctx: &egui::Context) {
        if let Some(name) = small_dialogs::what_if_formula::macro_run_dialog(
            ctx,
            &mut self.dialogs.collab_chart_app.macro_run_dlg,
        ) {
            self.run_macro_via_excel(&name);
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
        let sheet = self.wb.sheet(self.sheet_idx);
        let (r1, c1, r2, c2) = current_rect;
        let is_nonempty = |rr: u32, cc: u32| {
            sheet.get_view(rr, cc).is_some_and(|v| {
                v.formula().is_some()
                    || match v.value().as_ref() {
                        sheetcore::Value::Empty => false,
                        sheetcore::Value::Text(s) => !s.trim().is_empty(),
                        _ => true,
                    }
            })
        };
        let seed = if is_nonempty(seed_cell.0, seed_cell.1) {
            seed_cell
        } else {
            let seed_r = sheetcore::sort_filter::first_nonempty_row_in_cols(sheet, r1, r2, c1, c2)
                .unwrap_or(r1);
            (seed_r, c1)
        };
        let reg = Self::current_region_fast(sheet, seed.0, seed.1);
        let expanded = (
            reg.0.min(r1),
            reg.1.min(c1),
            reg.2.max(r2),
            reg.3.max(c2),
        );
        (expanded.1 < c1 || expanded.3 > c2).then_some(expanded)
    }

    fn sort_warn_candidates(&self) -> Option<((u32, u32, u32, u32), (u32, u32, u32, u32))> {
        let raw = self.sel_rect();
        let sheet = self.wb.sheet(self.sheet_idx);
        let single_merged = sheet
            .merges
            .iter()
            .any(|&(mr1, mc1, mr2, mc2)| mr1 == raw.0 && mc1 == raw.1 && mr2 == raw.2 && mc2 == raw.3);
        if (raw.0 == raw.2 && raw.1 == raw.3) || single_merged {
            return None;
        }
        let current_rect = sheetcore::data_tools::record_move_bounds(sheet, raw)?;
        let expanded_rect = self.sort_expand_candidate(current_rect, self.sel)?;
        Some((current_rect, expanded_rect))
    }

    pub(crate) fn apply_sort_warn(&mut self, dlg: SortWarnDlg) {
        let target = if dlg.expand { dlg.expanded_rect } else { dlg.current_rect };
        if dlg.expand {
            self.sel = (target.0, target.1);
            self.sel_end = (target.2, target.3);
        }
        match dlg.action {
            SortWarnAction::Quick { col, asc } => {
                self.sort_region(target, col, asc);
            }
            SortWarnAction::Multi { orig_col } => {
                self.open_data_dlg_with_col(0, Some(orig_col));
            }
            SortWarnAction::FilterDrop { header_row, col, asc } => {
                if dlg.expand {
                    let sheet = self.wb.sheet(self.sheet_idx);
                    let auto_top = target
                        .0
                        .saturating_add(sheetcore::sort_filter::sort_header_rows(sheet, target));
                    let data_top = (header_row + 1).max(auto_top);
                    self.sort_region_data_only((data_top, target.1, target.2, target.3), col, asc);
                } else {
                    self.sort_region_data_only((header_row + 1, target.1, target.2, target.3), col, asc);
                }
            }
        }
    }

    fn check_sort_outside_pivots(&mut self, sheet: usize, rect: (u32, u32, u32, u32)) -> bool {
        if self.rect_overlaps_any_pivot(sheet, rect) {
            self.status = "数据透视表请使用表内 ▾ 筛选箭头或右键「透视排序」进行排序".into();
            return false;
        }
        true
    }

    /// UI 入口（功能区/右键菜单）：局部列周围有相邻数据时按 WPS 弹出「排序提醒」，否则直接排序。
    pub(crate) fn request_sort(&mut self, col: u32, asc: bool) {
        if self.selected_table_sort_range().is_some() {
            self.do_sort(col, asc);
            return;
        }
        if let Some((current_rect, expanded_rect)) = self.sort_warn_candidates() {
            if !self.check_sort_outside_pivots(self.sheet_idx, current_rect) {
                return;
            }
            self.dialogs.data.sort_warn_dlg = Some(SortWarnDlg {
                owner: (self.doc_uid, self.wb.sheet(self.sheet_idx).identity),
                current_rect,
                expanded_rect,
                action: SortWarnAction::Quick { col, asc },
                expand: true,
            });
            return;
        }
        self.do_sort(col, asc);
    }

    /// UI 入口（功能区/右键菜单「自定义排序…」）：局部列周围有相邻数据时先弹 WPS「排序提醒」。
    pub(crate) fn request_multi_sort(&mut self) {
        let orig_col = self.sel.1;
        if self.selected_table_sort_range().is_some() {
            self.open_data_dlg_with_col(0, Some(orig_col));
            return;
        }
        if let Some((current_rect, expanded_rect)) = self.sort_warn_candidates() {
            if !self.check_sort_outside_pivots(self.sheet_idx, current_rect) {
                return;
            }
            self.dialogs.data.sort_warn_dlg = Some(SortWarnDlg {
                owner: (self.doc_uid, self.wb.sheet(self.sheet_idx).identity),
                current_rect,
                expanded_rect,
                action: SortWarnAction::Multi { orig_col },
                expand: true,
            });
            return;
        }
        self.open_data_dlg_with_col(0, Some(orig_col));
    }

    fn do_sort(&mut self, col: u32, asc: bool) {
        if let Some((top, left, bottom, right)) = self.selected_table_sort_range() {
            if (left..=right).contains(&col) {
                self.sort_region_data_only((top + 1, left, bottom, right), col, asc);
            }
            return;
        }
        let (r, c) = self.sel;
        let sheet = self.wb.sheet(self.sheet_idx);
        let bounded = (self.sel != self.sel_end)
            .then(|| sheetcore::data_tools::record_move_bounds(sheet, self.sel_rect()))
            .flatten();
        let (seed_r, seed_c) = if sheet.get_view(r, c).is_some_and(|v| {
            v.formula().is_some()
                || match v.value().as_ref() {
                    sheetcore::Value::Empty => false,
                    sheetcore::Value::Text(s) => !s.trim().is_empty(),
                    _ => true,
                }
        }) {
            (r, c)
        } else if let Some((br1, bc1, br2, bc2)) = bounded {
            let sr = sheetcore::sort_filter::first_nonempty_row_in_cols(sheet, br1, br2, bc1, bc2)
                .unwrap_or(r);
            (sr, c.clamp(bc1, bc2))
        } else {
            (r, c)
        };
        let mut region = Self::current_region_fast(sheet, seed_r, seed_c);
        if let Some((r1, c1, r2, c2)) = bounded {
            region = (region.0.min(r1), region.1.min(c1), region.2.max(r2), region.3.max(c2));
        }
        self.sort_region(region, col, asc);
    }

    fn sort_region(&mut self, region: (u32, u32, u32, u32), col: u32, asc: bool) {
        self.run_reorder(region, data_reorder::Operation::Rows { col, asc, detect_header: true });
    }

    pub(crate) fn sort_region_data_only(&mut self, data_region: (u32, u32, u32, u32), col: u32, asc: bool) {
        self.run_reorder(data_region, data_reorder::Operation::Rows { col, asc, detect_header: false });
    }

    fn selected_filter(&self) -> Option<&sheetcore::sort_filter::Filter> {
        let sh = self.wb.sheet(self.sheet_idx);
        sh.filter_at(self.sel.0, self.sel.1).or_else(|| {
            let table = sh.tables.iter().find(|t| grid::rect_contains_cell(t.range, self.sel))?;
            sh.filter_for_range(table.filter_range()?)
        }).or_else(|| {
            // Keep worksheet commands available outside a regular range. Never
            // clear an unrelated ListObject just because it occupies the legacy slot.
            sh.filter.as_ref().filter(|f| !sh.tables.iter().any(|t| {
                t.filter_range() == Some(f.range) || grid::rect_contains_cell(t.range, self.sel)
            }))
        })
    }

    fn table_filter_sync_unavailable(&mut self) -> bool {
        if self.doc.collab.room_lost || self.doc.collab.in_snapshot || self.net.as_ref().is_some_and(|n| !n.is_live()) {
            self.status = "请等待协作连接和快照同步完成后再修改表格筛选".into();
            return true;
        }
        if self.net.as_ref().is_some_and(|n| !n.supports_table_filters()) {
            self.status = "当前协作房间版本不支持同步表格筛选，请升级后再试".into();
            return true;
        }
        false
    }

    fn block_unsynced_filter_edit(&mut self, range: grid::CellRect, label: &str) -> bool {
        if self.wb.sheet(self.sheet_idx).tables.iter().any(|t| t.filter_range() == Some(range)) {
            return self.table_filter_sync_unavailable();
        }
        self.block_unsynced_guest_edit(label)
    }

    fn clear_filter_criteria(&mut self) -> bool {
        let si = self.sheet_idx;
        let Some(f) = self.selected_filter() else {
            self.status = "请选择需要清除筛选条件的区域".into();
            return false;
        };
        if !f.has_any_active() {
            self.status = "当前没有活动的筛选条件".into();
            return false;
        }
        let range = f.range;
        if self.block_unsynced_filter_edit(range, "清除筛选条件") { return false; }
        let before_hidden = self.wb.sheet(si).hidden_rows.clone();
        let Some(filter) = self.wb.sheet_mut(si).filter_for_range_mut(range) else { return false };
        let before_filter = filter.clone();
        filter.clear_all_criteria();
        self.recalc_filter_hidden();
        if !self.record_filter_undo_for_range("清除筛选条件", Some(before_filter), before_hidden, range) { return false; }
        self.status = "已清除筛选条件（筛选箭头保留）".into();
        true
    }

    fn record_filter_undo_for_range(
        &mut self,
        label: &str,
        before: Option<sheetcore::sort_filter::Filter>,
        before_hidden: sheetcore::layout::HiddenIndices,
        range: grid::CellRect,
    ) -> bool {
        let si = self.sheet_idx;
        let sh = self.wb.sheet(si);
        let Some(table) = sh.tables.iter().find(|t| t.filter_range() == Some(range)) else {
            self.record_filter_undo(label, before, before_hidden);
            return true;
        };
        let name = table.name.clone();
        let after = sh.filter_for_range(range).cloned();
        if before == after { return true; }
        let after_hidden = sh.hidden_rows.clone();
        let shared = self.only_shared_cell_edits();
        // Queue the operation before adding it to history. A failed queue (for
        // example an oversized list) must not create an unsynced guest edit.
        if let Some(net) = &self.net {
            let change = sheetcore::sync::SheetMetaKind::table_filter(
                &name, range, before.as_ref(), after.as_ref(),
            );
            if !net.broadcast_sheet_meta(si, change) {
                let sh = self.wb.sheet_mut(si);
                sh.set_table_filter(&name, range, before);
                sh.hidden_rows = before_hidden;
                self.recalc_after_filter_visibility_change(si);
                self.status = "表格筛选未能同步，已保留原条件。请检查连接或缩小筛选列表".into();
                return false;
            }
        }
        self.commit_meta_tx(
            label,
            (si, range.0, range.1),
            sheetcore::undo::MetaEdit {
                sheet: si,
                filter_table: Some((name.clone(), range)),
                filter: Some((before, after, before_hidden, after_hidden)),
                ..Default::default()
            },
            sheetcore::tx::RecalcScope::None,
            false,
            Vec::new(),
        );
        if self.net.is_some() {
            self.mark_table_filter_synced(si, &name, range);
            if shared && self.is_delegated_collab_client() {
                self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
            }
        }
        true
    }

    /// 统一可撤销筛选事务：记录 `MetaEdit::filter` 供 Ctrl+Z 恢复筛选条件与隐藏行。
    fn record_filter_undo(
        &mut self,
        label: &str,
        before_filter: Option<sheetcore::sort_filter::Filter>,
        before_hidden: sheetcore::layout::HiddenIndices,
    ) {
        let si = self.sheet_idx;
        let after_filter = self.wb.sheet(si).filter.clone();
        let after_hidden = self.wb.sheet(si).hidden_rows.clone();
        if before_filter != after_filter || before_hidden != after_hidden {
            self.commit_meta_tx(
                label,
                (si, self.sel.0, self.sel.1),
                sheetcore::undo::MetaEdit {
                    sheet: si,
                    filter: Some((before_filter, after_filter, before_hidden, after_hidden)),
                    ..Default::default()
                },
                sheetcore::tx::RecalcScope::None,
                false,
                Vec::new(),
            );
        }
    }

    /// 格式化当前筛选统计：「已筛选：找到 X / Y 条记录」
    fn filter_match_summary_for_range(&self, range: grid::CellRect) -> Option<String> {
        let sh = self.wb.sheet(self.sheet_idx);
        let f = sh.filter_for_range(range)?;
        if !f.has_any_active() {
            return None;
        }
        let (r1, _, r2, _) = f.range;
        let used_r2 = sh.used_bounds().map(|(_, _, ur2, _)| ur2).unwrap_or(r1);
        let eff_r2 = if r2 > used_r2.saturating_add(64) {
            used_r2.min(r2)
        } else {
            r2
        };
        if eff_r2 <= r1 {
            return None;
        }
        let total = (eff_r2 - r1) as usize;
        let hidden = ((r1 + 1)..=eff_r2)
            .filter(|r| sh.hidden_rows.contains(r))
            .count();
        let shown = total.saturating_sub(hidden);
        Some(format!("已筛选：找到 {shown} / {total} 条记录"))
    }

    /// 关闭筛选：移除筛选器和箭头，只恢复筛选隐藏行，不动手动隐藏行。
    fn disable_filter(&mut self) -> bool {
        let Some(before) = self.selected_filter().cloned() else {
            self.status = "请选择需要关闭筛选的区域".into();
            return false;
        };
        let range = before.range;
        if self.block_unsynced_filter_edit(range, "关闭筛选") { return false; }
        let sh = self.wb.sheet_mut(self.sheet_idx);
        let before_hidden = sh.hidden_rows.clone();
        if let Some(name) = sh.tables.iter().find(|t| t.filter_range() == Some(range)).map(|t| t.name.clone()) {
            sh.set_table_filter(&name, range, None);
        } else {
            sh.filter = None;
            sh.filter_dirty = true;
        }
        self.recalc_filter_hidden();
        if !self.record_filter_undo_for_range("关闭筛选", Some(before), before_hidden, range) { return false; }
        self.status = "已关闭筛选（箭头已移除）".into();
        true
    }

    /// 按当前条件重新计算筛选隐藏行，不动手动隐藏行。
    fn reapply_filter(&mut self) -> bool {
        if self.wb.sheet(self.sheet_idx).filters().next().is_none() {
            self.status = "当前工作表没有筛选".into();
            return false;
        }
        self.recalc_filter_hidden();
        let n = self.wb.sheet(self.sheet_idx).hidden_rows.len();
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.status = format!("已重新应用筛选：隐藏 {n} 行");
        true
    }

    fn start_filter(&mut self) {
        if self.prot_denied(sheetcore::protection::ProtOp::AutoFilter, "使用自动筛选") {
            return;
        }
        let (r, c) = self.sel;
        let sh = self.wb.sheet(self.sheet_idx);
        if sh.filter_at(r, c).is_some() || sh.tables.iter().any(|t| {
            grid::rect_contains_cell(t.range, (r, c)) &&
                t.filter_range().is_some_and(|range| sh.filter_for_range(range).is_some())
        }) {
            self.disable_filter();
            return;
        }
        if let Some((name, range)) = sh.tables.iter()
            .find(|t| grid::rect_contains_cell(t.range, (r, c)))
            .and_then(|t| Some((t.name.clone(), t.filter_range()?)))
        {
            if self.block_unsynced_filter_edit(range, "启用表格筛选") { return; }
            let sh = self.wb.sheet_mut(self.sheet_idx);
            let before_hidden = sh.hidden_rows.clone();
            let f = sheetcore::sort_filter::Filter::new(range.0, range.1, range.2, range.3);
            sh.set_table_filter(&name, range, Some(f));
            if !self.record_filter_undo_for_range("启用表格筛选", None, before_hidden, range) { return; }
            self.status = format!("已启用表格 {name} 的筛选");
            return;
        }
        let (sr1, sc1, sr2, sc2) = self.sel_rect();
        if self.selected_filter().is_some_and(|f| {
            let (fr1, fc1, fr2, fc2) = f.range;
            sr2 >= fr1 && sr1 <= fr2 && sc2 >= fc1 && sc1 <= fc2
        }) {
            self.disable_filter();
            return;
        }
        if self.block_unsynced_guest_edit("自动筛选") { return; }
        if self.cell_in_any_pivot(self.sheet_idx, r, c) {
            self.status = "数据透视表自带表内 ▾ 筛选箭头，无需再启用普通自动筛选".into();
            return;
        }
        let Some((r1, c1, r2, c2)) = sheetcore::sort_filter::infer_autofilter_range(
            self.wb.sheet(self.sheet_idx),
            self.sel,
            self.sel_end,
        ) else {
            self.status = "区域太小，无法筛选".into();
            return;
        };
        if self.rect_overlaps_any_pivot(self.sheet_idx, (r1, c1, r2, c2)) {
            self.status = "数据透视表自带表内 ▾ 筛选箭头，无需再启用普通自动筛选".into();
            return;
        }
        if r2 <= r1 {
            self.status = "区域太小，无法筛选".into();
            return;
        }
        let sheet = self.wb.sheet_mut(self.sheet_idx);
        if sheet.tables.iter().any(|t| {
            let (a,b,d,e) = t.range;
            a <= r2 && b <= c2 && d >= r1 && e >= c1
        }) {
            self.status = "普通筛选区域不能与已有表格重叠".into();
            return;
        }
        sheet.separate_table_filter();
        let before_filter = sheet.filter.clone();
        let before_hidden = sheet.hidden_rows.clone();
        sheet.filter = Some(sheetcore::sort_filter::Filter::new(r1, c1, r2, c2));
        sheet.filter_dirty = true;
        self.recalc_filter_hidden();
        self.record_filter_undo("启用自动筛选", before_filter, before_hidden);
        self.clear_notice_tag("filter_err");
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.status = "已启用筛选：点表头的箭头选择要显示的值".into();
    }

    /// 按当前规则重算筛选隐藏的行（使用零分配原生 `Value` 匹配与多核分块求值，消除百万行 `display()` 阻塞；含日期分组或颜色筛选时自动走样式感知路径）
    fn recalc_filter_hidden(&mut self) {
        self.recalc_filter_hidden_on(self.sheet_idx);
    }

    pub(crate) fn recalc_filter_hidden_on(&mut self, sheet_idx: usize) {
        let Some(sheet) = self.wb.sheets.get(sheet_idx) else {
            return;
        };
        if sheet.filters().next().is_none() && sheet.hidden_rows.is_empty() {
            return;
        }
        let shared = self.only_shared_cell_edits();
        let hidden = if sheet.tables.iter().any(|t| t.filter.is_some()) {
            sheet.filtered_rows(&self.wb.styles, self.wb.date_system)
        } else {
            sheet.filter.as_ref().map(|f| {
                let needs_rich = !f.date_groups.is_empty()
                    || !f.color_filters.is_empty()
                    || !f.multi_color_filters.is_empty()
                    || !f.top_filters.is_empty()
                    || !f.dynamic_filters.is_empty()
                    || sheet.merges.iter().any(|&(mr1, mc1, mr2, mc2)| {
                        mr1 > f.range.0 && mr2 > mr1 && mc1 <= f.range.3 && mc2 >= f.range.1
                    })
                    || f.criteria.values().any(|c| {
                        c.second.is_some()
                            || c.val.contains('*')
                            || c.val.contains('?')
                            || c.val.contains('~')
                    });
                if !needs_rich {
                    filter_choices::compute_filter_hidden_fast(sheet, f)
                } else {
                    f.hidden_row_intervals_with_styles(
                        sheet,
                        &self.wb.styles,
                        self.wb.date_system,
                    )
                }
            })
            .unwrap_or_default()
        };
        let sh = self.wb.sheet_mut(sheet_idx);
        let visibility_changed = sh.hidden_rows != hidden;
        if visibility_changed {
            sh.hidden_rows = hidden;
        }
        sh.filter_dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        if visibility_changed {
            self.recalc_after_filter_visibility_change(sheet_idx);
        }
        if shared && self.is_delegated_collab_client() && !self.doc.collab.room_lost {
            self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
        }
    }

    /// 筛选隐藏行集合变化后立即重算 `SUBTOTAL` / `AGGREGATE` 等可见性敏感公式（自动筛选与高级筛选共用）。
    fn recalc_after_filter_visibility_change(&mut self, sheet_idx: usize) {
        if self.doc.calc.deps.is_empty() && self.wb.sheets.iter().any(|sheet| sheet.has_formulas()) {
            self.doc.calc.deps_built = false;
        }
        let seeds = (self.doc.calc.deps_built && self.flush_pending_dep_updates())
            .then(|| self.doc.calc.deps.visibility_seeds(sheet_idx))
            .flatten();
        let Some(seeds) = seeds else {
            self.recalc_all_and_deps_adaptive();
            return;
        };
        if seeds.is_empty() {
            return;
        }
        if self.wb.calc_manual || self.doc.calc.manual_calc {
            sheetcore::formula::mark_pending(&mut self.wb, &self.doc.calc.deps, &seeds);
        } else if self.wb.sheets.iter().map(|sheet| sheet.len()).sum::<usize>() <= 2_000 {
            sheetcore::formula::recalc_dirty(&mut self.wb, &self.doc.calc.deps, &seeds);
        } else if !self.tasks.needs_full {
            self.tasks.dirty_recalc_seeds.extend(seeds);
            self.cancel_silent_recalc();
        }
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

    /// 独立窗口里的比较视图
    fn show_compare_window(&mut self, ctx: &egui::Context) {
        small_dialogs::workspace_info::show_compare_window(self, ctx);
    }

    /// 选一个文件放到右半边
    fn open_compare(&mut self) {
        small_dialogs::workspace_info::open_compare(
            &mut self.doc.compare,
            &mut self.caches,
            &mut self.status,
        );
    }

    fn set_page<F: Fn(&mut sheetcore::page::PageSetup)>(&mut self, f: F) {
        let sheet = self.wb.sheet_mut(self.sheet_idx);
        f(&mut sheet.page);
        sheet.page_dirty = true;
        self.wb.dirty = true;
    }



    /// 插入/删除行列：结构 + 撤销 + 协作广播
    fn structural(&mut self, op: sheetcore::structural::Structural) {
        if self.doc.calc.deps_pending {
            self.status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
            return;
        }
        {
            use sheetcore::protection::ProtOp as P;
            let need = match &op {
                sheetcore::structural::Structural::InsertRows { .. } => Some((P::InsertRows, "插入行")),
                sheetcore::structural::Structural::InsertCols { .. } => {
                    Some((P::InsertColumns, "插入列"))
                }
                sheetcore::structural::Structural::DeleteRows { .. } => Some((P::DeleteRows, "删除行")),
                sheetcore::structural::Structural::DeleteCols { .. } => {
                    Some((P::DeleteColumns, "删除列"))
                }
                _ => None,
            };
            if let Some((perm, label)) = need {
                if self.prot_denied(perm, label) {
                    return;
                }
            } else if self.edit_blocked() {
                return;
            }
        }
        if !self.finish_pending_edit() {
            return;
        }
        let idx = self.sheet_idx;
        if self.structural_partially_slices_pivot(idx, &op) {
            self.status = "不能更改数据透视表的该部分（请整体移动或删除透视表）".into();
            return;
        }
        if let Err(err) = sheetcore::tx::WorkbookTx::preflight(
            &self.wb,
            &sheetcore::tx::TxIntent::from_structural(idx, &op),
        ) {
            self.status = err.message().into();
            return;
        }
        if let Some((holder, r, c)) = self.structural_lease_conflict(idx, &op) {
            self.status = format!(
                "{holder} 正在编辑受影响区域的 {}，请待其完成后再{}",
                cell_name(r, c),
                op.label()
            );
            return;
        }
        if self.confirm_native_edit(native_edit_ui::AxisEdit::Structural(op.clone())) { return; }
        if let Some(net) = &self.net {
            if let Err(message) = net.broadcast_structural(idx, &op) {
                self.status = message;
                return;
            }
            if !net.hosting {
                self.status = format!("等待宿主确认{}",op.label());
                return;
            }
        }
        self.apply_local_structural(idx, op);
    }

    fn apply_local_structural(&mut self, idx: usize, op: sheetcore::structural::Structural) {
        let updates = self.structural_updates(idx, &op);
        let pivots_before = self.wb.pivots.len();
        let label = op.label();
        let intent = sheetcore::tx::TxIntent::from_structural(idx, &op);
        let (entry_id, effects) = match self.execute_local_tx_with_recalc(
            intent,
            Some(label.clone()),
            (idx, self.sel.0, self.sel.1),
            Some(updates),
        ) {
            Ok(ok) => ok,
            Err(sheetcore::tx::TxError::NoOp) => return,
            Err(err) => {
                self.status = err.message().into();
                return;
            }
        };
        let removed_pivots = pivots_before.saturating_sub(self.wb.pivots.len());
        self.shift_collab_coordinates(idx, &op);
        if let Some(net) = &self.net {
            self.doc.collab.shift_intro.sync_struct_rev(net.structure_seen());
        }
        self.audit_note_structural(None, idx, &op, (entry_id != 0).then_some(entry_id));
        self.status = if self.net.is_some() {
            format!("{label}（已提交协作队列）")
        } else {
            format!("{label}（可 Ctrl+Z 撤销）")
        };
        if removed_pivots > 0 {
            self.status.push_str(&format!("；已移除 {removed_pivots} 个源字段或区域被删除的透视表定义"));
        }
        if effects.detached_sources {
            self.status.push_str("；部分数据源的绑定区域已失效，请重新选择区域并导入");
        }
    }

    /// 删除工作表行区间 `[r1..=r2]`：当存在自动筛选隐藏行（`!sh.hidden_rows.is_empty()`）且与选区相交时，
    /// 仅删除可见行闭区间并保留中间被筛选隐藏的行，在单人模式下合并为单条 Undo 记录。
    pub(crate) fn delete_rows_range(&mut self, r1: u32, r2: u32) {
        if r1 > r2 {
            return;
        }
        let idx = self.sheet_idx;
        let has_filter_hidden = {
            let sh = self.wb.sheet(idx);
            !sh.hidden_rows.is_empty() && sh.hidden_rows.intersects_range(r1, r2)
        };
        if !has_filter_hidden {
            self.structural(sheetcore::structural::Structural::DeleteRows {
                at: r1,
                n: r2 - r1 + 1,
            });
            return;
        }
        let intervals = visible_row_intervals_in_range(&self.wb.sheet(idx).hidden_rows, r1, r2);
        if intervals.is_empty() {
            self.status = "选区内没有可删除的可见行（筛选隐藏行已保留）".into();
            return;
        }
        if intervals.len() == 1 {
            let (lo, hi) = intervals[0];
            self.structural(sheetcore::structural::Structural::DeleteRows {
                at: lo,
                n: hi - lo + 1,
            });
            return;
        }
        if self.doc.calc.deps_pending {
            self.status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
            return;
        }
        if self.prot_denied(sheetcore::protection::ProtOp::DeleteRows, "删除行") {
            return;
        }
        if !self.finish_pending_edit() {
            return;
        }
        for &(lo, hi) in &intervals {
            let op = sheetcore::structural::Structural::DeleteRows {
                at: lo,
                n: hi - lo + 1,
            };
            if self.structural_partially_slices_pivot(idx, &op) {
                self.status = "不能更改数据透视表的该部分（请整体移动或删除透视表）".into();
                return;
            }
            if let Some((holder, r, c)) = self.structural_lease_conflict(idx, &op) {
                self.status = format!(
                    "{holder} 正在编辑受影响区域的 {}，请待其完成后再删除行",
                    cell_name(r, c)
                );
                return;
            }
        }
        if self.confirm_native_edit(native_edit_ui::AxisEdit::DeleteVisibleRows(r1, r2)) { return; }
        if let Some(net) = &self.net {
            if !net.hosting && intervals.len() > 1 {
                self.status = "协作访客暂不支持在筛选状态下一次删除多段不连续行，请逐段删除或取消筛选后操作".into();
                return;
            }
            for &(lo, hi) in intervals.iter().rev() {
                self.structural(sheetcore::structural::Structural::DeleteRows {
                    at: lo,
                    n: hi - lo + 1,
                });
            }
            return;
        }
        let first_lo = intervals[0].0;
        let total_deleted: u32 = intervals.iter().map(|&(lo, hi)| hi - lo + 1).sum();
        let summary_op = sheetcore::structural::Structural::DeleteRows {
            at: first_lo,
            n: total_deleted,
        };
        let before = sheetcore::undo::snapshot_structure(&self.wb, idx, &summary_op);
        let pivots_before = self.wb.pivots.len();
        apply_delete_row_intervals_wb(&mut self.wb, idx, &intervals);
        let removed_pivots = pivots_before.saturating_sub(self.wb.pivots.len());
        let after = before.capture_after(&self.wb);
        let label = summary_op.label();
        let effects = sheetcore::tx::TxEffects {
            recalc: sheetcore::tx::RecalcScope::Full,
            invalidate_deps: true,
            invalidate_render_caches: true,
            coord_changed: true,
            structural: true,
            detached_sources: false,
            revision_deltas: Vec::new(),
            touched_sheets: vec![idx],
            new_focus: None,
        };
        self.commit_structure_tx(
            label.clone(),
            (idx, self.sel.0, self.sel.1),
            before,
            after,
            effects,
        );
        self.shift_collab_coordinates(idx, &summary_op);
        self.status = format!("{label}（已保留筛选隐藏行，可 Ctrl+Z 撤销）");
        if removed_pivots > 0 {
            self.status.push_str(&format!(
                "；已移除 {removed_pivots} 个源字段或区域被删除的透视表定义"
            ));
        }
    }

    /// 整行/整列拖拽移动（统一走结构快照、全簿重算与渲染/验证缓存失效）。
    pub(crate) fn move_axis_headers(
        &mut self,
        is_rows: bool,
        from: u32,
        n: u32,
        drop: u32,
    ) -> bool {
        if self.edit_blocked() {
            return false;
        }
        if self.doc.calc.deps_pending {
            self.status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
            return false;
        }
        if !self.finish_pending_edit() {
            return false;
        }
        let idx = self.sheet_idx;
        let axis = if is_rows {
            sheetcore::refs::Axis::Row
        } else {
            sheetcore::refs::Axis::Col
        };
        let Some(intent) = sheetcore::tx::TxIntent::from_axis_move(idx, axis, from, n, drop) else {
            return false;
        };
        if self.net.is_some() {
            match self.request_room_axis_permute(idx, axis, from, n, drop) {
                Ok(submitted) => return submitted,
                Err(reason) => {
                    self.status = reason;
                    return false;
                }
            }
        }
        let label = if is_rows { "移动行" } else { "移动列" };
        let pivots_before = self.wb.pivots.len();
        let (_entry_id, effects) = match self.execute_local_tx(
            intent,
            Some(label.to_string()),
            (idx, self.sel.0, self.sel.1),
        ) {
            Ok(ok) => ok,
            Err(sheetcore::tx::TxError::NoOp) => return false,
            Err(err) => {
                self.status = err.message().into();
                return false;
            }
        };
        let removed_pivots = pivots_before.saturating_sub(self.wb.pivots.len());
        self.status = if is_rows {
            format!("已把第 {}–{} 行移动到第 {} 行前", from + 1, from + n, drop + 1)
        } else {
            format!(
                "已把 {}–{} 列移动到 {} 列前",
                sheetcore::model::col_label(from),
                sheetcore::model::col_label(from + n - 1),
                sheetcore::model::col_label(drop)
            )
        };
        if removed_pivots > 0 {
            self.status.push_str(&format!(
                "；已移除 {removed_pivots} 个源字段或区域被破坏的透视表定义"
            ));
        }
        if effects.detached_sources {
            self.status
                .push_str("；部分数据源的绑定区域已失效，请重新选择区域并导入");
        }
        true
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
    fn insert_formula_at_caret(&mut self, formula: &str) {
        if self.editing.is_none() {
            // 不在编辑态时向导是「替换当前格」，不能把已有单元格文本当成前缀。
            self.begin_edit(Some(String::new()));
        }
        let Some(ed) = self.editing.as_mut() else {
            return;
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
    }

    /// UI-11.4：将当前编辑缓冲中的字符区间 `[start, end)` 原地替换为向导生成的公式（避免重复拼接）。
    /// 当 `span.0 > 0` 时表示替换复合公式中的嵌套函数调用，自动去掉多余的前导 `=`。
    fn replace_formula_span(&mut self, span: (usize, usize), formula: &str) {
        if self.editing.is_none() {
            self.insert_formula_at_caret(formula);
            return;
        }
        let Some(ed) = self.editing.as_mut() else {
            return;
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
        if !self.find.open {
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
        let Some(out) = rfd::FileDialog::new()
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
        let sheet = self.wb.sheet(self.sheet_idx);
        let key = (sheet.identity, self.workspace.wb_epoch, self.doc_gen);
        if let Some((_, groups)) = self.caches.outline_cache.as_ref().filter(|(k, _)| *k == key) {
            return groups.clone();
        }
        let groups = std::sync::Arc::new(OutlineGroups::from_sheet(sheet));
        self.caches.outline_cache = Some((key, groups.clone()));
        groups
    }

    /// 选区是不是「整列」（点列标选出来的：从第 1 行贯穿到末行且非全表）
    fn selection_is_columns(&self) -> bool {
        let (r1, c1, r2, c2) = self.sel_rect();
        r1 == 0 && r2 >= 1_048_000 && !(c1 == 0 && c2 >= 16_380)
    }

    fn record_outline_undo(
        &mut self,
        label: &str,
        before_rows: std::collections::HashMap<u32, u8>,
        before_cols: std::collections::HashMap<u32, u8>,
    ) {
        let si = self.sheet_idx;
        let after_rows = self.wb.sheet(si).row_levels.clone();
        let after_cols = self.wb.sheet(si).col_levels.clone();
        if before_rows != after_rows || before_cols != after_cols {
            self.commit_meta_tx(
                label,
                (si, self.sel.0, self.sel.1),
                sheetcore::undo::MetaEdit {
                    sheet: si,
                    outline: Some((before_rows, after_rows, before_cols, after_cols)),
                    ..Default::default()
                },
                sheetcore::tx::RecalcScope::None,
                false,
                Vec::new(),
            );
        }
    }

    /// 自动分级显示：扫描当前区域内的 SUBTOTAL/SUM 汇总行与汇总列，自动建立行/列分级大纲。
    fn auto_outline(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let si = self.sheet_idx;
        let before_rows = self.wb.sheet(si).row_levels.clone();
        let before_cols = self.wb.sheet(si).col_levels.clone();
        let Some((r1, c1, r2, c2)) = self.wb.sheet(si).used_bounds() else {
            self.status = "当前工作表没有可分级的数据".into();
            return;
        };
        let r2 = r2.min(r1 + 50_000);
        let c2 = c2.min(c1 + 500);
        let mut new_rows = self.wb.sheet(si).row_levels.clone();
        let mut new_cols = self.wb.sheet(si).col_levels.clone();
        let mut groups_added = 0usize;
        {
            let sh = self.wb.sheet(si);
            let mut detail_start: Option<u32> = None;
            for r in r1..=r2 {
                let is_sum_row = (c1..=c2).any(|c| {
                    sh.formula_of(r, c).is_some_and(|f| {
                        let u = f.to_ascii_uppercase();
                        u.contains("SUBTOTAL(") || u.contains("SUM(")
                    })
                });
                if is_sum_row {
                    if let Some(s) = detail_start.take() {
                        if r > s {
                            for rr in s..r {
                                let lv = new_rows.get(&rr).copied().unwrap_or(0).saturating_add(1).min(7);
                                new_rows.insert(rr, lv);
                            }
                            groups_added += 1;
                        }
                    }
                } else if (c1..=c2).any(|c| !matches!(sh.value(r, c), Value::Empty)) {
                    if detail_start.is_none() {
                        detail_start = Some(r);
                    }
                }
            }
            let mut col_start: Option<u32> = None;
            for c in c1..=c2 {
                let is_sum_col = (r1..=r2).any(|r| {
                    sh.formula_of(r, c).is_some_and(|f| {
                        let u = f.to_ascii_uppercase();
                        u.contains("SUBTOTAL(") || u.contains("SUM(")
                    })
                });
                if is_sum_col {
                    if let Some(s) = col_start.take() {
                        if c > s {
                            for cc in s..c {
                                let lv = new_cols.get(&cc).copied().unwrap_or(0).saturating_add(1).min(7);
                                new_cols.insert(cc, lv);
                            }
                            groups_added += 1;
                        }
                    }
                } else if (r1..=r2).any(|r| !matches!(sh.value(r, c), Value::Empty)) {
                    if col_start.is_none() {
                        col_start = Some(c);
                    }
                }
            }
        }
        if groups_added == 0 {
            self.status = "未检测到包含 SUM / SUBTOTAL 的汇总行或汇总列，无法自动分级".into();
            return;
        }
        {
            let sh = self.wb.sheet_mut(si);
            sh.row_levels = new_rows;
            sh.col_levels = new_cols;
            sh.layout_dirty = true;
        }
        self.record_outline_undo("自动分级显示", before_rows, before_cols);
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.status = format!("已自动建立 {groups_added} 组分级显示");
    }

    /// 清除工作表全部分级显示（支持 Ctrl+Z 撤销）
    fn clear_outline(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let si = self.sheet_idx;
        let before_rows = self.wb.sheet(si).row_levels.clone();
        let before_cols = self.wb.sheet(si).col_levels.clone();
        if before_rows.is_empty() && before_cols.is_empty() {
            self.status = "当前工作表没有分级显示".into();
            return;
        }
        {
            let sh = self.wb.sheet_mut(si);
            for r in before_rows.keys() {
                sh.hidden_rows_user.remove(r);
            }
            for c in before_cols.keys() {
                sh.hidden_cols.remove(c);
            }
            sh.row_levels.clear();
            sh.col_levels.clear();
            sh.layout_dirty = true;
        }
        self.record_outline_undo("清除分级显示", before_rows, before_cols);
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.status = "已清除全部分级显示".into();
    }

    /// 组合：整列选区组合列，其余组合行
    fn group_selection(&mut self) {
        if self.selection_is_columns() {
            self.group_cols();
        } else {
            self.group_rows();
        }
    }

    fn ungroup_selection(&mut self) {
        if self.selection_is_columns() {
            self.ungroup_cols();
        } else {
            self.ungroup_rows();
        }
    }

    fn group_cols(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let (_r1, c1, _r2, c2) = self.sel_rect();
        let si = self.sheet_idx;
        let before_rows = self.wb.sheet(si).row_levels.clone();
        let before_cols = self.wb.sheet(si).col_levels.clone();
        {
            let sh = self.wb.sheet_mut(si);
            for c in c1..=c2 {
                let next = sh.col_levels.get(&c).copied().unwrap_or(0).saturating_add(1).min(7);
                sh.col_levels.insert(c, next);
            }
            sh.layout_dirty = true;
        }
        self.record_outline_undo("组合列", before_rows, before_cols);
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.status = format!("已组合 {}~{} 列", col_label(c1), col_label(c2));
    }

    fn ungroup_cols(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let (_r1, c1, _r2, c2) = self.sel_rect();
        let si = self.sheet_idx;
        let before_rows = self.wb.sheet(si).row_levels.clone();
        let before_cols = self.wb.sheet(si).col_levels.clone();
        {
            let sh = self.wb.sheet_mut(si);
            for c in c1..=c2 {
                if let Some(l) = sh.col_levels.get(&c).copied() {
                    if l <= 1 {
                        sh.col_levels.remove(&c);
                    } else {
                        sh.col_levels.insert(c, l - 1);
                    }
                }
            }
            sh.layout_dirty = true;
        }
        self.record_outline_undo("取消组合列", before_rows, before_cols);
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.status = format!("已取消组合 {}~{} 列", col_label(c1), col_label(c2));
    }

    /// 组合：把选区整体升一级（Excel 的「组合」）
    fn group_rows(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let (r1, _c1, r2, _c2) = self.sel_rect();
        if r2 - r1 > 100_000 {
            self.status = "单次组合行数上限为 10 万行，请缩小选区范围".into();
            return;
        }
        let si = self.sheet_idx;
        let before_rows = self.wb.sheet(si).row_levels.clone();
        let before_cols = self.wb.sheet(si).col_levels.clone();
        {
            let sh = self.wb.sheet_mut(si);
            for r in r1..=r2 {
                let next = sh.row_levels.get(&r).copied().unwrap_or(0).saturating_add(1).min(7);
                sh.row_levels.insert(r, next);
            }
            sh.layout_dirty = true;
        }
        self.record_outline_undo("组合行", before_rows, before_cols);
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.status = format!("已组合第 {}~{} 行", r1 + 1, r2 + 1);
    }

    /// 取消组合：选区降一级，级别归零就从表里删掉
    fn ungroup_rows(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let (r1, _c1, r2, _c2) = self.sel_rect();
        let si = self.sheet_idx;
        let before_rows = self.wb.sheet(si).row_levels.clone();
        let before_cols = self.wb.sheet(si).col_levels.clone();
        {
            let sh = self.wb.sheet_mut(si);
            for r in r1..=r2 {
                if let Some(l) = sh.row_levels.get(&r).copied() {
                    if l <= 1 {
                        sh.row_levels.remove(&r);
                    } else {
                        sh.row_levels.insert(r, l - 1);
                    }
                }
            }
            sh.layout_dirty = true;
        }
        self.record_outline_undo("取消组合行", before_rows, before_cols);
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.status = format!("已取消组合第 {}~{} 行", r1 + 1, r2 + 1);
    }

    /// 隐藏/显示明细：选区落在哪个分级区域里，就收起/展开那个区域的明细行
    fn toggle_detail(&mut self, hide: bool) {
        // 整列选区走列的分级
        if self.selection_is_columns() {
            let (_r1, c1, _r2, c2) = self.sel_rect();
            let groups: Vec<(u32, u32, u8)> = self
                .outline_groups().cols.iter().copied()
                .filter(|(a, b, _)| !(*b < c1 || *a > c2))
                .collect();
            if groups.is_empty() {
                self.status = "选区不在任何列分级区域里".into();
                return;
            }
            {
                let sh = self.wb.sheet_mut(self.sheet_idx);
                for (a, b, _lv) in groups {
                    for c in a..=b {
                        if hide {
                            sh.hidden_cols.insert(c);
                        } else {
                            sh.hidden_cols.remove(&c);
                        }
                    }
                }
                sh.layout_dirty = true;
            }
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            self.status = if hide {
                "已隐藏列的明细".to_string()
            } else {
                "已显示列的明细".to_string()
            };
            return;
        }
        let (r1, _c1, r2, _c2) = self.sel_rect();
        let groups: Vec<(u32, u32, u8)> = self
            .outline_groups().rows.iter().copied()
            .filter(|(a, b, _)| !(*b < r1 || *a > r2))
            .collect();
        if groups.is_empty() {
            self.status = "选区不在任何分级区域里".into();
            return;
        }
        {
            let sh = self.wb.sheet_mut(self.sheet_idx);
            for (a, b, _lv) in groups {
                for r in a..=b {
                    if hide {
                        sh.hidden_rows_user.insert(r);
                    } else {
                        sh.hidden_rows_user.remove(&r);
                    }
                }
            }
            sh.layout_dirty = true;
        }
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.status = if hide {
            "已隐藏明细".to_string()
        } else {
            "已显示明细".to_string()
        };
    }

    /// 动态计算单元格右键菜单各行灰态（委托至 `ctx_menu_ops::build_cell_ctx_menu_rows`）
    pub(crate) fn cell_ctx_menu_rows(&self) -> Vec<CtxRow> {
        let current = self.selected_filter();
        let blocked = self.is_edit_blocked();
        let is_native_pivot = self.pivot_at_sel().is_some();
        let input = ctx_menu_ops::CellCtxMenuInput {
            has_filter: current.is_some(),
            filter_has_criteria: current.is_some_and(|f| f.has_any_active()),
            blocked,
            paste_ok: self.has_pasteable_clip() && !blocked,
            merge_ok: self.can_merge_selection() && !blocked,
            unmerge_ok: self.selection_has_merge() && !blocked,
            del_note_ok: self.selection_has_comment() && !blocked,
            del_dv_ok: self.selection_has_dv() && !blocked,
            del_link_ok: self.selection_has_hyperlink() && !blocked,
            del_obj_ok: self.selection_has_pictures_or_textboxes() && !blocked,
            is_native_pivot,
            is_ext_pivot: !is_native_pivot && self.external_pivot_at(self.sel).is_some(),
            pivot_sidebar_open: self.pivot_ui.desktop_sidebar_open(),
        };
        let native_rows = is_native_pivot.then(|| self.pivot_ctx_menu_rows());
        ctx_menu_ops::build_cell_ctx_menu_rows(&input, native_rows)
    }

    /// 动态计算行号/列标右键菜单各行灰态（委托至 `ctx_menu_ops::build_head_ctx_menu_rows`）
    pub(crate) fn head_ctx_menu_rows(&self, is_col: bool) -> Vec<CtxRow> {
        let blocked = self.is_edit_blocked();
        let (can_hide, can_unhide) = ctx_menu_ops::compute_head_hide_caps(
            self.wb.sheet(self.sheet_idx),
            self.sel_rect(),
            is_col,
            blocked,
        );
        let input = ctx_menu_ops::HeadCtxMenuInput {
            is_col,
            blocked,
            paste_ok: self.has_pasteable_clip() && !blocked,
            del_note_ok: self.selection_has_comment() && !blocked,
            del_dv_ok: self.selection_has_dv() && !blocked,
            del_link_ok: self.selection_has_hyperlink() && !blocked,
            del_obj_ok: self.selection_has_pictures_or_textboxes() && !blocked,
            can_hide,
            can_unhide,
        };
        ctx_menu_ops::build_head_ctx_menu_rows(&input)
    }

    /// 动态计算工作表标签右键菜单各行灰态（委托至 `ctx_menu_ops::build_tab_ctx_menu_rows`）
    pub(crate) fn tab_ctx_menu_rows(&self, _idx: usize) -> Vec<CtxRow> {
        ctx_menu_ops::build_tab_ctx_menu_rows(
            &self.wb,
            self.sheet_structure_unavailable_reason().is_none(),
        )
    }

    /// 执行右键菜单动作（委托至 `ctx_menu_ops::run_ctx_menu_action`）
    fn ctx_menu_run(&mut self, act: CtxAct, idx: usize, ctx: &egui::Context) {
        ctx_menu_ops::run_ctx_menu_action(self, act, idx, ctx);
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

    /// 首页：通顶侧栏 + 四宫格快捷入口卡片 + 自适应全高「最近打开」列表
    fn home_page(&mut self, ui: &mut egui::Ui) {
        let _ = self.ensure_recent_cache();
        let actions = {
            let recent_entries = self.app.recent_cache.as_deref().unwrap_or(&[]);
            let mut hctx = home_page::HomePageCtx {
                has_open_workbook: self.workspace.has_open_workbook,
                modal_blocking_escape: self.dialogs.collab_chart_app.about_open
                    || self.dialogs.collab_chart_app.help_open
                    || self.dialogs.collab_chart_app.profile_open,
                home_query: &mut self.app.home_query,
                recent_entries,
                home_thumbs: &mut self.app.home_thumbs,
            };
            home_page::show_home_page(ui, &mut hctx)
        };
        for act in actions {
            match act {
                home_page::HomePageAction::OpenAbout => {
                    self.dialogs.collab_chart_app.about_open = true;
                }
                home_page::HomePageAction::TogglePin(p) => {
                    recent::toggle_pin(&p);
                    self.app.recent_cache = None;
                    self.app.tree.set_recent(recent::load());
                }
                home_page::HomePageAction::RemoveRecent(p) => {
                    recent::forget(&p);
                    self.app.recent_cache = None;
                    self.app.tree.set_recent(recent::load());
                }
                home_page::HomePageAction::PruneMissingRecent => {
                    let removed = recent::prune_missing_manual();
                    self.app.recent_cache = None;
                    self.app.tree.set_recent(recent::load());
                    self.status = if removed > 0 {
                        format!("已清理 {removed} 条失效的本地文件记录（网络共享盘路径已保留）")
                    } else {
                        "没有可清理的失效本地文件记录".into()
                    };
                }
                home_page::HomePageAction::OpenAiFromHome => {
                    if !self.workspace.has_open_workbook {
                        self.new_document();
                    } else {
                        self.workspace.show_start = false;
                    }
                    self.toggle_ai_assistant(Some(true));
                }
                home_page::HomePageAction::OpenMembersFromHome => {
                    self.dialogs.collab_chart_app.members_open = true;
                }
                home_page::HomePageAction::ReturnToWorkbook => {
                    self.workspace.show_start = false;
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
                home_page::HomePageAction::CreateFromTemplate(k) => {
                    self.create_from_template(k);
                }
                home_page::HomePageAction::OpenDialog => {
                    self.open_dialog();
                }
            }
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
    fn restart_for_update_now(&mut self, ctx: &egui::Context) { doc_io::tabs::restart_for_update_now(self, ctx); }
    fn trigger_restart_into_updated_exe(&mut self, ctx: &egui::Context) { doc_io::tabs::trigger_restart_into_updated_exe(self, ctx); }
    fn update_probe(&mut self, ctx: &egui::Context) { doc_io::tabs::update_probe(self, ctx); }
    fn update_dialog(&mut self, ctx: &egui::Context) { doc_io::dialogs::update_dialog(self, ctx); }


    /// 用全新空白文档状态替换活动工作簿，保留跨标签全局通知（`target_doc_uid == None`）。
    pub(crate) fn install_blank_doc_state(&mut self, wb: Workbook) { doc_io::tabs::install_blank_doc_state(self, wb); }

    /// 切换文档或重置工作簿时统一清理全部单文档瞬态 UI、对象选区、重复动作、对话框与查找任务。
    /// `preserve_edit == true` 用于跨工作簿公式点选 / 函数向导区域拾取，必须保留 `editing`、`edit_*` 与 `fn_wizard`/`wiz_pick*`。
    pub(crate) fn clear_transient_state_on_doc_switch(&mut self, preserve_edit: bool) {
        self.pivot_ui.clear_transient_on_doc_switch();
        self.cancel_layout_drags();
        self.drop_merge_confirmation();
        self.interaction.on_doc_switch_reset();
        self.editor.on_doc_switch_reset(preserve_edit);
        self.clipboard.on_doc_switch_reset();
        self.find_jobs.on_doc_switch_reset();
        self.find.clear_session_transient();
        self.chrome.on_doc_switch_reset();
        self.dialogs.close_doc_bound_on_switch(preserve_edit);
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
        use std::sync::atomic::Ordering;
        if let Some(c) = self.tasks.recalc_cancel.as_ref() {
            c.store(true, Ordering::Relaxed);
            self.status = "切换文档，已取消未完成的重算".into();
        }
        if let Some(c) = self.doc.calc.bg_recalc_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        self.doc.calc.bg_recalc_rx = None;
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
    pub(crate) fn move_tab(&mut self, from: usize, to: usize) -> bool { doc_io::tabs::move_tab(self, from, to) }
    fn open_in_new_tab(&mut self, path: PathBuf) { doc_io::tabs::open_in_new_tab(self, path); }
    fn find_tab_by_uid(&self, uid: u64) -> Option<usize> { doc_io::tabs::find_tab_by_uid(self, uid) }
    pub(crate) fn request_close_tab(&mut self, idx: usize) { doc_io::tabs::request_close_tab(self, idx); }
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

/// 修订记录里的时间：只显示相对量，省掉时区换算
pub(crate) fn rel_time(ts: u64) -> String {
    let now = sheetcore::revision::now_ms();
    let d = now.saturating_sub(ts) / 1000;
    match d {
        0..=59 => "刚刚".to_string(),
        60..=3599 => format!("{} 分钟前", d / 60),
        3600..=86399 => format!("{} 小时前", d / 3600),
        _ => format!("{} 天前", d / 86400),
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
}

struct HostHeartbeatShared {
    stopped: bool,
    wake_now: bool,
    user_name: String,
    wake_ctx: Option<egui::Context>,
    conflict_winner: Option<session_lock::LockInfo>,
    fw_blocked_update: Option<Option<String>>,
}

/// 独立宿主后台心跳线程：与活动标签页渲染解耦，即使切到其他标签页（`TabSlot::Parked`）、
/// 窗口最小化或弹出系统阻塞对话框，仍每 5 秒续期 `.lock`/`.elect` 并执行双宿主脑裂裁决；
/// `stop()` 会先同步唤醒并回收后台线程，杜绝退出/关闭/降级后“复活”已删除的 `.lock`。
pub(crate) struct HostHeartbeat {
    pub(crate) path: PathBuf,
    pub(crate) session_id: String,
    shared: std::sync::Arc<(std::sync::Mutex<HostHeartbeatShared>, std::sync::Condvar)>,
    #[allow(dead_code)]
    beat_count: std::sync::Arc<std::sync::atomic::AtomicU64>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl HostHeartbeat {
    pub(crate) const DEFAULT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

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
        let shared = std::sync::Arc::new((
            std::sync::Mutex::new(HostHeartbeatShared {
                stopped: false,
                wake_now: false,
                user_name,
                wake_ctx,
                conflict_winner: None,
                fw_blocked_update: None,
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
        let handle = std::thread::spawn(move || {
            let mut do_beat_now = initial_write_immediately;
            let mut last_blocked: Option<String> = None;
            loop {
                let user_name = {
                    let (lock, cvar) = &*worker_shared;
                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    let dead_net = net_alive
                        .as_ref()
                        .is_some_and(|a| !a.load(std::sync::atomic::Ordering::Acquire));
                    if !do_beat_now && !g.stopped && !dead_net && !g.wake_now {
                        let (g2, _) = cvar
                            .wait_timeout(g, interval)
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
                    g.user_name.clone()
                };

                let peer_count = peer_counter.as_ref().map(|f| f().max(1)).unwrap_or(1);

                // 1) 双宿主脑裂检测：绝不因跨机时钟偏差（!is_fresh）忽视存活的 TCP 可达宿主，
                //    也绝不向已离线/不可达的旧锁降级；按房间人数优先 + 确定性时间/会话号裁决。
                let observed = session_lock::read(&worker_path);
                let rival = observed.as_ref().filter(|existing| {
                    !session_lock::is_owned_by_session(existing, Some(&worker_session))
                        && session_lock::probe_host_for_file(&worker_path, existing)
                            == session_lock::HostLiveness::Reachable
                });
                if let Some(existing) = rival {
                    if !session_lock::wins_tiebreak_with_peers(
                        started_ms,
                        &worker_session,
                        Some(peer_count),
                        existing,
                    ) {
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
                            g.conflict_winner = Some(existing.clone());
                            if last_blocked.is_some() {
                                g.fw_blocked_update = Some(None);
                            }
                            g.wake_ctx.clone()
                        };
                        if let Some(ctx) = wake {
                            ctx.request_repaint();
                        }
                        // 裁决落败后立即停止覆写 `.lock`/`.elect`，等待 UI 完成降级并调用 `stop()`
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
                        return;
                    }
                }

                if is_stopped(&worker_shared, &net_alive) {
                    return;
                }

                // 2) 刷新 `.lock`（含实时人数）与 `.elect`
                let ips = session_lock::local_lan_ips();
                let addr = format!("{}:{port}", ips[0]);
                let hosts: Vec<String> = ips.iter().map(|ip| format!("{ip}:{port}")).collect();
                let _ = session_lock::publish_session_card(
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
                        won_tiebreak: rival.is_some(),
                    },
                );
                if is_stopped(&worker_shared, &net_alive) {
                    session_lock::remove_for_session(&worker_path, &worker_session);
                    session_lock::release_election_for(&worker_path, &worker_session);
                    return;
                }
                session_lock::refresh_election(&worker_path, &worker_session);
                if is_stopped(&worker_shared, &net_alive) {
                    session_lock::remove_for_session(&worker_path, &worker_session);
                    session_lock::release_election_for(&worker_path, &worker_session);
                    return;
                }
                worker_beats.fetch_add(1, std::sync::atomic::Ordering::Release);

                // 3) 轮询防火墙受阻提示 `.fw`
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
                    if blocked != last_blocked {
                        last_blocked = blocked.clone();
                        g.fw_blocked_update = Some(blocked);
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
        let (lock, _) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        HostHeartbeatStatus {
            conflict_winner: g.conflict_winner.take(),
            fw_blocked_update: g.fw_blocked_update.take(),
        }
    }

    pub(crate) fn stop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.stopped = true;
            cvar.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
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
}

impl SessionMonitorConfig {
    /// 校验后台发现事件是否仍属于当前文档与连接态（忽略显示名 `my_name` 变更，避免改名丢弃发现事件）。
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
}

enum SessionMonitorCmd {
    Update(SessionMonitorConfig),
    Stop,
}

enum SessionMonitorEvent {
    RemoteEditor(Option<String>),
    FailoverPromote,
    FailoverJoin(session_lock::LockInfo),
    JoinDiscovered(session_lock::LockInfo),
    ProbeFailed { disp: String },
    AutoHost { prev_expired: Option<String> },
}

pub(crate) struct SessionMonitor {
    cmd_tx: std::sync::mpsc::Sender<SessionMonitorCmd>,
    evt_rx: std::sync::mpsc::Receiver<(SessionMonitorConfig, SessionMonitorEvent)>,
    last_cfg: SessionMonitorConfig,
}

impl SessionMonitor {
    fn start(initial: SessionMonitorConfig, wake: egui::Context) -> Self {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (evt_tx, evt_rx) = std::sync::mpsc::channel();
        let worker_cfg = initial.clone();
        std::thread::spawn(move || {
            let mut cfg = worker_cfg;
            let mut last_editor: Option<String> = None;
            let mut last_auto_check: Option<std::time::Instant> = None;
            let mut fast_retry = false;
            loop {
                let active_path = if !cfg.connected || cfg.room_lost {
                    cfg.path.clone()
                } else {
                    None
                };
                if let Some(ref path) = active_path {
                    let send_event = |event| evt_tx.send((cfg.clone(), event));
                    let info = session_lock::read(path);
                    let foreign_info = info.as_ref().filter(|i| {
                        !session_lock::is_owned_by_session(i, cfg.my_session.as_deref())
                    });
                    let due_interval = if fast_retry {
                        std::time::Duration::from_millis(450)
                    } else {
                        std::time::Duration::from_millis(1900)
                    };
                    let auto_due = last_auto_check
                        .map(|t| t.elapsed() >= due_interval)
                        .unwrap_or(true);
                    let mut probed_liveness: Option<session_lock::HostLiveness> = None;
                    let mut next_fast_retry = false;

                    if cfg.auto_share && !cfg.hosting && auto_due {
                        last_auto_check = Some(std::time::Instant::now());
                        let can_auto = cfg.auto_share
                            && (cfg.auto_share_forced || session_lock::is_network_path(path));
                        if cfg.room_lost && cfg.connected {
                            match foreign_info {
                                None => {
                                    if info.is_none() && can_auto {
                                        if session_lock::has_fresh_election(path) {
                                            // 对端刚抢到 `.elect` 正准备写 `.lock`，先短等 500ms 避免频繁向 UI 派发无效接任
                                            next_fast_retry = true;
                                        } else {
                                            if send_event(SessionMonitorEvent::FailoverPromote).is_err() {
                                                break;
                                            }
                                            wake.request_repaint();
                                        }
                                    }
                                }
                                Some(i) => {
                                    let liveness = session_lock::probe_host_for_file(path, i);
                                    probed_liveness = Some(liveness);
                                    match liveness {
                                        session_lock::HostLiveness::Reachable => {
                                            let different_room = (!i.session.is_empty()
                                                && i.session != cfg.cur_room_id)
                                                || !i.matches_addr(&cfg.cur_addr);
                                            if different_room {
                                                if send_event(SessionMonitorEvent::FailoverJoin(
                                                    i.clone(),
                                                ))
                                                .is_err()
                                                {
                                                    break;
                                                }
                                                wake.request_repaint();
                                            }
                                        }
                                        session_lock::HostLiveness::Dead => {
                                            if can_auto {
                                                if send_event(SessionMonitorEvent::FailoverPromote)
                                                    .is_err()
                                                {
                                                    break;
                                                }
                                                wake.request_repaint();
                                            }
                                        }
                                        session_lock::HostLiveness::UnreachableButFresh => {}
                                    }
                                }
                            }
                        } else if !cfg.connected {
                            if let Some(i) = foreign_info {
                                let liveness = session_lock::probe_host_for_file(path, i);
                                probed_liveness = Some(liveness);
                                match liveness {
                                    session_lock::HostLiveness::Reachable => {
                                        // 即使跨机时钟偏差导致 `!is_fresh`，TCP 可达即确认宿主存活并直接加入；
                                        // 重读 `.lock` 获取最新卡信息，若遇 SMB 瞬时读空则回退已探测通过的 `i`。
                                        let join_target = match session_lock::read(path) {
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
                                                ) && session_lock::probe_host_for_file(path, &i2)
                                                    == session_lock::HostLiveness::Reachable =>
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
                                        let spec = i.join_spec();
                                        let disp =
                                            spec.split(',').next().unwrap_or(&spec).to_string();
                                        session_lock::write_join_blocked_hint(path, &cfg.my_name);
                                        eprintln!("[net] 探测失败 {spec}");
                                        if send_event(SessionMonitorEvent::ProbeFailed { disp })
                                            .is_err()
                                        {
                                            break;
                                        }
                                        wake.request_repaint();
                                    }
                                    session_lock::HostLiveness::Dead => {
                                        if can_auto {
                                            // 绝不透传 `Some(i.session)` 绕过 `UnreachableButFresh` 保护；
                                            // 真正 Dead 的旧宿主在 `claim_election_takeover(..., None)` 内已原子回收。
                                            if send_event(SessionMonitorEvent::AutoHost {
                                                prev_expired: None,
                                            })
                                            .is_err()
                                            {
                                                break;
                                            }
                                            wake.request_repaint();
                                        }
                                    }
                                }
                            } else if can_auto {
                                if session_lock::has_fresh_election(path) {
                                    // 对端刚抢到 `.elect` 正准备写 `.lock`（尤其是 UNC 路径），先等 500ms 避免向 UI 线程派发无效 AutoHost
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
                            }
                        }
                    }

                    if !cfg.connected {
                        let ed = foreign_info.and_then(|i| {
                            let live = match probed_liveness {
                                Some(session_lock::HostLiveness::Reachable)
                                | Some(session_lock::HostLiveness::UnreachableButFresh) => true,
                                Some(session_lock::HostLiveness::Dead) => false,
                                None => {
                                    session_lock::is_fresh(i)
                                        || (auto_due
                                            && session_lock::probe_host_for_file(path, i)
                                                != session_lock::HostLiveness::Dead)
                                }
                            };
                            if !live {
                                None
                            } else if i.user.is_empty() {
                                Some(i.machine.clone())
                            } else {
                                Some(i.user.clone())
                            }
                        });
                        if ed != last_editor {
                            last_editor = ed.clone();
                            if send_event(SessionMonitorEvent::RemoteEditor(ed)).is_err() {
                                break;
                            }
                            wake.request_repaint();
                        }
                    } else if last_editor.is_some() {
                        last_editor = None;
                    }

                    fast_retry = next_fast_retry;
                    let wait_dur = if fast_retry {
                        std::time::Duration::from_millis(500)
                    } else {
                        std::time::Duration::from_secs(2)
                    };
                    match cmd_rx.recv_timeout(wait_dur) {
                        Ok(SessionMonitorCmd::Update(next)) => {
                            if next.path != cfg.path
                                || next.room_lost != cfg.room_lost
                                || next.connected != cfg.connected
                                || next.cur_room_id != cfg.cur_room_id
                            {
                                last_auto_check = None;
                                fast_retry = false;
                            }
                            cfg = next;
                            while let Ok(cmd) = cmd_rx.try_recv() {
                                match cmd {
                                    SessionMonitorCmd::Update(n) => {
                                        if n.path != cfg.path
                                            || n.room_lost != cfg.room_lost
                                            || n.connected != cfg.connected
                                            || n.cur_room_id != cfg.cur_room_id
                                        {
                                            last_auto_check = None;
                                            fast_retry = false;
                                        }
                                        cfg = n;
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
                    fast_retry = false;
                    match cmd_rx.recv() {
                        Ok(SessionMonitorCmd::Update(next)) => {
                            if next.path != cfg.path
                                || next.room_lost != cfg.room_lost
                                || next.connected != cfg.connected
                                || next.cur_room_id != cfg.cur_room_id
                            {
                                last_auto_check = None;
                            }
                            cfg = next;
                            while let Ok(cmd) = cmd_rx.try_recv() {
                                match cmd {
                                    SessionMonitorCmd::Update(n) => {
                                        if n.path != cfg.path
                                            || n.room_lost != cfg.room_lost
                                            || n.connected != cfg.connected
                                            || n.cur_room_id != cfg.cur_room_id
                                        {
                                            last_auto_check = None;
                                        }
                                        cfg = n;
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
        }
    }

    fn stop(self) {
        let _ = self.cmd_tx.send(SessionMonitorCmd::Stop);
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
        if let Some(mon) = self.app.session_monitor.take() {
            mon.stop();
        }
        if let Some(mut hb) = self.doc.collab.host_heartbeat.take() {
            hb.stop();
        }
        self.release_lock();
        // 退出时仅撤掉归属自身的占用卡与选主卡，并礼貌关闭网络连接，绝不误删其他宿主的活跃卡片
        let host_session = self
            .net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| n.session_id.clone());
        if let Some(n) = self.net.take() {
            n.shutdown();
        }
        if let Some(sess) = host_session {
            if let Some(p) = self.wb.path.clone() {
                session_lock::remove_for_session(&p, &sess);
                session_lock::release_election_for(&p, &sess);
                eprintln!("[net] 已撤下占用卡");
            }
        }
        // 同时停掉并清理所有后台挂起标签页的宿主心跳与占用卡，防止关窗残留死卡或线程泄漏
        for tab in &mut self.workspace.tabs {
            if let TabSlot::Parked(doc) = tab {
                Self::stop_parked_doc_session(doc);
            }
        }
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
            || self.chrome.dialog_modal
            || self.dialogs.page_setup.print_preview
            || self.chrome.palette_open
            || self.chrome.keytips
            || self.chrome.file_menu_open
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
            || self.ai.open
            || self.comments_panel.open
            || self.app.tree_open
            || self.pivot_ui.sidebar_open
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
            || self.chart_studio.sidebar_open
            || self.chart_studio.wizard.is_some()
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
            || self.app.recovery_dlg_open
            || self.app.recovery_pw.is_some()
            || self.doc.load.show_load_diag
            || self.dialogs.formula.xlink_dlg
            || self.dialogs.cell_sheet.cf_mgr
            || self.dialogs.cell_sheet.cf_quick
            || self.dialogs.data.dv_quick
            || self.dialogs.data.dv_edit.is_some()
            || self.editor.dv_alert.is_some()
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
            || self.dialogs.data.fc_dlg.is_some()
            || self.dialogs.data.st_dlg.is_some()
            || self.dialogs.data.ff_dlg.is_some()
            || self.dialogs.data.cs_dlg.is_some()
            || self.dialogs.security.protect_dlg.is_some()
            || self.dialogs.security.pw_prompt.is_some()
            || self.dialogs.security.modify_password_prompt.is_some()
            || self.dialogs.security.enc_dlg.is_some()
            || self.dialogs.cell_sheet.rich_dlg.is_some()
            || self.dialogs.security.resign_dialog.is_some()
            || self.dialogs.security.native_edit_dialog.is_some()
            || self.dialogs.data.wps_data_dialog.is_some()
            || self.dialogs.data.csv_dlg.is_some()
            || self.dialogs.data.csv_export_dlg.is_some()
            || self.dialogs.collab_chart_app.pic_crop_dlg.is_some()
            || self.dialogs.collab_chart_app.macro_run_dlg.is_some()
            || self.dialogs.collab_chart_app.macro_win.is_some()
            || self.dialogs.cell_sheet.rename_sheet.is_some()
            || self.dialogs.cell_sheet.fill_series_dlg.is_some()
            || self.dialogs.cell_sheet.cf_rule_dlg.is_some()
            || self.workspace.tab_close_confirm.is_some()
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
            | ((self.comments_panel.open as u64) << 20)
            | ((self.app.tree_open as u64) << 21)
            | ((self.pivot_ui.sidebar_open as u64) << 22)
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
            | ((self.chart_studio.sidebar_open as u64) << 36)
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
            | ((self.app.recovery_dlg_open as u64) << 58)
            | ((self.app.recovery_pw.is_some() as u64) << 59)
            | ((self.doc.load.show_load_diag as u64) << 60)
            | ((self.dialogs.formula.xlink_dlg as u64) << 61)
            | ((self.dialogs.cell_sheet.cf_mgr as u64) << 62)
            | ((self.dialogs.cell_sheet.cf_quick as u64) << 63);
        mix(bits1);
        let bits2: u64 = (self.dialogs.data.dv_quick as u64)
            | ((self.dialogs.data.dv_edit.is_some() as u64) << 1)
            | ((self.editor.dv_alert.is_some() as u64) << 2)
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
            | ((self.dialogs.security.pw_prompt.is_some() as u64) << 36)
            | ((self.dialogs.security.modify_password_prompt.is_some() as u64) << 37)
            | ((self.dialogs.security.enc_dlg.is_some() as u64) << 38)
            | ((self.dialogs.cell_sheet.rich_dlg.is_some() as u64) << 39)
            | ((self.dialogs.security.resign_dialog.is_some() as u64) << 40)
            | ((self.dialogs.security.native_edit_dialog.is_some() as u64) << 41)
            | ((self.dialogs.data.wps_data_dialog.is_some() as u64) << 42)
            | ((self.dialogs.data.csv_dlg.is_some() as u64) << 43)
            | ((self.dialogs.data.csv_export_dlg.is_some() as u64) << 44)
            | ((self.dialogs.collab_chart_app.pic_crop_dlg.is_some() as u64) << 45)
            | ((self.dialogs.collab_chart_app.macro_run_dlg.is_some() as u64) << 46)
            | ((self.dialogs.collab_chart_app.macro_win.is_some() as u64) << 47)
            | ((self.dialogs.cell_sheet.rename_sheet.is_some() as u64) << 48)
            | ((self.dialogs.cell_sheet.fill_series_dlg.is_some() as u64) << 49)
            | ((self.dialogs.cell_sheet.cf_rule_dlg.is_some() as u64) << 50)
            | ((self.workspace.tab_close_confirm.is_some() as u64) << 51)
            | ((self.app.update_ui.dialog_open as u64) << 52);
        mix(bits2);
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
            overlay_fp: self.overlay_state_fingerprint(),
        }
    }

}

impl eframe::App for SheetApp {
    /// 背景清屏色：默认 eframe 用透明，任何没被面板覆盖的缝都会变成黑块。
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        let c = visuals.panel_fill;
        [
            c.r() as f32 / 255.0,
            c.g() as f32 / 255.0,
            c.b() as f32 / 255.0,
            1.0,
        ]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        frame_pipeline::run_frame(self, ctx, _frame.info().cpu_usage);
    }
}

impl frame_pipeline::FramePipelineHost for SheetApp {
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
            comments_panel: &self.comments_panel,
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
    fn run_phase1_async_polls(&mut self, ctx: &egui::Context) {
        self.poll_silent_recalc();
        self.refresh_diagnostics(ctx);
        self.commit_edit_before_close(ctx);
        self.poll_net();
        self.poll_queued_paste();
        self.poll_open();
        self.poll_reorder();
        self.sync_history();
        self.sync_coord_epoch_side_effects();
        self.poll_save();
        self.poll_audit_async_with_ctx(Some(ctx));
        self.tick_autosave(Some(ctx));
        self.poll_auto_xlinks(ctx);
        self.poll_bg_import_and_macro(ctx);
        self.start_silent_recalc(ctx);
    }

    fn run_phase2_pre_probe_dialogs(&mut self, ctx: &egui::Context) {
        self.dv_dialog(ctx);
        self.xlink_dialog(ctx);
        self.link_dialog(ctx);
        self.fn_wizard_dialog(ctx);
        self.revision_panel(ctx);
        self.draw_audit_dialogs(ctx);
        self.note_dialog(ctx);
        self.hyperlink_dialog(ctx);
        self.csv_export_dialog(ctx);
        self.pic_crop_dialog(ctx);
        self.macro_run_dialog(ctx);
        self.tick_session_monitor(ctx);
        self.poll_open_requests(ctx);
        self.update_probe(ctx);
        self.update_dialog(ctx);
        self.update_window_title(ctx);
        self.filter_dialog(ctx);
        self.dedup_dialog(ctx);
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
        self.show_wps_data_tools(ctx);
        self.draw_chart_create_wizard(ctx);
        self.draw_chart_inline_title_modal(ctx);
        self.show_compare_window(ctx);
        self.show_workbook_windows(ctx);
        self.draw_modern_chart_manager(ctx);
        self.macro_window(ctx);
        self.poll_find_scan();
    }
    fn run_phase2_find_and_data_dialogs(&mut self, ctx: &egui::Context) {
        self.poll_navigation(ctx);
        self.find_dialog(ctx);
        self.find_all_window(ctx);
        self.sort_warn_dialog(ctx);
        self.data_dialog(ctx);
        self.cf_manager(ctx);
        self.cf_quick_window(ctx);
        self.dv_quick_window(ctx);
    }
    fn run_phase2_post_preview_dialogs_and_pivot_polls(&mut self, ctx: &egui::Context) {
        self.page_setup_dialog(ctx);
        self.print_preview_window(ctx);
        self.members_window(ctx);
        self.refresh_invalid(ctx);
        self.rename_dialog(ctx);
        self.format_dialog(ctx);
        self.rich_dialog(ctx);
        self.paste_special_dialog(ctx);
        self.draw_goto_dlg(ctx);
        self.draw_fill_series_dlg(ctx);
        self.draw_cf_rule_dlg(ctx);
        self.account_window(ctx);
        self.about_window(ctx);
        self.help_window(ctx);
        self.tab_close_confirm_dialog(ctx);
        self.poll_bg_panic();
        self.poll_async_ui_jobs();
        self.tick_recovery(ctx);
        self.zoom_dialog(ctx);
        self.watch_window(ctx);
        self.header_footer_dialog(ctx);
        self.spark_dialog(ctx);
        self.tb_dialog(ctx);
        self.poll_pivot_model_bg();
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
        }
    }
    fn run_phase2_tool_and_overlay_dialogs(&mut self, ctx: &egui::Context) {
        self.forecast_dialog(ctx);
        self.subtotal_dialog(ctx);
        self.flashfill_dialog(ctx);
        self.consolidate_dialog(ctx);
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
        self.goal_window(ctx);
        self.solver_window(ctx);
        self.dtable_window(ctx);
        self.adv_filter_dialog(ctx);
        self.scenario_window(ctx);
        self.name_manager_window(ctx);
        self.protect_dialog(ctx);
        self.load_diag_ui(ctx);
        self.draw_resign_dialog(ctx);
        self.draw_native_edit_dialog(ctx);
        self.csv_dlg_ui(ctx);
        self.csv_job_ui(ctx);
        self.password_prompt_ui(ctx);
        self.encrypt_dialog_ui(ctx);
        self.size_dialog(ctx);
        self.options_dialog(ctx);
        self.shift_cells_dialog(ctx);
        self.eval_formula_dialog(ctx);
        self.draw_cross_trace_popup(ctx);
        self.draw_undo_history_popup(ctx);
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
    fn is_delegated_collab_client(&self) -> bool { SheetApp::is_delegated_collab_client(self) }
    fn command_enabled(&self, action: &str) -> bool { SheetApp::command_enabled(self, action) }
    fn command_exec(&mut self, action: &str, ctx: &egui::Context) { SheetApp::command_exec(self, action, ctx); }
    fn toggle_comments_panel(&mut self) { SheetApp::toggle_comments_panel(self); }
    fn toggle_ai_assistant(&mut self, force_open: Option<bool>) { SheetApp::toggle_ai_assistant(self, force_open); }
    fn open_firewall_port(&mut self) { SheetApp::open_firewall_port(self); }
    fn matching_defined_name_for_sel(&self) -> Option<String> { SheetApp::matching_defined_name_for_sel(self) }
    fn sel_rect(&self) -> (u32, u32, u32, u32) { SheetApp::sel_rect(self) }
    fn goto_name(&mut self) { SheetApp::goto_name(self); }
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
    fn selection_stats_label(&mut self, ctx: &egui::Context, rects: &[(u32, u32, u32, u32)], area: u64, mask: u8) -> String {
        SheetApp::selection_stats_label(self, ctx, rects, area, mask)
    }
    fn set_zoom_interactive(&mut self, zoom: f32, ctx: &egui::Context) { SheetApp::set_zoom_interactive(self, zoom, ctx); }
    fn toggle_spotlight(&mut self) { SheetApp::toggle_spotlight(self); }
    fn draw_audit_status_pill(&mut self, ui: &mut egui::Ui) { SheetApp::draw_audit_status_pill(self, ui); }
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
    fn draw_ai_panel(&mut self, ctx: &egui::Context) { SheetApp::draw_ai_panel(self, ctx); }
    fn draw_comments_panel(&mut self, ctx: &egui::Context) { SheetApp::draw_comments_panel(self, ctx); }
    fn draw_pivot_sidebar(&mut self, ctx: &egui::Context) { SheetApp::draw_pivot_sidebar(self, ctx); }
    fn draw_chart_studio_sidebar(&mut self, ctx: &egui::Context) { SheetApp::draw_chart_studio_sidebar(self, ctx); }

    fn has_any_non_grid_overlay(&self) -> bool { SheetApp::has_any_non_grid_overlay(self) }
    fn center_chrome_key(&self) -> CenterChromeKey { SheetApp::center_chrome_key(self) }
    fn handle_command_keys(&mut self, ctx: &egui::Context) -> bool { SheetApp::handle_command_keys(self, ctx) }
    fn home_page(&mut self, ui: &mut egui::Ui) { SheetApp::home_page(self, ui); }
    fn handle_keys(&mut self, ctx: &egui::Context) { SheetApp::handle_keys(self, ctx); }
    fn draw_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) { SheetApp::draw_grid(self, ui, ctx); }
    fn backstage_ui(&mut self, ctx: &egui::Context) { SheetApp::backstage_ui(self, ctx); }

    fn commit_edit_before_close(&mut self, ctx: &egui::Context) { SheetApp::commit_edit_before_close(self, ctx); }
    fn advance_save_and_exit(&mut self, ctx: &egui::Context) { SheetApp::advance_save_and_exit(self, ctx); }
    fn recalc_async(&mut self, sheet: Option<usize>) { SheetApp::recalc_async(self, sheet); }
    fn save(&mut self, force_dialog: bool) { SheetApp::save(self, force_dialog); }
}

/// 一条 Excel 风格滚动条：17px 厚，两端有三角箭头，中间是灰色滑块
fn scrollbar(
    ui: &mut egui::Ui,
    id: &str,
    rect: Rect,
    horizontal: bool,
    scroll: &mut f32,
    total: f32,
    view: f32,
) {
    if rect.width() < 12.0 || rect.height() < 12.0 {
        return;
    }
    let sb_id = egui::Id::new(("scrollbar", id));
    let latch_id = sb_id.with("latch");
    let resp = ui.interact(rect, sb_id, Sense::click_and_drag());
    let pal = theme::palette();
    let track_bg = if pal.theme == theme::AppTheme::HighContrast { pal.header_bg } else { pal.page_bg };
    let p = ui.painter();
    p.rect_filled(rect, if horizontal { 6.0 } else { 0.0 }, track_bg);
    if !horizontal && pal.theme == theme::AppTheme::HighContrast {
        p.line_segment([rect.left_top(), rect.left_bottom()], Stroke::new(1.0, pal.card_border));
    }
    // 两端箭头按钮（细线 V 形，替代生硬的实心黑三角）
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
    let arrow_st = Stroke::new(1.15, pal.text_weak);
    for (i, ar) in [a1, a2].iter().enumerate() {
        let c = ar.center();
        let dir = if i == 0 { -1.0 } else { 1.0 };
        if horizontal {
            p.line_segment([egui::pos2(c.x - dir * 1.4, c.y - 2.8), egui::pos2(c.x + dir * 1.6, c.y)], arrow_st);
            p.line_segment([egui::pos2(c.x + dir * 1.6, c.y), egui::pos2(c.x - dir * 1.4, c.y + 2.8)], arrow_st);
        } else {
            p.line_segment([egui::pos2(c.x - 2.8, c.y - dir * 1.4), egui::pos2(c.x, c.y + dir * 1.6)], arrow_st);
            p.line_segment([egui::pos2(c.x, c.y + dir * 1.6), egui::pos2(c.x + 2.8, c.y - dir * 1.4)], arrow_st);
        }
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
        return;
    }
    // 拖拽期间锁存按下时的 `total`（防止滑过 `used_r2` 后 `eff_rows` 逐帧外扩导致滑块反向漂移）
    let eff_total = if resp.dragged() && !resp.drag_started() {
        ui.ctx()
            .data(|d| d.get_temp::<(f32, f32)>(latch_id))
            .map(|(_, latched_total)| latched_total)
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
    let t = if max_scroll > 0.0 {
        (*scroll / max_scroll).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let hov_t = ui_kit::anim_hover(ui.ctx(), sb_id.with("sb_hov"), resp.hovered() || resp.dragged());
    let drag_t = ui_kit::anim_hover(ui.ctx(), sb_id.with("sb_drag"), resp.dragged());
    let thick = egui::lerp(5.0_f32..=8.0_f32, hov_t)
        .min(if horizontal { inner.height() } else { inner.width() }.max(4.0));
    let base = if horizontal { inner.left() } else { inner.top() };
    let pos = base + t * (span - thumb_len);
    let thumb = if horizontal {
        Rect::from_min_size(
            egui::pos2(pos, inner.center().y - thick * 0.5),
            Vec2::new(thumb_len, thick),
        )
    } else {
        Rect::from_min_size(
            egui::pos2(inner.center().x - thick * 0.5, pos),
            Vec2::new(thick, thumb_len),
        )
    };
    let rest_to_hov = ui_kit::lerp_color(pal.text_muted, pal.text_weak, hov_t);
    let thumb_col = ui_kit::lerp_color(rest_to_hov, pal.accent, drag_t);
    p.rect_filled(thumb, thick * 0.5, thumb_col);
    if resp.drag_started() {
        let press = ui
            .ctx()
            .input(|i| i.pointer.press_origin())
            .or_else(|| resp.interact_pointer_pos());
        let grab_off = match press {
            Some(pt) => {
                let along = if horizontal { pt.x } else { pt.y };
                if along >= pos && along <= pos + thumb_len {
                    along - pos
                } else {
                    thumb_len * 0.5
                }
            }
            None => thumb_len * 0.5,
        };
        ui.ctx()
            .data_mut(|d| d.insert_temp(latch_id, (grab_off, total)));
    }
    if resp.dragged() {
        if let Some(pt) = resp.interact_pointer_pos() {
            let grab_off = ui
                .ctx()
                .data(|d| d.get_temp::<(f32, f32)>(latch_id))
                .map(|(off, _)| off)
                .unwrap_or(thumb_len * 0.5);
            let along = if horizontal { pt.x } else { pt.y };
            let denom = (span - thumb_len).max(1.0);
            let t = ((along - base - grab_off) / denom).clamp(0.0, 1.0);
            *scroll = t * max_scroll;
        }
    } else {
        if resp.drag_stopped() {
            ui.ctx().data_mut(|d| d.remove_temp::<(f32, f32)>(latch_id));
        }
        if resp.clicked() {
            if let Some(pt) = resp.interact_pointer_pos() {
                let step = if horizontal { 144.0 } else { 57.0 };
                if a1.contains(pt) {
                    *scroll = (*scroll - step).max(0.0);
                } else if a2.contains(pt) {
                    *scroll = (*scroll + step).min(max_scroll);
                } else {
                    let along = if horizontal { pt.x } else { pt.y };
                    let denom = (span - thumb_len).max(1.0);
                    let t = ((along - base - thumb_len / 2.0) / denom).clamp(0.0, 1.0);
                    *scroll = t * max_scroll;
                }
            }
        }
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
            doc_gen: &mut self.doc_gen,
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

    fn write_preflight(&mut self, keys: &[(u32, u32)], action: &str) -> bool {
        SheetApp::write_preflight(self, keys, action)
    }

    fn write_preflight_on(&mut self, sheet: usize, keys: &[(u32, u32)], action: &str) -> bool {
        SheetApp::write_preflight_on(self, sheet, keys, action)
    }

    fn txn_begin(&self, keys: &[(u32, u32)]) -> Vec<sheetcore::undo::CellDelta> {
        SheetApp::txn_begin(self, keys)
    }

    fn txn_end(&mut self, label: &str, before: Vec<sheetcore::undo::CellDelta>) {
        SheetApp::txn_end(self, label, before);
    }

    fn recalc_and_broadcast(&mut self, keys: &[(usize, u32, u32)]) {
        SheetApp::recalc_and_broadcast(self, keys);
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

    fn broadcast_thread_change(
        &self,
        sheet: usize,
        row: u32,
        col: u32,
        before: Option<&sheetcore::notes::ThreadedComment>,
        after: Option<&sheetcore::notes::ThreadedComment>,
        before_note: Option<&sheetcore::notes::Note>,
        legacy_note: Option<&sheetcore::notes::Note>,
    ) -> bool {
        SheetApp::broadcast_thread_change(
            self,
            sheet,
            row,
            col,
            before,
            after,
            before_note,
            legacy_note,
        )
    }

    fn broadcast_note_meta(
        &self,
        sheet: usize,
        r: u32,
        c: u32,
        note: Option<&sheetcore::notes::Note>,
    ) -> bool {
        SheetApp::broadcast_note_meta(self, sheet, r, c, note)
    }

    fn commit_meta_tx(
        &mut self,
        label: &str,
        focus: (usize, u32, u32),
        meta: sheetcore::undo::MetaEdit,
        recalc: sheetcore::tx::RecalcScope,
        broadcast_meta: bool,
        sync_kinds: Vec<(usize, sheetcore::sync::SheetMetaKind)>,
    ) {
        SheetApp::commit_meta_tx(self, label, focus, meta, recalc, broadcast_meta, sync_kinds);
    }
}

fn zoom_step_button(ui: &mut egui::Ui, increase: bool, enabled: bool) -> egui::Response {
    let (symbol, name) = if increase { ("+", "放大") } else { ("−", "缩小") };
    let pal = theme::palette();
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(20.0, 18.0),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    let hov_t = ui_kit::anim_hover(ui.ctx(), response.id.with("hov"), enabled && response.hovered());
    let bg = if enabled && response.is_pointer_button_down_on() {
        pal.pressed
    } else {
        ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover_on_page, hov_t)
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 3.0, bg);
    }
    let fg = if enabled {
        ui_kit::lerp_color(pal.text_weak, pal.text, hov_t)
    } else {
        ui_kit::disabled_color(pal)
    };
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        symbol,
        FontId::proportional(14.0),
        fg,
    );
    ui_kit::focus_ring(ui, &response, rect, 3.0);
    ui_kit::a11y_name(&response, name, enabled, None);
    response.on_hover_text(name)
}

fn zoom_bar(ui: &mut egui::Ui, zoom: &mut f32) -> bool {
    let mut percent = (*zoom * 100.0).round() as i32;
    let response = ui.scope(|ui| {
        ui.spacing_mut().slider_width = 88.0;
        ui.spacing_mut().slider_rail_height = 3.0;
        ui.visuals_mut().selection.bg_fill = theme::palette().accent;
        ui.add(egui::Slider::new(&mut percent, 10..=400)
            .show_value(false)
            .trailing_fill(true)
            .step_by(1.0))
    }).inner;
    ui.ctx().accesskit_node_builder(response.id, |node| node.set_label("工作表缩放百分比"));
    let changed = response.changed();
    response.on_hover_text(format!("工作表缩放 {percent}%"));
    if changed {
        *zoom = percent as f32 / 100.0;
    }
    changed
}

#[cfg(all(windows, not(debug_assertions)))]
unsafe extern "C" {
    fn mi_collect(force: bool);
}

fn dispose_and_collect(value: Box<dyn Send>) {
    drop(value);
    #[cfg(all(windows, not(debug_assertions)))]
    unsafe {
        mi_collect(true);
    }
}

// Cached formula results can replace a large audit snapshot during first paint.
// Keep the UI nonblocking without retaining an unbounded queue of old workbooks.
fn disposal_worker() -> &'static std::sync::mpsc::SyncSender<Box<dyn Send>> {
    static WORKER: std::sync::OnceLock<std::sync::mpsc::SyncSender<Box<dyn Send>>> =
        std::sync::OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(2);
        std::thread::spawn(move || {
            for value in rx {
                dispose_and_collect(value);
            }
        });
        tx
    })
}

fn dispose_large(value: Box<dyn Send>) {
    use std::sync::mpsc::TrySendError;
    match disposal_worker().try_send(value) {
        Ok(()) => {}
        Err(TrySendError::Full(value) | TrySendError::Disconnected(value)) => {
            std::thread::spawn(move || dispose_and_collect(value));
        }
    }
}

#[inline]
pub(crate) fn drop_large_workbook_and_collect(wb: Workbook) {
    let total_cells: usize = wb.sheets.iter().map(|s| s.len()).sum();
    if total_cells >= 32_768 {
        dispose_large(Box::new(wb));
    }
}

#[inline]
pub(crate) fn drop_large_deps_and_collect(deps: std::sync::Arc<sheetcore::formula::deps::Deps>) {
    if std::sync::Arc::strong_count(&deps) == 1 && !deps.is_empty() {
        dispose_large(Box::new(deps));
    }
}

#[inline]
pub(crate) fn replace_deps(
    slot: &mut std::sync::Arc<sheetcore::formula::deps::Deps>,
    next: std::sync::Arc<sheetcore::formula::deps::Deps>,
) {
    let old = std::mem::replace(slot, next);
    drop_large_deps_and_collect(old);
}

/// O(log K + K_hit) 计算 `[r1..=r2]` 内未被自动筛选隐藏的可见行闭区间。
pub(crate) fn visible_row_intervals_in_range(
    hidden: &sheetcore::layout::HiddenIndices,
    r1: u32,
    r2: u32,
) -> Vec<(u32, u32)> {
    if r1 > r2 {
        return Vec::new();
    }
    if hidden.is_empty() || !hidden.intersects_range(r1, r2) {
        return vec![(r1, r2)];
    }
    let ivs = hidden.intervals();
    let start_idx = ivs.partition_point(|&(_, hi)| hi < r1);
    let mut out = Vec::new();
    let mut cur = r1;
    for &(h_lo, h_hi) in &ivs[start_idx..] {
        if h_lo > r2 {
            break;
        }
        if h_lo > cur {
            out.push((cur, h_lo - 1));
        }
        match h_hi.checked_add(1) {
            Some(next) if next <= r2 => cur = next,
            _ => return out,
        }
    }
    if cur <= r2 {
        out.push((cur, r2));
    }
    out
}

/// 按升序互不重叠的可见行闭区间 `intervals` 执行单遍 `O(affected_pages + K)` 删除。
pub(crate) fn apply_delete_row_intervals_wb(
    wb: &mut Workbook,
    sheet_idx: usize,
    intervals: &[(u32, u32)],
) {
    sheetcore::structural::delete_row_intervals_wb(wb, sheet_idx, intervals);
}

/// 批量粘贴/写入守卫：仅当编辑区域实际覆盖某张表的动态数组溢出区 / CSE 数组公式区（或存在迭代/未对齐旧数组）时才回退全簿重算。
pub(crate) fn bulk_edit_touches_spill_or_array_footprint(
    wb: &Workbook,
    keys: &[(usize, u32, u32)],
) -> bool {
    let any_spill_or_array = wb
        .sheets
        .iter()
        .any(|s| !s.spill_shapes.is_empty() || !s.spilled.is_empty() || !s.arrays.is_empty());
    if !any_spill_or_array {
        return false;
    }
    if wb.calc_iterate && wb.sheets.iter().any(|s| !s.spill_shapes.is_empty()) {
        return true;
    }
    for s in &wb.sheets {
        if s.spill_shapes.is_empty() && !s.spilled.is_empty() {
            return true;
        }
        for &(anchor, (r1, c1, r2, c2)) in &s.arrays {
            if (anchor.row, anchor.col) == (r1, c1)
                && (r1, c1) == (r2, c2)
                && !s.spill_shapes.contains_key(&anchor)
                && s.get(r1, c1).is_some_and(|c| c.formula.is_some())
            {
                continue;
            }
            if anchor.row != r1
                || anchor.col != c1
                || r2 < r1
                || c2 < c1
                || s.spill_shapes.get(&anchor)
                    != Some(&(
                        r2.saturating_sub(r1).saturating_add(1),
                        c2.saturating_sub(c1).saturating_add(1),
                    ))
            {
                return true;
            }
        }
    }
    let mut sheet_bbox: Vec<Option<(u32, u32, u32, u32)>> = vec![None; wb.sheets.len()];
    for &(si, r, c) in keys {
        if let Some(slot) = sheet_bbox.get_mut(si) {
            *slot = Some(match *slot {
                Some((r1, c1, r2, c2)) => (r1.min(r), c1.min(c), r2.max(r), c2.max(c)),
                None => (r, c, r, c),
            });
        }
    }
    for (si, bbox) in sheet_bbox.into_iter().enumerate() {
        let Some((br1, bc1, br2, bc2)) = bbox else {
            continue;
        };
        let sh = &wb.sheets[si];
        if sh.spill_shapes.is_empty() && sh.arrays.is_empty() {
            continue;
        }
        for (anchor, &(rows, cols)) in &sh.spill_shapes {
            let sr2 = anchor.row.saturating_add(rows.max(1).saturating_sub(1));
            let sc2 = anchor.col.saturating_add(cols.max(1).saturating_sub(1));
            if anchor.row <= br2 && sr2 >= br1 && anchor.col <= bc2 && sc2 >= bc1 {
                return true;
            }
        }
        for &(_, (ar1, ac1, ar2, ac2)) in &sh.arrays {
            if ar1 <= br2 && ar2 >= br1 && ac1 <= bc2 && ac2 >= bc1 {
                return true;
            }
        }
    }
    false
}

/// 绝对路径，并且去掉 Windows 的 `\?\` 前缀（`canonicalize` 会加，加了就和盘符根对不上）
/// 两套样式在屏幕上是否等价（空字体名表示“用默认字体”，读盘后可能是空）
fn style_visual_eq(a: &sheetcore::style::CellStyle, b: &sheetcore::style::CellStyle) -> bool {
    (a.font == b.font || a.font.is_empty() || b.font.is_empty())
        && a.size == b.size
        && a.bold == b.bold
        && a.italic == b.italic
        && a.color == b.color
        && a.fill == b.fill
        && a.halign == b.halign
        && a.wrap == b.wrap
        && a.format == b.format
        && a.border == b.border
        && a.diagonal == b.diagonal
}

fn plain_path(p: &std::path::Path) -> std::path::PathBuf {
    let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = c.to_string_lossy();
    if let Some(rest) = s.strip_prefix("\\\\?\\") {
        return std::path::PathBuf::from(rest);
    }
    c
}

impl small_dialogs::cell_sheet::CellSheetHost for SheetApp {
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
    fn txn_begin(&self, keys: &[(u32, u32)]) -> Vec<sheetcore::undo::CellDelta> {
        SheetApp::txn_begin(self, keys)
    }
    fn txn_end(&mut self, label: &str, before: Vec<sheetcore::undo::CellDelta>) {
        SheetApp::txn_end(self, label, before);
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
    fn switch_sheet_view(&mut self, idx: usize) -> bool {
        SheetApp::switch_sheet_view(self, idx)
    }
    fn auto_outline(&mut self) {
        SheetApp::auto_outline(self);
    }
    fn clear_outline(&mut self) {
        SheetApp::clear_outline(self);
    }
    fn insert_symbol(&mut self, ch: char) {
        SheetApp::insert_symbol(self, ch);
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
    fn cf_dxf(&mut self, bold: bool, fg: Option<[u8; 3]>, bg: Option<[u8; 3]>) -> usize {
        SheetApp::cf_dxf(self, bold, fg, bg)
    }
    fn add_cf(&mut self, kind: sheetcore::cf::CfKind) {
        SheetApp::add_cf(self, kind);
    }
    fn open_cf_new_rule_dlg(&mut self) {
        SheetApp::open_cf_new_rule_dlg(self);
    }
    fn clear_cf(&mut self) {
        SheetApp::clear_cf(self);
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
    fn replace_validation_rules(
        &mut self,
        rects: &[(u32, u32, u32, u32)],
        rule: Option<sheetcore::dv::DataValidation>,
    ) -> bool {
        SheetApp::replace_validation_rules(self, rects, rule)
    }
    fn set_sheet_name(&mut self, idx: usize, name: &str) -> bool {
        SheetApp::set_sheet_name(self, idx, name)
    }
}

impl small_dialogs::what_if_formula::WhatIfFormulaHost for SheetApp {
    fn ctx_mut(&mut self) -> small_dialogs::what_if_formula::WhatIfFormulaCtx<'_> {
        small_dialogs::what_if_formula::WhatIfFormulaCtx {
            wb: &mut self.wb,
            undo: &mut self.undo,
            sheet_idx: &mut self.sheet_idx,
            doc_uid: self.doc_uid,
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
            room_lost: self.doc.collab.room_lost,
        }
    }
    fn sel_rect(&self) -> (u32, u32, u32, u32) {
        SheetApp::sel_rect(self)
    }
    fn cell_in_any_pivot(&self, sheet: usize, r: u32, c: u32) -> bool {
        SheetApp::cell_in_any_pivot(self, sheet, r, c)
    }
    fn commit_edit(&mut self) {
        SheetApp::commit_edit(self, None);
    }
    fn write_preflight(&mut self, keys: &[(u32, u32)], label: &str) -> bool {
        SheetApp::write_preflight(self, keys, label)
    }
    fn write_preflight_op(
        &mut self,
        keys: &[(u32, u32)],
        label: &str,
        op: sheetcore::protection::ProtOp,
    ) -> bool {
        SheetApp::write_preflight_op(self, keys, label, op)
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
    fn recalc_all_and_deps_adaptive(&mut self) {
        SheetApp::recalc_all_and_deps_adaptive(self);
    }
    fn set_deps(&mut self, deps: std::sync::Arc<sheetcore::formula::deps::Deps>) {
        SheetApp::set_deps(self, deps);
    }
    fn broadcast_cells(&mut self, keys: &[(usize, u32, u32)]) {
        SheetApp::broadcast_cells(self, keys);
    }
    fn switch_sheet_view(&mut self, idx: usize) -> bool {
        SheetApp::switch_sheet_view(self, idx)
    }
    fn finish_sheet_change(&mut self) {
        SheetApp::finish_sheet_change(self);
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
            has_net: self.net.is_some(),
            room_lost: self.doc.collab.room_lost,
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
    fn edit_blocked(&mut self) -> bool {
        SheetApp::edit_blocked(self)
    }
    fn write_preflight(&mut self, keys: &[(u32, u32)], label: &str) -> bool {
        SheetApp::write_preflight(self, keys, label)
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
    fn broadcast_style(&mut self, sheet: usize, items: Vec<(u32, u32, sheetcore::style::CellStyle)>) {
        if let Some(net) = self.net.as_ref() {
            net.broadcast_style(sheet, items);
        }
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
        revert: &mut Option<usize>,
    ) {
        SheetApp::draw_unified_audit_panel(self, ui, jump, revert);
    }
    fn reload_revisions(&mut self) {
        SheetApp::reload_revisions(self);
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

    fn draw_grid_pane(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, read_only: bool) {
        SheetApp::draw_grid_pane(self, ui, ctx, read_only);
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

/// UI-19：序列下拉的大小写不敏感子串过滤（空白查询返回全部）。
fn dv_matching_indices(items: &[String], query: &str) -> Vec<usize> {
    let q = query.to_lowercase();
    items.iter().enumerate().filter_map(|(i, item)| item.to_lowercase().contains(&q).then_some(i)).collect()
}

#[cfg(test)]
fn filter_dv_items(items: &[String], query: &str) -> Vec<String> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return items.to_vec();
    }
    dv_matching_indices(items, &q).into_iter().map(|index| items[index].clone()).collect()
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
    let mut defs = font_defs();
    install_ui_system_fonts(&mut defs, ctx);
    system_fonts::install(ctx, defs);
    ui_kit::notify_fonts_changed();
}

/// 挂载 Windows 原生屏幕 UI 字体：
/// - 轻量西文字体（Segoe UI Regular/Semibold/Bold）首帧同步映射挂载；
/// - 体积较大的中文字体（`msyh.ttc` / `msyhbd.ttc`，约 39.5 MB）采用 `MapViewOfFile` 零拷贝映射，
///   常规启动先用轻量 `segoeui` + 内嵌 `noto-sans` 完成首帧，后台线程映射并校验后在下一帧合并切换；
///   无头截图/转储（`SC_DUMP`/`SC_SHOT`）仍同步等待，保持截图一致性。
/// 挂在 `install_fonts` 而非 `font_defs()` 内，使 `font_defs()` 的内嵌字族契约单测保持稳定。
fn install_ui_system_fonts(fonts: &mut egui::FontDefinitions, ctx: &egui::Context) {
    use std::sync::{Arc, OnceLock};
    struct UiLatinFonts {
        segoe: Option<Arc<egui::FontData>>,
        segoe_sb: Option<Arc<egui::FontData>>,
        segoe_b: Option<Arc<egui::FontData>>,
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
        }
    });
    let _ = ctx;
    let cjk = Some(system_fonts::load_ui_cjk_sync());

    let mut prop_head = Vec::new();
    if let Some(f) = &latin.segoe {
        fonts.font_data.insert("sys-ui-segoe".to_owned(), f.clone());
        prop_head.push("sys-ui-segoe".to_owned());
    }
    if let Some(f) = cjk.and_then(|c| c.msyh_ui.as_ref()) {
        fonts.font_data.insert("sys-ui-msyh".to_owned(), f.clone());
        prop_head.push("sys-ui-msyh".to_owned());
    }
    if !prop_head.is_empty() {
        let prop = fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default();
        for (i, k) in prop_head.into_iter().enumerate() {
            prop.insert(i, k);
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
    fonts.families.insert(family_named("ui-bold"), uib);

    // 为所有单元格西文字族及动态挂载的 sys:* / sysbold:* 注入完整系统微软雅黑中文回退（覆盖生僻汉字与 Calibri/Arial 工作簿）
    let has_msyh = fonts.font_data.contains_key("sys-ui-msyh");
    let has_msyh_b = fonts.font_data.contains_key("sys-ui-msyh-b");
    if has_msyh || has_msyh_b {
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
    ]);
    if !serif_bold_chain.is_empty() {
        fonts
            .families
            .insert(family_named("cjk-serif-bold"), serif_bold_chain);
    }
}

fn font_defs() -> egui::FontDefinitions {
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
    system_fonts::apply(&mut fonts);
    fonts.families.insert(
        family_named("mono"),
        vec!["mono".to_owned(), "noto-sans".to_owned()],
    );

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

    fn interaction_sel_mut(
        &mut self,
    ) -> (&mut Option<usize>, &mut Option<usize>, &mut Option<usize>) {
        (
            &mut self.interaction.tb_sel,
            &mut self.interaction.pic_sel,
            &mut self.interaction.chart_sel,
        )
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
        self.dialogs.cell_sheet.spark_dlg.clone()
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
        let sh = self.wb.sheet(self.sheet_idx);
        self.dialogs.data.filter_popup = FilterPopup::open_for_range(
            sh,
            &self.wb.styles,
            self.wb.date_system,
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
                xlink_bg_rx: &mut self.app.xlink_bg_rx,
                xlinks_trusted_docs: &mut self.app.xlinks_trusted_docs,
                macro_run_rx: &mut self.app.macro_run_rx,
                import_wb_rx: &mut self.app.import_wb_rx,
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
    fn editing_is_formula(&self) -> bool {
        self.editing.as_ref().is_some_and(|ed| ed.buf.starts_with('='))
    }
    fn focus_editing_for_cross_book_ref(&mut self, move_to_fx: bool) {
        if let Some(ed) = self.editing.as_mut() {
            if move_to_fx && ed.spot == EditSpot::Grid {
                ed.spot = EditSpot::FormulaBar;
            }
            ed.focus_requested = true;
            ed.caret_override = Some(ed.caret);
        }
    }
    fn ai_is_busy(&self) -> bool { self.ai.busy }
    fn ai_sync_sandbox_mounts(&mut self, doc_uid: u64) { self.ai.sync_sandbox_mounts_for_doc(doc_uid); }
    fn try_drop_on_ai_panel(
        &mut self,
        drop_pos: Option<egui::Pos2>,
        dirs: &[PathBuf],
        images: &[PathBuf],
        files: &[PathBuf],
    ) -> bool {
        let dropped_on_ai = self.ai.open
            && self.ai.ai_panel_rect.is_some_and(|r| drop_pos.is_some_and(|p| r.contains(p)));
        if !dropped_on_ai {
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
    fn try_drop_dirs_to_ai(&mut self, dirs: Vec<PathBuf>, only_dirs: bool) -> bool {
        if !(self.ai.open || only_dirs) {
            return false;
        }
        if !self.ai.open {
            self.ai.open = true;
            self.workspace.show_start = false;
            self.app.backstage = false;
            self.workspace.has_open_workbook = true;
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
    fn set_pivot_save_after_refresh(
        &mut self,
        doc_uid: u64,
        force_dialog: bool,
        cert: Option<document_sign_ui::SignatureChoice>,
    ) {
        self.pivot_ui.save_after_refresh = Some((doc_uid, force_dialog, cert));
    }
    fn finish_pivot_refreshes_before_park(&mut self) { SheetApp::finish_pivot_refreshes_before_park(self); }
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
    fn edit_picked_book_uid(&self, name_lower: &str) -> Option<u64> {
        self.editor.edit_picked_books.get(name_lower).copied()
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
    fn set_join_addr(&mut self, addr: String) { self.dialogs.collab_chart_app.join_addr = addr; }
    fn clear_audit_archive_msg(&mut self) { self.dialogs.review.audit_archive_msg = None; }
    fn security_dialogs_mut(
        &mut self,
    ) -> (
        &mut Option<(u64, String, bool)>,
        &mut Option<(PathBuf, String, String)>,
        &mut Option<(String, String, String)>,
    ) {
        (
            &mut self.dialogs.security.modify_password_prompt,
            &mut self.dialogs.security.pw_prompt,
            &mut self.dialogs.security.enc_dlg,
        )
    }
    fn take_csv_export_dlg(&mut self) -> Option<CsvExportDlg> { self.dialogs.data.csv_export_dlg.take() }
    fn put_csv_export_dlg(&mut self, dlg: CsvExportDlg) { self.dialogs.data.csv_export_dlg = Some(dlg); }
    fn take_csv_dlg(&mut self) -> Option<CsvDlg> { self.dialogs.data.csv_dlg.take() }
    fn put_csv_dlg(&mut self, dlg: CsvDlg) { self.dialogs.data.csv_dlg = Some(dlg); }
    fn csv_dlg_is_valid(&self, dlg: &CsvDlg) -> bool { dlg.valid(self) }
    fn invalidate_cf_stats(&mut self) { self.caches.cf_stats_gen = u64::MAX; }
    fn forget_image_links(&mut self, doc_uid: u64) { self.caches.image_links.forget(doc_uid); }
    fn set_reveal_probe_selection(&mut self, reveal: bool) { self.probes.reveal_probe_selection = reveal; }

    fn flush_revision_writer(&mut self) { self.app.revision_writer.flush(); }
    fn tree_set_recent(&mut self, paths: Vec<PathBuf>) { self.app.tree.set_recent(paths); }
    fn tree_locate_current(&mut self, abs: PathBuf) {
        self.app.tree.set_current(Some(abs.clone()));
        self.app.tree.locate(&abs);
    }
    fn request_recent_metadata(&mut self, path: &std::path::Path) { self.app.recent_metadata.request(path); }

    fn ensure_audit_keypair(&mut self) -> Result<sheetcore::audit::AuditKeyPair, String> {
        SheetApp::ensure_audit_keypair(self)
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

    fn reload_revisions(&mut self) { SheetApp::reload_revisions(self); }
    fn on_workbook_loaded_audit(&mut self) { SheetApp::on_workbook_loaded_audit(self); }
    fn views_key(&self) -> String { SheetApp::views_key(self) }
    fn set_notice(&mut self, banner: NoticeBanner) { SheetApp::set_notice(self, banner); }
    fn clear_notice_tag(&mut self, tag: &str) { SheetApp::clear_notice_tag(self, tag); }
    fn run_post_load_probes(&mut self) { headless_probes::run_post_load_probes(self); }
    fn start_host(&mut self) { SheetApp::start_host(self); }
    fn join_shared_in_place(&mut self) { SheetApp::join_shared_in_place(self); }
    fn try_auto_join(&mut self) { SheetApp::try_auto_join(self); }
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
    fn shared_source_requires_host(&self) -> bool { SheetApp::shared_source_requires_host(self) }
    fn guest_send_audit_attest_before_save(&mut self) { SheetApp::guest_send_audit_attest_before_save(self); }
    fn leave_session_at(&mut self, source: Option<&std::path::Path>) { SheetApp::leave_session_at(self, source); }
    fn detach_session_for_navigation(&mut self) { SheetApp::detach_session_for_navigation(self); }
    fn release_lock(&mut self) { SheetApp::release_lock(self); }
    fn open_resign_dialog(&mut self) { SheetApp::open_resign_dialog(self); }
    fn poll_history_warnings(&mut self) { SheetApp::poll_history_warnings(self); }
    fn poll_reorder(&mut self) { SheetApp::poll_reorder(self); }
    fn set_workbook_open_password(&mut self, password: String) { SheetApp::set_workbook_open_password(self, password); }

    fn finish_pending_edit(&mut self) -> bool { SheetApp::finish_pending_edit(self) }
    fn cancel_edit(&mut self) { SheetApp::cancel_edit(self); }
    fn reset_editor_state(&mut self) { SheetApp::reset_editor_state(self); }
    fn clear_formula_pick_state(&mut self) { SheetApp::clear_formula_pick_state(self); }
    fn is_on_edit_origin(&self) -> bool { SheetApp::is_on_edit_origin(self) }
    fn is_on_edit_origin_doc(&self) -> bool { SheetApp::is_on_edit_origin_doc(self) }
    fn edit_origin_label(&self) -> String { SheetApp::edit_origin_label(self) }
    fn return_to_edit_origin(&mut self) { SheetApp::return_to_edit_origin(self); }
    fn clear_cancelled_offline_drafts(&mut self) { SheetApp::clear_cancelled_offline_drafts(self); }
    fn drop_merge_confirmation(&mut self) { SheetApp::drop_merge_confirmation(self); }
    fn clear_transient_on_doc_switch(&mut self, preserve_edit: bool) {
        SheetApp::clear_transient_state_on_doc_switch(self, preserve_edit);
    }
    fn invalidate_caches_on_doc_switch(&mut self) { SheetApp::invalidate_caches_on_doc_switch(self); }

    fn workbook_draft_window(&self, doc: Option<u64>) -> Option<egui::ViewportId> {
        SheetApp::workbook_draft_window(self, doc)
    }
    fn tab_has_queued_edits(&self, idx: usize) -> bool { SheetApp::tab_has_queued_edits(self, idx) }
    fn grid_cell_at_pos(&self, pos: egui::Pos2) -> Option<(u32, u32)> { SheetApp::grid_cell_at_pos(self, pos) }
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
    format!("版本 {}", update::FULL_VERSION)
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
            if !initial_paths.iter().any(|existing| single_instance::same_file_path(existing, &p)) {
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
            Ok(_) => println!("已设为默认打开方式"),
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
    let forward_paths = if allow_handoff && !is_headless_probe_env() {
        initial_paths.clone()
    } else {
        Vec::new()
    };
    let role = single_instance::claim_paths(forward_paths, instance_state.clone());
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
        opts.wgpu_options.present_mode = eframe::wgpu::PresentMode::AutoVsync;
        opts.wgpu_options.desired_maximum_frame_latency = Some(1);
        opts.wgpu_options.on_surface_error =
            std::sync::Arc::new(win_chrome::handle_wgpu_surface_error);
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
                Ok(Box::new(app))
            })
        },
    )
}

/// 画一条边框线（支持双线/虚线/点线）
fn accounting_underlines(rect: Rect, double: bool, color: Color32) -> impl Iterator<Item = egui::Shape> {
    (0..=u8::from(double)).filter(move |_| rect.width() > 6.0).map(move |i| {
        let y = rect.bottom() - 2.0 - f32::from(i) * 2.0;
        egui::Shape::line_segment([egui::pos2(rect.left() + 3.0, y), egui::pos2(rect.right() - 3.0, y)], Stroke::new(1.0, color))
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
            doc_gen: &mut self.doc_gen,
            status: &mut self.status,
            cell_sheet: &mut self.dialogs.cell_sheet,
            audit_blame_popup: &mut self.dialogs.review.audit_blame_popup,
            fmt_tab: &mut self.dialogs.format.fmt_tab,
        }
    }

    fn sel_rect(&self) -> (u32, u32, u32, u32) {
        SheetApp::sel_rect(self)
    }

    fn switch_sheet_view(&mut self, idx: usize) -> bool {
        SheetApp::switch_sheet_view(self, idx)
    }

    fn exec_op(&mut self, op: ctx_menu_ops::CtxHostOp, ctx: &egui::Context) {
        use ctx_menu_ops::CtxHostOp as Op;
        match op {
            Op::ClipCopy { cut } => self.clip_copy(cut, ctx),
            Op::ClipPaste => self.clip_paste(false, None),
            Op::PasteSpecialApply => self.paste_special_apply(ctx),
            Op::PasteAsPicture => self.paste_as_picture(ctx),
            Op::Structural(s) => self.structural(s),
            Op::ShiftCells { insert, shift_left } => self.shift_cells(insert, shift_left),
            Op::DeleteRowsRange { r1, r2 } => self.delete_rows_range(r1, r2),
            Op::DeleteEmptyRowsInSel => self.delete_empty_rows_in_sel(),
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
            Op::OpenHyperlinkDialog => { self.open_hyperlink_dialog(); }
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
            Op::AddSheet => self.add_sheet(),
            Op::DeleteSheet(i) => self.delete_sheet(i),
            Op::DuplicateSheet(i) => self.duplicate_sheet(i),
            Op::HideCurrentSheet => self.hide_current_sheet(),
            Op::OpenProtectSheetDialog => self.open_protect_sheet_dialog(),
            Op::RunPivotCommand(cmd) => { self.run_pivot_command(cmd); }
            Op::PivotQuickSort(m) => { self.pivot_quick_sort(m); }
            Op::PivotOpenMoreSortDialog => { self.pivot_open_more_sort_dialog(); }
            Op::PivotQuickSetAgg(a) => { self.pivot_quick_set_agg(a); }
            Op::PivotQuickSetShowAs(sa) => { self.pivot_quick_set_show_as(sa); }
            Op::PivotExpandOrCollapse { collapse, entire_field } => { self.pivot_expand_or_collapse_at_sel(collapse, entire_field); }
            Op::PivotFilterKeepOrHide(keep) => { self.pivot_filter_keep_or_hide_selected(keep); }
            Op::PivotClearActiveFieldFilter => { self.pivot_clear_active_field_filter(); }
            Op::PivotOpenFilterPopup(mode) => { self.pivot_open_filter_popup_for_sel(mode); }
            Op::PivotMoveSelectedItem(dir) => { self.pivot_move_selected_item(dir); }
            Op::PivotToggleSubtotalAtSel => { self.pivot_toggle_subtotal_at_sel(); }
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
