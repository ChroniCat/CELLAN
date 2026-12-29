use super::*;
use crate::cell_prediction::popup as prediction_popup;

impl EditState {
    /// TextEdit also reports candidate insertion and removal as changes. Keep
    /// the original projection until authored input, so a cancelled candidate
    /// does not reparse visible text (or a protected formula's empty preview).
    pub(crate) fn note_editor_text_change(&mut self, ctx: &egui::Context, menu_open: bool) {
        if self.opened_text.is_none() {
            return;
        }
        let candidate_only = !menu_open && ctx.input(|i| {
            let mut marked = false;
            for event in &i.events {
                match event {
                    egui::Event::Ime(egui::ImeEvent::Preedit(_)) => marked = true,
                    egui::Event::Ime(egui::ImeEvent::Commit(s)) if s.is_empty() => marked = true,
                    _ if crate::edit_input::edits_text(event) => return false,
                    _ => {}
                }
            }
            marked
        });
        if !candidate_only {
            self.opened_text = None;
        }
    }
}

#[derive(Clone, Copy)]
struct GridEditorRectCache {
    pass: u64,
    doc_uid: u64,
    sheet_idx: usize,
    cell: (u32, u32),
    scroll_bits: (u32, u32),
    rect: Rect,
}

fn grid_editor_rect_cache_id() -> egui::Id {
    egui::Id::new("grid_editor_last_rect")
}

fn record_grid_editor_rect(
    ctx: &egui::Context,
    doc_uid: u64,
    sheet_idx: usize,
    cell: (u32, u32),
    scroll: Vec2,
    rect: Rect,
) {
    let entry = GridEditorRectCache {
        pass: ctx.cumulative_pass_nr(),
        doc_uid,
        sheet_idx,
        cell,
        scroll_bits: (scroll.x.to_bits(), scroll.y.to_bits()),
        rect,
    };
    ctx.data_mut(|d| d.insert_temp(grid_editor_rect_cache_id(), Some(entry)));
}

#[derive(Clone)]
struct DvHiliteTrack {
    cell: (u32, u32),
    hilite: usize,
    query: String,
}

#[derive(Clone, Copy)]
struct DvPopupHeightCache {
    key: (usize, bool),
    height: f32,
}

pub(crate) fn dv_search_id() -> egui::Id {
    egui::Id::new("dv_list_search")
}

/// 将数据验证 / 表格汇总行下拉触发按钮定位在活动格右侧外部（`cell.right() + 1.0`），
/// 避免遮挡单元格右对齐数字或右下角填充柄；靠视口右缘时自动向内回退以保证完整可点。
pub(super) fn outside_dropdown_button_rect(cell: Rect, clip: Rect) -> Option<Rect> {
    if !cell.intersects(clip) || cell.height() < 8.0 {
        return None;
    }
    let btn_w = 16.0;
    let btn_h = cell.height().clamp(16.0, 20.0);
    let x = if cell.right() + 1.0 + btn_w <= clip.right() {
        cell.right() + 1.0
    } else {
        (cell.right() - btn_w).max(clip.left())
    };
    let y = (cell.center().y - btn_h * 0.5).clamp(clip.top(), (clip.bottom() - btn_h).max(clip.top()));
    let r = Rect::from_min_size(egui::pos2(x, y), Vec2::new(btn_w, btn_h));
    r.intersects(clip).then_some(r)
}

/// 以 Fluent 主题色与矢量 V 型箭头绘制外部下拉触发按钮（无字形缺字风险）。
pub(super) fn paint_outside_dropdown_button(
    painter: &egui::Painter,
    btn: Rect,
    hovered: bool,
    open: bool,
    pal: theme::ThemePalette,
) {
    let fill = if open {
        pal.accent_tint
    } else if hovered {
        pal.hover
    } else {
        pal.card_bg
    };
    let border = if open || hovered {
        pal.accent
    } else {
        pal.card_border
    };
    let caret_col = if open {
        if pal.theme == theme::AppTheme::HighContrast { pal.text } else { pal.accent }
    } else if hovered {
        pal.text
    } else {
        pal.text_weak
    };
    let r = tokens::radius::MD as f32;
    painter.rect_filled(btn, r, fill);
    painter.rect_stroke(btn, r, Stroke::new(1.0_f32, border), egui::StrokeKind::Inside);
    let c = btn.center();
    painter.add(egui::Shape::line(
        vec![
            c + Vec2::new(-3.2, -1.2),
            c + Vec2::new(0.0, 2.0),
            c + Vec2::new(3.2, -1.2),
        ],
        Stroke::new(1.3_f32, caret_col),
    ));
}

fn grid_editor_size_cache_id() -> egui::Id {
    egui::Id::new("grid_editor_measured_size_cache")
}

#[derive(Clone)]
struct GridEditorSizeCache {
    buf: String,
    rich_fp: u64,
    font_size_bits: u32,
    font_family_fp: u64,
    sw_bits: u32,
    sh_bits: u32,
    max_avail_w_bits: u32,
    multiline: bool,
    wrap_to_cell: bool,
    font_scale_bits: u32,
    fonts_gen: u64,
    style_fp: u64,
    size: (f32, f32),
}

fn editor_rich_and_style_fp(
    has_rich: bool,
    ed: Option<&EditState>,
    font: &FontId,
    cell_st: Option<&sheetcore::style::CellStyle>,
) -> (u64, u64, u64) {
    use std::hash::{Hash, Hasher};
    let mut fh = std::collections::hash_map::DefaultHasher::new();
    match &font.family {
        egui::FontFamily::Proportional => 0u8.hash(&mut fh),
        egui::FontFamily::Monospace => 1u8.hash(&mut fh),
        egui::FontFamily::Name(n) => {
            2u8.hash(&mut fh);
            n.hash(&mut fh);
        }
    }
    let font_family_fp = fh.finish();
    if !has_rich {
        return (0, font_family_fp, 0);
    }
    let mut rh = std::collections::hash_map::DefaultHasher::new();
    if let Some(ed) = ed {
        if let Some(runs) = ed.rich.borrow().as_deref() {
            runs.len().hash(&mut rh);
            for r in runs {
                r.text.hash(&mut rh);
                r.bold.hash(&mut rh);
                r.italic.hash(&mut rh);
                r.underline.hash(&mut rh);
                r.strikethrough.hash(&mut rh);
                r.size.map(f32::to_bits).hash(&mut rh);
                r.font.hash(&mut rh);
                r.color.hash(&mut rh);
                r.vert_align.hash(&mut rh);
            }
        }
    }
    let rich_fp = rh.finish();
    let mut sh = std::collections::hash_map::DefaultHasher::new();
    if let Some(st) = cell_st {
        st.bold.hash(&mut sh);
        st.italic.hash(&mut sh);
        st.size.to_bits().hash(&mut sh);
        st.font.hash(&mut sh);
        st.color.hash(&mut sh);
    }
    (rich_fp, font_family_fp, sh.finish())
}

pub(super) fn clear_grid_editor_rect(ctx: &egui::Context) {
    ctx.data_mut(|d| {
        d.insert_temp(grid_editor_rect_cache_id(), None::<GridEditorRectCache>);
        d.insert_temp(grid_editor_size_cache_id(), None::<GridEditorSizeCache>);
    });
}

impl SheetApp {
    /// 返回当前格内浮层编辑器的真实命中矩形（预估几何与最近一帧实际渲染外框取并集），
    /// 供引用手柄、公式拖选、按下拾取与悬停光标统一屏蔽输入框下方穿透。
    pub(super) fn grid_editor_hit_rect(
        &self,
        ctx: &egui::Context,
        surface: &GridSurface<'_, '_>,
        active: (f32, f32, f32, f32),
    ) -> Option<Rect> {
        if surface.readonly || !(self.is_on_edit_origin() || !self.app.show_formula_bar) {
            return None;
        }
        let ed = self.editing.as_ref().filter(|ed| ed.spot == EditSpot::Grid)?;
        let (sx, sy, sw, sh) = active;
        let (predicted, _, _) = self.grid_editor_rect(
            ctx,
            &ed.buf,
            sx,
            sy,
            sw,
            sh,
            surface.view.rect.right(),
            false,
        );
        let cell = self
            .editor.edit_sel
            .filter(|_| self.is_on_edit_origin())
            .unwrap_or(self.sel);
        let scroll_bits = (self.doc.view.scroll.x.to_bits(), self.doc.view.scroll.y.to_bits());
        let cur_pass = ctx.cumulative_pass_nr();
        let cached = ctx
            .data(|d| {
                d.get_temp::<Option<GridEditorRectCache>>(grid_editor_rect_cache_id())
                    .flatten()
            })
            .filter(|c| {
                (c.pass == cur_pass || c.pass + 1 == cur_pass)
                    && c.doc_uid == self.doc_uid
                    && c.sheet_idx == self.sheet_idx
                    && c.cell == cell
                    && c.scroll_bits == scroll_bits
            })
            .map(|c| c.rect);
        Some(match cached {
            Some(r) => predicted.union(r),
            None => predicted,
        })
    }

