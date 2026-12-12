//! 就地便签式批注与线程会话编辑器弹窗（独立窄接口模块）。
//!
//! 拆分为两层：
//! 1. 纯 UI 渲染层 [`show_note_dialog`]：仅消费 [`NoteDialogUiCtx`]，返回 [`Vec<NoteDialogAction>`]，
//!    渲染期间零工作簿写操作、零应用外壳耦合；
//! 2. 窄宿主变更层 [`apply_note_dialog_actions`]：仅依赖 [`NoteDialogHost`] 与短生命周期
//!    [`NoteDialogMutationCtx`]（保留 `wb` 字段名以便 M1 棘轮透明追踪），在事务/广播前释放 `ctx`。

use std::collections::{HashMap, HashSet};

use eframe::egui::{self, Color32, Pos2, Rect, Stroke, Vec2};
use sheetcore::model::{CellRef, Workbook, cell_name};

use crate::{comments_panel, ui_kit};

// ============================================================================
// 1. Pure Layout & Timestamp Helpers
// ============================================================================

/// 便签式批注窗口自适应几何布局参数。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct NoteWindowLayout {
    pub(crate) line_count: usize,
    pub(crate) char_count: usize,
    pub(crate) is_long_note: bool,
    pub(crate) show_meta_bar: bool,
    pub(crate) max_w: f32,
    pub(crate) max_h: f32,
    pub(crate) init_w: f32,
    pub(crate) min_w: f32,
    pub(crate) editor_max_h: f32,
    pub(crate) editor_needs_scroll: bool,
    pub(crate) default_pos: Pos2,
}

/// 英文模式内置高频审阅常用语（与 `comments_panel::BUILTIN_COMMENT_PHRASES` 对应）
const BUILTIN_COMMENT_PHRASES_EN: &[&str] = &[
    "Verified",
    "Needs verification",
    "Needs details",
    "Discrepancy — please check",
    "Definition TBD",
    "Done",
];

/// 根据批注文本长度、展开/查找/常用语/线程状态与锚点计算不撑爆视口的初始窗口布局（单遍扫描）。
pub(crate) fn compute_note_window_layout(
    screen: Rect,
    text: &str,
    expanded: bool,
    find_open: bool,
    phrases_manage_open: bool,
    has_thread: bool,
    anchor: Option<Pos2>,
) -> NoteWindowLayout {
    let en = crate::i18n::is_en();
    let max_w = (screen.width() - 24.0).max(320.0);
    let max_h = (screen.height() - 48.0).max(260.0);
    let (base_exp, base_long, base_short, base_min) = if en {
        (540.0_f32, 470.0_f32, 420.0_f32, 400.0_f32)
    } else {
        (520.0_f32, 440.0_f32, 380.0_f32, 360.0_f32)
    };
    let floor_w = base_min.min(max_w);
    let w_exp = base_exp.min(max_w - 28.0).max(floor_w);
    let w_long = base_long.min(max_w - 28.0).max(floor_w);
    let w_short = base_short.min(max_w - 28.0).max(floor_w);
    let cpl_a = if expanded {
        ((w_exp - 36.0) / 11.5).max(18.0)
    } else {
        ((w_short - 36.0) / 11.5).max(18.0)
    };
    let cpl_b = ((w_long - 36.0) / 11.5).max(18.0);

    let (line_count, char_count, est_vis_a, est_vis_b) = if text.is_empty() {
        (0usize, 0usize, 5.0f32, 5.0f32)
    } else {
        let mut lines = 1usize;
        let mut chars = 0usize;
        let mut cur_line_chars = 0usize;
        let mut vis_a = 0.0f32;
        let mut vis_b = 0.0f32;
        for ch in text.chars() {
            chars += 1;
            if ch == '\n' {
                let lc = cur_line_chars as f32;
                vis_a += (lc / cpl_a).ceil().max(1.0);
                if !expanded {
                    vis_b += (lc / cpl_b).ceil().max(1.0);
                }
                cur_line_chars = 0;
                lines += 1;
            } else {
                cur_line_chars += 1;
            }
        }
        let lc = cur_line_chars as f32;
        vis_a += (lc / cpl_a).ceil().max(1.0);
        if !expanded {
            vis_b += (lc / cpl_b).ceil().max(1.0);
        }
        (lines, chars, vis_a.max(5.0), vis_b.max(5.0))
    };

    let is_long_note = line_count > 8 || char_count > 260;
    let init_w = if expanded {
        w_exp
    } else if is_long_note {
        w_long
    } else {
        w_short
    };
    let show_meta_bar = line_count > 1 || find_open || is_long_note;
    let chrome_overhead = 64.0
        + 26.0
        + if show_meta_bar { 24.0 } else { 0.0 }
        + if find_open { 34.0 } else { 0.0 }
        + 78.0
        + if phrases_manage_open { 68.0 } else { 0.0 }
        + if has_thread { 184.0 } else { 0.0 }
        + 138.0;
    let hard_editor_cap = (max_h - chrome_overhead).max(96.0);
    let editor_max_h = if expanded {
        hard_editor_cap
    } else {
        hard_editor_cap.min(320.0)
    };
    let est_vis_lines = if expanded || !is_long_note {
        est_vis_a
    } else {
        est_vis_b
    };
    let est_text_h = est_vis_lines * 16.5 + 14.0;
    let editor_needs_scroll = est_text_h > editor_max_h - 4.0;
    let editor_box_h = if is_long_note || expanded {
        editor_max_h
    } else {
        editor_max_h.min(136.0)
    };
    let est_h = (editor_box_h + chrome_overhead).min(max_h);
    let est_outer_w = (init_w + 28.0).min(max_w);

    // 优先紧贴目标单元格右上角外侧弹出便签式编辑框（屏幕放不下自动左翻/上提）
    let default_pos = if let Some(anchor) = anchor {
        let mut x = anchor.x + 14.0;
        if x + est_outer_w > screen.right() - 12.0 {
            x = (anchor.x - est_outer_w - 80.0).max(screen.left() + 12.0);
        }
        let x = x.clamp(
            screen.left() + 12.0,
            (screen.right() - est_outer_w - 12.0).max(screen.left() + 12.0),
        );
        let y = (anchor.y - 6.0).clamp(
            screen.top() + 16.0,
            (screen.bottom() - est_h - 12.0).max(screen.top() + 16.0),
        );
        egui::pos2(x, y)
    } else {
        egui::pos2(
            (screen.center().x - est_outer_w * 0.5).clamp(
                screen.left() + 12.0,
                (screen.right() - est_outer_w - 12.0).max(screen.left() + 12.0),
            ),
            (screen.center().y - est_h * 0.5).clamp(
                screen.top() + 16.0,
                (screen.bottom() - est_h - 12.0).max(screen.top() + 16.0),
            ),
        )
    };
    let min_w = if expanded {
        init_w
            .min(if en { 520.0_f32 } else { 500.0_f32 })
            .max(base_min.min(max_w))
    } else {
        base_min.min(max_w)
    };
    NoteWindowLayout {
        line_count,
        char_count,
        is_long_note,
        show_meta_bar,
        max_w,
        max_h,
        init_w,
        min_w,
        editor_max_h,
        editor_needs_scroll,
        default_pos,
    }
}

/// 将 Unix 秒时间戳格式化为 OOXML 线程批注使用的 UTC ISO-8601 字符串。
pub(crate) fn format_utc_iso_timestamp(ts_secs: u64) -> String {
    let days = (ts_secs / 86_400) as i64;
    let rem = ts_secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

// ============================================================================
// 2. Pure UI Context & Actions (`Ctx -> Vec<NoteDialogAction>`)
// ============================================================================

/// 便签式批注弹窗定位目标。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NoteDialogTarget {
    pub(crate) sheet_idx: usize,
    pub(crate) row: u32,
    pub(crate) col: u32,
}

/// 便签式批注弹窗的纯 UI 渲染上下文（不含工作簿可变引用）。
pub(crate) struct NoteDialogUiCtx<'a> {
    pub(crate) target: NoteDialogTarget,
    pub(crate) text: &'a mut String,
    pub(crate) thread_snap: Option<&'a sheetcore::notes::ThreadedComment>,
    pub(crate) existing_author: &'a str,
    pub(crate) has_existing: bool,
    pub(crate) has_nav: bool,
    pub(crate) default_author_for_stamp: &'a str,
    pub(crate) note_focus_requested: &'a mut bool,
    pub(crate) note_edit_anchor: Option<Pos2>,
    pub(crate) note_editor_ui: &'a mut comments_panel::NoteEditorUiState,
    pub(crate) note_reply_buf: &'a mut String,
    pub(crate) comments_panel: &'a mut comments_panel::CommentsPanelState,
    pub(crate) show_all_comments: &'a mut bool,
    pub(crate) auto_show_selected_comment: &'a mut bool,
}

/// 便签式批注弹窗向宿主/变更层返回的动作列表。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NoteDialogAction {
    CopyToClipboard {
        text: String,
        status: String,
    },
    OpenSidebar,
    ToggleResolved {
        text: String,
    },
    SendReply {
        text: String,
        reply_text: String,
    },
    DeleteNote,
    CommitNote {
        text: String,
        apply: bool,
        step_dir: Option<bool>,
    },
    KeepOpen,
    Cancel,
}

/// 便签式批注编辑器窗口的持久化 ID（按工作表与锚点单元格作用域隔离）。
pub(crate) fn note_editor_window_id(sheet_idx: usize, row: u32, col: u32) -> egui::Id {
    egui::Id::new(("note_sticky_editor", sheet_idx, row, col))
}

/// 便签式批注正文多行输入框 ID（派生自 `win_id`，杜绝跨窗 AccessKit 重挂与跨格撤销泄漏）。
pub(crate) fn note_editor_text_id(sheet_idx: usize, row: u32, col: u32) -> egui::Id {
    note_editor_window_id(sheet_idx, row, col).with("note_dialog_text")
}

/// 便签式批注线程回复输入框 ID（派生自 `win_id`）。
pub(crate) fn note_editor_reply_id(sheet_idx: usize, row: u32, col: u32) -> egui::Id {
    note_editor_window_id(sheet_idx, row, col).with("note_dialog_reply")
}

/// 便签式批注内查找输入框 ID（派生自 `win_id`）。
pub(crate) fn note_editor_find_id(sheet_idx: usize, row: u32, col: u32) -> egui::Id {
    note_editor_window_id(sheet_idx, row, col).with("note_dialog_find")
}

