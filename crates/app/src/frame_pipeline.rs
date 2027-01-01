//! Frame-stage orchestration pipeline (`update_phase1..6`) and pure frame scheduling helpers.
//!
//! Extracted from `main.rs` under M2-4c to isolate per-frame orchestration, top chrome / formula bar /
//! status bar / central grid layout, idle repaint scheduling, and headless probe hooks behind a narrow
//! `FramePipelineHost` trait with zero `SheetApp` coupling.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, FontId, Key, Rect, Sense, Stroke, Vec2};
use sheetcore::sync::Cursor;
use sheetcore::{Cell, Value, cell_name};

use crate::ai_agent::AiState;
use crate::app_state::{
    AppRuntimeState, AppWorkspaceState, CanvasFocus, ChromeState, ClipboardState,
    CloseReason, DialogsState, EditorSessionState, FindJobsState, GridInteractionState, ProbeState,
    RenderCacheState, RightSidebarSlot,
};
use crate::clipboard::current_os_clipboard_seq;
use crate::ctx_menu_ops::{CtxKind, CtxMenuState};
use crate::doc_session::{DocState, TabSlot};
use crate::document_tasks::DocumentTasks;
use crate::find_replace::FindState;
use crate::formula_edit::references::{insert_reference, range_label, ref_spans, replace_char_span};
use crate::formula_edit::{
    FormulaHelp, FormulaHelpKeyOutcome, SmartEditOutcome, analyze_formula_parens,
    clear_formula_help_rect, draw_formula_help, formula_expects_ref_at_caret,
    formula_help_at_with_recent, formula_layout_job_with_caret,
    intercept_formula_smart_edit, pointer_over_formula_help, sync_text_edit_cursor,
};
use crate::net::Net;
use crate::pivot_ui::PivotUiState;
use crate::selection_stats::{
    StatNumberSep, StatusStatsSnapshot, cached_status_stats, close_status_stats_popup,
    copy_status_bar_text, draw_status_bar_stats, draw_status_stat_copy_toast,
    draw_status_stats_popup, stats_hidden_rows, stats_mask_menu, status_stats_popup_open,
};
use crate::ui_icons::Icon;
use crate::{
    A11yStep, CenterChromeKey, EditMode, EditSpot, EditState, FORMULA_EDIT_LOCK_FILTER,
    RECALC_PROBE, RecalcProbe, SAVE_PROBE, SCROLL_PROBE, ScrollProbe, debug_flags,
    ensure_editor_focus_locked, format_open_overlay, grid_render_cache, install_fonts,
    is_headless_probe_env, open_display_name, open_load_stage_label, parse_key_spec, probe_stats,
    rich_edit, save_color_image, since_start, system_fonts, theme, ui_icons, ui_kit, win_chrome,
    zoom_bar, zoom_step_button,
};

mod status_feedback;

// ============================================================================
// 1. Public Frame Types & Pure Frame Decisions
// ============================================================================

/// 编辑栏在格内编辑模式下的延迟只读预览图层参数（跨 Phase 3 → Phase 5 传递，零新增顶层字段）。
pub(crate) type FxGridPreview = (Rect, egui::LayerId, Color32, egui::Id, FontId);

/// Phase 5 中央网格渲染前后，顶部功能区/编辑栏/浮窗同步策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChromeSyncAction {
    /// 关键 UI 状态发生变化，立即请求 discard 同步重排并重置连击计数。
    ImmediateDiscard(&'static str),
    /// 常规导航引起的状态变化，在连续 2 帧内 discard 同帧同步。
    BoundedDiscard(&'static str),
    /// 连续 3+ 帧长按方向键导航，回退到单帧末 repaint 避免每帧双 pass。
    DeferredRepaint,
    /// 状态未变化。
    None,
}

/// 计算状态栏右侧加载诊断标签（纯函数，便于直接单测无感打开与告警分层）。
pub(crate) fn status_bar_load_tag_with_policy(
    wb: &sheetcore::Workbook,
    diag: &sheetcore::xlsx::LoadDiag,
    biff8_seamless: bool,
    biff8_compat_inplace: bool,
    status_pal: theme::ThemePalette,
) -> Option<(String, crate::app_state::StatusLevel, Color32)> {
    if diag.is_complete() {
        return None;
    }
    if biff8_seamless {
        // 健康纯 Rust BIFF8 按 `.xlsx` 无感打开：不渲染兼容告警胶囊；
        // 仅在存在离线外部引用/加载项导致自动重算暂挂时，显示普通「公式待重算」信息提示。
        if wb.calc_pending
            && !wb.calc_manual
            && sheetcore::xlsx::is_preserved_biff_reference_warning(wb, diag)
        {
            return Some((
                crate::i18n::pick("公式待重算", "Formulas pending").into(),
                crate::app_state::StatusLevel::Info,
                status_pal.text,
            ));
        }
        return None;
    }
    if sheetcore::xlsx::is_preserved_biff_reference_warning(wb, diag) {
        let label = if wb.calc_pending {
            "公式待重算 · 原格式保存限制"
        } else {
            "原格式保存限制"
        };
        Some((label.into(), crate::app_state::StatusLevel::Info, status_pal.text))
    } else if biff8_compat_inplace {
        Some((
            format!("原格式受限兼容 {}", diag.problems.len()),
            crate::app_state::StatusLevel::Warn,
            status_pal.warn_fg,
        ))
    } else if diag.has_fatal() {
        Some((
            format!("加载问题 {}", diag.problems.len()),
            crate::app_state::StatusLevel::Error,
            status_pal.err_fg,
        ))
    } else {
        Some((
            format!("加载提示 {}", diag.problems.len()),
            crate::app_state::StatusLevel::Warn,
            status_pal.warn_fg,
        ))
    }
}

pub(crate) fn status_bar_load_tag(
    wb: &sheetcore::Workbook,
    diag: &sheetcore::xlsx::LoadDiag,
    biff8_compat_inplace: bool,
    status_pal: theme::ThemePalette,
) -> Option<(String, crate::app_state::StatusLevel, Color32)> {
    status_bar_load_tag_with_policy(
        wb,
        diag,
        crate::doc_io::open::is_biff8_seamless_open(wb, diag),
        biff8_compat_inplace,
        status_pal,
    )
}

/// 同事先用 WPS/Excel 打开了原文件时，提示条上的文字。WPS 不记录名字，`editor` 为空串。
pub(crate) fn office_editor_message(editor: &str) -> String {
    let editor = editor.trim();
    match (crate::i18n::is_en(), editor.is_empty()) {
        (false, false) => format!(
            "「{editor}」正在用 WPS 或 Excel 编辑此文件。对方关闭前，你的修改无法保存到原文件"
        ),
        (false, true) => {
            "有同事正在用 WPS 或 Excel 编辑此文件。对方关闭前，你的修改无法保存到原文件".into()
        }
        (true, false) => format!(
            "{editor} is editing this file in WPS or Excel. Your changes can't be saved to it until they close it."
        ),
        (true, true) => "Someone is editing this file in WPS or Excel. Your changes can't be saved to it until they close it.".into(),
    }
}

/// 判定中央网格渲染后是否需要同帧 discard 或下一帧 repaint。
pub(crate) fn decide_chrome_sync(
    pre: &CenterChromeKey,
    post: &CenterChromeKey,
    pre_editing_some: bool,
    post_editing_some: bool,
    nav_streak: u8,
) -> ChromeSyncAction {
    if post == pre {
        return ChromeSyncAction::None;
    }
    let immediate_sync = pre_editing_some != post_editing_some
        || pre.edit_spot != post.edit_spot
        || pre.edit_mode != post.edit_mode
        || pre.canvas_focus != post.canvas_focus
        || pre.non_ai_sidebar != post.non_ai_sidebar
        || pre.overlay_fp != post.overlay_fp
        || pre.backstage != post.backstage
        || pre.show_start != post.show_start
        || pre.ribbon_collapsed != post.ribbon_collapsed
        || pre.ribbon_tab != post.ribbon_tab;
    if immediate_sync {
        ChromeSyncAction::ImmediateDiscard("edit_transition_sync")
    } else if nav_streak < 2 {
        ChromeSyncAction::BoundedDiscard("chrome_sync_after_center")
    } else {
        ChromeSyncAction::DeferredRepaint
    }
}

/// 计算 Phase 6 空闲休眠重绘周期：
/// - `busy_ui`（有未完成后台任务/重算/IO）：120ms；
/// - `ants_animating`（选区复制蚂蚁线动画 20s 内）：166ms；
/// - `collab_deadline`（协作会话中存在时间敏感待处理状态，如可排空 outbox、故障转移重试时刻、
///   编辑持锁 8s 续期、访客未确认 5s 宽限计时、委托保存 8s 超时）：与前者取最小精确延迟；
/// - 其余场景（含完全静置、已收敛的协作 Host/Guest 活动或后台标签）返回 `None` 实现 0Hz 休眠，
///   由 `EvtTx` / `HostHeartbeat` / `SessionMonitor` 到达事件主动唤醒。
pub(crate) fn compute_idle_repaint_interval(
    busy_ui: bool,
    ants_animating: bool,
    collab_deadline: Option<Duration>,
) -> Option<Duration> {
    let base = if busy_ui {
        Some(Duration::from_millis(120))
    } else if ants_animating {
        Some(Duration::from_millis(166))
    } else {
        None
    };
    match (base, collab_deadline) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// 判断本帧是否处于纯净网格 / 格内编辑 / 编辑栏打字热路径（可安全清空已消费的 Key/Text/Ime 事件）。
///
/// 停靠式侧边栏（AI 助手、批注、透视字段等）不阻塞网格输入，当焦点位于网格或格内/编辑栏编辑器且无任何
/// 模态/浮动窗口/弹出菜单打开时，仍允许帧尾清空已消费的网格键入与导航事件，避免 6 帧 VSync 级联重绘。
pub(crate) fn is_clean_grid_typing_surface(
    has_any_non_grid_overlay: bool,
    ctx: &egui::Context,
) -> bool {
    !has_any_non_grid_overlay
        && !ui_kit::any_dialog_or_floating_window_open(ctx)
        && !ctx.memory(|m| m.any_popup_open())
        && !ui_kit::any_text_edit_context_menu_open(ctx)
}

/// 判断当对话框/侧边栏内某个可编辑 `TextEdit` 处于稳态焦点时，帧尾是否可安全清空已消费事件。
///
/// 始终保留 `Key::Tab`、`Key::Escape` 及 `Command`/`Ctrl`/`Alt` 组合快捷键，
/// 确保对话框焦点遍历与快捷键（如 `Ctrl+Enter`/`Ctrl+;`/`Ctrl+F`/`Alt+↑↓`/`Esc`）行为完全不变；
/// 仅在多行批注正文编辑框等已锁定上下方向键的控件内清空 `ArrowUp`/`ArrowDown`/`Enter`（按下态），
/// 单行对话框/AI 输入框/查找框内保留 `Key::Enter`（按下态）以免阻断提交动作。
pub(crate) fn should_drain_focused_text_edit_event(
    ev: &egui::Event,
    allow_vertical_arrows: bool,
) -> bool {
    match ev {
        egui::Event::Text(_) | egui::Event::Ime(_) => true,
        egui::Event::Key { pressed: false, .. } => true,
        egui::Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } => {
            if modifiers.command || modifiers.ctrl || modifiers.alt {
                return false;
            }
            if matches!(key, Key::Tab | Key::Escape) {
                return false;
            }
            if !allow_vertical_arrows
                && matches!(key, Key::ArrowUp | Key::ArrowDown | Key::Enter)
            {
                return false;
            }
            true
        }
        _ => false,
    }
}

/// 计算单帧模态对话框门禁布尔初值（不含随后 `ui_kit::is_dialog_blocking(ctx)` 汇总项）。
pub(crate) fn compute_base_dialog_modal(
    dialogs: &DialogsState,
    editor: &EditorSessionState,
    workspace: &AppWorkspaceState,
    doc: &DocState,
    pivot_ui: &PivotUiState,
) -> bool {
    dialogs.note.note_edit.is_some()
        || editor.dv_alert.is_some()
        || editor.flash_pending.as_ref().is_some_and(|p| p.ask())
        || dialogs.data.sort_warn_dlg.is_some()
        || dialogs.format.fmt_dlg
        || dialogs.collab_chart_app.profile_open
        || dialogs.collab_chart_app.about_open
        || dialogs.collab_chart_app.help_open
        || workspace.tab_close_confirm.is_some()
        || doc.load.show_load_diag
        || dialogs.formula.xlink_dlg
        || (dialogs.formula.link_dlg.is_some() && !dialogs.formula.picking_sheet_link())
        || dialogs.cell_sheet.spark_dlg.as_ref().is_some_and(|d| !d.picking())
        || dialogs.cell_sheet.shift_cells_dlg.is_some()
        || dialogs.formula.eval_formula_dlg.is_some()
        || doc.analysis.cross_trace_popup.is_some()
        || dialogs.collab_chart_app.options_dlg_open
        || dialogs.data.csv_export_dlg.is_some()
        || dialogs.collab_chart_app.pic_crop_dlg.is_some()
        || dialogs.data.image_viewer.is_some()
        || (dialogs.formula.fn_wizard.is_some() && editor.wiz_pick.is_none())
        || dialogs.cell_sheet.goto_dlg.is_some()
        || (dialogs.data.ff_dlg.is_some() && dialogs.field_pick.is_none())
        || pivot_ui.field_settings.is_some()
        || pivot_ui.options_pivot_id.is_some()
        || pivot_ui.group_dialog.is_some()
        || pivot_ui.more_sort.is_some()
        || pivot_ui.calc_field_dialog.is_some()
        || pivot_ui.calc_item_dialog.is_some()
        || pivot_ui.solve_order_dialog.is_some()
        || pivot_ui.slicer_settings_dialog.is_some()
        || pivot_ui.report_connections_dialog.is_some()
        || pivot_ui.slicer_picker_pivot_id.is_some()
        || pivot_ui
            .create_wizard
            .as_ref()
            .is_some_and(|w| w.pick_target.is_none())
        || pivot_ui
            .change_source
            .as_ref()
            .is_some_and(|d| !d.picking)
}

/// 窗口几何持久化计算：最大化时保留上次非最大化坐标，正常窗口且尺寸合法时记录新几何。
pub(crate) fn next_saved_window_geom(
    maximized: bool,
    ox: i32,
    oy: i32,
    iw: i32,
    ih: i32,
    last_saved: Option<(i32, i32, i32, i32, bool)>,
    prefs_geom: (Option<f32>, Option<f32>, Option<f32>, Option<f32>),
) -> (i32, i32, i32, i32, bool) {
    if maximized {
        let prev = last_saved.unwrap_or((
            prefs_geom.0.map(|v| v.round() as i32).unwrap_or(ox),
            prefs_geom.1.map(|v| v.round() as i32).unwrap_or(oy),
            prefs_geom.2.map(|v| v.round() as i32).unwrap_or(iw).max(760),
            prefs_geom.3.map(|v| v.round() as i32).unwrap_or(ih).max(420),
            false,
        ));
        (prev.0, prev.1, prev.2, prev.3, true)
    } else if iw >= 760 && ih >= 420 {
        (ox, oy, iw, ih, false)
    } else {
        last_saved.unwrap_or((0, 0, 1440, 900, false))
    }
}

// ============================================================================
// 2. Narrow State Views & FramePipelineHost Trait
// ============================================================================

/// 帧流水线短生命周期只读状态视图（零 `SheetApp` 依赖）。
pub(crate) struct FramePipelineRef<'a> {
    pub(crate) wb: &'a sheetcore::Workbook,
    pub(crate) sheet_idx: usize,
    pub(crate) sel: (u32, u32),
    pub(crate) sel_end: (u32, u32),
    pub(crate) doc_gen: u64,
    pub(crate) doc_uid: u64,
    pub(crate) tasks: &'a DocumentTasks,
    pub(crate) net: &'a Option<Net>,
    pub(crate) doc: &'a DocState,
    pub(crate) status: &'a str,
    pub(crate) editing: &'a Option<EditState>,
    pub(crate) ai: &'a AiState,
    pub(crate) workspace: &'a AppWorkspaceState,
    pub(crate) app: &'a AppRuntimeState,
    pub(crate) editor: &'a EditorSessionState,
    #[allow(dead_code)]
    pub(crate) find_jobs: &'a FindJobsState,
    pub(crate) interaction: &'a GridInteractionState,
    pub(crate) chrome: &'a ChromeState,
    pub(crate) caches: &'a RenderCacheState,
    pub(crate) probes: &'a ProbeState,
}

/// 帧流水线短生命周期可变状态视图（保留 `wb` / `undo` 原字段名以服从 M1 棘轮检测）。
pub(crate) struct FramePipelineCtx<'a> {
    pub(crate) wb: &'a mut sheetcore::Workbook,
    pub(crate) undo: &'a mut sheetcore::undo::UndoStack,
    pub(crate) sheet_idx: &'a mut usize,
    pub(crate) sel: &'a mut (u32, u32),
    pub(crate) sel_end: &'a mut (u32, u32),
    pub(crate) doc_uid: u64,
    pub(crate) doc_gen: &'a mut u64,
    pub(crate) tasks: &'a mut DocumentTasks,
    pub(crate) net: &'a Option<Net>,
    pub(crate) doc: &'a mut DocState,
    pub(crate) status: &'a mut String,
    pub(crate) editing: &'a mut Option<EditState>,
    pub(crate) find: &'a mut FindState,
    pub(crate) ai: &'a mut AiState,
    pub(crate) pivot_ui: &'a mut PivotUiState,
    pub(crate) workspace: &'a mut AppWorkspaceState,
    pub(crate) app: &'a mut AppRuntimeState,
    pub(crate) editor: &'a mut EditorSessionState,
    pub(crate) clipboard: &'a mut ClipboardState,
    pub(crate) interaction: &'a mut GridInteractionState,
    pub(crate) chrome: &'a mut ChromeState,
    pub(crate) dialogs: &'a mut DialogsState,
    pub(crate) caches: &'a mut RenderCacheState,
    pub(crate) probes: &'a mut ProbeState,
}

/// 名称框下拉列表条目目标：直接按作用域/公式或工作簿表格跳转，绝不跌落到新建定义名称。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NameBoxPick {
    DefinedName {
        name: String,
        scope: Option<usize>,
        body: String,
    },
    Table {
        sheet: usize,
        name: String,
        range: (u32, u32, u32, u32),
    },
}

impl NameBoxPick {
    pub(crate) fn display_name(&self) -> &str {
        match self {
            Self::DefinedName { name, .. } => name.as_str(),
            Self::Table { name, .. } => name.as_str(),
        }
    }
}

/// Apply local shadowing *before* hiding private definitions. Otherwise
/// displaying the global name and confirming it can select another cell.
pub(crate) fn name_box_definitions(
    wb: &sheetcore::Workbook,
    sheet_idx: usize,
) -> impl Iterator<Item = &(String, Option<usize>, String)> {
    let local: std::collections::HashSet<_> = wb.names.iter()
        .filter(|(_, scope, _)| *scope == Some(sheet_idx))
        .map(|(name, _, _)| name.to_ascii_lowercase()).collect();
    wb.names.iter().filter(move |(name, scope, _)| {
        let visible = match *scope {
            Some(si) => si == sheet_idx,
            None => local.is_empty() || !local.contains(&name.to_ascii_lowercase()),
        };
        visible && !wb.is_name_hidden(name, *scope)
    })
}

/// 收集当前工作表在名称框下拉中可见的条目：
/// - 工作簿全局名称 + 当前表局部名称（同名的本表局部名称优先遮蔽全局名称，跳过其他表私有局部名称与规划求解隐藏名称）；
/// - 工作簿中全部结构化表格（`sh.tables`）。
pub(crate) fn visible_name_box_entries(
    wb: &sheetcore::Workbook,
    sheet_idx: usize,
) -> Vec<(String, NameBoxPick)> {
    let mut entries: Vec<(String, NameBoxPick)> = Vec::new();
    for (n, scope, body) in name_box_definitions(wb, sheet_idx) {
        entries.push((
            format!("{n}   ={body}"),
            NameBoxPick::DefinedName { name: n.clone(), scope: *scope, body: body.clone() },
        ));
    }
    for (si, sh) in wb.sheets.iter().enumerate() {
        for tb in &sh.tables {
            let (r1, c1, r2, c2) = tb.range;
            let label = format!(
                "{}   ({}!{}:{})",
                tb.name,
                sh.name,
                cell_name(r1, c1),
                cell_name(r2, c2),
            );
            entries.push((
                label,
                NameBoxPick::Table {
                    sheet: si,
                    name: tb.name.clone(),
                    range: tb.range,
                },
            ));
        }
    }
    entries
}

/// 帧流水线窄接口宿主门面（薄适配层位于 `main.rs`，本模块零 `SheetApp` 引用）。
pub(crate) trait FramePipelineHost {
    fn commit_probe_cell(&mut self, r: u32, c: u32, cell: Cell) -> bool;
    fn ctx(&self) -> FramePipelineRef<'_>;
    fn ctx_mut(&mut self) -> FramePipelineCtx<'_>;

    // Phase 1 hooks
    fn open_dropped_workbooks(&mut self, ctx: &egui::Context);
    fn begin_edit(&mut self, initial: Option<String>);
    fn switch_sheet_for_ref(&mut self, idx: usize);
    fn goto_cycle_target(&mut self, sheet: usize, cell: (u32, u32));
    fn insert_pick_reference(&mut self, r: u32, c: u32) -> String;
    fn commit_edit(&mut self, advance: Option<(i32, i32)>) -> bool;
    fn ribbon_action(&mut self, cmd: &str, ctx: &egui::Context);
    fn open_pivot_grid_filter(
        &mut self,
        pivot_id: u64,
        target: sheetcore::pivot_engine::PivotFilterTarget,
        pos: egui::Pos2,
    );
    fn view_axes(
        &self,
    ) -> (
        std::sync::Arc<sheetcore::layout::Axis>,
        std::sync::Arc<sheetcore::layout::Axis>,
    );
    fn run_tb_drag_step(
        &mut self,
        start: egui::Pos2,
        end: egui::Pos2,
        rects: &[(usize, (f32, f32, f32, f32))],
        tbs: &[sheetcore::textbox::TextBox],
    ) -> bool;
    fn autofit_col(&mut self, ctx: &egui::Context, col: u32);
    fn autofit_row(&mut self, ctx: &egui::Context, row: u32);
    fn run_mandatory_update(&mut self, ctx: &egui::Context) -> bool;
    fn run_phase1_async_polls(&mut self, ctx: &egui::Context, times: &mut crate::slow_frame::Timings);

    // Phase 2 grouped stage hooks
    fn run_phase2_pre_probe_dialogs(&mut self, ctx: &egui::Context);
    fn run_phase2_sc_probes(&mut self, ctx: &egui::Context);
    fn run_phase2_chart_and_find_scan(&mut self, ctx: &egui::Context);
    fn run_phase2_find_and_data_dialogs(&mut self, ctx: &egui::Context);
    fn run_phase2_post_preview_dialogs_and_pivot_polls(&mut self, ctx: &egui::Context);
    fn has_active_or_external_pivot_at_sel(&self) -> bool;
    fn run_phase2_pivot_dialogs(&mut self, ctx: &egui::Context, show_slicers: bool);
    fn run_phase2_tool_and_overlay_dialogs(&mut self, ctx: &egui::Context);

    // Phase 3 hooks
    fn set_zoom(&mut self, zoom: f32);
    fn window_resize_edges(&mut self, ctx: &egui::Context);
    fn draw_wps_title_bar(&mut self, ctx: &egui::Context);
    fn draw_file_menu(&mut self, ctx: &egui::Context);
    fn draw_ribbon_tab_file(&mut self, ui: &mut egui::Ui);
    fn draw_ribbon_tabs(&mut self, ui: &mut egui::Ui);
    fn draw_ribbon_body(&mut self, ui: &mut egui::Ui);
    fn draw_compact_ribbon_bar(&mut self, ui: &mut egui::Ui);
    fn is_delegated_collab_client(&self) -> bool;
    fn command_enabled(&self, action: &str) -> bool;
    fn command_exec(&mut self, action: &str, ctx: &egui::Context);
    fn toggle_comments_panel(&mut self, ctx: &egui::Context);
    fn toggle_ai_from_ui(&mut self, ctx: &egui::Context);
    fn open_firewall_port(&mut self);
    fn matching_defined_name_for_sel(&self) -> Option<String>;
    fn sel_rect(&self) -> (u32, u32, u32, u32);
    fn goto_name(&mut self);
    fn goto_name_box_pick(&mut self, pick: NameBoxPick);
    fn is_on_edit_origin(&self) -> bool;
    fn lock_holder(&self, row: u32, col: u32) -> Option<String>;
    fn format_cell_edit_text(&self, r: u32, c: u32) -> String;
    fn focus_edit(&mut self, spot: EditSpot);
    fn clear_formula_pick_interaction(&mut self);
    fn clear_formula_pick_state(&mut self);
    fn ensure_recent_fns(&mut self);
    fn recent_fns_slice(&self) -> &[String];
    fn apply_formula_help_pick_and_sync(
        &mut self,
        ctx: &egui::Context,
        edit_id: egui::Id,
        help: &FormulaHelp,
        idx: usize,
        before_text_edit: bool,
    );
    fn step_formula_point_ref(&mut self, dr: i32, dc: i32, shift: bool, ctrl: bool);
    fn select_formula_help_arg(&mut self, ctx: &egui::Context, edit_id: egui::Id, arg_idx: usize);
    fn commit_edit_fill_selection(&mut self);
    fn cancel_edit(&mut self);
    fn open_fn_wizard(&mut self);
    fn draw_notice_banner(&mut self, ctx: &egui::Context);

    // Phase 4 hooks
    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)>;
    fn selection_stats_label_cached(&mut self, ctx: &egui::Context, mask: u8) -> (String, u64);
    fn set_zoom_interactive(&mut self, zoom: f32, ctx: &egui::Context);
    fn zoom_to_selection(&mut self, ctx: &egui::Context);
    fn toggle_spotlight(&mut self);
    fn draw_audit_status_pill(&mut self, ui: &mut egui::Ui);
    fn draw_backup_status_pill(&mut self, ui: &mut egui::Ui);
    fn tick_backup_center(&mut self, ctx: &egui::Context);
    fn draw_backup_center(&mut self, ctx: &egui::Context);
    fn is_biff8_compat_inplace_open(&self, diag: &sheetcore::xlsx::LoadDiag) -> bool;
    fn conflict_drafts_button_label(&self) -> String;
    fn copy_cancelled_offline_drafts_to_clipboard(&mut self);
    fn clear_cancelled_offline_drafts(&mut self);
    fn recalc_all_async(&mut self);
    fn ensure_visible(&mut self);
    fn show_queued_paste(&mut self, ui: &mut egui::Ui);
    fn draw_wps_bottom_bar(&mut self, ctx: &egui::Context);
    fn poll_ai(&mut self, ctx: &egui::Context);
    fn open_any(&mut self, path: PathBuf);
    fn recovery_dialog(&mut self, ctx: &egui::Context);
    fn enforce_sidebar_slots(&mut self) -> bool;
    fn set_canvas_focus(&mut self, focus: CanvasFocus);
    fn close_non_ai_sidebar(&mut self, slot: RightSidebarSlot, reason: CloseReason);
    fn draw_version_history_sidebar(&mut self, ctx: &egui::Context);
    fn poll_external_pivot_pending(&mut self, ctx: &egui::Context);
    fn draw_ai_panel(&mut self, ctx: &egui::Context);
    fn draw_comments_panel(&mut self, ctx: &egui::Context);
    fn draw_pivot_sidebar(&mut self, ctx: &egui::Context);
    fn draw_chart_studio_sidebar(&mut self, ctx: &egui::Context);
    fn draw_shape_studio_sidebar(&mut self, ctx: &egui::Context);

    // Phase 5 hooks
    fn has_any_non_grid_overlay(&self) -> bool;
    fn center_chrome_key(&self) -> CenterChromeKey;
    fn handle_command_keys(&mut self, ctx: &egui::Context) -> bool;
    fn home_page(&mut self, ui: &mut egui::Ui);
    fn handle_keys(&mut self, ctx: &egui::Context);
    fn draw_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context);
    fn sync_pivot_sidebar_selection(&mut self);
    fn backstage_ui(&mut self, ctx: &egui::Context);

    // Phase 6 hooks
    fn commit_edit_before_close(&mut self, ctx: &egui::Context);
    fn advance_save_and_exit(&mut self, ctx: &egui::Context);
    fn start_silent_recalc(&mut self, ctx: &egui::Context);
    fn recalc_async(&mut self, sheet: Option<usize>);
    fn save(&mut self, force_dialog: bool);
}

// ============================================================================
// 3. Top-Level 6-Phase Frame Entrypoint
// ============================================================================

/// After accepting a reference the active sheet can be different from
/// the one where a command was issued. Never route the tail across tabs.
struct EditTail {
    spot: EditSpot,
    doc: u64,
    sheet: u64,
    events: Vec<egui::Event>,
}

fn deliver_edit_text(host: &mut impl FramePipelineHost, ctx: &egui::Context, text: &str) {
    if text.is_empty() {
        return;
    }
    let st = host.ctx();
    let sheet = st.editor.edit_sheet.filter(|&s| s < st.wb.sheets.len()).unwrap_or(st.sheet_idx);
    let (row, col) = st.editor.edit_sel.unwrap_or(st.sel);
    let style = st.wb.styles.get(st.wb.sheet(sheet).style_of(row, col)).clone();
    if let Some(ed) = host.ctx_mut().editing.as_mut() {
        crate::edit_input::insert(ctx, ed, &style, text);
    }
    host.clear_formula_pick_state();
}

fn prepare_edit_input(host: &mut impl FramePipelineHost, ctx: &egui::Context) -> Option<EditTail> {
    let st = host.ctx();
    let ed = st.editing.as_ref()?;
    if st.app.backstage || st.chrome.dialog_modal || st.editor.dv_alert.is_some()
        || st.chrome.font_menu || st.chrome.size_menu || st.chrome.color_popup.is_some()
        || st.chrome.palette_open || st.chrome.keytips || st.interaction.ctx_menu.is_some()
    {
        return None;
    }
    let multiline = (ed.spot == EditSpot::FormulaBar && st.editor.fx_expanded) || ed.buf.contains('\n');
    let (spot, doc, sheet) = (ed.spot, st.doc_uid, st.wb.sheet(st.sheet_idx).identity);
    let input = crate::edit_input::take_input(ctx, host.ctx_mut().editing.as_mut()?, multiline, doc, sheet)?;
    let tail = (!input.tail.is_empty()).then(|| EditTail {
        spot, doc, sheet, events: input.tail,
    });
    deliver_edit_text(host, ctx, &input.text);
    tail
}

fn deliver_edit_tail(
    host: &mut impl FramePipelineHost,
    ctx: &egui::Context,
    tail: &mut Option<EditTail>,
    spot: EditSpot,
) {
    let Some(tail) = tail.take_if(|t| t.spot == spot) else { return };
    let st = host.ctx();
    if st.doc_uid != tail.doc || st.wb.sheet(st.sheet_idx).identity != tail.sheet
        || st.app.backstage || st.workspace.show_start || st.chrome.dialog_modal
        || st.editor.dv_alert.is_some() || ui_kit::is_dialog_blocking(ctx)
        || ui_kit::companion_owns_keyboard(ctx)
    {
        return;
    }
    let mut events = tail.events;
    if let Some(ed) = st.editing.as_ref() {
        // An arrow can pick a reference or a completion can keep the same
        // draft. Its next Enter and any later typing must stay in order.
        if ed.spot == spot && ed.dv_error.is_none() && !ed.ime_composing {
            if let Some(ed) = host.ctx_mut().editing.as_mut() {
                crate::edit_input::resume_editor(ctx, ed, tail.doc, tail.sheet, events);
            }
        }
        return;
    }

    let next = crate::edit_input::next_editor_command(&events).map(|pos| events.split_off(pos));
    if spot == EditSpot::FormulaBar && next.is_none() {
        // Grid dispatch is still ahead of us.
        ctx.input_mut(|i| i.events.extend(events));
        return;
    }
    // Dispatch only what opens the new draft. A correction or a second
    // Enter must go through that draft's own editor before a later save.
    let before = ctx.input_mut(|i| std::mem::replace(&mut i.events, events));
    if !host.handle_command_keys(ctx) {
        host.handle_keys(ctx);
    }
    ctx.input_mut(|i| i.events = before);
    if let Some(next) = next {
        let st = host.ctx_mut();
        if st.doc_uid != tail.doc || st.wb.sheet(*st.sheet_idx).identity != tail.sheet
            || st.editor.dv_alert.is_some()
        {
            return;
        }
        let Some(ed) = st.editing.as_mut() else { return };
        if next.first().is_some_and(crate::edit_input::save_press) {
            let before = ctx.input_mut(|i| std::mem::replace(&mut i.events, next));
            host.handle_command_keys(ctx);
            ctx.input_mut(|i| i.events = before);
        } else {
            crate::edit_input::resume_editor(ctx, ed, tail.doc, tail.sheet, next);
        }
    }
}

/// 单帧主入口：维护单元格光标守卫并按既定顺序严格执行 6 个帧阶段。
pub(crate) fn run_frame(
    host: &mut impl FramePipelineHost,
    ctx: &egui::Context,
    cpu_usage: Option<f32>,
) {
    struct CellCursorFrameGuard<'a>(&'a egui::Context);
    impl Drop for CellCursorFrameGuard<'_> {
        fn drop(&mut self) {
            let want_cell = self.0.output(|o| o.cursor_icon) == egui::CursorIcon::Cell;
            let native_ppp = self
                .0
                .native_pixels_per_point()
                .unwrap_or_else(|| self.0.pixels_per_point());
            win_chrome::sync_cell_cursor(want_cell, native_ppp);
        }
    }
    let _cell_cursor_guard = CellCursorFrameGuard(ctx);

    // 阶段 1：帧首主题/窗口几何、撤销压缩与后台异步任务轮询
    {
        let fctx = host.ctx_mut();
        fctx.caches.ui_ctx = Some(ctx.clone());
        fctx.doc.collab.outbox.begin_frame_window();
    }
    let mut trace = crate::slow_frame::Frame::begin();
    let frame_start = update_phase1_frame_init_and_async_polls(host, ctx);
    poll_background_tasks(host, ctx, &mut trace.phases);
    // 同一帧先接收后台探测和协作通告，再决定是否分发任何工作簿输入。
    if host.run_mandatory_update(ctx) {
        sanitize_dangling_accesskit_focus(ctx);
        return;
    }
    if !host.ctx().chrome.held_command_keys.is_empty() {
        ctx.input_mut(|i| crate::key_dispatch::filter_command_repeats(
            i, &mut host.ctx_mut().chrome.held_command_keys, 0,
        ));
    }
    let mut tail = prepare_edit_input(host, ctx);
    host.open_dropped_workbooks(ctx);
    let chrome_key_before_ui = host.center_chrome_key();
    let focused_before_ui = ctx.memory(|m| m.focused());
    // 阶段 2：浮动对话框、工具窗与模态阻塞状态登记
    let t = Instant::now();
    update_phase2_floating_dialogs_and_popups(host, ctx);
    trace.phases.dialogs = t.elapsed();
    // 阶段 3：缩放手势、标题栏、功能区与编辑栏
    let fx_grid_preview = update_phase3_top_chrome_and_formula_bar(host, ctx);
    deliver_edit_tail(host, ctx, &mut tail, EditSpot::FormulaBar);
    // 阶段 4：状态栏、工作表底栏、协作光标广播与左右侧边栏
    update_phase4_status_bar_and_sidebars(host, ctx);
    // 阶段 5：中央网格/开始页、快捷键分发、编辑栏零滞后预览、Chrome 同步与后台视图
    let t = Instant::now();
    let clean_typing_surface_before =
        update_phase5_central_grid_and_chrome_sync(host, ctx, fx_grid_preview);
    deliver_edit_tail(host, ctx, &mut tail, EditSpot::Grid);
    trace.phases.grid = t.elapsed();
    // 阶段 6：加载遮罩、收尾探针、空闲休眠重绘调度与纯净打字事件清理
    PHASE6_CALC_ELAPSED.with(|c| c.set(Duration::ZERO));
    update_phase6_overlays_probes_and_repaint_schedule(
        host,
        ctx,
        cpu_usage,
        frame_start,
        clean_typing_surface_before,
    );
    trace.phases.calc += PHASE6_CALC_ELAPSED.with(|c| c.replace(Duration::ZERO));
    drain_consumed_typing_events(
        host,
        ctx,
        clean_typing_surface_before,
        chrome_key_before_ui,
        focused_before_ui,
    );
    sanitize_dangling_accesskit_focus(ctx);
    if frame_start.elapsed() >= Duration::from_millis(50) {
        host.ctx_mut().workspace.autosave_pace.note_slow_frame(Instant::now());
    }
    trace.finish(|| {
        let st = host.ctx();
        let rooms = usize::from(st.net.is_some()) + st.workspace.tabs.iter()
            .filter(|t| matches!(t, TabSlot::Parked(d) if d.core.net.is_some())).count();
        (st.workspace.tabs.len(), rooms, st.doc.collab.peers_list.len())
    });
}

// ============================================================================
// 4. Phase 1 & Phase 2
// ============================================================================

#[derive(Clone, Debug)]
struct ToastStep {
    action: crate::action_feedback::NextStep,
    doc_uid: u64,
    sheet_id: u64,
    generation: u64,
    hidden_rows: u64,
    filter: Option<std::sync::Arc<sheetcore::sort_filter::Filter>>,
}

impl ToastStep {
    fn current(&self, st: &FramePipelineRef<'_>) -> bool {
        !st.workspace.show_start && self.doc_uid == st.doc_uid
            && self.generation == st.doc_gen
            && st.wb.sheets.get(st.sheet_idx).is_some_and(|sh| {
                self.sheet_id == sh.identity && self.hidden_rows == sh.hidden_rows.revision()
            })
    }
}

#[derive(Clone, Debug)]
struct FloatingToastState {
    message: String,
    level: ui_kit::ToastLevel,
    started_at: f64,
    duration: f32,
    next_step: Option<ToastStep>,
}

impl Default for FloatingToastState {
    fn default() -> Self {
        Self {
            message: String::new(),
            level: ui_kit::ToastLevel::Info,
            started_at: 0.0,
            duration: 0.0,
            next_step: None,
        }
    }
}

fn floating_toast_state_id() -> egui::Id {
    egui::Id::new("cellan_floating_toast_state")
}

#[cfg(test)]
pub(crate) fn floating_toast_text(ctx: &egui::Context) -> Option<String> {
    ctx.data(|d| d.get_temp::<FloatingToastState>(floating_toast_state_id())).map(|t| t.message)
}

/// 推入一条轻量化悬浮反馈通知（存入 `egui::Context` 临时数据槽，零新增 `SheetApp` 顶层字段）。
pub(crate) fn push_floating_toast(
    ctx: &egui::Context,
    message: impl Into<String>,
    level: ui_kit::ToastLevel,
    duration: f32,
) {
    push_toast_with_next_step(ctx, message, level, duration, None);
}

fn push_toast_with_next_step(
    ctx: &egui::Context,
    message: impl Into<String>,
    level: ui_kit::ToastLevel,
    duration: f32,
    next_step: Option<ToastStep>,
) {
    let msg = message.into();
    if msg.trim().is_empty() || !duration.is_finite() || duration <= 0.0 {
        return;
    }
    let now = ctx.input(|i| i.time);
    ctx.data_mut(|d| {
        d.insert_temp(
            floating_toast_state_id(),
            FloatingToastState {
                message: msg,
                level,
                started_at: now,
                duration,
                next_step,
            },
        );
    });
    ctx.request_repaint();
}

/// 顶部常驻横幅当前是否正以显式横幅形式展示（排除启动页隐藏、恢复侧栏同源隐藏与无按钮 Info 浮卡）。
fn is_persistent_notice_banner_visible(
    banner: &crate::NoticeBanner,
    show_start: bool,
    app: &AppRuntimeState,
) -> bool {
    if show_start {
        return false;
    }
    if banner.level == crate::NoticeLevel::Info && banner.actions.is_empty() {
        return false;
    }
    if banner.tag == Some("recovery")
        && (app.is_non_ai_sidebar_open(RightSidebarSlot::Recovery) || app.backup_center.open)
    {
        return false;
    }
    true
}

/// 底部状态栏抑制第三份同文长句时的常驻横幅标签范围（仍完整保留在顶部横幅、协作状态胶囊与 `消息 N` 历史中）。
fn suppresses_redundant_status_bar_text(tag: Option<&'static str>) -> bool {
    matches!(
        tag,
        Some(
            "save_err"
                | "collab_fw_blocked"
                | "collab_join_blocked_dirty"
                | "collab_join_denied"
                | "collab_lease_lost"
                | "collab_conflict"
        )
    )
}

fn truncate_collab_user_label(user: &str, max_chars: usize) -> String {
    let trimmed = user.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let prefix: String = trimmed
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        format!("{prefix}…")
    }
}

fn format_foreign_host_identity(user: &str, host: &str, en: bool) -> String {
    let u = user.trim();
    let h = host.trim();
    match (u.is_empty(), h.is_empty()) {
        (false, false) => {
            if en {
                format!("{u} ({h})")
            } else {
                format!("{u}（{h}）")
            }
        }
        (false, true) => u.to_string(),
        (true, false) => h.to_string(),
        (true, true) => crate::i18n::pick("其他同事", "Another user").to_string(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AutoSaveUiMode {
    NormalToggle,
    AwaitingRoom,
    PausedWarning,
    Discovering,
}

/// Until the first member joins, an automatically hosted document follows
/// the personal default. Never overwrite a live room when another tab changes it.
pub(crate) fn sync_autosave_defaults(
    workspace: &AppWorkspaceState, active: Option<&Net>, tasks: &DocumentTasks, enabled: bool,
) {
    for slot in &workspace.tabs {
        let (net, policy) = match slot {
            TabSlot::Active => (active, tasks.shared_autosave),
            TabSlot::Parked(doc) => (doc.core.net.as_ref(), doc.core.tasks.shared_autosave),
        };
        if policy.is_none() && let Some(n) = net.filter(|n| n.hosting) {
            n.update_solo_autosave(enabled);
        }
    }
}

/// 顶栏自动保存开关的悬停说明：严格区分后台自动写回、关闭前弹窗确认（不静默写回）与独立的自动恢复草稿设置。
pub(crate) fn normal_autosave_toggle_tooltip(
    shared_host: bool,
    autosave_on: bool,
    autorecover_on: bool,
) -> String {
    let tr = crate::i18n::pick;
    if shared_host {
        let state = if autosave_on {
            tr("自动保存已开启。此开关只影响当前共享工作簿。", "AutoSave is on. This switch affects only this shared workbook.")
        } else {
            tr("自动保存已关闭。开启仅影响此共享工作簿。", "AutoSave is off. Turning it on affects only this shared workbook.")
        };
        let policy = tr(
            "每位成员都能开关，状态同步给所有人。主持人的电脑负责写入共享原件。连续修改会在后台合并保存，大表会根据耗时调整间隔。",
            "Anyone can switch AutoSave on or off for everyone. The host's computer saves grouped edits to the original in the background and adapts the interval to the save time.",
        );
        let manual = tr(
            "在线成员都可按 Ctrl+S 直接保存共享原件。关闭自动保存后，关表时如有未保存修改会先询问。",
            "Anyone in the session can press Ctrl+S to save the shared original directly. With AutoSave off, closing with unsaved changes prompts for confirmation.",
        );
        return format!("{state}\n{policy}\n{manual}");
    }
    let policy = if autosave_on {
        tr(
            "自动保存已开启。连续修改会合并，后台写回原文件。此设置也适用于其他可自动保存的工作簿。",
            "AutoSave is on. Edits are grouped and written to original files in the background across eligible workbooks.",
        )
    } else {
        tr(
            "开启后，连续修改会合并，后台写回原文件。其他可自动保存的工作簿中已有的修改也会写回。",
            "AutoSave groups edits and writes them to original files in the background. Turning it on also saves pending edits in other eligible workbooks.",
        )
    };
    let manual = tr(
        "关闭自动保存后，不会在后台或关闭时静默写回。按 Ctrl+S 保存，关表时如有未保存修改会先询问。",
        "With AutoSave off, changes are not silently written back. Use Ctrl+S to save. Closing with unsaved changes prompts for confirmation.",
    );
    let recovery = if autorecover_on {
        tr("自动恢复草稿已单独开启。", "AutoRecover drafts are enabled separately.")
    } else {
        tr(
            "自动恢复草稿已关闭，不会生成异常退出恢复草稿。",
            "AutoRecover is off, so no crash-recovery drafts are created.",
        )
    };
    let scope = tr(
        "单独设置过的共享工作簿仍按各自的设置保存。",
        "Shared workbooks with their own setting keep following it.",
    );
    format!("{policy}\n{scope}\n{manual}\n{recovery}")
}

struct CollabStatusPillSpec {
    text: String,
    tooltip: String,
    fill: Color32,
    border: Color32,
    fg: Color32,
    clickable: bool,
}

/// 断线后顶部按钮的悬停说明。只按是否有未写盘改动描述，没有保存回执就不说已保存。
fn disconnected_share_hint(
    status: &crate::collab_session::CollabSaveStatus,
    wb_dirty: bool,
) -> &'static str {
    use crate::collab_session::CollabSaveStatus;
    let dirty = match status {
        CollabSaveStatus::GuestDisconnected { dirty } => *dirty,
        _ => wb_dirty,
    };
    if dirty {
        crate::i18n::pick(
            "协作连接已断开，当前改动还没有保存到文件。点击打开协作面板重连、接任主持人，或另存本地副本",
            "Collaboration disconnected; your edits have not been saved to a file yet. Click to reconnect, take over host, or save a local copy.",
        )
    } else {
        crate::i18n::pick(
            "协作连接已断开，没有未保存的改动。点击打开协作面板重连或接任主持人",
            "Collaboration disconnected; there are no unsaved edits. Click to reconnect or take over host.",
        )
    }
}

/// 本文档有还没提交的单元格输入（含等待数据验证确认的输入）。这类内容不会随主持人保存写入文件。
fn has_uncommitted_input(rd: &FramePipelineRef<'_>) -> bool {
    rd.editor.dv_alert.is_some()
        || (rd.editing.is_some() && rd.editor.edit_doc_uid.is_none_or(|uid| uid == rd.doc_uid))
}

/// 来宾输入中途的状态：主持人的保存回执只覆盖已提交的内容。
fn guest_draft_pill_spec(has_local_copy: bool, pal: theme::ThemePalette) -> CollabStatusPillSpec {
    CollabStatusPillSpec {
        text: crate::i18n::pick("编辑中 · 仅保存已提交的内容", "Editing · Only committed edits are saved")
            .to_string(),
        tooltip: if has_local_copy {
            crate::i18n::pick(
                "协作面板只保存已提交的内容。按回车提交当前输入，或按 Ctrl+S 提交并同时保存共享原件和本地副本。",
                "The Share panel only saves committed edits. Press Enter to commit your input, or Ctrl+S to commit and save both the shared original and your local copy.",
            )
        } else {
            crate::i18n::pick(
                "协作面板只保存已提交的内容。按回车提交当前输入，或按 Ctrl+S 提交并保存共享原件。",
                "The Share panel only saves committed edits. Press Enter to commit your input, or Ctrl+S to commit and save the shared original.",
            )
        }
        .to_string(),
        fill: pal.warn_bg,
        border: pal.warn_border(),
        fg: pal.warn_fg,
        clickable: true,
    }
}

/// 本地副本写入成功也会清除 dirty，不能据此判断共享原件已保存。
fn guest_save_tooltip(
    status: &crate::collab_session::CollabSaveStatus,
    has_local_copy: bool,
) -> String {
    use crate::collab_session::CollabSaveStatus;
    let tr = crate::i18n::pick;
    let (state, last_saved) = match status {
        CollabSaveStatus::GuestDisconnected { dirty } => {
            return if *dirty {
                tr(
                    "协作连接已断开且当前含未保存改动。请打开右侧协作面板重连、接任主持人或另存副本。",
                    "Collaboration disconnected with unsaved edits. Open the Share panel to reconnect, take over host, or save a copy.",
                )
            } else {
                tr(
                    "协作连接已断开。请打开右侧协作面板重连或接任主持人。",
                    "Collaboration disconnected. Open the Share panel to reconnect or take over host.",
                )
            }
            .to_string();
        }
        CollabSaveStatus::GuestSyncedUnsyncedLocal => {
            return tr(
                "此工作簿有仅在本地的修改，无法同步到共享原件。按 Ctrl+Shift+S 另存副本保留这些修改。",
                "Some local edits cannot sync to the shared original. Press Ctrl+Shift+S to save a copy and keep them.",
            )
            .to_string();
        }
        CollabSaveStatus::GuestSyncing => (
            tr("正在同步更改。保存时会等待已提交的修改同步完成。", "Syncing edits. Saving waits for committed changes to sync."),
            None,
        ),
        CollabSaveStatus::GuestSyncedWaitingHostSave { requesting_save, last_saved_hhmm } => (
            if *requesting_save {
                tr("正在保存共享原件，请等待保存确认。", "Saving the shared original. Waiting for confirmation.")
            } else {
                tr("更改已同步，共享原件待保存。", "Edits are synced. The shared original still needs saving.")
            },
            *last_saved_hhmm,
        ),
        CollabSaveStatus::GuestSyncedHostSaved { last_saved_hhmm } => (
            if has_local_copy {
                tr("更改已同步。本地副本保存成功不代表共享原件已保存。", "Edits are synced. Saving your local copy does not confirm that the shared original was saved.")
            } else if last_saved_hhmm.is_none() {
                tr("更改已同步，尚未收到共享原件的保存确认。", "Edits are synced. No save confirmation for the shared original yet.")
            } else {
                tr("更改已同步。", "Edits are synced.")
            },
            *last_saved_hhmm,
        ),
        _ => return String::new(),
    };
    let shortcuts = if has_local_copy {
        tr(
            "按 Ctrl+S 同时保存共享原件和本地副本。按 Ctrl+Shift+S 单独另存副本。",
            "Ctrl+S saves both the shared original and your local copy. Ctrl+Shift+S saves a separate copy.",
        )
    } else {
        tr(
            "按 Ctrl+S 直接保存共享原件。按 Ctrl+Shift+S 单独另存副本。",
            "Ctrl+S saves the shared original directly. Ctrl+Shift+S saves a separate copy.",
        )
    };
    match last_saved {
        Some((h, m)) if crate::i18n::is_en() => format!("{state} Shared original last saved at {h:02}:{m:02}.\n{shortcuts}"),
        Some((h, m)) => format!("{state}共享原件上次保存于 {h:02}:{m:02}。\n{shortcuts}"),
        None => format!("{state}\n{shortcuts}"),
    }
}

fn collab_save_status_pill_spec(
    status: &crate::collab_session::CollabSaveStatus,
    has_local_copy: bool,
    pal: theme::ThemePalette,
) -> Option<CollabStatusPillSpec> {
    use crate::collab_session::CollabSaveStatus;
    let en = crate::i18n::is_en();
    match status {
        CollabSaveStatus::LocalStandalone => None,
        CollabSaveStatus::BlockedByForeignHost {
            user,
            host,
            dirty,
            firewalled,
        } => {
            let who = if !user.trim().is_empty() {
                truncate_collab_user_label(user, 10)
            } else if !host.trim().is_empty() {
                truncate_collab_user_label(host, 16)
            } else {
                crate::i18n::pick("他人", "host").to_string()
            };
            let who_full = format_foreign_host_identity(user, host, en);
            let text = if en {
                if *dirty {
                    format!("Local unsaved · {who} hosting")
                } else {
                    format!("Not joined · {who} hosting")
                }
            } else if *dirty {
                format!("仅本地未保存 · {who}主持中")
            } else {
                format!("未加入协作 · {who}主持中")
            };
            let tooltip = if en {
                if *firewalled {
                    format!(
                        "{who_full} is hosting this file, but a firewall may be blocking direct connection. Edits remain local only. Click to open the Share panel."
                    )
                } else if *dirty {
                    format!(
                        "{who_full} is hosting this file. Your edits are local only and will not overwrite the original file. Click to open the Share panel to save a copy and join."
                    )
                } else {
                    format!(
                        "{who_full} is hosting this file. Click to open the Share panel to join collaboration or save a local copy."
                    )
                }
            } else if *firewalled {
                format!(
                    "{who_full} 正在主持此文件，但网络或防火墙可能拦截了直连。当前改动仅保留在本地，点击打开协作面板重连或另存副本"
                )
            } else if *dirty {
                format!(
                    "{who_full} 正在主持此文件，你的改动目前仅保留在本地且不会覆盖原文件。点击打开协作面板另存副本并加入，或放弃改动加入协作"
                )
            } else {
                format!("{who_full} 正在主持此文件。点击打开协作面板加入协作或另存本地副本")
            };
            let (fill, border, fg) = if *dirty {
                (pal.err_bg, pal.err_border(), pal.err_fg)
            } else {
                (pal.warn_bg, pal.warn_border(), pal.warn_fg)
            };
            Some(CollabStatusPillSpec {
                text,
                tooltip,
                fill,
                border,
                fg,
                clickable: true,
            })
        }
        CollabSaveStatus::DetachedSharedSource { dirty } => Some(CollabStatusPillSpec {
            text: if *dirty {
                crate::i18n::pick("仅本地未保存 · 需重连协作", "Local unsaved · Reconnect required")
                    .to_string()
            } else {
                crate::i18n::pick("已脱离协作会话", "Detached from collaboration").to_string()
            },
            tooltip: crate::i18n::pick(
                "当前文档已脱离协作会话，原文件自动保存已暂停。点击打开协作面板重连或另存本地副本",
                "This workbook is detached from the collaboration session; direct AutoSave is paused. Click to open the Share panel to reconnect or save a copy.",
            )
            .to_string(),
            fill: pal.warn_bg,
            border: pal.warn_border(),
            fg: pal.warn_fg,
            clickable: true,
        }),
        CollabSaveStatus::Discovering => Some(CollabStatusPillSpec {
            text: crate::i18n::pick("正在检测共享协作…", "Checking shared session…").to_string(),
            tooltip: crate::i18n::pick(
                "正在检测局域网中是否已有同事主持此共享文件…",
                "Checking LAN for an existing collaboration host for this shared file…",
            )
            .to_string(),
            fill: pal.info_bg,
            border: pal.info_border(),
            fg: pal.info_fg,
            clickable: false,
        }),
        CollabSaveStatus::GuestDisconnected { dirty } => Some(CollabStatusPillSpec {
            text: if *dirty {
                crate::i18n::pick("协作已断开 · 含未保存改动", "Disconnected · Unsaved edits")
                    .to_string()
            } else {
                crate::i18n::pick("协作已断开", "Collaboration disconnected").to_string()
            },
            tooltip: crate::i18n::pick(
                "与协作主持人的连接已断开。点击打开协作面板重连、接任主持人或另存本地副本",
                "Disconnected from the collaboration host. Click to open the Share panel to reconnect, take over host, or save a local copy.",
            )
            .to_string(),
            fill: pal.err_bg,
            border: pal.err_border(),
            fg: pal.err_fg,
            clickable: true,
        }),
        CollabSaveStatus::GuestSyncing => Some(CollabStatusPillSpec {
            text: crate::i18n::pick("正在同步更改…", "Syncing changes…").to_string(),
            tooltip: guest_save_tooltip(status, has_local_copy),
            fill: pal.info_bg,
            border: pal.info_border(),
            fg: pal.info_fg,
            clickable: true,
        }),
        CollabSaveStatus::GuestSyncedUnsyncedLocal => Some(CollabStatusPillSpec {
            text: crate::i18n::pick("含仅本地未同步改动", "Local unsynced changes").to_string(),
            tooltip: guest_save_tooltip(status, has_local_copy),
            fill: pal.warn_bg,
            border: pal.warn_border(),
            fg: pal.warn_fg,
            clickable: true,
        }),
        CollabSaveStatus::GuestSyncedWaitingHostSave { requesting_save, .. } => {
            let text = if *requesting_save {
                crate::i18n::pick("正在保存共享原件…", "Saving shared original…").to_string()
            } else {
                crate::i18n::pick("已同步 · 共享原件待保存", "Synced · Original unsaved")
                    .to_string()
            };
            Some(CollabStatusPillSpec {
                text,
                tooltip: guest_save_tooltip(status, has_local_copy),
                fill: pal.info_bg,
                border: pal.info_border(),
                fg: pal.info_fg,
                clickable: true,
            })
        }
        CollabSaveStatus::GuestSyncedHostSaved { last_saved_hhmm } => {
            let text = match (has_local_copy, en, *last_saved_hhmm) {
                (true, _, _) => crate::i18n::pick("已同步 · 本地副本", "Synced · Local copy").to_string(),
                (_, false, Some((h, m))) => format!("已同步 · 共享原件已保存 {h:02}:{m:02}"),
                (_, true, Some((h, m))) => format!("Synced · Original saved {h:02}:{m:02}"),
                (_, _, None) => crate::i18n::pick("已同步 · 保存未确认", "Synced · Save unconfirmed").to_string(),
            };
            Some(CollabStatusPillSpec {
                text,
                tooltip: guest_save_tooltip(status, has_local_copy),
                fill: pal.accent_tint,
                border: pal.accent_border(),
                fg: pal.accent,
                clickable: true,
            })
        }
        CollabSaveStatus::Hosting { peers, dirty } => {
            let text = if *dirty {
                crate::i18n::pick("共享主持中 · 待保存", "Hosting · Unsaved").to_string()
            } else {
                crate::i18n::pick("共享主持中 · 已保存", "Hosting · Saved").to_string()
            };
            let tooltip = if en {
                if *peers > 1 {
                    format!(
                        "You are hosting this shared workbook ({peers} online) and saving changes to disk. Click to open the Share panel."
                    )
                } else {
                    "You are hosting this shared workbook (waiting for peers) and saving changes to disk. Click to open the Share panel."
                        .to_string()
                }
            } else if *peers > 1 {
                format!(
                    "你正在主持此文件的实时协作（当前 {peers} 人在线），由本机负责写回原文件。点击打开协作面板"
                )
            } else {
                "你正在共享此文件（等待其他同事加入），由本机负责写回原文件。点击打开协作面板"
                    .to_string()
            };
            let (fill, border, fg) = if *dirty {
                (pal.info_bg, pal.info_border(), pal.info_fg)
            } else {
                (pal.accent_tint, pal.accent_border(), pal.accent)
            };
            Some(CollabStatusPillSpec {
                text,
                tooltip,
                fill,
                border,
                fg,
                clickable: true,
            })
        }
    }
}

fn status_cycle_target(rd: &FramePipelineRef<'_>) -> Option<(usize, (u32, u32), usize)> {
    let generation = (rd.doc_gen, rd.workspace.wb_epoch);
    let cells = rd.caches.diagnostics.current_sheet_cycles(
        rd.doc_uid, generation, rd.wb, rd.sheet_idx, &rd.caches.cycles,
    );
    crate::diagnostic_cache::status_bar_cycle_target(
        rd.doc_uid, generation, rd.wb, rd.sheet_idx, cells, rd.doc.calc.manual_calc,
        rd.tasks.has_pending_calculation(false),
    )
}

/// 用户操作没有得到结果时，把状态消息同步弹到表格上方。状态栏和消息历史照常保留。
fn surface_action_notice(host: &mut impl FramePipelineHost, ctx: &egui::Context) {
    let now = ctx.input(|i| i.time);
    let acted = ctx.input(crate::action_feedback::has_user_action);
    let st = host.ctx_mut();
    if acted {
        st.app.feedback.note_input(now);
    }
    let Some(notice) = st.app.take_action_notice(st.status, now) else {
        return;
    };
    let redundant_with_banner = st.doc.load.notice.as_ref().is_some_and(|banner| {
        is_persistent_notice_banner_visible(banner, st.workspace.show_start, st.app)
            && crate::action_feedback::matches_notice_banner(
                &notice.text,
                &banner.title,
                &banner.detail,
            )
    });
    if redundant_with_banner {
        let translated = crate::i18n::tr_status(&notice.text);
        if ctx.data(|d| d.get_temp::<FloatingToastState>(floating_toast_state_id())).is_some_and(|toast| {
            toast.message == translated || toast.message == notice.text
        }) {
            dismiss_floating_toast(ctx);
        }
        return;
    }
    // Workbook titles, paths and worker errors in an output receipt are never
    // instructions for the foreground sheet, even if they contain action labels.
    let output = matches!(&st.app.status_explicit_text, Some((_, crate::app_state::StatusSource::Output)));
    let next_step = (!output && !st.workspace.show_start && !ui_kit::is_dialog_blocking(ctx))
        .then(|| st.wb.sheets.get(*st.sheet_idx))
        .flatten()
        .and_then(|sheet| {
            let action = crate::action_feedback::next_step(&notice.text, sheet)?;
            // Use the same selection-dependent range as clear_filter_criteria.
            // An in-place advanced filter has hidden rows but no Filter object.
            let filter = if action.command == "FilterClear" {
                match crate::structural_ops::selected_filter(st.wb, *st.sheet_idx, *st.sel) {
                    Some(f) if f.has_any_active() => Some(std::sync::Arc::new(f.clone())),
                    None if st.wb.has_in_place_advanced_filter(*st.sheet_idx) => None,
                    _ => return None,
                }
            } else {
                None
            };
            Some(ToastStep {
                action,
                doc_uid: st.doc_uid,
                sheet_id: sheet.identity,
                generation: *st.doc_gen,
                hidden_rows: sheet.hidden_rows.revision(),
                filter,
            })
        });
    let level = match notice.level {
        crate::app_state::StatusLevel::Info => ui_kit::ToastLevel::Info,
        crate::app_state::StatusLevel::Warn => ui_kit::ToastLevel::Warn,
        crate::app_state::StatusLevel::Error => ui_kit::ToastLevel::Error,
    };
    push_toast_with_next_step(
        ctx,
        crate::i18n::tr_status(&notice.text),
        level,
        notice.seconds(next_step.is_some()),
        next_step,
    );
}

fn dismiss_floating_toast(ctx: &egui::Context) {
    ui_kit::clear_toast_action_hit(ctx);
    ctx.data_mut(|d| d.remove_temp::<FloatingToastState>(floating_toast_state_id()));
}

/// 绘制当前通知，返回用户点击的下一步命令。
fn draw_active_floating_toast(ctx: &egui::Context, st: FramePipelineRef<'_>) -> Option<&'static str> {
    let state = ctx.data(|d| d.get_temp::<FloatingToastState>(floating_toast_state_id()))?;
    if state.next_step.as_ref().is_some_and(|step| !step.current(&st)) {
        dismiss_floating_toast(ctx);
        return None;
    }
    let now = ctx.input(|i| i.time);
    let elapsed = (now - state.started_at).max(0.0) as f32;
    let (active, clicked) = ui_kit::draw_floating_toast_with_action(
        ctx,
        egui::Id::new("cellan_floating_toast_overlay"),
        &state.message,
        state.level,
        elapsed,
        state.duration,
        state.next_step.as_ref().map(|step| {
            crate::i18n::pick(step.action.label.0, step.action.label.1)
        }),
    );
    if !active || clicked {
        dismiss_floating_toast(ctx);
    }
    let step = state.next_step.filter(|_| clicked && !ui_kit::is_dialog_blocking(ctx))?;
    // A large value checklist may be shared. Compare it only on click,
    // including changes of criteria that reproduce the same visible rows.
    if step.action.command == "FilterClear"
        && crate::structural_ops::selected_filter(st.wb, st.sheet_idx, st.sel) != step.filter.as_deref()
    {
        return None;
    }
    Some(step.action.command)
}

fn show_action_feedback(host: &mut impl FramePipelineHost, ctx: &egui::Context) {
    surface_action_notice(host, ctx);
    if let Some(command) = draw_active_floating_toast(ctx, host.ctx()) {
        host.ribbon_action(command, ctx);
        ctx.request_repaint();
    }
}

fn appearance_popover_anchor_id() -> egui::Id {
    egui::Id::new("cellan_status_appearance_popover_anchor")
}

fn appearance_popover_pass_id() -> egui::Id {
    egui::Id::new("cellan_status_appearance_popover_pass")
}

pub(crate) fn status_appearance_popover_open(ctx: &egui::Context) -> bool {
    ctx.data(|d| {
        d.get_temp::<Option<Rect>>(appearance_popover_anchor_id())
            .flatten()
            .is_some()
    })
}

pub(crate) fn close_status_appearance_popover(ctx: &egui::Context) {
    ctx.data_mut(|d| d.remove_temp::<Option<Rect>>(appearance_popover_anchor_id()));
    ui_kit::clear_popup_dismiss_pass(ctx, appearance_popover_pass_id());
}

fn toggle_status_appearance_popover(ctx: &egui::Context, anchor: Rect) {
    if status_appearance_popover_open(ctx) {
        close_status_appearance_popover(ctx);
    } else {
        ctx.data_mut(|d| d.insert_temp::<Option<Rect>>(appearance_popover_anchor_id(), Some(anchor)));
        ui_kit::clear_popup_dismiss_pass(ctx, appearance_popover_pass_id());
        ctx.request_repaint();
    }
}

fn draw_status_appearance_popover(
    ctx: &egui::Context,
    pal: theme::ThemePalette,
    live_anchor: Option<Rect>,
    prefs: &mut crate::ui_prefs::UiPrefs,
) -> bool {
    let Some(saved_anchor) = ctx.data(|d| {
        d.get_temp::<Option<Rect>>(appearance_popover_anchor_id())
            .flatten()
    }) else {
        return false;
    };
    let anchor = live_anchor.unwrap_or(saved_anchor);
    if live_anchor.is_some() {
        ctx.data_mut(|d| d.insert_temp::<Option<Rect>>(appearance_popover_anchor_id(), Some(anchor)));
    }

    let screen = ctx.screen_rect();
    let pop_w = 276.0_f32.min((screen.width() - 16.0).max(200.0));
    let max_h = (screen.height() - 56.0).clamp(160.0, 420.0);
    let pop_id = egui::Id::new("status_appearance_popover");
    let enter = ui_kit::anim_enter(ctx, pop_id);
    let right_x = anchor.right().clamp(screen.left() + pop_w + 8.0, (screen.right() - 8.0).max(screen.left() + pop_w + 8.0));
    let bottom_y = (anchor.top() - 6.0 + (1.0 - enter) * 4.0).max(screen.top() + 36.0);
    let is_hc = pal.theme == theme::AppTheme::HighContrast;
    let is_dark = pal.theme.is_dark();
    let mut prefs_changed = false;

    let area = egui::Area::new(pop_id)
        .order(egui::Order::Foreground)
        .pivot(Align2::RIGHT_BOTTOM)
        .fixed_pos(egui::pos2(right_x, bottom_y))
        .constrain_to(screen.shrink(6.0))
        .show(ctx, |ui| {
            ui_kit::popup_frame(ui.style())
                .shadow(ui_kit::popup_shadow(pal))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(pop_w - 24.0);
                    egui::ScrollArea::vertical()
                        .id_salt("status_appearance_popover_scroll")
                        .max_height(max_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                            // Header
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(crate::i18n::pick(
                                        "外观与显示",
                                        "Appearance & Display",
                                    ))
                                    .font(ui_kit::medium_in(ctx, 13.0))
                                    .color(pal.text),
                                );
                            });
                            ui.add_space(2.0);

                            // 1. Theme chips (System / Light / EyeCare / Dark / HighContrast)
                            ui.label(
                                egui::RichText::new(crate::i18n::pick("应用主题", "Theme"))
                                    .size(11.0)
                                    .color(pal.text_weak),
                            );
                            let cur_theme = theme::AppTheme::from_u8(prefs.theme);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
                                for th in theme::AppTheme::CHOICES {
                                    let selected = cur_theme == th;
                                    let short = th.short_label();
                                    let tw = ui
                                        .painter()
                                        .layout_no_wrap(
                                            short.to_owned(),
                                            FontId::proportional(11.0),
                                            pal.text,
                                        )
                                        .size()
                                        .x;
                                    let (r, resp) = ui.allocate_exact_size(
                                        Vec2::new((tw + 16.0).max(46.0), 24.0),
                                        Sense::click(),
                                    );
                                    if resp.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    let hov = ui_kit::anim_hover(
                                        ctx,
                                        resp.id.with("hov"),
                                        !selected && resp.hovered(),
                                    );
                                    let (fill, border, ink) = if selected {
                                        if is_hc {
                                            (pal.accent, pal.accent, pal.on_accent())
                                        } else {
                                            (pal.accent_tint, pal.accent, pal.accent)
                                        }
                                    } else {
                                        (
                                            ui_kit::lerp_color(pal.surface_subtle(), pal.hover, hov),
                                            ui_kit::lerp_color(pal.card_border, pal.accent, hov * 0.6),
                                            pal.text,
                                        )
                                    };
                                    ui.painter().rect(
                                        r,
                                        6.0,
                                        fill,
                                        Stroke::new(if selected { 1.25_f32 } else { 1.0_f32 }, border),
                                        egui::StrokeKind::Inside,
                                    );
                                    ui.painter().text(
                                        r.center(),
                                        Align2::CENTER_CENTER,
                                        short,
                                        if selected {
                                            ui_kit::medium_in(ctx, 11.0)
                                        } else {
                                            FontId::proportional(11.0)
                                        },
                                        ink,
                                    );
                                    ui_kit::focus_ring(ui, &resp, r, 6.0);
                                    ui_kit::a11y_name(&resp, th.label(), true, Some(selected));
                                    if resp.on_hover_text(th.label()).clicked() && !selected {
                                        prefs.theme = th as u8;
                                        prefs_changed = true;
                                    }
                                }
                            });

                            ui.add_space(2.0);
                            // 2. Brand Accent swatches (4 presets)
                            ui.label(
                                egui::RichText::new(crate::i18n::pick("品牌强调色", "Brand Accent"))
                                    .size(11.0)
                                    .color(pal.text_weak),
                            );
                            let cur_accent = theme::AppAccent::from_u8(prefs.accent);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 10.0;
                                for acc in theme::AppAccent::ALL {
                                    let selected = cur_accent == acc;
                                    let (r, resp) =
                                        ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
                                    if resp.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    let swatch = acc.swatch_color(is_dark);
                                    let center = r.center();
                                    if selected {
                                        ui.painter().circle_stroke(
                                            center,
                                            11.5,
                                            Stroke::new(1.75_f32, if is_hc { pal.accent } else { swatch }),
                                        );
                                    } else if resp.hovered() {
                                        ui.painter().circle_stroke(
                                            center,
                                            11.5,
                                            Stroke::new(1.25_f32, pal.card_border),
                                        );
                                    }
                                    ui.painter().circle_filled(center, 8.5, swatch);
                                    if selected {
                                        let check_ink = if egui::Rgba::from(swatch).intensity() > 0.35
                                        {
                                            Color32::from_rgb(16, 22, 32)
                                        } else {
                                            Color32::WHITE
                                        };
                                        ui.painter().add(egui::Shape::line(
                                            vec![
                                                center + Vec2::new(-3.6, 0.2),
                                                center + Vec2::new(-1.0, 2.8),
                                                center + Vec2::new(3.8, -2.8),
                                            ],
                                            Stroke::new(1.6_f32, check_ink),
                                        ));
                                    }
                                    ui_kit::focus_ring(ui, &resp, r, 13.0);
                                    ui_kit::a11y_name(&resp, acc.label(), true, Some(selected));
                                    if resp.on_hover_text(acc.label()).clicked() && !selected {
                                        prefs.accent = acc as u8;
                                        prefs_changed = true;
                                    }
                                }
                            });

                            ui.add_space(2.0);
                            // 3. Grid row-height density (Compact / Standard / Comfortable)
                            ui.label(
                                egui::RichText::new(crate::i18n::pick(
                                    "画布行高密度",
                                    "Grid Density",
                                ))
                                .size(11.0)
                                .color(pal.text_weak),
                            );
                            let densities = [
                                (0u8, crate::i18n::pick("紧凑", "Compact")),
                                (1u8, crate::i18n::pick("标准", "Standard")),
                                (2u8, crate::i18n::pick("舒适", "Comfortable")),
                            ];
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                let seg_w = ((ui.available_width() - 10.0) / 3.0).max(56.0);
                                for (val, lbl) in densities {
                                    let selected = prefs.grid_density == val;
                                    let (r, resp) = ui.allocate_exact_size(
                                        Vec2::new(seg_w, 24.0),
                                        Sense::click(),
                                    );
                                    if resp.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    let hov = ui_kit::anim_hover(
                                        ctx,
                                        resp.id.with("hov"),
                                        !selected && resp.hovered(),
                                    );
                                    let (fill, border, ink) = if selected {
                                        if is_hc {
                                            (pal.accent, pal.accent, pal.on_accent())
                                        } else {
                                            (pal.accent_tint, pal.accent, pal.accent)
                                        }
                                    } else {
                                        (
                                            ui_kit::lerp_color(pal.surface_subtle(), pal.hover, hov),
                                            ui_kit::lerp_color(pal.card_border, pal.accent, hov * 0.6),
                                            pal.text,
                                        )
                                    };
                                    ui.painter().rect(
                                        r,
                                        6.0,
                                        fill,
                                        Stroke::new(if selected { 1.25_f32 } else { 1.0_f32 }, border),
                                        egui::StrokeKind::Inside,
                                    );
                                    ui.painter().text(
                                        r.center(),
                                        Align2::CENTER_CENTER,
                                        lbl,
                                        if selected {
                                            ui_kit::medium_in(ctx, 11.0)
                                        } else {
                                            FontId::proportional(11.0)
                                        },
                                        ink,
                                    );
                                    let a11y_lbl = if crate::i18n::is_en() {
                                        format!("Appearance density {lbl}")
                                    } else {
                                        format!("外观密度 {lbl}")
                                    };
                                    ui_kit::focus_ring(ui, &resp, r, 6.0);
                                    ui_kit::a11y_name(&resp, &a11y_lbl, true, Some(selected));
                                    if resp.clicked() && !selected {
                                        prefs.grid_density = val;
                                        prefs_changed = true;
                                    }
                                }
                            });

                            ui.add_space(2.0);
                            ui.separator();

                            // 4. Quick display toggles
                            if ui
                                .checkbox(
                                    &mut prefs.paper_canvas_in_dark,
                                    crate::i18n::pick(
                                        "深色模式下保留亮色表格纸张",
                                        "Light paper canvas in Dark mode",
                                    ),
                                )
                                .changed()
                            {
                                prefs_changed = true;
                            }
                            if ui
                                .checkbox(
                                    &mut prefs.compact_ribbon,
                                    crate::i18n::pick("单行精简功能区", "Compact single-line ribbon"),
                                )
                                .changed()
                            {
                                prefs_changed = true;
                            }
                            if ui
                                .checkbox(
                                    &mut prefs.tabular_nums,
                                    crate::i18n::pick("等宽数字", "Tabular numerals"),
                                )
                                .changed()
                            {
                                prefs_changed = true;
                            }
                            if win_chrome::supports_win11_mica()
                                && ui
                                    .checkbox(
                                        &mut prefs.mica_backdrop,
                                        crate::i18n::pick(
                                            "Win11 云母透明材质",
                                            "Win11 Mica backdrop",
                                        ),
                                    )
                                    .changed()
                            {
                                prefs_changed = true;
                            }
                        });
                });
        });

    if prefs_changed {
        prefs.save();
        ctx.request_repaint();
    }

    if ui_kit::should_dismiss_popup(ctx, appearance_popover_pass_id(), &[anchor, area.response.rect]) {
        close_status_appearance_popover(ctx);
        return false;
    }
    true
}

/// 状态栏与缩放弹窗共用的标准预设缩放百分比（10%–400%）。
pub(crate) const STATUS_ZOOM_PRESETS: [u16; 9] = [25, 50, 75, 100, 125, 150, 200, 300, 400];
pub(crate) const ZOOM_MIN_PCT: u16 = 10;
pub(crate) const ZOOM_MAX_PCT: u16 = 400;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ZoomPercentParseError {
    Empty,
    Invalid,
    OutOfRange,
}

/// 解析用户输入的缩放百分比（支持前后空白、尾随 `%`/`％`、全角数字/符号，范围 `10..=400`）。
pub(crate) fn parse_zoom_percent(raw: &str) -> Result<u16, ZoomPercentParseError> {
    let mut normalized = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let mapped = match ch {
            '０'..='９' => char::from_u32('0' as u32 + (ch as u32 - '０' as u32)).unwrap_or(ch),
            '．' | '。' => '.',
            '＋' => '+',
            '－' => '-',
            '％' => '%',
            _ => ch,
        };
        normalized.push(mapped);
    }
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err(ZoomPercentParseError::Empty);
    }
    let body = trimmed.strip_suffix('%').unwrap_or(trimmed).trim();
    if body.is_empty() {
        return Err(ZoomPercentParseError::Invalid);
    }
    let Ok(val) = body.parse::<f64>() else {
        return Err(ZoomPercentParseError::Invalid);
    };
    if !val.is_finite() {
        return Err(ZoomPercentParseError::Invalid);
    }
    if val < f64::from(ZOOM_MIN_PCT) || val > f64::from(ZOOM_MAX_PCT) {
        return Err(ZoomPercentParseError::OutOfRange);
    }
    Ok((val.round() as u16).clamp(ZOOM_MIN_PCT, ZOOM_MAX_PCT))
}

#[derive(Clone, Debug)]
struct StatusZoomPopoverState {
    anchor: Rect,
    doc_uid: u64,
    wb_epoch: u64,
    sheet_identity: u64,
    custom_buf: String,
    focus_input: bool,
    show_empty_error: bool,
}

fn zoom_popover_state_id() -> egui::Id {
    egui::Id::new("cellan_status_zoom_popover_state")
}

fn zoom_popover_pass_id() -> egui::Id {
    egui::Id::new("cellan_status_zoom_popover_pass")
}

pub(crate) fn zoom_popover_input_id() -> egui::Id {
    egui::Id::new("status_zoom_custom_input")
}

pub(crate) fn status_zoom_popover_open(ctx: &egui::Context) -> bool {
    ctx.data(|d| {
        d.get_temp::<Option<StatusZoomPopoverState>>(zoom_popover_state_id())
            .flatten()
            .is_some()
    })
}

pub(crate) fn close_status_zoom_popover(ctx: &egui::Context) {
    let input_id = zoom_popover_input_id();
    ctx.data_mut(|d| {
        d.remove_temp::<Option<StatusZoomPopoverState>>(zoom_popover_state_id());
    });
    ui_kit::clear_popup_dismiss_pass(ctx, zoom_popover_pass_id());
    if ctx.memory(|m| m.has_focus(input_id)) {
        ctx.memory_mut(|m| m.surrender_focus(input_id));
    }
    ui_kit::clear_text_edit_widget_state(ctx, input_id);
}

#[cfg(test)]
pub(crate) fn open_status_zoom_popover_for_test(
    ctx: &egui::Context,
    doc_uid: u64,
    wb_epoch: u64,
    sheet_identity: u64,
    cur_zoom: f32,
) {
    close_status_zoom_popover(ctx);
    toggle_status_zoom_popover(
        ctx,
        Rect::from_min_size(egui::pos2(1200.0, 780.0), Vec2::new(60.0, 22.0)),
        doc_uid,
        wb_epoch,
        sheet_identity,
        cur_zoom,
        false,
    );
}

fn toggle_status_zoom_popover(
    ctx: &egui::Context,
    anchor: Rect,
    doc_uid: u64,
    wb_epoch: u64,
    sheet_identity: u64,
    cur_zoom: f32,
    focus_input: bool,
) {
    if status_zoom_popover_open(ctx) {
        close_status_zoom_popover(ctx);
    } else {
        let pct = (cur_zoom * 100.0)
            .round()
            .clamp(f32::from(ZOOM_MIN_PCT), f32::from(ZOOM_MAX_PCT)) as u16;
        let input_id = zoom_popover_input_id();
        ui_kit::clear_text_edit_widget_state(ctx, input_id);
        ctx.data_mut(|d| {
            d.insert_temp::<Option<StatusZoomPopoverState>>(
                zoom_popover_state_id(),
                Some(StatusZoomPopoverState {
                    anchor,
                    doc_uid,
                    wb_epoch,
                    sheet_identity,
                    custom_buf: pct.to_string(),
                    focus_input,
                    show_empty_error: false,
                }),
            );
        });
        ui_kit::clear_popup_dismiss_pass(ctx, zoom_popover_pass_id());
        ctx.request_repaint();
    }
}

fn draw_status_zoom_popover(
    host: &mut impl FramePipelineHost,
    ctx: &egui::Context,
    pal: theme::ThemePalette,
    live_anchor: Option<Rect>,
) -> bool {
    let Some(mut state) = ctx.data(|d| {
        d.get_temp::<Option<StatusZoomPopoverState>>(zoom_popover_state_id())
            .flatten()
    }) else {
        return false;
    };

    let (cur_doc_uid, cur_wb_epoch, cur_sheet_identity, cur_zoom, context_invalid) = {
        let st = host.ctx_mut();
        (
            st.doc_uid,
            st.workspace.wb_epoch,
            st.wb.sheets.get(*st.sheet_idx).map(|s| s.identity),
            st.doc.view.zoom,
            st.app.backstage || st.dialogs.cell_sheet.zoom_dlg.is_some(),
        )
    };
    if context_invalid
        || cur_doc_uid != state.doc_uid
        || cur_wb_epoch != state.wb_epoch
        || cur_sheet_identity != Some(state.sheet_identity)
    {
        close_status_zoom_popover(ctx);
        return false;
    }

    if let Some(live) = live_anchor {
        state.anchor = live;
    }

    let cur_pass = ctx.cumulative_pass_nr();
    let opened_pass = ctx.data_mut(|d| {
        let v = d.get_temp::<u64>(zoom_popover_pass_id());
        if v.is_none() {
            d.insert_temp::<u64>(zoom_popover_pass_id(), cur_pass);
        }
        v
    });
    let can_dismiss_this_pass = opened_pass.is_some() && opened_pass != Some(cur_pass);

    let input_id = zoom_popover_input_id();
    let ctx_menu_was_open = ui_kit::any_text_edit_context_menu_open(ctx);
    let ime_busy_before =
        ui_kit::text_edit_ime_busy(ctx, input_id) || ui_kit::ime_event_in_frame(ctx);
    if can_dismiss_this_pass
        && !ctx_menu_was_open
        && !ime_busy_before
        && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape))
    {
        close_status_zoom_popover(ctx);
        ctx.request_repaint();
        return true;
    }

    let screen = ctx.screen_rect();
    let pop_w = 244.0_f32.min((screen.width() - 16.0).max(204.0));
    let pop_id = egui::Id::new("status_zoom_popover");
    let enter = ui_kit::anim_enter(ctx, pop_id);
    let right_x = state.anchor.right().clamp(
        screen.left() + pop_w + 8.0,
        (screen.right() - 8.0).max(screen.left() + pop_w + 8.0),
    );
    let bottom_y = (state.anchor.top() - 6.0 + (1.0 - enter) * 4.0).max(screen.top() + 36.0);
    let is_hc = pal.theme == theme::AppTheme::HighContrast;
    let cur_pct = (cur_zoom * 100.0)
        .round()
        .clamp(f32::from(ZOOM_MIN_PCT), f32::from(ZOOM_MAX_PCT)) as u16;
    let tr = crate::i18n::pick;
    let mut chosen_zoom: Option<f32> = None;
    let mut fit_selection = false;

    let area = egui::Area::new(pop_id)
        .order(egui::Order::Foreground)
        .pivot(Align2::RIGHT_BOTTOM)
        .fixed_pos(egui::pos2(right_x, bottom_y))
        .constrain_to(screen.shrink(6.0))
        .show(ctx, |ui| {
            ui_kit::popup_frame(ui.style())
                .shadow(ui_kit::popup_shadow(pal))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(pop_w - 24.0);
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

                    // 1. 顶部标题与 100% 快捷重置
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(tr("缩放比例", "Zoom"))
                                .font(ui_kit::medium_in(ctx, 13.0))
                                .color(pal.text),
                        );
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if cur_pct != 100 {
                                    let reset_resp = ui_kit::link_button(
                                        ui,
                                        tr("重置 100%", "Reset 100%"),
                                    );
                                    ui_kit::a11y_name(
                                        &reset_resp,
                                        tr("重置缩放为 100%", "Reset zoom to 100%"),
                                        true,
                                        None,
                                    );
                                    if reset_resp.clicked() {
                                        chosen_zoom = Some(1.0);
                                    }
                                } else {
                                    ui.label(
                                        egui::RichText::new("100%")
                                            .font(FontId::monospace(11.0))
                                            .color(pal.text_weak),
                                    );
                                }
                            },
                        );
                    });

                    ui.add_space(2.0);

                    // 2. 快捷比例 3×3 网格（点击即生效并关闭）
                    ui.label(
                        egui::RichText::new(tr("快捷比例", "Presets"))
                            .size(11.0)
                            .color(pal.text_weak),
                    );
                    for row in STATUS_ZOOM_PRESETS.chunks(3) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            let cell_w = ((ui.available_width() - 10.0) / 3.0).max(58.0);
                            for &pct in row {
                                let selected = cur_pct == pct;
                                let lbl = format!("{pct}%");
                                let (r, resp) = ui.allocate_exact_size(
                                    Vec2::new(cell_w, 26.0),
                                    Sense::click(),
                                );
                                if resp.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                let hov = ui_kit::anim_hover(
                                    ctx,
                                    resp.id.with("hov"),
                                    !selected && resp.hovered(),
                                );
                                let (fill, border, ink) = if selected {
                                    if is_hc {
                                        (pal.accent, pal.accent, pal.on_accent())
                                    } else {
                                        (pal.accent_tint, pal.accent, pal.accent)
                                    }
                                } else {
                                    (
                                        ui_kit::lerp_color(
                                            pal.surface_subtle(),
                                            pal.hover,
                                            hov,
                                        ),
                                        ui_kit::lerp_color(
                                            pal.card_border,
                                            pal.accent,
                                            hov * 0.6,
                                        ),
                                        pal.text,
                                    )
                                };
                                ui.painter().rect(
                                    r,
                                    6.0,
                                    fill,
                                    Stroke::new(
                                        if selected { 1.25_f32 } else { 1.0_f32 },
                                        border,
                                    ),
                                    egui::StrokeKind::Inside,
                                );
                                ui.painter().text(
                                    r.center(),
                                    Align2::CENTER_CENTER,
                                    &lbl,
                                    FontId::monospace(11.0),
                                    ink,
                                );
                                ui_kit::focus_ring(ui, &resp, r, 6.0);
                                let a11y_lbl = if crate::i18n::is_en() {
                                    format!("Zoom {pct}%")
                                } else {
                                    format!("缩放 {pct}%")
                                };
                                ui_kit::a11y_name(&resp, &a11y_lbl, true, Some(selected));
                                if resp.clicked() {
                                    chosen_zoom = Some(f32::from(pct) / 100.0);
                                }
                            }
                        });
                    }

                    // 3. 缩放到选定区域
                    {
                        let (r, resp) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), 26.0),
                            Sense::click(),
                        );
                        if resp.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        let hov = ui_kit::anim_hover(ctx, resp.id.with("hov"), resp.hovered());
                        let fill = ui_kit::lerp_color(pal.surface_subtle(), pal.hover, hov);
                        let border =
                            ui_kit::lerp_color(pal.card_border, pal.accent, hov * 0.5);
                        ui.painter().rect(
                            r,
                            6.0,
                            fill,
                            Stroke::new(1.0_f32, border),
                            egui::StrokeKind::Inside,
                        );
                        let ic_rect = Rect::from_center_size(
                            egui::pos2(r.left() + 14.0, r.center().y),
                            Vec2::splat(13.0),
                        );
                        ui_icons::draw_mono(ui.painter(), ic_rect, Icon::ZoomSelection, pal.text);
                        ui.painter().text(
                            egui::pos2(r.left() + 26.0, r.center().y),
                            Align2::LEFT_CENTER,
                            tr("缩放到选定区域", "Zoom to Selection"),
                            FontId::proportional(11.0),
                            pal.text,
                        );
                        ui_kit::focus_ring(ui, &resp, r, 6.0);
                        ui_kit::a11y_name(
                            &resp,
                            tr("缩放到选定区域", "Zoom to Selection"),
                            true,
                            None,
                        );
                        if resp.clicked() {
                            fit_selection = true;
                        }
                    }

                    ui.add_space(2.0);
                    ui.separator();

                    // 4. 自定义缩放输入（10%–400%，支持回车与应用按钮）
                    ui.label(
                        egui::RichText::new(tr("自定义 (10%–400%)", "Custom (10%–400%)"))
                            .size(11.0)
                            .color(pal.text_weak),
                    );
                    let mut parsed = parse_zoom_percent(&state.custom_buf);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let apply_w = if crate::i18n::is_en() { 54.0 } else { 48.0 };
                        let input_w = (ui.available_width() - apply_w - 22.0).max(76.0);
                        let input_resp = ui_kit::singleline_edit_with_id(
                            ui,
                            input_id,
                            &mut state.custom_buf,
                            |te| {
                                te.desired_width(input_w)
                                    .hint_text("10–400")
                                    .font(FontId::monospace(12.0))
                            },
                        );
                        let _ = ctx.accesskit_node_builder(input_resp.id, |node| {
                            node.set_label(
                                tr("自定义缩放百分比", "Custom zoom percentage").to_string(),
                            );
                        });
                        if state.focus_input {
                            input_resp.request_focus();
                            if let Some(mut te_state) =
                                egui::TextEdit::load_state(ctx, input_resp.id)
                            {
                                te_state.cursor.set_char_range(Some(
                                    egui::text::CCursorRange::two(
                                        egui::text::CCursor::new(0),
                                        egui::text::CCursor::new(
                                            state.custom_buf.chars().count(),
                                        ),
                                    ),
                                ));
                                egui::TextEdit::store_state(ctx, input_resp.id, te_state);
                            }
                            state.focus_input = false;
                        }
                        if input_resp.has_focus() || ctx.memory(|m| m.has_focus(input_id)) {
                            ctx.memory_mut(|m| {
                                m.set_focus_lock_filter(
                                    input_id,
                                    egui::EventFilter {
                                        horizontal_arrows: true,
                                        escape: true,
                                        ..Default::default()
                                    },
                                );
                            });
                        }
                        if input_resp.changed() {
                            state.show_empty_error = false;
                        }
                        parsed = parse_zoom_percent(&state.custom_buf);
                        ui.label(
                            egui::RichText::new("%")
                                .font(FontId::monospace(12.0))
                                .color(pal.text_weak),
                        );
                        let apply_resp = ui
                            .add_enabled_ui(parsed.is_ok(), |ui| {
                                ui_kit::compact_primary_button(ui, tr("应用", "Apply"))
                            })
                            .inner;
                        let enter_submitted = ui_kit::text_edit_enter_submitted(ui, &input_resp);
                        if apply_resp.clicked() || enter_submitted {
                            match parsed {
                                Ok(pct) => {
                                    chosen_zoom = Some(f32::from(pct) / 100.0);
                                }
                                Err(_) => {
                                    state.show_empty_error = true;
                                    if enter_submitted {
                                        input_resp.request_focus();
                                    }
                                }
                            }
                        }
                    });

                    // 固定单行提示/校验槽位：避免输入中途触发高度抖动或底边裁切
                    let (hint_msg, hint_col) = match parsed {
                        Ok(_) => (
                            tr("输入后按 Enter 应用", "Press Enter to apply"),
                            pal.text_muted,
                        ),
                        Err(ZoomPercentParseError::Empty) if !state.show_empty_error => (
                            tr("输入后按 Enter 应用", "Press Enter to apply"),
                            pal.text_muted,
                        ),
                        Err(ZoomPercentParseError::OutOfRange) => (
                            tr("范围需在 10%–400% 之间", "Must be between 10% and 400%"),
                            pal.err_fg,
                        ),
                        Err(ZoomPercentParseError::Invalid | ZoomPercentParseError::Empty) => (
                            tr("请输入 10–400 之间的数字", "Enter a number between 10 and 400"),
                            pal.err_fg,
                        ),
                    };
                    ui.label(egui::RichText::new(hint_msg).size(11.0).color(hint_col));
                });
        });

    if let Some(z) = chosen_zoom {
        host.set_zoom(z);
        close_status_zoom_popover(ctx);
        ctx.request_repaint();
        return true;
    }
    if fit_selection {
        host.zoom_to_selection(ctx);
        close_status_zoom_popover(ctx);
        ctx.request_repaint();
        return true;
    }

    let ctx_menu_now = ctx_menu_was_open || ui_kit::any_text_edit_context_menu_open(ctx);
    if can_dismiss_this_pass && !ctx_menu_now {
        let pressed_any = ctx.input(|i| {
            i.pointer.primary_pressed()
                || i.pointer.secondary_pressed()
                || i.pointer.button_pressed(egui::PointerButton::Middle)
        });
        if pressed_any
            && let Some(p) = ctx.input(|i| i.pointer.interact_pos())
            && !state.anchor.contains(p)
            && !area.response.rect.contains(p)
        {
            close_status_zoom_popover(ctx);
            ctx.request_repaint();
            return false;
        }
    }

    ctx.data_mut(|d| {
        d.insert_temp::<Option<StatusZoomPopoverState>>(zoom_popover_state_id(), Some(state));
    });
    true
}

/// 计算当前帧生效的 `pixels_per_point`：`SC_PPP` 环境变量覆写始终优先，
/// 否则在操作系统原生 DPI（`native_ppp`）之上叠加用户「界面缩放」百分比（安全夹紧 `90..=150`）。
pub(crate) fn compute_effective_ppp(
    native_ppp: f32,
    ui_scale_pct: u16,
    sc_ppp_override: Option<f32>,
) -> f32 {
    if let Some(ppp) = sc_ppp_override.filter(|p| p.is_finite() && *p > 0.0) {
        return ppp;
    }
    let base = if native_ppp.is_finite() && native_ppp > 0.0 {
        native_ppp
    } else {
        1.0
    };
    let pct = crate::ui_prefs::clamp_ui_scale_pct(ui_scale_pct);
    base * (pct as f32 / 100.0)
}

/// 解析 `SC_SEL_STEP="毫秒:r,c;r,c;…"`；步长最小钳制为 1ms，空序列返回 `None`。
pub(crate) fn parse_sel_step_spec(spec: &str) -> Option<(u64, Vec<(u32, u32)>)> {
    let (ms_str, rest) = spec.split_once(':')?;
    let ms = ms_str.trim().parse::<u64>().ok()?;
    let path: Vec<(u32, u32)> = rest
        .split(';')
        .filter_map(|p| p.split_once(','))
        .filter_map(|(a, b)| Some((a.trim().parse().ok()?, b.trim().parse().ok()?)))
        .collect();
    if path.is_empty() {
        return None;
    }
    Some((ms.max(1), path))
}

/// 推进 `SC_SEL_STEP` 定时选区状态机：
/// - 首次初始化立即落到 `path[0]`（不再跳过非 A1 起点）；
/// - 步间返回精确的剩余等待时长供 `ctx.request_repaint_after(...)` 调度；
/// - 最后一步落定后转入持久终态 `A11yStep::Done`，后续帧不再重复初始化。
pub(crate) fn advance_a11y_step(
    slot: &mut Option<A11yStep>,
    sel: &mut (u32, u32),
    sel_end: &mut (u32, u32),
    nav_rect: &mut Option<(u32, u32, u32, u32)>,
    spec: Option<&str>,
    now: Instant,
) -> Option<Duration> {
    if slot.is_none() {
        let (ms, path) = spec.and_then(parse_sel_step_spec)?;
        let (r, c) = path[0];
        *sel = (r, c);
        *sel_end = (r, c);
        *nav_rect = None;
        if path.len() <= 1 {
            *slot = Some(A11yStep::Done);
            return None;
        }
        *slot = Some(A11yStep::Running {
            t0: now,
            idx: 0,
            path,
            ms,
        });
        return Some(Duration::from_millis(ms));
    }

    let transition_done = match slot.as_mut() {
        Some(A11yStep::Done) | None => return None,
        Some(A11yStep::Running { t0, idx, path, ms }) => {
            if path.is_empty() {
                true
            } else {
                let step_ms = (*ms).max(1);
                let elapsed_ms = now.saturating_duration_since(*t0).as_millis() as u64;
                let want = (elapsed_ms / step_ms) as usize;
                let last = path.len() - 1;
                if want > *idx {
                    let target_idx = want.min(last);
                    let (r, c) = path[target_idx];
                    *sel = (r, c);
                    *sel_end = (r, c);
                    *nav_rect = None;
                    *idx = target_idx;
                }
                if *idx >= last {
                    true
                } else {
                    let next_ms = ((*idx + 1) as u64).saturating_mul(step_ms);
                    let rem_ms = next_ms.saturating_sub(elapsed_ms).max(1);
                    return Some(Duration::from_millis(rem_ms));
                }
            }
        }
    };
    if transition_done {
        *slot = Some(A11yStep::Done);
    }
    None
}

#[derive(Clone, Default)]
struct ProbePointerInjectState {
    ptr_spec: Option<String>,
    ptr_down_sent: bool,
    drag_spec: Option<String>,
    drag_step: u32,
    drag_last_step: Option<u32>,
    dbl_spec: Option<String>,
    dbl_step: u32,
}

fn probe_pointer_inject_id() -> egui::Id {
    egui::Id::new("cellan_probe_pointer_inject")
}

fn parse_sc_ptr(spec: &str) -> Option<(egui::Pos2, bool)> {
    let parts: Vec<&str> = spec.split(',').collect();
    if parts.len() < 2 {
        return None;
    }
    let x = parts[0].trim().parse::<f32>().ok()?;
    let y = parts[1].trim().parse::<f32>().ok()?;
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    let down = parts.get(2).map(|d| d.trim() == "1").unwrap_or(false);
    Some((egui::pos2(x, y), down))
}

fn parse_sc_drag_sel(spec: &str) -> Option<(egui::Pos2, egui::Pos2)> {
    let v: Vec<f32> = spec
        .split(',')
        .filter_map(|x| x.trim().parse::<f32>().ok())
        .filter(|x| x.is_finite())
        .collect();
    if v.len() != 4 {
        return None;
    }
    Some((egui::pos2(v[0], v[1]), egui::pos2(v[2], v[3])))
}

fn parse_sc_dblclick(spec: &str) -> Option<egui::Pos2> {
    let (a, b) = spec.split_once(',')?;
    let x = a.trim().parse::<f32>().ok()?;
    let y = b.trim().parse::<f32>().ok()?;
    (x.is_finite() && y.is_finite()).then_some(egui::pos2(x, y))
}

/// 在 egui 处理 `RawInput` 之前（`eframe::App::raw_input_hook`）注入合成指针探针事件，
/// 确保 `SC_PTR`、`SC_DRAG_SEL`、`SC_DBLCLICK` 完整驱动 `PointerState`、命中测试与网格交互。
pub(crate) fn inject_probe_raw_input(
    host: &impl FramePipelineHost,
    ctx: &egui::Context,
    raw_input: &mut egui::RawInput,
) {
    if !debug_flags::has_any_sc() || raw_input.viewport_id != egui::ViewportId::ROOT {
        return;
    }

    // QA-05.3：SC_PTR="x,y[,down]" 注入合成指针事件（测 hover / pressed 状态配色）
    if let Some(spec) = debug_flags::var("SC_PTR") {
        if let Some((pos, down)) = parse_sc_ptr(&spec) {
            let ready_for_press = ctx.cumulative_pass_nr() >= 1;
            let (emit_press, emit_release) = ctx.data_mut(|d| {
                let id = probe_pointer_inject_id();
                let mut st = d
                    .get_temp::<ProbePointerInjectState>(id)
                    .unwrap_or_default();
                if st.ptr_spec.as_deref() != Some(spec.as_str()) {
                    let was_down = st.ptr_down_sent;
                    st.ptr_spec = Some(spec.clone());
                    if !down {
                        st.ptr_down_sent = false;
                        d.insert_temp(id, st);
                        return (false, was_down);
                    }
                    st.ptr_down_sent = false;
                }
                let press_now = down && ready_for_press && !st.ptr_down_sent;
                if press_now {
                    st.ptr_down_sent = true;
                }
                d.insert_temp(id, st);
                (press_now, false)
            });
            raw_input.events.push(egui::Event::PointerMoved(pos));
            if emit_press {
                raw_input.events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                });
            } else if emit_release {
                raw_input.events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }
    }

    // 无界面验收：SC_DRAG_SEL="x1,y1,x2,y2" 在 RawInput 阶段注入真实的按下→拖动→松开
    if let Some(spec) = debug_flags::var("SC_DRAG_SEL") {
        if let Some((p1, p2)) = parse_sc_drag_sel(&spec) {
            let r = host.ctx();
            let ready = r.tasks.open_rx.is_none() && !r.workspace.show_start;
            if ready {
                let n = ctx.data_mut(|d| {
                    let id = probe_pointer_inject_id();
                    let mut st = d
                        .get_temp::<ProbePointerInjectState>(id)
                        .unwrap_or_default();
                    if st.drag_spec.as_deref() != Some(spec.as_str()) {
                        st.drag_spec = Some(spec.clone());
                        st.drag_step = 0;
                    }
                    let cur = st.drag_step;
                    st.drag_step = st.drag_step.saturating_add(1);
                    st.drag_last_step = Some(cur);
                    d.insert_temp(id, st);
                    cur
                });
                match n {
                    2 => {
                        raw_input.events.push(egui::Event::PointerMoved(p1));
                        raw_input.events.push(egui::Event::PointerButton {
                            pos: p1,
                            button: egui::PointerButton::Primary,
                            pressed: true,
                            modifiers: egui::Modifiers::NONE,
                        });
                    }
                    3 => {
                        raw_input.events.push(egui::Event::PointerMoved(p2));
                    }
                    6 => {
                        raw_input.events.push(egui::Event::PointerMoved(p2));
                        raw_input.events.push(egui::Event::PointerButton {
                            pos: p2,
                            button: egui::PointerButton::Primary,
                            pressed: false,
                            modifiers: egui::Modifiers::NONE,
                        });
                    }
                    _ => {}
                }
            }
        }
    }

    // 无界面验收：SC_DBLCLICK="x,y" 在 RawInput 阶段注入两次点击，走真实的双击判定
    if let Some(spec) = debug_flags::var("SC_DBLCLICK") {
        if let Some(pos) = parse_sc_dblclick(&spec) {
            let r = host.ctx();
            let ready = r.tasks.open_rx.is_none() && !r.workspace.show_start;
            if ready {
                let n = ctx.data_mut(|d| {
                    let id = probe_pointer_inject_id();
                    let mut st = d
                        .get_temp::<ProbePointerInjectState>(id)
                        .unwrap_or_default();
                    if st.dbl_spec.as_deref() != Some(spec.as_str()) {
                        st.dbl_spec = Some(spec.clone());
                        st.dbl_step = 0;
                    }
                    let cur = st.dbl_step;
                    st.dbl_step = st.dbl_step.saturating_add(1);
                    d.insert_temp(id, st);
                    cur
                });
                if n == 6 || n == 7 {
                    let m = egui::Modifiers::NONE;
                    raw_input.events.push(egui::Event::PointerMoved(pos));
                    raw_input.events.push(egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: m,
                    });
                    raw_input.events.push(egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: m,
                    });
                    eprintln!(
                        "[dbl] 注入第 {} 次点击 ({:.0},{:.0})",
                        if n == 6 { 1 } else { 2 },
                        pos.x,
                        pos.y
                    );
                }
            }
        }
    }
}

/// 帧阶段 1：首帧主题/窗口几何防抖、撤销压缩、异步任务/网络/重算轮询与模态门禁初值。
pub(crate) fn update_phase1_frame_init_and_async_polls(
    host: &mut impl FramePipelineHost,
    ctx: &egui::Context,
) -> Instant {
    {
        let st = host.ctx_mut();
        st.app.recent_metadata.poll(st.app.recent_cache.as_mut());
        // 运行时界面语言实时同步（跟随系统 / 简体中文 / English；支持 SC_LANG 环境变量覆写）
        if crate::i18n::sync_current_lang(crate::i18n::AppLang::from_u8(st.app.prefs.lang)) {
            st.chrome.ribbon_group_w.clear();
            st.caches.stat_cache = None;
        }
        // 运行时主题与品牌强调色实时同步（浅色 / 护眼 / 深色 / 高对比 / 跟随系统 × 4 档强调色）；首次启动仅初始化视觉样式，不递增 doc_gen
        let pref_theme = theme::AppTheme::from_u8(st.app.prefs.theme);
        let pref_accent = theme::AppAccent::from_u8(st.app.prefs.accent);
        if pref_theme == theme::AppTheme::System
            && ctx.input(|i| {
                i.events
                    .iter()
                    .any(|ev| matches!(ev, egui::Event::WindowFocused(true)))
            })
        {
            win_chrome::invalidate_system_theme_cache();
        }
        let resolved_theme = pref_theme.resolve();
        let paper_in_dark = st.app.prefs.paper_canvas_in_dark;
        let mica_pref = st.app.prefs.mica_backdrop;
        let mica_supported = win_chrome::supports_win11_mica();
        let mica_resync = win_chrome::take_mica_resync_needed();
        let theme_accent_key =
            (u8::from(paper_in_dark) << 7) | ((pref_accent as u8) << 4) | (resolved_theme as u8);
        let prev_mica_applied =
            ctx.data(|d| d.get_temp::<(bool, bool)>(egui::Id::new("cellan_mica_applied")));
        let need_theme_sync = st.app.theme_applied != Some(theme_accent_key);
        let need_mica_sync = win_chrome::should_resync_mica_state(
            prev_mica_applied,
            mica_pref,
            mica_supported,
            mica_resync,
        );
        if need_theme_sync {
            let prev_key = st.app.theme_applied;
            theme::apply_app_theme_and_accent(ctx, resolved_theme, pref_accent);
            st.app.theme_applied = Some(theme_accent_key);
            if let Some(prev) = prev_key {
                st.caches.cf_inputs.grid.cells.clear();
                crate::collab_session::bump_doc_gen_preserving_shared(
                    st.doc_uid,
                    st.doc_gen,
                    st.wb,
                    &mut st.doc.collab,
                );
                let prev_theme = prev & 0x0f;
                let prev_accent = (prev >> 4) & 0x07;
                let prev_paper = (prev >> 7) != 0;
                let toast_msg = if prev_theme != (resolved_theme as u8) {
                    if crate::i18n::is_en() {
                        format!("Theme: {}", resolved_theme.label())
                    } else {
                        format!("已切换主题：{}", resolved_theme.label())
                    }
                } else if prev_accent != (pref_accent as u8) {
                    if crate::i18n::is_en() {
                        format!("Accent: {}", pref_accent.label())
                    } else {
                        format!("已切换强调色：{}", pref_accent.label())
                    }
                } else if prev_paper != paper_in_dark {
                    if paper_in_dark {
                        crate::i18n::pick("深色纸张画布：已开启", "Paper canvas in Dark: On")
                            .to_string()
                    } else {
                        crate::i18n::pick("深色纸张画布：已关闭", "Paper canvas in Dark: Off")
                            .to_string()
                    }
                } else {
                    String::new()
                };
                if !toast_msg.is_empty() {
                    push_floating_toast(ctx, toast_msg, ui_kit::ToastLevel::Success, 1.8);
                }
            }
        }
        if need_theme_sync || need_mica_sync {
            #[cfg(windows)]
            {
                let active_border =
                    theme::palette_for_accent(resolved_theme, pref_accent).card_border;
                let inactive_border = if resolved_theme == theme::AppTheme::HighContrast {
                    active_border
                } else {
                    win_chrome::inactive_frame_border_color(resolved_theme.is_dark(), active_border)
                };
                let backdrop = win_chrome::preferred_backdrop(
                    mica_pref && win_chrome::is_viewport_transparent(),
                    resolved_theme == theme::AppTheme::HighContrast,
                );
                let _ = win_chrome::apply_frame_theme_with_backdrop(
                    resolved_theme.is_dark(),
                    active_border,
                    inactive_border,
                    backdrop,
                );
            }
            ctx.data_mut(|d| {
                d.insert_temp(
                    egui::Id::new("cellan_mica_applied"),
                    (mica_pref, mica_supported),
                )
            });
            if let Some((old_mica, _old_supported)) = prev_mica_applied
                && old_mica != mica_pref
            {
                let lbl = if !mica_pref {
                    crate::i18n::pick("Win11 云母材质：已关闭", "Win11 Mica: Off")
                } else if !mica_supported {
                    crate::i18n::pick(
                        "Win11 云母材质：当前环境不支持（已回退不透明）",
                        "Win11 Mica: Unavailable (opaque fallback)",
                    )
                } else if win_chrome::is_viewport_transparent() {
                    crate::i18n::pick("Win11 云母材质：已开启", "Win11 Mica: On")
                } else {
                    crate::i18n::pick(
                        "Win11 云母材质：已开启（重启后生效）",
                        "Win11 Mica: On (restart to apply)",
                    )
                };
                push_floating_toast(ctx, lbl, ui_kit::ToastLevel::Info, 1.8);
            }
        }
        let mica_active = mica_pref
            && resolved_theme != theme::AppTheme::HighContrast
            && win_chrome::is_mica_active()
            && win_chrome::is_viewport_transparent();
        crate::wps_chrome::set_title_bar_mica_active(ctx, mica_active);
        // 监听画布行高密度、单行精简功能区与等宽数字切换（借用 Context 临时槽，零新增 SheetApp 字段）
        let cur_layout_prefs = (
            st.app.prefs.grid_density,
            st.app.prefs.compact_ribbon,
            st.app.prefs.tabular_nums,
        );
        let prev_layout_prefs = ctx.data_mut(|d| {
            let id = egui::Id::new("cellan_layout_prefs_obs");
            let prev = d.get_temp::<(u8, bool, bool)>(id);
            d.insert_temp(id, cur_layout_prefs);
            prev
        });
        if let Some((prev_density, prev_compact, prev_tabular)) = prev_layout_prefs {
            if prev_density != cur_layout_prefs.0 {
                let lbl = match cur_layout_prefs.0 {
                    0 => crate::i18n::pick("画布行高密度：紧凑", "Row density: Compact"),
                    2 => crate::i18n::pick("画布行高密度：舒适", "Row density: Comfortable"),
                    _ => crate::i18n::pick("画布行高密度：标准", "Row density: Standard"),
                };
                push_floating_toast(ctx, lbl, ui_kit::ToastLevel::Info, 1.8);
            } else if prev_compact != cur_layout_prefs.1 {
                let lbl = if cur_layout_prefs.1 {
                    crate::i18n::pick("功能区模式：单行精简", "Ribbon: Compact")
                } else {
                    crate::i18n::pick("功能区模式：标准展开", "Ribbon: Standard")
                };
                push_floating_toast(ctx, lbl, ui_kit::ToastLevel::Info, 1.8);
            } else if prev_tabular != cur_layout_prefs.2 {
                let lbl = if cur_layout_prefs.2 {
                    crate::i18n::pick("等宽数字：已开启", "Tabular numerals: On")
                } else {
                    crate::i18n::pick("等宽数字：已关闭", "Tabular numerals: Off")
                };
                push_floating_toast(ctx, lbl, ui_kit::ToastLevel::Info, 1.8);
            }
        }
        // 持久化主窗口大小、位置与最大化状态（跳过测试/无头探测/最小化；400ms 防抖避免拖窗时每帧写盘）
        if !cfg!(test) && !is_headless_probe_env() {
            win_chrome::sync_window_surface_if_desynced(ctx);
            let (minimized, maximized, outer, inner) = ctx.input(|i| {
                let vp = i.viewport();
                (
                    vp.minimized.unwrap_or(false),
                    vp.maximized.unwrap_or(false),
                    vp.outer_rect,
                    vp.inner_rect,
                )
            });
            let os_scale =
                ctx.pixels_per_point() / ctx.native_pixels_per_point().unwrap_or(1.0).max(0.5);
            if !minimized {
                if let (Some(o), Some(inn)) = (outer, inner) {
                    let ox = (o.min.x * os_scale).round() as i32;
                    let oy = (o.min.y * os_scale).round() as i32;
                    let iw = (inn.width() * os_scale).round() as i32;
                    let ih = (inn.height() * os_scale).round() as i32;
                    let geom = next_saved_window_geom(
                        maximized,
                        ox,
                        oy,
                        iw,
                        ih,
                        st.app.last_saved_win_geom,
                        (
                            st.app.prefs.win_x,
                            st.app.prefs.win_y,
                            st.app.prefs.win_w,
                            st.app.prefs.win_h,
                        ),
                    );
                    if st.app.last_saved_win_geom != Some(geom) && geom.2 >= 760 && geom.3 >= 420 {
                        st.app.last_saved_win_geom = Some(geom);
                        st.app.prefs.win_x = Some(geom.0 as f32);
                        st.app.prefs.win_y = Some(geom.1 as f32);
                        st.app.prefs.win_w = Some(geom.2 as f32);
                        st.app.prefs.win_h = Some(geom.3 as f32);
                        st.app.prefs.win_maximized = geom.4;
                        st.app.win_geom_dirty_at = Some(Instant::now());
                    }
                }
            }
            if let Some(dirty_at) = st.app.win_geom_dirty_at {
                let debounce = Duration::from_millis(400);
                if dirty_at.elapsed() >= debounce {
                    st.app.win_geom_dirty_at = None;
                    st.app.prefs.save();
                } else {
                    ctx.request_repaint_after(debounce.saturating_sub(dirty_at.elapsed()));
                }
            }
        }
        let mut compacting = st.undo.poll_compaction();
        for tab in &mut st.workspace.tabs {
            if let TabSlot::Parked(doc) = tab {
                compacting |= doc.core.undo.poll_compaction();
            }
        }
        if compacting {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }
    let frame_start = Instant::now();
    {
        let st = host.ctx_mut();
        let editing_now = st.editing.is_some()
            || st.dialogs.note.note_edit.is_some()
            || ctx.wants_keyboard_input();
        let has_typing_input = ctx.input(|i| {
            i.events.iter().any(|ev| match ev {
                egui::Event::Text(t) => !t.is_empty(),
                egui::Event::Ime(egui::ImeEvent::Preedit(t) | egui::ImeEvent::Commit(t)) => {
                    !t.is_empty()
                }
                egui::Event::Key {
                    key, pressed: true, ..
                } => editing_now || matches!(key, Key::F2 | Key::Backspace),
                _ => false,
            })
        });
        if has_typing_input {
            st.app.last_typing_input = Some(frame_start);
        }
        if let Some(hook) = &st.clipboard.grid_paste {
            hook.begin_frame();
        }
        // UI-25.1 无界面验收：SC_FRAME_TIMES=<path> 逐帧记「距上一帧的毫秒数」，
        // 用来量百万格密集选区时状态栏分帧统计有没有把一帧卡死。
        if debug_flags::has_any_sc() {
            if let Some(path) = debug_flags::var("SC_FRAME_TIMES") {
                use std::sync::{Mutex, OnceLock};
                static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
                let cell = LAST.get_or_init(|| Mutex::new(None));
                let mut g = cell.lock().unwrap();
                let now = Instant::now();
                if let Some(prev) = *g {
                    let ms = now.duration_since(prev).as_secs_f64() * 1000.0;
                    use std::io::Write;
                    if let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&path)
                    {
                        let _ = writeln!(f, "{:.3}", ms);
                    }
                }
                *g = Some(now);
                // 没有输入时 egui 会休眠，帧间隔会把休眠算进去；压测必须连续重绘
                ctx.request_repaint();
            }
        }
        // UI-24.3 无界面验收：SC_SEL_STEP=毫秒:r,c;r,c;… 定时移动选区
        let sel_step_spec = if debug_flags::has_any_sc() && st.probes.a11y_step.is_none() {
            debug_flags::var("SC_SEL_STEP")
        } else {
            None
        };
        if sel_step_spec.is_some() || st.probes.a11y_step.is_some() {
            if let Some(delay) = advance_a11y_step(
                &mut st.probes.a11y_step,
                st.sel,
                st.sel_end,
                &mut st.interaction.nav_rect,
                sel_step_spec.as_deref(),
                Instant::now(),
            ) {
                ctx.request_repaint_after(delay);
            }
        }

        if debug_flags::has_any_sc() {
            // QA-05.3：SC_PTR="x,y[,down]" 的事件已在 raw_input_hook 注入；这里保持重绘与日志输出
            if let Some(v) = debug_flags::var("SC_PTR") {
                if parse_sc_ptr(&v).is_some() {
                    ctx.request_repaint();
                    if debug_flags::is_set("SC_PTR_LOG") {
                        let hp = ctx.input(|i| i.pointer.hover_pos());
                        let down = ctx.input(|i| i.pointer.primary_down());
                        eprintln!("[ptr] hover={hp:?} down={down}");
                    }
                }
            }
        }
        // 全局界面缩放（100% / 110% / 125% / 150%）与 QA-05.2 SC_PPP 覆写（SC_PPP 始终优先）
        let sc_ppp_override = if debug_flags::has_any_sc() {
            debug_flags::var("SC_PPP")
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|p| p.is_finite() && *p > 0.0)
        } else {
            None
        };
        let native_ppp = ctx.native_pixels_per_point().unwrap_or(1.0);
        let target_ppp =
            compute_effective_ppp(native_ppp, st.app.prefs.ui_scale_pct, sc_ppp_override);
        if (ctx.pixels_per_point() - target_ppp).abs() > 0.001 {
            ctx.set_pixels_per_point(target_ppp);
        }
        system_fonts::begin_frame(ctx);
        if std::mem::take(&mut st.clipboard.clip_seq_pending_sync) {
            st.clipboard.clip_seq = current_os_clipboard_seq();
        }
        if ctx.cumulative_pass_nr() == 1 && debug_flags::is_set("SC_LOAD_PROF") {
            eprintln!("[boot] first_frame {:.3}s", since_start());
        }
        // 后台重算显示进度，并支持 Esc 取消。
        {
            use std::sync::atomic::Ordering;
            if let (Some(cancel), Some(done), Some(total)) = (
                st.tasks.recalc_cancel.clone(),
                st.tasks.recalc_done.clone(),
                st.tasks.recalc_total.clone(),
            ) {
                let cancelled = cancel.load(Ordering::Relaxed);
                if !cancelled
                    && !st.chrome.palette_open
                    && !st.chrome.dialog_modal
                    && !st.dialogs.collab_chart_app.options_dlg_open
                    && !st.chrome.file_menu_open
                    && ui_kit::loading_escape_available(ctx)
                    && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape))
                {
                    st.tasks.cancel_manual_recalc();
                    *st.status = "正在取消重算…".into();
                } else if !cancelled {
                    let d = done.load(Ordering::Relaxed);
                    let t = total.load(Ordering::Relaxed);
                    if t > 0 {
                        *st.status = format!("正在重算 {d}/{t}（Esc 取消）");
                    }
                }
                // QA-07.3 探针：按 SC_CANCEL_AFTER_MS 模拟 Esc（走同一个 cancel 分支）
                if let Some(ms) = debug_flags::var("SC_CANCEL_AFTER_MS") {
                    if let Ok(ms) = ms.parse::<u64>() {
                        let g = RECALC_PROBE.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(rp) = g.as_ref() {
                            if rp.start.elapsed().as_millis() as u64 >= ms
                                && !cancel.load(Ordering::Relaxed)
                            {
                                eprintln!("[recalc] 探针在 {ms}ms 触发取消");
                                st.tasks.cancel_manual_recalc();
                            }
                        }
                    }
                }
            }
        }
        if debug_flags::has_any_sc() {
            // QA-07.2：滚动帧时延探针（SC_SCROLL_PROBE=1）
            if debug_flags::is_set("SC_SCROLL_PROBE") {
                let mut g = SCROLL_PROBE.lock().unwrap_or_else(|e| e.into_inner());
                let p = g.get_or_insert_with(|| ScrollProbe {
                    active: false,
                    pending: None,
                    build: None,
                    times: Vec::new(),
                    builds: Vec::new(),
                    frames: 0,
                });
                if let Some(t0) = p.pending.take() {
                    p.times.push(t0.elapsed().as_secs_f64() * 1000.0);
                }
                if !p.active && st.tasks.open_rx.is_none() && !st.wb.sheets.is_empty() {
                    p.active = true;
                    p.frames = 0;
                }
                if p.active {
                    if p.frames < 120 {
                        // 每帧下移 60px，模拟滚轮一次一格；并请求连续重绘，
                        // 否则 eframe 会等事件，量出来的只是空闲等待
                        st.doc.view.scroll.y += 60.0;
                        p.pending = Some(Instant::now());
                        p.build = Some(Instant::now());
                        p.frames += 1;
                        ctx.request_repaint();
                    } else {
                        let (n, p50, p95, mx) = probe_stats(&mut p.times);
                        let (bn, b50, b95, bmx) = probe_stats(&mut p.builds);
                        eprintln!(
                            "[scroll] 帧间隔 n={n} p50={p50:.2}ms p95={p95:.2}ms max={mx:.2}ms；update() n={bn} p50={b50:.2}ms p95={b95:.2}ms max={bmx:.2}ms"
                        );
                        if debug_flags::is_set("SC_SCROLL_EXIT") {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        p.frames += 1; // 只报一次
                    }
                }
            }
        }
    }
    // UI-11.6 无界面探针：SC_UI116=1 时在固定帧走一遍「编辑中切表取引用 → 回车写回原格」
    if debug_flags::has_any_sc() && debug_flags::is_set("SC_UI116") {
        let pass = ctx.cumulative_pass_nr();
        if pass == 4 {
            {
                let st = host.ctx_mut();
                if st.wb.sheets.len() == 1 {
                    st.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
                }
                st.wb.sheet_mut(1).set(
                    2,
                    1,
                    Cell {
                        value: Value::Number(42.0),
                        formula: None,
                    },
                );
                *st.sheet_idx = 0;
                *st.sel = (0, 0);
                *st.sel_end = (0, 0);
            }
            host.begin_edit(Some("=1+".into()));
            let r = host.ctx();
            eprintln!(
                "[ui116] pass4 sheet={} editing={} buf={:?}",
                r.sheet_idx,
                r.editing.is_some(),
                r.editing.as_ref().map(|e| e.buf.clone()).unwrap_or_default()
            );
        } else if pass == 6 {
            host.switch_sheet_for_ref(1);
            let label = host.insert_pick_reference(2, 1);
            let r = host.ctx();
            eprintln!(
                "[ui116] pass6 sheet={} label={} buf={:?}",
                r.sheet_idx,
                label,
                r.editing.as_ref().map(|e| e.buf.clone()).unwrap_or_default()
            );
        } else if pass == 12 {
            let ok = host.commit_edit(None);
            let r = host.ctx();
            let formula = r
                .wb
                .sheet(0)
                .get(0, 0)
                .and_then(|c| c.formula.clone())
                .unwrap_or_default();
            let value = r
                .wb
                .sheet(0)
                .get(0, 0)
                .map(|c| c.value.display())
                .unwrap_or_default();
            eprintln!(
                "[ui116] pass12 ok={ok} sheet={} sel={:?} formula={} value={} status={}",
                r.sheet_idx, r.sel, formula, value, r.status
            );
            eprintln!("[ui116] done");
        }
    }
    // UI-14.1：按 `(doc_uid, styles.len())` 事件驱动立即探测工作簿自定义字体（跨标签 LRU，无变化时 O(1) 跳过），
    // 避免新开工作簿、切换新字体或切回已扫描标签后重复遍历样式表。
    if system_fonts::take_ready_for(ctx) {
        install_fonts(ctx);
    }
    {
        let (doc_uid, styles_len, need_scan) = {
            let r = host.ctx();
            let uid = r.doc_uid;
            let len = r.wb.styles.len();
            (uid, len, !r.caches.normal_page_breaks.has_font_scan(uid, len))
        };
        if need_scan {
            let st = host.ctx_mut();
            st.caches
                .normal_page_breaks
                .record_font_scan(doc_uid, styles_len);
            // Pre-deduplicate raw `&str` names before `system_fonts::norm(f)` to avoid thousands of
            // redundant lowercase `String` allocations on multi-thousand-style workbooks.
            let mut seen_raw = std::collections::HashSet::<&str>::new();
            let mut seen_norm = std::collections::HashSet::<String>::new();
            let mut names: Vec<String> = Vec::new();
            for f in st.wb.styles.font_names() {
                if !f.is_empty() && seen_raw.insert(f) && seen_norm.insert(system_fonts::norm(f)) {
                    names.push(f.to_string());
                }
            }
            if debug_flags::dump() {
                if system_fonts::ensure(&names) {
                    install_fonts(ctx);
                }
            } else if !names.is_empty() {
                system_fonts::request_async(&names, ctx);
            }
        }
    }
    // 验收探针：SC_KEYSEQ="alt+down,down,enter,ctrl+s" 按帧注入按键事件。
    // 本机是断开的 RDP 会话（前台窗口 hwnd 0x0），系统级按键投递不进去；
    // 这个探针让事件走真实窗口循环里的同一个 handle_keys，而不是另写一条路径。
    {
        let st = host.ctx_mut();
        if !st.probes.key_seq.is_empty() {
            st.probes.key_frames += 1;
            let seq = st.probes.key_seq.clone();
            let mut all_done = true;
            for (i, raw) in seq.iter().enumerate() {
                // 支持 "120:escape" 指定帧；没写帧号就按 START + STEP*i 顺序发
                let (at, spec) = match raw.split_once(':') {
                    Some((n, rest)) if n.trim().parse::<u32>().is_ok() => {
                        (n.trim().parse::<u32>().unwrap_or(0), rest.trim().to_string())
                    }
                    _ => (6 + 6 * i as u32, raw.trim().to_string()),
                };
                if st.probes.key_frames == at {
                    match parse_key_spec(&spec) {
                        Some((mods, key)) => {
                            eprintln!("[keyseq] frame {} -> {spec}", st.probes.key_frames);
                            let ev = egui::Event::Key {
                                key,
                                physical_key: None,
                                pressed: true,
                                repeat: false,
                                modifiers: mods,
                            };
                            // 合成事件不带 RawInput.modifiers，这里一并补上，
                            // 让用全局 modifiers 判断的快捷键（Ctrl+S 等）也走同一条路。
                            ctx.input_mut(|inp| {
                                inp.modifiers = mods;
                                inp.events.push(ev);
                            });
                        }
                        None => eprintln!("[keyseq] 无法解析 {spec}"),
                    }
                }
                if st.probes.key_frames <= at {
                    all_done = false;
                }
            }
            if all_done {
                st.probes.key_seq.clear();
                eprintln!("[keyseq] 结束");
            }
        }

        if !st.probes.type_seq.is_empty() {
            st.probes.type_frames += 1;
            let mut hits = Vec::new();
            for (at, text) in &st.probes.type_seq {
                if *at == st.probes.type_frames {
                    hits.push(text.clone());
                }
            }
            for text in hits {
                eprintln!("[types] frame {} -> {text:?}", st.probes.type_frames);
                ctx.input_mut(|inp| inp.events.push(egui::Event::Text(text)));
            }
            let last = st.probes.type_seq.iter().map(|(f, _)| *f).max().unwrap_or(0);
            if st.probes.type_frames > last {
                st.probes.type_seq.clear();
                eprintln!("[types] 结束");
            }
        }
    }

    if !host.ctx().probes.cmd_seq.is_empty() {
        let (cmd_frame, hits, last) = {
            let st = host.ctx_mut();
            st.probes.cmd_frames += 1;
            let mut hits = Vec::new();
            for (at, cmd) in &st.probes.cmd_seq {
                if *at == st.probes.cmd_frames {
                    hits.push(cmd.clone());
                }
            }
            let last = st.probes.cmd_seq.iter().map(|(f, _)| *f).max().unwrap_or(0);
            (st.probes.cmd_frames, hits, last)
        };
        for cmd in hits {
            eprintln!("[cmd] frame {} -> {cmd}", cmd_frame);
            let ctx2 = ctx.clone();
            host.ribbon_action(&cmd, &ctx2);
        }
        if cmd_frame > last {
            host.ctx_mut().probes.cmd_seq.clear();
            eprintln!("[cmd] 结束");
        }
    }
    ui_kit::reset_dialog_blocking(ctx);
    // 模态对话框打开时网格只画不响应；查找/替换、监视窗口与协作面板为非模态悬浮窗，不锁死主网格。
    {
        let st = host.ctx_mut();
        st.chrome.dialog_modal = compute_base_dialog_modal(
            st.dialogs,
            st.editor,
            st.workspace,
            st.doc,
            st.pivot_ui,
        );
    }
    if debug_flags::has_any_sc() {
        // 无界面验收：SC_DRAG_SEL="x1,y1,x2,y2" 的指针事件已由 raw_input_hook 注入，此处记录观测日志并驱动后续帧
        if let Some(spec) = debug_flags::var("SC_DRAG_SEL") {
            if let Some((p1, p2)) = parse_sc_drag_sel(&spec) {
                let r = host.ctx();
                if r.tasks.open_rx.is_none() && !r.workspace.show_start {
                    let step = ctx.data(|d| {
                        d.get_temp::<ProbePointerInjectState>(probe_pointer_inject_id())
                            .and_then(|st| {
                                (st.drag_spec.as_deref() == Some(spec.as_str()))
                                    .then_some(st.drag_last_step)
                                    .flatten()
                            })
                    });
                    if let Some(n) = step {
                        match n {
                            4 => eprintln!(
                                "[drag] 第 4 帧 sel={:?} sel_end={:?}（按下 ({:.0},{:.0}) → 拖到 ({:.0},{:.0})）",
                                r.sel, r.sel_end, p1.x, p1.y, p2.x, p2.y
                            ),
                            8 => eprintln!("[drag] 松开后 sel={:?} sel_end={:?}", r.sel, r.sel_end),
                            _ => {}
                        }
                        if n < 8 {
                            ctx.request_repaint();
                        }
                    }
                }
            }
        }
        // 无界面验收：SC_PIVOT_FILTER="page:0"（或 row:0 / col:0）自动打开当前表首张透视表对应字段的筛选下拉框
        if let Some(spec) = debug_flags::var("SC_PIVOT_FILTER") {
            let pid_target = {
                let r = host.ctx();
                if r.tasks.open_rx.is_none() && !r.wb.pivots.is_empty() {
                    static DONE: std::sync::atomic::AtomicBool =
                        std::sync::atomic::AtomicBool::new(false);
                    if !DONE.swap(true, std::sync::atomic::Ordering::Relaxed)
                        && let Some((kind, idx_s)) = spec.split_once(':')
                        && let Ok(fi) = idx_s.trim().parse::<usize>()
                        && let Some(pid) = r
                            .wb
                            .pivots
                            .iter()
                            .find(|p| p.target_sheet == r.sheet_idx)
                            .map(|p| p.id)
                    {
                        let target = match kind.trim() {
                            "page" => {
                                Some(sheetcore::pivot_engine::PivotFilterTarget::PageFilter(fi))
                            }
                            "row" => Some(sheetcore::pivot_engine::PivotFilterTarget::RowField(fi)),
                            "col" => Some(sheetcore::pivot_engine::PivotFilterTarget::ColField(fi)),
                            _ => None,
                        };
                        target.map(|t| (pid, t))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some((pid, t)) = pid_target {
                host.open_pivot_grid_filter(pid, t, egui::pos2(168.0, 286.0));
            }
        }
        // 无界面验收：SC_CTX_MENU="x,y" 在该屏幕位置弹出单元格右键菜单；SC_CTX_SUB=n 展开第 n 行的子菜单
        if let Some(spec) = debug_flags::var("SC_CTX_MENU") {
            let st = host.ctx_mut();
            if st.tasks.open_rx.is_none() {
                let v: Vec<f32> = spec
                    .split(',')
                    .filter_map(|x| x.trim().parse().ok())
                    .collect();
                if v.len() == 2 {
                    let sub = debug_flags::var("SC_CTX_SUB")
                        .and_then(|s| s.parse::<usize>().ok());
                    let kind = match debug_flags::var("SC_CTX_KIND").as_deref() {
                        Some("rows") => CtxKind::Rows,
                        Some("cols") => CtxKind::Cols,
                        Some("tab") => CtxKind::Tab,
                        _ => CtxKind::Cell,
                    };
                    let idx = debug_flags::var("SC_CTX_IDX")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    st.interaction.ctx_menu = Some(CtxMenuState {
                        pos: egui::pos2(v[0], v[1]),
                        frame: 0,
                        sub,
                        kind,
                        idx,
                        key: 0,
                        sub_key: 0,
                    });
                }
            }
        }
        // 无界面验收：SC_PUT="r,c,文本" 改一格并广播（走和编辑提交同一套 Op 通路）
        if let Some(spec) = debug_flags::var("SC_PUT") {
            static DONE: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            let at = debug_flags::var("SC_PUT_AT")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let st = host.ctx_mut();
            let ready = st.tasks.open_rx.is_none() && st.app.t0.elapsed().as_secs() >= at;
            if ready && !DONE.swap(true, std::sync::atomic::Ordering::Relaxed) {
                let parts: Vec<&str> = spec.splitn(3, ',').collect();
                if parts.len() == 3 {
                    if let (Ok(r), Ok(c)) = (
                        parts[0].trim().parse::<u32>(),
                        parts[1].trim().parse::<u32>(),
                    ) {
                        let cell = Cell {
                            value: Value::parse_input(parts[2]),
                            formula: None,
                        };
                        let peers = st.doc.collab.peers_list.len();
                        let sent = host.commit_probe_cell(r, c, cell);
                        eprintln!(
                            "[put] ({r},{c})={:?} 广播={} 在线={}",
                            parts[2],
                            sent,
                            peers
                        );
                    }
                }
            }
        }
        // 无界面验收：SC_DV_TRY="r,c,文本" 走真实的编辑提交（数据验证警告/信息框会弹出）
        if let Some(spec) = debug_flags::var("SC_DV_TRY") {
            static DONE: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            let at = debug_flags::var("SC_DV_TRY_AT")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let ready = {
                let r = host.ctx();
                r.tasks.open_rx.is_none() && r.app.t0.elapsed().as_secs() >= at
            };
            if ready && !DONE.swap(true, std::sync::atomic::Ordering::Relaxed) {
                let parts: Vec<&str> = spec.splitn(3, ',').collect();
                if parts.len() == 3 {
                    if let (Ok(r), Ok(c)) = (
                        parts[0].trim().parse::<u32>(),
                        parts[1].trim().parse::<u32>(),
                    ) {
                        {
                            let st = host.ctx_mut();
                            *st.sel = (r, c);
                            *st.editing = Some(EditState::new(parts[2].to_string()));
                        }
                        let wrote = host.commit_edit(None);
                        let rd = host.ctx();
                        eprintln!(
                            "[dv-try] ({r},{c})={:?} wrote={} alert={} status={:?}",
                            parts[2],
                            wrote,
                            rd.editor.dv_alert.is_some(),
                            rd.status
                        );
                    }
                }
            }
        }
        // 无界面验收：SC_NET_DUMP=1 周期打印在线人数
        if debug_flags::is_set("SC_NET_DUMP") {
            static LAST: std::sync::Mutex<Option<(usize, Instant)>> =
                std::sync::Mutex::new(None);
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            let due = last
                .as_ref()
                .map(|(_, t): &(usize, Instant)| t.elapsed().as_secs() >= 2)
                .unwrap_or(true);
            if due {
                let r = host.ctx();
                *last = Some((r.doc.collab.peers_list.len(), Instant::now()));
                let a1 = r
                    .wb
                    .sheet(0)
                    .get(0, 0)
                    .map(|c| c.value.display())
                    .unwrap_or_default();
                eprintln!(
                    "[netdump] online={} hosting={} peers={:?} A1={:?}",
                    r.doc.collab.peers_list.len(),
                    r.net.as_ref().map(|n| n.hosting).unwrap_or(false),
                    r.doc
                        .collab
                        .peers_list
                        .iter()
                        .map(|(_, n, _)| n.clone())
                        .collect::<Vec<_>>(),
                    a1
                );
            }
        }
        // 无界面验收：SC_FREEZE="行,列" 设冻结（不写盘，只看渲染）
        if let Some(spec) = debug_flags::var("SC_FREEZE") {
            let st = host.ctx_mut();
            // 每帧重设：装载完成后的整份替换会把冻结冲掉
            if st.tasks.open_rx.is_none() {
                let v: Vec<u32> = spec
                    .split(',')
                    .filter_map(|x| x.trim().parse().ok())
                    .collect();
                if v.len() == 2 {
                    let si = *st.sheet_idx;
                    let sh = st.wb.sheet_mut(si);
                    let before = sh.freeze;
                    sh.freeze = if v[0] == 0 && v[1] == 0 {
                        None
                    } else {
                        Some((v[0], v[1]))
                    };
                    *st.doc_gen = st.doc_gen.wrapping_add(1);
                    if debug_flags::scroll_dbg() {
                        static ONCE2: std::sync::atomic::AtomicBool =
                            std::sync::atomic::AtomicBool::new(false);
                        if !ONCE2.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            eprintln!("[freeze] 设 {before:?} -> {:?}", st.wb.sheet(si).freeze);
                        }
                    }
                }
            }
        }
        // 无界面验收：SC_SCROLL_Y=n 直接把竖向滚动量设到 n 像素（冻结区验收用）
        if let Some(v) = debug_flags::var("SC_SCROLL_Y") {
            if let Ok(y) = v.parse::<f32>() {
                let st = host.ctx_mut();
                if st.tasks.open_rx.is_none() {
                    st.doc.view.scroll.y = y;
                    if debug_flags::scroll_dbg() {
                        static ONCE: std::sync::atomic::AtomicBool =
                            std::sync::atomic::AtomicBool::new(false);
                        if !ONCE.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            eprintln!("[scroll] 设定 scroll.y={y} (avail 已算)");
                        }
                    }
                }
            }
        }
        // 性能验收：SC_SAVE_ASYNC=path 走真实的异步保存（和 Ctrl+S 同一条路径）
        if let Some(out) = debug_flags::var("SC_SAVE_ASYNC") {
            let st = host.ctx_mut();
            if !st.probes.async_save_fired && st.tasks.open_rx.is_none() && !st.wb.sheets.is_empty()
            {
                st.probes.async_save_fired = true;
                let ts = Instant::now();
                st.tasks.start_save(st.wb, PathBuf::from(&out));
                eprintln!(
                    "[save-async] 快照克隆完成，进入后台线程（{}ms）",
                    ts.elapsed().as_millis()
                );
            }
        }
        // 无界面验收：SC_REF_SIM="r,c[,frame]" 单格，或 "r1,c1,r2,c2[,frame]" 区域。
        // 走的是和鼠标点选/拖动同一套 insert_reference / replace_char_span，
        // 真实的 egui 指针路径由 ui113/ui115 的用例覆盖，这里只为出渲染证据。
        if let Some(spec) = debug_flags::var("SC_REF_SIM") {
            static F: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let f = F.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nums: Vec<u32> = spec
                .split(',')
                .filter_map(|s| s.trim().parse::<u32>().ok())
                .collect();
            let (cells, at) = match nums.len() {
                5 => (&nums[..4], nums[4]),
                4 => (&nums[..4], 12u32),
                3 => (&nums[..2], nums[2]),
                2 => (&nums[..2], 12u32),
                _ => (&nums[..0], 12u32),
            };
            let st = host.ctx_mut();
            if f == at && (cells.len() == 2 || cells.len() == 4) {
                let (r1, c1) = (cells[0], cells[1]);
                let (r2, c2) = if cells.len() == 4 {
                    (cells[2], cells[3])
                } else {
                    (r1, c1)
                };
                let label = if cells.len() == 4 {
                    range_label((r1, c1), (r2, c2))
                } else {
                    cell_name(r1, c1)
                };
                if let Some(ed) = st.editing.as_mut() {
                    let (buf, caret) = match st.editor.pick_span {
                        Some(span) => replace_char_span(&ed.buf, span, &label),
                        None => insert_reference(&ed.buf, ed.caret, &label),
                    };
                    ed.buf = buf;
                    ed.caret = caret;
                    ed.caret_override = Some(caret);
                }
                st.editor.pick_span = Some((
                    st.editing
                        .as_ref()
                        .map(|e| e.caret.saturating_sub(label.chars().count()))
                        .unwrap_or(0),
                    st.editing.as_ref().map(|e| e.caret).unwrap_or(0),
                ));
                st.editor.pick_rect = Some((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)));
                st.editor.pick_anchor = Some((r1, c1));
            }
            if f == at + 2 {
                let buf = st
                    .editing
                    .as_ref()
                    .map(|e| e.buf.clone())
                    .unwrap_or_default();
                let spans: Vec<String> = ref_spans(&buf)
                    .iter()
                    .map(|(s, e, ci)| format!("{}..{}=#{}", s, e, ci))
                    .collect();
                eprintln!(
                    "[refsim] buf={:?} pick={:?} sel={:?} spans={:?}",
                    buf, st.editor.pick_rect, *st.sel, spans
                );
            }
        }
        // 无界面验收：SC_DBLCLICK="x,y" 的两次点击已由 raw_input_hook 注入，此处在序列完成前维持连续帧推进
        if let Some(spec) = debug_flags::var("SC_DBLCLICK") {
            if parse_sc_dblclick(&spec).is_some() {
                let r = host.ctx();
                if r.tasks.open_rx.is_none() && !r.workspace.show_start {
                    let next_step = ctx.data(|d| {
                        d.get_temp::<ProbePointerInjectState>(probe_pointer_inject_id())
                            .filter(|st| st.dbl_spec.as_deref() == Some(spec.as_str()))
                            .map(|st| st.dbl_step)
                    });
                    if next_step.is_some_and(|s| s <= 8) {
                        ctx.request_repaint();
                    }
                }
            }
        }
        // 无界面验收：SC_TB_DRAG="dx,dy" 对选中文本框走一遍真实的拖动三件套（只跑一次）
        if let Some(spec) = debug_flags::var("SC_TB_DRAG") {
            static DRAGGED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !DRAGGED.load(std::sync::atomic::Ordering::Relaxed) {
                if let Some(i) = host.ctx().interaction.selected_shape() {
                    let v: Vec<f32> = spec
                        .split(',')
                        .filter_map(|x| x.trim().parse().ok())
                        .collect();
                    let (cols, rows) = host.view_axes();
                    let tbs = {
                        let r = host.ctx();
                        r.wb.sheet(r.sheet_idx).textboxes.clone()
                    };
                    if v.len() == 2 {
                        if let Some(tb) = tbs.get(i) {
                            let (x, y, w, h) = tb.rect_px(&cols, &rows);
                            let rects: Vec<(usize, (f32, f32, f32, f32))> = tbs
                                .iter()
                                .enumerate()
                                .map(|(k, t)| (k, t.rect_px(&cols, &rows)))
                                .collect();
                            let start = egui::pos2(x + w / 2.0, y + h / 2.0);
                            let end = egui::pos2(start.x + v[0], start.y + v[1]);
                            if host.run_tb_drag_step(start, end, &rects, &tbs) {
                                DRAGGED.store(true, std::sync::atomic::Ordering::Relaxed);
                                let r = host.ctx();
                                let after = r
                                    .wb
                                    .sheet(r.sheet_idx)
                                    .textboxes
                                    .get(i)
                                    .map(|t| t.rect_px(&cols, &rows));
                                eprintln!("[tb] 拖动 {spec} → {:?}", after);
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some((is_col, idx)) = host.ctx_mut().probes.pending_autofit.take() {
        if is_col {
            let before = {
                let r = host.ctx();
                r.wb.sheet(r.sheet_idx).cols.size(idx)
            };
            host.autofit_col(ctx, idx);
            let after = {
                let r = host.ctx();
                r.wb.sheet(r.sheet_idx).cols.size(idx)
            };
            eprintln!("[autofit] 列{idx} {before:.0} -> {after:.0}");
        } else {
            let before = {
                let r = host.ctx();
                r.wb.sheet(r.sheet_idx).rows.size(idx)
            };
            host.autofit_row(ctx, idx);
            let after = {
                let r = host.ctx();
                r.wb.sheet(r.sheet_idx).rows.size(idx)
            };
            eprintln!("[autofit] 行{idx} {before:.0} -> {after:.0}");
        }
        if let Some(out) = debug_flags::var("SC_AUTOFIT_SAVE") {
            let wb_copy = host.ctx().wb.clone();
            match sheetcore::xlsx::save_atomic(std::path::Path::new(&out), &wb_copy) {
                Ok(()) => eprintln!("[autofit] 已存 {out}"),
                Err(e) => eprintln!("[autofit] 保存失败 {e:#}"),
            }
        }
    }
    let trigger_chart_auto = {
        let st = host.ctx_mut();
        if st.probes.chart_auto && !st.wb.sheet(*st.sheet_idx).charts.is_empty() {
            st.chrome.ribbon_tab = 101;
            st.probes.chart_auto = false;
            true
        } else {
            false
        }
    };
    if trigger_chart_auto {
        host.set_canvas_focus(CanvasFocus::Chart(0));
    }
    {
        let st = host.ctx_mut();
        if let Some(net) = st.net.as_ref() {
            net.set_wake_ctx(ctx);
        }
        for tab in &st.workspace.tabs {
            if let TabSlot::Parked(doc) = tab {
                if let Some(net) = doc.core.net.as_ref() {
                    net.set_wake_ctx(ctx);
                }
            }
        }
        if let Some(rx) = &st.app.recent_prune_rx {
            match rx.try_recv() {
                Ok(pruned) => {
                    st.app.tree.set_recent(pruned);
                    st.app.recent_prune_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    st.app.recent_prune_rx = None;
                }
            }
        }
        if crate::recent::poll_manual_prune(&mut st.app.recent_manual_prune_rx, st.status, ctx) {
            st.app.recent_cache = None;
            st.app.tree.set_recent(crate::recent::load());
        }
    }
    frame_start
}

#[inline]
fn tab_has_competing_bg_work(
    tasks: &DocumentTasks,
    calc: &crate::doc_session::DocCalcState,
) -> bool {
    tasks.large_autosave_running
        || tasks.save_recalculating
        || tasks.recalc_cancel.is_some()
        || calc.bg_recalc_rx.is_some()
        || calc.bg_deps_rx.is_some()
}

/// Decide whether the UI thread should hold above-normal priority during this frame:
/// activates whenever the window is focused and any open tab (active or parked,
/// single-tab or multi-tab, local or collaborative) has an in-flight large autosave
/// or background recalculation / dependency build.
pub(crate) fn should_prioritize_window(
    active_tasks: &DocumentTasks,
    active_calc: &crate::doc_session::DocCalcState,
    tabs: &[TabSlot],
    window_focused: bool,
) -> bool {
    window_focused
        && (tab_has_competing_bg_work(active_tasks, active_calc)
            || tabs.iter().any(|tab| {
                matches!(
                    tab,
                    TabSlot::Parked(doc)
                        if tab_has_competing_bg_work(&doc.core.tasks, &doc.state.calc)
                )
            }))
}

fn poll_background_tasks(
    host: &mut impl FramePipelineHost,
    ctx: &egui::Context,
    times: &mut crate::slow_frame::Timings,
) {
    host.run_phase1_async_polls(ctx, times);
    // Check after polling so the final receipt (including failure) immediately
    // releases the priority hint. Active saves and background recalcs wake the UI
    // on completion or on the 100ms timer below.
    let competing_bg_work = {
        let st = host.ctx();
        should_prioritize_window(
            st.tasks,
            &st.doc.calc,
            &st.workspace.tabs,
            ctx.input(|i| i.focused),
        )
    };
    host.ctx_mut()
        .workspace
        .autosave_pace
        .prioritize_window(competing_bg_work);
    host.tick_backup_center(ctx);
    {
        let r = host.ctx();
        // 有 dump 待写时也要保持刷新，否则窗口静止就永远等不到那一帧
        if debug_flags::dump() && r.probes.dump_once {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        // 网络事件主动唤醒界面；仅轮询没有完成通知的后台工作（含后台加载/保存/重算中的标签页）。
        let parked_busy = r.workspace.tabs.iter().any(|tab| {
            matches!(
                tab,
                TabSlot::Parked(doc)
                    if doc.core.tasks.saving.is_some()
                        || doc.core.tasks.csv_export.is_some()
                        || doc.core.tasks.open_rx.is_some()
                        || doc.core.tasks.busy
                        || doc.core.tasks.recalc_cancel.is_some()
                        || doc.state.calc.bg_recalc_rx.is_some()
                        || doc.state.calc.bg_deps_rx.is_some()
            )
        });
        if r.tasks.busy
            || r.tasks.saving.is_some()
            || r.tasks.csv_export.is_some()
            || parked_busy
            || r.app.backup_center.is_busy()
        {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

/// 帧阶段 2：浮动对话框、工具窗、透视表弹窗与周期性会话监控。
pub(crate) fn update_phase2_floating_dialogs_and_popups(
    host: &mut impl FramePipelineHost,
    ctx: &egui::Context,
) {
    host.run_phase2_pre_probe_dialogs(ctx);
    if debug_flags::has_any_sc() {
        host.run_phase2_sc_probes(ctx);
    }
    host.run_phase2_chart_and_find_scan(ctx);
    let has_pending_outbox = {
        let r = host.ctx();
        let active_pending =
            crate::collab_session::has_drainable_pending_outbox(r.net.as_ref(), &r.doc.collab);
        active_pending
            || r.workspace.tabs.iter().any(|tab| {
                matches!(
                    tab,
                    TabSlot::Parked(doc) if crate::collab_session::parked_tab_has_pending_outbox(doc)
                )
            })
    };
    if has_pending_outbox {
        ctx.request_repaint();
    }
    host.run_phase2_find_and_data_dialogs(ctx);
    if debug_flags::is_set("SC_PREVIEW") && host.ctx().tasks.open_rx.is_none() {
        host.ctx_mut().dialogs.page_setup.print_preview = true;
    }
    host.run_phase2_post_preview_dialogs_and_pivot_polls(ctx);
    let need_reset_pivot_tab = {
        let r = host.ctx();
        r.tasks.open_rx.is_none()
            && (r.chrome.ribbon_tab == 103 || r.chrome.ribbon_tab == 104)
            && !host.has_active_or_external_pivot_at_sel()
    };
    if need_reset_pivot_tab {
        host.ctx_mut().chrome.ribbon_tab = 1;
    }
    let show_slicers = {
        let r = host.ctx_mut();
        !r.workspace.show_start && !r.app.backstage && !r.dialogs.picking_dialog_range()
    };
    host.run_phase2_pivot_dialogs(ctx, show_slicers);
    host.run_phase2_tool_and_overlay_dialogs(ctx);
    host.draw_backup_center(ctx);
}

// ============================================================================
// 5. Phase 3: Top Chrome, Ribbon, Firewall Banner & Formula Bar
// ============================================================================

const FX_IDLE_FONT_SIZE: f32 = 13.0;
const FX_EXPANDED_MIN_H: f32 = 60.0;
const FX_EXPANDED_MAX_H_CAP: f32 = 520.0;
const FX_EXPANDED_VERT_PAD: f32 = 20.0;

fn fx_expanded_max_height(avail_h: f32) -> f32 {
    (avail_h * 0.55)
        .clamp(220.0, FX_EXPANDED_MAX_H_CAP)
        .min((avail_h - 140.0).max(82.0))
        .max(FX_EXPANDED_MIN_H)
}

fn fx_ed_rect_width(panel_w: f32, nb_w: f32) -> f32 {
    // 名称框起于 left+8（宽 nb_w），分隔条 +7，fx_left +7，ed_rect 起于 fx_left+88、止于 right-28
    (panel_w - nb_w - 138.0).max(40.0)
}

fn fx_expanded_wrap_width(ed_rect_w: f32, scroll_alloc_w: f32) -> f32 {
    let inner_w = (ed_rect_w - 8.0).max(40.0);
    (inner_w - scroll_alloc_w - 8.0).max(40.0)
}

fn expand_single_merge_for_name_box(
    rd: &FramePipelineRef<'_>,
    rect: (u32, u32, u32, u32),
) -> (u32, u32, u32, u32) {
    if rect.0 == rect.2 && rect.1 == rect.3 {
        rd.caches
            .cf_inputs
            .merges
            .at(rect.0, rect.1)
            .unwrap_or(rect)
    } else {
        rect
    }
}

/// 拖拽选区、拖选行号/列标、拖拽填充柄或拖选公式引用期间，在名称框实时显示紧凑行列维度；
/// 松开按键或按 Esc 取消后立即返回 `None` 恢复单元格坐标或定义名称。
fn active_drag_name_box_label(
    ctx: &egui::Context,
    rd: &FramePipelineRef<'_>,
    sel_rect: (u32, u32, u32, u32),
) -> Option<String> {
    if rd.interaction.drag_cancelled_until_release
        || rd.chrome.dialog_modal
        || rd.chrome.palette_open
        || rd.chrome.file_menu_open
        || rd.interaction.col_drag.is_some()
        || rd.interaction.row_drag.is_some()
        || rd.interaction.chart_drag.is_some()
        || rd.interaction.pic_drag.is_some()
        || rd.interaction.tb_drag.is_some()
        || rd.interaction.cell_move.is_some()
        || rd.interaction.header_move.is_some()
    {
        return None;
    }
    let (primary_down, any_down) = ctx.input(|i| (i.pointer.primary_down(), i.pointer.any_down()));
    let sh = rd.wb.sheet(rd.sheet_idx);
    let cached_axes = rd
        .caches
        .view_axes_cache
        .borrow()
        .as_ref()
        .and_then(|c| c.matching_axes(sh));
    let vis_rows = |lo: u32, hi: u32| -> u32 {
        if let Some((_, ref r_axis)) = cached_axes {
            return crate::grid::cached_axis_visible_count(ctx, r_axis, lo, hi, "sel_hud_vis_r");
        }
        if sh.hidden_rows.is_empty() && sh.hidden_rows_user.is_empty() {
            return crate::grid::cached_axis_visible_count(ctx, &sh.rows, lo, hi, "sel_hud_vis_r");
        }
        let mut r_axis = sh.rows.clone();
        r_axis.hide_hidden(&sh.hidden_rows);
        r_axis.hide_hidden(&sh.hidden_rows_user);
        crate::grid::cached_axis_visible_count(ctx, &r_axis, lo, hi, "sel_hud_vis_r")
    };
    let vis_cols = |lo: u32, hi: u32| -> u32 {
        if let Some((ref c_axis, _)) = cached_axes {
            return crate::grid::cached_axis_visible_count(ctx, c_axis, lo, hi, "sel_hud_vis_c");
        }
        if sh.hidden_cols.is_empty() {
            return crate::grid::cached_axis_visible_count(ctx, &sh.cols, lo, hi, "sel_hud_vis_c");
        }
        let mut c_axis = sh.cols.clone();
        c_axis.hide_hidden(&sh.hidden_cols);
        crate::grid::cached_axis_visible_count(ctx, &c_axis, lo, hi, "sel_hud_vis_c")
    };
    if let Some(drag) = rd.interaction.header_sel_drag.as_ref() {
        if any_down && drag.deselect.is_none() {
            return Some(if drag.is_row {
                crate::grid::format_name_box_drag_dim(
                    vis_rows(sel_rect.0, sel_rect.2),
                    0,
                    true,
                    false,
                )
            } else {
                crate::grid::format_name_box_drag_dim(
                    0,
                    vis_cols(sel_rect.1, sel_rect.3),
                    false,
                    true,
                )
            });
        }
        return None;
    }
    if !primary_down {
        return None;
    }
    if let Some((dir, rr, cc)) = rd.interaction.fill_drag {
        let (sr1, sc1, sr2, sc2) = expand_single_merge_for_name_box(rd, sel_rect);
        if dir == 0 && (rr > sr2 || rr < sr1) {
            let (r_lo, r_hi) = if rr > sr2 { (sr1, rr) } else { (rr, sr2) };
            return Some(crate::grid::format_name_box_drag_dim(
                vis_rows(r_lo, r_hi),
                vis_cols(sc1, sc2),
                false,
                false,
            ));
        }
        if dir == 1 && (cc > sc2 || cc < sc1) {
            let (c_lo, c_hi) = if cc > sc2 { (sc1, cc) } else { (cc, sc2) };
            return Some(crate::grid::format_name_box_drag_dim(
                vis_rows(sr1, sr2),
                vis_cols(c_lo, c_hi),
                false,
                false,
            ));
        }
        return None;
    }
    if rd.editor.pick_drag != crate::grid::FormulaPickDrag::None
        && let Some((r1, c1, r2, c2)) = rd.editor.pick_rect
    {
        if c1 == 0 && c2 >= sheetcore::sync::MAX_COLS - 1 {
            return Some(crate::grid::format_name_box_drag_dim(
                vis_rows(r1, r2),
                0,
                true,
                false,
            ));
        }
        if r1 == 0 && r2 >= sheetcore::sync::MAX_ROWS - 1 {
            return Some(crate::grid::format_name_box_drag_dim(
                0,
                vis_cols(c1, c2),
                false,
                true,
            ));
        }
        if r2 > r1 || c2 > c1 {
            return Some(crate::grid::format_name_box_drag_dim(
                vis_rows(r1, r2),
                vis_cols(c1, c2),
                false,
                false,
            ));
        }
        return None;
    }
    if rd.interaction.grid_press.is_some()
        && !matches!(
            rd.interaction.grid_press_mode,
            crate::grid::GridPressMode::Hyperlink { .. }
                | crate::grid::GridPressMode::CtrlDeselect { .. }
        )
    {
        let rect = expand_single_merge_for_name_box(rd, sel_rect);
        if rect.2 > rect.0 || rect.3 > rect.1 {
            let same_as_anchor = match rd.interaction.grid_press_mode {
                crate::grid::GridPressMode::Replace { anchor }
                | crate::grid::GridPressMode::CtrlAdd { anchor } => {
                    rect == expand_single_merge_for_name_box(
                        rd,
                        (anchor.0, anchor.1, anchor.0, anchor.1),
                    )
                }
                _ => false,
            };
            if !same_as_anchor {
                return Some(crate::grid::format_name_box_drag_dim(
                    vis_rows(rect.0, rect.2),
                    vis_cols(rect.1, rect.3),
                    false,
                    false,
                ));
            }
        }
    }
    None
}

fn resolve_formula_bar_idle_text(
    host: &mut impl FramePipelineHost,
    r: u32,
    c: u32,
) -> std::sync::Arc<str> {
    let (fb_key, cached) = {
        let rd = host.ctx();
        let sh = rd.wb.sheet(rd.sheet_idx);
        let fb_key = grid_render_cache::FormulaBarKey {
            sheet_id: sh.identity,
            row: r,
            col: c,
            doc_gen: rd.doc_gen,
            wb_epoch: rd.workspace.wb_epoch,
            cells: sh.cell_version().clone(),
            style_rev: sh.display_style_revision(),
            protected: sh.protection.is_some(),
        };
        let hit = match &rd.caches.normal_page_breaks.formula_bar {
            Some((k, text)) if *k == fb_key => Some(text.clone()),
            _ => None,
        };
        (fb_key, hit)
    };
    match cached {
        Some(text) => text,
        None => {
            let fx_hidden = {
                let rd = host.ctx();
                let sh = rd.wb.sheet(rd.sheet_idx);
                // 受保护表上「隐藏公式」的格子：公式栏与编辑框都不给看
                sh.protection.is_some() && rd.wb.styles.get(sh.style_of(r, c)).hidden
            };
            let s = if fx_hidden {
                String::new()
            } else {
                host.format_cell_edit_text(r, c)
            };
            let arc: std::sync::Arc<str> = s.into();
            host.ctx_mut().caches.normal_page_breaks.formula_bar = Some((fb_key, arc.clone()));
            arc
        }
    }
}

const FX_IDLE_GALLEY_CACHE_ID: &str = "fx_idle_expanded_galley_cache";
const FX_IDLE_SCROLL_KEY_ID: &str = "fx_idle_scroll_cell";
const WHEEL_ZOOM_REMAINDER_ID: &str = "wheel_zoom_remainder";

#[derive(Clone)]
struct CachedFxIdleGalley {
    text: std::sync::Arc<str>,
    color: [u8; 4],
    wrap_w_bits: u32,
    ppp_bits: u32,
    fonts_gen: u64,
    font_atlas: grid_render_cache::FontAtlasId,
    galley: std::sync::Arc<egui::Galley>,
}

fn clear_fx_idle_expanded_galley_cache(ctx: &egui::Context) {
    ctx.data_mut(|d| {
        d.remove::<CachedFxIdleGalley>(egui::Id::new(FX_IDLE_GALLEY_CACHE_ID));
    });
}

fn fx_idle_scroll_should_reset(
    ctx: &egui::Context,
    cell_key: (u64, usize, u64, u32, u32),
) -> bool {
    let key_id = egui::Id::new(FX_IDLE_SCROLL_KEY_ID);
    ctx.data_mut(|d| {
        let changed = d.get_temp::<(u64, usize, u64, u32, u32)>(key_id) != Some(cell_key);
        if changed {
            d.insert_temp(key_id, cell_key);
        }
        changed
    })
}

fn clear_fx_idle_scroll_cell(ctx: &egui::Context) {
    ctx.data_mut(|d| {
        d.remove_temp::<(u64, usize, u64, u32, u32)>(egui::Id::new(FX_IDLE_SCROLL_KEY_ID));
    });
}

fn step_wheel_zoom(ctx: &egui::Context, doc_uid: u64, cur_zoom: f32, wheel: f32) -> f32 {
    let wheel_zoom = egui::Id::new(WHEEL_ZOOM_REMAINDER_ID);
    ctx.data_mut(|data| {
        let remainder = data
            .get_temp::<(u64, f32, f32)>(wheel_zoom)
            .filter(|(last_doc, last_zoom, _)| *last_doc == doc_uid && *last_zoom == cur_zoom)
            .map_or(0.0, |(_, _, fraction)| fraction);
        let desired = ((cur_zoom + remainder) * (1.0 + wheel * 0.0015)).clamp(0.1, 4.0);
        let display = (desired * 100.0).round() / 100.0;
        data.insert_temp(wheel_zoom, (doc_uid, display, desired - display));
        display
    })
}

fn clear_wheel_zoom_remainder(ctx: &egui::Context) {
    ctx.data_mut(|d| {
        d.remove_temp::<(u64, f32, f32)>(egui::Id::new(WHEEL_ZOOM_REMAINDER_ID));
    });
}

fn sheet_comment_count(sh: &sheetcore::Sheet) -> usize {
    if sh.threads.is_empty() {
        sh.notes.len()
    } else if sh.notes.is_empty() {
        sh.threads.len()
    } else if sh.threads.len() <= sh.notes.len() {
        let overlap = sh
            .threads
            .keys()
            .filter(|k| sh.notes.contains_key(k))
            .count();
        sh.notes.len().saturating_sub(overlap) + sh.threads.len()
    } else {
        let overlap = sh
            .notes
            .keys()
            .filter(|k| sh.threads.contains_key(k))
            .count();
        sh.threads.len().saturating_sub(overlap) + sh.notes.len()
    }
}

fn layout_fx_idle_expanded_galley(
    ctx: &egui::Context,
    text: &std::sync::Arc<str>,
    color: Color32,
    wrap_width: f32,
) -> std::sync::Arc<egui::Galley> {
    let wrap_w = wrap_width.max(40.0);
    let cache_id = egui::Id::new(FX_IDLE_GALLEY_CACHE_ID);
    if text.is_empty() {
        clear_fx_idle_expanded_galley_cache(ctx);
        let mut job = egui::text::LayoutJob::simple(
            String::new(),
            FontId::proportional(FX_IDLE_FONT_SIZE),
            color,
            wrap_w,
        );
        job.wrap.max_rows = usize::MAX;
        job.wrap.break_anywhere = false;
        job.wrap.overflow_character = None;
        return ctx.fonts(|f| f.layout_job(job));
    }
    let color_key = color.to_array();
    let wrap_w_bits = wrap_w.to_bits();
    let ppp_bits = ctx.pixels_per_point().to_bits();
    let fonts_gen = crate::system_fonts::generation();
    let font_atlas = grid_render_cache::FontAtlasId::current(ctx);
    if let Some(hit) = ctx.data(|d| d.get_temp::<CachedFxIdleGalley>(cache_id))
        && hit.color == color_key
        && hit.wrap_w_bits == wrap_w_bits
        && hit.ppp_bits == ppp_bits
        && hit.fonts_gen == fonts_gen
        && hit.font_atlas == font_atlas
        && (std::sync::Arc::ptr_eq(&hit.text, text) || hit.text.as_ref() == text.as_ref())
    {
        return hit.galley;
    }
    let mut job = egui::text::LayoutJob::simple(
        text.as_ref().to_owned(),
        FontId::proportional(FX_IDLE_FONT_SIZE),
        color,
        wrap_w,
    );
    job.wrap.max_rows = usize::MAX;
    job.wrap.break_anywhere = false;
    job.wrap.overflow_character = None;
    let galley = ctx.fonts(|f| f.layout_job(job));
    ctx.data_mut(|d| {
        d.insert_temp(
            cache_id,
            CachedFxIdleGalley {
                text: text.clone(),
                color: color_key,
                wrap_w_bits,
                ppp_bits,
                fonts_gen,
                font_atlas,
                galley: galley.clone(),
            },
        );
    });
    galley
}

fn layout_fx_grid_preview_galley(
    ctx: &egui::Context,
    ed: &EditState,
    text_color: Color32,
    font: FontId,
    max_width: f32,
    fx_expanded: bool,
) -> std::sync::Arc<egui::Galley> {
    let max_w = if fx_expanded {
        max_width.max(40.0)
    } else {
        max_width.max(1.0)
    };
    let caret_key = ed.buf.starts_with('=').then_some(ed.caret);
    let color_key = text_color.to_array();
    let f_bits = font.size.to_bits();
    let w_bits = max_w.to_bits();
    let ppp_bits = ctx.pixels_per_point().to_bits();
    let fonts_gen = crate::system_fonts::generation();
    let font_atlas = grid_render_cache::FontAtlasId::current(ctx);
    if let Some(hit) = ed.cached_fx_preview_galley.borrow().as_ref()
        && hit.caret == caret_key
        && hit.color == color_key
        && hit.font_size_bits == f_bits
        && hit.max_w_bits == w_bits
        && hit.fx_expanded == fx_expanded
        && hit.ppp_bits == ppp_bits
        && hit.fonts_gen == fonts_gen
        && hit.font_atlas == font_atlas
        && hit.text == ed.buf
    {
        return hit.galley.clone();
    }
    let mut job = formula_layout_job_with_caret(&ed.buf, caret_key, font, text_color);
    job.wrap.max_width = max_w;
    if fx_expanded {
        job.wrap.max_rows = usize::MAX;
        job.wrap.break_anywhere = false;
        job.wrap.overflow_character = None;
    } else {
        job.wrap.max_rows = 1;
        job.wrap.break_anywhere = true;
        job.wrap.overflow_character = Some('…');
    }
    let galley = ctx.fonts(|f| f.layout_job(job));
    *ed.cached_fx_preview_galley.borrow_mut() = Some(crate::CachedFxPreviewGalley {
        text: ed.buf.clone(),
        caret: caret_key,
        color: color_key,
        font_size_bits: f_bits,
        max_w_bits: w_bits,
        fx_expanded,
        ppp_bits,
        fonts_gen,
        font_atlas,
        galley: galley.clone(),
    });
    galley
}

fn measure_fx_edit_wrapped_height(
    ctx: &egui::Context,
    ed: &EditState,
    text_color: Color32,
    wrap_width: f32,
) -> f32 {
    let wrap_w = wrap_width.max(40.0);
    let font = egui::TextStyle::Body.resolve(&ctx.style());
    if ed.spot == EditSpot::Grid {
        return layout_fx_grid_preview_galley(ctx, ed, text_color, font, wrap_w, true)
            .size()
            .y;
    }
    let color_key = text_color.to_array();
    let f_bits = font.size.to_bits();
    let w_bits = wrap_w.to_bits();
    let ppp_bits = ctx.pixels_per_point().to_bits();
    let fonts_gen = crate::system_fonts::generation();
    let font_atlas = grid_render_cache::FontAtlasId::current(ctx);
    if let Some(hit) = ed.cached_galley.borrow().as_ref()
        && hit.color == color_key
        && hit.font_size_bits == f_bits
        && hit.wrap_w_bits == w_bits
        && hit.ppp_bits == ppp_bits
        && hit.fonts_gen == fonts_gen
        && hit.font_atlas == font_atlas
        && hit.text == ed.buf
    {
        return hit.galley.size().y;
    }
    let mut job = rich_edit::text_job(&ed.rich, &ed.buf, None, font, text_color);
    job.wrap.max_width = wrap_w;
    job.wrap.max_rows = usize::MAX;
    job.wrap.break_anywhere = false;
    job.wrap.overflow_character = None;
    ctx.fonts(|f| f.layout_job(job)).size().y
}

fn fx_auto_card_height(content_h: f32, base_expanded_h: f32, max_fx_h: f32) -> f32 {
    (content_h + FX_EXPANDED_VERT_PAD)
        .ceil()
        .max(base_expanded_h)
        .clamp(FX_EXPANDED_MIN_H, max_fx_h)
}

/// 帧阶段 3：Ctrl+滚轮缩放、无边框标题栏、功能区、防火墙提示与编辑栏。
pub(crate) fn update_phase3_top_chrome_and_formula_bar(
    host: &mut impl FramePipelineHost,
    ctx: &egui::Context,
) -> Option<FxGridPreview> {
    // 缩放：Ctrl+滚轮
    let (ctrl, wheel) = ctx.input(|i| (i.modifiers.command, i.raw_scroll_delta.y));
    // epaint keys font families by exact point size. Use the status bar's
    // whole-percent precision while accumulating high-resolution wheel motion.
    if ctrl && wheel.abs() > 0.5 && {
        let r = host.ctx_mut();
        r.workspace.has_open_workbook && !r.workspace.show_start
            && !r.app.backstage && !r.chrome.dialog_modal
            && !r.chrome.palette_open && !r.chrome.file_menu_open
            && r.interaction.ctx_menu.is_none() && r.dialogs.data.filter_popup.is_none()
            && !ctx.memory(|m| m.any_popup_open())
            && !ui_kit::is_dialog_blocking(ctx)
    } {
        let (doc_uid, cur_zoom) = {
            let r = host.ctx();
            (r.doc_uid, r.doc.view.zoom)
        };
        let zoom = step_wheel_zoom(ctx, doc_uid, cur_zoom, wheel);
        host.ctx_mut().caches.normal_page_breaks.wheel_zoom_until =
            Some(Instant::now() + Duration::from_millis(90));
        ctx.request_repaint_after(Duration::from_millis(95));
        host.set_zoom(zoom);
    }

    // 无边框窗口：边缘缩放 + WPS 第 1 排（38px 标题栏整合文档标签）+ 轻量「文件」下拉菜单
    host.window_resize_edges(ctx);
    host.draw_wps_title_bar(ctx);
    host.draw_file_menu(ctx);

    // ---- WPS 第 2 排：文件▾ | 自动保存 | QAT | 功能区页签 | 右侧 批注/共享/折叠 ^/v ----
    if !host.ctx().workspace.show_start {
        let ribbon_pal = theme::palette();
        let ribbon_dark = ribbon_pal.theme.is_dark();
        let compact_ribbon = host.ctx().app.prefs.compact_ribbon;
        // 矮屏只压缩留白。完整分组含三行命令与组名共 102pt，启动器下沿为 103pt。
        let short_window = ctx.screen_rect().height() <= 640.0;
        let (card_top, card_bottom) = if short_window { (1, 2) } else { (3, 6) };
        let ribbon_body_h = if compact_ribbon {
            crate::tokens::surface::COMPACT_RIBBON_H
        } else if short_window {
            104.0
        } else {
            ui_kit::RIBBON_BODY_H
        };
        let panel_h = if host.ctx().chrome.ribbon_collapsed {
            ui_kit::TAB_H + 6.0
        } else {
            2.0 + ui_kit::TAB_H + f32::from(card_top + card_bottom) + ribbon_body_h
        };
        egui::TopBottomPanel::top("ribbon")
            .show_separator_line(false)
            .exact_height(panel_h)
            .frame(egui::Frame::NONE.fill(ribbon_pal.page_bg))
            .show(ctx, |ui| {
                if host.ctx_mut().dialogs.picking_dialog_range() {
                    ui.disable();
                }
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                let full = ui.max_rect();
                let tab_row = Rect::from_min_max(
                    egui::pos2(full.left() + 10.0, full.top() + 2.0),
                    egui::pos2(full.right() - 10.0, full.top() + 2.0 + ui_kit::TAB_H),
                );
                let mut tab_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(tab_row)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                host.draw_ribbon_tab_file(&mut tab_ui);
                tab_ui.add_space(6.0);
                let (sep_f, _) = tab_ui.allocate_exact_size(Vec2::new(1.0, 14.0), Sense::hover());
                tab_ui.painter().rect_filled(sep_f, 0.0, ribbon_pal.card_border);
                tab_ui.add_space(8.0);
                // 自动保存开关 + QAT（保存/撤销/重做）移入第 2 排
                let en = crate::i18n::is_en();
                let narrow = full.width() < if en { 1280.0 } else { 1080.0 };
                let delegated = host.is_delegated_collab_client();
                let (collab_save_status, shared_room, normal_autosave_on, autorecover_on, has_local_copy) = {
                    let r = host.ctx();
                    let status = crate::collab_session::compute_collab_save_status(
                        r.doc_uid,
                        r.doc_gen,
                        r.wb,
                        r.net.as_ref(),
                        r.tasks,
                        &r.doc.collab,
                    );
                    // Keep a room override local to that workbook even after the last guest leaves.
                    let sh = r.net.as_ref().is_some_and(|n| {
                        if n.hosting {
                            n.has_shared_autosave() || r.doc.collab.peers_list.len() > 1 || r.tasks.shared_autosave.is_some()
                        } else {
                            n.is_live() && r.doc.collab.joined_doc && !r.doc.collab.in_snapshot
                                && !r.doc.collab.room_lost && n.supports_room_autosave()
                        }
                    });
                    let on = if sh {
                        r.net.as_ref().and_then(Net::room_autosave)
                            .or(r.tasks.shared_autosave).unwrap_or(r.app.autosave)
                    } else { r.app.autosave };
                    let ar = r.app.prefs.autorecover;
                    (status, sh, on, ar, !delegated && r.wb.path.is_some())
                };
                let (as_mode, as_label, label_color, pill_on, hover_tip): (
                    AutoSaveUiMode,
                    &str,
                    Color32,
                    bool,
                    String,
                ) = {
                    use crate::collab_session::CollabSaveStatus;
                    if !shared_room && (delegated
                        || matches!(
                            collab_save_status,
                            CollabSaveStatus::GuestDisconnected { .. }
                                | CollabSaveStatus::GuestSyncing
                                | CollabSaveStatus::GuestSyncedUnsyncedLocal
                                | CollabSaveStatus::GuestSyncedWaitingHostSave { .. }
                                | CollabSaveStatus::GuestSyncedHostSaved { .. }
                        ))
                    {
                        (
                            AutoSaveUiMode::AwaitingRoom,
                            crate::i18n::pick("暂不可用", "Unavailable"),
                            ribbon_pal.text_weak,
                            false,
                            String::new(),
                        )
                    } else {
                        match &collab_save_status {
                            CollabSaveStatus::BlockedByForeignHost {
                                user,
                                host: host_addr,
                                firewalled,
                                ..
                            } => {
                                let who_host = format_foreign_host_identity(user, host_addr, en);
                                let lbl = if narrow {
                                    crate::i18n::pick("已暂停", "Paused")
                                } else {
                                    crate::i18n::pick("已暂停（他人主持）", "Paused (Hosted)")
                                };
                                let tip = if en {
                                    if *firewalled {
                                        format!(
                                            "{who_host} is hosting this file (connection may be blocked by firewall). AutoSave is paused to prevent overwriting the original file. Click to open the Share panel to reconnect or save a copy."
                                        )
                                    } else {
                                        format!(
                                            "{who_host} is hosting this file. AutoSave is paused to prevent overwriting the original file. Click to open the Share panel to join or save a copy."
                                        )
                                    }
                                } else if *firewalled {
                                    format!(
                                        "{who_host}正在主持此文件（连接可能被防火墙拦截），自动保存已暂停以防覆盖原文件，点击打开协作面板重连或另存副本"
                                    )
                                } else {
                                    format!(
                                        "{who_host}正在主持此文件，自动保存已暂停以防覆盖原文件，点击打开协作面板加入或另存副本"
                                    )
                                };
                                (
                                    AutoSaveUiMode::PausedWarning,
                                    lbl,
                                    ribbon_pal.warn_fg,
                                    false,
                                    tip,
                                )
                            }
                            CollabSaveStatus::DetachedSharedSource { .. } => {
                                let lbl = if narrow {
                                    crate::i18n::pick("已暂停", "Paused")
                                } else {
                                    crate::i18n::pick("已暂停（待重连）", "Paused (Detached)")
                                };
                                let tip = crate::i18n::pick(
                                    "当前文档已脱离协作会话，自动保存已暂停以防覆盖原文件。点击打开协作面板重连或另存副本。",
                                    "This workbook is detached from the collaboration session. AutoSave is paused to prevent overwriting. Click to open the Share panel to reconnect or save a copy.",
                                )
                                .to_string();
                                (
                                    AutoSaveUiMode::PausedWarning,
                                    lbl,
                                    ribbon_pal.warn_fg,
                                    false,
                                    tip,
                                )
                            }
                            CollabSaveStatus::Discovering => (
                                AutoSaveUiMode::Discovering,
                                crate::i18n::pick("检测协作中…", "Checking…"),
                                ribbon_pal.text_weak,
                                false,
                                crate::i18n::pick(
                                    "正在检测局域网协作会话，检测完成前暂不触发自动保存。",
                                    "Checking for an active LAN collaboration session before enabling AutoSave.",
                                )
                                .to_string(),
                            ),
                            _ => (
                                AutoSaveUiMode::NormalToggle,
                                crate::i18n::pick("自动保存", "AutoSave"),
                                ribbon_pal.text,
                                normal_autosave_on,
                                String::new(), // Build the detailed explanation only on hover.
                            ),
                        }
                    }
                };
                // 保留保存方式的名称，给后方可折叠的页签分配剩余空间。
                let as_interactive = matches!(
                    as_mode,
                    AutoSaveUiMode::NormalToggle | AutoSaveUiMode::PausedWarning
                );
                let awaiting_room = as_mode == AutoSaveUiMode::AwaitingRoom;
                let label = tab_ui.painter().layout_no_wrap(
                    as_label.to_owned(), FontId::proportional(11.0), label_color,
                );
                let (as_r, as_resp) = tab_ui.allocate_exact_size(
                    Vec2::new(34.0 + label.size().x.ceil(), 20.0),
                    if as_interactive { Sense::click() } else { Sense::hover() },
                );
                ui_kit::a11y_name(
                    &as_resp,
                    as_label,
                    as_interactive,
                    as_interactive.then_some(pill_on),
                );
                if as_mode == AutoSaveUiMode::PausedWarning && as_resp.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let as_pill = Rect::from_min_size(
                    egui::pos2(as_r.left(), as_r.center().y - 8.0),
                    Vec2::new(28.0, 16.0),
                );
                let on_t = ui_kit::anim_toggle(ctx, as_resp.id.with("autosave_on"), pill_on);
                let hov_t = ui_kit::anim_hover(
                    ctx,
                    as_resp.id.with("autosave_hov"),
                    as_resp.hovered() && as_interactive,
                );
                let (track_col, off_stroke_col, knob_col) = if as_mode == AutoSaveUiMode::PausedWarning
                {
                    let bg = ui_kit::lerp_color(
                        ribbon_pal.warn_bg,
                        ribbon_pal.warn_fg.gamma_multiply(0.22),
                        hov_t,
                    );
                    (bg, ribbon_pal.warn_border(), ribbon_pal.warn_fg)
                } else {
                    let off_idle = if ribbon_dark {
                        ribbon_pal.hover
                    } else {
                        Color32::from_rgb(184, 196, 212)
                    };
                    let off_hov = if ribbon_dark {
                        ribbon_pal.pressed
                    } else {
                        Color32::from_rgb(156, 171, 192)
                    };
                    let off_col = ui_kit::lerp_color(off_idle, off_hov, hov_t);
                    let on_col = if awaiting_room {
                        ribbon_pal.text_muted
                    } else {
                        ui_kit::lerp_color(ribbon_pal.accent, ribbon_pal.accent_hover, hov_t)
                    };
                    let off_stroke = if ribbon_pal.theme == theme::AppTheme::HighContrast {
                        ribbon_pal.card_border
                    } else {
                        ui_kit::lerp_color(ribbon_pal.card_border, ribbon_pal.text_weak, 0.35)
                    };
                    let knob = if pill_on && ribbon_pal.theme == theme::AppTheme::HighContrast {
                        Color32::BLACK
                    } else {
                        Color32::WHITE
                    };
                    (ui_kit::lerp_color(off_col, on_col, on_t), off_stroke, knob)
                };
                tab_ui.painter().rect_filled(as_pill, 8.0, track_col);
                if !pill_on {
                    tab_ui.painter().rect_stroke(
                        as_pill,
                        8.0,
                        Stroke::new(1.0_f32, off_stroke_col),
                        egui::StrokeKind::Inside,
                    );
                }
                let kx = egui::lerp((as_pill.left() + 8.0)..=(as_pill.right() - 8.0), on_t);
                tab_ui
                    .painter()
                    .circle_filled(egui::pos2(kx, as_pill.center().y), 5.5, knob_col);
                tab_ui.painter().galley(
                    egui::pos2(as_pill.right() + 5.0, as_r.center().y - label.size().y * 0.5),
                    label,
                    label_color,
                );
                let as_resp = if as_mode == AutoSaveUiMode::NormalToggle {
                    as_resp.on_hover_ui(|ui| {
                        ui.set_max_width(ui.spacing().tooltip_width);
                        let r = host.ctx();
                        let tr = crate::i18n::pick;
                        if r.wb.path.is_none() && !r.net.as_ref().is_some_and(|n| !n.hosting) {
                            ui.strong(tr("此工作簿需先按 Ctrl+S 选择保存位置。", "Press Ctrl+S to choose a location for this workbook first."));
                        } else if r.wb.document_signature_source.is_some()
                            || r.wb.file_sharing.as_ref().is_some_and(|f| f.requires_password())
                            || r.tasks.autosave_paused_for_format.is_some()
                            || r.tasks.autosave_missing_pictures_told
                        {
                            ui.strong(tr("当前文件暂时无法自动写回。", "AutoSave cannot write this file right now."));
                        } else if r.tasks.saving.is_some() {
                            ui.strong(tr("此工作簿正在保存，关闭开关不会中断本次保存。", "Saving this workbook. Turning off AutoSave won’t cancel this save."));
                        }
                        ui.label(normal_autosave_toggle_tooltip(shared_room, normal_autosave_on, autorecover_on));
                        if shared_room && has_local_copy && r.net.as_ref().is_some_and(|n| !n.hosting) {
                            ui.label(tr("独立本地文件仍按本机偏好保存。", "Your separate local file follows this device's preferences."));
                        }
                    })
                } else if awaiting_room {
                    as_resp.on_hover_ui(|ui| {
                        ui.set_max_width(ui.spacing().tooltip_width);
                        if !matches!(collab_save_status, crate::collab_session::CollabSaveStatus::GuestDisconnected { .. }) {
                            ui.label(crate::i18n::pick(
                                "尚未收到自动保存状态。请等待同步完成，旧版协作端需更新后才能同步开关。",
                                "Waiting for AutoSave status. Older clients need an update to sync this switch.",
                            ));
                        }
                        ui.label(guest_save_tooltip(&collab_save_status, has_local_copy));
                    })
                } else {
                    as_resp.on_hover_text(hover_tip)
                };
                if as_resp.clicked() {
                    match as_mode {
                        AutoSaveUiMode::PausedWarning => {
                            host.ctx_mut().dialogs.collab_chart_app.members_open = true;
                        }
                        AutoSaveUiMode::NormalToggle => {
                            let st = host.ctx_mut();
                            if shared_room {
                                let sent = st.net.as_ref().is_some_and(|n| n.set_room_autosave(!pill_on));
                                if !sent {
                                    *st.status = crate::i18n::pick("未能同步自动保存开关，请检查协作连接", "Could not sync AutoSave. Check the connection.").into();
                                } else if let Some(n) = st.net.as_ref().filter(|n| n.hosting) {
                                    st.tasks.shared_autosave = n.room_autosave();
                                    *st.status = if !pill_on {
                                        crate::i18n::pick("此共享工作簿已开启自动保存", "AutoSave on for this shared workbook.")
                                    } else {
                                        crate::i18n::pick("此共享工作簿已关闭自动保存，按 Ctrl+S 保存", "AutoSave off for this shared workbook. Press Ctrl+S to save.")
                                    }.into();
                                }
                            } else {
                                st.tasks.shared_autosave = None;
                                st.app.autosave = !pill_on;
                                st.app.prefs.autosave = st.app.autosave;
                                st.app.prefs.save();
                                sync_autosave_defaults(st.workspace, st.net.as_ref(), st.tasks, st.app.autosave);
                                *st.status = if st.app.autosave {
                                    crate::i18n::pick("已开启自动保存，适用的工作簿将在后台写回原文件", "AutoSave on. Eligible workbooks will be saved in the background.")
                                } else {
                                    crate::i18n::pick("已关闭自动保存，按 Ctrl+S 保存", "AutoSave off. Press Ctrl+S to save.")
                                }.into();
                            }
                        }
                        AutoSaveUiMode::AwaitingRoom | AutoSaveUiMode::Discovering => {}
                    }
                }
                tab_ui.add_space(6.0);
                for (i, (icon, action, qname)) in [
                    (Icon::Save, "FileSave", crate::i18n::pick("保存", "Save")),
                    (Icon::Undo, "Undo", crate::i18n::pick("撤销", "Undo")),
                    (Icon::Redo, "Redo", crate::i18n::pick("重做", "Redo")),
                ]
                .iter()
                .enumerate()
                {
                    if i > 0 {
                        tab_ui.add_space(2.0);
                    }
                    let on = host.command_enabled(action);
                    let (b, resp) = tab_ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
                    ui_kit::a11y_name(&resp, qname, on, None);
                    let q_hov =
                        ui_kit::anim_hover(ctx, resp.id.with("qat_hov"), resp.hovered() && on);
                    let q_bg = if resp.is_pointer_button_down_on() && on {
                        ribbon_pal.pressed
                    } else {
                        ui_kit::lerp_color(Color32::TRANSPARENT, ribbon_pal.hover_on_page, q_hov)
                    };
                    if q_bg != Color32::TRANSPARENT {
                        tab_ui.painter().rect_filled(b, 4.0, q_bg);
                    }
                    let col = if on {
                        ribbon_pal.text
                    } else {
                        ribbon_pal.text_muted
                    };
                    ui_icons::draw_excel(tab_ui.painter(), b.shrink(4.0), *icon, col, on);
                    let tip = crate::command::by_action(action)
                        .map(|c| c.tip())
                        .unwrap_or_default();
                    if ui_kit::on_hover_command_tip(resp, &tip).clicked() && on {
                        host.ctx_mut().chrome.undo_history_popup = None;
                        host.command_exec(action, ctx);
                    }
                    if *action == "Undo" || *action == "Redo" {
                        let is_undo = *action == "Undo";
                        let (db, dresp) =
                            tab_ui.allocate_exact_size(Vec2::new(12.0, 24.0), Sense::click());
                        let d_hov = ui_kit::anim_hover(
                            ctx,
                            dresp.id.with("qat_d_hov"),
                            dresp.hovered() && on,
                        );
                        let d_bg = ui_kit::lerp_color(
                            Color32::TRANSPARENT,
                            ribbon_pal.hover_on_page,
                            d_hov,
                        );
                        if d_bg != Color32::TRANSPARENT {
                            tab_ui.painter().rect_filled(db, 3.0, d_bg);
                        }
                        ui_kit::caret(
                            &mut tab_ui,
                            db.center(),
                            if on {
                                ribbon_pal.text_weak
                            } else {
                                ribbon_pal.text_muted
                            },
                        );
                        let htip = if is_undo {
                            crate::i18n::pick("撤销历史列表", "Undo history")
                        } else {
                            crate::i18n::pick("重做历史列表", "Redo history")
                        };
                        if dresp.on_hover_text(htip).clicked() && on {
                            let next = (is_undo, egui::pos2(b.left(), b.bottom() + 2.0));
                            let st = host.ctx_mut();
                            if st.chrome.undo_history_popup.is_some_and(|(u, _)| u == is_undo) {
                                st.chrome.undo_history_popup = None;
                            } else {
                                st.chrome.undo_history_popup = Some(next);
                            }
                        }
                    }
                }
                tab_ui.add_space(6.0);
                let (sep_r, _) = tab_ui.allocate_exact_size(Vec2::new(1.0, 14.0), Sense::hover());
                tab_ui.painter().rect_filled(sep_r, 0.0, ribbon_pal.card_border);
                tab_ui.add_space(6.0);

                let tab_start = tab_ui.cursor().min.x;
                let actions = tab_ui.scope_builder(
                    egui::UiBuilder::new()
                        .id_salt("ribbon_actions")
                        .max_rect(tab_row)
                        .layout(egui::Layout::right_to_left(egui::Align::Center)),
                    |ui| {
                        ui.add_space(4.0);
                        // 显式折叠 / 展开功能区按钮 (^ / v)
                        let collapsed = host.ctx().chrome.ribbon_collapsed;
                        let (cb, cresp) = ui.allocate_exact_size(
                            Vec2::splat(crate::tokens::size::BTN_H),
                            Sense::click(),
                        );
                        ui_kit::a11y_name(
                            &cresp,
                            if collapsed {
                                crate::i18n::pick("展开功能区", "Expand Ribbon")
                            } else {
                                crate::i18n::pick("折叠功能区", "Collapse Ribbon")
                            },
                            true,
                            Some(!collapsed),
                        );
                        let c_hov = ui_kit::anim_hover(ctx, cresp.id.with("col_hov"), cresp.hovered());
                        let c_bg = if cresp.is_pointer_button_down_on() {
                            ribbon_pal.pressed
                        } else {
                            ui_kit::lerp_color(Color32::TRANSPARENT, ribbon_pal.hover_on_page, c_hov)
                        };
                        if c_bg != Color32::TRANSPARENT {
                            ui.painter().rect_filled(cb, crate::tokens::radius::PILL, c_bg);
                        }
                        let cc = cb.center();
                        let st = Stroke::new(
                            1.25_f32,
                            ui_kit::lerp_color(ribbon_pal.text_weak, ribbon_pal.text, c_hov),
                        );
                        if collapsed {
                            ui.painter().line_segment(
                                [egui::pos2(cc.x - 4.0, cc.y - 2.0), egui::pos2(cc.x, cc.y + 2.5)],
                                st,
                            );
                            ui.painter().line_segment(
                                [egui::pos2(cc.x, cc.y + 2.5), egui::pos2(cc.x + 4.0, cc.y - 2.0)],
                                st,
                            );
                        } else {
                            ui.painter().line_segment(
                                [egui::pos2(cc.x - 4.0, cc.y + 2.0), egui::pos2(cc.x, cc.y - 2.5)],
                                st,
                            );
                            ui.painter().line_segment(
                                [egui::pos2(cc.x, cc.y - 2.5), egui::pos2(cc.x + 4.0, cc.y + 2.0)],
                                st,
                            );
                        }
                        ui_kit::focus_ring(ui, &cresp, cb, crate::tokens::radius::PILL);
                        if cresp
                            .on_hover_text(if collapsed {
                                crate::i18n::pick("展开功能区", "Expand Ribbon")
                            } else {
                                crate::i18n::pick("收起功能区（双击页签也可切换）", "Collapse Ribbon (or double-click a tab)")
                            })
                            .clicked()
                        {
                            let st = host.ctx_mut();
                            st.chrome.ribbon_collapsed = !st.chrome.ribbon_collapsed;
                            st.chrome.ribbon_popup = None;
                            st.chrome.ribbon_sub = None;
                            ctx.request_discard("ribbon_collapse");
                        }
                        use crate::ribbon::ui::RibbonDisplay;
                        let gap = if narrow { 3.0 } else { crate::tokens::space::M };
                        ui.add_space(gap);
                        if let Some(mode) = crate::ribbon::ui::display_menu(ui, collapsed, compact_ribbon, narrow) {
                            let st = host.ctx_mut();
                            st.chrome.ribbon_collapsed = mode == RibbonDisplay::TabsOnly;
                            if !st.chrome.ribbon_collapsed {
                                let single_line = mode == RibbonDisplay::SingleLine;
                                if st.app.prefs.compact_ribbon != single_line {
                                    st.app.prefs.compact_ribbon = single_line;
                                    st.app.prefs.save();
                                }
                            }
                            st.chrome.ribbon_popup = None;
                            st.chrome.ribbon_sub = None;
                            ctx.request_discard("ribbon_display_mode");
                        }
                        ui.add_space(gap);
                        let (sep_right, _) =
                            ui.allocate_exact_size(Vec2::new(1.0, 14.0), Sense::hover());
                        ui.painter()
                            .rect_filled(sep_right, 0.0, ribbon_pal.chrome_separator());
                        ui.add_space(gap);
                        // 窄窗先收起辅助按钮的文字，保留工具提示、批注计数和可访问名称。
                        // 协作中与断线警告仍显示完整状态。
                        let action = |ui: &mut egui::Ui, id, label: &str, style, tip: &str| {
                            let resp = ui_kit::top_bar_action_pill(
                                ui, id, if narrow { "" } else { label }, style, tip,
                            );
                            if narrow {
                                let active = match style {
                                    ui_kit::TopBarPillStyle::AiBrand { active }
                                    | ui_kit::TopBarPillStyle::CommentGhost { active, .. } => active,
                                    ui_kit::TopBarPillStyle::ShareIdle { open }
                                    | ui_kit::TopBarPillStyle::ShareLive { open, .. }
                                    | ui_kit::TopBarPillStyle::ShareAlert { open } => open,
                                };
                                ui_kit::a11y_name(&resp, label, ui.is_enabled(), Some(active));
                            }
                            resp
                        };
                        let (comments_open, comment_count) = {
                            let r = host.ctx();
                            let open = r.app.is_non_ai_sidebar_open(RightSidebarSlot::Comments)
                                && ui_kit::workspace_panels::visible(ctx, r.doc_uid, false);
                            let cnt = r.wb.sheets.get(r.sheet_idx).map_or(0, sheet_comment_count);
                            (open, cnt)
                        };
                        if action(
                            ui,
                            "top_comments",
                            crate::i18n::pick("批注", "Comments"),
                            ui_kit::TopBarPillStyle::CommentGhost {
                                active: comments_open,
                                count: comment_count,
                            },
                            crate::i18n::pick(
                                "打开/关闭批注管理面板（Shift+F2 直接编辑当前格批注）",
                                "Toggle Comments panel (Shift+F2 to edit active cell comment)",
                            ),
                        )
                        .clicked()
                        {
                            host.toggle_comments_panel(ctx);
                        }
                        ui.add_space(gap);
                        let ai_open = host.ctx().ai.open
                            && ui_kit::workspace_panels::visible(ctx, host.ctx().doc_uid, true);
                        if action(
                            ui,
                            "top_ai",
                            crate::i18n::pick("AI 助手", "AI Assistant"),
                            ui_kit::TopBarPillStyle::AiBrand { active: ai_open },
                            crate::i18n::pick(
                                "打开内置 AI 助手（Ctrl+Shift+A）",
                                "Open built-in AI Assistant (Ctrl+Shift+A)",
                            ),
                        )
                        .clicked()
                        {
                            host.toggle_ai_from_ui(ctx);
                        }
                        ui.add_space(gap);
                        let members_open = host.ctx_mut().dialogs.collab_chart_app.members_open;
                        let net_state = {
                            let r = host.ctx();
                            r.net.as_ref().map(|net| {
                                (
                                    net.is_live() && !r.doc.collab.room_lost,
                                    net.hosting,
                                    r.doc.collab.peers_list.len().max(1),
                                    r.doc.collab.room_lost,
                                )
                            })
                        };
                        if let Some((live, hosting, peer_count, room_lost)) = net_state {
                            if live {
                                let live_label = if hosting {
                                    crate::i18n::pick("共享中", "Sharing")
                                } else {
                                    crate::i18n::pick("协作中", "Collab")
                                };
                                if ui_kit::top_bar_action_pill(
                                    ui,
                                    "top_share_live",
                                    live_label,
                                    ui_kit::TopBarPillStyle::ShareLive {
                                        open: members_open,
                                        peers: peer_count,
                                    },
                                    if hosting {
                                        crate::i18n::pick(
                                            "正在共享当前表格（仅此文件，不共享本地文件夹）；点击复制邀请或管理成员",
                                            "Sharing this workbook on LAN (file only, not local folders). Click to copy invite or manage peers.",
                                        )
                                    } else {
                                        crate::i18n::pick(
                                            "已接入实时协作；点击查看在线成员、锁定单元格与连接状态",
                                            "Connected to live collaboration. Click to view online peers and status.",
                                        )
                                    },
                                )
                                .clicked()
                                {
                                    let st = host.ctx_mut();
                                    st.dialogs.collab_chart_app.members_open =
                                        !st.dialogs.collab_chart_app.members_open;
                                }
                            } else if ui_kit::top_bar_action_pill(
                                ui,
                                "top_share_alert",
                                if room_lost {
                                    crate::i18n::pick("协作已断开", "Disconnected")
                                } else {
                                    crate::i18n::pick("连接中断", "Reconnecting")
                                },
                                ui_kit::TopBarPillStyle::ShareAlert { open: members_open },
                                disconnected_share_hint(
                                    &collab_save_status,
                                    host.ctx().wb.dirty,
                                ),
                            )
                            .clicked()
                            {
                                host.ctx_mut().dialogs.collab_chart_app.members_open = true;
                            }
                        } else {
                            use crate::collab_session::CollabSaveStatus;
                            match &collab_save_status {
                                CollabSaveStatus::BlockedByForeignHost {
                                    user,
                                    host: host_addr,
                                    firewalled,
                                    ..
                                } => {
                                    let short_user = truncate_collab_user_label(user, 10);
                                    let pill_label = if short_user.is_empty() {
                                        crate::i18n::pick("他人主持中", "Hosted elsewhere")
                                            .to_string()
                                    } else if en {
                                        format!("{short_user} hosting")
                                    } else {
                                        format!("{short_user} 主持中")
                                    };
                                    let who_host =
                                        format_foreign_host_identity(user, host_addr, en);
                                    let pill_tip = if en {
                                        if *firewalled {
                                            format!(
                                                "{who_host} is hosting this file, but a firewall may be blocking direct connection. Click to open the Share panel to retry or save a copy."
                                            )
                                        } else {
                                            format!(
                                                "{who_host} is hosting this file. Click to open the Share panel to join collaboration or save a local copy."
                                            )
                                        }
                                    } else if *firewalled {
                                        format!(
                                            "{who_host} 正在主持此文件，但防火墙可能拦截了连接。点击打开协作面板提醒主持人放行、重连或另存副本"
                                        )
                                    } else {
                                        format!(
                                            "{who_host} 正在主持此文件。点击打开协作面板加入协作或另存本地副本"
                                        )
                                    };
                                    if ui_kit::top_bar_action_pill(
                                        ui,
                                        "top_share_alert",
                                        &pill_label,
                                        ui_kit::TopBarPillStyle::ShareAlert { open: members_open },
                                        &pill_tip,
                                    )
                                    .clicked()
                                    {
                                        host.ctx_mut().dialogs.collab_chart_app.members_open = true;
                                    }
                                }
                                CollabSaveStatus::DetachedSharedSource { .. } => {
                                    if ui_kit::top_bar_action_pill(
                                        ui,
                                        "top_share_alert",
                                        crate::i18n::pick("协作已脱离", "Detached"),
                                        ui_kit::TopBarPillStyle::ShareAlert { open: members_open },
                                        crate::i18n::pick(
                                            "当前文档已脱离协作会话，原文件直写已暂停。点击打开协作面板重连或另存副本",
                                            "This workbook is detached from the collaboration session; direct overwrite is paused. Click to open the Share panel to reconnect or save a copy.",
                                        ),
                                    )
                                    .clicked()
                                    {
                                        host.ctx_mut().dialogs.collab_chart_app.members_open = true;
                                    }
                                }
                                CollabSaveStatus::GuestDisconnected { .. } => {
                                    if ui_kit::top_bar_action_pill(
                                        ui,
                                        "top_share_alert",
                                        crate::i18n::pick("协作已断开", "Disconnected"),
                                        ui_kit::TopBarPillStyle::ShareAlert { open: members_open },
                                        disconnected_share_hint(
                                            &collab_save_status,
                                            host.ctx().wb.dirty,
                                        ),
                                    )
                                    .clicked()
                                    {
                                        host.ctx_mut().dialogs.collab_chart_app.members_open = true;
                                    }
                                }
                                CollabSaveStatus::Discovering => {
                                    if action(
                                        ui,
                                        "top_share_idle",
                                        crate::i18n::pick("检测协作…", "Checking…"),
                                        ui_kit::TopBarPillStyle::ShareIdle { open: members_open },
                                        crate::i18n::pick(
                                            "正在检测局域网中是否已有同事共享此文件…",
                                            "Checking LAN for an active shared session for this workbook…",
                                        ),
                                    )
                                    .clicked()
                                    {
                                        let st = host.ctx_mut();
                                        st.dialogs.collab_chart_app.members_open =
                                            !st.dialogs.collab_chart_app.members_open;
                                    }
                                }
                                _ => {
                                    if action(
                                        ui,
                                        "top_share_idle",
                                        crate::i18n::pick("共享", "Share"),
                                        ui_kit::TopBarPillStyle::ShareIdle { open: members_open },
                                        crate::i18n::pick(
                                            "仅共享当前这一个表格到局域网（不共享文件夹，一键发邀请给其他用户实时协作）",
                                            "Share this workbook over LAN for real-time collaboration (single file only).",
                                        ),
                                    )
                                    .clicked()
                                    {
                                        let st = host.ctx_mut();
                                        st.dialogs.collab_chart_app.members_open =
                                            !st.dialogs.collab_chart_app.members_open;
                                    }
                                }
                            }
                        }
                        if host.ctx().wb.has_vba {
                            ui.add_space(gap);
                            let macro_warning = crate::i18n::pick(
                                "含宏（保留不执行）",
                                "Macros preserved (disabled)",
                            );
                            ui.label(
                                egui::RichText::new(if narrow {
                                    crate::i18n::pick("含宏", "VBA")
                                } else {
                                    macro_warning
                                })
                                .size(11.0)
                                .color(ribbon_pal.warn_fg),
                            ).on_hover_text(macro_warning);
                        }
                    },
                );
                let tab_end = (actions.response.rect.left() - 4.0).max(tab_start);
                let mut tabs = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("ribbon_tabs")
                        .max_rect(Rect::from_min_max(
                            egui::pos2(tab_start, tab_row.top()),
                            egui::pos2(tab_end, tab_row.bottom()),
                        ))
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                host.draw_ribbon_tabs(&mut tabs);
                ui.allocate_rect(
                    Rect::from_min_max(full.min, egui::pos2(full.right(), tab_row.bottom())),
                    Sense::hover(),
                );
                if !host.ctx().chrome.ribbon_collapsed {
                    let ribbon_shadow = ui_kit::surface_shadow(
                        ribbon_pal,
                        8,
                        2,
                        if ribbon_dark { 0.6 } else { 0.45 },
                    );
                    let ribbon_card = egui::Frame::NONE
                        .fill(ribbon_pal.ribbon_bg)
                        .stroke(Stroke::new(1.0_f32, ribbon_pal.chrome_separator()))
                        .corner_radius(8.0)
                        .shadow(ribbon_shadow)
                        .outer_margin(egui::Margin {
                            left: 8,
                            right: 8,
                            top: card_top,
                            bottom: card_bottom,
                        })
                        .show(ui, |ui| {
                            let avail = ui.max_rect();
                            let card = Rect::from_min_size(
                                avail.min,
                                Vec2::new(avail.width(), ribbon_body_h),
                            );
                            if compact_ribbon {
                                let mut body_ui = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(card)
                                        .layout(egui::Layout::top_down(egui::Align::Min)),
                                );
                                body_ui.set_clip_rect(card);
                                host.draw_compact_ribbon_bar(&mut body_ui);
                            } else {
                                let body_rect = Rect::from_min_max(
                                    egui::pos2(card.left() + 8.0, card.top()),
                                    egui::pos2(card.right() - 8.0, card.bottom()),
                                );
                                let mut body_ui = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(body_rect)
                                        .layout(egui::Layout::top_down(egui::Align::Min)),
                                );
                                body_ui.set_clip_rect(body_rect);
                                let scroll_step_id = egui::Id::new("ribbon_hscroll_target");
                                let pending_x = ctx.data_mut(|d| d.remove_temp::<f32>(scroll_step_id));
                                let mut sa = egui::ScrollArea::horizontal()
                                    .id_salt("ribbon_scroll")
                                    .auto_shrink([false, false])
                                    .max_height(ribbon_body_h)
                                    .scroll_bar_visibility(
                                        egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                                    );
                                if let Some(tx) = pending_x {
                                    sa = sa.horizontal_scroll_offset(tx.max(0.0));
                                }
                                let scroll_out = sa.show(&mut body_ui, |ui| {
                                    ui.set_height(ribbon_body_h);
                                    ui.horizontal_top(|ui| {
                                        ui.add_space(10.0);
                                        host.draw_ribbon_body(ui);
                                    });
                                });
                                let max_scroll = (scroll_out.content_size.x - scroll_out.inner_rect.width()).max(0.0);
                                if max_scroll > 4.0 {
                                    let pal = theme::palette();
                                    let off_x = scroll_out.state.offset.x;
                                    let can_left = off_x > 1.5;
                                    let can_right = off_x < max_scroll - 1.5;
                                    let btn_w = 20.0_f32;
                                    let btn_h = (ribbon_body_h - 16.0).clamp(24.0, 40.0);
                                    let edge_bg = pal.ribbon_bg;
                                    let is_hc = pal.theme == theme::AppTheme::HighContrast;
                                    if can_left {
                                        let fade_r = Rect::from_min_max(
                                            body_rect.min,
                                            egui::pos2((body_rect.left() + 30.0).min(body_rect.right()), body_rect.bottom()),
                                        );
                                        let mut mesh = egui::Mesh::default();
                                        let uv = egui::epaint::WHITE_UV;
                                        mesh.vertices.extend_from_slice(&[
                                            egui::epaint::Vertex { pos: fade_r.left_top(), uv, color: edge_bg },
                                            egui::epaint::Vertex { pos: fade_r.right_top(), uv, color: Color32::TRANSPARENT },
                                            egui::epaint::Vertex { pos: fade_r.right_bottom(), uv, color: Color32::TRANSPARENT },
                                            egui::epaint::Vertex { pos: fade_r.left_bottom(), uv, color: edge_bg },
                                        ]);
                                        mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
                                        ui.painter().add(egui::Shape::mesh(mesh));
                                        let br = Rect::from_center_size(
                                            egui::pos2(body_rect.left() + btn_w * 0.5 + 2.0, body_rect.center().y),
                                            Vec2::new(btn_w, btn_h),
                                        );
                                        let bresp = ui.interact(br, egui::Id::new("ribbon_scroll_left"), Sense::click());
                                        if bresp.hovered() {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        let fill = if bresp.hovered() { pal.hover } else { pal.card_bg };
                                        ui.painter().rect(
                                            br,
                                            f32::from(crate::tokens::surface::CONTROL_R),
                                            fill,
                                            Stroke::new(if is_hc { 1.5_f32 } else { 1.0_f32 }, if bresp.hovered() { pal.accent } else { pal.card_border }),
                                            egui::StrokeKind::Inside,
                                        );
                                        ui_kit::caret_left(ui, br.center(), if bresp.hovered() { pal.accent } else { pal.text_weak });
                                        ui_kit::a11y_name(&bresp, crate::i18n::pick("向左滚动功能区", "Scroll ribbon left"), true, None);
                                        if bresp.clicked() {
                                            ctx.data_mut(|d| d.insert_temp(scroll_step_id, (off_x - 180.0).max(0.0)));
                                        }
                                    }
                                    if can_right {
                                        let fade_r = Rect::from_min_max(
                                            egui::pos2((body_rect.right() - 30.0).max(body_rect.left()), body_rect.top()),
                                            body_rect.max,
                                        );
                                        let mut mesh = egui::Mesh::default();
                                        let uv = egui::epaint::WHITE_UV;
                                        mesh.vertices.extend_from_slice(&[
                                            egui::epaint::Vertex { pos: fade_r.left_top(), uv, color: Color32::TRANSPARENT },
                                            egui::epaint::Vertex { pos: fade_r.right_top(), uv, color: edge_bg },
                                            egui::epaint::Vertex { pos: fade_r.right_bottom(), uv, color: edge_bg },
                                            egui::epaint::Vertex { pos: fade_r.left_bottom(), uv, color: Color32::TRANSPARENT },
                                        ]);
                                        mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
                                        ui.painter().add(egui::Shape::mesh(mesh));
                                        let br = Rect::from_center_size(
                                            egui::pos2(body_rect.right() - btn_w * 0.5 - 2.0, body_rect.center().y),
                                            Vec2::new(btn_w, btn_h),
                                        );
                                        let bresp = ui.interact(br, egui::Id::new("ribbon_scroll_right"), Sense::click());
                                        if bresp.hovered() {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        let fill = if bresp.hovered() { pal.hover } else { pal.card_bg };
                                        ui.painter().rect(
                                            br,
                                            f32::from(crate::tokens::surface::CONTROL_R),
                                            fill,
                                            Stroke::new(if is_hc { 1.5_f32 } else { 1.0_f32 }, if bresp.hovered() { pal.accent } else { pal.card_border }),
                                            egui::StrokeKind::Inside,
                                        );
                                        ui_kit::caret_right(ui, br.center(), if bresp.hovered() { pal.accent } else { pal.text_weak });
                                        ui_kit::a11y_name(&bresp, crate::i18n::pick("向右滚动功能区", "Scroll ribbon right"), true, None);
                                        if bresp.clicked() {
                                            ctx.data_mut(|d| d.insert_temp(scroll_step_id, (off_x + 180.0).min(max_scroll)));
                                        }
                                    }
                                }
                            }
                            ui.allocate_rect(card, Sense::hover());
                        });
                    ui_kit::paint_dark_top_specular(
                        ui.painter(),
                        ribbon_card.response.rect,
                        8.0,
                        ribbon_pal,
                        1.0,
                    );
                }
            });
    }

    if !host.ctx().workspace.show_start {
        if let Some(peer_who) = host
            .ctx()
            .doc
            .collab
            .visible_fw_blocked_peer()
            .map(str::to_owned)
        {
            let fw_pal = theme::palette();
            egui::TopBottomPanel::top("fw_assist_bar")
                .show_separator_line(false)
                .exact_height(36.0)
                .frame(egui::Frame::NONE.fill(fw_pal.warn_bg))
                .show(ctx, |ui| {
                    let r = ui.max_rect();
                    ui.painter().line_segment(
                        [r.left_bottom(), r.right_bottom()],
                        Stroke::new(1.0_f32, fw_pal.warn_border()),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(10.0);
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if ui_kit::compact_button(ui, "暂不提示").clicked()
                        {
                            host.ctx_mut().doc.collab.dismiss_fw_blocked_prompt();
                        }
                        if ui_kit::compact_primary_button(ui, "一键放行协作端口").clicked()
                        {
                            host.open_firewall_port();
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add_space(12.0);
                            let msg = format!(
                                "检测到「{peer_who}」正尝试实时协同此文件，但被本机 Windows 防火墙拦截"
                            );
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&msg)
                                        .size(12.0)
                                        .color(fw_pal.warn_fg),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&msg);
                        });
                    });
                });
        }
        // 主持人没能占住原文件：同事先用 WPS/Excel 打开了它。对方关闭后心跳自动占住并清除提示。
        if let Some(editor) = host.ctx().doc.collab.office_editor.clone() {
            let pal = theme::palette();
            egui::TopBottomPanel::top("office_editor_bar")
                .show_separator_line(false)
                .exact_height(36.0)
                .frame(egui::Frame::NONE.fill(pal.warn_bg))
                .show(ctx, |ui| {
                    let r = ui.max_rect();
                    ui.painter().line_segment(
                        [r.left_bottom(), r.right_bottom()],
                        Stroke::new(1.0_f32, pal.warn_border()),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(10.0);
                        if ui_kit::compact_button(ui, crate::i18n::pick("知道了", "Got it")).clicked() {
                            host.ctx_mut().doc.collab.office_editor = None;
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add_space(12.0);
                            let msg = office_editor_message(&editor);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&msg).size(12.0).color(pal.warn_fg),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&msg);
                        });
                    });
                });
        }
    }

    // ---- 编辑栏：可调宽名称框 + ×/✓/fx + 可调高多行滚动输入行（34..220px 通栏） ----
    let mut fx_grid_preview: Option<FxGridPreview> = None;
    let show_fx = {
        let r = host.ctx();
        r.app.show_formula_bar && !r.workspace.show_start
    };
    if show_fx {
        let fx_pal = theme::palette();
        let (r_sel, c_sel) = host.ctx().sel;
        let nb_w = host.ctx().editor.name_box_w.clamp(72.0, 260.0);
        let avail_rect = ctx.available_rect();
        let max_fx_h = fx_expanded_max_height(avail_rect.height());
        let scroll_alloc_w = ctx.style().spacing.scroll.allocated_width();
        let fx_wrap_w = fx_expanded_wrap_width(fx_ed_rect_width(avail_rect.width(), nb_w), scroll_alloc_w);
        let idle_cur = if host.ctx().editing.is_none() {
            Some(resolve_formula_bar_idle_text(host, r_sel, c_sel))
        } else {
            None
        };
        let fx_expanded_now = host.ctx().editor.fx_expanded;
        if !fx_expanded_now {
            clear_fx_idle_expanded_galley_cache(ctx);
        }
        let fx_base_expanded_h = host.ctx().editor.fx_bar_height.clamp(FX_EXPANDED_MIN_H, max_fx_h);
        let fx_card_h = if fx_expanded_now {
            if host.ctx().editor.fx_bar_height_manual {
                fx_base_expanded_h
            } else {
                let content_h = if let Some(ed) = host.ctx().editing.as_ref() {
                    measure_fx_edit_wrapped_height(ctx, ed, fx_pal.text, fx_wrap_w)
                } else if let Some(ref cur) = idle_cur {
                    layout_fx_idle_expanded_galley(ctx, cur, fx_pal.text, fx_wrap_w).size().y
                } else {
                    0.0
                };
                fx_auto_card_height(content_h, fx_base_expanded_h, max_fx_h)
            }
        } else {
            ui_kit::FX_H
        };
        egui::TopBottomPanel::top("formula")
            .show_separator_line(false)
            .exact_height(fx_card_h)
            .frame(egui::Frame::NONE.fill(fx_pal.grid_bg))
            .show(ctx, |ui| {
                if host.ctx_mut().dialogs.picking_dialog_range() {
                    ui.disable();
                }
                let avail = ui.max_rect();
                let rect = Rect::from_min_size(avail.min, Vec2::new(avail.width(), fx_card_h));
                let painter = ui.painter().clone();
                let fx_hairline = if fx_pal.theme == theme::AppTheme::HighContrast {
                    1.0
                } else {
                    (1.0 / ctx.pixels_per_point()).min(1.0)
                };
                painter.hline(
                    rect.x_range(),
                    rect.top() + fx_hairline * 0.5,
                    Stroke::new(fx_hairline, fx_pal.chrome_separator()),
                );
                let (r, c) = host.ctx().sel;
                if !host.ctx().editor.name_edit {
                    let sel_rect = host.sel_rect();
                    let next_name = if let Some(drag_dim) =
                        active_drag_name_box_label(ctx, &host.ctx(), sel_rect)
                    {
                        drag_dim
                    } else if let Some(def_name) = host.matching_defined_name_for_sel() {
                        def_name
                    } else {
                        let (r1, c1, r2, c2) = sel_rect;
                        if (r1, c1) == (r2, c2) {
                            cell_name(r, c)
                        } else {
                            format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2))
                        }
                    };
                    host.ctx_mut().editor.name_buf = next_name;
                }
                let nb = Rect::from_min_size(
                    egui::pos2(rect.left() + 8.0, rect.top() + 5.0),
                    Vec2::new(nb_w, 24.0),
                );
                let name_hot = ui.rect_contains_pointer(nb);
                let name_edit_now = host.ctx().editor.name_edit;
                let name_active = name_edit_now
                    || host.ctx().editor.name_dropdown
                    || fx_pal.theme == theme::AppTheme::HighContrast;
                let name_hov_t =
                    ui_kit::anim_hover(ctx, egui::Id::new("name_box_hov"), name_hot && !name_active);
                if name_active {
                    let stroke = if name_edit_now {
                        Stroke::new(1.5_f32, fx_pal.accent)
                    } else {
                        Stroke::new(1.0_f32, fx_pal.card_border)
                    };
                    painter.rect(nb, 4.0, fx_pal.grid_bg, stroke, egui::StrokeKind::Inside);
                } else {
                    let fill = ui_kit::lerp_color(Color32::TRANSPARENT, fx_pal.hover, name_hov_t);
                    let stroke = ui_kit::lerp_color(
                        fx_pal.chrome_separator(),
                        fx_pal.card_border,
                        name_hov_t,
                    );
                    painter.rect(nb, 4.0, fill, Stroke::new(1.0_f32, stroke), egui::StrokeKind::Inside);
                }
                let inner = Rect::from_min_max(
                    nb.min + Vec2::new(6.0, 2.0),
                    egui::pos2(nb.right() - 20.0, nb.bottom() - 2.0),
                );
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(inner)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                let nb_resp = {
                    let st = host.ctx_mut();
                    ui_kit::EditField::new(child.next_auto_id())
                        .sized(Vec2::new(inner.width(), 20.0))
                        .show(&mut child, &mut st.editor.name_buf, |edit| edit.frame(false))
                };
                // UI-24.2：名称框在 UIA 里要有名字（否则只念「编辑 A1」）
                let _ = ui.ctx().accesskit_node_builder(nb_resp.id, |node| {
                    node.set_label(crate::i18n::pick("名称框", "Name Box").to_string());
                });
                if host.ctx().editor.name_focus_request {
                    nb_resp.request_focus();
                    host.ctx_mut().editor.name_focus_request = false;
                }
                if nb_resp.gained_focus() {
                    host.ctx_mut().editor.name_edit = true;
                    let len = host.ctx().editor.name_buf.chars().count();
                    sync_text_edit_cursor(ui.ctx(), nb_resp.id, (0, len));
                }
                if nb_resp.lost_focus() && !ui_kit::text_edit_context_menu_open(ui.ctx(), nb_resp.id) {
                    host.ctx_mut().editor.name_edit = false;
                    if ui_kit::text_edit_enter_submitted(ui, &nb_resp) {
                        host.goto_name();
                    }
                }
                let cx = nb.right() - 10.0;
                let cy = nb.center().y;
                ui_kit::caret(ui, egui::pos2(cx, cy), fx_pal.text_weak);
                let caret_btn = Rect::from_min_max(
                    egui::pos2(nb.right() - 20.0, nb.top()),
                    nb.right_bottom(),
                );
                let cresp = ui.interact(caret_btn, egui::Id::new("name_caret"), Sense::click());
                let nl_lbl = crate::i18n::pick("名称列表", "Defined Names");
                ui_kit::a11y_name(&cresp, nl_lbl, true, Some(host.ctx().editor.name_dropdown));
                ui_kit::focus_ring(ui, &cresp, caret_btn, 3.0);
                if cresp.clone().on_hover_text(nl_lbl).clicked() {
                    let st = host.ctx_mut();
                    st.editor.name_dropdown = !st.editor.name_dropdown;
                }
                if host.ctx().editor.name_dropdown {
                    let mut close = false;
                    let mut pick: Option<NameBoxPick> = None;
                    let pop_pos = egui::pos2(nb.left(), nb.bottom() + 2.0);
                    let entries = {
                        let st = host.ctx();
                        let key = (st.doc_uid, st.workspace.wb_epoch, st.doc_gen, st.sheet_idx);
                        let slot = egui::Id::new("name_list_entries");
                        type Entries = std::sync::Arc<Vec<(String, NameBoxPick)>>;
                        type Cached = ((u64, u64, u64, usize), Entries);
                        match ctx.data(|d| d.get_temp::<Cached>(slot)) {
                            Some((k, entries)) if k == key => entries,
                            _ => {
                                let entries = Entries::new(visible_name_box_entries(st.wb, st.sheet_idx));
                                ctx.data_mut(|d| d.insert_temp::<Cached>(slot, (key, entries.clone())));
                                entries
                            }
                        }
                    };
                    let area = egui::Area::new(egui::Id::new("name_list"))
                        .fixed_pos(pop_pos)
                        .order(egui::Order::Foreground)
                        .show(ctx, |ui| {
                            ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                                ui.set_min_width(190.0);
                                if entries.is_empty() {
                                    ui.label(
                                        egui::RichText::new(crate::i18n::pick("尚未定义名称", "No defined names"))
                                            .size(11.0)
                                            .color(fx_pal.text_weak),
                                    );
                                } else {
                                    ui_kit::style_list_scrollbar(ui);
                                    egui::ScrollArea::vertical()
                                        .id_salt("name_box_dropdown_scroll")
                                        .max_height(260.0)
                                        .auto_shrink([false, true])
                                        .show_rows(ui, 24.0, entries.len(), |ui, row_range| {
                                            for idx in row_range {
                                                let (label, target) = &entries[idx];
                                                if ui_kit::popup_item(ui, label, true, 178.0).clicked() {
                                                    pick = Some(target.clone());
                                                }
                                            }
                                        });
                                }
                            });
                        });
                    let outside = !cresp.clicked()
                        && ctx.input(|i| i.pointer.any_click())
                        && !ctx
                            .input(|i| i.pointer.interact_pos())
                            .map(|p| area.response.rect.contains(p))
                            .unwrap_or(false);
                    if let Some(target) = pick {
                        {
                            let st = host.ctx_mut();
                            st.editor.name_buf = target.display_name().to_string();
                            st.editor.name_dropdown = false;
                        }
                        host.goto_name_box_pick(target);
                        close = true;
                    }
                    if outside || ctx.input(|i| i.key_pressed(Key::Escape)) {
                        close = true;
                    }
                    if close {
                        host.ctx_mut().editor.name_dropdown = false;
                        ctx.data_mut(|d| {
                            d.remove::<((u64, u64, u64, usize), std::sync::Arc<Vec<(String, NameBoxPick)>>)>(
                                egui::Id::new("name_list_entries"),
                            )
                        });
                    }
                }

                // 名称框与 × ✓ fx 之间（可拖动调宽）、按钮与输入行之间的通高 1px 细分隔线
                let nb_split_x = nb.right() + 7.0;
                let nb_split_rect = Rect::from_min_max(
                    egui::pos2(nb_split_x - 3.5, rect.top() + 4.0),
                    egui::pos2(nb_split_x + 3.5, rect.bottom() - 4.0),
                );
                let nb_split_resp = ui
                    .interact(nb_split_rect, egui::Id::new("name_box_splitter"), Sense::drag())
                    .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
                if nb_split_resp.dragged() {
                    let st = host.ctx_mut();
                    st.editor.name_box_w = (st.editor.name_box_w + nb_split_resp.drag_delta().x)
                        .clamp(72.0, (rect.width() * 0.35).clamp(140.0, 260.0));
                }
                let div_stroke = Stroke::new(1.0_f32, fx_pal.chrome_separator());
                let nb_div_stroke = if nb_split_resp.hovered() || nb_split_resp.dragged() {
                    Stroke::new(1.5_f32, fx_pal.accent)
                } else {
                    div_stroke
                };
                let fx_left = nb_split_x + 7.0;
                painter.vline(
                    nb_split_x,
                    (rect.top() + 6.0)..=(rect.bottom() - 6.0),
                    nb_div_stroke,
                );
                painter.vline(
                    fx_left + 81.0,
                    (rect.top() + 6.0)..=(rect.bottom() - 6.0),
                    div_stroke,
                );
                // × ✓ fx（常驻三键，编辑态下 ×/✓ 呈现柔和语义着色以明确可点击）
                let mut commit = false;
                let mut commit_adv: Option<(i32, i32)> = Some((1, 0));
                let mut commit_fill_sel = false;
                let mut cancel = false;
                let mut fx_click = false;
                let editing = host.ctx().editing.is_some();
                let locked_by_other = if editing && !host.is_on_edit_origin() {
                    None
                } else {
                    host.lock_holder(r, c)
                };
                let btn_kinds: &[&str] = &["cancel", "ok", "fx"];
                let slot = |kind: &str| -> f32 {
                    match kind {
                        "cancel" => fx_left,
                        "ok" => fx_left + 25.0,
                        _ => fx_left + 50.0,
                    }
                };
                for kind in btn_kinds.iter() {
                    let b = Rect::from_min_size(
                        egui::pos2(slot(kind), rect.top() + 5.0),
                        Vec2::splat(24.0),
                    );
                    let active = editing || (*kind == "fx" && locked_by_other.is_none());
                    let resp = ui.interact(
                        b,
                        egui::Id::new(("fxbtn", *kind)),
                        if active { Sense::click() } else { Sense::hover() },
                    );
                    let hov_t =
                        ui_kit::anim_hover(ctx, resp.id.with("hov"), active && resp.hovered());
                    let idle_tint = if editing && *kind == "cancel" {
                        fx_pal.err_bg.gamma_multiply(0.55)
                    } else if editing && *kind == "ok" {
                        fx_pal.accent_tint.gamma_multiply(0.75)
                    } else {
                        Color32::TRANSPARENT
                    };
                    let bg = if active && resp.is_pointer_button_down_on() {
                        fx_pal.pressed
                    } else {
                        ui_kit::lerp_color(idle_tint, fx_pal.hover, hov_t)
                    };
                    if bg != Color32::TRANSPARENT {
                        painter.rect_filled(b, 4.0, bg);
                    }
                    let hot_col = if *kind == "cancel" {
                        fx_pal.err_fg
                    } else {
                        fx_pal.accent
                    };
                    let col = if !active {
                        fx_pal.text_muted
                    } else if editing && (*kind == "cancel" || *kind == "ok") {
                        hot_col
                    } else {
                        ui_kit::lerp_color(fx_pal.text_weak, hot_col, hov_t)
                    };
                    let cc = b.center();
                    let st = Stroke::new(1.25_f32, col);
                    match *kind {
                        "cancel" => {
                            let d = 3.5;
                            painter.line_segment([cc - Vec2::splat(d), cc + Vec2::splat(d)], st);
                            painter.line_segment(
                                [cc + Vec2::new(-d, d), cc + Vec2::new(d, -d)],
                                st,
                            );
                        }
                        "ok" => {
                            painter.add(egui::Shape::line(
                                vec![
                                    cc + Vec2::new(-4.5, 0.0),
                                    cc + Vec2::new(-1.0, 3.5),
                                    cc + Vec2::new(5.0, -3.5),
                                ],
                                st,
                            ));
                        }
                        _ => ui_icons::draw_mono(
                            &painter,
                            Rect::from_center_size(cc, Vec2::splat(20.0)),
                            Icon::Fx,
                            col,
                        ),
                    }
                    let label = match *kind {
                        "cancel" => crate::i18n::pick("取消输入 (Esc)", "Cancel (Esc)"),
                        "ok" => crate::i18n::pick("确认输入（原地提交）", "Enter (commit in place)"),
                        _ => crate::i18n::pick("插入函数", "Insert Function"),
                    };
                    ui_kit::a11y_name(&resp, label, active, None);
                    ui_kit::focus_ring(ui, &resp, b, 3.0);
                    resp.clone().on_hover_text(label);
                    if resp.clicked() {
                        match *kind {
                            "cancel" => cancel = true,
                            "ok" => {
                                commit = true;
                                commit_adv = None;
                            }
                            _ => fx_click = true,
                        }
                    }
                }
                // 右侧展开箭头（Excel 的编辑栏折叠/展开）
                let chev = Rect::from_min_size(
                    egui::pos2(rect.right() - 27.0, rect.top() + 5.0),
                    Vec2::new(24.0, 24.0),
                );
                let cresp = ui.interact(chev, egui::Id::new("fx_expand"), Sense::click());
                let exp_hov = ui_kit::anim_hover(ctx, cresp.id.with("hov"), cresp.hovered());
                let exp_bg = if cresp.is_pointer_button_down_on() {
                    fx_pal.pressed
                } else {
                    ui_kit::lerp_color(Color32::TRANSPARENT, fx_pal.hover, exp_hov)
                };
                if exp_bg != Color32::TRANSPARENT {
                    painter.rect_filled(chev, 4.0, exp_bg);
                }
                let cc = chev.center();
                let cst = Stroke::new(
                    1.1_f32,
                    ui_kit::lerp_color(fx_pal.text_weak, fx_pal.text, exp_hov),
                );
                let fx_expanded = host.ctx().editor.fx_expanded;
                if fx_expanded {
                    painter.line_segment(
                        [egui::pos2(cc.x - 4.0, cc.y + 2.0), egui::pos2(cc.x, cc.y - 2.0)],
                        cst,
                    );
                    painter.line_segment(
                        [egui::pos2(cc.x, cc.y - 2.0), egui::pos2(cc.x + 4.0, cc.y + 2.0)],
                        cst,
                    );
                } else {
                    painter.line_segment(
                        [egui::pos2(cc.x - 4.0, cc.y - 2.0), egui::pos2(cc.x, cc.y + 2.0)],
                        cst,
                    );
                    painter.line_segment(
                        [egui::pos2(cc.x, cc.y + 2.0), egui::pos2(cc.x + 4.0, cc.y - 2.0)],
                        cst,
                    );
                }
                let expand_tip = if fx_expanded {
                    crate::i18n::pick("折叠编辑栏", "Collapse Formula Bar")
                } else {
                    crate::i18n::pick("展开编辑栏", "Expand Formula Bar")
                };
                ui_kit::a11y_name(&cresp, expand_tip, true, Some(fx_expanded));
                ui_kit::focus_ring(ui, &cresp, chev, 3.0);
                if cresp.on_hover_text(expand_tip).clicked() {
                    let st = host.ctx_mut();
                    st.editor.fx_expanded = !st.editor.fx_expanded;
                    st.editor.fx_bar_height_manual = false;
                    if let Some(ed) = st.editing.as_mut() {
                        ed.focus_requested = true;
                    }
                    ctx.request_discard("fx_expand_toggle");
                }

                // 输入行（若当前格被其他用户锁定编辑，切换为醒目的只读禁用状态并显示锁定者 ID）
                let ed_rect = Rect::from_min_max(
                    egui::pos2(fx_left + 88.0, rect.top() + 4.0),
                    egui::pos2(rect.right() - 28.0, rect.bottom() - 4.0),
                );
                if locked_by_other.is_none() {
                    let fx_editing = host
                        .ctx()
                        .editing
                        .as_ref()
                        .is_some_and(|ed| ed.spot == EditSpot::FormulaBar);
                    if fx_editing {
                        let border = Stroke::new(
                            1.5_f32,
                            if fx_pal.theme == theme::AppTheme::HighContrast {
                                fx_pal.text
                            } else {
                                fx_pal.accent
                            },
                        );
                        painter.rect(ed_rect, 4.0, fx_pal.card_bg, border, egui::StrokeKind::Inside);
                    } else {
                        let fx_hot = !host.ctx().chrome.dialog_modal && ui.rect_contains_pointer(ed_rect);
                        let fx_hov_t = ui_kit::anim_hover(ctx, egui::Id::new("fx_ed_hov"), fx_hot);
                        if fx_pal.theme == theme::AppTheme::HighContrast {
                            painter.rect(
                                ed_rect,
                                4.0,
                                fx_pal.grid_bg,
                                Stroke::new(1.0_f32, if fx_hot { fx_pal.accent } else { fx_pal.card_border }),
                                egui::StrokeKind::Inside,
                            );
                        } else {
                            let fill = ui_kit::lerp_color(
                                Color32::TRANSPARENT,
                                fx_pal.surface_subtle(),
                                fx_hov_t,
                            );
                            let idle_stroke = fx_pal.chrome_separator().gamma_multiply(0.55);
                            let stroke = ui_kit::lerp_color(idle_stroke, fx_pal.card_border, fx_hov_t);
                            painter.rect(
                                ed_rect,
                                4.0,
                                fill,
                                Stroke::new(1.0_f32, stroke),
                                egui::StrokeKind::Inside,
                            );
                        }
                    }
                }
                if let Some(holder) = &locked_by_other {
                    painter.rect(
                        ed_rect,
                        5.0,
                        fx_pal.warn_bg,
                        Stroke::new(1.0_f32, fx_pal.warn_fg.gamma_multiply(0.6)),
                        egui::StrokeKind::Inside,
                    );
                    let cur = idle_cur
                        .clone()
                        .unwrap_or_else(|| resolve_formula_bar_idle_text(host, r, c));
                    let badge_txt = if crate::i18n::is_en() {
                        format!("{holder} is editing · Cell locked")
                    } else {
                        format!("{holder} 正在编辑 · 此格已锁定禁用")
                    };
                    let bg = painter.layout_no_wrap(
                        badge_txt.clone(),
                        FontId::proportional(11.0),
                        fx_pal.warn_fg,
                    );
                    let pill_w = bg.size().x + 28.0;
                    let pill_top = if fx_expanded {
                        ed_rect.top() + 3.0
                    } else {
                        ed_rect.center().y - 10.5
                    };
                    let pill_rect = Rect::from_min_size(
                        egui::pos2(
                            (ed_rect.right() - pill_w - 6.0).max(ed_rect.left() + 6.0),
                            pill_top,
                        ),
                        Vec2::new(pill_w, 21.0),
                    );
                    let val_clip = Rect::from_min_max(
                        egui::pos2(ed_rect.left() + 8.0, ed_rect.top() + 2.0),
                        egui::pos2(
                            (pill_rect.left() - 8.0).max(ed_rect.left() + 8.0),
                            ed_rect.bottom() - 2.0,
                        ),
                    );
                    if val_clip.width() > 8.0 {
                        if fx_expanded {
                            let galley = layout_fx_idle_expanded_galley(
                                ui.ctx(),
                                &cur,
                                fx_pal.text_weak,
                                val_clip.width(),
                            );
                            painter
                                .with_clip_rect(val_clip)
                                .galley(val_clip.min, galley, fx_pal.text_weak);
                        } else {
                            painter.with_clip_rect(val_clip).text(
                                egui::pos2(val_clip.left(), ed_rect.center().y),
                                Align2::LEFT_CENTER,
                                cur.as_ref(),
                                FontId::proportional(FX_IDLE_FONT_SIZE),
                                fx_pal.text_weak,
                            );
                        }
                    }
                    painter.rect(
                        pill_rect,
                        4.5,
                        fx_pal.warn_bg,
                        Stroke::new(1.0_f32, fx_pal.warn_fg.gamma_multiply(0.45)),
                        egui::StrokeKind::Inside,
                    );
                    ui_kit::draw_padlock(
                        &painter,
                        Rect::from_center_size(
                            egui::pos2(pill_rect.left() + 11.0, pill_rect.center().y),
                            Vec2::splat(11.5),
                        ),
                        fx_pal.warn_fg,
                    );
                    ui_kit::paint_medium(
                        &painter,
                        egui::pos2(pill_rect.left() + 21.0, pill_rect.center().y),
                        Align2::LEFT_CENTER,
                        &badge_txt,
                        11.0,
                        fx_pal.warn_fg,
                    );
                    let lresp =
                        ui.interact(ed_rect, egui::Id::new("fx_locked_row"), Sense::click());
                    if lresp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::NotAllowed);
                    }
                    if lresp.clicked() {
                        *host.ctx_mut().status = format!(
                            "{holder} 正在编辑 {}，当前单元格已锁定禁用",
                            cell_name(r, c)
                        );
                    }
                    let _ = ui.ctx().accesskit_node_builder(lresp.id, |node| {
                        node.set_role(egui::accesskit::Role::TextInput);
                        node.set_label(if crate::i18n::is_en() {
                            format!("Formula bar (locked: {holder} is editing)")
                        } else {
                            format!("编辑栏（已锁定：{holder} 正在编辑）")
                        });
                        node.set_value(cur.as_ref().to_string());
                    });
                } else {
                    // 整条输入行都可点：Excel 里点编辑栏空白处就进入编辑，
                    // 点到的不是文字也要算（标签本身的命中区只有文字那么宽）。
                    let row_resp = ui.interact(ed_rect, egui::Id::new("fx_row"), Sense::click());
                    if row_resp.clicked() && host.ctx().editing.is_none() {
                        host.focus_edit(EditSpot::FormulaBar);
                        // 不要在 TextEdit 还没画出来的这一帧 request_focus("fx_edit")：
                        // accesskit 会把「已聚焦但不在节点表里的 id」当成致命错误。
                        // 下一帧 TextEdit 绘制时会自己 request_focus（见 ed.spot == FormulaBar 分支）。
                        ctx.request_discard("fx_row_click_focus");
                    }
                    let ed_spot = host.ctx().editing.as_ref().map(|ed| ed.spot);
                    if ed_spot == Some(EditSpot::Grid) {
                        // 严格隔离光标所有权：格内编辑时编辑栏仅作实时只读彩色预览，不渲染第二个 TextEdit，
                        // 避免双 TextEdit 抢焦点与 IME 上下文；点击预览条立即无缝切换至编辑栏编辑并按点击位置落光标。
                        // 实际文本在下方 CentralPanel (`draw_cell_editor`) 消费完本帧键入后直接绘制到本图层，
                        // 从而消除编辑栏预览固定滞后 1 帧且缓存 Galley 避免闪烁帧重复排版。
                        let font = egui::TextStyle::Body.resolve(ui.style());
                        fx_grid_preview =
                            Some((ed_rect, ui.layer_id(), fx_pal.text, row_resp.id, font.clone()));
                        let fx_preview_pressed = row_resp.is_pointer_button_down_on()
                            && ui.input(|i| i.pointer.primary_pressed());
                        if fx_preview_pressed || row_resp.clicked() {
                            let click_pos = ui.input(|i| {
                                i.pointer
                                    .press_origin()
                                    .or_else(|| i.pointer.interact_pos())
                            });
                            host.clear_formula_pick_interaction();
                            if let Some(ed) = host.ctx_mut().editing.as_mut() {
                                let target_caret = click_pos
                                    .map(|p| {
                                        let max_w = if fx_expanded {
                                            fx_expanded_wrap_width(ed_rect.width(), scroll_alloc_w)
                                        } else {
                                            ed_rect.width().max(1.0)
                                        };
                                        let galley = layout_fx_grid_preview_galley(
                                            ui.ctx(),
                                            ed,
                                            fx_pal.text,
                                            font.clone(),
                                            max_w,
                                            fx_expanded,
                                        );
                                        let origin = if fx_expanded {
                                            egui::pos2(ed_rect.left() + 8.0, ed_rect.top() + 3.0)
                                        } else {
                                            egui::pos2(
                                                ed_rect.left(),
                                                ed_rect.center().y - galley.size().y * 0.5,
                                            )
                                        };
                                        galley
                                            .cursor_from_pos(p - origin)
                                            .ccursor
                                            .index
                                            .min(ed.buf.chars().count())
                                    })
                                    .unwrap_or(ed.caret);
                                ed.clear_prediction();
                                ed.spot = EditSpot::FormulaBar;
                                ed.mode = EditMode::Edit;
                                ed.ime_composing = false;
                                ed.focus_requested = true;
                                ed.caret = target_caret;
                                ed.text_selection = None;
                                ed.caret_override = Some(target_caret);
                            }
                            for id in [egui::Id::new("fx_edit"), egui::Id::new("grid_edit")] {
                                ui_kit::reset_text_edit_ime_state(ctx, id);
                            }
                            ctx.request_discard("switch_grid_to_fx");
                        }
                    } else if ed_spot == Some(EditSpot::FormulaBar) {
                        // 编辑栏获得焦点：补齐 IME 组字态、Alt+Enter 换行、Tab 提交、Esc 分级关闭与方向键点选引用
                        host.ensure_recent_fns();
                        let fx_id = egui::Id::new("fx_edit");
                        let menu_open = ui_kit::text_edit_context_menu_open(ui.ctx(), fx_id);
                        let chrome_owns_keys = {
                            let r = host.ctx();
                            r.chrome.font_menu
                                || r.chrome.size_menu
                                || r.chrome.color_popup.is_some()
                                || r.chrome.dialog_modal
                                || ui.ctx().memory(|m| {
                                    m.has_focus(egui::Id::new("font_edit"))
                                        || m.has_focus(egui::Id::new("size_edit"))
                                })
                        } || host.ctx_mut().dialogs.format.fmt_dlg;
                        let ime_active = host
                            .ctx_mut()
                            .editing
                            .as_mut()
                            .is_some_and(|ed| ed.guard_ime_keys(ui.ctx()));
                        let keys_blocked = ime_active || menu_open || chrome_owns_keys;
                        let alt_enter = ui.input(|i| {
                            crate::key_dispatch::press_modifiers(i, Key::Enter).is_some_and(|m| m.alt)
                        });
                        if let Some(ed) = host.ctx_mut().editing.as_mut() {
                            ed.sync_help_dismissed();
                        }
                        let help0_key = host
                            .ctx()
                            .editing
                            .as_ref()
                            .map(|ed| (ed.buf.clone(), ed.caret));
                        let help0 = {
                            let recent = host.recent_fns_slice();
                            host.ctx()
                                .editing
                                .as_ref()
                                .and_then(|ed| formula_help_at_with_recent(&ed.buf, ed.caret, recent))
                        };
                        let show_suggestions0 = !host
                            .ctx()
                            .editing
                            .as_ref()
                            .is_some_and(|ed| ed.is_help_dismissed())
                            && help0.as_ref().is_some_and(|h| !h.suggestions.is_empty());
                        let mut pick = None;
                        let mut help_dismissed_now = false;
                        let tab_pressed_before_help = ui.ctx().input(|i| i.key_pressed(Key::Tab));
                        if show_suggestions0 && !keys_blocked {
                            if let (Some(h), Some(ed)) = (&help0, host.ctx_mut().editing.as_mut()) {
                                match crate::formula_edit::editor_help_keys(ui.ctx(), h, ed) {
                                    FormulaHelpKeyOutcome::Accept(idx) => {
                                        pick = Some(idx);
                                    }
                                    FormulaHelpKeyOutcome::Dismissed => {
                                        ed.dismiss_help();
                                        help_dismissed_now = true;
                                        ui.ctx().input_mut(|i| {
                                            i.events.retain(|ev| {
                                                !matches!(
                                                    ev,
                                                    egui::Event::Key {
                                                        key: Key::Escape,
                                                        pressed: true,
                                                        ..
                                                    }
                                                )
                                            });
                                        });
                                    }
                                    FormulaHelpKeyOutcome::Navigated
                                    | FormulaHelpKeyOutcome::None => {}
                                }
                            }
                        }
                        let picked = pick.is_some();
                        if let (Some(h), Some(idx)) = (&help0, pick) {
                            host.apply_formula_help_pick_and_sync(ui.ctx(), fx_id, h, idx, true);
                        }
                        // 公式编辑栏方向键点选引用（在 TextEdit 消费方向键前拦截）
                        let mut arrow_pointed = false;
                        if !show_suggestions0 && !keys_blocked {
                            if let Some((dr, dc, shift, ctrl)) = ui.input(crate::edit_input::arrow_press) {
                                let should_point = host.ctx().editing.as_ref().is_some_and(|ed| {
                                    ed.buf.starts_with('=')
                                        && (ed.mode == EditMode::Point
                                            || (ed.mode == EditMode::Enter
                                                && formula_expects_ref_at_caret(
                                                    &ed.buf, ed.caret,
                                                )))
                                });
                                if should_point {
                                    arrow_pointed = true;
                                    host.step_formula_point_ref(dr, dc, shift, ctrl);
                                    ui.ctx().input_mut(|i| {
                                        i.events.retain(|e| {
                                            !matches!(
                                                e,
                                                egui::Event::Key {
                                                    key: Key::ArrowUp
                                                        | Key::ArrowDown
                                                        | Key::ArrowLeft
                                                        | Key::ArrowRight,
                                                    ..
                                                }
                                            )
                                        });
                                    });
                                }
                            }
                        }
                        // Alt+Enter：在光标处插入换行（经 RunBuffer 同步富文本边界）并自动展开多行编辑栏
                        if alt_enter && !keys_blocked {
                            let mut expanded_now = false;
                            {
                                let st = host.ctx_mut();
                                if let Some(ed) = st.editing.as_mut() {
                                    let pass = ui.ctx().cumulative_pass_nr();
                                    if ed.alt_frame != pass {
                                        let len = ed.buf.chars().count();
                                        let (a, b) = ed.selection_override.take()
                                            .or(ed.text_selection.take())
                                            .unwrap_or((ed.caret, ed.caret));
                                        let start = a.min(b).min(len);
                                        let end = a.max(b).min(len);
                                        let mut rb = rich_edit::RunBuffer::new(&mut ed.buf, &ed.rich);
                                        if start < end {
                                            egui::TextBuffer::delete_char_range(&mut rb, start..end);
                                        }
                                        egui::TextBuffer::insert_text(&mut rb, "\n", start);
                                        ed.caret = start + 1;
                                        ed.caret_override = Some(ed.caret);
                                        ed.alt_frame = pass;
                                        if !st.editor.fx_expanded {
                                            st.editor.fx_expanded = true;
                                            st.editor.fx_bar_height_manual = false;
                                            expanded_now = true;
                                        }
                                    }
                                }
                            }
                            ui.ctx().input_mut(|i| {
                                i.consume_key(egui::Modifiers::ALT, Key::Enter);
                            });
                            if expanded_now {
                                ctx.request_discard("fx_alt_enter_expand");
                            }
                        }
                        let mut clear_pick = picked;
                        let mut clear_pick_interaction = false;
                        {
                            let st = host.ctx_mut();
                            // 在 TextEdit 绘制前始终先同步光标/选区/焦点覆盖（修复点击补全/点选引用/F4 后首键丢焦或落位错乱）
                            if !chrome_owns_keys
                                && let Some(ed) = st.editing.as_mut()
                            {
                                if let Some((s, e)) = ed.selection_override.take() {
                                    let len = ed.buf.chars().count();
                                    let (s, e) = (s.min(len), e.min(len));
                                    sync_text_edit_cursor(ui.ctx(), fx_id, (s, e));
                                    ed.caret = e;
                                    ed.text_selection = (s < e).then_some((s, e));
                                } else if let Some(pos) = ed.caret_override.take() {
                                    let clamped = pos.min(ed.buf.chars().count());
                                    sync_text_edit_cursor(ui.ctx(), fx_id, (clamped, clamped));
                                    ed.caret = clamped;
                                    ed.text_selection = None;
                                }
                                if ed.focus_requested {
                                    ensure_editor_focus_locked(ui.ctx(), fx_id);
                                }
                            }
                            EditState::strip_ime_enabled_on_first_focus(ui.ctx(), fx_id);
                            // 公式智能输入预处理：自动配对 `(` / `"`、覆盖跳过 `)` / `"`、成对退格删除 `(|)` / `"|"`
                            let smart = if !picked && !keys_blocked {
                                if let Some(ed) = st.editing.as_mut() {
                                    if ed.buf.starts_with('=')
                                        && ui.ctx().memory(|m| m.has_focus(fx_id))
                                    {
                                        intercept_formula_smart_edit(
                                            ui.ctx(),
                                            fx_id,
                                            ed,
                                            ime_active,
                                        )
                                    } else {
                                        SmartEditOutcome::default()
                                    }
                                } else {
                                    SmartEditOutcome::default()
                                }
                            } else {
                                SmartEditOutcome::default()
                            };
                            if smart.handled {
                                clear_pick = true;
                                if let Some(ed) = st.editing.as_mut() {
                                    if ed.mode == EditMode::Point {
                                        ed.mode = EditMode::Enter;
                                    }
                                    if smart.buf_changed {
                                        ed.help_dismissed_at = None;
                                    }
                                    if let Some(pos) = ed.caret_override.take() {
                                        let clamped = pos.min(ed.buf.chars().count());
                                        sync_text_edit_cursor(ui.ctx(), fx_id, (clamped, clamped));
                                        ed.caret = clamped;
                                    }
                                }
                            }
                            let fx_cell_st = {
                                let esi = st
                                    .editor
                                    .edit_sheet
                                    .filter(|&s| s < st.wb.sheets.len())
                                    .unwrap_or(*st.sheet_idx);
                                let (er, ec) = st.editor.edit_sel.unwrap_or(*st.sel);
                                let sid = st.wb.sheet(esi).style_of(er, ec);
                                st.wb.styles.get(sid).clone()
                            };
                            if let Some(ed) = st.editing.as_mut() {
                                let prev_caret = ed.caret;
                                let use_multiline =
                                    st.editor.fx_expanded || ed.buf.contains('\n');
                                let mut child = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(ed_rect.shrink2(Vec2::new(4.0, 1.0)))
                                        .layout(if use_multiline {
                                            egui::Layout::top_down(egui::Align::Min)
                                        } else {
                                            egui::Layout::left_to_right(egui::Align::Center)
                                        }),
                                );
                                let layout_caret = egui::TextEdit::load_state(ui.ctx(), fx_id)
                                    .and_then(|s| s.cursor.char_range())
                                    .map(|r| r.primary.index)
                                    .unwrap_or(ed.caret)
                                    .min(ed.buf.chars().count());
                                let ed_cache_galley = std::rc::Rc::clone(&ed.cached_galley);
                                let fx_pal = theme::palette();
                                let normal_color = fx_pal.text;
                                let color_key = normal_color.to_array();
                                let ppp_bits = ui.ctx().pixels_per_point().to_bits();
                                let fonts_gen = crate::system_fonts::generation();
                                let font_atlas = grid_render_cache::FontAtlasId::current(ui.ctx());
                                let mut layouter =
                                    |ui: &egui::Ui, text: &str, wrap_width: f32| {
                                        let font = egui::TextStyle::Body.resolve(ui.style());
                                        let f_bits = font.size.to_bits();
                                        let effective_wrap_w =
                                            if use_multiline { wrap_width } else { f32::INFINITY };
                                        let w_bits = effective_wrap_w.to_bits();
                                        let caret_key =
                                            text.starts_with('=').then_some(layout_caret);
                                        if let Some(hit) = ed_cache_galley.borrow().as_ref()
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
                                        let mut job = rich_edit::text_job_with_style(
                                            &ed.rich,
                                            text,
                                            caret_key,
                                            font,
                                            &fx_cell_st,
                                            1.0,
                                            normal_color,
                                            Some(fx_pal.grid_bg),
                                            fx_pal,
                                        );
                                        job.wrap.max_width = effective_wrap_w;
                                        let g = ui.fonts(|f| f.layout_job(job));
                                        *ed_cache_galley.borrow_mut() =
                                            Some(crate::CachedEditGalley {
                                                text: text.to_owned(),
                                                caret: caret_key,
                                                color: color_key,
                                                font_size_bits: f_bits,
                                                wrap_w_bits: w_bits,
                                                ppp_bits,
                                                fonts_gen,
                                                font_atlas: font_atlas.clone(),
                                                galley: g.clone(),
                                            });
                                        g
                                    };
                                let mut buffer = rich_edit::RunBuffer::with_typing(
                                    &mut ed.buf,
                                    &ed.rich,
                                    &fx_cell_st,
                                    &mut ed.typing_style,
                                    &mut ed.rich_format_changed,
                                );
                                let te = if use_multiline {
                                    let edit_wrap_w =
                                        fx_expanded_wrap_width(ed_rect.width(), scroll_alloc_w);
                                    let min_h = (ed_rect.height() - 4.0).max(20.0);
                                    egui::ScrollArea::vertical()
                                        .id_salt("fx_multiline_scroll")
                                        .max_height((ed_rect.height() - 2.0).max(20.0))
                                        .auto_shrink([false, false])
                                        .show(&mut child, |ui| {
                                            let avail_w = ui.available_width().max(40.0);
                                            ui_kit::multiline_edit_with_id_layouter_output(
                                                ui, fx_id, &mut buffer, &mut layouter, |edit| {
                                                    edit.frame(false)
                                                        .desired_width(edit_wrap_w)
                                                        .min_size(Vec2::new(avail_w, min_h))
                                                        .desired_rows(3)
                                                        .return_key(Some(egui::KeyboardShortcut::new(
                                                            egui::Modifiers::ALT, Key::Enter,
                                                        )))
                                                },
                                            ).response
                                        })
                                        .inner
                                } else {
                                    ui_kit::EditField::new(fx_id)
                                        .sized(Vec2::new((ed_rect.width() - 8.0).max(40.0), 24.0))
                                        .output(&mut child, &mut buffer, Some(&mut layouter), |edit| edit.frame(false))
                                        .response
                                };
                                if !chrome_owns_keys {
                                    ed.selection_format_ui(ui.ctx(), &te, &fx_cell_st);
                                } else {
                                    ed.selection_format_rect = None;
                                }
                                // UI-24.2：编辑栏在 UIA 里要有名字（值本身由 TextEdit 的 Value 给出）
                                let _ = ui.ctx().accesskit_node_builder(te.id, |node| {
                                    node.set_label("编辑栏".to_string());
                                });
                                if te.changed() {
                                    ed.note_editor_text_change(ui.ctx(), menu_open);
                                    clear_pick = true;
                                    ed.help_dismissed_at = None;
                                    ed.dv_error = None;
                                    if ed.mode == EditMode::Point {
                                        ed.mode = EditMode::Enter;
                                    }
                                    if st.editor.fx_expanded && !st.editor.fx_bar_height_manual {
                                        let next_content_h = measure_fx_edit_wrapped_height(
                                            ui.ctx(),
                                            ed,
                                            normal_color,
                                            fx_expanded_wrap_width(ed_rect.width(), scroll_alloc_w),
                                        );
                                        let next_h = fx_auto_card_height(
                                            next_content_h,
                                            fx_base_expanded_h,
                                            max_fx_h,
                                        );
                                        if (next_h - fx_card_h).abs() > 0.5 {
                                            ui.ctx().request_discard("fx_edit_auto_height");
                                        }
                                    }
                                }
                                if te.clicked()
                                    || te.drag_started()
                                    || (te.is_pointer_button_down_on()
                                        && ui.input(|i| i.pointer.primary_pressed()))
                                {
                                    clear_pick_interaction = true;
                                    ed.mode = EditMode::Edit;
                                }
                                if !chrome_owns_keys && (picked || ed.caret_override.is_some()) {
                                    let target = ed
                                        .caret_override
                                        .take()
                                        .unwrap_or(ed.caret)
                                        .min(ed.buf.chars().count());
                                    sync_text_edit_cursor(ui.ctx(), fx_id, (target, target));
                                    ed.caret = target;
                                    ed.text_selection = None;
                                    if picked {
                                        ed.typing_style = None;
                                    }
                                    ed.focus_requested = true;
                                } else if !chrome_owns_keys && let Some((s, e)) = ed.selection_override.take() {
                                    let len = ed.buf.chars().count();
                                    let (s, e) = (s.min(len), e.min(len));
                                    sync_text_edit_cursor(ui.ctx(), fx_id, (s, e));
                                    ed.caret = e;
                                    ed.text_selection = (s < e).then_some((s, e));
                                } else if !chrome_owns_keys
                                    && (te.has_focus()
                                        || te.clicked()
                                        || te.dragged()
                                        || te.changed()
                                        || menu_open
                                        || te.secondary_clicked())
                                    && let Some(te_st) = egui::TextEdit::load_state(ui.ctx(), fx_id)
                                {
                                    if let Some(r) = te_st.cursor.char_range() {
                                        ed.caret = r.primary.index;
                                        let (lo, hi) = (
                                            r.primary.index.min(r.secondary.index),
                                            r.primary.index.max(r.secondary.index),
                                        );
                                        ed.text_selection = (lo < hi).then_some((lo, hi));
                                        if !te.changed()
                                            && (ed.caret != prev_caret || ed.text_selection.is_some())
                                        {
                                            ed.typing_style = None;
                                        }
                                    }
                                }
                                if ed.buf.starts_with('=')
                                    && ed.caret != layout_caret
                                    && analyze_formula_parens(&ed.buf, layout_caret)
                                        != analyze_formula_parens(&ed.buf, ed.caret)
                                {
                                    ui.ctx().request_discard("fx_paren_highlight");
                                }
                                ed.sync_help_dismissed();
                                if !chrome_owns_keys && (ed.focus_requested || picked) {
                                    ensure_editor_focus_locked(ui.ctx(), fx_id);
                                    ed.focus_requested = picked && tab_pressed_before_help;
                                }
                                // 锁定编辑栏输入框的 Tab/方向键/Esc 焦点，防止 egui 在 ↑↓ 选候选/选引用或 Tab 补全时夺走焦点！
                                if !menu_open && !chrome_owns_keys && (te.has_focus() || ui.ctx().memory(|m| m.has_focus(fx_id))) {
                                    ui.ctx().memory_mut(|m| {
                                        m.set_focus_lock_filter(fx_id, FORMULA_EDIT_LOCK_FILTER);
                                    });
                                }
                                // 编辑栏键控：仅在非 IME 组字态下响应 Enter / Tab / Escape，并立即消费按键防止同帧 handle_keys 二次触发
                                if !alt_enter && !keys_blocked && (te.has_focus() || te.lost_focus())
                                {
                                    if !picked
                                        && let Some(mods) = ui.input(|i| crate::key_dispatch::press_modifiers(i, Key::Enter))
                                    {
                                        let shift = mods.shift;
                                        let ctrl = crate::key_dispatch::KeyFrameSnapshot::has_ctrl(mods);
                                        if ctrl && shift {
                                            st.editor.cse_pending = true;
                                            commit = true;
                                            commit_adv = None;
                                        } else if ctrl {
                                            commit_fill_sel = true;
                                        } else {
                                            commit = true;
                                            commit_adv = Some((if shift { -1 } else { 1 }, 0));
                                        }
                                        ui.ctx().input_mut(|i| {
                                            i.events.retain(|ev| {
                                                !matches!(
                                                    ev,
                                                    egui::Event::Key {
                                                        key: Key::Enter,
                                                        pressed: true,
                                                        ..
                                                    }
                                                )
                                            });
                                        });
                                    } else if !help_dismissed_now
                                        && ui.input(|i| i.key_pressed(Key::Escape))
                                    {
                                        cancel = true;
                                        ui.ctx().input_mut(|i| {
                                            i.events.retain(|ev| {
                                                !matches!(
                                                    ev,
                                                    egui::Event::Key {
                                                        key: Key::Escape,
                                                        pressed: true,
                                                        ..
                                                    }
                                                )
                                            });
                                        });
                                    } else if !show_suggestions0
                                        && !picked
                                        && let Some(mods) = ui.input(|i| crate::key_dispatch::press_modifiers(i, Key::Tab))
                                        && !crate::key_dispatch::KeyFrameSnapshot::has_ctrl(mods)
                                    {
                                        let shift = mods.shift;
                                        commit = true;
                                        commit_adv = Some((0, if shift { -1 } else { 1 }));
                                        ui.ctx().input_mut(|i| {
                                            i.events.retain(|ev| {
                                                !matches!(
                                                    ev,
                                                    egui::Event::Key {
                                                        key: Key::Tab,
                                                        pressed: true,
                                                        ..
                                                    }
                                                )
                                            });
                                        });
                                    }
                                }
                            }
                        }
                        if clear_pick {
                            host.clear_formula_pick_state();
                        } else if clear_pick_interaction {
                            host.clear_formula_pick_interaction();
                        }
                        let mut drew_formula_help = false;
                        if !commit
                            && !commit_fill_sel
                            && !cancel
                            && host
                                .ctx()
                                .editing
                                .as_ref()
                                .is_some_and(|ed| ed.spot == EditSpot::FormulaBar)
                        {
                            let help_unchanged = host
                                .ctx()
                                .editing
                                .as_ref()
                                .zip(help0_key.as_ref())
                                .is_some_and(|(ed, (b, c))| ed.caret == *c && ed.buf == *b);
                            let help_now = if help_unchanged {
                                help0
                            } else {
                                let recent = host.recent_fns_slice();
                                host.ctx().editing.as_ref().and_then(|ed| {
                                    formula_help_at_with_recent(&ed.buf, ed.caret, recent)
                                })
                            };
                            if let Some(h) = help_now {
                                let help_closed = host
                                    .ctx()
                                    .editing
                                    .as_ref()
                                    .is_some_and(|ed| ed.help_closed);
                                let show_suggestions = !host
                                    .ctx()
                                    .editing
                                    .as_ref()
                                    .is_some_and(|ed| ed.is_help_dismissed())
                                    && !h.suggestions.is_empty();
                                if !help_closed && (show_suggestions || h.signature.is_some()) {
                                    let (selected, pinned_pos) = host
                                        .ctx()
                                        .editing
                                        .as_ref()
                                        .map(|ed| (ed.complete_idx, ed.help_pos))
                                        .unwrap_or((0, None));
                                    let action = draw_formula_help(
                                        ui.ctx(),
                                        ed_rect,
                                        &h,
                                        selected,
                                        show_suggestions,
                                        pinned_pos,
                                    );
                                    drew_formula_help = !action.closed;
                                    if let Some(pos) = action.moved_pos {
                                        if let Some(ed) = host.ctx_mut().editing.as_mut() {
                                            ed.help_pos = Some(pos);
                                        }
                                    }
                                    if action.closed {
                                        if let Some(ed) = host.ctx_mut().editing.as_mut() {
                                            ed.close_help();
                                            ed.focus_requested = true;
                                        }
                                        ensure_editor_focus_locked(ui.ctx(), fx_id);
                                    } else if let Some(idx) = action.picked {
                                        host.apply_formula_help_pick_and_sync(
                                            ui.ctx(),
                                            fx_id,
                                            &h,
                                            idx,
                                            false,
                                        );
                                    } else if let Some(arg_idx) = action.clicked_arg {
                                        host.select_formula_help_arg(ui.ctx(), fx_id, arg_idx);
                                    } else if action.interacted
                                        && ui.ctx().input(|i| {
                                            i.pointer.any_down()
                                                || i.pointer.any_released()
                                                || i.raw_scroll_delta.length_sq() > 0.0
                                        })
                                    {
                                        if let Some(ed) = host.ctx_mut().editing.as_mut() {
                                            ed.focus_requested = true;
                                        }
                                        ensure_editor_focus_locked(ui.ctx(), fx_id);
                                    }
                                }
                            }
                        }
                        if !drew_formula_help {
                            clear_formula_help_rect(ui.ctx());
                        }
                        // 双击推荐函数（尤其 0 参函数或下方行）时，第二次点击落入 post-pick 宽限区：
                        // 网格已拦截穿透，这里同步保住编辑栏焦点，防止第二次点击使 fx_edit 失焦。
                        let absorbed_pos = ui.ctx().input(|i| {
                            (i.pointer.any_down() || i.pointer.any_released())
                                .then(|| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()))
                                .flatten()
                        });
                        let pointer_absorbed_by_help = !commit
                            && !commit_fill_sel
                            && !cancel
                            && host
                                .ctx()
                                .editing
                                .as_ref()
                                .is_some_and(|ed| ed.spot == EditSpot::FormulaBar)
                            && absorbed_pos
                                .is_some_and(|p| pointer_over_formula_help(ui.ctx(), p));
                        if pointer_absorbed_by_help {
                            if let Some(ed) = host.ctx_mut().editing.as_mut() {
                                ed.focus_requested = true;
                            }
                            ensure_editor_focus_locked(ui.ctx(), fx_id);
                        }
                        if (picked || arrow_pointed || help_dismissed_now)
                            && host
                                .ctx()
                                .editing
                                .as_ref()
                                .is_some_and(|ed| ed.spot == EditSpot::FormulaBar)
                        {
                            ensure_editor_focus_locked(ui.ctx(), fx_id);
                        }
                    } else {
                        let cur = idle_cur
                            .clone()
                            .unwrap_or_else(|| resolve_formula_bar_idle_text(host, r, c));
                        let fx_a11y = cur.clone();
                        if fx_expanded {
                            let inner_rect = ed_rect.shrink2(Vec2::new(4.0, 1.0));
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(inner_rect)
                                    .layout(egui::Layout::top_down(egui::Align::Min)),
                            );
                            let (doc_uid, sheet_idx, sheet_id) = {
                                let rd = host.ctx();
                                (rd.doc_uid, rd.sheet_idx, rd.wb.sheet(rd.sheet_idx).identity)
                            };
                            let wrap_w = fx_expanded_wrap_width(ed_rect.width(), scroll_alloc_w);
                            let reset_scroll = fx_idle_scroll_should_reset(
                                ui.ctx(),
                                (doc_uid, sheet_idx, sheet_id, r, c),
                            );
                            let mut sa = egui::ScrollArea::vertical()
                                .id_salt("fx_idle_scroll")
                                .max_height((ed_rect.height() - 2.0).max(20.0))
                                .auto_shrink([false, false])
                                .drag_to_scroll(false);
                            if reset_scroll {
                                sa = sa.vertical_scroll_offset(0.0);
                            }
                            let (resp, text_pos, galley_for_click) = sa
                                .show(&mut child, |ui| {
                                    let avail_w = ui.available_width().max(40.0);
                                    let galley = layout_fx_idle_expanded_galley(
                                        ui.ctx(),
                                        &cur,
                                        fx_pal.text,
                                        wrap_w,
                                    );
                                    let alloc_h = (galley.size().y + 4.0)
                                        .max((ed_rect.height() - 4.0).max(20.0));
                                    let (box_rect, resp) = ui.allocate_exact_size(
                                        Vec2::new(avail_w, alloc_h),
                                        Sense::click(),
                                    );
                                    let text_pos =
                                        egui::pos2(box_rect.left() + 4.0, box_rect.top() + 2.0);
                                    ui.painter().galley(text_pos, galley.clone(), fx_pal.text);
                                    (resp, text_pos, galley)
                                })
                                .inner;
                            let _ = ui.ctx().accesskit_node_builder(resp.id, move |node| {
                                node.set_role(egui::accesskit::Role::TextInput);
                                node.set_label("编辑栏".to_string());
                                node.set_value(fx_a11y.as_ref().to_string());
                            });
                            if resp.clicked() {
                                let click_caret = resp.interact_pointer_pos().map(|p| {
                                    galley_for_click.cursor_from_pos(p - text_pos).ccursor.index
                                });
                                host.focus_edit(EditSpot::FormulaBar);
                                if let (Some(idx), Some(ed)) =
                                    (click_caret, host.ctx_mut().editing.as_mut())
                                    && ed.buf == cur.as_ref()
                                {
                                    let clamped = idx.min(ed.buf.chars().count());
                                    ed.caret = clamped;
                                    ed.caret_override = Some(clamped);
                                }
                                ctx.request_discard("fx_label_click_focus");
                            }
                        } else {
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(ed_rect)
                                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            );
                            let resp = child
                                .add(
                                    egui::Label::new(
                                        egui::RichText::new(cur.as_ref())
                                            .family(egui::FontFamily::Proportional)
                                            .size(FX_IDLE_FONT_SIZE),
                                    )
                                    .truncate()
                                    .sense(Sense::click()),
                                )
                                .interact(Sense::click());
                            // UI-24.2/QA-05.1：编辑栏空闲时也要在 UIA 里是 Edit（Excel 就是这样），
                            // 只读实现是 Label，所以显式给 TextInput 角色 + 值（惰性闭包，无读屏器零分配）。
                            let _ = ui.ctx().accesskit_node_builder(resp.id, move |node| {
                                node.set_role(egui::accesskit::Role::TextInput);
                                node.set_label("编辑栏".to_string());
                                node.set_value(fx_a11y.as_ref().to_string());
                            });
                            if resp.clicked() {
                                host.focus_edit(EditSpot::FormulaBar);
                                ctx.request_discard("fx_label_click_focus");
                            }
                        }
                    }
                }
                if commit_fill_sel {
                    host.commit_edit_fill_selection();
                    if host.ctx().editing.is_none() {
                        clear_formula_help_rect(ctx);
                        for id in [egui::Id::new("fx_edit"), egui::Id::new("grid_edit")] {
                            if ctx.memory(|m| m.has_focus(id)) {
                                ctx.memory_mut(|m| m.surrender_focus(id));
                            }
                            ui_kit::reset_text_edit_ime_state(ctx, id);
                        }
                        ctx.request_discard("fx_edit_commit_fill");
                    } else {
                        ctx.request_discard("fx_edit_dv_error");
                    }
                } else if commit {
                    host.commit_edit(commit_adv);
                    if host.ctx().editing.is_none() {
                        clear_formula_help_rect(ctx);
                        for id in [egui::Id::new("fx_edit"), egui::Id::new("grid_edit")] {
                            if ctx.memory(|m| m.has_focus(id)) {
                                ctx.memory_mut(|m| m.surrender_focus(id));
                            }
                            ui_kit::reset_text_edit_ime_state(ctx, id);
                        }
                        ctx.request_discard("fx_edit_commit");
                    } else {
                        ctx.request_discard("fx_edit_dv_error");
                    }
                } else if cancel {
                    host.cancel_edit();
                    clear_formula_help_rect(ctx);
                    for id in [egui::Id::new("fx_edit"), egui::Id::new("grid_edit")] {
                        if ctx.memory(|m| m.has_focus(id)) {
                            ctx.memory_mut(|m| m.surrender_focus(id));
                        }
                        ui_kit::reset_text_edit_ime_state(ctx, id);
                    }
                    ctx.request_discard("fx_edit_cancel");
                } else if fx_click {
                    // Excel 的 fx 打开插入函数向导；不在这里直接抢编辑栏焦点。
                    host.open_fn_wizard();
                }
                // 编辑栏底部可拖动调高热区（34..=max_fx_h）
                let fx_resize_rect = Rect::from_min_max(
                    egui::pos2(rect.left(), rect.bottom() - 3.5),
                    egui::pos2(rect.right(), rect.bottom() + 1.5),
                );
                let fx_rs = ui
                    .interact(fx_resize_rect, egui::Id::new("fx_bar_vsplit"), Sense::drag())
                    .on_hover_cursor(egui::CursorIcon::ResizeVertical);
                if fx_rs.hovered() || fx_rs.dragged() {
                    painter.hline(
                        rect.x_range(),
                        rect.bottom() - 0.5,
                        Stroke::new(1.5_f32, fx_pal.accent),
                    );
                    let grip = Rect::from_center_size(
                        egui::pos2(rect.center().x, rect.bottom() - 1.5),
                        Vec2::new(32.0, 3.0),
                    );
                    painter.rect_filled(grip, 1.5, fx_pal.accent);
                }
                if fx_rs.dragged() {
                    let target_h = fx_rs
                        .interact_pointer_pos()
                        .or_else(|| ui.ctx().pointer_latest_pos())
                        .map(|p| p.y - rect.top())
                        .unwrap_or(fx_card_h + fx_rs.drag_delta().y);
                    let next = target_h.clamp(ui_kit::FX_H, max_fx_h);
                    let st = host.ctx_mut();
                    let changed = if next <= ui_kit::FX_H + 8.0 {
                        let c = st.editor.fx_expanded || st.editor.fx_bar_height_manual;
                        st.editor.fx_expanded = false;
                        st.editor.fx_bar_height_manual = false;
                        c
                    } else {
                        let c = !st.editor.fx_expanded
                            || !st.editor.fx_bar_height_manual
                            || (st.editor.fx_bar_height - next).abs() > 0.5;
                        st.editor.fx_expanded = true;
                        st.editor.fx_bar_height = next;
                        st.editor.fx_bar_height_manual = true;
                        c
                    };
                    if changed {
                        ctx.request_discard("fx_bar_resize");
                    }
                }
                ui.allocate_rect(rect, Sense::hover());
            });
    } else {
        clear_fx_idle_expanded_galley_cache(ctx);
    }
    host.draw_notice_banner(ctx);

    fx_grid_preview
}

// ============================================================================
// 6. Phase 4, Phase 5 & Phase 6
// ============================================================================

/// 帧阶段 4：底部状态栏、工作表底栏、协作光标广播与左右侧边栏（文件树/AI/批注/透视/图表）。
pub(crate) fn update_phase4_status_bar_and_sidebars(
    host: &mut impl FramePipelineHost,
    ctx: &egui::Context,
) {
    // ---- 状态栏（22px，最底部） ----
    // 悬浮卡片外壳：状态栏不再是一条带上边线的灰带，直接坐在页面底色上。
    let status_pal = theme::palette();
    let show_start = host.ctx().workspace.show_start;
    let mut stat_popup_payload: Option<(u8, StatNumberSep, StatusStatsSnapshot)> = None;
    let mut appearance_anchor: Option<Rect> = None;
    let mut spotlight_anchor: Option<Rect> = None;
    let mut zoom_anchor: Option<Rect> = None;
    egui::TopBottomPanel::bottom("statusbar")
        .show_separator_line(false)
        .exact_height(if show_start {
            0.0
        } else {
            crate::tokens::size::STATUS_H
        })
        .frame(egui::Frame::NONE.fill(status_pal.status_bg))
        .show(ctx, |ui| {
            if host.ctx().workspace.show_start {
                return;
            }
            let bar = ui.max_rect();
            let sb_hairline = if status_pal.theme == theme::AppTheme::HighContrast {
                1.0
            } else {
                (1.0 / ctx.pixels_per_point()).min(1.0)
            };
            ui.painter().hline(
                bar.x_range(),
                bar.top() + sb_hairline * 0.5,
                Stroke::new(sb_hairline, status_pal.chrome_separator()),
            );
            let mut stat_mask = host.ctx().app.prefs.stat_mask;
            let mut stat_sep = StatNumberSep::from_u8(host.ctx().app.prefs.stat_num_sep);
            let query_mask = if stat_mask == 0 && status_stats_popup_open(ui.ctx()) {
                0b11_1111
            } else {
                stat_mask
            };
            let (stat, area) = host.selection_stats_label_cached(ui.ctx(), query_mask);
            let stat_for_dump = if stat_mask == 0 { "" } else { stat.as_str() };
            let stat_snapshot =
                cached_status_stats(host.ctx().caches, &stat, stat_mask, stat_sep, area);
            let mut stat_copy_text: Option<String> = None;
            // UI-25 证据：无界面验收时把状态栏这一帧的统计文本、选区与隐藏标记落盘，
            // 用于对照 Excel UIA 实测口径（截图在 RDP 下不可用）。
            if let Some(path) = debug_flags::var("SC_STAT_DUMP") {
                let rects = host.sel_rects();
                let rd = host.ctx();
                let sh = rd.wb.sheet(rd.sheet_idx);
                let hidden = stats_hidden_rows(sh);
                let mut hr: Vec<u32> = sh.hidden_rows_user.iter().copied().collect();
                let mut hf: Vec<u32> = sh.hidden_rows.iter().copied().collect();
                let mut hc: Vec<u32> = sh.hidden_cols.iter().copied().collect();
                let mut hs: Vec<u32> = hidden.iter().copied().collect();
                for v in [&mut hr, &mut hf, &mut hc, &mut hs] {
                    v.sort_unstable();
                }
                let body = format!(
                    "sheet={}\nrects={:?}\nmask={}\nhidden_rows_user={:?}\nhidden_rows={:?}\nhidden_cols={:?}\nhidden_for_stats={:?}\nstat={}\n",
                    sh.name, rects, stat_mask, hr, hf, hc, hs, stat_for_dump
                );
                let _ = std::fs::write(path, body);
            }
            let mut tools_rect = bar;
            let skipped = stat_snapshot.acc.as_ref().filter(|_| stat_mask != 0)
                .map_or(0, |acc| acc.skipped_manual);
            let feedback = status_feedback::Feedback::new(
                ui, &host.ctx(), host.recent_fns_slice(), skipped,
            );
            let has_alert_actions = {
                let rd = host.ctx();
                rd.doc.calc.manual_calc
                    || status_cycle_target(&rd)
                    .is_some()
                    || !rd.doc.collab.cancelled_offline_drafts.is_empty()
                    || rd.doc.collab.cancelled_offline_drafts_dropped > 0
            };
            let pinned = feedback.preferred_width(ui);
            let alert_space = if has_alert_actions { (bar.width() - 348.0 - pinned).clamp(0.0, 108.0) } else { 0.0 };
            tools_rect.min.x += (pinned + alert_space)
                .max(if has_alert_actions { 172.0 } else { 132.0 });
            let tools = ui.scope_builder(
                egui::UiBuilder::new()
                    .id_salt("status_tools")
                    .max_rect(tools_rect)
                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
                |ui| {
                    ui.shrink_clip_rect(tools_rect);
                    if bar.width() < 900.0 {
                        ui.spacing_mut().item_spacing.x = 3.0;
                    }
                    ui.add_space(8.0);
                    // 状态栏只有 22px 高：控件一律压到 18px，否则按钮会顶出面板底边
                    ui.spacing_mut().interact_size.y = 18.0;
                    // 缩放百分比（点击弹出预设/自定义缩放面板，右键快速重置为 100%）
                    let (cur_zoom, zoom_doc_uid, zoom_wb_epoch, zoom_sheet_identity, editing_now) = {
                        let rd = host.ctx();
                        (
                            rd.doc.view.zoom,
                            rd.doc_uid,
                            rd.workspace.wb_epoch,
                            rd.wb.sheets.get(rd.sheet_idx).map_or(0, |s| s.identity),
                            rd.editing.is_some(),
                        )
                    };
                    let ztext = format!("{:.0}%", cur_zoom * 100.0);
                    let zoom_pop_open = status_zoom_popover_open(ui.ctx());
                    let (zr, zresp) = ui.allocate_exact_size(Vec2::new(52.0, 18.0), Sense::click());
                    zoom_anchor = Some(zr);
                    if zresp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    let z_hov = ui_kit::anim_hover(
                        ui.ctx(),
                        zresp.id.with("hov"),
                        zoom_pop_open || zresp.hovered(),
                    );
                    let z_bg = if zresp.is_pointer_button_down_on() {
                        status_pal.pressed
                    } else if zoom_pop_open {
                        status_pal.accent_tint
                    } else {
                        ui_kit::lerp_color(Color32::TRANSPARENT, status_pal.hover_on_page, z_hov)
                    };
                    if z_bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(zr, 3.0, z_bg);
                    }
                    let z_text_col = if zoom_pop_open {
                        status_pal.accent
                    } else {
                        status_pal.text
                    };
                    let zoom_font = FontId::new(
                        11.0,
                        crate::system_fonts::tabular_family_in(
                            ui.ctx(),
                            false,
                            egui::FontFamily::Monospace,
                        ),
                    );
                    ui.painter().text(
                        egui::pos2(zr.center().x - 4.0, zr.center().y),
                        Align2::CENTER_CENTER,
                        ztext,
                        zoom_font,
                        z_text_col,
                    );
                    let z_caret_c = egui::pos2(zr.right() - 7.0, zr.center().y);
                    let z_caret_dy = if zoom_pop_open { -1.5 } else { 1.5 };
                    let z_caret_col = if zoom_pop_open {
                        status_pal.accent
                    } else if zresp.hovered() {
                        status_pal.text
                    } else {
                        status_pal.text_weak
                    };
                    ui.painter().add(egui::Shape::line(
                        vec![
                            z_caret_c + Vec2::new(-2.5, -z_caret_dy * 0.5),
                            z_caret_c + Vec2::new(0.0, z_caret_dy),
                            z_caret_c + Vec2::new(2.5, -z_caret_dy * 0.5),
                        ],
                        Stroke::new(ui_kit::CARET_STROKE_W, z_caret_col),
                    ));
                    ui_kit::focus_ring(ui, &zresp, zr, 3.0);
                    ui_kit::a11y_name(
                        &zresp,
                        crate::i18n::pick("缩放比例", "Zoom Level"),
                        true,
                        Some(zoom_pop_open),
                    );
                    let zresp = zresp.on_hover_text(crate::i18n::pick(
                        "缩放比例（点击选择预设或自定义，右键重置为 100%）",
                        "Zoom level (click for presets or custom, right-click to reset to 100%)",
                    ));
                    if zresp.clicked() {
                        close_status_appearance_popover(ui.ctx());
                        close_status_stats_popup(ui.ctx());
                        crate::spotlight::close_popover(ui.ctx());
                        toggle_status_zoom_popover(
                            ui.ctx(),
                            zr,
                            zoom_doc_uid,
                            zoom_wb_epoch,
                            zoom_sheet_identity,
                            cur_zoom,
                            !editing_now,
                        );
                    } else if zresp.secondary_clicked() {
                        close_status_zoom_popover(ui.ctx());
                        host.set_zoom(1.0);
                    }
                    // 从右往左布局，让百分比紧邻缩放控件；超窄屏下折叠滑杆仅保留 - / % / +。
                    let z_now = host.ctx().doc.view.zoom;
                    if zoom_step_button(ui, true, z_now < 4.0).clicked() {
                        close_status_zoom_popover(ui.ctx());
                        host.set_zoom(z_now + 0.1);
                    }
                    if bar.width() >= 680.0 && tools_rect.width() >= 560.0 {
                        let mut zoom = host.ctx().doc.view.zoom;
                        if zoom_bar(ui, &mut zoom) {
                            close_status_zoom_popover(ui.ctx());
                            host.set_zoom_interactive(zoom, ui.ctx());
                        }
                    }
                    let z_now = host.ctx().doc.view.zoom;
                    if zoom_step_button(ui, false, z_now > 0.1).clicked() {
                        close_status_zoom_popover(ui.ctx());
                        host.set_zoom(z_now - 0.1);
                    }
                    // 外观快捷浮窗触发按钮（带强调色圆点与清晰主题语义，点击展开快捷外观面板，右键一键循环主题）
                    let cur_theme = theme::AppTheme::from_u8(host.ctx().app.prefs.theme);
                    let cur_accent = theme::AppAccent::from_u8(host.ctx().app.prefs.accent);
                    let theme_compact = bar.width() < 1040.0 || tools_rect.width() < 680.0;
                    let theme_short = if cur_theme == theme::AppTheme::System {
                        crate::i18n::pick("主题：系统", "Theme: Sys")
                    } else {
                        cur_theme.short_label()
                    };
                    let appearance_open = status_appearance_popover_open(ui.ctx());
                    let theme_btn_w = if theme_compact {
                        22.0
                    } else {
                        let tw = ui
                            .painter()
                            .layout_no_wrap(
                                theme_short.to_owned(),
                                FontId::proportional(11.0),
                                status_pal.text,
                            )
                            .size()
                            .x;
                        (tw + 22.0).max(50.0)
                    };
                    let (tr_rect, theme_response) =
                        ui.allocate_exact_size(Vec2::new(theme_btn_w, 18.0), Sense::click());
                    appearance_anchor = Some(tr_rect);
                    let th_hov = ui_kit::anim_hover(
                        ui.ctx(),
                        theme_response.id.with("hov"),
                        appearance_open || theme_response.hovered(),
                    );
                    let th_bg = if theme_response.is_pointer_button_down_on() {
                        status_pal.pressed
                    } else if appearance_open {
                        status_pal.accent_tint
                    } else {
                        ui_kit::lerp_color(Color32::TRANSPARENT, status_pal.hover_on_page, th_hov)
                    };
                    if th_bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(tr_rect, 3.0, th_bg);
                    }
                    let swatch_col = if status_pal.theme == theme::AppTheme::HighContrast {
                        status_pal.accent
                    } else {
                        cur_accent.swatch_color(status_pal.theme.is_dark())
                    };
                    let dot_c = egui::pos2(
                        if theme_compact {
                            tr_rect.center().x
                        } else {
                            tr_rect.left() + 8.0
                        },
                        tr_rect.center().y,
                    );
                    ui.painter().circle_filled(dot_c, 3.2, swatch_col);
                    if !theme_compact {
                        ui.painter().text(
                            egui::pos2(tr_rect.left() + 15.0, tr_rect.center().y),
                            Align2::LEFT_CENTER,
                            theme_short,
                            FontId::proportional(11.0),
                            if appearance_open {
                                status_pal.accent
                            } else {
                                ui_kit::lerp_color(status_pal.text_weak, status_pal.text, th_hov)
                            },
                        );
                    }
                    ui_kit::a11y_name(
                        &theme_response,
                        crate::i18n::pick("切换主题", "Switch Theme"),
                        true,
                        Some(appearance_open),
                    );
                    ui_kit::focus_ring(ui, &theme_response, theme_response.rect, 3.0);
                    let theme_tip = if crate::i18n::is_en() {
                        if cur_theme == theme::AppTheme::System {
                            format!(
                                "Appearance & Theme: System ({}; click for quick settings, right-click to cycle)",
                                cur_theme.resolve().label()
                            )
                        } else {
                            format!(
                                "Appearance & Theme: {} (click for quick settings, right-click to cycle)",
                                cur_theme.label()
                            )
                        }
                    } else if cur_theme == theme::AppTheme::System {
                        format!(
                            "外观与主题：跟随系统（当前：{}；点击打开快捷设置，右键切换下一主题）",
                            cur_theme.resolve().label()
                        )
                    } else {
                        format!(
                            "外观与主题：{}（点击打开快捷设置，右键切换下一主题）",
                            cur_theme.label()
                        )
                    };
                    let theme_response = theme_response.on_hover_text(theme_tip);
                    if theme_response.clicked() {
                        close_status_zoom_popover(ui.ctx());
                        crate::spotlight::close_popover(ui.ctx());
                        toggle_status_appearance_popover(ui.ctx(), tr_rect);
                    } else if theme_response.secondary_clicked() {
                        close_status_appearance_popover(ui.ctx());
                        let st = host.ctx_mut();
                        st.app.prefs.theme = cur_theme.next() as u8;
                        st.app.prefs.save();
                    }
                    ui.add_space(4.0);
                    let (sep_t, _) = ui.allocate_exact_size(Vec2::new(1.0, 12.0), Sense::hover());
                    ui.painter().rect_filled(sep_t, 0.0, status_pal.chrome_separator());
                    ui.add_space(4.0);
                    // 三个视图按钮（统一 18px 高度 + ui_icons 矢量图标）
                    let (vr, _) = ui.allocate_exact_size(Vec2::new(72.0, 18.0), Sense::hover());
                    for (i, (tip, ic)) in [
                        (crate::i18n::pick("普通", "Normal"), Icon::NormalView),
                        (crate::i18n::pick("页面布局", "Page Layout"), Icon::PageLayout),
                        (crate::i18n::pick("分页预览", "Page Break Preview"), Icon::PageBreak),
                    ]
                    .iter()
                    .enumerate()
                    {
                        let b = Rect::from_min_size(
                            egui::pos2(vr.left() + i as f32 * 24.0, vr.top()),
                            Vec2::new(24.0, 18.0),
                        );
                        let resp = ui.interact(b, egui::Id::new(("viewbtn", i)), Sense::click());
                        let on = host.ctx().doc.view.view_mode == i as u8;
                        let v_hov = ui_kit::anim_hover(
                            ui.ctx(),
                            resp.id.with("hov"),
                            !on && resp.hovered(),
                        );
                        let v_on = ui_kit::anim_toggle(ui.ctx(), resp.id.with("on"), on);
                        let hov_bg = ui_kit::lerp_color(
                            Color32::TRANSPARENT,
                            status_pal.hover_on_page,
                            v_hov,
                        );
                        let fill = ui_kit::lerp_color(hov_bg, status_pal.accent_tint, v_on);
                        if fill != Color32::TRANSPARENT {
                            ui.painter().rect_filled(b.shrink(1.0), 3.0, fill);
                        }
                        let col = ui_kit::lerp_color(
                            ui_kit::lerp_color(status_pal.text_weak, status_pal.text, v_hov),
                            status_pal.accent,
                            v_on,
                        );
                        ui_icons::draw_mono(
                            ui.painter(),
                            Rect::from_center_size(b.center(), Vec2::splat(13.0)),
                            *ic,
                            col,
                        );
                        ui_kit::a11y_name(&resp, tip, true, Some(on));
                        ui_kit::focus_ring(ui, &resp, b, 3.0);
                        let resp = resp.on_hover_text(*tip);
                        if resp.clicked() {
                            let st = host.ctx_mut();
                            if st.doc.view.select_view_mode(i as u8, &st.wb.sheet(*st.sheet_idx).page) {
                                host.ensure_visible();
                            }
                        }
                    }
                    ui.add_space(4.0);
                    let (sep_v, _) = ui.allocate_exact_size(Vec2::new(1.0, 12.0), Sense::hover());
                    ui.painter().rect_filled(sep_v, 0.0, status_pal.chrome_separator());
                    ui.add_space(4.0);
                    let spot_on = host.ctx().app.prefs.spotlight;
                    let spot_pop_open = crate::spotlight::is_popover_open(ui.ctx());
                    let spot_indicator =
                        crate::spotlight::indicator_color(&host.ctx().app.prefs, status_pal);
                    let has_custom_spot = host.ctx().app.prefs.spotlight_color.is_some();
                    let compact = bar.width() < 1120.0 || tools_rect.width() < 740.0;
                    let spot_lbl = crate::i18n::pick("聚光灯", "Spotlight");
                    let main_w = if compact {
                        22.0
                    } else if crate::i18n::is_en() {
                        72.0
                    } else {
                        58.0
                    };
                    let arrow_w = 14.0;
                    let (pill_r, _) = ui.allocate_exact_size(
                        Vec2::new(main_w + arrow_w, 18.0),
                        Sense::hover(),
                    );
                    spotlight_anchor = Some(pill_r);
                    let sb_r = Rect::from_min_size(pill_r.min, Vec2::new(main_w, 18.0));
                    let arrow_r = Rect::from_min_size(
                        egui::pos2(sb_r.right(), pill_r.top()),
                        Vec2::new(arrow_w, 18.0),
                    );
                    let sb_resp = ui.interact(
                        sb_r,
                        egui::Id::new("status_spotlight_toggle"),
                        Sense::click(),
                    );
                    let arrow_resp = ui.interact(
                        arrow_r,
                        egui::Id::new("status_spotlight_settings"),
                        Sense::click(),
                    );
                    let pair_hov = sb_resp.hovered() || arrow_resp.hovered();
                    if pair_hov {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    let spot_hov = ui_kit::anim_hover(
                        ui.ctx(),
                        sb_resp.id.with("hov"),
                        !spot_on && !spot_pop_open && sb_resp.hovered(),
                    );
                    let arrow_hov = ui_kit::anim_hover(
                        ui.ctx(),
                        arrow_resp.id.with("hov"),
                        !spot_pop_open && arrow_resp.hovered(),
                    );
                    let spot_t = ui_kit::anim_toggle(ui.ctx(), sb_resp.id.with("on"), spot_on);
                    let spot_bg = ui_kit::lerp_color(
                        ui_kit::lerp_color(
                            Color32::TRANSPARENT,
                            status_pal.hover_on_page,
                            spot_hov,
                        ),
                        status_pal.accent_tint,
                        spot_t,
                    );
                    if spot_bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(
                            sb_r,
                            egui::CornerRadius { nw: 4, sw: 4, ne: 0, se: 0 },
                            spot_bg,
                        );
                    }
                    let arrow_bg = if spot_pop_open {
                        status_pal.accent_tint
                    } else if arrow_hov > 0.01 {
                        ui_kit::lerp_color(
                            Color32::TRANSPARENT,
                            status_pal.hover_on_page,
                            arrow_hov,
                        )
                    } else if spot_on {
                        status_pal.accent_tint
                    } else {
                        Color32::TRANSPARENT
                    };
                    if arrow_bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(
                            arrow_r,
                            egui::CornerRadius { nw: 0, sw: 0, ne: 4, se: 4 },
                            arrow_bg,
                        );
                    }
                    if pair_hov || spot_pop_open {
                        let sep_col = if spot_pop_open {
                            status_pal.accent.gamma_multiply(0.45)
                        } else {
                            status_pal.chrome_separator()
                        };
                        ui.painter().rect_stroke(
                            pill_r,
                            4.0,
                            Stroke::new(1.0_f32, sep_col),
                            egui::StrokeKind::Inside,
                        );
                        ui.painter().line_segment(
                            [
                                egui::pos2(arrow_r.left(), pill_r.top() + 3.0),
                                egui::pos2(arrow_r.left(), pill_r.bottom() - 3.0),
                            ],
                            Stroke::new(1.0_f32, sep_col),
                        );
                    }
                    let spot_col = ui_kit::lerp_color(
                        ui_kit::lerp_color(status_pal.text_weak, status_pal.text, spot_hov),
                        status_pal.accent,
                        spot_t,
                    );
                    let icon_rect = Rect::from_center_size(
                        egui::pos2(
                            if compact {
                                sb_r.center().x
                            } else {
                                sb_r.left() + 10.0
                            },
                            sb_r.center().y - if has_custom_spot || spot_on { 1.0 } else { 0.0 },
                        ),
                        Vec2::splat(12.0),
                    );
                    ui_icons::draw(ui.painter(), icon_rect, Icon::Spotlight, spot_col);
                    if has_custom_spot || spot_on {
                        let bar_rect = Rect::from_min_size(
                            egui::pos2(icon_rect.left(), sb_r.bottom() - 2.5),
                            Vec2::new(icon_rect.width(), 2.0),
                        );
                        ui.painter().rect_filled(bar_rect, 1.0, spot_indicator);
                    }
                    ui_kit::focus_ring(ui, &sb_resp, sb_r, 4.0);
                    ui_kit::a11y_name(&sb_resp, spot_lbl, true, Some(spot_on));
                    if !compact {
                        ui.painter().text(
                            egui::pos2(sb_r.left() + 20.0, sb_r.center().y),
                            Align2::LEFT_CENTER,
                            spot_lbl,
                            FontId::proportional(11.0),
                            spot_col,
                        );
                    }
                    // 右侧小三角：点击展开聚光灯颜色与样式浮层
                    let ac = arrow_r.center();
                    let arrow_ink = if spot_pop_open {
                        status_pal.accent
                    } else if arrow_resp.hovered() || spot_on {
                        status_pal.text
                    } else {
                        status_pal.text_weak
                    };
                    let dy = if spot_pop_open { -2.0 } else { 2.0 };
                    ui.painter().add(egui::Shape::line(
                        vec![
                            ac + Vec2::new(-3.0, -dy * 0.5),
                            ac + Vec2::new(0.0, dy),
                            ac + Vec2::new(3.0, -dy * 0.5),
                        ],
                        Stroke::new(1.3_f32, arrow_ink),
                    ));
                    ui_kit::focus_ring(ui, &arrow_resp, arrow_r, 4.0);
                    ui_kit::a11y_name(
                        &arrow_resp,
                        crate::i18n::pick("聚光灯设置", "Spotlight Settings"),
                        true,
                        Some(spot_pop_open),
                    );
                    let sb_resp = sb_resp.on_hover_text(crate::i18n::pick(
                        "阅读聚光灯：高亮选中行与列（点击开关，点击右侧箭头或右键自定义颜色与样式）",
                        "Reading Spotlight: highlight selected rows and columns (click to toggle, arrow or right-click to customize)",
                    ));
                    let arrow_resp = arrow_resp.on_hover_text(crate::i18n::pick(
                        "聚光灯颜色、高亮方式与浓度设置",
                        "Spotlight color, highlight mode, and opacity settings",
                    ));
                    if sb_resp.clicked() {
                        host.toggle_spotlight();
                    } else if sb_resp.secondary_clicked() || arrow_resp.clicked() {
                        close_status_appearance_popover(ui.ctx());
                        close_status_zoom_popover(ui.ctx());
                        crate::spotlight::toggle_popover(
                            ui.ctx(),
                            pill_r,
                            crate::spotlight::PopoverPlacement::AboveRight,
                            crate::spotlight::PopoverSource::StatusBar,
                        );
                    }
                    host.draw_audit_status_pill(ui);
                    host.draw_backup_status_pill(ui);
                    let links_len = host.ctx().wb.links.len();
                    if links_len > 0 {
                        ui.add_space(8.0);
                        let xl_txt = if crate::i18n::is_en() {
                            format!("Links {links_len}")
                        } else {
                            format!("外部链接 {links_len}")
                        };
                        if ui
                            .add(
                                egui::Label::new(
                                    egui::RichText::new(xl_txt)
                                        .size(11.0)
                                        .color(status_pal.text),
                                )
                                .sense(Sense::click()),
                            )
                            .on_hover_text(crate::i18n::pick(
                                "点击管理外部工作簿链接（更新 / 更改源 / 断开）",
                                "Click to manage external workbook links (Update / Change Source / Break)",
                            ))
                            .clicked()
                        {
                            host.ctx_mut().dialogs.formula.xlink_dlg = true;
                        }
                    }
                    let load_tag: Option<(String, crate::app_state::StatusLevel, Color32)> = {
                        let rd = host.ctx();
                        rd.doc.load.load_diag.as_ref().and_then(|d| {
                            status_bar_load_tag(
                                rd.wb,
                                d,
                                host.is_biff8_compat_inplace_open(d),
                                status_pal,
                            )
                        })
                    };
                    if let Some((tag, lvl, col)) = load_tag {
                        ui.add_space(8.0);
                        let (pill_bg, pill_stroke) = match lvl {
                            crate::app_state::StatusLevel::Error => (
                                status_pal.err_bg,
                                egui::Stroke::new(1.0_f32, status_pal.err_fg.gamma_multiply(0.35)),
                            ),
                            crate::app_state::StatusLevel::Warn => (
                                status_pal.warn_bg,
                                egui::Stroke::new(1.0_f32, status_pal.warn_fg.gamma_multiply(0.35)),
                            ),
                            crate::app_state::StatusLevel::Info => {
                                (Color32::TRANSPARENT, egui::Stroke::NONE)
                            }
                        };
                        let clicked = egui::Frame::NONE
                            .fill(pill_bg)
                            .stroke(pill_stroke)
                            .corner_radius(egui::CornerRadius::same(4))
                            .inner_margin(egui::Margin::symmetric(5, 1))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    let (ir, ire) = ui.allocate_exact_size(
                                        Vec2::splat(11.0),
                                        Sense::click(),
                                    );
                                    crate::small_dialogs::workspace_info::draw_status_level_icon(
                                        ui.painter(),
                                        ir,
                                        lvl,
                                        col,
                                    );
                                    let lre = ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(tag).size(11.0).color(col),
                                        )
                                        .sense(Sense::click()),
                                    );
                                    ire.union(lre)
                                })
                                .inner
                            })
                            .inner
                            .on_hover_text(crate::i18n::pick(
                                "点击重新查看工作簿加载诊断详情",
                                "Click to view workbook load diagnostics",
                            ))
                            .clicked();
                        if clicked {
                            host.ctx_mut().doc.load.show_load_diag = true;
                        }
                    }
                    // 选区统计放在视图按钮左侧（与 Excel / WPS 一致），支持统计菜单弹窗与逐项左键单击复制
                    if let Some(copied) = draw_status_bar_stats(
                        ui,
                        status_pal,
                        &mut stat_mask,
                        &mut stat_sep,
                        &stat,
                        &stat_snapshot,
                    ) {
                        stat_copy_text = Some(copied);
                    }
                },
            );
            let mut left_rect = bar;
            left_rect.max.x = (tools.response.rect.left() - 4.0).max(tools_rect.left());
            // 模式、分组与筛选保持固定，状态消息横向滚动时也不会藏起来。
            let mut indicators = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("status_feedback")
                    .max_rect(left_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            indicators.shrink_clip_rect(left_rect);
            {
                let ui = &mut indicators;
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.spacing_mut().interact_size.y = 18.0;
                ui.spacing_mut().button_padding = egui::vec2(5.0, 1.0);
                ui.add_space(8.0);
                // 模式文字本身也是统计菜单的右键入口。
                let status_hover = {
                    let rd = host.ctx();
                    if !feedback.hint.is_empty() {
                        feedback.hint.to_string()
                    } else if rd.status.is_empty()
                        || rd.status == "就绪"
                        || (rd.editing.is_none()
                            && crate::cell_edit::is_editing_session_status(rd.status))
                    {
                        crate::i18n::pick("就绪", "Ready").to_string()
                    } else {
                        crate::i18n::tr_status(rd.status)
                    }
                };
                ui.label(
                    egui::RichText::new(feedback.mode)
                        .size(11.0)
                        .color(if host.ctx().editing.is_some() {
                            status_pal.info_fg
                        } else {
                            status_pal.text_weak
                        }),
                )
                .on_hover_text(feedback.tooltip(&status_hover))
                .context_menu(|ui| {
                    // 全部取消勾选时普通帧不查询统计，右键「就绪」也不走统计图标的弹层。
                    // 只在此菜单实际打开期间按当前选区查询，保持后台计算与缓存校验语义。
                    let refreshed;
                    let snapshot = if stat_mask == 0 {
                        let (label, area) = host.selection_stats_label_cached(ui.ctx(), 0b11_1111);
                        refreshed = cached_status_stats(host.ctx().caches, &label, stat_mask, stat_sep, area);
                        &refreshed
                    } else {
                        &stat_snapshot
                    };
                    if let Some(copied) =
                        stats_mask_menu(ui, &mut stat_mask, &mut stat_sep, snapshot)
                    {
                        stat_copy_text = Some(copied);
                    }
                });
                let (ungroup, popup) = feedback.draw(ui, &host.ctx());
                if ungroup {
                    let st = host.ctx_mut();
                    st.interaction.clear_sheet_group();
                    *st.status = crate::i18n::pick("已取消工作表分组", "Sheets ungrouped").into();
                    ctx.request_repaint();
                }
                if popup {
                    host.ctx_mut().chrome.dialog_modal = true;
                }
            }
            left_rect.min.x = (indicators.min_rect().right() + 4.0).min(left_rect.right());
            let mut messages = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("status_messages")
                    .max_rect(left_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            messages.shrink_clip_rect(left_rect);
            egui::ScrollArea::horizontal()
                .id_salt("status_alerts")
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .auto_shrink([false, false])
                .show(&mut messages, |ui| {
                    ui.horizontal_centered(|ui| {
                        let collab_pill_spec = {
                            let rd = host.ctx();
                            let status = crate::collab_session::compute_collab_save_status(
                                rd.doc_uid,
                                rd.doc_gen,
                                rd.wb,
                                rd.net.as_ref(),
                                rd.tasks,
                                &rd.doc.collab,
                            );
                            let has_local_copy = !host.is_delegated_collab_client() && rd.wb.path.is_some();
                            let draft = has_uncommitted_input(&rd)
                                && matches!(
                                    status,
                                    crate::collab_session::CollabSaveStatus::GuestSyncedWaitingHostSave { .. }
                                        | crate::collab_session::CollabSaveStatus::GuestSyncedHostSaved { .. }
                                );
                            if draft {
                                Some(guest_draft_pill_spec(has_local_copy, status_pal))
                            } else {
                                collab_save_status_pill_spec(&status, has_local_copy, status_pal)
                            }
                        };
                        if let Some(spec) = collab_pill_spec {
                            ui.add_space(4.0);
                            let sense = if spec.clickable {
                                Sense::click()
                            } else {
                                Sense::hover()
                            };
                            let pill_resp = egui::Frame::NONE
                                .fill(spec.fill)
                                .stroke(egui::Stroke::new(1.0_f32, spec.border))
                                .corner_radius(egui::CornerRadius::same(4))
                                .inner_margin(egui::Margin::symmetric(6, 1))
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&spec.text)
                                                .size(11.0)
                                                .color(spec.fg),
                                        )
                                        .sense(sense),
                                    )
                                })
                                .inner;
                            ui_kit::a11y_name(&pill_resp, &spec.text, spec.clickable, None);
                            let pill_resp = pill_resp.on_hover_text(spec.tooltip);
                            if spec.clickable {
                                if pill_resp.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if pill_resp.clicked() {
                                    host.ctx_mut().dialogs.collab_chart_app.members_open = true;
                                }
                            }
                        }
                        let show_updating = {
                            let rd = host.ctx();
                            !rd.doc.calc.manual_calc && rd.tasks.recalc_pending()
                        };
                        if show_updating {
                            ui.add_space(8.0);
                            ui.label(
                                egui::RichText::new(crate::i18n::pick("正在更新公式", "Calculating…"))
                                    .size(11.0)
                                    .color(status_pal.text),
                            );
                        }
                        let (drafts_len, drafts_dropped) = {
                            let rd = host.ctx();
                            (
                                rd.doc.collab.cancelled_offline_drafts.len(),
                                rd.doc.collab.cancelled_offline_drafts_dropped,
                            )
                        };
                        if drafts_len > 0 || drafts_dropped > 0 {
                            ui.add_space(8.0);
                            let label = host.conflict_drafts_button_label();
                            let hover = if crate::i18n::is_en() {
                                if drafts_dropped > 0 {
                                    format!(
                                        "Local conflict drafts at limit: kept {drafts_len}, dropped {drafts_dropped}; click to copy as TSV, right-click to clear"
                                    )
                                } else {
                                    "Export cancelled offline edits as TSV to clipboard; right-click to clear"
                                        .into()
                                }
                            } else if drafts_dropped > 0 {
                                format!(
                                    "本地冲突草稿已达上限：已保留 {} 条，超出上限已丢弃 {} 条；点击导出为 TSV 并复制到剪贴板，右键可清空",
                                    drafts_len, drafts_dropped,
                                )
                            } else {
                                "将断线取消的未确认编辑导出为 TSV 并复制到剪贴板；右键可清空"
                                    .into()
                            };
                            let mut copy_drafts = false;
                            let mut clear_drafts = false;
                            let btn = egui::Frame::NONE
                                .fill(status_pal.warn_bg)
                                .stroke(egui::Stroke::new(
                                    1.0_f32,
                                    status_pal.warn_fg.gamma_multiply(0.35),
                                ))
                                .corner_radius(egui::CornerRadius::same(4))
                                .inner_margin(egui::Margin::symmetric(5, 1))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        let (ir, ire) = ui.allocate_exact_size(
                                            Vec2::splat(11.0),
                                            Sense::click(),
                                        );
                                        crate::ui_icons::draw_warn_vector(
                                            ui.painter(),
                                            ir,
                                            status_pal.warn_fg,
                                        );
                                        let bre = ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(label)
                                                    .size(11.0)
                                                    .color(status_pal.warn_fg),
                                            )
                                            .sense(Sense::click()),
                                        );
                                        ire.union(bre)
                                    })
                                    .inner
                                })
                                .inner
                                .on_hover_text(hover);
                            if btn.clicked() {
                                copy_drafts = true;
                            }
                            btn.context_menu(|ui| {
                                if ui_kit::popup_item(
                                    ui,
                                    crate::i18n::pick("复制冲突草稿 (TSV)", "Copy Conflict Drafts (TSV)"),
                                    true,
                                    0.0,
                                )
                                .clicked()
                                {
                                    copy_drafts = true;
                                    ui.close_menu();
                                }
                                if ui_kit::popup_item(
                                    ui,
                                    crate::i18n::pick("清空冲突草稿", "Clear Conflict Drafts"),
                                    true,
                                    0.0,
                                )
                                .clicked()
                                {
                                    clear_drafts = true;
                                    ui.close_menu();
                                }
                            });
                            if copy_drafts {
                                host.copy_cancelled_offline_drafts_to_clipboard();
                            } else if clear_drafts {
                                host.clear_cancelled_offline_drafts();
                            }
                        }
                        if host.ctx().doc.calc.manual_calc {
                            ui.add_space(10.0);
                            let pending = host.ctx().wb.calc_pending;
                            let txt = if pending {
                                crate::i18n::pick("手动计算 · 待计算（F9 重算）", "Manual Calc · Stale (F9)")
                            } else {
                                crate::i18n::pick("手动计算", "Manual Calc")
                            };
                            let color = if pending {
                                status_pal.warn_fg
                            } else {
                                status_pal.text
                            };
                            if ui_kit::inline_action(ui, egui::RichText::new(txt).size(11.0).color(color))
                                .on_hover_text(crate::i18n::pick("点击按 F9 重算全部公式", "Click to recalculate all formulas (F9)"))
                                .clicked()
                            {
                                host.recalc_all_async();
                            }
                        }
                        // 循环引用：Excel 在状态栏用红字提示「循环引用: C3」，点一下可以跳过去
                        let cycle_info = {
                            let rd = host.ctx();
                            status_cycle_target(&rd)
                            .map(|(target_si, c0, count)| {
                                let other_sheet = (target_si != rd.sheet_idx)
                                    .then(|| rd.wb.sheets.get(target_si).map(|s| s.name.clone()))
                                    .flatten();
                                (target_si, c0, count, other_sheet)
                            })
                        };
                        if let Some((target_si, c0, count, other_sheet)) = cycle_info {
                            let loc = match other_sheet.as_deref() {
                                Some(name) => format!("{name}!{}", cell_name(c0.0, c0.1)),
                                None => cell_name(c0.0, c0.1),
                            };
                            let txt = if crate::i18n::is_en() {
                                if count > 1 {
                                    format!("Circular Ref: {loc} (+{} more)", count - 1)
                                } else {
                                    format!("Circular Ref: {loc}")
                                }
                            } else if count > 1 {
                                format!("循环引用: {loc} 等 {count} 格")
                            } else {
                                format!("循环引用: {loc}")
                            };
                            ui.add_space(10.0);
                            let cyc_clicked = egui::Frame::NONE
                                .fill(status_pal.err_bg)
                                .stroke(egui::Stroke::new(
                                    1.0_f32,
                                    status_pal.err_fg.gamma_multiply(0.35),
                                ))
                                .corner_radius(egui::CornerRadius::same(4))
                                .inner_margin(egui::Margin::symmetric(5, 1))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        let (ir, ire) = ui.allocate_exact_size(
                                            Vec2::splat(11.0),
                                            Sense::click(),
                                        );
                                        crate::small_dialogs::workspace_info::draw_status_error_vector(
                                            ui.painter(),
                                            ir,
                                            status_pal.err_fg,
                                        );
                                        let lre = ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(txt)
                                                    .size(11.0)
                                                    .color(status_pal.err_fg),
                                            )
                                            .sense(Sense::click()),
                                        );
                                        ire.union(lre)
                                    })
                                    .inner
                                })
                                .inner
                                .on_hover_text(crate::i18n::pick(
                                    "点击跳到参与循环的单元格",
                                    "Click to jump to the circular reference cell",
                                ))
                                .clicked();
                            if cyc_clicked {
                                host.goto_cycle_target(target_si, c0);
                            }
                        }
                        // 后台粘贴进度提示始终独立可见（不依赖瞬态状态文本计时器）
                        host.show_queued_paste(ui);
                        // 消息区：显式严重级别 + 矢量图标 + Error 常驻 / Warn 12s / Info 8s（最后 1s 平滑淡出）+ 可点击消息历史
                        let now_t = ui.input(|i| i.time);
                        let animate_fade = ctx.style().animation_time > 0.0;
                        let (show_msg, status_level, status_alpha, status_text, dismiss_after, history_len) = {
                            let st = host.ctx_mut();
                            let lvl = st.app.observe_status_text(st.status, now_t);
                            let stale_editing = st.editing.is_none()
                                && crate::cell_edit::is_editing_session_status(st.status);
                            let non_trivial =
                                !st.status.is_empty() && *st.status != "就绪" && !stale_editing;
                            let shadowed_by_banner = non_trivial
                                && st.doc.load.notice.as_ref().is_some_and(|banner| {
                                    is_persistent_notice_banner_visible(
                                        banner,
                                        st.workspace.show_start,
                                        st.app,
                                    ) && suppresses_redundant_status_bar_text(banner.tag)
                                        && crate::action_feedback::matches_notice_banner(
                                            st.status,
                                            &banner.title,
                                            &banner.detail,
                                        )
                                });
                            let elapsed = (now_t - st.app.status_at).max(0.0);
                            let (vis, alpha, rem) = if non_trivial && !shadowed_by_banner {
                                crate::app_state::status_message_visibility(lvl, elapsed, animate_fade)
                            } else {
                                (false, 0.0, None)
                            };
                            (
                                vis,
                                lvl,
                                alpha,
                                vis.then(|| st.status.clone()),
                                rem,
                                st.app.status_history.len(),
                            )
                        };
                        if let Some(sec) = dismiss_after {
                            ctx.request_repaint_after(Duration::from_secs_f64(sec));
                        }
                        let mut toggle_history_at: Option<egui::Pos2> = None;
                        if history_len > 0 && ui.cursor().left() + 44.0 < left_rect.right() {
                            ui.add_space(6.0);
                            let hist_open = host.ctx().app.status_history_open;
                            let pill_bg = if hist_open {
                                status_pal.accent_tint
                            } else {
                                Color32::TRANSPARENT
                            };
                            let pill_fg = if hist_open {
                                status_pal.accent
                            } else {
                                status_pal.text_weak
                            };
                            let hist_resp = egui::Frame::NONE
                                .fill(pill_bg)
                                .stroke(egui::Stroke::new(
                                    1.0_f32,
                                    if hist_open {
                                        status_pal.accent.gamma_multiply(0.4)
                                    } else {
                                        status_pal.card_border
                                    },
                                ))
                                .corner_radius(egui::CornerRadius::same(4))
                                .inner_margin(egui::Margin::symmetric(5, 1))
                                .show(ui, |ui| {
                                    let hist_lbl = if crate::i18n::is_en() {
                                        format!("Log {history_len}")
                                    } else {
                                        format!("消息 {history_len}")
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(hist_lbl)
                                                .size(11.0)
                                                .color(pill_fg),
                                        )
                                        .sense(Sense::click()),
                                    )
                                })
                                .inner
                                .on_hover_text(crate::i18n::pick(
                                    "点击查看最近状态消息历史",
                                    "Click to view recent status message history",
                                ));
                            if hist_resp.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if hist_resp.clicked() {
                                toggle_history_at = Some(egui::pos2(hist_resp.rect.left(), bar.top()));
                            }
                        }
                        if show_msg && ui.cursor().left() + 24.0 < left_rect.right() {
                            ui.add_space(6.0);
                            let base_fg = match status_level {
                                crate::app_state::StatusLevel::Error => status_pal.err_fg,
                                crate::app_state::StatusLevel::Warn => status_pal.warn_fg,
                                crate::app_state::StatusLevel::Info => status_pal.text_weak,
                            };
                            let fg = base_fg.gamma_multiply(status_alpha);
                            if matches!(
                                status_level,
                                crate::app_state::StatusLevel::Warn
                                    | crate::app_state::StatusLevel::Error
                            ) {
                                let (ir, ire) = ui.allocate_exact_size(
                                    Vec2::splat(12.0),
                                    Sense::click(),
                                );
                                crate::small_dialogs::workspace_info::draw_status_level_icon(
                                    ui.painter(),
                                    ir,
                                    status_level,
                                    fg,
                                );
                                if ire.clicked() {
                                    toggle_history_at = Some(egui::pos2(ir.left(), bar.top()));
                                }
                            }
                            let max_width = (left_rect.right() - ui.cursor().left()).max(1.0);
                            if let Some(txt) = status_text {
                                let txt = crate::i18n::tr_status(&txt);
                                let msg_tip = if crate::i18n::is_en() {
                                    format!("{txt}\nClick to view message history")
                                } else {
                                    format!("{txt}\n点击查看消息历史")
                                };
                                // 固定靠左，消息长短变化时不会左右漂移。
                                let msg_resp = ui
                                    .allocate_ui_with_layout(
                                        Vec2::new(max_width, 18.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&txt).size(11.0).color(fg),
                                                )
                                                .truncate()
                                                .sense(Sense::click()),
                                            )
                                        },
                                    )
                                    .inner
                                    .on_hover_text(msg_tip);
                                if msg_resp.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if msg_resp.clicked() {
                                    toggle_history_at =
                                        Some(egui::pos2(msg_resp.rect.left(), bar.top()));
                                }
                            }
                        }
                        if let Some(anchor) = toggle_history_at {
                            let cur_pass = ctx.cumulative_pass_nr();
                            let closed_this_pass = ctx
                                .data(|d| {
                                    d.get_temp::<u64>(
                                        crate::small_dialogs::workspace_info::status_history_closed_pass_id(),
                                    )
                                })
                                .is_some_and(|p| p == cur_pass);
                            if !closed_this_pass {
                                let opened_now = {
                                    let st = host.ctx_mut();
                                    st.app.status_history_open = !st.app.status_history_open;
                                    if st.app.status_history_open {
                                        st.app.status_history_anchor = Some(anchor);
                                    }
                                    st.app.status_history_open
                                };
                                if opened_now {
                                    ctx.data_mut(|d| {
                                        d.insert_temp(
                                            crate::small_dialogs::workspace_info::status_history_opened_pass_id(),
                                            cur_pass,
                                        );
                                    });
                                }
                                ctx.request_repaint();
                            }
                        }
                    })
                });
            if let Some(text) = stat_copy_text {
                copy_status_bar_text(ui.ctx(), host.ctx_mut().clipboard, &text);
            }
            stat_popup_payload = Some((stat_mask, stat_sep, stat_snapshot));
        });
    if show_start {
        close_status_stats_popup(ctx);
        close_status_appearance_popover(ctx);
        close_status_zoom_popover(ctx);
        crate::spotlight::close_popover(ctx);
        status_feedback::clear_on_start(ctx);
        clear_fx_idle_expanded_galley_cache(ctx);
        clear_fx_idle_scroll_cell(ctx);
        clear_wheel_zoom_remainder(ctx);
    } else if let Some((mut stat_mask, mut stat_sep, stat_snapshot)) = stat_popup_payload {
        let popup_active = draw_status_stats_popup(
            ctx,
            status_pal,
            &mut stat_mask,
            &mut stat_sep,
            &stat_snapshot,
        );
        if popup_active {
            host.ctx_mut().chrome.dialog_modal = true;
        }
        draw_status_stat_copy_toast(ctx, status_pal);
        let cur_mask = host.ctx().app.prefs.stat_mask;
        let cur_sep = host.ctx().app.prefs.stat_num_sep;
        if stat_mask != cur_mask || (stat_sep as u8) != cur_sep {
            let st = host.ctx_mut();
            st.app.prefs.stat_mask = stat_mask;
            st.app.prefs.stat_num_sep = stat_sep as u8;
            st.app.prefs.save();
            ctx.request_repaint();
        }
        let appearance_active = draw_status_appearance_popover(
            ctx,
            status_pal,
            appearance_anchor,
            &mut host.ctx_mut().app.prefs,
        );
        if appearance_active {
            host.ctx_mut().chrome.dialog_modal = true;
        }
        let spotlight_active = crate::spotlight::draw_popover(
            ctx,
            status_pal,
            spotlight_anchor,
            &mut host.ctx_mut().app.prefs,
        );
        if spotlight_active {
            host.ctx_mut().chrome.dialog_modal = true;
        }
        let zoom_active = draw_status_zoom_popover(host, ctx, status_pal, zoom_anchor);
        if zoom_active {
            host.ctx_mut().chrome.dialog_modal = true;
        }
    }

    // ---- WPS 32px 单行合体底栏（工作表标签 + 分割条 + 横向滚动条） ----
    host.draw_wps_bottom_bar(ctx);
    host.ctx_mut().app.tree.pump();
    host.poll_ai(ctx);
    // 选区或工作表变化时把光标及多格选区范围广播出去（支持多表跨页实时追踪）
    {
        let st = host.ctx_mut();
        if let (Some(net), Some(peer)) = (st.net.as_ref(), st.doc.collab.peer.as_ref()) {
            let cur_pos = (
                *st.sheet_idx,
                st.sel.0,
                st.sel.1,
                st.sel_end.0,
                st.sel_end.1,
            );
            if st.doc.collab.last_cursor != Some(cur_pos) {
                st.doc.collab.last_cursor = Some(cur_pos);
                net.broadcast_cursor(Cursor {
                    sheet: *st.sheet_idx,
                    site: peer.site,
                    name: st.app.my_name.clone(),
                    color: (peer.site % 7) as u8,
                    row: st.sel.0,
                    col: st.sel.1,
                    end_row: Some(st.sel_end.0),
                    end_col: Some(st.sel_end.1),
                });
            }
        }
    }
    let in_workspace = {
        let r = host.ctx();
        !r.workspace.show_start && !r.app.backstage
    };
    if in_workspace {
        host.poll_external_pivot_pending(ctx);
    }
    let show_workspace_sidebars = in_workspace && !host.ctx_mut().dialogs.picking_dialog_range();
    if show_workspace_sidebars {
        host.sync_pivot_sidebar_selection();
    }
    // 单一非 AI 侧边栏槽位校验：全应用仅允许「AI 助手」+ 最多 1 个非 AI 侧边栏同时展开
    host.enforce_sidebar_slots();
    let open_slot = if show_workspace_sidebars {
        host.ctx().app.non_ai_sidebar()
    } else {
        None
    };
    let ai_open = show_workspace_sidebars && host.ctx().ai.open;
    let view = if show_workspace_sidebars {
        let r = host.ctx();
        ui_kit::workspace_panels::begin(
            ctx, r.doc_uid, ai_open, open_slot,
            r.ai.pending_preview.is_some() || r.ai.pending_python.is_some(),
        )
    } else {
        Default::default()
    };
    let active_slot = view.visible_slot();
    match active_slot {
        Some(RightSidebarSlot::Files) => {
            let mut to_open: Option<PathBuf> = None;
            let mut close_tree = false;
            let tree_pal = theme::palette();
            ui_kit::left_side_panel_card("files", 252.0, 200.0..=420.0)
                .fill(tree_pal.surface_subtle())
                .show(ctx, |ui, _inner_w| {
                    let (picked, closed) = host.ctx_mut().app.tree.ui_in_card(ui, true);
                    to_open = picked;
                    close_tree = closed;
                });
            if close_tree {
                host.close_non_ai_sidebar(RightSidebarSlot::Files, CloseReason::UserDismiss);
            }
            if let Some(p) = to_open {
                host.open_any(p);
            }
        }
        Some(RightSidebarSlot::Recovery) => host.recovery_dialog(ctx),
        Some(RightSidebarSlot::VersionHistory) => host.draw_version_history_sidebar(ctx),
        Some(
            RightSidebarSlot::Comments
            | RightSidebarSlot::ChartStudio
            | RightSidebarSlot::ShapeStudio
            | RightSidebarSlot::PivotFields,
        )
        | None => {}
    }
    if view.show_ai() {
        host.draw_ai_panel(ctx);
    } else {
        host.ctx_mut().ai.ai_panel_rect = None;
        host.ctx_mut().ai.attach_menu_open = false;
    }
    match active_slot {
        Some(RightSidebarSlot::Comments) => host.draw_comments_panel(ctx),
        Some(RightSidebarSlot::PivotFields) => host.draw_pivot_sidebar(ctx),
        Some(RightSidebarSlot::ChartStudio) => host.draw_chart_studio_sidebar(ctx),
        Some(RightSidebarSlot::ShapeStudio) => host.draw_shape_studio_sidebar(ctx),
        Some(
            RightSidebarSlot::Files
            | RightSidebarSlot::Recovery
            | RightSidebarSlot::VersionHistory,
        )
        | None => {}
    }
    // 阶段 4 渲染侧边栏期间（例如点击任意非 AI/AI 侧边栏右上角 × 关闭或切换槽位）若改变了侧栏占槽，
    // 立即丢弃本 pass 并当帧重排，避免已关闭的侧边栏残影 1 帧。
    ui_kit::workspace_panels::end(ctx);
    if show_workspace_sidebars && ui_kit::workspace_panels::take_ai_request(ctx, host.ctx().doc_uid) {
        host.toggle_ai_from_ui(ctx);
    }
    let post_slot = if show_workspace_sidebars {
        host.ctx().app.non_ai_sidebar()
    } else {
        None
    };
    let post_ai = show_workspace_sidebars && host.ctx().ai.open;
    if post_slot != open_slot || post_ai != ai_open {
        host.ctx_mut().app.multipass_nav_streak = 0;
        ctx.request_discard("sidebar_slot_transition");
    }
}

/// 帧阶段 5：中央网格与开始页渲染、键盘命令分发、编辑栏零滞后预览、Chrome 多 pass 同步与后台视图。
pub(crate) fn update_phase5_central_grid_and_chrome_sync(
    host: &mut impl FramePipelineHost,
    ctx: &egui::Context,
    fx_grid_preview: Option<FxGridPreview>,
) -> bool {
    // 先汇总本帧所有已渲染的 ui_kit 模态对话框标记，避免 `pre_center_chrome.dialog_modal` 与
    // `CentralPanel` 内更新后的 `self.dialog_modal` 不一致导致非表内对话框打开时反复 discard。
    host.ctx_mut().chrome.dialog_modal |= ui_kit::is_dialog_blocking(ctx);
    let clean_typing_surface_before =
        is_clean_grid_typing_surface(host.has_any_non_grid_overlay(), ctx);
    let pre_center_chrome = host.center_chrome_key();
    let pre_editing_some = host.ctx().editing.is_some();

    let center_pal = crate::grid::effective_grid_palette(
        theme::palette(),
        host.ctx().app.prefs.paper_canvas_in_dark,
    );
    let show_start_panel = host.ctx().workspace.show_start;
    egui::CentralPanel::default()
        .frame(if show_start_panel {
            egui::Frame::NONE
        } else {
            egui::Frame::NONE.fill(center_pal.grid_bg)
        })
        .show(ctx, |ui| {
            let cmd_consumed = if host.ctx_mut().dialogs.picking_dialog_range() {
                // The picker owns Enter/Esc. Do not send typing, Delete or paste to the source.
                true
            } else if !host.ctx().app.backstage {
                // 应用级命令（保存/打开/新建/打印/撤销）先过命令表：
                // 开始页也要能用 Ctrl+N / Ctrl+O，模态对话框与编辑态则让路。
                host.handle_command_keys(ctx)
            } else {
                false
            };
            if host.ctx().workspace.show_start {
                host.home_page(ui);
            } else {
                // 汇总所有本帧已渲染的 ui_kit 模态对话框，彻底防止未手写进布尔表的弹窗键盘/点击穿透到网格
                host.ctx_mut().chrome.dialog_modal |= ui_kit::is_dialog_blocking(ctx);
                let run_grid_keys = {
                    let r = host.ctx();
                    !r.app.backstage
                        && !r.chrome.dialog_modal
                        && !cmd_consumed
                        && !ui_kit::companion_owns_keyboard(ctx)
                };
                if run_grid_keys {
                    // 对话框打开/本帧刚由 Enter 关闭、或应用级快捷键已在本帧执行时，键盘不能落到网格；
                    // 否则 Ctrl+Z/Y/S 会二次触发，或焦点在关闭按钮上按 Enter 推进选区。
                    host.handle_keys(ctx);
                }
                // 网格画布采用全宽通栏布局，与上方编辑栏及下方工作表标签条严丝合缝，
                // 仅在顶边绘制 1 物理像素细分隔线，去除旧版左右 8px 夹缝与四角遮罩。
                let avail = ui.available_rect_before_wrap();
                let hairline = if center_pal.theme == theme::AppTheme::HighContrast {
                    1.0
                } else {
                    (1.0 / ctx.pixels_per_point()).min(1.0)
                };
                let inner = Rect::from_min_max(
                    egui::pos2(avail.left(), avail.top() + hairline),
                    avail.max,
                );
                let mut grid_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(inner)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                grid_ui.set_clip_rect(inner.intersect(ui.clip_rect()));
                host.draw_grid(&mut grid_ui, ctx);
                ui.painter().hline(
                    avail.x_range(),
                    avail.top() + hairline * 0.5,
                    Stroke::new(hairline, center_pal.chrome_separator()),
                );
                // 父 ui 只占位、不注册控件：Sense::hover 的整块矩形会盖在网格上面抢 hover
                ui.advance_cursor_after_rect(avail);
                if host.ctx().interaction.clear_grid_focus {
                    if let Some(id) = ctx.memory(|m| m.focused()) {
                        ctx.memory_mut(|m| m.surrender_focus(id));
                    }
                    ctx.memory_mut(|m| m.stop_text_input());
                    host.ctx_mut().interaction.clear_grid_focus = false;
                }
            }
        });

    // 格内编辑时在 draw_cell_editor 消费完本帧键入之后再绘制编辑栏只读彩色预览：
    // 连续打字零 1 帧滞后、零额外 pass、且 Galley 缓存命中率在闪烁/松键帧接近 100%。
    if let Some((ed_rect, layer_id, text_color, row_id, font)) = fx_grid_preview
        && let Some(ed) = host
            .ctx()
            .editing
            .as_ref()
            .filter(|ed| ed.spot == EditSpot::Grid)
    {
        let fx_expanded = host.ctx().editor.fx_expanded;
        let scroll_alloc_w = ctx.style().spacing.scroll.allocated_width();
        let max_w = if fx_expanded {
            fx_expanded_wrap_width(ed_rect.width(), scroll_alloc_w)
        } else {
            ed_rect.width().max(1.0)
        };
        let galley = layout_fx_grid_preview_galley(ctx, ed, text_color, font, max_w, fx_expanded);
        let pos = if fx_expanded {
            egui::pos2(ed_rect.left() + 8.0, ed_rect.top() + 3.0)
        } else {
            egui::pos2(ed_rect.left(), ed_rect.center().y - galley.size().y * 0.5)
        };
        ctx.layer_painter(layer_id)
            .with_clip_rect(ed_rect)
            .galley(pos, galley, text_color);
        let a11y_val = ed.buf.clone();
        let _ = ctx.accesskit_node_builder(row_id, move |node| {
            node.set_role(egui::accesskit::Role::TextInput);
            node.set_label("编辑栏".to_string());
            node.set_value(a11y_val);
        });
    }

    // 网格指针点击与键盘导航可能改变活动单元格或切入/切出透视表，
    // 在计算 `post_center_chrome` 前立即同步透视表侧边栏状态，确保 `overlay_fp` 当帧翻转并零滞后重排。
    if !show_start_panel && !host.ctx_mut().dialogs.picking_dialog_range() {
        host.sync_pivot_sidebar_selection();
        let _ = host.enforce_sidebar_slots();
    }
    let post_center_chrome = host.center_chrome_key();
    let (post_editing_some, nav_streak) = {
        let r = host.ctx();
        (r.editing.is_some(), r.app.multipass_nav_streak)
    };
    match decide_chrome_sync(
        &pre_center_chrome,
        &post_center_chrome,
        pre_editing_some,
        post_editing_some,
        nav_streak,
    ) {
        ChromeSyncAction::ImmediateDiscard(reason) => {
            host.ctx_mut().app.multipass_nav_streak = 0;
            ctx.request_discard(reason);
        }
        ChromeSyncAction::BoundedDiscard(reason) => {
            let st = host.ctx_mut();
            st.app.multipass_nav_streak = st.app.multipass_nav_streak.saturating_add(1);
            ctx.request_discard(reason);
        }
        ChromeSyncAction::DeferredRepaint => {
            ctx.request_repaint();
        }
        ChromeSyncAction::None => {
            if ctx.output(|o| o.num_completed_passes) == 0 && !ctx.will_discard() {
                host.ctx_mut().app.multipass_nav_streak = 0;
            }
        }
    }

    host.backstage_ui(ctx);

    clean_typing_surface_before
}

thread_local! {
    static PHASE6_CALC_ELAPSED: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
}

/// 帧阶段 6：自截图、空闲休眠重绘调度、诊断/加载遮罩、退出推进、收尾探针与纯净打字事件清理。
pub(crate) fn update_phase6_overlays_probes_and_repaint_schedule(
    host: &mut impl FramePipelineHost,
    ctx: &egui::Context,
    cpu_usage: Option<f32>,
    frame_start: Instant,
    clean_typing_surface_before: bool,
) {
    let _ = clean_typing_surface_before;
    // 自截图：等界面稳定两帧再抓，避免抓到第一帧的半成品
    {
        let st = host.ctx_mut();
        if let Some(path) = st.probes.shot_path.clone() {
            st.probes.shot_frames += 1;
            let at = debug_flags::var("SC_SHOT_FRAMES")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(8);
            let delay_ms = debug_flags::var("SC_SHOT_DELAY_MS")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            if st.probes.shot_frames >= at
                && !st.probes.shot_sent
                && st.app.t0.elapsed().as_millis() as u64 >= delay_ms
            {
                st.probes.shot_sent = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
            } else if st.probes.shot_frames >= at + 40
                && (st.probes.shot_frames - at) % 40 == 0
            {
                st.probes.shot_sent = false;
            }
            let shot = ctx.input(|i| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Screenshot { image, .. } => Some(image.clone()),
                    _ => None,
                })
            });
            if let Some(img) = shot {
                match save_color_image(&path, &img) {
                    Ok(()) => eprintln!(
                        "[shot] 已保存 {} ({}×{})",
                        path.display(),
                        img.size[0],
                        img.size[1]
                    ),
                    Err(e) => eprintln!("[shot] 保存失败: {e:#}"),
                }
                st.probes.shot_path = None;
                if debug_flags::is_set("SC_SHOT_EXIT") {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            } else {
                ctx.request_repaint();
            }
        }
        // 真正空闲休眠：无后台任务、无蚂蚁线且无时间敏感协作截止项时返回 None 实现 0Hz 休眠；
        // 静置协作房间的到达事件、心跳、脑裂与故障转移由 EvtTx / HostHeartbeat / SessionMonitor 主动 wake.request_repaint()。
        let busy_ui = st.tasks.has_unfinished_edit()
            || st.tasks.busy
            || st.tasks.saving.is_some()
            || st.tasks.open_rx.is_some()
            || st.tasks.recalc_cancel.is_some()
            || st.doc.calc.bg_deps_rx.is_some()
            || st.doc.calc.bg_recalc_rx.is_some()
            || st.app.outputs.is_busy()
            || st.app.bg_printers_rx.is_some()
            || st.pivot_ui.bg_rx.is_some()
            || st.tasks.audit_verify_rx.is_some()
            || st.tasks.audit_sync_rx.is_some()
            || st.tasks.audit_recovery_rx.is_some()
            || st.tasks.png_export.is_some()
            || st.tasks.open_aux_rx.is_some()
            || st.workspace.tabs.iter().any(|t| {
                matches!(
                    t,
                    TabSlot::Parked(d)
                        if d.core.tasks.audit_verify_rx.is_some()
                            || d.core.tasks.audit_sync_rx.is_some()
                            || d.core.tasks.audit_recovery_rx.is_some()
                            || d.core.tasks.png_export.is_some()
                            || d.core.tasks.open_aux_rx.is_some()
                )
            })
            || st.ai.busy;
        let ants_animating = !st.workspace.show_start
            && !st.app.backstage
            && st
                .clipboard
                .clip
                .as_ref()
                .is_some_and(|c| c.sheet == *st.sheet_idx)
            && ctx.input(|i| i.focused)
            && st
                .clipboard
                .clip_copied_at
                .is_some_and(|t| t.elapsed() < Duration::from_secs(20));
        let now = Instant::now();
        let mut collab_deadline = crate::collab_session::collab_session_repaint_delay(
            st.net.as_ref(),
            &st.doc.collab,
            st.tasks,
            true,
            now,
        );
        for tab in &st.workspace.tabs {
            if let TabSlot::Parked(d) = tab
                && let Some(delay) = crate::collab_session::parked_tab_repaint_delay(d, now)
            {
                collab_deadline = Some(collab_deadline.map_or(delay, |cur| cur.min(delay)));
            }
        }
        if let Some(delay) =
            compute_idle_repaint_interval(busy_ui, ants_animating, collab_deadline)
        {
            if delay.is_zero() {
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(delay);
            }
        }
    }

    if debug_flags::has_any_sc() {
        // 图标状态条：SC_STATE_STRIP=1 画「常态 / 悬停 / 按下 / 选中 / 禁用」五列，核对背景与灰阶
        if debug_flags::is_set("SC_STATE_STRIP") {
            let p = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("state_strip"),
            ));
            p.rect_filled(ctx.screen_rect(), 0.0, Color32::WHITE);
            let icons = [
                Icon::Paste,
                Icon::Cut,
                Icon::Filter,
                Icon::Chart,
                Icon::Fill,
                Icon::Sum,
            ];
            let states = ["常态", "悬停", "按下", "选中", "禁用"];
            for (si, name) in states.iter().enumerate() {
                let x = 120.0 + si as f32 * 90.0;
                p.text(
                    egui::pos2(x, 18.0),
                    Align2::CENTER_CENTER,
                    *name,
                    FontId::proportional(12.0),
                    Color32::from_gray(90),
                );
            }
            for (ii, icon) in icons.iter().enumerate() {
                let y = 48.0 + ii as f32 * 72.0;
                p.text(
                    egui::pos2(10.0, y + 22.0),
                    Align2::LEFT_CENTER,
                    format!("{icon:?}"),
                    FontId::proportional(11.0),
                    Color32::from_gray(110),
                );
                for si in 0..5 {
                    let st_pal = theme::palette();
                    let x = 80.0 + si as f32 * 90.0;
                    let bg = match si {
                        1 => st_pal.hover,
                        2 | 3 => st_pal.pressed,
                        _ => Color32::TRANSPARENT,
                    };
                    if bg != Color32::TRANSPARENT {
                        p.rect_filled(
                            Rect::from_min_size(egui::pos2(x, y), egui::vec2(72.0, 44.0)),
                            3.0,
                            bg,
                        );
                    }
                    let enabled = si != 4;
                    let col = if enabled {
                        st_pal.text
                    } else {
                        st_pal.text_muted
                    };
                    ui_icons::draw_excel(
                        &p,
                        Rect::from_center_size(egui::pos2(x + 36.0, y + 22.0), Vec2::splat(32.0)),
                        *icon,
                        col,
                        enabled,
                    );
                }
            }
        }
        // 图标对照表：SC_ICON_SHEET=16|20|24|32 时按该尺寸铺满全部图标，
        // 每格带边框和名字，配合 SC_SHOT 截图做清晰度评审；=1 走旧的位图/矢量并排。
        if let Some(sheet) = debug_flags::var("SC_ICON_SHEET") {
            if let Ok(sz) = sheet.parse::<f32>() {
                let screen = ctx.screen_rect();
                let p = ctx.layer_painter(egui::LayerId::new(
                    egui::Order::Foreground,
                    egui::Id::new("icon_sheet_size"),
                ));
                p.rect_filled(screen, 0.0, Color32::WHITE);
                let cols = 12usize;
                let cell_w = (screen.width() / cols as f32).floor();
                let rows = ui_icons::ALL_ICONS.len().div_ceil(cols);
                let cell_h = ((screen.height() - 34.0) / rows.max(1) as f32).floor();
                p.text(
                    egui::pos2(8.0, 6.0),
                    Align2::LEFT_TOP,
                    format!("图标 {}px × {} 个", sz as i32, ui_icons::ALL_ICONS.len()),
                    FontId::proportional(12.0),
                    Color32::from_gray(60),
                );
                for (i, icon) in ui_icons::ALL_ICONS.iter().enumerate() {
                    let cx = (i % cols) as f32 * cell_w;
                    let cy = 26.0 + (i / cols) as f32 * cell_h;
                    p.rect_stroke(
                        Rect::from_min_size(
                            egui::pos2(cx, cy),
                            egui::vec2(cell_w - 1.0, cell_h - 1.0),
                        ),
                        0.0,
                        Stroke::new(1.0_f32, Color32::from_gray(224)),
                        egui::StrokeKind::Inside,
                    );
                    let icon_rect =
                        Rect::from_min_size(egui::pos2(cx + 8.0, cy + 8.0), Vec2::splat(sz));
                    ui_icons::draw_excel(&p, icon_rect, *icon, theme::palette().text, true);
                    p.text(
                        egui::pos2(cx + 8.0 + sz + 6.0, cy + 8.0),
                        Align2::LEFT_TOP,
                        format!("{icon:?}"),
                        FontId::proportional(9.0),
                        Color32::from_gray(110),
                    );
                }
                crate::wps_menus::request_live_style_preview_expire_if_stale(ctx);
    show_action_feedback(host, ctx);
    host.commit_edit_before_close(ctx);
                return;
            }
        }
        if debug_flags::is_set("SC_ICON_SHEET") {
            let screen = ctx.screen_rect();
            let p = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("icon_sheet"),
            ));
            p.rect_filled(screen, 0.0, Color32::WHITE);
            let col_w = 74.0;
            let row_h = 84.0;
            for (i, icon) in ui_icons::SHEET_ICONS.iter().enumerate() {
                let cx = 18.0 + (i % 15) as f32 * col_w;
                let cy = 24.0 + (i / 15) as f32 * row_h;
                crate::ui_png::draw(
                    &p,
                    Rect::from_min_size(egui::pos2(cx, cy), Vec2::splat(32.0)),
                    *icon,
                    true,
                );
                ui_icons::draw_vec_color(
                    &p,
                    Rect::from_min_size(egui::pos2(cx, cy + 34.0), Vec2::splat(32.0)),
                    *icon,
                );
                p.text(
                    egui::pos2(cx, cy + 70.0),
                    Align2::LEFT_TOP,
                    format!("{icon:?}"),
                    FontId::proportional(9.0),
                    Color32::from_gray(110),
                );
            }
        }
        // 探针：SC_DEMO_OVERLAY=1 时注入一次「正在打开」状态，用来截遮罩的图；
        // 只在无界面取证时用，不影响正常路径。
        if debug_flags::is_set("SC_DEMO_OVERLAY") && host.ctx().tasks.open_label.is_none() {
            static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
            if ONCE.set(()).is_ok() {
                let (_tx, rx) = std::sync::mpsc::channel();
                let st = host.ctx_mut();
                st.tasks.open_rx = Some(rx);
                st.tasks.busy = true;
                st.tasks.open_label = Some("demo.xlsx".to_string());
                st.tasks.open_started = Some(Instant::now());
            }
        }
        if debug_flags::is_set("SC_FIND_ALL_EMPTY") && !host.ctx_mut().find.find_all_open {
            static ONCE2: std::sync::OnceLock<()> = std::sync::OnceLock::new();
            if ONCE2.set(()).is_ok() {
                let st = host.ctx_mut();
                st.find.find_all_open = true;
                st.find.find_all = Default::default();
            }
        }
    }
    // UI-29.3：加载/重算遮罩（保留顶部标题栏可切标签/关窗，显示真实字节百分比、转换阶段，并支持点击取消或按 Esc 取消）。
    {
        let st = host.ctx_mut();
        if st.tasks.busy && (st.tasks.open_rx.is_some() || st.tasks.recalc_total.is_some()) {
            if let Some(label) = st.tasks.open_label.clone() {
                let secs = st
                    .tasks
                    .open_started
                    .map(|t| t.elapsed().as_secs_f32())
                    .unwrap_or(0.0);
                let prog = st.tasks.open_ctrl.as_ref().and_then(|c| c.progress());
                let stage = st.tasks.open_ctrl.as_deref().and_then(open_load_stage_label);
                let (title, detail) = format_open_overlay(&label, stage, prog, secs);
                if let Some(st_lbl) = stage {
                    let short = open_display_name(&label);
                    let next_status = format!("{st_lbl}：{short}…");
                    if *st.status != next_status {
                        *st.status = next_status;
                    }
                }
                if ui_kit::loading_overlay_cancellable(ctx, title, &detail, prog, true) {
                    if let Some(ctrl) = st.tasks.open_ctrl.take() {
                        ctrl.cancel();
                    }
                    st.tasks.discard_open_results();
                    st.tasks.busy = false;
                    st.tasks.open_aux_pending = false;
                    st.tasks.base_hash_rx = None;
                    st.tasks.open_baseline_fp = None;
                    st.tasks.open_tracked_revs.clear();
                    st.tasks.open_label = None;
                    st.tasks.open_started = None;
                    st.tasks.open_path = None;
                    st.doc.calc.open_edited_keys.clear();
                    st.doc.calc.open_edited_keys_overflow = false;
                    *st.status = "已取消打开".into();
                }
            } else {
                let done = st
                    .tasks
                    .recalc_done
                    .as_ref()
                    .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                    .unwrap_or(0);
                let total = st
                    .tasks
                    .recalc_total
                    .as_ref()
                    .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                    .unwrap_or(0);
                let p = if total > 0 {
                    Some(done as f32 / total as f32)
                } else {
                    None
                };
                if ui_kit::loading_overlay_cancellable(
                    ctx,
                    "正在重算",
                    &format!("{done} / {total} 个公式，Esc 或点击取消"),
                    p,
                    true,
                ) {
                    st.tasks.cancel_manual_recalc();
                }
            }
        }
    }
    crate::wps_menus::request_live_style_preview_expire_if_stale(ctx);
    show_action_feedback(host, ctx);
    host.commit_edit_before_close(ctx);
    host.advance_save_and_exit(ctx);
    // Dispatch isolated background recalculations on the edit frame itself instead of waiting
    // an extra render frame for next Phase 1, and attribute its cost to `calc_us` (not `other_us`).
    let t_calc = Instant::now();
    host.start_silent_recalc(ctx);
    PHASE6_CALC_ELAPSED.with(|c| c.set(c.get() + t_calc.elapsed()));
    if debug_flags::has_any_sc() {
        // QA-07.3 重算探针：装载完成后自动发起一次后台全量重算
        if debug_flags::is_set("SC_RECALC_PROBE")
            && host.ctx().tasks.open_rx.is_none()
            && !host.ctx().wb.sheets.is_empty()
        {
            let mut g = RECALC_PROBE.lock().unwrap_or_else(|e| e.into_inner());
            if g.is_none() {
                let now = Instant::now();
                *g = Some(RecalcProbe {
                    start: now,
                    last_frame: now,
                    frames: 0,
                    gaps: Vec::new(),
                });
                drop(g);
                eprintln!("[recalc] 探针发起后台全量重算");
                host.recalc_async(None);
            } else if !host.ctx().tasks.busy {
                let rp = g.take().unwrap();
                let rd = host.ctx();
                let b1 = rd.wb.sheets[0]
                    .get(0, 1)
                    .map(|c| format!("{:?}", c.value))
                    .unwrap_or_else(|| "空".into());
                let (_n, p50, p95, mx) = probe_stats(&mut rp.gaps.clone());
                eprintln!(
                    "[recalc] 收尾 用时 {:.2}s 帧数={} 帧间隔 p50={p50:.2}ms p95={p95:.2}ms max={mx:.2}ms 状态={} B1={}",
                    rp.start.elapsed().as_secs_f32(),
                    rp.frames,
                    rd.status,
                    b1
                );
                if debug_flags::is_set("SC_RECALC_EXIT") {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        // 重算进行中：记帧间隔，证明窗口还在画
        if debug_flags::is_set("SC_RECALC_PROBE") {
            let mut g = RECALC_PROBE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rp) = g.as_mut() {
                if rp.frames > 0 {
                    rp.gaps.push(rp.last_frame.elapsed().as_secs_f64() * 1000.0);
                }
                rp.last_frame = Instant::now();
                rp.frames += 1;
                // 不请求重绘的话 eframe 只在有输入时画，量出来的是空闲间隔
                ctx.request_repaint();
            }
        }
        // QA-07.3 保存探针：装载完成后发起一次保存，量保存期间帧时延
        if debug_flags::is_set("SC_SAVE_PROBE")
            && host.ctx().tasks.open_rx.is_none()
            && !host.ctx().wb.sheets.is_empty()
        {
            let mut g = SAVE_PROBE.lock().unwrap_or_else(|e| e.into_inner());
            if g.is_none() {
                *g = Some(Instant::now());
                drop(g);
                eprintln!("[save] 探针发起保存");
                host.save(false);
            } else if host.ctx().tasks.saving.is_none() {
                let t = g.take().unwrap();
                eprintln!(
                    "[save] 收尾 用时 {:.2}s 状态={}",
                    t.elapsed().as_secs_f32(),
                    host.ctx().status
                );
                if debug_flags::is_set("SC_SAVE_EXIT") {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        // QA-07.2：本帧 update() 构建耗时（滚动探针）
        if debug_flags::is_set("SC_SCROLL_PROBE") {
            let mut g = SCROLL_PROBE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(p) = g.as_mut() {
                if let Some(t0) = p.build.take() {
                    p.builds.push(t0.elapsed().as_secs_f64() * 1000.0);
                }
            }
        }
    }
    {
        let st = host.ctx_mut();
        if let Some(hook) = &st.clipboard.grid_paste {
            hook.end_frame(
                !st.workspace.show_start
                    && !st.app.backstage
                    && !st.chrome.dialog_modal
                    && !ui_kit::companion_owns_keyboard(ctx)
                    && st.editing.is_none()
                    && st.interaction.ctx_menu.is_none()
                    && st.interaction.dv_open.is_none()
                    && !st.dialogs.format.fmt_dlg
                    && !st.dialogs.collab_chart_app.profile_open
                    && !st.dialogs.collab_chart_app.about_open
                    && !st.dialogs.collab_chart_app.help_open
                    && !st.chrome.keytips
                    && !ctx.wants_keyboard_input(),
            );
        }
        if let Some(probe) = st.probes.frame_probe.as_mut() {
            if st.tasks.open_rx.is_some() && !debug_flags::is_set("SC_FRAME_ALL") {
                probe.previous_start = None;
            } else if probe.sample(frame_start, cpu_usage) {
                st.probes.frame_probe = None;
                if debug_flags::is_set("SC_FRAME_EXIT") {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            ctx.request_repaint();
        }

        if !st.probes.key_seq.is_empty()
            || !st.probes.type_seq.is_empty()
            || !st.probes.cmd_seq.is_empty()
        {
            ctx.request_repaint();
        }
    }
}

/// 帧尾清理已消费的打字事件，消除 egui 0.31 `wants_repaint_after()` 的 6 帧 VSync 级联重绘风暴
/// 并避免 egui-winit 在 `ime_rect_px` 未变化时每键重复调用 Win32 IMM32 API：
/// 1. 纯净网格 / 格内编辑 / 编辑栏热路径：保留原逻辑，整批清空 Key/Text/Ime；
/// 2. 批注弹窗 / 侧边栏 / 对话框内可编辑 `TextEdit` 稳态打字路径：
///    仅在焦点未切换、无弹窗/右键菜单、且本帧 `center_chrome_key`（含 `overlay_fp`）未变化、
///    且 `output.ime.is_some()` 证实可编辑 `TextEdit` 已处理本帧输入时，选择性清空已消费的打字事件，
///    同时保留 `Tab`/`Escape`/`Command`/`Ctrl`/`Alt` 等焦点遍历与快捷键事件。
fn drain_consumed_typing_events(
    host: &mut impl FramePipelineHost,
    ctx: &egui::Context,
    clean_typing_surface_before: bool,
    chrome_key_before_ui: CenterChromeKey,
    focused_before_ui: Option<egui::Id>,
) {
    let is_grid_or_editor = |id: Option<egui::Id>| {
        id.is_none_or(|id| id == egui::Id::new("grid_edit") || id == egui::Id::new("fx_edit"))
    };
    let focused_after_ui = ctx.memory(|m| m.focused());
    let focused_grid_or_editor =
        is_grid_or_editor(focused_before_ui) && is_grid_or_editor(focused_after_ui);
    if clean_typing_surface_before
        && is_clean_grid_typing_surface(host.has_any_non_grid_overlay(), ctx)
        && focused_grid_or_editor
        && chrome_key_before_ui.overlay_fp == host.center_chrome_key().overlay_fp
    {
        ctx.input_mut(|i| {
            i.events.retain(|ev| {
                !matches!(
                    ev,
                    egui::Event::Key { .. } | egui::Event::Text(_) | egui::Event::Ime(_)
                )
            });
        });
    } else if !ctx.will_discard()
        && ctx.wants_keyboard_input()
        && focused_after_ui.is_some()
        && focused_before_ui == focused_after_ui
        && ctx.output(|o| o.ime.is_some())
        && !ctx.memory(|m| m.any_popup_open())
        && !ui_kit::any_text_edit_context_menu_open(ctx)
        && host.ctx().interaction.ctx_menu.is_none()
        && chrome_key_before_ui == host.center_chrome_key()
    {
        let active_note_text_id = {
            let st = host.ctx_mut();
            st.dialogs.note.note_edit.as_ref().map(|(r, c, _)| {
                crate::note_editor_dialog::note_editor_text_id(
                    st.dialogs.note.note_edit_sheet,
                    *r,
                    *c,
                )
            })
        };
        let allow_vertical_arrows = focused_after_ui == active_note_text_id;
        ctx.input_mut(|i| {
            i.events
                .retain(|ev| !should_drain_focused_text_edit_event(ev, allow_vertical_arrows));
        });
    }
}

// ============================================================================
// 7. Standalone Zero-SheetApp Unit Tests
// ============================================================================

/// 帧尾 AccessKit 焦点不变量兜底：
/// egui 0.31 的 `Focus::end_pass` 会为首帧刚获焦（`recently_gained_focus`）的控件保留一帧焦点，
/// 而 `ContextImpl::end_pass` 构造 `accesskit::TreeUpdate` 时直接填入 `memory.focused()`，
/// 不校验该节点是否存在于 `this_pass.accesskit_state.nodes`；缺失时 Windows 侧 `accesskit_consumer`
/// 会在 `Tree::validate_global` 直接 panic 闪退。
/// 在不丢弃本 pass（`!ctx.will_discard()`）时，若焦点 ID 缺失于本 pass 节点表，则主动放弃该悬空焦点并重绘。
pub(crate) fn sanitize_dangling_accesskit_focus(ctx: &egui::Context) {
    if ctx.will_discard() {
        return;
    }
    let Some(focused) = ctx.memory(|m| m.focused()) else {
        return;
    };
    let missing_node = ctx.viewport(|v| {
        v.this_pass
            .accesskit_state
            .as_ref()
            .is_some_and(|s| !s.nodes.contains_key(&focused))
    });
    if missing_node {
        ctx.memory_mut(|m| m.surrender_focus(focused));
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::CanvasFocusKey;

    #[test]
    fn autosave_label_stays_visible_and_clickable_at_compact_and_wide_widths() {
        use egui::accesskit::{Role, Toggled};
        let _env = crate::test_env::TestEnv::new("autosave-ribbon-click");
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        ctx.enable_accesskit();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.app.prefs.autosave = false;
        let original_dirty = app.wb.dirty;
        for width in [760.0, 1024.0, 1440.0] {
            let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(width, 720.0));
            let draw = |app: &mut crate::SheetApp, events| {
                ctx.run(
                    egui::RawInput { screen_rect: Some(screen), events, ..Default::default() },
                    |ctx| { let _ = update_phase3_top_chrome_and_formula_bar(app, ctx); },
                )
            };
            let _ = draw(&mut app, vec![]);
            for enabled in [true, false] {
                let out = draw(&mut app, vec![]);
                let label = out.shapes.iter().find_map(|s| {
                    let egui::Shape::Text(t) = &s.shape else { return None; };
                    if t.galley.text() != "自动保存" { return None; }
                    let rect = Rect::from_min_size(t.pos, t.galley.size());
                    assert!(!t.galley.elided && s.clip_rect.contains_rect(rect) && screen.contains_rect(rect),
                        "{width} 自动保存标签被裁剪 {rect:?}");
                    Some(rect)
                }).unwrap_or_else(|| panic!("{width} 缺少自动保存标签"));
                let tree = out.platform_output.accesskit_update.as_ref().unwrap();
                let button = tree.nodes.iter().map(|(_, node)| node)
                    .find(|node| node.role() == Role::Button && node.label() == Some("自动保存"))
                    .expect("自动保存应可由辅助技术识别");
                assert_eq!(button.toggled(), Some(if enabled { Toggled::False } else { Toggled::True }));
                let bounds = button.bounds().unwrap();
                // 用标签开启，再用文字左侧的开关关闭。两处都必须属于同一点击范围。
                let pos = if enabled {
                    label.center()
                } else {
                    egui::pos2((bounds.x0 as f32 + label.left()) * 0.5, label.center().y)
                };
                let _ = draw(&mut app, vec![egui::Event::PointerMoved(pos)]);
                for pressed in [true, false] {
                    let _ = draw(&mut app, vec![egui::Event::PointerButton {
                        pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
                    }]);
                }
                assert_eq!(app.app.autosave, enabled, "{width} 单击开关或文字应切换状态");
                assert_eq!(app.app.prefs.autosave, enabled);
                assert_eq!(crate::ui_prefs::UiPrefs::load().autosave, enabled);
                assert!(app.status.contains(if enabled { "已开启自动保存" } else { "已关闭自动保存，按 Ctrl+S 保存" }));
                assert_eq!(app.wb.dirty, original_dirty);
                assert!(!app.undo.can_undo());
            }
        }
    }

    #[test]
    fn autosave_host_toggle_writes_shared_original_and_stays_scoped_after_guest_leaves() {
        let env = crate::test_env::TestEnv::new("autosave-host-switch");
        let (path, mut host, mut guest) =
            crate::document_tests::sharing_fixes_tests::connect_shared_drive_delegated_pair(
                &env, "shared-switch.xlsx", crate::document_tests::book(10.0),
            );
        host.workspace.has_open_workbook = true;
        host.app.autosave = false;
        host.app.prefs.autosave = false;
        host.app.prefs.save();
        guest.app.autosave = true;
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let click = |app: &mut crate::SheetApp| {
            let draw = |app: &mut crate::SheetApp, events| {
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024., 720.))),
                        events,
                        ..Default::default()
                    },
                    |ctx| { let _ = update_phase3_top_chrome_and_formula_bar(app, ctx); },
                )
            };
            let _ = draw(app, vec![]);
            let out = draw(app, vec![]);
            let pos = out.shapes.iter().find_map(|s| {
                let egui::Shape::Text(t) = &s.shape else { return None };
                (t.galley.text() == "自动保存").then(|| t.pos + t.galley.size() * 0.5)
            }).expect("host AutoSave switch");
            let _ = draw(app, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = draw(app, vec![egui::Event::PointerButton {
                    pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
                }]);
            }
        };

        guest.sel = (0, 0);
        guest.sel_end = guest.sel;
        guest.begin_edit(Some("35".into()));
        assert!(guest.commit_edit(None));
        let deadline = Instant::now() + Duration::from_secs(8);
        while host.wb.sheet(0).value(0, 0) != Value::Number(35.0)
            || host.doc.collab.peers_list.len() < 2
        {
            guest.drain_collab_outbox_frame();
            host.poll_net();
            guest.poll_net();
            assert!(Instant::now() < deadline, "guest edit did not reach host");
            std::thread::sleep(Duration::from_millis(5));
        }
        host.tasks.last_edit = Some(Instant::now() - Duration::from_secs(6));
        host.tick_autosave(None);
        assert!(host.tasks.saving.is_none() && host.wb.dirty);
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(10.0));
        let host_tip = normal_autosave_toggle_tooltip(true, false, false);
        assert!(host_tip.contains("主持人的电脑负责写入共享原件"));
        assert!(host_tip.contains("在线成员都可按 Ctrl+S 直接保存共享原件"));
        let deadline = Instant::now() + Duration::from_secs(8);
        while guest.tasks.shared_autosave != Some(false) {
            host.poll_net();
            guest.poll_net();
            assert!(Instant::now() < deadline, "missing initial room policy");
            std::thread::sleep(Duration::from_millis(5));
        }
        click(&mut guest);
        while guest.tasks.shared_autosave != Some(true) || host.tasks.shared_autosave != Some(true) {
            host.poll_net();
            guest.poll_net();
            assert!(Instant::now() < deadline, "member toggle did not converge");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(host.tasks.shared_autosave, Some(true));
        assert!(!host.app.autosave && !crate::ui_prefs::UiPrefs::load().autosave);
        let deadline = Instant::now() + Duration::from_secs(12);
        while host.wb.dirty || guest.wb.dirty || host.tasks.saving.is_some() {
            host.poll_net();
            host.tick_autosave(None);
            host.poll_save();
            guest.poll_net();
            guest.tick_autosave(None);
            assert!(guest.tasks.saving.is_none() && guest.tasks.last_save_ms.is_none());
            assert!(Instant::now() < deadline, "save or receipt stalled: {}", host.status);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(host.tasks.last_save_ms.is_some());
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(35.0));
        click(&mut host);
        let deadline = Instant::now() + Duration::from_secs(8);
        while guest.tasks.shared_autosave != Some(false) {
            host.poll_net();
            guest.poll_net();
            assert!(Instant::now() < deadline, "host toggle did not reach peer");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(guest.app.autosave);
        click(&mut guest);
        while host.tasks.shared_autosave != Some(true) {
            host.poll_net();
            guest.poll_net();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        guest.leave_session();
        let deadline = Instant::now() + Duration::from_secs(8);
        while host.doc.collab.peers_list.len() > 1 {
            host.poll_net();
            assert!(Instant::now() < deadline, "guest did not leave");
            std::thread::sleep(Duration::from_millis(5));
        }
        click(&mut host);
        assert_eq!(host.tasks.shared_autosave, Some(false));
        click(&mut host);
        assert_eq!(host.tasks.shared_autosave, Some(true));
        assert!(!host.app.autosave && !crate::ui_prefs::UiPrefs::load().autosave);
        host.leave_session();
    }

    #[test]
    fn autosave_guest_cannot_toggle_host_managed_workbook() {
        let env = crate::test_env::TestEnv::new("autosave-ribbon-guest");
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        ctx.enable_accesskit();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let path = env.path("managed.xlsx");
        let (_host, port) = crate::net::host_for_test(1, "Host", "managed.xlsx", "test");
        app.net = Some(crate::net::join(
            2, "Guest".into(), "managed.xlsx".into(), &format!("127.0.0.1:{port}"), "test".into(),
        ).unwrap());
        app.wb.path = Some(path.clone());
        app.doc.collab.shared_client_source = Some((app.doc_uid, path));
        app.doc.collab.joined_doc = true;
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = true;
        app.app.prefs.autosave = true;
        assert!(app.is_delegated_collab_client());
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(760., 620.));
        let draw = |app: &mut crate::SheetApp, events| {
            ctx.run(
                egui::RawInput { screen_rect: Some(screen), events, ..Default::default() },
                |ctx| { let _ = update_phase3_top_chrome_and_formula_bar(app, ctx); },
            )
        };
        let _ = draw(&mut app, vec![]);
        let out = draw(&mut app, vec![]);
        let pos = out.shapes.iter().find_map(|s| {
            let egui::Shape::Text(t) = &s.shape else { return None; };
        if t.galley.text() != "暂不可用" { return None; }
            let rect = Rect::from_min_size(t.pos, t.galley.size());
            assert!(screen.contains_rect(rect) && s.clip_rect.contains_rect(rect));
            Some(rect.center())
        }).expect("访客必须能看到保存方式");
        let tree = out.platform_output.accesskit_update.as_ref().unwrap();
        assert!(tree.nodes.iter().any(|(_, n)| n.label() == Some("暂不可用") && n.is_disabled()));
        let _ = draw(&mut app, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = draw(&mut app, vec![egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
            }]);
        }
        assert!(app.app.autosave && app.app.prefs.autosave);
        assert!(app.tasks.shared_autosave.is_none());

        // 尚未收到房间设置时不能误改本机偏好。副本和原件的回执彼此独立。
        use crate::collab_session::CollabSaveStatus;
        let pill = |status, has_local_copy| {
            collab_save_status_pill_spec(&status, has_local_copy, theme::palette()).unwrap()
        };
        let unconfirmed = pill(CollabSaveStatus::GuestSyncedHostSaved { last_saved_hhmm: None }, false);
        assert!(!unconfirmed.text.contains("已保存"));
        assert!(unconfirmed.tooltip.contains("Ctrl+S 直接保存共享原件"));
        assert!(unconfirmed.tooltip.contains("Ctrl+Shift+S 单独另存副本"));
        let saved = CollabSaveStatus::GuestSyncedHostSaved { last_saved_hhmm: Some((9, 5)) };
        assert_eq!(pill(saved.clone(), false).text, "已同步 · 共享原件已保存 09:05");
        let copy = pill(saved, true);
        assert_eq!(copy.text, "已同步 · 本地副本");
        assert!(copy.tooltip.contains("共享原件上次保存于 09:05"));
        assert!(copy.tooltip.contains("Ctrl+S 同时保存共享原件和本地副本"));
        let saving = pill(CollabSaveStatus::GuestSyncedWaitingHostSave {
            requesting_save: true,
            last_saved_hhmm: Some((9, 5)),
        }, true);
        assert_eq!(saving.text, "正在保存共享原件…");
        assert!(saving.tooltip.contains("等待保存确认") && saving.tooltip.contains("09:05"));
        let draft = guest_draft_pill_spec(true, theme::palette());
        assert!(draft.tooltip.contains("只保存已提交的内容"));
        assert!(draft.tooltip.contains("Ctrl+S 提交并同时保存共享原件和本地副本"));
        let disconnected = CollabSaveStatus::GuestDisconnected { dirty: true };
        assert!(!guest_save_tooltip(&disconnected, false).contains("Ctrl+S"));
        let local_only = guest_save_tooltip(&CollabSaveStatus::GuestSyncedUnsyncedLocal, true);
        assert!(local_only.contains("无法同步") && local_only.contains("Ctrl+Shift+S"));

        crate::i18n::sync_current_lang(crate::i18n::AppLang::EnUs);
        let pending = CollabSaveStatus::GuestSyncedWaitingHostSave {
            requesting_save: false,
            last_saved_hhmm: None,
        };
        assert!(guest_save_tooltip(&pending, false).contains("Ctrl+S saves the shared original directly"));
        assert!(guest_save_tooltip(&pending, true).contains("Ctrl+S saves both"));
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
    }

    fn sample_chrome_key() -> CenterChromeKey {
        CenterChromeKey {
            doc_uid: 1,
            sheet_idx: 0,
            sel: (0, 0),
            sel_end: (0, 0),
            extra_sel_len: 0,
            doc_gen: 1,
            edit_spot: None,
            edit_mode: None,
            ribbon_tab: 1,
            ribbon_collapsed: false,
            show_start: false,
            show_formulas: false,
            backstage: false,
            dialog_modal: false,
            canvas_focus: CanvasFocusKey::Grid,
            non_ai_sidebar: None,
            overlay_fp: 0,
        }
    }

    #[test]
    fn chrome_sync_decisions_distinguish_immediate_bounded_and_deferred() {
        let pre = sample_chrome_key();
        assert_eq!(
            decide_chrome_sync(&pre, &pre, false, false, 0),
            ChromeSyncAction::None
        );

        let mut nav = pre;
        nav.sel = (1, 0);
        nav.sel_end = (1, 0);
        assert_eq!(
            decide_chrome_sync(&pre, &nav, false, false, 0),
            ChromeSyncAction::BoundedDiscard("chrome_sync_after_center")
        );
        assert_eq!(
            decide_chrome_sync(&pre, &nav, false, false, 1),
            ChromeSyncAction::BoundedDiscard("chrome_sync_after_center")
        );
        assert_eq!(
            decide_chrome_sync(&pre, &nav, false, false, 2),
            ChromeSyncAction::DeferredRepaint
        );

        let mut edit_start = pre;
        edit_start.edit_spot = Some(EditSpot::Grid);
        assert_eq!(
            decide_chrome_sync(&pre, &edit_start, false, true, 5),
            ChromeSyncAction::ImmediateDiscard("edit_transition_sync")
        );

        let mut tab_flip = pre;
        tab_flip.ribbon_tab = 2;
        assert_eq!(
            decide_chrome_sync(&pre, &tab_flip, false, false, 3),
            ChromeSyncAction::ImmediateDiscard("edit_transition_sync")
        );

        for mut changed in [pre, pre, pre, pre, pre] {
            changed.overlay_fp = 42;
            assert_eq!(
                decide_chrome_sync(&pre, &changed, false, false, 4),
                ChromeSyncAction::ImmediateDiscard("edit_transition_sync")
            );
        }
        let mut backstage = pre;
        backstage.backstage = true;
        assert_eq!(
            decide_chrome_sync(&pre, &backstage, false, false, 4),
            ChromeSyncAction::ImmediateDiscard("edit_transition_sync")
        );
        let mut start_page = pre;
        start_page.show_start = true;
        assert_eq!(
            decide_chrome_sync(&pre, &start_page, false, false, 4),
            ChromeSyncAction::ImmediateDiscard("edit_transition_sync")
        );
        let mut collapsed = pre;
        collapsed.ribbon_collapsed = true;
        assert_eq!(
            decide_chrome_sync(&pre, &collapsed, false, false, 4),
            ChromeSyncAction::ImmediateDiscard("edit_transition_sync")
        );
        let mut focus_flip = pre;
        focus_flip.canvas_focus = CanvasFocusKey::Chart(0);
        assert_eq!(
            decide_chrome_sync(&pre, &focus_flip, false, false, 5),
            ChromeSyncAction::ImmediateDiscard("edit_transition_sync")
        );
        let mut sidebar_flip = pre;
        sidebar_flip.non_ai_sidebar = Some(RightSidebarSlot::PivotFields);
        assert_eq!(
            decide_chrome_sync(&pre, &sidebar_flip, false, false, 5),
            ChromeSyncAction::ImmediateDiscard("edit_transition_sync")
        );
    }

    #[test]
    fn idle_repaint_schedule_prioritizes_busy_then_ants_then_net_then_sleep() {
        assert_eq!(
            compute_idle_repaint_interval(true, true, Some(Duration::from_secs(5))),
            Some(Duration::from_millis(120))
        );
        assert_eq!(
            compute_idle_repaint_interval(false, true, Some(Duration::from_secs(5))),
            Some(Duration::from_millis(166))
        );
        assert_eq!(
            compute_idle_repaint_interval(false, true, Some(Duration::from_millis(40))),
            Some(Duration::from_millis(40))
        );
        assert_eq!(
            compute_idle_repaint_interval(false, false, Some(Duration::from_secs(4))),
            Some(Duration::from_secs(4))
        );
        assert_eq!(
            compute_idle_repaint_interval(false, false, Some(Duration::ZERO)),
            Some(Duration::ZERO)
        );
        assert_eq!(compute_idle_repaint_interval(false, false, None), None);
    }

    #[test]
    fn window_geom_preserves_unmaximized_bounds_and_rejects_tiny_windows() {
        let normal = next_saved_window_geom(
            false,
            100,
            50,
            1280,
            800,
            None,
            (None, None, None, None),
        );
        assert_eq!(normal, (100, 50, 1280, 800, false));

        // Maximizing must keep the prior unmaximized rectangle while setting maximized=true.
        let max_geom = next_saved_window_geom(
            true,
            -8,
            -8,
            1920,
            1080,
            Some(normal),
            (None, None, None, None),
        );
        assert_eq!(max_geom, (100, 50, 1280, 800, true));

        // Tiny transient resize (<760x420) must preserve previous saved bounds.
        let tiny = next_saved_window_geom(
            false,
            10,
            10,
            300,
            200,
            Some(normal),
            (None, None, None, None),
        );
        assert_eq!(tiny, normal);
    }

    #[test]
    fn clean_typing_surface_respects_overlay_flag() {
        let ctx = egui::Context::default();
        assert!(is_clean_grid_typing_surface(false, &ctx));
        assert!(!is_clean_grid_typing_surface(true, &ctx));
    }

    #[test]
    fn focused_text_edit_event_drain_preserves_navigation_and_shortcuts() {
        let mk = |key: Key, pressed: bool, modifiers: egui::Modifiers| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers,
        };
        assert!(should_drain_focused_text_edit_event(
            &egui::Event::Text("a".into()),
            false
        ));
        assert!(should_drain_focused_text_edit_event(
            &egui::Event::Ime(egui::ImeEvent::Preedit("ni".into())),
            false
        ));
        assert!(should_drain_focused_text_edit_event(
            &mk(Key::A, true, egui::Modifiers::NONE),
            false
        ));
        assert!(should_drain_focused_text_edit_event(
            &mk(Key::Enter, true, egui::Modifiers::NONE),
            true
        ));
        assert!(should_drain_focused_text_edit_event(
            &mk(Key::Tab, false, egui::Modifiers::NONE),
            false
        ));
        assert!(should_drain_focused_text_edit_event(
            &mk(Key::F, false, egui::Modifiers::COMMAND),
            false
        ));
        // Tab / Escape / Command / Ctrl / Alt must be preserved
        assert!(!should_drain_focused_text_edit_event(
            &mk(Key::Tab, true, egui::Modifiers::NONE),
            true
        ));
        assert!(!should_drain_focused_text_edit_event(
            &mk(Key::Escape, true, egui::Modifiers::NONE),
            true
        ));
        assert!(!should_drain_focused_text_edit_event(
            &mk(Key::Enter, true, egui::Modifiers::COMMAND),
            true
        ));
        assert!(!should_drain_focused_text_edit_event(
            &mk(Key::ArrowDown, true, egui::Modifiers::ALT),
            true
        ));
        // Vertical arrows & Enter drained only when multiline TextEdit locks them;
        // singleline/dialog inputs preserve Key::Enter (pressed) while draining KeyUp everywhere.
        assert!(!should_drain_focused_text_edit_event(
            &mk(Key::ArrowDown, true, egui::Modifiers::NONE),
            false
        ));
        assert!(!should_drain_focused_text_edit_event(
            &mk(Key::Enter, true, egui::Modifiers::NONE),
            false
        ));
        assert!(should_drain_focused_text_edit_event(
            &mk(Key::Enter, false, egui::Modifiers::NONE),
            false
        ));
        assert!(should_drain_focused_text_edit_event(
            &mk(Key::ArrowDown, true, egui::Modifiers::NONE),
            true
        ));
    }

    #[test]
    fn should_prioritize_window_activates_for_any_tab_autosave_or_bg_recalc() {
        let mut active_tasks = DocumentTasks::default();
        let mut active_calc = crate::doc_session::DocCalcState::new_blank();
        let mut tabs = vec![TabSlot::Active];

        // Idle single tab never requests priority boost.
        assert!(!should_prioritize_window(&active_tasks, &active_calc, &tabs, true));
        assert!(!should_prioritize_window(&active_tasks, &active_calc, &tabs, false));

        // Single-tab non-collab large autosave activates priority only when focused.
        active_tasks.large_autosave_running = true;
        assert!(should_prioritize_window(&active_tasks, &active_calc, &tabs, true));
        assert!(!should_prioritize_window(&active_tasks, &active_calc, &tabs, false));
        active_tasks.large_autosave_running = false;

        // Active tab background recalc channels activate priority without collab hosting.
        let (_recalc_tx, recalc_rx) = std::sync::mpsc::channel();
        active_calc.bg_recalc_rx = Some(recalc_rx);
        assert!(should_prioritize_window(&active_tasks, &active_calc, &tabs, true));
        assert!(!should_prioritize_window(&active_tasks, &active_calc, &tabs, false));
        active_calc.bg_recalc_rx = None;

        active_tasks.recalc_cancel = Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        assert!(should_prioritize_window(&active_tasks, &active_calc, &tabs, true));
        active_tasks.recalc_cancel = None;

        active_tasks.save_recalculating = true;
        assert!(should_prioritize_window(&active_tasks, &active_calc, &tabs, true));
        active_tasks.save_recalculating = false;

        // Parked tab with large autosave or background recalc activates priority even when
        // the active tab is idle and non-collaborative.
        let wb = sheetcore::Workbook::new_blank();
        let mut parked = Box::new(crate::doc_session::DocSession {
            title: "Parked.xlsx".into(),
            core: crate::doc_session::DocCore {
                wb: wb.clone(),
                undo: sheetcore::undo::UndoStack::default(),
                sheet_idx: 0,
                sel: (0, 0),
                sel_end: (0, 0),
                doc_gen: 0,
                doc_uid: 2,
                tasks: Box::default(),
                net: None,
            },
            state: Box::new(DocState::new_for_blank(&wb)),
        });
        parked.core.tasks.large_autosave_running = true;
        tabs.push(TabSlot::Parked(parked));
        assert!(should_prioritize_window(&active_tasks, &active_calc, &tabs, true));
        assert!(!should_prioritize_window(&active_tasks, &active_calc, &tabs, false));

        if let TabSlot::Parked(doc) = &mut tabs[1] {
            doc.core.tasks.large_autosave_running = false;
        }
        assert!(!should_prioritize_window(&active_tasks, &active_calc, &tabs, true));

        let (_tx, rx) = std::sync::mpsc::channel();
        if let TabSlot::Parked(doc) = &mut tabs[1] {
            doc.state.calc.bg_recalc_rx = Some(rx);
        }
        assert!(should_prioritize_window(&active_tasks, &active_calc, &tabs, true));

        if let TabSlot::Parked(doc) = &mut tabs[1] {
            doc.state.calc.bg_recalc_rx = None;
            doc.core.tasks.save_recalculating = true;
        }
        assert!(should_prioritize_window(&active_tasks, &active_calc, &tabs, true));

        if let TabSlot::Parked(doc) = &mut tabs[1] {
            doc.core.tasks.save_recalculating = false;
        }
        assert!(!should_prioritize_window(&active_tasks, &active_calc, &tabs, true));
    }

    #[test]
    fn dangling_accesskit_focus_guard_prevents_tree_validation_panic() {
        struct NoopHandler;
        impl accesskit_consumer::TreeChangeHandler for NoopHandler {
            fn node_added(&mut self, _node: &accesskit_consumer::Node) {}
            fn node_updated(
                &mut self,
                _old_node: &accesskit_consumer::Node,
                _new_node: &accesskit_consumer::Node,
            ) {
            }
            fn focus_moved(
                &mut self,
                _old_node: Option<&accesskit_consumer::Node>,
                _new_node: Option<&accesskit_consumer::Node>,
            ) {
            }
            fn node_removed(&mut self, _node: &accesskit_consumer::Node) {}
        }

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0));
        let ghost_id = egui::Id::new("ghost_unrendered_focus_target");
        let real_id = egui::Id::new("real_rendered_focus_target");

        // 1. Dangling focus on an unrendered widget is surrendered so AccessKit never panics.
        let out1 = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = ui.interact(
                        egui::Rect::from_min_size(egui::pos2(16.0, 16.0), egui::vec2(80.0, 24.0)),
                        real_id,
                        egui::Sense::click(),
                    );
                });
                ctx.memory_mut(|m| m.request_focus(ghost_id));
                sanitize_dangling_accesskit_focus(ctx);
            },
        );
        let upd1 = out1
            .platform_output
            .accesskit_update
            .expect("AccessKit TreeUpdate expected");
        let mut tree = accesskit_consumer::Tree::new(upd1, true);
        assert!(ctx.memory(|m| m.focused().is_none()));

        // 2. Focus on a rendered widget in the current pass is preserved intact.
        let out2 = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let resp = ui.interact(
                        egui::Rect::from_min_size(egui::pos2(16.0, 16.0), egui::vec2(80.0, 24.0)),
                        real_id,
                        egui::Sense::click(),
                    );
                    resp.request_focus();
                });
                sanitize_dangling_accesskit_focus(ctx);
            },
        );
        let upd2 = out2
            .platform_output
            .accesskit_update
            .expect("AccessKit TreeUpdate expected");
        let mut handler = NoopHandler;
        tree.update_and_process_changes(upd2, &mut handler);
        assert!(ctx.memory(|m| m.has_focus(real_id)));
    }

    #[test]
    fn idle_collab_room_sleeps_zero_hz_and_schedules_exact_time_sensitive_deadlines() {
        let _env = crate::test_env::TestEnv::new("idle-collab-zero-hz");
        let ctx = egui::Context::default();
        let mut host = crate::SheetApp::new_with_context(&ctx, None);
        host.workspace.show_start = false;
        host.workspace.has_open_workbook = true;
        host.app.autosave = false;
        host.app.prefs.autosave = false;
        host.app.prefs.autorecover = false;

        let (host_net, port) = crate::net::host_for_test(1, "Host", "idle.xlsx", "pw");
        host_net.set_wake_ctx(&ctx);
        host.net = Some(host_net);
        host.doc.collab.peer = Some(sheetcore::sync::Peer::new(1));

        let mut guest = crate::SheetApp::new_with_context(&ctx, None);
        guest.workspace.show_start = false;
        guest.workspace.has_open_workbook = true;
        guest.app.autosave = false;
        guest.app.prefs.autosave = false;
        guest.app.prefs.autorecover = false;
        let guest_net = crate::net::join(
            2,
            "Guest".into(),
            "idle.xlsx".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .unwrap();
        guest_net.set_wake_ctx(&ctx);
        guest.net = Some(guest_net);
        guest.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));

        // 等待 Guest 完成握手和初始快照
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            host.poll_net();
            guest.poll_net();
            if guest.doc.collab.joined_doc
                && !guest.doc.collab.in_snapshot
                && guest.net.as_ref().is_some_and(|n| n.is_live())
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot);

        // 1. 完全静置、已收敛的 Host / Guest：协作唤醒延迟必须为 None（0Hz 休眠）
        let now = Instant::now();
        let host_delay = crate::collab_session::collab_session_repaint_delay(
            host.net.as_ref(),
            &host.doc.collab,
            &host.tasks,
            true,
            now,
        );
        assert_eq!(host_delay, None, "静置 Host 协作会话不得安排周期重绘");
        assert_eq!(compute_idle_repaint_interval(false, false, host_delay), None);

        let guest_delay = crate::collab_session::collab_session_repaint_delay(
            guest.net.as_ref(),
            &guest.doc.collab,
            &guest.tasks,
            true,
            now,
        );
        assert_eq!(guest_delay, None, "静置 Guest 协作会话不得安排周期重绘");
        assert_eq!(compute_idle_repaint_interval(false, false, guest_delay), None);

        // 2. 切到纯本地新标签，将协作房间停放至后台标签：后台静置协作标签同样返回 None（0Hz 休眠）
        host.open_in_new_tab(std::path::PathBuf::new());
        assert_eq!(host.workspace.tabs.len(), 2);
        let parked_delay = match &host.workspace.tabs[0] {
            TabSlot::Parked(d) => crate::collab_session::parked_tab_repaint_delay(d, now),
            TabSlot::Active => panic!("tab 0 should be parked"),
        };
        assert_eq!(parked_delay, None, "后台挂起的静置协作标签必须返回 None 实现 0Hz 休眠");
        host.switch_tab(0);

        // 3. 持编辑态单元格锁（my_lock）：返回距 8s 续期的精准延迟，防失焦无闪烁时 20s 租约超时
        host.doc.collab.my_lock = Some((0, 0, 0));
        host.doc.collab.lock_renew = now - Duration::from_secs(2);
        let lock_delay = crate::collab_session::collab_session_repaint_delay(
            host.net.as_ref(),
            &host.doc.collab,
            &host.tasks,
            true,
            now,
        );
        assert_eq!(lock_delay, Some(Duration::from_secs(6)));
        assert_eq!(
            compute_idle_repaint_interval(false, false, lock_delay),
            Some(Duration::from_secs(6))
        );
        // 超过 8s 边界时钳位到 50ms 下限避免 0ms 忙等
        host.doc.collab.lock_renew = now - Duration::from_secs(9);
        assert_eq!(
            crate::collab_session::collab_session_repaint_delay(
                host.net.as_ref(),
                &host.doc.collab,
                &host.tasks,
                true,
                now,
            ),
            Some(Duration::from_millis(50))
        );
        host.doc.collab.my_lock = None;

        // 4. failover_retry_at：返回精确剩余重试时间
        host.doc.collab.failover_retry_at = Some(now + Duration::from_millis(240));
        assert_eq!(
            crate::collab_session::collab_session_repaint_delay(
                host.net.as_ref(),
                &host.doc.collab,
                &host.tasks,
                true,
                now,
            ),
            Some(Duration::from_millis(240))
        );
        host.doc.collab.failover_retry_at = None;

        // 5. 非空可排空 outbox：返回 Duration::ZERO 立即继续排空
        {
            let net = host.net.as_ref().unwrap();
            let op = host
                .doc
                .collab
                .peer
                .as_mut()
                .unwrap()
                .local_set_shared(0, 0, 0, &Cell { value: Value::Number(42.0), formula: None });
            host.doc
                .collab
                .outbox
                .enqueue_cells(host.doc_uid, &net.outbox_session_id(), vec![op]);
        }
        assert_eq!(
            crate::collab_session::collab_session_repaint_delay(
                host.net.as_ref(),
                &host.doc.collab,
                &host.tasks,
                true,
                now,
            ),
            Some(Duration::ZERO)
        );
        host.doc.collab.outbox.clear();

        // 6. delegated_save_pending：8s 超时窗口内返回精确剩余延迟，超时后返回 None 不死循环
        guest.doc.collab.delegated_save_pending = Some((guest.doc_uid, now - Duration::from_secs(3)));
        assert_eq!(
            crate::collab_session::collab_session_repaint_delay(
                guest.net.as_ref(),
                &guest.doc.collab,
                &guest.tasks,
                true,
                now,
            ),
            Some(Duration::from_secs(5))
        );
        guest.doc.collab.delegated_save_pending = Some((guest.doc_uid, now - Duration::from_secs(9)));
        assert_eq!(
            crate::collab_session::collab_session_repaint_delay(
                guest.net.as_ref(),
                &guest.doc.collab,
                &guest.tasks,
                true,
                now,
            ),
            None
        );
        guest.doc.collab.delegated_save_pending = None;

        // 7. guest_unconfirmed_since：Guest 有未确认编辑且在 5s 宽限内返回精确剩余延迟；
        //    超过 5s 后返回 None（交由 AutoRecover 自身节奏处理）；确认后返回 None。
        guest.net.as_ref().unwrap().mark_unconfirmed_guest_edit_for_test();
        guest.tasks.guest_unconfirmed_since = Some(now - Duration::from_secs(1));
        assert_eq!(
            crate::collab_session::collab_session_repaint_delay(
                guest.net.as_ref(),
                &guest.doc.collab,
                &guest.tasks,
                true,
                now,
            ),
            Some(Duration::from_secs(4))
        );
        guest.tasks.guest_unconfirmed_since = Some(now - Duration::from_secs(6));
        assert_eq!(
            crate::collab_session::collab_session_repaint_delay(
                guest.net.as_ref(),
                &guest.doc.collab,
                &guest.tasks,
                true,
                now,
            ),
            None
        );
        guest.tasks.guest_unconfirmed_since = None;

        // 8. 端到端 Phase 6 验证：静置协作房间（Host + 后台协作标签）运行 update_phase6 后 repaint_delay == Duration::MAX
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0));
        let mut last_delay = Duration::ZERO;
        for _ in 0..3 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    update_phase6_overlays_probes_and_repaint_schedule(
                        &mut *host,
                        ctx,
                        None,
                        Instant::now(),
                        true,
                    );
                },
            );
            last_delay = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        }
        assert_eq!(
            last_delay,
            Duration::MAX,
            "静置协作房间通过 Phase 6 后 repaint_delay 必须为 Duration::MAX（0Hz 休眠）"
        );

        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn parse_zoom_percent_accepts_presets_suffixes_fullwidth_and_rejects_invalid_or_out_of_range() {
        assert_eq!(STATUS_ZOOM_PRESETS, [25, 50, 75, 100, 125, 150, 200, 300, 400]);
        for &pct in &STATUS_ZOOM_PRESETS {
            assert!((ZOOM_MIN_PCT..=ZOOM_MAX_PCT).contains(&pct));
            assert_eq!(parse_zoom_percent(&format!("{pct}%")), Ok(pct));
        }
        assert_eq!(parse_zoom_percent("10"), Ok(10));
        assert_eq!(parse_zoom_percent("400"), Ok(400));
        assert_eq!(parse_zoom_percent(" 135 % "), Ok(135));
        assert_eq!(parse_zoom_percent("１２５％"), Ok(125));
        assert_eq!(parse_zoom_percent("＋８５．６％"), Ok(86));
        assert_eq!(parse_zoom_percent("125.4"), Ok(125));
        assert_eq!(parse_zoom_percent("10.0%"), Ok(10));
        assert_eq!(parse_zoom_percent("400.0%"), Ok(400));

        assert_eq!(parse_zoom_percent(""), Err(ZoomPercentParseError::Empty));
        assert_eq!(parse_zoom_percent("   "), Err(ZoomPercentParseError::Empty));

        assert_eq!(parse_zoom_percent("%"), Err(ZoomPercentParseError::Invalid));
        assert_eq!(parse_zoom_percent("％"), Err(ZoomPercentParseError::Invalid));
        assert_eq!(parse_zoom_percent("abc"), Err(ZoomPercentParseError::Invalid));
        assert_eq!(parse_zoom_percent("125%%"), Err(ZoomPercentParseError::Invalid));
        assert_eq!(parse_zoom_percent("NaN"), Err(ZoomPercentParseError::Invalid));
        assert_eq!(parse_zoom_percent("inf"), Err(ZoomPercentParseError::Invalid));

        assert_eq!(parse_zoom_percent("0"), Err(ZoomPercentParseError::OutOfRange));
        assert_eq!(parse_zoom_percent("-50"), Err(ZoomPercentParseError::OutOfRange));
        assert_eq!(parse_zoom_percent("9"), Err(ZoomPercentParseError::OutOfRange));
        assert_eq!(parse_zoom_percent("9.9"), Err(ZoomPercentParseError::OutOfRange));
        assert_eq!(parse_zoom_percent("400.1"), Err(ZoomPercentParseError::OutOfRange));
        assert_eq!(parse_zoom_percent("500"), Err(ZoomPercentParseError::OutOfRange));
    }

    #[test]
    fn h4_fx_idle_scroll_and_wheel_zoom_keep_egui_memory_bounded() {
        let _env = crate::test_env::TestEnv::new("h4-fx-idle-scroll-and-wheel-zoom");
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.editor.fx_expanded = true;
        app.editor.fx_bar_height_manual = true;
        app.editor.fx_bar_height = 64.0;

        let make_lines = |tag: u32| -> String {
            (0..20)
                .map(|i| format!("cell{tag}_line{i:02}_payload_text"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        for r in 0..55u32 {
            app.wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Text(make_lines(r).into()),
                    formula: None,
                },
            );
        }

        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 720.0));
        let run_phase3 = |app: &mut crate::SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    let _ = update_phase3_top_chrome_and_formula_bar(app, ctx);
                },
            )
        };
        let find_fx_text_y = |out: &egui::FullOutput, needle: &str| -> (f32, egui::Pos2) {
            out.shapes
                .iter()
                .find_map(|s| {
                    let egui::Shape::Text(t) = &s.shape else {
                        return None;
                    };
                    if t.galley.text().contains(needle) {
                        Some((t.pos.y, s.clip_rect.center()))
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| panic!("expected formula bar text containing {needle}"))
        };

        // Warm up on A1
        let _ = run_phase3(&mut app, vec![]);
        let out_top = run_phase3(&mut app, vec![]);
        let (y_top, fx_center) = find_fx_text_y(&out_top, "cell0_line00");
        let mem_baseline = ctx.memory(|m| m.data.len());

        // Scroll down inside the expanded idle formula bar while staying on A1, then let
        // smooth-scroll animation settle before checking steady-state preservation.
        let _ = run_phase3(&mut app, vec![egui::Event::PointerMoved(fx_center)]);
        let _ = run_phase3(
            &mut app,
            vec![
                egui::Event::PointerMoved(fx_center),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, -80.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        for _ in 0..12 {
            let _ = run_phase3(&mut app, vec![]);
        }
        let out_scrolled = run_phase3(&mut app, vec![]);
        let (y_scrolled, _) = find_fx_text_y(&out_scrolled, "cell0_line00");
        assert!(
            y_scrolled < y_top - 10.0,
            "expanded idle formula bar should scroll down on wheel input (top={y_top}, scrolled={y_scrolled})"
        );

        // Staying on the same cell A1 must preserve manual scroll position
        let out_same_cell = run_phase3(&mut app, vec![]);
        let (y_same_cell, _) = find_fx_text_y(&out_same_cell, "cell0_line00");
        assert!(
            (y_same_cell - y_scrolled).abs() < 0.5,
            "staying on the same cell must preserve manual scroll offset (scrolled={y_scrolled}, same={y_same_cell})"
        );

        // Moving to a different cell must reset scroll offset back to top
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        let _ = run_phase3(&mut app, vec![]);
        let out_next_cell = run_phase3(&mut app, vec![]);
        let (y_next_cell, _) = find_fx_text_y(&out_next_cell, "cell1_line00");
        assert!(
            (y_next_cell - y_top).abs() < 0.5,
            "moving to a different cell must reset idle formula bar scroll to top (top={y_top}, next={y_next_cell})"
        );

        // Visiting 50+ distinct cells must keep egui::Memory::data O(1) bounded
        for r in 2..55u32 {
            app.sel = (r, 0);
            app.sel_end = (r, 0);
            let _ = run_phase3(&mut app, vec![]);
        }
        let mem_after_cells = ctx.memory(|m| m.data.len());
        assert!(
            mem_after_cells <= mem_baseline + 4,
            "visiting 55 cells must not leak per-cell ScrollArea state into egui::Memory (baseline={mem_baseline}, after={mem_after_cells})"
        );

        // Wheel zoom remainder across 50 distinct doc_uids must use a single constant slot
        let mut z = 1.0_f32;
        z = step_wheel_zoom(&ctx, 10, z, 2.0);
        let mem_after_zoom_1 = ctx.memory(|m| m.data.len());
        let z_same_doc_step2 = step_wheel_zoom(&ctx, 10, z, 2.0);
        // Switching doc_uid resets accumulated remainder
        let z_fresh_doc = step_wheel_zoom(&ctx, 11, z, 2.0);
        // With wheel=2.0 and z=1.0: desired=1.003 -> display=1.00, remainder=+0.003;
        // step 2 on same doc: (1.00+0.003)*1.003=1.006009 -> display=1.01;
        // step 2 on new doc: (1.00+0.0)*1.003=1.003 -> display=1.00.
        assert_eq!(z, 1.0);
        assert_eq!(z_same_doc_step2, 1.01);
        assert_eq!(z_fresh_doc, 1.0);
        for doc_uid in 12..62u64 {
            let _ = step_wheel_zoom(&ctx, doc_uid, 1.0, 2.0);
        }
        let mem_after_zoom_50 = ctx.memory(|m| m.data.len());
        assert_eq!(
            mem_after_zoom_50, mem_after_zoom_1,
            "wheel_zoom_remainder must use a single constant slot across all doc_uids"
        );
    }

    #[test]
    fn m3_measure_fx_edit_wrapped_height_reuses_cached_fx_preview_galley_in_grid_edit() {
        let _env = crate::test_env::TestEnv::new("m3-fx-edit-wrapped-height-cache");
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 720.0));
        // Warm up context fonts
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |_| {},
        );

        let mut ed = EditState::new(
            "=SUM(A1:A10) + \"long wrapped formula bar preview text that wraps over multiple lines\""
                .into(),
        );
        ed.spot = EditSpot::Grid;
        let text_color = theme::palette().text;
        let wrap_w = 240.0_f32;
        let font = egui::TextStyle::Body.resolve(&ctx.style());

        // Simulate grid/editor.rs caching a different zoomed cell-width galley in `ed.cached_galley`.
        let fake_cell_galley = ctx.fonts(|f| {
            f.layout_job(egui::text::LayoutJob::simple(
                ed.buf.clone(),
                FontId::proportional(20.0),
                text_color,
                95.0,
            ))
        });
        *ed.cached_galley.borrow_mut() = Some(crate::CachedEditGalley {
            text: ed.buf.clone(),
            caret: Some(ed.caret),
            color: text_color.to_array(),
            font_size_bits: 20.0_f32.to_bits(),
            wrap_w_bits: 95.0_f32.to_bits(),
            ppp_bits: ctx.pixels_per_point().to_bits(),
            fonts_gen: crate::system_fonts::generation(),
            font_atlas: grid_render_cache::FontAtlasId::current(&ctx),
            galley: fake_cell_galley,
        });

        // 1) First measurement populates `cached_fx_preview_galley`
        let h1 = measure_fx_edit_wrapped_height(&ctx, &ed, text_color, wrap_w);
        let g1 = ed
            .cached_fx_preview_galley
            .borrow()
            .as_ref()
            .expect("EditSpot::Grid measurement must populate cached_fx_preview_galley")
            .galley
            .clone();
        assert!((h1 - g1.size().y).abs() < 0.01);

        // 2) Repeated measurement (e.g. cursor-blink/hover frames) hits cached_fx_preview_galley in O(1)
        let h2 = measure_fx_edit_wrapped_height(&ctx, &ed, text_color, wrap_w);
        let g2 = ed
            .cached_fx_preview_galley
            .borrow()
            .as_ref()
            .unwrap()
            .galley
            .clone();
        assert_eq!(h1, h2);
        assert!(
            std::sync::Arc::ptr_eq(&g1, &g2),
            "measure_fx_edit_wrapped_height must hit cached_fx_preview_galley without relayout"
        );

        // 3) Phase 5 preview reuses the exact same Arc<Galley> without a second relayout
        let g3 = layout_fx_grid_preview_galley(&ctx, &ed, text_color, font, wrap_w, true);
        assert!(
            std::sync::Arc::ptr_eq(&g1, &g3),
            "Phase 5 preview must hit the exact galley populated by Phase 3"
        );

        // 4) Full Phase 3 + Phase 5 steady frames during EditSpot::Grid with fx_expanded == true
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.editor.fx_expanded = true;
        app.editor.fx_bar_height_manual = false;
        app.editing = Some(ed);

        let run_full = |app: &mut crate::SheetApp| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    let preview = update_phase3_top_chrome_and_formula_bar(app, ctx);
                    let _ = update_phase5_central_grid_and_chrome_sync(app, ctx, preview);
                },
            );
        };
        run_full(&mut app);
        let steady_g1 = app
            .editing
            .as_ref()
            .unwrap()
            .cached_fx_preview_galley
            .borrow()
            .as_ref()
            .unwrap()
            .galley
            .clone();
        run_full(&mut app);
        let steady_g2 = app
            .editing
            .as_ref()
            .unwrap()
            .cached_fx_preview_galley
            .borrow()
            .as_ref()
            .unwrap()
            .galley
            .clone();
        assert!(
            std::sync::Arc::ptr_eq(&steady_g1, &steady_g2),
            "steady frames in EditSpot::Grid + fx_expanded must not relayout cached_fx_preview_galley"
        );
    }

    #[test]
    fn m4_fx_and_edit_galley_caches_invalidate_on_dpi_atlas_fonts_gen_and_clear_on_start() {
        let _env = crate::test_env::TestEnv::new("m4-galley-cache-epochs");
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(900.0, 600.0));

        let step_ppp = |ppp: f32| {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            input
                .viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .native_pixels_per_point = Some(ppp);
            let _ = ctx.run(input, |_| {});
        };
        step_ppp(1.0);

        let text: std::sync::Arc<str> =
            "Long multi-line cell value for DPI/atlas invalidation check".into();
        let color = theme::palette().text;
        let wrap_w = 240.0_f32;
        let font = egui::TextStyle::Body.resolve(&ctx.style());

        // --- A. CachedFxIdleGalley ---
        let idle_1 = layout_fx_idle_expanded_galley(&ctx, &text, color, wrap_w);
        let idle_hit = layout_fx_idle_expanded_galley(&ctx, &text, color, wrap_w);
        assert!(std::sync::Arc::ptr_eq(&idle_1, &idle_hit));

        // DPI change invalidates CachedFxIdleGalley
        step_ppp(1.5);
        let idle_dpi = layout_fx_idle_expanded_galley(&ctx, &text, color, wrap_w);
        assert!(
            !std::sync::Arc::ptr_eq(&idle_1, &idle_dpi),
            "CachedFxIdleGalley must invalidate when pixels_per_point changes"
        );
        assert_eq!(idle_dpi.pixels_per_point, 1.5);

        // FontAtlasId change at same DPI invalidates CachedFxIdleGalley
        let atlas_before = grid_render_cache::FontAtlasId::current(&ctx);
        let mut defs = ctx.fonts(|fonts| fonts.lock().fonts.definitions().clone());
        let prop = defs.families[&egui::FontFamily::Proportional].clone();
        defs.families
            .insert(egui::FontFamily::Name("m4-test-alias-1".into()), prop);
        ctx.set_fonts(defs);
        step_ppp(1.5);
        assert!(
            grid_render_cache::FontAtlasId::current(&ctx) != atlas_before,
            "set_fonts must allocate a new FontAtlasId"
        );
        let idle_atlas = layout_fx_idle_expanded_galley(&ctx, &text, color, wrap_w);
        assert!(
            !std::sync::Arc::ptr_eq(&idle_dpi, &idle_atlas),
            "CachedFxIdleGalley must invalidate when FontAtlasId changes"
        );

        // Stale fonts_gen invalidates CachedFxIdleGalley (replace cached galley with a sentinel
        // so epaint's internal LayoutJob cache cannot mask a cache hit).
        let sentinel_idle = ctx.fonts(|f| {
            f.layout_job(egui::text::LayoutJob::simple(
                "__sentinel_idle__".into(),
                FontId::proportional(FX_IDLE_FONT_SIZE),
                color,
                wrap_w,
            ))
        });
        ctx.data_mut(|d| {
            let id = egui::Id::new(FX_IDLE_GALLEY_CACHE_ID);
            if let Some(mut entry) = d.get_temp::<CachedFxIdleGalley>(id) {
                entry.fonts_gen = entry.fonts_gen.wrapping_sub(1);
                entry.galley = sentinel_idle.clone();
                d.insert_temp(id, entry);
            }
        });
        let idle_gen = layout_fx_idle_expanded_galley(&ctx, &text, color, wrap_w);
        assert!(
            !std::sync::Arc::ptr_eq(&sentinel_idle, &idle_gen)
                && idle_gen.text() == text.as_ref(),
            "CachedFxIdleGalley must invalidate when fonts_gen changes"
        );
        assert_eq!(
            ctx.data(|d| {
                d.get_temp::<CachedFxIdleGalley>(egui::Id::new(FX_IDLE_GALLEY_CACHE_ID))
                    .unwrap()
                    .fonts_gen
            }),
            crate::system_fonts::generation()
        );

        // Switching to empty cell clears CachedFxIdleGalley so large Arc<str> is not retained
        let empty: std::sync::Arc<str> = "".into();
        let _ = layout_fx_idle_expanded_galley(&ctx, &empty, color, wrap_w);
        assert!(
            ctx.data(|d| {
                d.get_temp::<CachedFxIdleGalley>(egui::Id::new(FX_IDLE_GALLEY_CACHE_ID))
                    .is_none()
            }),
            "empty cell must clear fx_idle_expanded_galley_cache"
        );

        // show_start clears CachedFxIdleGalley via Phase 4
        let _ = layout_fx_idle_expanded_galley(&ctx, &text, color, wrap_w);
        assert!(ctx.data(|d| {
            d.get_temp::<CachedFxIdleGalley>(egui::Id::new(FX_IDLE_GALLEY_CACHE_ID))
                .is_some()
        }));
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = true;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                update_phase4_status_bar_and_sidebars(&mut *app, ctx);
            },
        );
        assert!(
            ctx.data(|d| {
                d.get_temp::<CachedFxIdleGalley>(egui::Id::new(FX_IDLE_GALLEY_CACHE_ID))
                    .is_none()
            }),
            "show_start must clear fx_idle_expanded_galley_cache"
        );

        // --- B. EditState::cached_fx_preview_galley ---
        step_ppp(1.0);
        let ed = EditState::new("=SUM(A1:B2)".into());
        let prev_1 = layout_fx_grid_preview_galley(&ctx, &ed, color, font.clone(), wrap_w, true);
        let prev_hit = layout_fx_grid_preview_galley(&ctx, &ed, color, font.clone(), wrap_w, true);
        assert!(std::sync::Arc::ptr_eq(&prev_1, &prev_hit));

        step_ppp(2.0);
        let prev_dpi = layout_fx_grid_preview_galley(&ctx, &ed, color, font.clone(), wrap_w, true);
        assert!(!std::sync::Arc::ptr_eq(&prev_1, &prev_dpi));

        let mut defs2 = ctx.fonts(|fonts| fonts.lock().fonts.definitions().clone());
        let prop2 = defs2.families[&egui::FontFamily::Proportional].clone();
        defs2
            .families
            .insert(egui::FontFamily::Name("m4-test-alias-2".into()), prop2);
        ctx.set_fonts(defs2);
        step_ppp(2.0);
        let prev_atlas =
            layout_fx_grid_preview_galley(&ctx, &ed, color, font.clone(), wrap_w, true);
        assert!(!std::sync::Arc::ptr_eq(&prev_dpi, &prev_atlas));

        let sentinel_prev = ctx.fonts(|f| {
            f.layout_job(egui::text::LayoutJob::simple(
                "__sentinel_prev__".into(),
                font.clone(),
                color,
                wrap_w,
            ))
        });
        {
            let mut slot = ed.cached_fx_preview_galley.borrow_mut();
            let entry = slot.as_mut().unwrap();
            entry.fonts_gen = entry.fonts_gen.wrapping_sub(1);
            entry.galley = sentinel_prev.clone();
        }
        let prev_gen = layout_fx_grid_preview_galley(&ctx, &ed, color, font.clone(), wrap_w, true);
        assert!(
            !std::sync::Arc::ptr_eq(&sentinel_prev, &prev_gen)
                && prev_gen.text() == ed.buf.as_str(),
            "cached_fx_preview_galley must invalidate when fonts_gen changes"
        );
        assert_eq!(
            ed.cached_fx_preview_galley
                .borrow()
                .as_ref()
                .unwrap()
                .fonts_gen,
            crate::system_fonts::generation()
        );

        // --- C. EditState::cached_galley ---
        let run_layout_formula = |ppp: f32| -> std::sync::Arc<egui::Galley> {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            input
                .viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .native_pixels_per_point = Some(ppp);
            let mut out_galley = None;
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    out_galley = Some(ed.layout_formula_cached(ui, &ed.buf, font.clone(), wrap_w));
                });
            });
            out_galley.unwrap()
        };
        let cg_1 = run_layout_formula(1.0);
        let cg_hit = run_layout_formula(1.0);
        assert!(std::sync::Arc::ptr_eq(&cg_1, &cg_hit));

        let cg_dpi = run_layout_formula(1.5);
        assert!(!std::sync::Arc::ptr_eq(&cg_1, &cg_dpi));

        let mut defs3 = ctx.fonts(|fonts| fonts.lock().fonts.definitions().clone());
        let prop3 = defs3.families[&egui::FontFamily::Proportional].clone();
        defs3
            .families
            .insert(egui::FontFamily::Name("m4-test-alias-3".into()), prop3);
        ctx.set_fonts(defs3);
        let cg_atlas = run_layout_formula(1.5);
        assert!(!std::sync::Arc::ptr_eq(&cg_dpi, &cg_atlas));

        let sentinel_cg = ctx.fonts(|f| {
            f.layout_job(egui::text::LayoutJob::simple(
                "__sentinel_cg__".into(),
                font.clone(),
                color,
                wrap_w,
            ))
        });
        {
            let mut slot = ed.cached_galley.borrow_mut();
            let entry = slot.as_mut().unwrap();
            entry.fonts_gen = entry.fonts_gen.wrapping_sub(1);
            entry.galley = sentinel_cg.clone();
        }
        let cg_gen = run_layout_formula(1.5);
        assert!(
            !std::sync::Arc::ptr_eq(&sentinel_cg, &cg_gen)
                && cg_gen.text() == ed.buf.as_str(),
            "cached_galley must invalidate when fonts_gen changes"
        );
        assert_eq!(
            ed.cached_galley.borrow().as_ref().unwrap().fonts_gen,
            crate::system_fonts::generation()
        );
    }

    #[test]
    fn l1_sheet_comment_count_handles_notes_threads_and_overlaps() {
        let mk_note = |r: u32, c: u32| sheetcore::notes::Note {
            r,
            c,
            text: format!("note-{r}-{c}"),
            author: "tester".into(),
        };
        let mk_thread = |r: u32, c: u32| sheetcore::notes::ThreadedComment {
            r,
            c,
            resolved: false,
            entries: vec![sheetcore::notes::ThreadEntry {
                id: format!("t-{r}-{c}"),
                author: "tester".into(),
                timestamp: "2026-01-01T00:00:00Z".into(),
                text: "hello".into(),
            }],
        };

        let cell_ref = |r: u32, c: u32| sheetcore::CellRef { row: r, col: c };
        // Empty
        let mut sh = sheetcore::Sheet::new("L1");
        assert_eq!(sheet_comment_count(&sh), 0);

        // Notes only
        for r in 0..3 {
            sh.notes.insert(cell_ref(r, 0), mk_note(r, 0));
        }
        assert_eq!(sheet_comment_count(&sh), 3);

        // Threads only
        let mut sh_threads = sheetcore::Sheet::new("ThreadsOnly");
        for r in 0..4 {
            sh_threads.threads.insert(cell_ref(r, 0), mk_thread(r, 0));
        }
        assert_eq!(sheet_comment_count(&sh_threads), 4);

        // Both non-empty: threads.len() < notes.len() with overlap
        sh.notes.insert(cell_ref(3, 0), mk_note(3, 0));
        sh.notes.insert(cell_ref(4, 0), mk_note(4, 0)); // 5 notes: rows 0..5
        sh.threads.insert(cell_ref(1, 0), mk_thread(1, 0)); // overlaps note (1, 0)
        sh.threads.insert(cell_ref(9, 0), mk_thread(9, 0)); // disjoint
        assert_eq!(sheet_comment_count(&sh), 6);

        // Both non-empty: threads.len() > notes.len() with overlap
        let mut sh_more_threads = sheetcore::Sheet::new("MoreThreads");
        sh_more_threads.notes.insert(cell_ref(0, 0), mk_note(0, 0));
        sh_more_threads.notes.insert(cell_ref(1, 0), mk_note(1, 0));
        for r in 1..6 {
            sh_more_threads
                .threads
                .insert(cell_ref(r, 0), mk_thread(r, 0));
        }
        // notes={0,1}, threads={1,2,3,4,5} -> union={0,1,2,3,4,5} = 6
        assert_eq!(sheet_comment_count(&sh_more_threads), 6);

        // Full overlap
        let mut sh_full = sheetcore::Sheet::new("FullOverlap");
        for r in 0..2 {
            sh_full.notes.insert(cell_ref(r, 0), mk_note(r, 0));
            sh_full.threads.insert(cell_ref(r, 0), mk_thread(r, 0));
        }
        assert_eq!(sheet_comment_count(&sh_full), 2);
    }

    #[test]
    fn m5_phase4_show_start_clears_filter_popup_and_scroll_caches() {
        let _env = crate::test_env::TestEnv::new("m5-phase4-show-start");
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(900.0, 600.0));
        let mut app = crate::SheetApp::new_with_context(&ctx, None);

        let popup_id = egui::Id::new("status_filter_conditions");
        ctx.memory_mut(|m| m.open_popup(popup_id));
        let _ = fx_idle_scroll_should_reset(&ctx, (1, 0, 1, 0, 0));
        let _ = step_wheel_zoom(&ctx, 1, 1.0, 2.0);
        assert!(ctx.memory(|m| m.is_popup_open(popup_id)));
        assert!(ctx.data(|d| {
            d.get_temp::<(u64, usize, u64, u32, u32)>(egui::Id::new(FX_IDLE_SCROLL_KEY_ID))
                .is_some()
        }));
        assert!(ctx.data(|d| {
            d.get_temp::<(u64, f32, f32)>(egui::Id::new(WHEEL_ZOOM_REMAINDER_ID))
                .is_some()
        }));

        app.workspace.show_start = true;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                update_phase4_status_bar_and_sidebars(&mut *app, ctx);
            },
        );
        assert!(
            !ctx.memory(|m| m.is_popup_open(popup_id)),
            "Phase 4 show_start must close status_filter_conditions popup"
        );
        assert!(ctx.data(|d| {
            d.get_temp::<(u64, usize, u64, u32, u32)>(egui::Id::new(FX_IDLE_SCROLL_KEY_ID))
                .is_none()
        }));
        assert!(ctx.data(|d| {
            d.get_temp::<(u64, f32, f32)>(egui::Id::new(WHEEL_ZOOM_REMAINDER_ID))
                .is_none()
        }));
    }
}
