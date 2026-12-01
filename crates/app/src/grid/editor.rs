use super::*;

impl SheetApp {
    pub(super) fn draw_cell_editor(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, surface: &GridSurface, active: (f32, f32, f32, f32)) -> bool {
        let origin = surface.view.rect.min;
        let avail = surface.view.rect.size();
        let readonly = surface.readonly;
        let (sx, sy, sw, sh) = active;
        // 编辑框（只读面板不画）。缓冲的唯一所有者是 self.editing：这里借用它画
        // TextEdit，不再 take 出去；提交/取消统一走 commit_edit / cancel_edit。
        // 在编辑栏里编辑时不画格内编辑框（Excel 同款，也避免两个 TextEdit 抢焦点）。
        if !readonly
            && (self.edit_sheet.is_none_or(|es| es == self.sheet_idx) || !self.show_formula_bar)
            && self.editing.as_ref().is_some_and(|ed| ed.spot == EditSpot::Grid)
        {
            let ime_active = self.editing.as_mut().is_some_and(|ed| ed.guard_ime_keys(ctx));
            let (alt_enter, shift, ctrl, f2_pressed) = ctx.input(|i| (
                i.modifiers.alt && i.key_pressed(Key::Enter), i.modifiers.shift, i.modifiers.command, i.key_pressed(Key::F2),
            ));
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
            // 编辑前先处理自动补全的键盘选择（按光标位置词法分析），避免 Enter/Tab 被 TextEdit 先吃掉
            let help0 = self
                .editing
                .as_ref()
                .and_then(|ed| formula_help_at(&ed.buf, ed.caret));
            let has_suggestions = help0.as_ref().is_some_and(|h| !h.suggestions.is_empty());
            let mut pick = None;
            if let Some(h) = &help0 {
                if let Some(ed) = self.editing.as_mut() {
                    pick = formula_help_keys(ctx, h, &mut ed.complete_idx);
                }
            }
            let picked = pick.is_some();
            if let (Some(h), Some(idx), Some(ed)) = (&help0, pick, self.editing.as_mut()) {
                apply_formula_pick(ed, h, idx);
            }
            // 3.1：方向键模式分发（必须在 TextEdit 消费方向键之前拦截）：
            // - 仅当函数名候选列表非空时才把 ↑/↓ 交给函数补全；进入 `=SUM(` 后仅显示参数提示，方向键仍可选取单元格引用
            // - 公式处于 Point 模式，或处于 Enter（新输入）模式且光标在 `=` / 运算符 / `(` / `,` 后：方向键移动/扩选引用
            // - Edit（编辑已有内容）模式：方向键始终在公式/文本内移动光标，不误插引用
            // - Enter（输入）模式：方向键直接提交当前单元格并朝该方向移动
            let mut arrow_point: Option<(i32, i32)> = None;
            let mut arrow_commit: Option<(i32, i32)> = None;
            if !has_suggestions && !ime_active {
                let arrow = ctx.input(|i| {
                    if i.key_pressed(Key::ArrowDown) {
                        Some((1i32, 0i32))
                    } else if i.key_pressed(Key::ArrowUp) {
                        Some((-1, 0))
                    } else if i.key_pressed(Key::ArrowRight) {
                        Some((0, 1))
                    } else if i.key_pressed(Key::ArrowLeft) {
                        Some((0, -1))
                    } else {
                        None
                    }
                });
                if let Some((dr, dc)) = arrow {
                    if let Some(ed) = self.editing.as_ref() {
                        if ed.buf.starts_with('=')
                            && (ed.mode == EditMode::Point
                                || (ed.mode == EditMode::Enter
                                    && formula_expects_ref_at_caret(&ed.buf, ed.caret)))
                        {
                            arrow_point = Some((dr, dc));
                        } else if ed.mode == EditMode::Enter && !ctrl && !shift {
                            arrow_commit = Some((dr, dc));
                        }
                    }
                }
            }
            if let Some((dr, dc)) = arrow_point {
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
                    if let Some(full) = ed.autocomplete_full.take() {
                        ed.buf = full;
                        ed.autocomplete_suffix = None;
                    } else if let Some(sfx) = ed.autocomplete_suffix.take() {
                        ed.buf.push_str(&sfx);
                    }
                }
                self.commit_edit(Some((dr, dc)));
                if self.editing.is_none() {
                    let gid = egui::Id::new("grid_edit");
                    if ctx.memory(|m| m.has_focus(gid)) {
                        ctx.memory_mut(|m| m.surrender_focus(gid));
                    }
                }
                return true;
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
            let prev_len = self.editing.as_ref().map(|e| e.buf.chars().count()).unwrap_or(0);
            let mut act = EditAct::Keep;
            let mut buf_grew_for_ac: Option<String> = None;
            let mut clear_ac = false;
            let mut clear_pick = false;
            if let Some(ed) = self.editing.as_mut() {
                // 精致的 Excel/WPS 浮层细胞格：柔和阴影 + 纯白填充 + 0px 锐角 2px 主题绿内描边
                let pal = theme::palette();
                let shadow = egui::epaint::Shadow {
                    offset: [0, 2],
                    blur: 6,
                    spread: 0,
                    color: Color32::from_black_alpha(18),
                };
                ui.painter().add(shadow.as_shape(rect, egui::CornerRadius::ZERO));
                ui.painter().rect_filled(rect, 0.0, pal.grid_bg);
                ui.painter().rect_stroke(
                    rect,
                    0.0,
                    Stroke::new(2.0, pal.accent),
                    egui::StrokeKind::Inside,
                );
                let text_rect = Rect::from_min_max(
                    egui::pos2(rect.left() + 5.5, rect.top() + 2.0),
                    egui::pos2(rect.right() - 4.0, rect.bottom() - 2.0),
                );
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(text_rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                if debug_flags::formula_log() {
                    if let Some(st) = egui::TextEdit::load_state(ctx, egui::Id::new("grid_edit")) {
                        eprintln!("[formula] loaded cursor={:?} buf={:?}", st.cursor.char_range(), ed.buf);
                    } else {
                        eprintln!("[formula] loaded no state buf={:?}", ed.buf);
                    }
                }
                if ed.focus_requested {
                    let gid = egui::Id::new("grid_edit");
                    if let Some(init_pos) = ed.caret_override.take() {
                        let clamped = init_pos.min(ed.buf.chars().count());
                        let mut st = egui::TextEdit::load_state(ctx, gid).unwrap_or_default();
                        st.cursor.set_char_range(Some(egui::text::CCursorRange::one(
                            egui::text::CCursor::new(clamped),
                        )));
                        st.store(ctx, gid);
                        ed.caret = clamped;
                    }
                    ctx.memory_mut(|m| m.request_focus(gid));
                }
                let layouter_font = edit_font.clone();
                let ed_cache_galley = ed.cached_galley.clone();
                let mut layouter = |ui: &egui::Ui, text: &str, wrap_width: f32| {
                    let f_bits = layouter_font.size.to_bits();
                    let w_bits = wrap_width.to_bits();
                    if let Some((ref c_txt, cf, cw, ref g)) = *ed_cache_galley.borrow() {
                        if cf == f_bits && cw == w_bits && c_txt == text {
                            return g.clone();
                        }
                    }
                    let mut job = rich_edit::text_job(&ed.rich, text, layouter_font.clone(), pal.default_cell_text);
                    job.wrap.max_width = wrap_width;
                    let g = ui.fonts(|f| f.layout_job(job));
                    *ed_cache_galley.borrow_mut() =
                        Some((text.to_owned(), f_bits, w_bits, g.clone()));
                    g
                };
                let mut buffer = rich_edit::RunBuffer::new(&mut ed.buf, &ed.rich);
                let out = if multiline {
                    egui::TextEdit::multiline(&mut buffer)
                        .id(egui::Id::new("grid_edit"))
                        .frame(false)
                        .margin(egui::Margin::ZERO)
                        .desired_rows(1)
                        .desired_width(text_rect.width())
                        .return_key(Some(egui::KeyboardShortcut::new(egui::Modifiers::ALT, Key::Enter)))
                        .layouter(&mut layouter)
                        .show(&mut child)
                } else {
                    egui::TextEdit::singleline(&mut buffer)
                        .id(egui::Id::new("grid_edit"))
                        .frame(false)
                        .margin(egui::Margin::ZERO)
                        .desired_width(text_rect.width())
                        .layouter(&mut layouter)
                        .show(&mut child)
                };
                ed.selection_format_ui(ctx, &out.response);
                if ed.focus_requested || picked {
                    out.response.request_focus();
                    ed.focus_requested = false;
                }
                if picked {
                    // 补全替换了光标所在标识符，TextEdit 的旧光标还停在原位置；搬到 `ed.caret`（函数名后括号处）。
                    let target = ed.caret_override.take().unwrap_or(ed.caret).min(ed.buf.chars().count());
                    let mut st = out.state.clone();
                    st.cursor.set_char_range(Some(egui::text::CCursorRange::one(
                        egui::text::CCursor::new(target),
                    )));
                    st.store(ctx, egui::Id::new("grid_edit"));
                    ed.caret = target;
                    clear_pick = true;
                    if debug_flags::formula_log() {
                        eprintln!("[formula] caret set id={:?} caret={} out_id={:?}", egui::Id::new("grid_edit"), target, out.response.id);
                    }
                } else if let Some(pos) = ed.caret_override.take() {
                    // 点选单元格插入引用或 F4 切换绝对引用后，把光标搬到指定位置
                    let target = pos.min(ed.buf.chars().count());
                    let mut st = out.state.clone();
                    st.cursor.set_char_range(Some(egui::text::CCursorRange::one(
                        egui::text::CCursor::new(target),
                    )));
                    st.store(ctx, egui::Id::new("grid_edit"));
                    ed.caret = target;
                } else if let Some(r) = out.cursor_range {
                    ed.caret = r.primary.ccursor.index;
                }
                // 用户输入新运算符或非方向字符时退出旧 pick_span，以便后续再次按方向键选取新引用
                let cur_len = ed.buf.chars().count();
                if out.response.changed() {
                    clear_pick = true;
                    if ed.mode == EditMode::Point {
                        ed.mode = EditMode::Enter;
                    }
                    // 仅在真正处于拼音组字中（ime_composing）才暂缓 AutoComplete；
                    // 中文候选词 Commit 后 ime_composing=false，立即触发同列记忆式键入！
                    if cur_len > prev_len && !ed.ime_composing {
                        buf_grew_for_ac = Some(ed.buf.clone());
                    } else {
                        clear_ac = true;
                    }
                }
                if ctx.input(|i| i.key_pressed(Key::Backspace) || i.key_pressed(Key::Delete)) {
                    clear_ac = true;
                }
                // 绘制记忆式键入的虚显后缀
                if let Some(sfx) = ed.autocomplete_suffix.as_deref() {
                    if !sfx.is_empty() && !multiline {
                        let base_w = out.galley.size().x;
                        let gx = text_rect.left() + base_w + 1.0;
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
                                egui::pos2(gx, text_rect.center().y - sfx_g.size().y * 0.5),
                                sfx_g,
                                pal.text_muted,
                            );
                        }
                    }
                }
                if alt_enter {
                    // 多行 TextEdit 已按光标插入；这里只阻止同一帧被当成提交
                    ed.alt_frame = ctx.cumulative_pass_nr();
                } else if !ime_active && ctx.input(|i| i.key_pressed(Key::Enter)) {
                    if let Some(full) = ed.autocomplete_full.take() {
                        ed.buf = full;
                        ed.autocomplete_suffix = None;
                    } else if let Some(sfx) = ed.autocomplete_suffix.take() {
                        ed.buf.push_str(&sfx);
                    }
                    if ctrl && shift {
                        // Ctrl+Shift+Enter：实时登记数组公式
                        self.cse_pending = true;
                        act = EditAct::Commit(None);
                    } else if ctrl {
                        // Ctrl+Enter：填满所有选中区域并保持选区不变
                        act = EditAct::CommitFillSelection;
                    } else {
                        act = EditAct::Commit(Some((if shift { -1 } else { 1 }, 0)));
                    }
                } else if !ime_active && ctx.input(|i| i.key_pressed(Key::Escape)) {
                    act = EditAct::Cancel;
                } else if !ime_active && ctx.input(|i| i.key_pressed(Key::Tab)) {
                    if let Some(full) = ed.autocomplete_full.take() {
                        ed.buf = full;
                        ed.autocomplete_suffix = None;
                    } else if let Some(sfx) = ed.autocomplete_suffix.take() {
                        ed.buf.push_str(&sfx);
                    }
                    act = EditAct::Commit(Some((0, if shift { -1 } else { 1 })));
                }
            }
            if clear_pick {
                self.pick_span = None;
                self.pick_anchor = None;
                self.pick_header_axis = None;
                self.pick_rect = None;
            }
            if clear_ac {
                if let Some(ed) = self.editing.as_mut() {
                    ed.autocomplete_full = None;
                    ed.autocomplete_suffix = None;
                }
            } else if let Some(prefix) = buf_grew_for_ac {
                let m = self.autocomplete_column_match(self.sel.0, self.sel.1, &prefix);
                if let Some(ed) = self.editing.as_mut() {
                    match m {
                        Some((full, sfx)) => {
                            ed.autocomplete_full = Some(full);
                            ed.autocomplete_suffix = Some(sfx);
                        }
                        None => {
                            ed.autocomplete_full = None;
                            ed.autocomplete_suffix = None;
                        }
                    }
                }
            }
            match act {
                EditAct::Keep => {}
                EditAct::Commit(adv) => {
                    self.commit_edit(adv);
                    if self.editing.is_none() {
                        let gid = egui::Id::new("grid_edit");
                        if ctx.memory(|m| m.has_focus(gid)) {
                            ctx.memory_mut(|m| m.surrender_focus(gid));
                        }
                    }
                }
                EditAct::CommitFillSelection => {
                    self.commit_edit_fill_selection();
                    if self.editing.is_none() {
                        let gid = egui::Id::new("grid_edit");
                        if ctx.memory(|m| m.has_focus(gid)) {
                            ctx.memory_mut(|m| m.surrender_focus(gid));
                        }
                    }
                }
                EditAct::Cancel => {
                    self.cancel_edit();
                    let gid = egui::Id::new("grid_edit");
                    if ctx.memory(|m| m.has_focus(gid)) {
                        ctx.memory_mut(|m| m.surrender_focus(gid));
                    }
                }
            }
            if self.editing.as_ref().is_some_and(|ed| ed.spot == EditSpot::Grid) {
                if let Some(h) = self
                    .editing
                    .as_ref()
                    .and_then(|ed| formula_help_at(&ed.buf, ed.caret))
                {
                    let selected = self.editing.as_ref().map(|ed| ed.complete_idx).unwrap_or(0);
                    let above = rect.bottom() + 170.0 > ctx.screen_rect().bottom();
                    draw_formula_help(
                        ctx,
                        rect.left_bottom() + Vec2::new(0.0, 2.0),
                        above,
                        &h,
                        selected,
                    );
                }
            }
        } else if !readonly
            && self.editing.is_none()
            && !self.dialog_modal
            && !self.backstage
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
        false
    }

    pub(super) fn draw_validation_list(&mut self, ctx: &egui::Context, surface: &GridSurface, active: (f32, f32, f32, f32), dumping: bool, dump: &mut Vec<String>) {
        let view = surface.view;
        let rows = surface.view.y.axis;
        let resp = surface.response;
        let painter = surface.painter;
        let readonly = surface.readonly;
        let (sx, sy, sw, sh) = active;
        // 序列下拉：选中格有 list 验证时画箭头
        let sel_dv = {
            let sheet = self.wb.sheet(self.sheet_idx);
            sheetcore::dv::find(&sheet.dv, self.sel.0, self.sel.1).cloned()
        };
        let mut open_list = false;
        if let Some(dv) = &sel_dv {
            if dv.kind == sheetcore::dv::DvKind::List && dv.show_dropdown {
                let bx = sx + sw - 16.0;
                let by = sy + sh / 2.0;
                let btn = Rect::from_center_size(egui::pos2(bx, by), Vec2::new(14.0, 16.0));
                painter.rect_filled(btn, 2.0, Color32::from_rgb(236, 239, 244));
                painter.text(
                    btn.center(),
                    Align2::CENTER_CENTER,
                    "▼",
                    FontId::proportional(11.0),
                    Color32::from_rgb(70, 70, 70),
                );
                if dumping {
                    dump.push(format!("dv-arrow ({},{}) at=({:.0},{:.0}) 选项数={}", self.sel.0, self.sel.1, btn.center().x, btn.center().y, sheetcore::dv::list_items_wb(&self.wb, self.sheet_idx, dv, self.sel.0, self.sel.1).map(|v| v.len()).unwrap_or(0)));
                }
                if !readonly && !self.dialog_modal && resp.hover_pos().is_some_and(|p| btn.contains(p)) {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if !readonly && resp.clicked() {
                    if let Some(pos) = resp.interact_pointer_pos() {
                        if btn.contains(pos) {
                            open_list = true;
                        }
                    }
                }
            }
        }
        if open_list {
            self.dv_open_for_selection();
        }

        // 序列下拉列表
        if let Some((dr, dc)) = self.dv_open {
            if let Some(dv) = {
                let sheet = self.wb.sheet(self.sheet_idx);
                sheetcore::dv::find(&sheet.dv, dr, dc).cloned()
            } {
                self.refresh_dv_source(dr, dc);
                let all_count = self.dv_cache.len();
                if !self.dv_cache.is_empty() {
                    let pos = egui::pos2(view.x.position(dc), view.y.end_position(dr));
                    let mut picked: Option<(usize, String)> = None;
                    let mut close = false;
                    let selection = if dv.multi_select {
                        self.wb.sheet(self.sheet_idx).get(dr, dc).map(|c| sheetcore::dv::selected_items(&c.value.display())).unwrap_or_default()
                    } else { Vec::new() };
                    let stale = !selection.is_empty() && sheetcore::dv::cached_list_set_wb(&self.wb,self.sheet_idx,&dv,dr,dc)
                        .is_some_and(|source| !sheetcore::dv::valid_selected_items(&selection,|s|source.contains(s)));
                    let mut replace_stale = false;
                    let popup = egui::Area::new(egui::Id::new("dv_list"))
                        .fixed_pos(pos)
                        .order(egui::Order::Foreground)
                        .show(ctx, |ui| {
                            egui::Frame::popup(ui.style()).show(ui, |ui| {
                                ui.set_min_width(180.0);
                                let te = ui.add(
                                    egui::TextEdit::singleline(&mut self.dv_query)
                                        .hint_text("搜索序列项")
                                        .desired_width(f32::INFINITY),
                                );
                                if te.changed() {
                                    self.dv_hilite = 0;
                                }
                                self.refresh_dv_filter();
                                let count = self.dv_item_count();
                                ui.label(format!("{count}/{all_count} 项"));
                                if stale && count > 0 {
                                    let index=self.dv_hilite.min(count-1);
                                    let choice=self.dv_item_at(index).clone();
                                    if ui.button(format!("用「{choice}」替换失效项")).clicked() {
                                        picked=Some((index,choice)); replace_stale=true;
                                    }
                                }
                                if count == 0 {
                                    ui.weak("无匹配项（退格清除搜索）");
                                    return;
                                }
                                // 长序列只画可视行，10 万项也不会卡住。
                                let row_h = ui.text_style_height(&egui::TextStyle::Body);
                                ui_kit::style_list_scrollbar(ui);
                                egui::ScrollArea::vertical()
                                    .max_height(260.0)
                                    .auto_shrink([false, true])
                                    .show_rows(ui, row_h, count, |ui, range| {
                                        for i in range {
                                            let it = self.dv_item_at(i);
                                            let resp = ui.selectable_label(
                                                i == self.dv_hilite,
                                                if dv.multi_select { format!("{} {it}", if selection.contains(it) { "☑" } else { "☐" }) } else { it.to_string() },
                                            );
                                            if i == self.dv_hilite {
                                                resp.scroll_to_me(Some(egui::Align::Center));
                                            }
                                            if resp.clicked() {
                                                picked = Some((i, it.clone()));
                                            }
                                        }
                                    });
                            });
                        });
                    if let Some((i, v)) = picked {
                        self.dv_hilite = i;
                        if self.dv_apply_choice(dr, dc, &v, replace_stale) {
                            close = !dv.multi_select;
                        }
                    }
                    if !open_list && popup.response.clicked_elsewhere() {
                        close = true;
                    }
                    if close {
                        self.dv_open = None;
                    }
                } else {
                    self.dv_open = None;
                }
            } else {
                self.dv_open = None;
            }
        }
    }

    pub(crate) fn grid_editor_font(&self) -> FontId {
        let cell_st = self
            .wb
            .styles
            .get(self.wb.sheet(self.sheet_idx).style_of(self.sel.0, self.sel.1));
        let edit_fs = (if cell_st.size > 0.0 {
            cell_st.size * 4.0 / 3.0 * self.paint_scale
        } else {
            12.0
        } * self.zoom)
            .clamp(10.0, 32.0);
        FontId::proportional(edit_fs)
    }

    /// 计算格内浮层编辑器的几何边界与字体：短文本严丝合缝贴合单元格，长文本向右平滑自动延展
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
        let multiline = force_multiline || buf.contains('\n');
        let f_bits = edit_fs.to_bits();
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
        let max_avail_w = (max_right - sx - 2.0).max(sw);
        let w = (text_w + 16.0).max(sw).min(max_avail_w);
        let lines = buf.split('\n').count().max(1) as f32;
        let h = if multiline {
            (sh.max(edit_fs * 1.35 + 4.0) * lines).max(38.0)
        } else {
            sh.max(edit_fs * 1.4 + 4.0)
        };
        (
            Rect::from_min_size(egui::pos2(sx, sy), Vec2::new(w, h)),
            font,
            multiline,
        )
    }

}