/// 清理指定单元格批注弹窗内所有 `TextEdit` 的持久化/临时状态，避免翻页堆叠内存或跨格残留撤销/IME/右键菜单。
pub(crate) fn clear_note_editor_widget_state(
    ctx: &egui::Context,
    sheet_idx: usize,
    row: u32,
    col: u32,
) {
    for id in [
        note_editor_text_id(sheet_idx, row, col),
        note_editor_reply_id(sheet_idx, row, col),
        note_editor_find_id(sheet_idx, row, col),
    ] {
        ui_kit::clear_text_edit_widget_state(ctx, id);
    }
    ui_kit::close_text_edit_context_menu(ctx);
}

/// 渲染就地便签式批注与线程编辑器窗口，返回待执行动作（渲染期零工作簿写入）。
pub(crate) fn show_note_dialog(
    ctx: &egui::Context,
    ui_ctx: &mut NoteDialogUiCtx<'_>,
) -> Vec<NoteDialogAction> {
    let target_sheet = ui_ctx.target.sheet_idx;
    let r = ui_ctx.target.row;
    let c = ui_ctx.target.col;
    let is_resolved = ui_ctx.thread_snap.is_some_and(|tc| tc.resolved);

    let mut open = true;
    let mut apply = false;
    let mut cancel = false;
    let mut delete_now = false;
    let mut copy_now = false;
    let mut step_dir: Option<bool> = None; // Some(false)=prev, Some(true)=next
    let mut send_reply = false;
    let mut toggle_resolved = false;
    let mut open_sidebar = false;
    let mut inserted_snippet = false;
    let want_focus = *ui_ctx.note_focus_requested;

    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let title = if en {
        format!("Comment {}  ·  {}", cell_name(r, c), ui_ctx.existing_author)
    } else {
        format!("批注 {}  ·  {}", cell_name(r, c), ui_ctx.existing_author)
    };
    let win_id = note_editor_window_id(target_sheet, r, c);
    let te_id = note_editor_text_id(target_sheet, r, c);
    let reply_id = note_editor_reply_id(target_sheet, r, c);
    let find_id = note_editor_find_id(target_sheet, r, c);

    let screen = ctx.screen_rect();
    let layout = ui_ctx.note_editor_ui.cached_window_layout(
        screen,
        ui_ctx.text,
        ui_ctx.note_editor_ui.expanded,
        ui_ctx.note_editor_ui.find_open,
        ui_ctx.comments_panel.phrases_manage_open,
        ui_ctx.thread_snap.is_some(),
        ui_ctx.note_edit_anchor,
    );

    let pal = crate::theme::palette();
    let card_kind = if is_resolved {
        comments_panel::CommentCardKind::ThreadedResolved
    } else if ui_ctx.thread_snap.is_some() {
        comments_panel::CommentCardKind::ThreadedOpen
    } else {
        comments_panel::CommentCardKind::LegacyNote
    };
    let surf = comments_panel::comment_surface_palette(pal, card_kind);
    let (bg_col, border_col) = (
        if matches!(pal.theme.resolve(), crate::theme::AppTheme::HighContrast) {
            pal.dialog_bg
        } else {
            surf.body_bg
        },
        surf.border,
    );
    let win_resp = egui::Window::new(&title)
        .id(win_id)
        .fade_in(false)
        .collapsible(false)
        .resizable(true)
        .default_pos(layout.default_pos)
        .default_width(layout.init_w)
        .min_width(layout.min_w)
        .max_width(layout.max_w)
        .max_height(layout.max_h)
        .open(&mut open)
        .frame(
            egui::Frame::window(&ctx.style())
                .fill(bg_col)
                .stroke(Stroke::new(
                    if matches!(pal.theme.resolve(), crate::theme::AppTheme::HighContrast) {
                        2.0_f32
                    } else {
                        1.0_f32
                    },
                    border_col,
                ))
                .corner_radius(crate::tokens::surface::DIALOG_R)
                .shadow(ui_kit::dialog_shadow(pal))
                .inner_margin(egui::Margin::symmetric(12, 10)),
        )
        .show(ctx, |ui| {
            if ui.input_mut(|i| {
                i.consume_key(egui::Modifiers::COMMAND, egui::Key::F)
                    || i.consume_key(egui::Modifiers::CTRL, egui::Key::F)
            }) {
                ui_ctx.note_editor_ui.find_open = true;
                ui_ctx.note_editor_ui.find_focus_requested = true;
            }
            if !ui_kit::any_text_edit_context_menu_open(ui.ctx())
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                if ui_ctx.note_editor_ui.find_open {
                    ui_ctx.note_editor_ui.find_open = false;
                    ui_ctx.note_editor_ui.find_query.clear();
                    ui_ctx.note_editor_ui.find_idx = 0;
                    ui_ctx.note_editor_ui.clear_find_cache();
                    ui.ctx().memory_mut(|m| m.request_focus(te_id));
                } else {
                    cancel = true;
                }
            }
            if ui.input_mut(|i| {
                i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter)
                    || i.consume_key(egui::Modifiers::CTRL, egui::Key::Enter)
            }) {
                apply = true;
            }
            if ui.input_mut(|i| {
                i.consume_key(egui::Modifiers::COMMAND, egui::Key::Semicolon)
                    || i.consume_key(egui::Modifiers::CTRL, egui::Key::Semicolon)
            }) {
                let stamp =
                    comments_panel::format_comment_timestamp(ui_ctx.default_author_for_stamp);
                comments_panel::append_comment_snippet(ui_ctx.text, &stamp);
                inserted_snippet = true;
            }
            if ui_ctx.has_nav {
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowUp)) {
                    step_dir = Some(false);
                } else if ui
                    .input_mut(|i| i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowDown))
                {
                    step_dir = Some(true);
                }
            }
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui_kit::pill(
                        ui,
                        tr("面板", "Panel"),
                        tr("打开右侧批注管理面板", "Open Comments sidebar"),
                    )
                    .clicked()
                    {
                        open_sidebar = true;
                    }
                    if ui_ctx.has_nav {
                        if note_nav_btn(
                            ui,
                            tr("下一条", "Next"),
                            false,
                            tr("保存并跳到下一条批注 (Alt+↓)", "Save and go to next comment (Alt+↓)"),
                        )
                        .clicked()
                        {
                            step_dir = Some(true);
                        }
                        if note_nav_btn(
                            ui,
                            tr("上一条", "Prev"),
                            true,
                            tr("保存并跳到上一条批注 (Alt+↑)", "Save and go to previous comment (Alt+↑)"),
                        )
                        .clicked()
                        {
                            step_dir = Some(false);
                        }
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let avatar_name = if ui_ctx.existing_author.trim().is_empty() {
                            ui_ctx.default_author_for_stamp
                        } else {
                            ui_ctx.existing_author
                        };
                        comments_panel::author_avatar_widget(ui, avatar_name, 18.0, pal);
                        let kind_lbl = match card_kind {
                            comments_panel::CommentCardKind::ThreadedResolved => {
                                tr("已解决", "Resolved")
                            }
                            comments_panel::CommentCardKind::ThreadedOpen => tr("讨论", "Thread"),
                            comments_panel::CommentCardKind::LegacyNote => tr("便签", "Note"),
                        };
                        let bgal = ui.painter().layout_no_wrap(
                            kind_lbl.to_owned(),
                            egui::FontId::proportional(10.0),
                            surf.badge_fg,
                        );
                        let (brect, _) = ui.allocate_exact_size(
                            Vec2::new(bgal.size().x + 10.0, 17.0),
                            egui::Sense::hover(),
                        );
                        ui.painter().rect(
                            brect,
                            8.5,
                            surf.badge_bg,
                            Stroke::new(1.0_f32, surf.border),
                            egui::StrokeKind::Inside,
                        );
                        let bpos = egui::Align2::CENTER_CENTER
                            .anchor_size(brect.center(), bgal.size())
                            .min;
                        ui.painter().galley(bpos, bgal, surf.badge_fg);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(tr(
                                    "Ctrl+Enter 保存 · Ctrl+; 时间戳 · Ctrl+F 查找",
                                    "Ctrl+Enter Save · Ctrl+; Timestamp · Ctrl+F Find",
                                ))
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                            )
                            .truncate(),
                        )
                        .on_hover_text(tr(
                            "Ctrl+Enter 保存 · Ctrl+; 插入时间戳 · Ctrl+F 批注内查找",
                            "Ctrl+Enter Save · Ctrl+; Insert timestamp · Ctrl+F Find in comment",
                        ));
                    });
                });
            });

            // 多行/超长批注阅读辅助条：行数统计 + 一键回顶/到底 + 批注内查找 + 大窗阅读切换
            let mut scroll_cmd = ui_ctx.note_editor_ui.scroll_cmd.take();
            let mut meta_slot: Option<(egui::layers::ShapeIdx, Rect, egui::Painter)> = None;
            if layout.show_meta_bar {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    // 固定最小宽度并预留 Shape::Noop 槽位，待正文 TextEdit 消费完本帧输入后同帧回填最新行/字数，
                    // 既消除 `repaint_on_widget_change` 0ms 重绘，也避免 IME/连打导致计数滞后 1 帧。
                    let base_meta_w = if en { 152.0_f32 } else { 136.0_f32 };
                    let meta_w = if layout.line_count < 100_000 && layout.char_count < 1_000_000 {
                        base_meta_w
                    } else {
                        base_meta_w + 48.0
                    };
                    let (meta_rect, _) =
                        ui.allocate_exact_size(Vec2::new(meta_w, 18.0), egui::Sense::hover());
                    meta_slot = Some((
                        ui.painter().add(egui::Shape::Noop),
                        meta_rect,
                        ui.painter().clone(),
                    ));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let exp_lbl = if ui_ctx.note_editor_ui.expanded {
                            tr("还原", "Restore")
                        } else {
                            tr("大窗", "Expand")
                        };
                        if (layout.editor_needs_scroll
                            || layout.is_long_note
                            || ui_ctx.note_editor_ui.expanded)
                            && ui_kit::pill(
                                ui,
                                exp_lbl,
                                tr(
                                    "切换大窗口查看更多批注行",
                                    "Toggle larger window to view more lines",
                                ),
                            )
                            .clicked()
                        {
                            ui_ctx.note_editor_ui.expanded = !ui_ctx.note_editor_ui.expanded;
                        }
                        if ui_kit::pill(
                            ui,
                            if ui_ctx.note_editor_ui.find_open {
                                tr("收起查找", "Hide Find")
                            } else {
                                tr("查找", "Find")
                            },
                            tr(
                                "在当前批注内快速查找定位 (Ctrl+F)",
                                "Find text in this comment (Ctrl+F)",
                            ),
                        )
                        .clicked()
                        {
                            ui_ctx.note_editor_ui.find_open = !ui_ctx.note_editor_ui.find_open;
                            if ui_ctx.note_editor_ui.find_open {
                                ui_ctx.note_editor_ui.find_focus_requested = true;
                            } else {
                                ui_ctx.note_editor_ui.find_query.clear();
                                ui_ctx.note_editor_ui.find_idx = 0;
                                ui_ctx.note_editor_ui.clear_find_cache();
                            }
                        }
                        if layout.editor_needs_scroll || layout.line_count > 10 {
                            if ui_kit::pill(
                                ui,
                                tr("底部", "Bottom"),
                                tr(
                                    "滚动到批注末尾查看最新记录",
                                    "Scroll to bottom of comment",
                                ),
                            )
                            .clicked()
                            {
                                scroll_cmd = Some(comments_panel::NoteScrollCmd::Bottom);
                            }
                            if ui_kit::pill(
                                ui,
                                tr("顶部", "Top"),
                                tr("滚动回批注开头", "Scroll to top of comment"),
                            )
                            .clicked()
                            {
                                scroll_cmd = Some(comments_panel::NoteScrollCmd::Top);
                            }
                        }
                    });
                });
            }

            // 批注内快速查找条（按需展开，不占默认空间；文本/关键词未变化时复用缓存结果）
            let mut pre_find_match_count = 0usize;
            if ui_ctx.note_editor_ui.find_open {
                let mut match_count = ui_ctx.note_editor_ui.cached_find_matches(ui_ctx.text).len();
                pre_find_match_count = match_count;
                if match_count > 0 {
                    ui_ctx.note_editor_ui.find_idx %= match_count;
                } else {
                    ui_ctx.note_editor_ui.find_idx = 0;
                }
                let mut close_find = false;
                let mut step_find: Option<isize> = None;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui_kit::close_icon_button(ui, tr("关闭查找 (Esc)", "Close Find (Esc)"))
                            .clicked()
                        {
                            close_find = true;
                        }
                        ui.add_enabled_ui(match_count > 0, |ui| {
                            if ui_kit::compact_button(ui, tr("下一处", "Next"))
                                .on_hover_text(tr(
                                    "跳转到下一处匹配 (Enter)",
                                    "Go to next match (Enter)",
                                ))
                                .clicked()
                            {
                                step_find = Some(1);
                            }
                            if ui_kit::compact_button(ui, tr("上一处", "Prev"))
                                .on_hover_text(tr(
                                    "跳转到上一处匹配 (Shift+Enter)",
                                    "Go to previous match (Shift+Enter)",
                                ))
                                .clicked()
                            {
                                step_find = Some(-1);
                            }
                        });
                        if !ui_ctx.note_editor_ui.find_query.trim().is_empty() {
                            let badge = if match_count == 0 {
                                "0/0".to_string()
                            } else {
                                format!("{}/{}", ui_ctx.note_editor_ui.find_idx + 1, match_count)
                            };
                            let bgal = ui.painter().layout_no_wrap(
                                badge,
                                egui::FontId::proportional(11.0),
                                pal.text_weak,
                            );
                            let bw = if bgal.size().x <= 36.0 {
                                36.0
                            } else {
                                (bgal.size().x / 16.0).ceil() * 16.0
                            };
                            let (brect, _) =
                                ui.allocate_exact_size(Vec2::new(bw, 18.0), egui::Sense::hover());
                            let bpos = egui::pos2(
                                brect.right() - bgal.size().x,
                                brect.center().y - bgal.size().y * 0.5,
                            );
                            ui.painter().galley(bpos, bgal, pal.text_weak);
                        }
                        let f_resp = note_singleline_box(
                            ui,
                            Some(find_id),
                            &mut ui_ctx.note_editor_ui.find_query,
                            tr(
                                "在当前批注内查找关键词（如单号、日期）…",
                                "Find in this comment (e.g., ID, date)…",
                            ),
                            pal,
                        );
                        if ui_ctx.note_editor_ui.find_focus_requested {
                            f_resp.request_focus();
                            ui_ctx.note_editor_ui.find_focus_requested = false;
                        }
                        if f_resp.changed() {
                            match_count =
                                ui_ctx.note_editor_ui.cached_find_matches(ui_ctx.text).len();
                            pre_find_match_count = match_count;
                            ui_ctx.note_editor_ui.find_idx = 0;
                            if match_count > 0 {
                                scroll_cmd = Some(comments_panel::NoteScrollCmd::Match(0));
                            }
                            ui.ctx().request_repaint();
                        }
                        let ime_busy = ui_kit::text_edit_ime_busy(ui.ctx(), f_resp.id);
                        let enter_in_find = !ime_busy
                            && !ui_kit::text_edit_context_menu_open(ui.ctx(), f_resp.id)
                            && (f_resp.lost_focus() || f_resp.has_focus())
                            && ui.input(|i| {
                                i.key_pressed(egui::Key::Enter)
                                    && !i.modifiers.ctrl
                                    && !i.modifiers.command
                            });
                        if enter_in_find {
                            let rev = ui.input(|i| i.modifiers.shift);
                            step_find = Some(if rev { -1 } else { 1 });
                            f_resp.request_focus();
                        }
                    });
                });
                if close_find {
                    ui_ctx.note_editor_ui.find_open = false;
                    ui_ctx.note_editor_ui.find_query.clear();
                    ui_ctx.note_editor_ui.find_idx = 0;
                    ui_ctx.note_editor_ui.clear_find_cache();
                    ui.ctx().request_repaint();
                } else if let Some(dir) = step_find
                    && match_count > 0
                {
                    ui_ctx.note_editor_ui.find_idx = if dir < 0 {
                        (ui_ctx.note_editor_ui.find_idx + match_count - 1) % match_count
                    } else {
                        (ui_ctx.note_editor_ui.find_idx + 1) % match_count
                    };
                    scroll_cmd = Some(comments_panel::NoteScrollCmd::Match(
                        ui_ctx.note_editor_ui.find_idx,
                    ));
                    ui.ctx().request_repaint();
                }
            }

            // 带独立纵向滚动条与清晰边框的多行批注编辑区：内容再长也不会撑破窗口
            let te_focused = ui.ctx().memory(|m| m.has_focus(te_id));
            let box_fill = if te_focused { pal.grid_bg } else { bg_col };
            let box_stroke = if te_focused {
                Stroke::new(crate::tokens::stroke::FOCUS, pal.accent)
            } else {
                Stroke::new(1.0_f32, border_col)
            };
            let mut post_find_match_count = pre_find_match_count;
            let out_resp = egui::Frame::NONE
                .fill(box_fill)
                .stroke(box_stroke)
                .corner_radius(egui::CornerRadius::same(crate::tokens::surface::CONTROL_R))
                .inner_margin(egui::Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.scope(|ui| {
                        let orig_widgets = ui.visuals().widgets.clone();
                        ui_kit::style_list_scrollbar(ui);
                        let scroll_id =
                            egui::Id::new(("note_dialog_text_scroll", target_sheet, r, c));
                        let editor_h = if layout.is_long_note || ui_ctx.note_editor_ui.expanded {
                            layout.editor_max_h
                        } else {
                            layout.editor_max_h.min(136.0)
                        };
                        let mut sa = egui::ScrollArea::vertical()
                            .id_salt(scroll_id)
                            .animated(false)
                            .min_scrolled_height(editor_h)
                            .max_height(editor_h)
                            .auto_shrink([false, false])
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                            );
                        if matches!(scroll_cmd, Some(comments_panel::NoteScrollCmd::Top)) {
                            sa = sa.vertical_scroll_offset(0.0);
                        }
                        sa.show(ui, |ui| {
                            ui.visuals_mut().widgets = orig_widgets;
                            let te_out = {
                                let text_color = pal.text;
                                let color_key = text_color.to_array();
                                let font_size_bits = ui_kit::T_BODY.to_bits();
                                let font_atlas_now =
                                    crate::grid_render_cache::FontAtlasId::current(ui.ctx());
                                let sys_fonts_gen_now = crate::system_fonts::generation();
                                let cached_galley = &mut ui_ctx.note_editor_ui.cached_galley;
                                #[cfg(test)]
                                let galley_hits = &mut ui_ctx.note_editor_ui.galley_cache_hits;
                                let mut layouter = |ui: &egui::Ui, text: &str, wrap_width: f32| {
                                    let text_sig = comments_panel::text_fingerprint_128(text);
                                    let w_bits = wrap_width.to_bits();
                                    let ppp_bits = ui.ctx().pixels_per_point().to_bits();
                                    if let Some(entry) = cached_galley.as_ref()
                                        && entry.text_sig == text_sig
                                        && entry.wrap_width_bits == w_bits
                                        && entry.font_size_bits == font_size_bits
                                        && entry.color == color_key
                                        && entry.pixels_per_point_bits == ppp_bits
                                        && entry.font_atlas == font_atlas_now
                                        && entry.sys_fonts_gen == sys_fonts_gen_now
                                    {
                                        #[cfg(test)]
                                        {
                                            *galley_hits = galley_hits.saturating_add(1);
                                        }
                                        return std::sync::Arc::clone(&entry.galley);
                                    }
                                    let job = egui::text::LayoutJob::simple(
                                        text.to_owned(),
                                        egui::FontId::proportional(ui_kit::T_BODY),
                                        text_color,
                                        wrap_width,
                                    );
                                    let g = ui.fonts(|f| f.layout_job(job));
                                    *cached_galley = Some(comments_panel::CachedNoteGalley {
                                        text_sig,
                                        wrap_width_bits: w_bits,
                                        font_size_bits,
                                        color: color_key,
                                        pixels_per_point_bits: ppp_bits,
                                        font_atlas: font_atlas_now.clone(),
                                        sys_fonts_gen: sys_fonts_gen_now,
                                        galley: std::sync::Arc::clone(&g),
                                    });
                                    g
                                };
                                ui_kit::multiline_edit_with_id_layouter_output(
                                    ui,
                                    te_id,
                                    ui_ctx.text,
                                    &mut layouter,
                                    |te| {
                                        te.frame(false)
                                            .margin(egui::Margin::ZERO)
                                            .font(egui::FontId::proportional(ui_kit::T_BODY))
                                            .desired_rows(5)
                                            .desired_width(f32::INFINITY)
                                            .text_color(pal.text)
                                            .hint_text(
                                                egui::RichText::new(tr(
                                                    "输入批注内容…",
                                                    "Enter comment…",
                                                ))
                                                .color(pal.text_weak),
                                            )
                                    },
                                )
                            };
                            let resp = te_out.response;
                            let galley_pos = te_out.galley_pos;
                            let galley = &te_out.galley;

                            let find_idx = ui_ctx.note_editor_ui.find_idx;
                            let find_matches: &[(usize, usize)] =
                                if ui_ctx.note_editor_ui.find_open {
                                    ui_ctx.note_editor_ui.cached_find_matches(ui_ctx.text)
                                } else {
                                    &[]
                                };
                            post_find_match_count = find_matches.len();

                            // 批注内查找高亮叠加绘制：按 `ui.clip_rect()` 裁剪并以 O(rows + M) 单遍前向扫描替代逐项 `pos_from_ccursor`
                            if !find_matches.is_empty() {
                                let active_idx = find_idx.min(find_matches.len() - 1);
                                paint_visible_find_highlights(
                                    ui.painter(),
                                    galley,
                                    galley_pos,
                                    ui.clip_rect(),
                                    find_matches,
                                    active_idx,
                                    pal,
                                );
                            }

                            // 响应回底或查找定位滚动指令
                            match scroll_cmd {
                                Some(comments_panel::NoteScrollCmd::Bottom) => {
                                    let rr = resp.rect;
                                    let bottom_sliver = Rect::from_min_size(
                                        egui::pos2(rr.left(), (rr.bottom() - 2.0).max(rr.top())),
                                        Vec2::new(2.0, 2.0),
                                    );
                                    ui.scroll_to_rect(bottom_sliver, Some(egui::Align::BOTTOM));
                                }
                                Some(comments_panel::NoteScrollCmd::Match(mi)) => {
                                    if let Some(&(cs, _)) = find_matches.get(mi) {
                                        let p =
                                            galley.pos_from_ccursor(egui::text::CCursor::new(cs));
                                        let target_rect = Rect::from_min_max(
                                            galley_pos + p.min.to_vec2(),
                                            galley_pos + p.max.to_vec2(),
                                        )
                                        .expand(24.0);
                                        ui.scroll_to_rect(target_rect, Some(egui::Align::Center));
                                    }
                                }
                                _ => {}
                            }
                            resp
                        })
                        .inner
                    })
                    .inner
                })
                .inner;

            // 同帧刷新阅读辅助条的行/字数统计（零额外重绘），并在结构性阈值或查找匹配数翻转时补发 1 帧重绘
            let post_layout = if out_resp.changed() {
                ui_ctx.note_editor_ui.cached_window_layout(
                    screen,
                    ui_ctx.text,
                    ui_ctx.note_editor_ui.expanded,
                    ui_ctx.note_editor_ui.find_open,
                    ui_ctx.comments_panel.phrases_manage_open,
                    ui_ctx.thread_snap.is_some(),
                    ui_ctx.note_edit_anchor,
                )
            } else {
                layout
            };
            if let Some((slot_idx, meta_rect, meta_painter)) = meta_slot {
                let meta_txt = if en {
                    let l_unit = if post_layout.line_count == 1 {
                        "line"
                    } else {
                        "lines"
                    };
                    let c_unit = if post_layout.char_count == 1 {
                        "char"
                    } else {
                        "chars"
                    };
                    format!(
                        "{} {l_unit} · {} {c_unit}",
                        post_layout.line_count, post_layout.char_count
                    )
                } else {
                    format!(
                        "共 {} 行 · {} 字",
                        post_layout.line_count, post_layout.char_count
                    )
                };
                let meta_gal = meta_painter.layout_no_wrap(
                    meta_txt,
                    egui::FontId::proportional(ui_kit::T_SMALL),
                    surf.header_fg,
                );
                let meta_pos = egui::pos2(
                    meta_rect.left(),
                    meta_rect.center().y - meta_gal.size().y * 0.5,
                );
                meta_painter.set(
                    slot_idx,
                    egui::Shape::galley(meta_pos, meta_gal, surf.header_fg),
                );
            }
            if out_resp.changed() {
                let layout_struct_changed = post_layout.show_meta_bar != layout.show_meta_bar
                    || post_layout.is_long_note != layout.is_long_note
                    || post_layout.editor_needs_scroll != layout.editor_needs_scroll
                    || (post_layout.line_count > 10) != (layout.line_count > 10);
                let find_badge_changed = ui_ctx.note_editor_ui.find_open
                    && post_find_match_count != pre_find_match_count;
                if layout_struct_changed || find_badge_changed {
                    ui.ctx().request_repaint();
                }
            }

            // 快捷时间戳与高频审阅常用语芯片条
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                if note_phrase_chip(
                    ui,
                    tr("时间戳", "Timestamp"),
                    true,
                    tr(
                        "插入当前日期时间与用户名 (Ctrl+;)",
                        "Insert current date, time, and author (Ctrl+;)",
                    ),
                    pal,
                )
                .clicked()
                {
                    let stamp =
                        comments_panel::format_comment_timestamp(ui_ctx.default_author_for_stamp);
                    comments_panel::append_comment_snippet(ui_ctx.text, &stamp);
                    inserted_snippet = true;
                }
                let builtin_phrases = if en {
                    BUILTIN_COMMENT_PHRASES_EN
                } else {
                    comments_panel::BUILTIN_COMMENT_PHRASES
                };
                for &phrase in builtin_phrases {
                    if note_phrase_chip(ui, phrase, false, "", pal).clicked() {
                        comments_panel::append_comment_snippet(ui_ctx.text, phrase);
                        inserted_snippet = true;
                    }
                }
                for phrase in &ui_ctx.comments_panel.custom_phrases {
                    if note_phrase_chip(ui, phrase.as_str(), false, "", pal).clicked() {
                        comments_panel::append_comment_snippet(ui_ctx.text, phrase);
                        inserted_snippet = true;
                    }
                }
                let mgr_lbl = if ui_ctx.comments_panel.phrases_manage_open {
                    tr("收起常用语", "Hide Quick Phrases")
                } else {
                    tr("自定义…", "Quick Phrases…")
                };
                if ui_kit::pill(ui, mgr_lbl, "").clicked() {
                    ui_ctx.comments_panel.phrases_manage_open =
                        !ui_ctx.comments_panel.phrases_manage_open;
                }
            });
            if ui_ctx.comments_panel.phrases_manage_open {
                ui.add_space(3.0);
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 5.0;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if !ui_ctx.text.trim().is_empty()
                                && ui_kit::compact_button(ui, tr("存当前", "Save Current"))
                                    .on_hover_text(tr(
                                        "把当前批注正文存为自定义常用语",
                                        "Save current comment text as a quick phrase",
                                    ))
                                    .clicked()
                            {
                                let _ = ui_ctx.comments_panel.add_custom_phrase(ui_ctx.text.trim());
                            }
                            if ui_kit::compact_button(ui, tr("添加", "Add")).clicked() {
                                let val =
                                    std::mem::take(&mut ui_ctx.comments_panel.new_phrase_buf);
                                let _ = ui_ctx.comments_panel.add_custom_phrase(&val);
                            }
                            let _ = note_singleline_box(
                                ui,
                                None,
                                &mut ui_ctx.comments_panel.new_phrase_buf,
                                tr("添加自定义常用语…", "Add custom quick phrase…"),
                                pal,
                            );
                        });
                    });
                    if !ui_ctx.comments_panel.custom_phrases.is_empty() {
                        let mut del_idx = None;
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(4.0, 3.0);
                            for (pi, p) in ui_ctx.comments_panel.custom_phrases.iter().enumerate() {
                                if note_phrase_chip(
                                    ui,
                                    &format!("{p} ×"),
                                    false,
                                    tr(
                                        "点击移除此自定义常用语",
                                        "Click to remove this custom quick phrase",
                                    ),
                                    pal,
                                )
                                .clicked()
                                {
                                    del_idx = Some(pi);
                                }
                            }
                        });
                        if let Some(di) = del_idx {
                            ui_ctx.comments_panel.remove_custom_phrase(di);
                        }
                    }
                });
            }
            if want_focus || inserted_snippet {
                out_resp.request_focus();
                let end = egui::text::CCursor::new(ui_ctx.text.chars().count());
                let mut state =
                    egui::TextEdit::load_state(ui.ctx(), out_resp.id).unwrap_or_default();
                state
                    .cursor
                    .set_char_range(Some(egui::text::CCursorRange::one(end)));
                state.store(ui.ctx(), out_resp.id);
                *ui_ctx.note_focus_requested = false;
                if inserted_snippet {
                    ui_ctx.note_editor_ui.scroll_cmd = Some(comments_panel::NoteScrollCmd::Bottom);
                    ui.ctx().request_repaint();
                }
            }
            if let Some(tc) = ui_ctx.thread_snap {
                ui.add_space(6.0);
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 5.0;
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(if en {
                                format!(
                                    "Thread ({}){}",
                                    tc.entries.len(),
                                    if tc.resolved { " · Resolved" } else { "" }
                                )
                            } else {
                                format!(
                                    "讨论线程（{} 条）{}",
                                    tc.entries.len(),
                                    if tc.resolved { " · 已解决" } else { "" }
                                )
                            })
                            .font(ui_kit::medium_in(ctx, ui_kit::T_SMALL))
                            .color(surf.header_fg),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let lbl = if tc.resolved {
                                tr("重新打开", "Reopen")
                            } else {
                                tr("标记已解决", "Resolve")
                            };
                            if ui_kit::compact_button(ui, lbl).clicked() {
                                toggle_resolved = true;
                            }
                        });
                    });
                    ui.scope(|ui| {
                        let orig_widgets = ui.visuals().widgets.clone();
                        ui_kit::style_list_scrollbar(ui);
                        let avail_w = ui.available_width().max(120.0);
                        let h_key = (
                            target_sheet,
                            r,
                            c,
                            tc.entries.len(),
                            (avail_w / 16.0).round() as u32,
                        );
                        if ui_ctx.note_editor_ui.thread_heights_key != Some(h_key)
                            || ui_ctx.note_editor_ui.thread_entry_heights.len() != tc.entries.len()
                        {
                            let cpl = ((avail_w - 28.0) / 11.0).max(16.0);
                            ui_ctx.note_editor_ui.thread_entry_heights = tc
                                .entries
                                .iter()
                                .map(|entry| {
                                    let lines: f32 = entry
                                        .text
                                        .split('\n')
                                        .map(|l| (l.chars().count() as f32 / cpl).ceil().max(1.0))
                                        .sum();
                                    (24.0 + lines * 16.0 + 3.0).max(36.0)
                                })
                                .collect();
                            ui_ctx.note_editor_ui.thread_heights_key = Some(h_key);
                        }
                        let entry_heights = &mut ui_ctx.note_editor_ui.thread_entry_heights;
                        egui::ScrollArea::vertical()
                            .id_salt(("note_dialog_thread_scroll", target_sheet, r, c))
                            .animated(false)
                            .max_height(130.0)
                            .auto_shrink([false, true])
                            .show_viewport(ui, |ui, viewport| {
                                ui.visuals_mut().widgets = orig_widgets;
                                let total = tc.entries.len();
                                let vis_lo = (viewport.min.y - 60.0).max(0.0);
                                let vis_hi = viewport.max.y + 60.0;
                                let mut y = 0.0f32;
                                let mut first = total;
                                for ei in 0..total {
                                    let h = entry_heights[ei];
                                    if y + h >= vis_lo {
                                        first = ei;
                                        break;
                                    }
                                    y += h;
                                }
                                if y > 0.0 {
                                    ui.add_space(y);
                                }
                                let mut ei = first;
                                while ei < total && y <= vis_hi {
                                    let entry = &tc.entries[ei];
                                    let y0 = ui.cursor().top();
                                    ui.push_id(
                                        ("thread_entry_row", ei, entry.id.as_str()),
                                        |ui| {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 5.0;
                                                let who = if entry.author.trim().is_empty() {
                                                    "CELLAN"
                                                } else {
                                                    entry.author.as_str()
                                                };
                                                comments_panel::author_avatar_widget(
                                                    ui, who, 16.0, pal,
                                                );
                                                let hdr = if entry.timestamp.is_empty() {
                                                    entry.author.clone()
                                                } else {
                                                    format!(
                                                        "{} · {}",
                                                        entry.author, entry.timestamp
                                                    )
                                                };
                                                ui.label(
                                                    egui::RichText::new(hdr)
                                                        .size(11.0)
                                                        .color(pal.text_weak),
                                                );
                                            });
                                            ui.indent(
                                                ("thread_entry_body", ei, entry.id.as_str()),
                                                |ui| {
                                                    ui.add(
                                                        egui::Label::new(
                                                            egui::RichText::new(&entry.text)
                                                                .size(12.0)
                                                                .color(pal.text),
                                                        )
                                                        .selectable(true)
                                                        .wrap(),
                                                    );
                                                },
                                            );
                                            ui.add_space(3.0);
                                        },
                                    );
                                    let actual_h = (ui.cursor().top() - y0).max(24.0);
                                    entry_heights[ei] = actual_h;
                                    y += actual_h;
                                    ei += 1;
                                }
                                if ei < total {
                                    let rem_h: f32 = entry_heights[ei..].iter().sum();
                                    if rem_h > 0.0 {
                                        ui.add_space(rem_h);
                                    }
                                }
                            });
                    });
                });
            }
            ui.add_space(5.0);
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 32.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let reply_clicked = ui_kit::secondary_button(ui, tr("回复", "Reply")).clicked();
                    let r_resp = note_singleline_box(
                        ui,
                        Some(reply_id),
                        ui_ctx.note_reply_buf,
                        tr(
                            "添加线程回复（Enter 发送）…",
                            "Add a reply (Enter to send)…",
                        ),
                        pal,
                    );
                    let ime_busy = ui_kit::text_edit_ime_busy(ui.ctx(), r_resp.id);
                    let enter_in_reply = !ime_busy
                        && !ui_kit::text_edit_context_menu_open(ui.ctx(), r_resp.id)
                        && r_resp.lost_focus()
                        && ui.input(|i| {
                            i.key_pressed(egui::Key::Enter)
                                && !i.modifiers.ctrl
                                && !i.modifiers.command
                        });
                    if (reply_clicked || enter_in_reply) && !ui_ctx.note_reply_buf.trim().is_empty()
                    {
                        send_reply = true;
                    }
                },
            );
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(
                    ui_ctx.show_all_comments,
                    tr("显示全部批注", "Show All Comments"),
                );
                ui.checkbox(
                    ui_ctx.auto_show_selected_comment,
                    tr("选中自动展开", "Auto-Show on Select"),
                )
                .on_hover_text(tr(
                    "关闭后仅鼠标悬停或固定时显示批注卡片，方向键扫表不遮挡",
                    "When off, comment cards only appear on hover or when pinned so arrow navigation stays unobstructed",
                ));
            });
            ui_kit::footer_split(
                ui,
                |ui| {
                    if ui_ctx.has_existing {
                        if ui_kit::compact_danger_button(ui, tr("删除", "Delete"))
                            .on_hover_text(tr("删除当前批注", "Delete this comment"))
                            .clicked()
                        {
                            delete_now = true;
                        }
                    }
                    if !ui_ctx.text.trim().is_empty() {
                        if ui_kit::compact_button(ui, tr("复制", "Copy"))
                            .on_hover_text(tr("复制批注内容", "Copy comment text"))
                            .clicked()
                        {
                            copy_now = true;
                        }
                    }
                },
                |ui| {
                    if ui_kit::secondary_button(ui, tr("取消", "Cancel")).clicked() {
                        cancel = true;
                    }
                    if ui_kit::primary_button(ui, tr("确定", "OK")).clicked() {
                        apply = true;
                    }
                },
            );
        });

    if apply || cancel || delete_now {
        open = false;
    }

    // 从目标单元格右上角画一根轻柔引导线到便签编辑器，明确视觉归属
    if let (Some(anchor), Some(ir)) = (ui_ctx.note_edit_anchor, win_resp.as_ref()) {
        let wr = ir.response.rect;
        let tp = if wr.left() >= anchor.x {
            egui::pos2(wr.left(), (wr.top() + 16.0).min(wr.bottom() - 6.0))
        } else if wr.right() <= anchor.x {
            egui::pos2(wr.right(), (wr.top() + 16.0).min(wr.bottom() - 6.0))
        } else {
            egui::pos2(wr.center().x, wr.top())
        };
        let lp = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("note_editor_leader_line"),
        ));
        lp.line_segment([anchor, tp], Stroke::new(1.2_f32, border_col));
        lp.circle_filled(anchor, 2.5, border_col);
    }

    let mut actions = Vec::new();
    if copy_now {
        let copy_txt = ui_ctx
            .thread_snap
            .map(|tc| tc.summary_text())
            .unwrap_or_else(|| ui_ctx.text.clone());
        actions.push(NoteDialogAction::CopyToClipboard {
            text: copy_txt,
            status: if en {
                format!("Copied comment from {}", cell_name(r, c))
            } else {
                format!("已复制 {} 的批注", cell_name(r, c))
            },
        });
    }
    if open_sidebar {
        actions.push(NoteDialogAction::OpenSidebar);
    }

    if toggle_resolved {
        actions.push(NoteDialogAction::ToggleResolved {
            text: ui_ctx.text.clone(),
        });
        return actions;
    }
    if send_reply {
        let reply_text = ui_ctx.note_reply_buf.trim().to_string();
        ui_ctx.note_reply_buf.clear();
        actions.push(NoteDialogAction::SendReply {
            text: ui_ctx.text.clone(),
            reply_text,
        });
        return actions;
    }
    if delete_now {
        actions.push(NoteDialogAction::DeleteNote);
        return actions;
    }
    let commit_current = apply || step_dir.is_some();
    if commit_current {
        actions.push(NoteDialogAction::CommitNote {
            text: ui_ctx.text.clone(),
            apply,
            step_dir,
        });
    } else if !cancel && open {
        actions.push(NoteDialogAction::KeepOpen);
    } else {
        actions.push(NoteDialogAction::Cancel);
    }
    actions
}