    pub(super) fn draw_cell_editor(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, surface: &GridSurface, active: (f32, f32, f32, f32)) -> bool {
        let origin = surface.view.rect.min;
        let avail = surface.view.rect.size();
        let readonly = surface.readonly;
        let (sx, sy, sw, sh) = active;
        // 编辑框（只读面板不画）。缓冲的唯一所有者是 self.editing：这里借用它画
        // TextEdit，不再 take 出去；提交/取消统一走 commit_edit / cancel_edit。
        // 在编辑栏里编辑时不画格内编辑框（Excel 同款，也避免两个 TextEdit 抢焦点）。
        if !readonly
            && (self.is_on_edit_origin() || !self.app.show_formula_bar)
            && self.editing.as_ref().is_some_and(|ed| ed.spot == EditSpot::Grid)
        {
            self.ensure_recent_fns();
            let gid = egui::Id::new("grid_edit");
            let ime_active = self.editing.as_mut().is_some_and(|ed| ed.guard_ime_keys(ctx));
            // 公式补全和方向键提交早于 TextEdit；菜单或功能区字体下拉/格式弹窗打开时先把按键留给它们。
            let menu_was_open = ui_kit::text_edit_context_menu_open(ctx, gid);
            let chrome_owns_keys = self.inline_chrome_owns_keyboard(ctx) || self.chrome.dialog_modal;
            let editor_keys = !ime_active && !menu_was_open && !chrome_owns_keys;
            let on_origin = self.is_on_edit_origin();
            let editor_cell = self.editor.edit_sel.filter(|_| on_origin).unwrap_or(self.sel);
            let prediction_has_focus = self.editing.as_ref().is_some_and(|ed| ed.focus_requested)
                || ctx.memory(|m| m.has_focus(gid))
                || ctx.input(|i| {
                    (i.pointer.any_down() || i.pointer.any_released())
                        .then(|| i.pointer.interact_pos()).flatten()
                }).is_some_and(|pos| prediction_popup::pointer_over(ctx, pos));
            let prediction_enabled = self.app.prefs.autocomplete && on_origin && prediction_has_focus
                && !menu_was_open && !chrome_owns_keys && !self.chrome.palette_open
                && !self.chrome.keytips && !self.chrome.file_menu_open && self.chrome.ribbon_popup.is_none()
                && self.interaction.ctx_menu.is_none() && !ctx.memory(|m| m.any_popup_open())
                && ctx.input(|i| i.focused);
            let painted_choice = if prediction_enabled && editor_keys && ctx.input(|i|
                [Key::Enter, Key::Tab, Key::ArrowUp, Key::ArrowDown, Key::ArrowLeft, Key::ArrowRight]
                    .into_iter().any(|key| i.key_pressed(key)))
            {
                self.editing.as_ref().and_then(prediction_popup::current_choice).cloned()
            } else {
                None
            };
            // Revalidate the previous frame's visible choices before routing a key to them.
            if let Some(ed) = self.editing.as_mut().filter(|e| !e.prediction.items.is_empty()) {
                if prediction_popup::can_suggest(ed, prediction_enabled) {
                    ed.refresh_prediction(self.wb.sheet(self.sheet_idx), editor_cell);
                } else {
                    ed.clear_prediction();
                }
            }
            let (enter, f2_pressed) = ctx.input(|i| (
                crate::key_dispatch::press_modifiers(i, Key::Enter),
                editor_keys && i.key_pressed(Key::F2),
            ));
            let alt_enter = editor_keys && enter.is_some_and(|m| m.alt);
            // F2 在「输入 ↔ 编辑」子模式间切换（Excel 同款）；排除刚由 F2 进入编辑的首帧，防止同帧被翻转回输入模式。
            let just_started = self.editing.as_ref().is_some_and(|ed| ed.focus_requested);
            if f2_pressed && !just_started {
                if let Some(ed) = self.editing.as_mut() {
                    ed.mode = match ed.mode {
                        EditMode::Enter | EditMode::Point => EditMode::Edit,
                        EditMode::Edit => EditMode::Enter,
                    };
                }
            }
            if let Some(ed) = self.editing.as_mut() {
                ed.sync_help_dismissed();
            }
            // 编辑前先处理自动补全的键盘选择（按光标位置词法分析），避免 Enter/Tab/Esc 被 TextEdit 先吃掉
            let help0_key = self
                .editing
                .as_ref()
                .map(|ed| (ed.buf.clone(), ed.caret));
            let help0 = {
                let recent = self.recent_fns_slice();
                self.editing
                    .as_ref()
                    .and_then(|ed| formula_help_at_with_recent(&ed.buf, ed.caret, recent))
            };
            let show_suggestions0 = !self.editing.as_ref().is_some_and(|ed| ed.is_help_dismissed())
                && help0.as_ref().is_some_and(|h| !h.suggestions.is_empty());
            let mut pick = None;
            let mut help_dismissed_now = false;
            let tab_pressed_before_help = ctx.input(|i| i.key_pressed(Key::Tab));
            if show_suggestions0 && editor_keys {
                if let (Some(h), Some(ed)) = (&help0, self.editing.as_mut()) {
                    match crate::formula_edit::editor_help_keys(ctx, h, ed) {
                        FormulaHelpKeyOutcome::Accept(idx) => {
                            pick = Some(idx);
                        }
                        FormulaHelpKeyOutcome::Dismissed => {
                            ed.dismiss_help();
                            help_dismissed_now = true;
                        }
                        FormulaHelpKeyOutcome::Navigated | FormulaHelpKeyOutcome::None => {}
                    }
                }
            }
            let picked = pick.is_some();
            if let (Some(h), Some(idx)) = (&help0, pick) {
                self.apply_formula_help_pick_and_sync(ctx, gid, h, idx, true);
            }
            // 3.1：方向键模式分发（必须在 TextEdit 消费方向键之前拦截）：
            // - 仅当函数名候选列表非空且未被 Esc 收起时才把 ↑/↓ 交给函数补全；进入 `=SUM(|)` 后仅显示参数提示，方向键仍可选取单元格引用
            // - 公式处于 Point 模式，或处于 Enter（新输入）模式且光标在 `=` / 运算符 / `(` / `,` 后：方向键移动/扩选引用
            // - Edit（编辑已有内容）模式：方向键始终在公式/文本内移动光标，不误插引用
            // - Enter（输入）模式：方向键直接提交当前单元格并朝该方向移动
            let prediction_navigated = prediction_enabled && editor_keys && self.editing.as_mut()
                .is_some_and(|ed| prediction_popup::navigate(ctx, ed));
            let mut arrow_point = None;
            let mut arrow_commit: Option<(i32, i32)> = None;
            if !show_suggestions0 && !prediction_navigated && editor_keys {
                if let Some((dr, dc, shift, ctrl)) = ctx.input(crate::edit_input::arrow_press) {
                    if let Some(ed) = self.editing.as_ref() {
                        if ed.buf.starts_with('=')
                            && (ed.mode == EditMode::Point
                                || (ed.mode == EditMode::Enter
                                    && formula_expects_ref_at_caret(&ed.buf, ed.caret)))
                        {
                            arrow_point = Some((dr, dc, shift, ctrl));
                        } else if ed.mode == EditMode::Enter && !ctrl && !shift {
                            arrow_commit = Some((dr, dc));
                        }
                    }
                }
            }
            if let Some((dr, dc, shift, ctrl)) = arrow_point {
                self.step_formula_point_ref(dr, dc, shift, ctrl);
                ctx.input_mut(|i| {
                    i.events.retain(|e| {
                        !matches!(
                            e,
                            egui::Event::Key {
                                key: Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight,
                                ..
                            }
                        )
                    });
                });
            }
            if let Some((dr, dc)) = arrow_commit {
                if let Some(ed) = self.editing.as_mut() {
                    prediction_popup::accept_on_commit(ed, false, painted_choice.as_ref());
                }
                prediction_popup::clear_rect(ctx);
                self.commit_edit(Some((dr, dc)));
                if self.editing.is_none() {
                    clear_formula_help_rect(ctx);
                    clear_grid_editor_rect(ctx);
                    if ctx.memory(|m| m.has_focus(gid)) {
                        ctx.memory_mut(|m| m.surrender_focus(gid));
                    }
                    ui_kit::reset_text_edit_ime_state(ctx, gid);
                    ctx.request_discard("grid_edit_arrow_commit");
                } else {
                    ctx.request_discard("grid_edit_dv_error");
                }
                return true;
            }
            // 在 TextEdit 绘制前始终先同步光标/选区/焦点覆盖（修复点击补全、F4、点选引用后下一帧首键位置错乱或丢焦）
            if !chrome_owns_keys
                && let Some(ed) = self.editing.as_mut()
            {
                if let Some((s, e)) = ed.selection_override.take() {
                    let len = ed.buf.chars().count();
                    let (s, e) = (s.min(len), e.min(len));
                    sync_text_edit_cursor(ctx, gid, (s, e));
                    ed.caret = e;
                    ed.text_selection = (s < e).then_some((s, e));
                } else if let Some(init_pos) = ed.caret_override.take() {
                    let clamped = init_pos.min(ed.buf.chars().count());
                    sync_text_edit_cursor(ctx, gid, (clamped, clamped));
                    ed.caret = clamped;
                    ed.text_selection = None;
                }
                if ed.focus_requested {
                    ensure_editor_focus_locked(ctx, gid);
                }
            }
            EditState::strip_ime_enabled_on_first_focus(ctx, gid);
            // 公式智能输入预处理：自动配对 `(` / `"`、覆盖跳过 `)` / `"`、成对退格删除 `(|)` / `"|"`
            let mut clear_pick = picked;
            let mut clear_pick_interaction = false;
            let smart = if !picked && editor_keys {
                if let Some(ed) = self.editing.as_mut() {
                    if ed.buf.starts_with('=') && ctx.memory(|m| m.has_focus(gid)) {
                        intercept_formula_smart_edit(ctx, gid, ed, ime_active)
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
                if let Some(ed) = self.editing.as_mut() {
                    if ed.mode == EditMode::Point {
                        ed.mode = EditMode::Enter;
                    }
                    if smart.buf_changed {
                        ed.help_dismissed_at = None;
                    }
                    if let Some(pos) = ed.caret_override.take() {
                        let clamped = pos.min(ed.buf.chars().count());
                        sync_text_edit_cursor(ctx, gid, (clamped, clamped));
                        ed.caret = clamped;
                    }
                }
            }
            let (rect, edit_font, multiline) = {
                let ed = self.editing.as_ref().unwrap();
                self.grid_editor_rect(
                    ctx,
                    &ed.buf,
                    sx,
                    sy,
                    sw,
                    sh,
                    origin.x + avail.x,
                    alt_enter,
                )
            };
            let prev_formula_refs = self.editing.as_ref().and_then(|e| {
                e.buf.starts_with('=').then(|| ref_byte_spans(&e.buf))
            });
            let max_avail_w = (origin.x + avail.x - sx - 2.0).max(sw);
            let mut act = EditAct::Keep;
            let ac_sheet_idx = self.sheet_idx;
            let editor_doc_uid = self.doc_uid;
            let editor_scroll = self.doc.view.scroll;
            let (cell_st, cell_halign, cell_valign, cell_is_num, cell_is_bool) = {
                let sh_ref = self.wb.sheet(ac_sheet_idx);
                let cst = self.wb.styles.for_display(sh_ref.style_of(editor_cell.0, editor_cell.1)).clone();
                let val = sh_ref.get(editor_cell.0, editor_cell.1);
                let is_num = val.as_deref().is_some_and(|c| matches!(c.value, Value::Number(_)));
                let is_bool = val.as_deref().is_some_and(|c| matches!(c.value, Value::Bool(_)));
                let ha = cst.halign;
                let va = cst.valign;
                (cst, ha, va, is_num, is_bool)
            };
            let edit_font_scale = self.interaction.paint_scale * self.doc.view.zoom;
            let mut rendered_editor_rect = rect;
            let pal = self.effective_grid_palette();
            let canvas_pal = pal.canvas_ui_palette();
            let editor_normal_color = super::resolve_cell_text_color(
                cell_st.color,
                false,
                cell_st.color != [0, 0, 0],
                false,
                Some(pal.grid_bg),
                pal,
            );
            if let Some(ed) = self.editing.as_mut() {
                // 精致的 Excel/WPS 浮层细胞格：柔和阴影 + 主题网格底 + 0px 锐角 2px 主题内描边
                let shadow = ui_kit::card_shadow(canvas_pal, 6, 2);
                if shadow != egui::epaint::Shadow::NONE {
                    ui.painter().add(shadow.as_shape(rect, egui::CornerRadius::ZERO));
                }
                ui.painter().rect_filled(rect, 0.0, pal.grid_bg);
                let border_color = if ed.dv_error.is_some() {
                    canvas_pal.err_fg
                } else {
                    canvas_pal.accent
                };
                ui.painter().rect_stroke(
                    rect,
                    0.0,
                    Stroke::new(2.0_f32, border_color),
                    egui::StrokeKind::Inside,
                );
                // 浮层编辑框内框（不含 2px 外描边）注册在网格底板之上、TextEdit 之下：
                // 点击编辑框内任意白底留白区都由编辑框自身吸收，绝不穿透到底层单元格，同时不阻断外边框拖动提交普通编辑。
                let bg_resp = ui.interact(rect.shrink(2.0), gid.with("bg"), Sense::click_and_drag());
                let v_pad = if rect.height() <= edit_font.size + 4.0 { 1.0 } else { 1.5 };
                let text_rect = Rect::from_min_max(
                    egui::pos2(rect.left() + 5.5, rect.top() + v_pad),
                    egui::pos2(rect.right() - 4.0, rect.bottom() - v_pad),
                );
                let edit_halign = if ed.buf.starts_with('=') {
                    egui::Align::Min
                } else {
                    match cell_halign {
                        2 => egui::Align::Center,
                        3 => egui::Align::Max,
                        0 if cell_is_num => egui::Align::Max,
                        0 if cell_is_bool => egui::Align::Center,
                        _ => egui::Align::Min,
                    }
                };
                let edit_valign = match cell_valign {
                    1 => egui::Align::Min,
                    3 => egui::Align::Max,
                    _ => egui::Align::Center,
                };
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(text_rect)
                        .layout(egui::Layout::left_to_right(edit_valign)),
                );
                if debug_flags::formula_log() {
                    if let Some(st) = egui::TextEdit::load_state(ctx, gid) {
                        eprintln!("[formula] loaded cursor={:?} buf={:?}", st.cursor.char_range(), ed.buf);
                    } else {
                        eprintln!("[formula] loaded no state buf={:?}", ed.buf);
                    }
                }
                let layout_caret = egui::TextEdit::load_state(ctx, gid)
                    .and_then(|st| st.cursor.char_range())
                    .map(|r| r.primary.index)
                    .unwrap_or(ed.caret)
                    .min(ed.buf.chars().count());
                let layouter_font = edit_font.clone();
                let ed_cache_galley = std::rc::Rc::clone(&ed.cached_galley);
                let normal_color = editor_normal_color;
                let color_key = normal_color.to_array();
                let ppp_bits = ctx.pixels_per_point().to_bits();
                let fonts_gen = system_fonts::generation();
                let font_atlas = grid_render_cache::FontAtlasId::current(ctx);
                let prev_caret = ed.caret;
                let mut layouter = |ui: &egui::Ui, text: &str, wrap_width: f32| {
                    let f_bits = layouter_font.size.to_bits();
                    let w_bits = wrap_width.to_bits();
                    let caret_key = text.starts_with('=').then_some(layout_caret);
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
                        layouter_font.clone(),
                        &cell_st,
                        edit_font_scale,
                        normal_color,
                        Some(pal.grid_bg),
                        canvas_pal,
                    );
                    job.wrap.max_width = wrap_width;
                    if multiline && wrap_width.is_finite() {
                        job.halign = edit_halign;
                    }
                    let g = ui.fonts(|f| f.layout_job(job));
                    *ed_cache_galley.borrow_mut() = Some(crate::CachedEditGalley {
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
                    &cell_st,
                    &mut ed.typing_style,
                    &mut ed.rich_format_changed,
                );
                let out = ui_kit::EditField::new(gid)
                    .multiline(multiline)
                    .output(&mut child, &mut buffer, Some(&mut layouter), |edit| {
                        let edit = edit.frame(false)
                            .margin(egui::Margin::ZERO)
                            .horizontal_align(edit_halign)
                            .vertical_align(edit_valign)
                            .desired_width(text_rect.width());
                        if multiline {
                            edit.desired_rows(1).return_key(Some(egui::KeyboardShortcut::new(
                                egui::Modifiers::ALT, Key::Enter,
                            )))
                        } else {
                            edit
                        }
                    });
                rendered_editor_rect = rect.union(out.response.rect.expand2(Vec2::new(4.0, 2.0)));
                if !chrome_owns_keys {
                    ed.selection_format_ui(ctx, &out.response, &cell_st);
                } else {
                    ed.selection_format_rect = None;
                }
                let bg_pressed = bg_resp.is_pointer_button_down_on()
                    && ctx.input(|i| i.pointer.primary_pressed());
                let bg_interacted = bg_pressed || bg_resp.clicked();
                let text_interacted = out.response.clicked()
                    || out.response.drag_started()
                    || (out.response.is_pointer_button_down_on()
                        && ctx.input(|i| i.pointer.primary_pressed()));
                if bg_resp.hovered() && ctx.output(|o| o.cursor_icon) == egui::CursorIcon::Default {
                    ctx.set_cursor_icon(egui::CursorIcon::Text);
                }
                if !chrome_owns_keys && (ed.focus_requested || picked) {
                    ensure_editor_focus_locked(ctx, gid);
                    // 若在首次获焦后立刻按 Tab 补全（egui 首帧尚未锁定 focus_lock_filter），
                    // 保留 focus_requested=true 让下一帧在 TextEdit 前夺回可能被 give_to_next 顺带带走的焦点。
                    ed.focus_requested = picked && tab_pressed_before_help;
                }
                if bg_interacted {
                    clear_pick_interaction = true;
                    ed.mode = EditMode::Edit;
                    ed.typing_style = None;
                    if let Some(p) = ctx.input(|i| {
                        i.pointer
                            .press_origin()
                            .or_else(|| i.pointer.interact_pos())
                    }) {
                        let idx = out
                            .galley
                            .cursor_from_pos(p - out.galley_pos)
                            .ccursor
                            .index
                            .min(ed.buf.chars().count());
                        sync_text_edit_cursor(ctx, gid, (idx, idx));
                        ed.caret = idx;
                        ed.text_selection = None;
                        ed.caret_override = None;
                        ed.selection_override = None;
                    }
                    ensure_editor_focus_locked(ctx, gid);
                } else if text_interacted {
                    clear_pick_interaction = true;
                    ed.mode = EditMode::Edit;
                }
                // 锁定单行/多行单元格编辑器的 Tab/方向键/Esc 焦点，防止 egui 在 ↑↓ 选引用或 Tab 补全时把键盘焦点移走！
                if !chrome_owns_keys && (out.response.has_focus() || ctx.memory(|m| m.has_focus(gid))) {
                    ctx.memory_mut(|m| {
                        m.set_focus_lock_filter(gid, FORMULA_EDIT_LOCK_FILTER);
                    });
                }
                if picked {
                    let target = ed.caret_override.take().unwrap_or(ed.caret).min(ed.buf.chars().count());
                    sync_text_edit_cursor(ctx, gid, (target, target));
                    ed.caret = target;
                    ed.text_selection = None;
                    ed.typing_style = None;
                    clear_pick = true;
                    if debug_flags::formula_log() {
                        eprintln!("[formula] caret set id={:?} caret={} out_id={:?}", gid, target, out.response.id);
                    }
                } else if !chrome_owns_keys && let Some((s, e)) = ed.selection_override.take() {
                    let len = ed.buf.chars().count();
                    let (s, e) = (s.min(len), e.min(len));
                    sync_text_edit_cursor(ctx, gid, (s, e));
                    ed.caret = e;
                    ed.text_selection = (s < e).then_some((s, e));
                } else if !chrome_owns_keys && let Some(pos) = ed.caret_override.take() {
                    let target = pos.min(ed.buf.chars().count());
                    sync_text_edit_cursor(ctx, gid, (target, target));
                    ed.caret = target;
                    ed.text_selection = None;
                } else if !bg_interacted && !chrome_owns_keys {
                    // 右键菜单在 TextEdit.show 后恢复选区或移动光标，输出快照仍是操作前的范围。
                    let cursor = if menu_was_open || out.response.secondary_clicked() {
                        egui::TextEdit::load_state(ctx, gid)
                            .and_then(|st| st.cursor.char_range())
                            .map(|r| (r.primary.index, r.secondary.index))
                    } else {
                        out.cursor_range.map(|r| (r.primary.ccursor.index, r.secondary.ccursor.index))
                    };
                    if let Some((caret, anchor)) = cursor {
                        ed.caret = caret;
                        let (lo, hi) = (caret.min(anchor), caret.max(anchor));
                        ed.text_selection = (lo < hi).then_some((lo, hi));
                        if !out.response.changed() && (ed.caret != prev_caret || ed.text_selection.is_some()) {
                            ed.typing_style = None;
                        }
                    }
                }
                // 仅当公式括号配对高亮随光标实际发生变化时才同帧重排，避免每次打字无条件触发双帧 VSync 重绘风暴
                if ed.buf.starts_with('=')
                    && ed.caret != layout_caret
                    && analyze_formula_parens(&ed.buf, layout_caret)
                        != analyze_formula_parens(&ed.buf, ed.caret)
                {
                    ctx.request_discard("formula_paren_highlight");
                }
                ed.sync_help_dismissed();
                // 用户输入新运算符或非方向字符时退出旧 pick_span，以便后续再次按方向键选取新引用
                if out.response.changed() {
                    ed.note_editor_text_change(ctx, menu_was_open);
                    // Empty Preedit also changes TextEdit. Only an actual
                    // menu edit may bypass the normal input event checks.
                    if menu_was_open {
                        ed.preedit_only = false;
                    }
                    clear_pick = true;
                    ed.help_dismissed_at = None;
                    ed.dv_error = None;
                    if ed.mode == EditMode::Point {
                        ed.mode = EditMode::Enter;
                    }
                    // 菜单剪切/粘贴可能晚于排版，不能把旧宽度缓存到新文本。仅动作帧重排一次。
                    if menu_was_open && out.galley.text() != ed.buf {
                        ed.cached_max_line_w.borrow_mut().take();
                        ctx.data_mut(|d| {
                            d.insert_temp(grid_editor_size_cache_id(), None::<GridEditorSizeCache>)
                        });
                        ctx.request_discard("grid_edit_menu");
                    } else if !multiline && !ed.buf.contains('\n') {
                        // 普通单行键入复用最新 galley，宽度不足时当帧扩框。
                        let measured_w = out.galley.size().x;
                        *ed.cached_max_line_w.borrow_mut() =
                            Some((ed.buf.clone(), edit_font.size.to_bits(), measured_w));
                        let want_w = (measured_w + 16.0).max(sw).min(max_avail_w);
                        if want_w > rect.width() + 0.5 {
                            ctx.request_discard("grid_edit_grow");
                        }
                    } else if !multiline && ed.buf.contains('\n') {
                        ctx.request_discard("grid_edit_multiline");
                    } else if multiline && out.galley.size().y + 6.0 > rect.height() + 0.5 {
                        ctx.request_discard("grid_edit_grow_h");
                    }
                    // 公式引用集合发生变化时同帧刷新网格彩色引用框（grid/mod.rs 在编辑器前绘制）
                    if ed.buf.starts_with('=') {
                        let new_refs = ref_byte_spans(&ed.buf);
                        if prev_formula_refs.as_ref() != Some(&new_refs) {
                            ctx.request_discard("formula_refs_sync");
                        }
                    } else if prev_formula_refs.is_some() {
                        ctx.request_discard("formula_refs_clear");
                    }
                }
                // Direct typing seeds the buffer before TextEdit sees it. F2 on an existing
                // value stays quiet until the user changes that value.
                if prediction_popup::can_suggest(ed, prediction_enabled) {
                    if ed.mode == EditMode::Enter || ed.prediction.active() || out.response.changed() {
                        ed.refresh_prediction(self.wb.sheet(ac_sheet_idx), editor_cell);
                        if ctx.input(|i| i.key_pressed(Key::Backspace) || i.key_pressed(Key::Delete)) {
                            ed.autocomplete_suffix = None;
                        }
                    }
                } else {
                    ed.clear_prediction();
                }
                // 绘制记忆式键入的虚显后缀
                if let Some(sfx) = ed.autocomplete_suffix.as_deref() {
                    if !sfx.is_empty() && !multiline {
                        let base_w = out.galley.size().x;
                        let gx = out.galley_pos.x + base_w + 1.0;
                        if gx < text_rect.right() - 4.0 {
                            let sfx_g = ui.painter().layout_no_wrap(
                                sfx.to_string(),
                                edit_font.clone(),
                                pal.text_muted,
                            );
                            let gclip = Rect::from_min_max(
                                egui::pos2(gx, text_rect.top()),
                                egui::pos2(text_rect.right(), text_rect.bottom()),
                            );
                            ui.painter().with_clip_rect(gclip).galley(
                                egui::pos2(gx, out.galley_pos.y),
                                sfx_g,
                                pal.text_muted,
                            );
                        }
                    }
                }
                if ed.preedit_only && !ed.ime_composing {
                    // This editor opened on Preedit alone. Cancelling the
                    // candidate must never write an empty string over a cell.
                    act = EditAct::Cancel;
                } else if alt_enter {
                    // 多行 TextEdit 已按光标插入；这里只阻止同一帧被当成提交
                    ed.alt_frame = ctx.cumulative_pass_nr();
                    if !multiline {
                        ctx.request_discard("grid_edit_alt_enter");
                    }
                } else if editor_keys && !picked && let Some(mods) = ctx.input(|i| crate::key_dispatch::press_modifiers(i, Key::Enter)) {
                    let shift = mods.shift;
                    let ctrl = crate::key_dispatch::KeyFrameSnapshot::has_ctrl(mods);
                    if !ctrl && !out.response.changed() {
                        prediction_popup::accept_on_commit(ed, !shift, painted_choice.as_ref());
                    }
                    if ctrl && shift {
                        // Ctrl+Shift+Enter：实时登记数组公式
                        self.editor.cse_pending = true;
                        act = EditAct::Commit(None);
                    } else if ctrl {
                        // Ctrl+Enter：填满所有选中区域并保持选区不变
                        act = EditAct::CommitFillSelection;
                    } else {
                        act = EditAct::Commit(Some((if shift { -1 } else { 1 }, 0)));
                    }
                } else if editor_keys && !help_dismissed_now && ctx.input(|i| i.key_pressed(Key::Escape)) {
                    act = EditAct::Cancel;
                } else if editor_keys && !picked
                    && let Some(mods) = ctx.input(|i| crate::key_dispatch::press_modifiers(i, Key::Tab))
                    && !crate::key_dispatch::KeyFrameSnapshot::has_ctrl(mods)
                {
                    let shift = mods.shift;
                    if !out.response.changed() {
                        prediction_popup::accept_on_commit(ed, !shift, painted_choice.as_ref());
                    }
                    act = EditAct::Commit(Some((0, if shift { -1 } else { 1 })));
                }
            }
            if matches!(act, EditAct::Keep)
                && let Some(ed) = self.editing.as_mut().filter(|e| !e.prediction.items.is_empty())
            {
                if let Some(index) = prediction_popup::show(ctx, rendered_editor_rect, ed, prediction_navigated)
                    && editor_keys
                {
                    ed.accept_prediction(index);
                    prediction_popup::clear_rect(ctx);
                    act = EditAct::Commit(None);
                }
            } else {
                prediction_popup::clear_rect(ctx);
            }
            if clear_pick {
                self.clear_formula_pick_state();
            } else if clear_pick_interaction {
                self.clear_formula_pick_interaction();
            }
            match act {
                EditAct::Keep => {
                    record_grid_editor_rect(
                        ctx,
                        editor_doc_uid,
                        ac_sheet_idx,
                        editor_cell,
                        editor_scroll,
                        rendered_editor_rect,
                    );
                }
                EditAct::Commit(adv) => {
                    self.commit_edit(adv);
                    if self.editing.is_none() {
                        clear_formula_help_rect(ctx);
                        clear_grid_editor_rect(ctx);
                        if ctx.memory(|m| m.has_focus(gid)) {
                            ctx.memory_mut(|m| m.surrender_focus(gid));
                        }
                        ui_kit::reset_text_edit_ime_state(ctx, gid);
                        ctx.request_discard("grid_edit_commit");
                    } else {
                        ctx.request_discard("grid_edit_dv_error");
                    }
                }
                EditAct::CommitFillSelection => {
                    self.commit_edit_fill_selection();
                    if self.editing.is_none() {
                        clear_formula_help_rect(ctx);
                        clear_grid_editor_rect(ctx);
                        if ctx.memory(|m| m.has_focus(gid)) {
                            ctx.memory_mut(|m| m.surrender_focus(gid));
                        }
                        ui_kit::reset_text_edit_ime_state(ctx, gid);
                        ctx.request_discard("grid_edit_commit_fill");
                    } else {
                        ctx.request_discard("grid_edit_dv_error");
                    }
                }
                EditAct::Cancel => {
                    self.cancel_edit();
                    clear_formula_help_rect(ctx);
                    clear_grid_editor_rect(ctx);
                    if ctx.memory(|m| m.has_focus(gid)) {
                        ctx.memory_mut(|m| m.surrender_focus(gid));
                    }
                    ui_kit::reset_text_edit_ime_state(ctx, gid);
                    ctx.request_discard("grid_edit_cancel");
                }
            }
            let mut drew_formula_help = false;
            if self.editing.as_ref().is_some_and(|ed| ed.spot == EditSpot::Grid) {
                let help_unchanged = self
                    .editing
                    .as_ref()
                    .zip(help0_key.as_ref())
                    .is_some_and(|(ed, (b, c))| ed.caret == *c && ed.buf == *b);
                let help_now = if help_unchanged {
                    help0
                } else {
                    let recent = self.recent_fns_slice();
                    self.editing
                        .as_ref()
                        .and_then(|ed| formula_help_at_with_recent(&ed.buf, ed.caret, recent))
                };
                if let Some(h) = help_now {
                    let help_closed = self.editing.as_ref().is_some_and(|ed| ed.help_closed);
                    let show_suggestions =
                        !self.editing.as_ref().is_some_and(|ed| ed.is_help_dismissed())
                            && !h.suggestions.is_empty();
                    if !help_closed && (show_suggestions || h.signature.is_some()) {
                        let (selected, pinned_pos) = self
                            .editing
                            .as_ref()
                            .map(|ed| (ed.complete_idx, ed.help_pos))
                            .unwrap_or((0, None));
                        let action = draw_formula_help(
                            ctx,
                            rect,
                            &h,
                            selected,
                            show_suggestions,
                            pinned_pos,
                        );
                        drew_formula_help = !action.closed;
                        if let Some(pos) = action.moved_pos {
                            if let Some(ed) = self.editing.as_mut() {
                                ed.help_pos = Some(pos);
                            }
                        }
                        if action.closed {
                            if let Some(ed) = self.editing.as_mut() {
                                ed.close_help();
                                ed.focus_requested = true;
                            }
                            ensure_editor_focus_locked(ctx, gid);
                        } else if let Some(idx) = action.picked {
                            self.apply_formula_help_pick_and_sync(ctx, gid, &h, idx, false);
                        } else if let Some(arg_idx) = action.clicked_arg {
                            self.select_formula_help_arg(ctx, gid, arg_idx);
                        } else if action.interacted
                            && ctx.input(|i| {
                                i.pointer.any_down()
                                    || i.pointer.any_released()
                                    || i.raw_scroll_delta.length_sq() > 0.0
                            })
                        {
                            if let Some(ed) = self.editing.as_mut() {
                                ed.focus_requested = true;
                            }
                            ensure_editor_focus_locked(ctx, gid);
                        }
                    }
                }
            }
            if !drew_formula_help {
                clear_formula_help_rect(ctx);
            }
            // 双击推荐函数（尤其 0 参函数或下方行）时，第二次点击落入 post-pick 宽限区：
            // 网格已拦截穿透，这里同步保住格内编辑器焦点，防止第二次点击使 grid_edit 失焦。
            let absorbed_pos = ctx.input(|i| {
                (i.pointer.any_down() || i.pointer.any_released())
                    .then(|| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()))
                    .flatten()
            });
            let pointer_absorbed_by_help = self
                .editing
                .as_ref()
                .is_some_and(|ed| ed.spot == EditSpot::Grid)
                && absorbed_pos.is_some_and(|p| pointer_over_formula_help(ctx, p));
            if pointer_absorbed_by_help {
                if let Some(ed) = self.editing.as_mut() {
                    ed.focus_requested = true;
                }
                ensure_editor_focus_locked(ctx, gid);
            }
            // Tab/方向键/Esc 收起弹窗后（特别是 draw_formula_help 内组件可能接走 egui 的 give_to_next），
            // 在弹窗绘制完毕后立即把键盘焦点与按键锁归位到 grid_edit。
            if (picked || arrow_point.is_some() || help_dismissed_now)
                && self.editing.as_ref().is_some_and(|ed| ed.spot == EditSpot::Grid)
            {
                ensure_editor_focus_locked(ctx, gid);
            }
        } else {
            if !readonly {
                prediction_popup::clear_rect(ctx);
            }
            clear_grid_editor_rect(ctx);
            if self.editing.is_none() {
                clear_formula_help_rect(ctx);
            }
            if self.editing.as_ref().is_none_or(|ed| ed.spot != EditSpot::Grid) {
                ui_kit::reset_text_edit_ime_state(ctx, egui::Id::new("grid_edit"));
            }
            if !readonly
                && self.editing.is_none()
                && !self.chrome.dialog_modal
                && !self.app.backstage
                && !ctx.wants_keyboard_input()
            {
                // 保持系统输入法上下文持续跟随当前选中单元格，彻底消除回车切换下一格时微软拼音/搜狗输入法反复断连重挂造成的吞首字母与延迟！
                let ime_rect = Rect::from_min_size(
                    egui::pos2(sx, sy),
                    Vec2::new(sw.max(24.0), sh.max(18.0)),
                );
                ctx.output_mut(|o| {
                    if o.ime.is_none() {
                        o.ime = Some(egui::output::IMEOutput {
                            rect: ime_rect,
                            cursor_rect: ime_rect,
                        });
                    }
                });
            }
        }
        false
    }

    pub(super) fn dv_arrow_rect(&self, sel_box: Rect, clip: Rect) -> Option<Rect> {
        let sheet = self.wb.sheet(self.sheet_idx);
        let dv = sheetcore::dv::find(&sheet.dv, self.sel.0, self.sel.1)?;
        if dv.kind == sheetcore::dv::DvKind::List && dv.show_dropdown {
            outside_dropdown_button_rect(sel_box, clip)
        } else {
            None
        }
    }

    pub(super) fn draw_validation_list(
        &mut self,
        ctx: &egui::Context,
        surface: &GridSurface,
        active: (f32, f32, f32, f32),
        painter_was_active: bool,
        dumping: bool,
        dump: &mut Vec<String>,
    ) {
        let view = surface.view;
        let resp = surface.response;
        let painter = surface.painter;
        let readonly = surface.readonly;
        let (sx, sy, sw, sh) = active;
        let sel_box = Rect::from_min_size(egui::pos2(sx, sy), Vec2::new(sw, sh));
        let grid_clip = Rect::from_min_max(
            egui::pos2(view.rect.min.x + view.header.x, view.rect.min.y + view.header.y),
            resp.rect.max,
        )
        .intersect(painter.clip_rect());
        // 序列下拉：选中格有 list 验证时在单元格右侧外缘绘制 Fluent 下拉触发按钮（走缓存 DvIndex 零克隆）
        let (has_list_dropdown, dump_list_count) = {
            let sheet = self.wb.sheet(self.sheet_idx);
            match self.dv_find_cached(sheet, self.sel.0, self.sel.1) {
                Some(dv) if dv.kind == sheetcore::dv::DvKind::List && dv.show_dropdown => {
                    let cnt = if dumping {
                        sheetcore::dv::list_items_wb(&self.wb, self.sheet_idx, dv, self.sel.0, self.sel.1)
                            .map(|v| v.len())
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    (true, cnt)
                }
                _ => (false, 0),
            }
        };
        let mut toggle_list = false;
        let arrow_allowed = !readonly
            && !self.chrome.dialog_modal
            && !self.chrome.palette_open
            && !self.chrome.file_menu_open
            && !painter_was_active
            && self.clipboard.format_painter.is_none();
        if has_list_dropdown
            && let Some(btn) = outside_dropdown_button_rect(sel_box, grid_clip)
        {
            let hovered = arrow_allowed && resp.hover_pos().is_some_and(|p| btn.contains(p));
            let open = self.interaction.dv_open == Some(self.sel);
            let btn_painter = painter.with_clip_rect(grid_clip);
            paint_outside_dropdown_button(
                &btn_painter,
                btn,
                hovered,
                open,
                self.effective_grid_palette().canvas_ui_palette(),
            );
            if dumping {
                dump.push(format!("dv-arrow ({},{}) at=({:.0},{:.0}) 选项数={}", self.sel.0, self.sel.1, btn.center().x, btn.center().y, dump_list_count));
            }
            if hovered {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if arrow_allowed && (resp.clicked() || resp.double_clicked()) {
                if let Some(pos) = resp.interact_pointer_pos() {
                    if btn.contains(pos) {
                        toggle_list = true;
                    }
                }
            }
        }
        let mut open_list = false;
        if toggle_list {
            if self.interaction.dv_open == Some(self.sel) {
                self.interaction.dv_open = None;
            } else {
                self.dv_open_for_selection();
                open_list = self.interaction.dv_open.is_some();
            }
        }

        let dv_track_id = egui::Id::new("dv_list_prev_hilite");
        let dv_height_id = egui::Id::new("dv_list_popup_height");
        // 序列下拉列表（同时支持序列验证和 Alt+↓ 同列快捷下拉）
        if let Some((dr, dc)) = self.interaction.dv_open {
            let active_dv = {
                let sheet = self.wb.sheet(self.sheet_idx);
                sheetcore::dv::find(&sheet.dv, dr, dc).cloned()
            };
            let multi_select = active_dv
                .as_ref()
                .is_some_and(|d| d.kind == sheetcore::dv::DvKind::List && d.multi_select);
            self.refresh_dv_source(dr, dc);
            let all_count = self.caches.dv_cache.len();
            if !self.caches.dv_cache.is_empty() {
                self.refresh_dv_filter();
                let pre_count = self.dv_item_count();
                let mut picked: Option<(usize, String)> = None;
                let mut close = false;
                let selection = if multi_select {
                    let disp = self.wb.display_cell(self.sheet_idx, dr, dc);
                    sheetcore::dv::selected_items(&disp)
                } else {
                    Vec::new()
                };
                let stale = if let Some(dv) = active_dv.as_ref().filter(|_| multi_select) {
                    !selection.is_empty()
                        && sheetcore::dv::cached_list_set_wb(&self.wb, self.sheet_idx, dv, dr, dc)
                            .is_some_and(|source| !sheetcore::dv::valid_selected_items(&selection, |s| source.contains(s)))
                } else {
                    false
                };
                let popup_w = view.x.axis.size(dc).clamp(200.0, 320.0);
                let row_h_est = 24.0_f32;
                let est_list_h = if pre_count == 0 {
                    22.0
                } else {
                    (pre_count as f32 * (row_h_est + 2.0)).min(260.0)
                };
                let est_hdr_h = if multi_select {
                    if stale && pre_count > 0 { 122.0 } else { 96.0 }
                } else if stale && pre_count > 0 {
                    92.0
                } else {
                    66.0
                };
                let height_key = (pre_count.min(12), (stale && pre_count > 0) || multi_select);
                let popup_h = ctx
                    .data(|d| d.get_temp::<Option<DvPopupHeightCache>>(dv_height_id).flatten())
                    .filter(|c| c.key == height_key)
                    .map(|c| c.height)
                    .unwrap_or(est_hdr_h + est_list_h);
                let screen = ctx.screen_rect().shrink(4.0);
                let cell_left = view.x.position(dc);
                let cell_top = view.y.position(dr);
                let cell_bottom = view.y.end_position(dr);
                let x = cell_left.clamp(screen.left(), (screen.right() - popup_w).max(screen.left()));
                let space_below = screen.bottom() - (cell_bottom + 2.0);
                let space_above = (cell_top - 2.0) - screen.top();
                let y = if space_below >= popup_h {
                    cell_bottom + 2.0
                } else if space_above >= popup_h || space_above > space_below {
                    (cell_top - 2.0 - popup_h).max(screen.top())
                } else {
                    (cell_bottom + 2.0).min((screen.bottom() - popup_h).max(screen.top()))
                };
                let pos = egui::pos2(x, y);

                let prev_track = ctx.data(|d| d.get_temp::<Option<DvHiliteTrack>>(dv_track_id).flatten());
                let mut hilite_changed = prev_track.as_ref().is_none_or(|t| {
                    t.cell != (dr, dc)
                        || t.hilite != self.interaction.dv_hilite
                        || t.query != self.interaction.dv_query
                });

                let mut replace_stale = false;
                let mut select_all_matched = false;
                let mut clear_multi = false;
                let pill_style = active_dv
                    .as_ref()
                    .is_some_and(|d| d.kind == sheetcore::dv::DvKind::List && d.pill_style);
                let allow_blank = active_dv.as_ref().is_none_or(|d| d.allow_blank);
                // 文本菜单是独立浮层，点击时可能位于序列面板外。要在绘制前记录，
                // 因为菜单执行剪切/粘贴后会在松开鼠标的同一帧关闭。
                let search_menu_was_open = ui_kit::text_edit_context_menu_open(ctx, dv_search_id());
                let had_search_focus = ctx.memory(|m| m.has_focus(dv_search_id()));
                let (esc_pre, down_pre, up_pre, enter_pre) =
                    if had_search_focus && !search_menu_was_open {
                        ctx.input(|i| {
                            let plain = !i.modifiers.any();
                            (
                                plain && i.key_pressed(egui::Key::Escape),
                                plain && i.key_pressed(egui::Key::ArrowDown),
                                plain && i.key_pressed(egui::Key::ArrowUp),
                                plain && i.key_pressed(egui::Key::Enter),
                            )
                        })
                    } else {
                        (false, false, false, false)
                    };
                let mut closed_by_esc = false;
                let popup = egui::Area::new(egui::Id::new("dv_list"))
                    .fixed_pos(pos)
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                            let pal = theme::palette();
                            ui.set_min_width(popup_w - 12.0);
                            ui.set_max_width(popup_w);
                            let has_query = !self.interaction.dv_query.is_empty();
                            let te = ui
                                .horizontal(|ui| {
                                    let edit_w = if has_query {
                                        (ui.available_width() - 26.0).max(100.0)
                                    } else {
                                        ui.available_width().max(120.0)
                                    };
                                    let resp = ui_kit::singleline_edit_with_id(
                                        ui,
                                        dv_search_id(),
                                        &mut self.interaction.dv_query,
                                        |edit| edit.desired_width(edit_w).hint_text("搜索序列项（支持模糊筛选）"),
                                    );
                                    if has_query
                                        && ui_kit::close_icon_button(ui, "清空搜索").clicked()
                                    {
                                        self.interaction.dv_query.clear();
                                        self.interaction.dv_hilite = 0;
                                        hilite_changed = true;
                                    }
                                    resp
                                })
                                .inner;
                            if open_list {
                                te.request_focus();
                            }
                            if te.changed() {
                                self.interaction.dv_hilite = 0;
                                hilite_changed = true;
                            }
                            self.refresh_dv_filter();
                            let count = self.dv_item_count();
                            // When the search TextEdit held focus, `handle_keys` yielded to the
                            // focused widget before reaching `dv_open`, and singleline `TextEdit`
                            // surrenders focus on Enter/Escape. Check the pre-recorded plain keys
                            // here AFTER `ui_kit::singleline_edit_with_id` has run its IME guard!
                            if had_search_focus
                                && (te.has_focus() || te.lost_focus())
                                && !ui_kit::text_edit_ime_busy(ctx, dv_search_id())
                                && !ui_kit::ime_event_in_frame(ctx)
                                && !search_menu_was_open
                            {
                                if esc_pre {
                                    ctx.input_mut(|i| {
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
                                    });
                                    close = true;
                                    closed_by_esc = true;
                                } else if count > 0 && down_pre {
                                    ctx.input_mut(|i| {
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown);
                                    });
                                    self.interaction.dv_hilite = (self.interaction.dv_hilite + 1) % count;
                                    hilite_changed = true;
                                } else if count > 0 && up_pre {
                                    ctx.input_mut(|i| {
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp);
                                    });
                                    self.interaction.dv_hilite = (self.interaction.dv_hilite + count - 1) % count;
                                    hilite_changed = true;
                                } else if count > 0 && enter_pre {
                                    ctx.input_mut(|i| {
                                        i.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
                                    });
                                    let idx = self.interaction.dv_hilite.min(count - 1);
                                    picked = Some((idx, self.dv_item_at(idx).clone()));
                                    if multi_select {
                                        te.request_focus();
                                    }
                                }
                            }
                            // Lock Escape and vertical arrows onto `dv_search_id` while it owns
                            // focus (and no context menu is active) so egui's `Focus::begin_pass`
                            // does not drop focus on IME Escape or Tab-cycle away on ↑/↓!
                            if !close
                                && !search_menu_was_open
                                && (te.has_focus() || ctx.memory(|m| m.has_focus(dv_search_id())))
                            {
                                ctx.memory_mut(|m| {
                                    m.set_focus_lock_filter(
                                        dv_search_id(),
                                        egui::EventFilter {
                                            tab: false,
                                            horizontal_arrows: true,
                                            vertical_arrows: true,
                                            escape: true,
                                        },
                                    );
                                });
                            }
                            let summary = if multi_select {
                                format!("匹配 {count}/{all_count} 项 · 已选 {} 项", selection.len())
                            } else {
                                format!("匹配 {count}/{all_count} 项")
                            };
                            ui.label(
                                egui::RichText::new(summary)
                                    .size(11.0)
                                    .color(pal.text_weak),
                            );
                            if multi_select {
                                ui.horizontal(|ui| {
                                    if ui
                                        .add_enabled_ui(count > 0, |ui| {
                                            ui_kit::compact_button(ui, "全选匹配项")
                                        })
                                        .inner
                                        .clicked()
                                    {
                                        select_all_matched = true;
                                    }
                                    if ui
                                        .add_enabled_ui(!selection.is_empty() && allow_blank, |ui| {
                                            ui_kit::compact_button(ui, "清空")
                                        })
                                        .inner
                                        .on_disabled_hover_text(if !allow_blank {
                                            "此列表不允许为空"
                                        } else {
                                            "当前未选中任何项"
                                        })
                                        .clicked()
                                    {
                                        clear_multi = true;
                                    }
                                });
                            }
                            if stale && count > 0 {
                                let index = self.interaction.dv_hilite.min(count - 1);
                                let choice = self.dv_item_at(index).clone();
                                if ui_kit::compact_button(ui, &format!("用「{choice}」替换失效项")).clicked() {
                                    picked = Some((index, choice));
                                    replace_stale = true;
                                }
                            }
                            if count == 0 {
                                ui.label(
                                    egui::RichText::new("无匹配项（点击 × 或退格清除搜索）")
                                        .size(12.0)
                                        .color(pal.text_muted),
                                );
                                return;
                            }
                            let cur_hilite = self.interaction.dv_hilite.min(count - 1);
                            // 长序列只画可视行，10 万项也不会卡住；滚动条样式隔离在 scope 内，且仅键盘移动高亮时才自动定位。
                            let row_h = (ui.text_style_height(&egui::TextStyle::Body) + 6.0).max(24.0);
                            ui.scope(|ui| {
                                ui_kit::style_list_scrollbar(ui);
                                let spacing_y = ui.spacing().item_spacing.y;
                                let row_step = row_h + spacing_y;
                                egui::ScrollArea::vertical()
                                    .id_salt("dv_list_scroll")
                                    .max_height(260.0)
                                    .auto_shrink([false, true])
                                    .show_rows(ui, row_h, count, |ui, range| {
                                        if hilite_changed && !range.contains(&cur_hilite) {
                                            let row0_top = ui.max_rect().top() - range.start as f32 * row_step;
                                            let target_y = row0_top + cur_hilite as f32 * row_step;
                                            ui.scroll_to_rect(
                                                Rect::from_min_size(
                                                    egui::pos2(ui.max_rect().left(), target_y),
                                                    Vec2::new(4.0, row_h),
                                                ),
                                                Some(egui::Align::Center),
                                            );
                                        }
                                        for i in range {
                                            let it = self.dv_item_at(i).clone();
                                            let is_hilite = i == cur_hilite;
                                            let is_checked = multi_select && selection.contains(&it);
                                            let (row_rect, resp) = ui.allocate_exact_size(
                                                Vec2::new(ui.available_width().max(160.0), row_h),
                                                Sense::click(),
                                            );
                                            let bg = if is_hilite {
                                                pal.accent_tint
                                            } else if resp.hovered() {
                                                pal.hover
                                            } else {
                                                Color32::TRANSPARENT
                                            };
                                            if bg != Color32::TRANSPARENT {
                                                ui.painter().rect_filled(row_rect, 4.0, bg);
                                            }
                                            if is_hilite && pal.theme == theme::AppTheme::HighContrast {
                                                ui.painter().rect_stroke(
                                                    row_rect,
                                                    4.0,
                                                    Stroke::new(1.0_f32, pal.accent),
                                                    egui::StrokeKind::Inside,
                                                );
                                            }
                                            let text_left = if multi_select {
                                                let cb = Rect::from_center_size(
                                                    egui::pos2(row_rect.left() + 12.0, row_rect.center().y),
                                                    Vec2::splat(13.0),
                                                );
                                                if is_checked {
                                                    ui.painter().rect_filled(cb, 3.0, pal.accent);
                                                    ui.painter().rect_stroke(
                                                        cb,
                                                        3.0,
                                                        Stroke::new(1.0_f32, pal.accent),
                                                        egui::StrokeKind::Inside,
                                                    );
                                                    ui_kit::paint_check(
                                                        ui.painter(),
                                                        cb.center(),
                                                        8.0,
                                                        pal.on_accent(),
                                                    );
                                                } else {
                                                    ui.painter().rect_filled(cb, 3.0, pal.card_bg);
                                                    ui.painter().rect_stroke(
                                                        cb,
                                                        3.0,
                                                        Stroke::new(
                                                            1.0_f32,
                                                            if resp.hovered() { pal.accent } else { pal.card_border },
                                                        ),
                                                        egui::StrokeKind::Inside,
                                                    );
                                                }
                                                cb.right() + 7.0
                                            } else {
                                                row_rect.left() + 8.0
                                            };
                                            let tclip = Rect::from_min_max(
                                                egui::pos2(text_left, row_rect.top()),
                                                egui::pos2((row_rect.right() - 6.0).max(text_left), row_rect.bottom()),
                                            )
                                            .intersect(ui.clip_rect());
                                            if pill_style && let Some(ref dv) = active_dv {
                                                let accent = crate::option_pills::option_accent_rgb(dv, &it);
                                                crate::option_pills::paint_dropdown_pill(
                                                    ui.painter(),
                                                    egui::pos2(text_left, row_rect.center().y),
                                                    (row_rect.right() - 8.0 - text_left).max(24.0),
                                                    row_h,
                                                    &it,
                                                    accent,
                                                    pal,
                                                    tclip,
                                                );
                                            } else {
                                                let fg = if is_hilite {
                                                    if pal.theme == theme::AppTheme::HighContrast {
                                                        pal.text
                                                    } else {
                                                        pal.accent
                                                    }
                                                } else {
                                                    pal.text
                                                };
                                                ui.painter().with_clip_rect(tclip).text(
                                                    egui::pos2(text_left, row_rect.center().y),
                                                    Align2::LEFT_CENTER,
                                                    &it,
                                                    FontId::proportional(12.0),
                                                    fg,
                                                );
                                            }
                                            if hilite_changed && is_hilite {
                                                resp.scroll_to_me(Some(egui::Align::Center));
                                            }
                                            if resp.clicked() {
                                                picked = Some((i, it));
                                            }
                                        }
                                    });
                            });
                        });
                    });
                ctx.data_mut(|d| {
                    d.insert_temp(
                        dv_height_id,
                        Some(DvPopupHeightCache {
                            key: height_key,
                            height: popup.response.rect.height(),
                        }),
                    );
                    d.insert_temp(
                        dv_track_id,
                        Some(DvHiliteTrack {
                            cell: (dr, dc),
                            hilite: self.interaction.dv_hilite,
                            query: self.interaction.dv_query.clone(),
                        }),
                    );
                });
                if select_all_matched {
                    let _ = self.dv_apply_multi_select_matched(dr, dc);
                } else if clear_multi {
                    let _ = self.dv_apply_multi_select_clear(dr, dc);
                } else if let Some((i, v)) = picked {
                    self.interaction.dv_hilite = i;
                    if self.dv_apply_choice(dr, dc, &v, replace_stale) {
                        close = !multi_select;
                    }
                }
                if !open_list && !search_menu_was_open && popup.response.clicked_elsewhere() {
                    close = true;
                }
                if close {
                    self.interaction.dv_open = None;
                    if closed_by_esc {
                        self.status = "已关闭序列下拉（未写入）".into();
                    }
                    if ctx.memory(|m| m.has_focus(dv_search_id())) {
                        ctx.memory_mut(|m| m.surrender_focus(dv_search_id()));
                    }
                    ui_kit::reset_text_edit_ime_state(ctx, dv_search_id());
                    ctx.data_mut(|d| {
                        d.insert_temp(dv_track_id, None::<DvHiliteTrack>);
                    });
                }
            } else {
                self.interaction.dv_open = None;
                ctx.data_mut(|d| {
                    d.insert_temp(dv_track_id, None::<DvHiliteTrack>);
                });
            }
        } else {
            ctx.data_mut(|d| {
                d.insert_temp(dv_track_id, None::<DvHiliteTrack>);
            });
        }
    }

    pub(crate) fn grid_editor_font(&self) -> FontId {
        let (er, ec) = self
            .editor.edit_sel
            .filter(|_| self.is_on_edit_origin())
            .unwrap_or(self.sel);
        let cell_st = self
            .wb
            .styles
            .for_display(self.wb.sheet(self.sheet_idx).style_of(er, ec));
        let edit_fs = (if cell_st.size > 0.0 {
            cell_st.size * 4.0 / 3.0 * self.interaction.paint_scale
        } else {
            12.0
        } * self.doc.view.zoom)
            .clamp(8.0, 128.0);
        let (family, fsz, _) = if cell_st.bold {
            bold_font(cell_st.font.as_str(), edit_fs)
        } else {
            (cell_family(cell_st.font.as_str()), edit_fs, false)
        };
        FontId::new(fsz, family)
    }

    /// 计算格内浮层编辑器的几何边界与字体：短文本严丝合缝贴合单元格（不撑破 18px 标准行高），
    /// 长文本向右平滑自动延展，多行或自动换行时按实际行高扩展。
    pub(crate) fn grid_editor_rect(
        &self,
        ctx: &egui::Context,
        buf: &str,
        sx: f32,
        sy: f32,
        sw: f32,
        sh: f32,
        max_right: f32,
        force_multiline: bool,
    ) -> (Rect, FontId, bool) {
        let font = self.grid_editor_font();
        let edit_fs = font.size;
        let (er, ec) = self
            .editor
            .edit_sel
            .filter(|_| self.is_on_edit_origin())
            .unwrap_or(self.sel);
        let cell_wrap = !buf.starts_with('=')
            && self
                .wb
                .styles
                .get(self.wb.sheet(self.sheet_idx).style_of(er, ec))
                .wrap;
        let explicit_multiline = force_multiline || buf.contains('\n');
        let multiline = explicit_multiline || cell_wrap;
        let f_bits = edit_fs.to_bits();
        let has_rich = !buf.starts_with('=')
            && self
                .editing
                .as_ref()
                .is_some_and(|ed| ed.rich.borrow().is_some());
        let font_scale = self.interaction.paint_scale * self.doc.view.zoom;
        let max_avail_w = (max_right - sx - 2.0).max(sw);
        let fonts_gen = system_fonts::generation();
        let cell_st_opt = has_rich.then(|| self.editing_cell_style());
        let (rich_fp, font_family_fp, style_fp) = editor_rich_and_style_fp(
            has_rich,
            self.editing.as_ref(),
            &font,
            cell_st_opt.as_ref(),
        );
        let sw_bits = sw.to_bits();
        let sh_bits = sh.to_bits();
        let max_avail_w_bits = max_avail_w.to_bits();
        let font_scale_bits = font_scale.to_bits();
        let cached_size = ctx.data(|d| {
            d.get_temp::<Option<GridEditorSizeCache>>(grid_editor_size_cache_id())
                .flatten()
                .filter(|c| {
                    c.font_size_bits == f_bits
                        && c.font_family_fp == font_family_fp
                        && c.sw_bits == sw_bits
                        && c.sh_bits == sh_bits
                        && c.max_avail_w_bits == max_avail_w_bits
                        && c.multiline == multiline
                        && c.wrap_to_cell == cell_wrap
                        && c.font_scale_bits == font_scale_bits
                        && c.fonts_gen == fonts_gen
                        && c.rich_fp == rich_fp
                        && c.style_fp == style_fp
                        && c.buf == buf
                })
                .map(|c| c.size)
        });
        if let Some((w, h)) = cached_size {
            return (
                Rect::from_min_size(egui::pos2(sx, sy), Vec2::new(w, h)),
                font,
                multiline,
            );
        }
        let (w, h) = if has_rich && let Some(ed) = self.editing.as_ref() {
            let cell_st = cell_st_opt.unwrap_or_else(|| self.editing_cell_style());
            let pal = self.effective_grid_palette();
            let canvas_pal = pal.canvas_ui_palette();
            let mut job = rich_edit::text_job_with_style(
                &ed.rich,
                buf,
                None,
                font.clone(),
                &cell_st,
                font_scale,
                pal.default_cell_text,
                Some(pal.grid_bg),
                canvas_pal,
            );
            job.wrap.max_width = f32::INFINITY;
            let raw_size = ctx.fonts(|f| f.layout_job(job.clone()).size());
            let w = if cell_wrap {
                sw.max(24.0).min(max_avail_w)
            } else {
                (raw_size.x + 16.0).max(sw).min(max_avail_w)
            };
            let h = if multiline {
                job.wrap.max_width = (w - 9.5).max(16.0);
                let wrapped = ctx.fonts(|f| f.layout_job(job).size());
                let min_h = if explicit_multiline { sh.max(34.0) } else { sh };
                min_h.max(wrapped.y + 6.0).max((edit_fs + 3.0).ceil())
            } else {
                sh.max((raw_size.y + 4.0).ceil()).max((edit_fs + 3.0).ceil())
            };
            (w, h)
        } else {
            let w = if cell_wrap {
                sw.max(24.0).min(max_avail_w)
            } else {
                let cached_w = self
                    .editing
                    .as_ref()
                    .and_then(|ed| {
                        ed.cached_max_line_w
                            .borrow()
                            .as_ref()
                            .filter(|(t, fb, _)| *fb == f_bits && t == buf)
                            .map(|&(_, _, w)| w)
                    });
                let text_w = cached_w.unwrap_or_else(|| {
                    let measured = ctx.fonts(|f| {
                        buf.split('\n')
                            .map(|line| {
                                f.layout_no_wrap(line.to_string(), font.clone(), theme::palette().text)
                                    .size()
                                    .x
                            })
                            .fold(0.0f32, f32::max)
                    });
                    if let Some(ed) = self.editing.as_ref() {
                        *ed.cached_max_line_w.borrow_mut() = Some((buf.to_owned(), f_bits, measured));
                    }
                    measured
                });
                (text_w + 16.0).max(sw).min(max_avail_w)
            };
            let lines = buf.split('\n').count().max(1) as f32;
            let h = if multiline {
                let line_h = (edit_fs * 1.28).max(16.0);
                let min_multi_h = if explicit_multiline {
                    sh.max(line_h * lines + 6.0).max(34.0)
                } else {
                    sh.max((edit_fs + 3.0).ceil())
                };
                let wrap_w = (w - 9.5).max(16.0);
                let wrapped_h = ctx.fonts(|f| {
                    f.layout(buf.to_string(), font.clone(), theme::palette().text, wrap_w)
                        .size()
                        .y
                        + 6.0
                });
                min_multi_h.max(wrapped_h)
            } else {
                sh.max((edit_fs + 3.0).ceil())
            };
            (w, h)
        };
        ctx.data_mut(|d| {
            d.insert_temp(
                grid_editor_size_cache_id(),
                Some(GridEditorSizeCache {
                    buf: buf.to_owned(),
                    rich_fp,
                    font_size_bits: f_bits,
                    font_family_fp,
                    sw_bits,
                    sh_bits,
                    max_avail_w_bits,
                    multiline,
                    wrap_to_cell: cell_wrap,
                    font_scale_bits,
                    fonts_gen,
                    style_fp,
                    size: (w, h),
                }),
            );
        });
        (
            Rect::from_min_size(egui::pos2(sx, sy), Vec2::new(w, h)),
            font,
            multiline,
        )
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid_frame(
        app: &mut SheetApp,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0))),
                events,
                ..Default::default()
            },
            |ctx| {
                app.handle_keys(ctx);
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            },
        )
    }

    fn click_at(
        pos: egui::Pos2,
        button: egui::PointerButton,
        mut draw: impl FnMut(Vec<egui::Event>) -> egui::FullOutput,
    ) {
        // 菜单关闭后经过重绘，egui 才会从命中测试中移除上一帧的浮层。
        draw(vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            draw(vec![egui::Event::PointerButton {
                pos, button, pressed, modifiers: egui::Modifiers::NONE,
            }]);
        }
    }

    fn menu_shortcut(menu: &egui::FullOutput, shortcut: &str) -> egui::Pos2 {
        menu.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text() == shortcut => {
                Some(t.visual_bounding_rect().center())
            }
            _ => None,
        }).unwrap_or_else(|| panic!("右键菜单应显示 {shortcut}"))
    }

    #[test]
    fn grid_text_menu_syncs_cursor_and_width_without_committing_cell() {
        let _env = crate::test_env::TestEnv::new("grid-text-menu");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let cell = (1, 2);
        let id = egui::Id::new("grid_edit");
        app.sel = cell;
        app.sel_end = cell;
        app.begin_edit(Some("x".into()));
        let pasted = "收款明细-2026-0123456789-ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        crate::clipboard::set_test_clipboard(pasted);

        let draw = |app: &mut SheetApp, events| {
            let output = grid_frame(app, &ctx, events);
            assert!(app.editing.is_some(), "菜单交互不得结束格内编辑");
            assert_eq!((app.sel, app.sel_end), (cell, cell));
            assert!(app.interaction.ctx_menu.is_none());
            assert!(app.wb.sheet(0).get(cell.0, cell.1).is_none());
            output
        };
        let editor_rect = || {
            ctx.data(|d| d.get_temp::<Option<GridEditorRectCache>>(grid_editor_rect_cache_id()))
                .flatten()
                .expect("格内编辑器应保持可见")
                .rect
        };
        draw(&mut app, vec![]);
        draw(&mut app, vec![]);
        let initial = editor_rect();
        let open_menu = |app: &mut SheetApp, action: &str| {
            let pos = ctx.read_response(id).expect("格内输入框").rect.center();
            click_at(pos, egui::PointerButton::Secondary, |events| draw(app, events));
            assert!(ui_kit::text_edit_context_menu_open(&ctx, id), "右键 {pos:?} 打开菜单以执行 {action}");
            draw(app, vec![])
        };
        let activate = |app: &mut SheetApp, shortcut: &str| {
            let menu = open_menu(app, shortcut);
            let pos = menu_shortcut(&menu, shortcut);
            click_at(pos, egui::PointerButton::Primary, |events| draw(app, events));
            assert!(!ui_kit::text_edit_context_menu_open(&ctx, id));
            assert!(ctx.memory(|m| m.has_focus(id)));
        };

        open_menu(&mut app, "Escape");
        for key in [Key::ArrowDown, Key::Enter, Key::Escape] {
            draw(&mut app, [true, false].map(|pressed| egui::Event::Key {
                key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE,
            }).to_vec());
            assert_eq!(ui_kit::text_edit_context_menu_open(&ctx, id), key != Key::Escape);
            assert_eq!(app.editing.as_ref().unwrap().buf, "x");
        }

        activate(&mut app, "Ctrl+A");
        assert_eq!(app.editing.as_ref().unwrap().text_selection, Some((0, 1)));
        activate(&mut app, "Ctrl+V");
        let ed = app.editing.as_ref().unwrap();
        assert_eq!(ed.buf, pasted);
        assert_eq!((ed.caret, ed.text_selection), (pasted.chars().count(), None));
        draw(&mut app, vec![]);
        assert!(editor_rect().width() > initial.width() + 60.0, "粘贴长串后编辑框需扩宽");

        activate(&mut app, "Ctrl+A");
        assert_eq!(app.editing.as_ref().unwrap().text_selection, Some((0, pasted.chars().count())));
        activate(&mut app, "Ctrl+X");
        let ed = app.editing.as_ref().unwrap();
        assert!(ed.buf.is_empty());
        assert_eq!((ed.caret, ed.text_selection), (0, None));
        draw(&mut app, vec![]);
        assert!(editor_rect().width() <= initial.width() + 1.0, "剪切后编辑框需缩回原宽");
        crate::clipboard::clear_test_clipboard();
    }

    #[test]
    fn validation_search_menu_paste_keeps_dropdown_open_and_cell_unchanged() {
        let _env = crate::test_env::TestEnv::new("dv-search-menu");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let cell = (1, 1);
        app.wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(1, 1, 1, 1)],
            kind: sheetcore::dv::DvKind::List,
            f1: "\"Apple,Banana,Apricot\"".into(),
            ..Default::default()
        });
        app.sel = cell;
        app.sel_end = cell;
        app.dv_open_for_selection();
        let history = app.undo.depth();
        crate::clipboard::set_test_clipboard("ap\r\n");
        let mut draw = |events| grid_frame(&mut app, &ctx, events);
        draw(vec![]);
        draw(vec![]);
        let search = ctx.read_response(dv_search_id()).expect("搜索序列项").rect;
        click_at(search.right_center() - Vec2::new(8.0, 0.0), egui::PointerButton::Secondary, &mut draw);
        assert!(ui_kit::text_edit_context_menu_open(&ctx, dv_search_id()));
        let paste = menu_shortcut(&draw(vec![]), "Ctrl+V");
        let panel = ctx.memory(|m| m.area_rect(egui::Id::new("dv_list"))).unwrap();
        assert!(!panel.contains(paste), "必须点在验证下拉框外，才能覆盖浮层关闭冲突");
        click_at(paste, egui::PointerButton::Primary, &mut draw);
        draw(vec![]);
        assert!(!ui_kit::text_edit_context_menu_open(&ctx, dv_search_id()));
        assert!(ctx.memory(|m| m.has_focus(dv_search_id())));
        assert_eq!(app.interaction.dv_open, Some(cell));
        assert_eq!(app.interaction.dv_query, "ap");
        assert_eq!(app.dv_item_count(), 2);
        assert_eq!((app.sel, app.sel_end), (cell, cell));
        assert!(app.wb.sheet(0).get(cell.0, cell.1).is_none());
        assert_eq!(app.undo.depth(), history);
        crate::clipboard::clear_test_clipboard();
    }

    #[test]
    fn wrap_cell_inline_editor_locks_width_and_expands_vertically_except_formulas() {
        let _env = crate::test_env::TestEnv::new("wrap-inline-editor-rect");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let wrap_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            wrap: true,
            ..Default::default()
        });
        app.wb.sheet_mut(0).set_style(1, 1, wrap_sid);
        let draw = |app: &mut SheetApp, events| grid_frame(app, &ctx, events);
        let editor_rect = || {
            ctx.data(|d| d.get_temp::<Option<GridEditorRectCache>>(grid_editor_rect_cache_id()))
                .flatten()
                .expect("grid editor rect")
                .rect
        };
        let col_w = app.wb.sheet(0).cols.size(1);
        let row_h = app.wb.sheet(0).rows.size(1);

        // 1) Short 1-line wrapped plain text: width stays locked to cell width, height stays compact.
        app.sel = (1, 1);
        app.sel_end = (1, 1);
        app.begin_edit(Some("短".into()));
        draw(&mut app, vec![]);
        draw(&mut app, vec![]);
        let short_rect = editor_rect();
        assert!(
            (short_rect.width() - col_w).abs() <= 2.0,
            "wrapped editor width must lock to cell col width {col_w}, got {}",
            short_rect.width()
        );
        assert!(
            short_rect.height() <= row_h + 6.0,
            "1-line wrapped editor must stay compact near {row_h}, got {}",
            short_rect.height()
        );

        // 2) Long wrapped plain text: width stays locked to cell width, height expands downward.
        app.editing.as_mut().unwrap().buf =
            "这是一段在自动换行单元格内直接输入的较长文本用于验证行内编辑器按列宽折行向下增高".into();
        draw(&mut app, vec![]);
        draw(&mut app, vec![]);
        let long_rect = editor_rect();
        assert!(
            (long_rect.width() - col_w).abs() <= 2.0,
            "long wrapped plain text must NOT stretch horizontally past {col_w}, got {}",
            long_rect.width()
        );
        assert!(
            long_rect.height() > short_rect.height() + 18.0,
            "long wrapped plain text must expand vertically, short={} long={}",
            short_rect.height(),
            long_rect.height()
        );

        // 3) Formula inside a wrapped cell still expands horizontally rightward for readability.
        app.editing.as_mut().unwrap().buf = "=SUM(A1:A100)+AVERAGE(B1:B100)+MAX(C1:C100)".into();
        draw(&mut app, vec![]);
        draw(&mut app, vec![]);
        let formula_rect = editor_rect();
        assert!(
            formula_rect.width() > col_w + 60.0,
            "formula in wrapped cell must expand rightward past {col_w}, got {}",
            formula_rect.width()
        );
    }
}