/// 在 `clip_rect` 可见行范围内以 O(rows + M) 单遍前向扫描绘制批注查找高亮矩形。
fn paint_visible_find_highlights(
    painter: &egui::Painter,
    galley: &egui::Galley,
    galley_pos: Pos2,
    clip_rect: Rect,
    find_matches: &[(usize, usize)],
    active_idx: usize,
    pal: crate::theme::ThemePalette,
) {
    let vis_min_y = clip_rect.min.y - galley_pos.y;
    let vis_max_y = clip_rect.max.y - galley_pos.y;
    let active_col = if pal.theme == crate::theme::AppTheme::HighContrast {
        pal.accent.gamma_multiply(0.55)
    } else {
        Color32::from_rgba_unmultiplied(245, 158, 11, 138)
    };
    let passive_col = if pal.theme == crate::theme::AppTheme::HighContrast {
        pal.accent.gamma_multiply(0.30)
    } else {
        Color32::from_rgba_unmultiplied(250, 204, 21, 82)
    };

    let mut row_start = 0usize;
    let mut mi: Option<usize> = None;
    for row in &galley.rows {
        let row_excl = row.char_count_excluding_newline();
        let row_incl = row.char_count_including_newline();
        if row.min_y() > vis_max_y {
            break;
        }
        if row.max_y() < vis_min_y {
            row_start += row_incl;
            continue;
        }
        let row_end = row_start + row_excl;
        let next_row_start = row_start + row_incl;
        let mut idx = match mi {
            Some(prev) => {
                let mut cur = prev;
                while cur < find_matches.len() && find_matches[cur].1 <= row_start {
                    cur += 1;
                }
                cur
            }
            None => find_matches.partition_point(|&(_, ce)| ce <= row_start),
        };
        let mut next_mi = idx;
        while idx < find_matches.len() && find_matches[idx].0 < row_end {
            let (cs, ce) = find_matches[idx];
            let col_lo = cs.saturating_sub(row_start).min(row_excl);
            let col_hi = ce.saturating_sub(row_start).min(row_excl);
            if col_lo < col_hi {
                let x0 = galley_pos.x + row.x_offset(col_lo);
                let x1 = galley_pos.x + row.x_offset(col_hi);
                let r_hi = Rect::from_min_max(
                    egui::pos2(x0, galley_pos.y + row.min_y()),
                    egui::pos2(x1, galley_pos.y + row.max_y()),
                );
                let col = if idx == active_idx { active_col } else { passive_col };
                painter.rect_filled(r_hi, 2.0, col);
            }
            if ce <= next_row_start && next_mi == idx {
                next_mi = idx + 1;
            }
            idx += 1;
        }
        mi = Some(next_mi);
        row_start = next_row_start;
    }
}

/// Fluent 风格紧凑单行输入框（走 `ui_kit::singleline_edit_with_id`，确保显式 ID 与中文 IME 守卫一致）。
fn note_singleline_box(
    ui: &mut egui::Ui,
    explicit_id: Option<egui::Id>,
    buf: &mut String,
    hint: &str,
    pal: crate::theme::ThemePalette,
) -> egui::Response {
    let margin = egui::Margin::symmetric(8, 3);
    let shape = ui.painter().add(egui::Shape::Noop);
    let edit_id = explicit_id.unwrap_or_else(|| ui.next_auto_id());
    let mut resp = ui_kit::singleline_edit_with_id(ui, edit_id, buf, |te| {
        te.frame(false)
            .margin(margin)
            .min_size(Vec2::new(0.0, 26.0))
            .desired_width(f32::INFINITY)
            .vertical_align(egui::Align::Center)
            .font(egui::FontId::proportional(ui_kit::T_BODY))
            .text_color(pal.text)
            .hint_text(
                egui::RichText::new(hint)
                    .size(ui_kit::T_BODY)
                    .color(pal.text_weak),
            )
    });
    resp.rect += margin;
    let focused = resp.has_focus();
    let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("nbox_hov"), resp.hovered() && !focused);
    let border = if focused {
        Stroke::new(crate::tokens::stroke::FOCUS, pal.accent)
    } else {
        Stroke::new(
            1.0_f32,
            ui_kit::lerp_color(pal.card_border, pal.text_muted, hov_t),
        )
    };
    ui.painter().set(
        shape,
        egui::epaint::RectShape::new(
            resp.rect,
            f32::from(crate::tokens::surface::CONTROL_R),
            if focused {
                pal.grid_bg
            } else {
                pal.card_bg
            },
            border,
            egui::StrokeKind::Inside,
        ),
    );
    resp
}

/// 审阅常用语/时间戳紧凑芯片按钮（统一圆角、悬停微动效、焦点圈与 A11y 名称）。
fn note_phrase_chip(
    ui: &mut egui::Ui,
    label: &str,
    accented: bool,
    tip: &str,
    pal: crate::theme::ThemePalette,
) -> egui::Response {
    let font = if accented {
        ui_kit::medium_in(ui.ctx(), ui_kit::T_SMALL)
    } else {
        egui::FontId::proportional(ui_kit::T_SMALL)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(galley.size().x + 12.0, 21.0),
        egui::Sense::click(),
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("nchip"), resp.hovered());
    let (fill, border, fg) = if resp.is_pointer_button_down_on() {
        (pal.pressed, pal.accent, pal.text)
    } else if accented {
        (
            ui_kit::lerp_color(pal.accent_tint, pal.accent_tint.lerp_to_gamma(pal.accent, 0.14), hov_t),
            pal.accent_border(),
            pal.accent,
        )
    } else {
        (
            ui_kit::lerp_color(pal.card_bg, pal.hover, hov_t),
            ui_kit::lerp_color(pal.card_border, pal.text_muted, hov_t),
            ui_kit::lerp_color(pal.text_weak, pal.text, hov_t),
        )
    };
    ui.painter().rect(
        rect,
        5.0,
        fill,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let tpos = egui::Align2::CENTER_CENTER
        .anchor_size(rect.center(), galley.size())
        .min;
    ui.painter().galley_with_override_text_color(tpos, galley, fg);
    ui_kit::focus_ring(ui, &resp, rect, 5.0);
    ui_kit::a11y_name(&resp, label, true, None);
    if !tip.is_empty() && (resp.hovered() || resp.contains_pointer()) {
        resp.on_hover_text(tip)
    } else {
        resp
    }
}

/// 带矢量左右箭头的紧凑批注翻页按钮（替代易变豆腐块的 Unicode 三角字符）。
fn note_nav_btn(ui: &mut egui::Ui, label: &str, left_caret: bool, tip: &str) -> egui::Response {
    let pal = crate::theme::palette();
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        egui::FontId::proportional(ui_kit::T_SMALL),
        pal.text,
    );
    let w = galley.size().x + 18.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 22.0), egui::Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("nav_hov"), resp.hovered());
    let bg = if resp.is_pointer_button_down_on() {
        pal.pressed
    } else {
        ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hov_t)
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 4.0, bg);
    }
    let text_x = if left_caret {
        ui_kit::caret_left(
            ui,
            egui::pos2(rect.left() + 6.0, rect.center().y),
            pal.text_weak,
        );
        rect.left() + 13.0
    } else {
        ui_kit::caret_right(
            ui,
            egui::pos2(rect.right() - 6.0, rect.center().y),
            pal.text_weak,
        );
        rect.left() + 5.0
    };
    let tpos = egui::pos2(text_x, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(tpos, galley, pal.text);
    ui_kit::focus_ring(ui, &resp, rect, 4.0);
    ui_kit::a11y_name(&resp, label, true, None);
    resp.on_hover_text(tip)
}

// ============================================================================
// 3. Narrow Mutation Layer (Short-Lived `ctx_mut()`, Preserving `wb` for M1)
// ============================================================================

/// 批注弹窗提交/回复/删除所需的最小可变状态视图（保留 `wb` 字段名以保持 M1 棘轮透明）。
pub(crate) struct NoteDialogMutationCtx<'a> {
    pub(crate) wb: &'a mut Workbook,
    pub(crate) sheet_idx: usize,
    pub(crate) status: &'a mut String,
    pub(crate) my_name: &'a str,
    pub(crate) note_edit: &'a mut Option<(u32, u32, String)>,
    pub(crate) note_focus_requested: &'a mut bool,
    pub(crate) note_reply_buf: &'a mut String,
    pub(crate) note_edit_anchor: &'a mut Option<Pos2>,
    pub(crate) note_editor_ui: &'a mut comments_panel::NoteEditorUiState,
    pub(crate) pinned_comments: &'a mut HashSet<(u64, CellRef)>,
    pub(crate) comment_card_offsets: &'a mut HashMap<(u64, CellRef), Vec2>,
}

/// 批注弹窗提交/回复/删除所需的窄宿主回调门面。
pub(crate) trait NoteDialogHost {
    fn ctx_mut(&mut self) -> NoteDialogMutationCtx<'_>;

    fn write_preflight_on(&mut self, sheet: usize, keys: &[(u32, u32)], what: &str) -> bool;
    fn open_comments_sidebar(&mut self);
    fn thread_change_allowed(&mut self, needed: bool) -> bool;
    fn validate_thread_limits(
        &self,
        total_entries: usize,
        texts: &[&str],
        authors: &[&str],
    ) -> Result<(), String>;
    fn set_comment_resolved(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        resolved: bool,
    ) -> Result<bool, String>;

    fn broadcast_thread_reply_meta(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        seed_root: Option<sheetcore::notes::ThreadEntry>,
        entry: sheetcore::notes::ThreadEntry,
    ) -> bool;
    fn broadcast_comment_diffs(
        &mut self,
        sheet: usize,
        notes: &[((u32, u32), Option<sheetcore::notes::Note>, Option<sheetcore::notes::Note>)],
        threads: &[(
            (u32, u32),
            Option<sheetcore::notes::ThreadedComment>,
            Option<sheetcore::notes::ThreadedComment>,
        )],
    );
    #[allow(clippy::too_many_arguments)]
    fn broadcast_thread_change(
        &mut self,
        sheet: usize,
        row: u32,
        col: u32,
        before: Option<&sheetcore::notes::ThreadedComment>,
        after: Option<&sheetcore::notes::ThreadedComment>,
        before_note: Option<&sheetcore::notes::Note>,
        legacy_note: Option<&sheetcore::notes::Note>,
    );
    fn broadcast_note_meta(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        note: Option<&sheetcore::notes::Note>,
    );
    fn commit_meta_tx(
        &mut self,
        label: &str,
        focus: (usize, u32, u32),
        edit: sheetcore::undo::MetaEdit,
        recalc: sheetcore::tx::RecalcScope,
        invalidate_render_caches: bool,
        sync_kinds: Vec<(usize, sheetcore::sync::SheetMetaKind)>,
    );
    fn note_step(&mut self, forward: bool);
    fn open_note_editor_at(&mut self, ctx: Option<&egui::Context>, anchor: Option<Pos2>);
}

fn default_author_name(my_name: &str) -> String {
    if my_name.trim().is_empty() {
        "CELLAN".to_string()
    } else {
        my_name.trim().to_string()
    }
}

/// 按顺序派发 [`show_note_dialog`] 返回的动作（含回复、删除、保存、翻页与取消）。
/// 稳态 [`NoteDialogAction::KeepOpen`] 由调用方按所有权零克隆回填草稿文本。
pub(crate) fn apply_note_dialog_actions(
    host: &mut impl NoteDialogHost,
    egui_ctx: Option<&egui::Context>,
    target: NoteDialogTarget,
    actions: Vec<NoteDialogAction>,
) {
    let target_sheet = target.sheet_idx;
    let r = target.row;
    let c = target.col;
    let key = CellRef::new(r, c);
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;

    for action in actions {
        match action {
            NoteDialogAction::CopyToClipboard { text, status } => {
                if let Some(ctx) = egui_ctx {
                    ctx.copy_text(text);
                }
                *host.ctx_mut().status = status;
            }
            NoteDialogAction::OpenSidebar => {
                host.open_comments_sidebar();
            }
            NoteDialogAction::ToggleResolved { text } => {
                let cur_resolved = {
                    let ctx = host.ctx_mut();
                    ctx.wb
                        .sheet(target_sheet)
                        .threads
                        .get(&key)
                        .map(|tc| tc.resolved)
                };
                if let Some(cur_resolved) = cur_resolved {
                    let _ = host.set_comment_resolved(target_sheet, r, c, !cur_resolved);
                }
                *host.ctx_mut().note_edit = Some((r, c, text));
                if let Some(ctx) = egui_ctx {
                    ctx.request_repaint();
                }
                return;
            }
            NoteDialogAction::SendReply { mut text, reply_text } => {
                if !reply_text.is_empty()
                    && host.write_preflight_on(
                        target_sheet,
                        &[(r, c)],
                        tr("回复批注", "Reply to Comment"),
                    )
                {
                    let (old_note, old_thread, default_author) = {
                        let ctx = host.ctx_mut();
                        let sh = ctx.wb.sheet(target_sheet);
                        (
                            sh.notes.get(&key).cloned(),
                            sh.threads.get(&key).cloned(),
                            default_author_name(ctx.my_name),
                        )
                    };
                    let ts_secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let ts = format_utc_iso_timestamp(ts_secs);
                    let seed_root = if old_thread.is_none() {
                        let root_txt = text.trim();
                        (!root_txt.is_empty()).then(|| sheetcore::notes::ThreadEntry {
                            id: sheetcore::notes::new_ooxml_guid(),
                            author: old_note
                                .as_ref()
                                .map(|n| n.author.clone())
                                .filter(|a| !a.is_empty())
                                .unwrap_or_else(|| default_author.clone()),
                            timestamp: ts.clone(),
                            text: root_txt.to_string(),
                        })
                    } else {
                        None
                    };
                    let projected_len = old_thread
                        .as_ref()
                        .map(|tc| tc.entries.len())
                        .unwrap_or_else(|| usize::from(seed_root.is_some()))
                        + 1;
                    let mut check_texts: Vec<&str> = vec![reply_text.as_str()];
                    let mut check_authors: Vec<&str> = vec![default_author.as_str()];
                    if let Some(ref root) = seed_root {
                        check_texts.push(root.text.as_str());
                        check_authors.push(root.author.as_str());
                    }
                    if let Err(err) =
                        host.validate_thread_limits(projected_len, &check_texts, &check_authors)
                    {
                        *host.ctx_mut().status = err;
                    } else {
                        let new_entry = sheetcore::notes::ThreadEntry {
                            id: sheetcore::notes::new_ooxml_guid(),
                            author: default_author,
                            timestamp: ts,
                            text: reply_text,
                        };
                        let (new_note, new_tc) = {
                            let ctx = host.ctx_mut();
                            let sh = ctx.wb.sheet_mut(target_sheet);
                            let tc = sh.threads.entry(key).or_insert_with(|| {
                                sheetcore::notes::ThreadedComment {
                                    r,
                                    c,
                                    resolved: false,
                                    entries: seed_root.clone().into_iter().collect(),
                                }
                            });
                            tc.entries.push(new_entry.clone());
                            let new_tc = tc.clone();
                            sh.threads_dirty = true;
                            let n = sheetcore::notes::Note {
                                r,
                                c,
                                text: new_tc.summary_text(),
                                author: new_tc.root_author().to_string(),
                            };
                            sh.notes.insert(key, n.clone());
                            sh.notes_dirty = true;
                            sh.bump_display_style_revision();
                            (n, new_tc)
                        };
                        if !host.broadcast_thread_reply_meta(
                            target_sheet,
                            r,
                            c,
                            seed_root,
                            new_entry,
                        ) {
                            let ctx = host.ctx_mut();
                            let sh = ctx.wb.sheet_mut(target_sheet);
                            match old_note {
                                Some(n) => {
                                    sh.notes.insert(key, n);
                                }
                                None => {
                                    sh.notes.remove(&key);
                                }
                            }
                            match old_thread {
                                Some(tc) => {
                                    sh.threads.insert(key, tc);
                                }
                                None => {
                                    sh.threads.remove(&key);
                                }
                            }
                            sh.bump_display_style_revision();
                            *ctx.status = if en {
                                format!(
                                    "Could not sync thread reply for {} (limit of {} entries reached or disconnected); local change reverted",
                                    cell_name(r, c),
                                    sheetcore::sync::MAX_THREAD_ENTRIES
                                )
                            } else {
                                format!(
                                    "{} 的线程回复未能同步（可能已达 {} 条上限或连接已断开），已撤回本地修改",
                                    cell_name(r, c),
                                    sheetcore::sync::MAX_THREAD_ENTRIES
                                )
                            };
                        } else {
                            if text.trim().is_empty() {
                                if let Some(first) = new_tc.entries.first() {
                                    text = first.text.clone();
                                }
                            }
                            host.commit_meta_tx(
                                tr("回复批注线程", "Reply to Comment"),
                                (target_sheet, r, c),
                                sheetcore::undo::MetaEdit {
                                    sheet: target_sheet,
                                    notes: vec![((r, c), old_note, Some(new_note))],
                                    threads: vec![((r, c), old_thread, Some(new_tc))],
                                    ..Default::default()
                                },
                                sheetcore::tx::RecalcScope::None,
                                false,
                                Vec::new(),
                            );
                            *host.ctx_mut().status = if en {
                                format!("Added reply to {}", cell_name(r, c))
                            } else {
                                format!("已在 {} 添加线程回复", cell_name(r, c))
                            };
                        }
                    }
                }
                *host.ctx_mut().note_edit = Some((r, c, text));
                if let Some(ctx) = egui_ctx {
                    ctx.request_repaint();
                }
                return;
            }
            NoteDialogAction::DeleteNote => {
                let has_thread = {
                    let ctx = host.ctx_mut();
                    *ctx.note_focus_requested = false;
                    ctx.note_reply_buf.clear();
                    *ctx.note_edit_anchor = None;
                    ctx.note_editor_ui.reset();
                    ctx.wb.sheet(target_sheet).threads.contains_key(&key)
                };
                if host.thread_change_allowed(has_thread)
                    && host.write_preflight_on(
                        target_sheet,
                        &[(r, c)],
                        tr("删除批注", "Delete Comment"),
                    )
                {
                    let deleted = {
                        let ctx = host.ctx_mut();
                        let sheet_id = ctx.wb.sheet(target_sheet).identity;
                        let old_note = ctx.wb.sheet_mut(target_sheet).notes.remove(&key);
                        let old_thread = ctx.wb.sheet_mut(target_sheet).threads.remove(&key);
                        ctx.pinned_comments.remove(&(sheet_id, key));
                        ctx.comment_card_offsets.remove(&(sheet_id, key));
                        if old_note.is_some() || old_thread.is_some() {
                            let sh = ctx.wb.sheet_mut(target_sheet);
                            if old_note.is_some() {
                                sh.notes_dirty = true;
                            }
                            if old_thread.is_some() {
                                sh.threads_dirty = true;
                            }
                            sh.bump_display_style_revision();
                            Some((old_note, old_thread))
                        } else {
                            None
                        }
                    };
                    if let Some((old_note, old_thread)) = deleted {
                        let note_diffs = old_note
                            .map(|n| vec![((r, c), Some(n), None)])
                            .unwrap_or_default();
                        let thread_diffs = old_thread
                            .map(|tc| vec![((r, c), Some(tc), None)])
                            .unwrap_or_default();
                        host.broadcast_comment_diffs(target_sheet, &note_diffs, &thread_diffs);
                        host.commit_meta_tx(
                            tr("删除批注", "Delete Comment"),
                            (target_sheet, r, c),
                            sheetcore::undo::MetaEdit {
                                sheet: target_sheet,
                                notes: note_diffs,
                                threads: thread_diffs,
                                ..Default::default()
                            },
                            sheetcore::tx::RecalcScope::None,
                            false,
                            Vec::new(),
                        );
                        *host.ctx_mut().status = if en {
                            format!("Deleted comment in {}", cell_name(r, c))
                        } else {
                            format!("已删除 {} 的批注", cell_name(r, c))
                        };
                    }
                }
                if let Some(ctx) = egui_ctx {
                    clear_note_editor_widget_state(ctx, target_sheet, r, c);
                    ctx.request_repaint();
                }
                return;
            }
            NoteDialogAction::CommitNote {
                text,
                apply,
                step_dir,
            } => {
                let has_thread = {
                    let ctx = host.ctx_mut();
                    *ctx.note_focus_requested = false;
                    ctx.note_reply_buf.clear();
                    ctx.wb.sheet(target_sheet).threads.contains_key(&key)
                };
                if host.thread_change_allowed(has_thread)
                    && host.write_preflight_on(
                        target_sheet,
                        &[(r, c)],
                        tr("编辑批注", "Edit Comment"),
                    )
                {
                    let (old_note, old_thread, default_author) = {
                        let ctx = host.ctx_mut();
                        let sh = ctx.wb.sheet(target_sheet);
                        (
                            sh.notes.get(&key).cloned(),
                            sh.threads.get(&key).cloned(),
                            default_author_name(ctx.my_name),
                        )
                    };
                    let cleaned = text.trim_end_matches(&['\r', '\n'][..]).to_string();
                    if cleaned.trim().is_empty() {
                        let removed = {
                            let ctx = host.ctx_mut();
                            let sheet_id = ctx.wb.sheet(target_sheet).identity;
                            let sh = ctx.wb.sheet_mut(target_sheet);
                            let rm_note = sh.notes.remove(&key).is_some();
                            let rm_thread = sh.threads.remove(&key).is_some();
                            if rm_note || rm_thread {
                                ctx.pinned_comments.remove(&(sheet_id, key));
                                ctx.comment_card_offsets.remove(&(sheet_id, key));
                                if rm_note {
                                    sh.notes_dirty = true;
                                }
                                if rm_thread {
                                    sh.threads_dirty = true;
                                }
                                sh.bump_display_style_revision();
                                Some(rm_thread)
                            } else {
                                if apply {
                                    *ctx.status = tr(
                                        "批注内容为空，未新增批注",
                                        "Comment is empty; nothing added",
                                    )
                                    .into();
                                }
                                None
                            }
                        };
                        if let Some(rm_thread) = removed {
                            if rm_thread {
                                host.broadcast_thread_change(
                                    target_sheet,
                                    r,
                                    c,
                                    old_thread.as_ref(),
                                    None,
                                    None,
                                    None,
                                );
                            } else {
                                host.broadcast_note_meta(target_sheet, r, c, None);
                            }
                            host.commit_meta_tx(
                                tr("删除批注", "Delete Comment"),
                                (target_sheet, r, c),
                                sheetcore::undo::MetaEdit {
                                    sheet: target_sheet,
                                    notes: old_note
                                        .map(|n| vec![((r, c), Some(n), None)])
                                        .unwrap_or_default(),
                                    threads: old_thread
                                        .map(|tc| vec![((r, c), Some(tc), None)])
                                        .unwrap_or_default(),
                                    ..Default::default()
                                },
                                sheetcore::tx::RecalcScope::None,
                                false,
                                Vec::new(),
                            );
                            *host.ctx_mut().status = if en {
                                format!("Deleted comment in {}", cell_name(r, c))
                            } else {
                                format!("已删除 {} 的批注", cell_name(r, c))
                            };
                        }
                    } else {
                        let author = old_note
                            .as_ref()
                            .map(|n| n.author.trim().to_string())
                            .filter(|a| !a.is_empty())
                            .or_else(|| {
                                old_thread
                                    .as_ref()
                                    .map(|tc| tc.root_author().trim().to_string())
                                    .filter(|a| !a.is_empty())
                            })
                            .unwrap_or(default_author);
                        let mut new_thread = old_thread.clone();
                        if let Some(ref mut tc) = new_thread {
                            if let Some(first) = tc.entries.first_mut() {
                                first.text = cleaned.clone();
                            }
                        }
                        let effective_note_text = new_thread
                            .as_ref()
                            .map(|tc| tc.summary_text())
                            .unwrap_or_else(|| cleaned.clone());
                        let new_note = sheetcore::notes::Note {
                            r,
                            c,
                            text: effective_note_text,
                            author,
                        };
                        let changed_note = old_note.as_ref() != Some(&new_note);
                        let changed_thread = old_thread != new_thread;
                        if changed_note || changed_thread {
                            {
                                let ctx = host.ctx_mut();
                                let sheet = ctx.wb.sheet_mut(target_sheet);
                                sheet.notes.insert(key, new_note.clone());
                                sheet.notes_dirty = true;
                                if let Some(ref tc) = new_thread {
                                    sheet.threads.insert(key, tc.clone());
                                    sheet.threads_dirty = true;
                                }
                                // 须保持刷新 display_style_revision：批注查找导航（find_navigation::in_comments）
                                // 与批注角标渲染缓存均依赖该版本号感知批注正文或存在性变更。
                                sheet.bump_display_style_revision();
                            }
                            if changed_thread {
                                host.broadcast_thread_change(
                                    target_sheet,
                                    r,
                                    c,
                                    old_thread.as_ref(),
                                    new_thread.as_ref(),
                                    old_note.as_ref(),
                                    None,
                                );
                            } else {
                                host.broadcast_note_meta(target_sheet, r, c, Some(&new_note));
                            }
                            host.commit_meta_tx(
                                if old_note.is_some() || old_thread.is_some() {
                                    tr("编辑批注", "Edit Comment")
                                } else {
                                    tr("新建批注", "New Comment")
                                },
                                (target_sheet, r, c),
                                sheetcore::undo::MetaEdit {
                                    sheet: target_sheet,
                                    notes: vec![((r, c), old_note, Some(new_note))],
                                    threads: if changed_thread {
                                        vec![((r, c), old_thread, new_thread)]
                                    } else {
                                        Vec::new()
                                    },
                                    ..Default::default()
                                },
                                sheetcore::tx::RecalcScope::None,
                                false,
                                Vec::new(),
                            );
                            *host.ctx_mut().status = if en {
                                format!("Saved comment in {}", cell_name(r, c))
                            } else {
                                format!("已保存 {} 的批注", cell_name(r, c))
                            };
                        }
                    }
                }
                if let Some(ctx) = egui_ctx {
                    clear_note_editor_widget_state(ctx, target_sheet, r, c);
                }
                if let Some(forward) = step_dir {
                    let on_same_sheet = host.ctx_mut().sheet_idx == target_sheet;
                    if on_same_sheet {
                        host.note_step(forward);
                        *host.ctx_mut().note_edit_anchor = None;
                        host.open_note_editor_at(egui_ctx, None);
                    } else {
                        let ctx = host.ctx_mut();
                        *ctx.note_edit_anchor = None;
                        ctx.note_editor_ui.reset();
                    }
                } else {
                    let ctx = host.ctx_mut();
                    *ctx.note_edit_anchor = None;
                    ctx.note_editor_ui.reset();
                }
                if let Some(ctx) = egui_ctx {
                    ctx.request_repaint();
                }
            }
            NoteDialogAction::KeepOpen => {}
            NoteDialogAction::Cancel => {
                let ctx = host.ctx_mut();
                *ctx.note_focus_requested = false;
                ctx.note_reply_buf.clear();
                *ctx.note_edit_anchor = None;
                ctx.note_editor_ui.reset();
                if let Some(egui_ctx) = egui_ctx {
                    clear_note_editor_widget_state(egui_ctx, target_sheet, r, c);
                    egui_ctx.request_repaint();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockNoteHost {
        wb: Workbook,
        sheet_idx: usize,
        status: String,
        my_name: String,
        comments_panel_open: bool,
        note_edit: Option<(u32, u32, String)>,
        note_focus_requested: bool,
        note_reply_buf: String,
        note_edit_anchor: Option<Pos2>,
        note_editor_ui: comments_panel::NoteEditorUiState,
        pinned_comments: HashSet<(u64, CellRef)>,
        comment_card_offsets: HashMap<(u64, CellRef), Vec2>,
        reply_broadcast_ok: bool,
        committed_labels: Vec<String>,
    }

    impl MockNoteHost {
        fn new() -> Self {
            Self {
                wb: Workbook::new_blank(),
                sheet_idx: 0,
                status: String::new(),
                my_name: "Alice".into(),
                comments_panel_open: false,
                note_edit: None,
                note_focus_requested: false,
                note_reply_buf: String::new(),
                note_edit_anchor: None,
                note_editor_ui: comments_panel::NoteEditorUiState::default(),
                pinned_comments: HashSet::new(),
                comment_card_offsets: HashMap::new(),
                reply_broadcast_ok: true,
                committed_labels: Vec::new(),
            }
        }
    }

    impl NoteDialogHost for MockNoteHost {
        fn ctx_mut(&mut self) -> NoteDialogMutationCtx<'_> {
            NoteDialogMutationCtx {
                wb: &mut self.wb,
                sheet_idx: self.sheet_idx,
                status: &mut self.status,
                my_name: &self.my_name,
                note_edit: &mut self.note_edit,
                note_focus_requested: &mut self.note_focus_requested,
                note_reply_buf: &mut self.note_reply_buf,
                note_edit_anchor: &mut self.note_edit_anchor,
                note_editor_ui: &mut self.note_editor_ui,
                pinned_comments: &mut self.pinned_comments,
                comment_card_offsets: &mut self.comment_card_offsets,
            }
        }

        fn write_preflight_on(&mut self, _sheet: usize, _keys: &[(u32, u32)], _what: &str) -> bool {
            true
        }

        fn open_comments_sidebar(&mut self) {
            self.comments_panel_open = true;
        }

        fn thread_change_allowed(&mut self, _needed: bool) -> bool {
            true
        }

        fn validate_thread_limits(
            &self,
            _total_entries: usize,
            _texts: &[&str],
            _authors: &[&str],
        ) -> Result<(), String> {
            Ok(())
        }

        fn set_comment_resolved(
            &mut self,
            sheet: usize,
            r: u32,
            c: u32,
            resolved: bool,
        ) -> Result<bool, String> {
            if let Some(tc) = self.wb.sheet_mut(sheet).threads.get_mut(&CellRef::new(r, c)) {
                tc.resolved = resolved;
                return Ok(true);
            }
            Ok(false)
        }

        fn broadcast_thread_reply_meta(
            &mut self,
            _sheet: usize,
            _r: u32,
            _c: u32,
            _seed_root: Option<sheetcore::notes::ThreadEntry>,
            _entry: sheetcore::notes::ThreadEntry,
        ) -> bool {
            self.reply_broadcast_ok
        }

        fn broadcast_comment_diffs(
            &mut self,
            _sheet: usize,
            _notes: &[((u32, u32), Option<sheetcore::notes::Note>, Option<sheetcore::notes::Note>)],
            _threads: &[(
                (u32, u32),
                Option<sheetcore::notes::ThreadedComment>,
                Option<sheetcore::notes::ThreadedComment>,
            )],
        ) {
        }

        fn broadcast_thread_change(
            &mut self,
            _sheet: usize,
            _row: u32,
            _col: u32,
            _before: Option<&sheetcore::notes::ThreadedComment>,
            _after: Option<&sheetcore::notes::ThreadedComment>,
            _before_note: Option<&sheetcore::notes::Note>,
            _legacy_note: Option<&sheetcore::notes::Note>,
        ) {
        }

        fn broadcast_note_meta(
            &mut self,
            _sheet: usize,
            _r: u32,
            _c: u32,
            _note: Option<&sheetcore::notes::Note>,
        ) {
        }

        fn commit_meta_tx(
            &mut self,
            label: &str,
            _focus: (usize, u32, u32),
            _edit: sheetcore::undo::MetaEdit,
            _recalc: sheetcore::tx::RecalcScope,
            _invalidate_render_caches: bool,
            _sync_kinds: Vec<(usize, sheetcore::sync::SheetMetaKind)>,
        ) {
            self.committed_labels.push(label.to_string());
        }

        fn note_step(&mut self, _forward: bool) {}

        fn open_note_editor_at(&mut self, _ctx: Option<&egui::Context>, _anchor: Option<Pos2>) {}
    }

    #[test]
    fn note_layout_clamps_long_text_inside_viewport_and_formats_utc_iso() {
        let screen = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(800.0, 600.0));
        let long_text = (0..40)
            .map(|i| format!("第 {i} 行财务核对明细"))
            .collect::<Vec<_>>()
            .join("\n");
        let layout = compute_note_window_layout(
            screen,
            &long_text,
            false,
            false,
            false,
            false,
            Some(egui::pos2(760.0, 560.0)),
        );
        assert!(layout.is_long_note);
        assert!(layout.show_meta_bar);
        assert!(layout.editor_needs_scroll);
        assert!(layout.default_pos.x >= screen.left() + 12.0);
        assert!(layout.default_pos.y >= screen.top() + 16.0);
        assert_eq!(format_utc_iso_timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_iso_timestamp(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn apply_note_dialog_actions_saves_replies_rolls_back_and_deletes() {
        let mut host = MockNoteHost::new();
        let target = NoteDialogTarget {
            sheet_idx: 0,
            row: 1,
            col: 2,
        };

        // 1. Save new note.
        apply_note_dialog_actions(
            &mut host,
            None,
            target,
            vec![NoteDialogAction::CommitNote {
                text: "初审通过\n".into(),
                apply: true,
                step_dir: None,
            }],
        );
        let key = CellRef::new(1, 2);
        assert_eq!(
            host.wb.sheet(0).notes.get(&key).map(|n| n.text.as_str()),
            Some("初审通过")
        );
        assert_eq!(host.committed_labels, vec!["新建批注"]);

        // 2. Failed thread reply broadcast rolls back workbook cleanly.
        host.reply_broadcast_ok = false;
        apply_note_dialog_actions(
            &mut host,
            None,
            target,
            vec![NoteDialogAction::SendReply {
                text: "初审通过".into(),
                reply_text: "请复核金额".into(),
            }],
        );
        assert!(host.wb.sheet(0).threads.get(&key).is_none());
        assert!(host.status.contains("已撤回本地修改"));

        // 3. Successful thread reply upgrades note to threaded comment and commits.
        host.reply_broadcast_ok = true;
        apply_note_dialog_actions(
            &mut host,
            None,
            target,
            vec![NoteDialogAction::SendReply {
                text: "初审通过".into(),
                reply_text: "复核完成".into(),
            }],
        );
        let tc = host.wb.sheet(0).threads.get(&key).expect("thread created");
        assert_eq!(tc.entries.len(), 2);
        assert_eq!(tc.entries[1].text, "复核完成");

        // 4. Delete removes both note and thread.
        apply_note_dialog_actions(&mut host, None, target, vec![NoteDialogAction::DeleteNote]);
        assert!(!host.wb.sheet(0).notes.contains_key(&key));
        assert!(!host.wb.sheet(0).threads.contains_key(&key));
    }
}
