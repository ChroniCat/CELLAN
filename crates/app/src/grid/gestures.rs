use super::*;

impl SheetApp {
    pub(super) fn handle_reference_and_selection_drag(
        &mut self, ui: &mut egui::Ui, ctx: &egui::Context, surface: &GridSurface,
        grid_input_enabled: bool, grid_content_rect: Rect,
        hit_zones: &SelectionHitZones, sel_visual_rect: (u32, u32, u32, u32),
        tb_rects: &[(usize, Rect)],
        editor_hit_rect: Option<Rect>,
        filter_headers: &FilterHeaders,
    ) -> Option<bool> {
        let view = surface.view;
        let resp = surface.response;
        let painter = surface.painter;
        let origin = surface.view.rect.min;
        let avail = surface.view.rect.size();
        let head_w = surface.view.header.x;
        let hh = surface.view.header.y;
        let cols = surface.view.x.axis;
        let rows = surface.view.y.axis;
        // UI-11.5：仅当公式光标位于合法引用槽位（或活跃点选态）时，按行号/列标才插入整行/整列引用；
        // 光标在完整公式末尾等非取引用位置时，交由下方提交并转移焦点逻辑处理（对齐 Excel）。
        let press = ui.input(|i| primary_button(i, true));
        let mods = press.map(|(_, m)| m).unwrap_or_else(|| ui.input(|i| i.modifiers));
        let can_pick_formula_ref = self.can_mouse_pick_formula_ref(mods.command || mods.ctrl);
        let mut header_ref_done = false;
        if grid_input_enabled
            && !self.chrome.dialog_modal
            && !self.chrome.palette_open
            && !self.chrome.file_menu_open
            && can_pick_formula_ref
        {
            if let Some((p, _)) = press {
                let over_overlay = self.interaction.ctx_rects.iter().any(|r| r.contains(p))
                    || ui_kit::pointer_over_floating_window(ctx, p)
                    || (self.editing.is_some() && pointer_over_formula_help(ctx, p))
                    || ui
                        .ctx()
                        .layer_id_at(p)
                        .is_some_and(|lid| lid.order > ui.layer_id().order);
                let in_col_head = !over_overlay && resp.rect.contains(p) && view.in_col_header(p);
                let in_row_head = !over_overlay && resp.rect.contains(p) && view.in_row_header(p);
                if in_col_head || in_row_head {
                    let is_col = in_col_head;
                    let idx = if is_col {
                        view.x.index_at(p.x)
                    } else {
                        view.y.index_at(p.y)
                    };
                    let (shift, ctrl) = (mods.shift, mods.command || mods.ctrl);
                    if shift
                        && self.editor.pick_header_axis.is_some_and(|(was_col, _)| was_col == is_col)
                        && self.editor.pick_span.is_some()
                    {
                        let (_, anchor) = self.editor.pick_header_axis.unwrap();
                        let label = self.qualify_pick_header(is_col, anchor, idx);
                        if !self.insert_picked_label(&label, false) {
                            return None;
                        }
                        let (lo, hi) = (anchor.min(idx), anchor.max(idx));
                        self.editor.pick_anchor = None;
                        self.editor.pick_rect = Some(if is_col {
                            (0u32, lo, 1_048_575u32, hi)
                        } else {
                            (lo, 0u32, hi, 16_383u32)
                        });
                        self.editor.pick_drag = FormulaPickDrag::Header;
                        self.status = format!("已插入引用 {label}");
                    } else {
                        let rect = if is_col {
                            (0u32, idx, 1_048_575u32, idx)
                        } else {
                            (idx, 0u32, idx, 16_383u32)
                        };
                        let label = self.qualify_pick_header(is_col, idx, idx);
                        if !self.insert_picked_label(&label, ctrl) {
                            return None;
                        }
                        self.editor.pick_anchor = None;
                        self.editor.pick_header_axis = Some((is_col, idx));
                        self.editor.pick_rect = Some(rect);
                        self.editor.pick_drag = FormulaPickDrag::Header;
                        self.status = format!("已插入引用 {label}");
                    }
                    header_ref_done = true;
                }
            }
        }
        // A rejected draft must keep its original cell and sheet coordinates.
        // UI-11.3：仅在公式光标处于合法引用槽位或函数向导拾取时不提交；完整公式末尾/非引用槽位点击网格或表头直接提交并转移焦点。
        let interact_on_editor = editor_hit_rect
            .is_some_and(|r| resp.interact_pointer_pos().is_some_and(|p| r.contains(p)))
            || self
                .editing
                .as_ref()
                .and_then(|ed| ed.selection_format_rect)
                .is_some_and(|r| resp.interact_pointer_pos().is_some_and(|p| r.contains(p)));
        if grid_input_enabled
            && (resp.clicked() || resp.drag_started() || resp.dragged())
            && !interact_on_editor
            && !resp
                .interact_pointer_pos()
                .is_some_and(|p| pointer_over_formula_help(ctx, p))
            && self.editing.is_some()
            && self.editor.wiz_pick.is_none()
            && !can_pick_formula_ref
            && self.editor.pick_drag == FormulaPickDrag::None
        {
            if !self.finish_edit_for_sheet_command() {
                return None;
            }
            for id in [egui::Id::new("fx_edit"), egui::Id::new("grid_edit")] {
                if ctx.memory(|m| m.has_focus(id)) {
                    ctx.memory_mut(|m| m.surrender_focus(id));
                }
                ui_kit::reset_text_edit_ime_state(ctx, id);
            }
            self.editor.idle_ime_composing = false;
            ctx.memory_mut(|m| m.stop_text_input());
        }

        // UI-11.5：按住列标/行号拖动 = 把整列/整行引用扩成 `B:D` / `2:5`（跨表带表名）。
        // 仅允许由本轮有效表头按下启动的 `FormulaPickDrag::Header` 会话扩选，杜绝残留锚点误触发。
        let editing_formula_for_drag = self.editor.wiz_pick.is_none()
            && self
                .editing
                .as_ref()
                .is_some_and(|ed| ed.buf.starts_with('='));
        if grid_input_enabled
            && editing_formula_for_drag
            && self.editor.pick_drag == FormulaPickDrag::Header
            && self.editor.pick_header_axis.is_some()
            && self.editor.pick_span.is_some()
            && ui.input(|i| i.pointer.primary_released() || (i.pointer.primary_down() && !i.pointer.primary_pressed()))
        {
            let (is_col, anchor) = self.editor.pick_header_axis.unwrap();
            let pressed_in_hdr = ui.ctx().input(|i| i.pointer.press_origin()).is_some_and(|op| {
                !self.interaction.ctx_rects.iter().any(|r| r.contains(op))
                    && !self.pivot_ui.overlay_hit_rects.iter().any(|r| r.contains(op))
                    && !ui_kit::pointer_over_floating_window(ctx, op)
                    && !pointer_over_formula_help(ctx, op)
                    && resp.rect.contains(op)
                    && if is_col {
                        view.in_col_header(op)
                    } else {
                        view.in_row_header(op)
                    }
            });
            let released = ui.input(primary_release).map(|(p, _)| p);
            if pressed_in_hdr || released.is_some() {
                if let Some(p) = released.or_else(|| ui.ctx().pointer_interact_pos()) {
                    if resp.rect.contains(p) {
                        let cur = if is_col {
                            let x = p.x.clamp(origin.x + head_w + 1.0, (origin.x + avail.x - 1.0).max(origin.x + head_w + 1.0));
                            view.x.index_at(x)
                        } else {
                            let y = p.y.clamp(origin.y + hh + 1.0, (origin.y + avail.y - 1.0).max(origin.y + hh + 1.0));
                            view.y.index_at(y)
                        };
                        let (lo, hi) = (anchor.min(cur), anchor.max(cur));
                        let new_rect = if is_col {
                            (0u32, lo, 1_048_575u32, hi)
                        } else {
                            (lo, 0u32, hi, 16_383u32)
                        };
                        if self.editor.pick_rect != Some(new_rect) {
                            let label = self.qualify_pick_header(is_col, anchor, cur);
                            if !self.insert_picked_label(&label, false) {
                                return None;
                            }
                            self.editor.pick_rect = Some(new_rect);
                            self.status = format!("已插入引用 {label}");
                        }
                        let past_deadzone = ui
                            .ctx()
                            .input(|i| i.pointer.press_origin())
                            .is_none_or(|op| op.distance(p) >= GRID_DRAG_SELECT_DEADZONE_PX);
                        if released.is_none() && (lo != hi || past_deadzone) {
                            let hud_kind = if is_col {
                                headers::SelectionDragHudKind::WholeCols {
                                    cols: hi - lo + 1,
                                    visible_cols: headers::cached_axis_visible_count(
                                        ctx, view.x.axis, lo, hi, "sel_hud_vis_c",
                                    ),
                                    deselect: false,
                                }
                            } else {
                                headers::SelectionDragHudKind::WholeRows {
                                    rows: hi - lo + 1,
                                    visible_rows: headers::cached_axis_visible_count(
                                        ctx, view.y.axis, lo, hi, "sel_hud_vis_r",
                                    ),
                                    deselect: false,
                                }
                            };
                            headers::paint_selection_drag_hud(ctx, p, hud_kind);
                        }
                    }
                }
            }
        }

        // 拖动行号/列标：画插入线，松开就移动整行整列
        if let Some((is_rows, from, n)) = self.interaction.header_move {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            if let Some(p) = ui.ctx().pointer_interact_pos() {
                let mut drop = if is_rows { view.y.index_at(p.y) } else { view.x.index_at(p.x) };
                // 落在格子的后半段就插到它后面
                let frac = if is_rows {
                    (p.y - view.y.position(drop)).max(0.0) / rows.size(drop).max(1.0)
                } else {
                    (p.x - view.x.position(drop)).max(0.0) / cols.size(drop).max(1.0)
                };
                if frac > 0.5 {
                    drop += 1;
                }
                let (head_lo, head_hi, total) = if is_rows {
                    (origin.x, origin.x + head_w, 1_048_576u32)
                } else {
                    (origin.y, origin.y + hh, 16_384u32)
                };
                let _ = (head_lo, head_hi);
                let drop = drop.min(total);
                // 插入线
                let line = if is_rows {
                    let y = view.y.position(drop);
                    egui::Rect::from_min_max(
                        egui::pos2(origin.x, y - 1.0),
                        egui::pos2(origin.x + avail.x, y + 1.0),
                    )
                } else {
                    let x = view.x.position(drop);
                    egui::Rect::from_min_max(
                        egui::pos2(x - 1.0, origin.y),
                        egui::pos2(x + 1.0, origin.y + avail.y),
                    )
                };
                painter.rect_filled(line, 0.0, theme::palette().info_fg);
                if resp.drag_stopped() {
                    self.interaction.header_move = None;
                    self.move_axis_headers(is_rows, from, n, drop);
                }
            }
        } else if resp.drag_stopped() {
            // 没有移动状态时不做处理（留给其它分支）
        }

        // 拖动选区边框 = 移动单元格（Excel 的基础操作；仅允许消费按下当帧已命中既有选区边框的快照，
        // 编辑中、取消态或已进入普通点选/框选按下态均不得抢夺拖动）
        if self.interaction.drag_cancelled_until_release
            || self.editing.is_some()
            || !grid_input_enabled
            || self.interaction.grid_press.is_some()
            || self.interaction.col_drag.is_some()
            || self.interaction.row_drag.is_some()
            || self.interaction.chart_drag.is_some()
            || self.interaction.pic_drag.is_some()
            || self.interaction.tb_drag.is_some()
            || self.interaction.fill_drag.is_some()
            || self.interaction.header_move.is_some()
        {
            self.interaction.cell_move_armed = None;
        }
        if grid_input_enabled
            && !self.interaction.drag_cancelled_until_release
            && self.editing.is_none()
            && resp.drag_started()
            && self.interaction.grid_press.is_none()
            && self.interaction.col_drag.is_none()
            && self.interaction.row_drag.is_none()
            && self.interaction.chart_drag.is_none()
            && self.interaction.pic_drag.is_none()
            && self.interaction.tb_drag.is_none()
            && self.interaction.fill_drag.is_none()
            && self.interaction.header_move.is_none()
        {
            if let Some(mut armed) = self.interaction.cell_move_armed.take() {
                if armed.origin_rect == sel_visual_rect {
                    armed.copy = armed.copy || ui.input(|i| i.modifiers.command);
                    self.interaction.cell_move = Some(armed);
                }
            }
        }
        if self.interaction.cell_move.is_none() && self.interaction.cell_move_armed.is_some() {
            if ui.input(|i| i.pointer.primary_down()) {
                // 已按在既有选区边框上、尚未跨过 egui 6px 拖动阈值前保持四向抓取光标，避免 3~6px 之间闪回十字
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            } else {
                self.interaction.cell_move_armed = None;
            }
        }
        if let Some(mut drag) = self.interaction.cell_move {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            let released = ui.input(primary_release);
            let down = released.is_none() && ui.input(|i| i.pointer.primary_down());
            let mods = released.map(|(_, mods)| mods).unwrap_or_else(|| ui.input(|i| i.modifiers));
            let mut autoscrolled = false;
            let mut final_delta = (0i64, 0i64);
            if let Some(p) = released.map(|(p, _)| p)
                .or_else(|| resp.interact_pointer_pos()).or_else(|| ui.ctx().pointer_interact_pos())
            {
                if down {
                    let dt = ui.input(|i| i.stable_dt);
                    let delta = edge_autoscroll(p, grid_content_rect, dt);
                    if delta.length_sq() > 0.01 {
                        self.interaction.scroll_target = None;
                        self.doc.view.scroll.x = (self.doc.view.scroll.x + delta.x).max(0.0);
                        self.doc.view.scroll.y = (self.doc.view.scroll.y + delta.y).max(0.0);
                        autoscrolled = true;
                        ctx.request_repaint();
                    }
                }
                let cp = egui::pos2(
                    p.x.clamp(grid_content_rect.left() + 1.0, grid_content_rect.right() - 1.0),
                    p.y.clamp(grid_content_rect.top() + 1.0, grid_content_rect.bottom() - 1.0),
                );
                let target_cell = (view.y.index_at(cp.y), view.x.index_at(cp.x));
                final_delta = drag.update_and_delta(p, target_cell, autoscrolled);
                let (dr, dc) = if mods.shift {
                    crate::fill_ops::shift_insert_delta(final_delta.0, final_delta.1)
                } else {
                    final_delta
                };
                if dr != 0 || dc != 0 {
                    // 目标位置画清晰的虚线预览框，拖的时候能明确看见落点并提示 Esc 取消
                    let (r1, c1, r2, c2) = drag.origin_rect;
                    let nr1 = (r1 as i64 + dr).max(0) as u32;
                    let nc1 = (c1 as i64 + dc).max(0) as u32;
                    let nr2 = nr1 + (r2 - r1);
                    let nc2 = nc1 + (c2 - c1);
                    let g = Rect::from_min_max(
                        egui::pos2(view.x.position(nc1), view.y.position(nr1)),
                        egui::pos2(view.x.end_position(nc2), view.y.end_position(nr2)),
                    );
                    let ghost_painter = painter.with_clip_rect(grid_content_rect.intersect(painter.clip_rect()));
                    let pal = theme::palette();
                    let accent = pal.accent;
                    ghost_painter.rect_filled(g, 0.0, accent.gamma_multiply(0.09));
                    ghost_painter.add(egui::Shape::dashed_line(
                        &[g.left_top(), g.right_top(), g.right_bottom(), g.left_bottom(), g.left_top()],
                        Stroke::new(2.0_f32, pal.text_weak),
                        5.0,
                        3.0,
                    ));
                    let verb = if mods.shift {
                        "插入移动到"
                    } else if drag.copy || mods.command {
                        "复制到"
                    } else {
                        "移动到"
                    };
                    let dest = if (nr1, nc1) == (nr2, nc2) {
                        cell_name(nr1, nc1)
                    } else {
                        format!("{}:{}", cell_name(nr1, nc1), cell_name(nr2, nc2))
                    };
                    self.status = format!("{verb} {dest}（按 Esc 取消）");
                }
            }
            if resp.drag_stopped() || !down {
                self.interaction.cell_move = None;
                let (dr, dc) = final_delta;
                if dr != 0 || dc != 0 {
                    // 松开这一刻的 Ctrl/Shift 状态说了算（按下时的可能晚一帧才到）
                    if mods.shift {
                        self.shift_insert_by(dr, dc);
                    } else if drag.copy || mods.command {
                        self.copy_selection_by(dr, dc);
                    } else {
                        self.move_selection_by(dr, dc);
                    }
                }
            } else {
                self.interaction.cell_move = Some(drag);
            }
        }

        // 拖拽框选（正在拖列宽/行高/边框/填充柄或刚按 Esc 取消拖拽时不要改选区）
        // 焦点：按下后超过 3px 死区即跟着指针扩，既消除快速点按微抖闪选两格，又保持拖选跟手。
        // A header resize starts before col_drag/row_drag is initialized. Only
        // a press that began in the cell area (not on border/handle/overlay/object) may extend selection.
        let press_origin = ui.input(|i| i.pointer.press_origin());
        let body_drag = resp.dragged()
            && self.interaction.cell_move_armed.is_none()
            && press_origin.is_some_and(|p| {
                p.x >= origin.x + head_w
                    && p.y >= origin.y + hh
                    && (self.interaction.grid_press.is_some()
                        || (self.clipboard.format_painter.is_none() && !(self.editing.is_none()
                            && (hit_zones.hit_selection_border(p) || hit_zones.hit_fill_handle(p)))))
                    && !self.pointer_over_canvas_object(view, tb_rects, p)
                    && !self.interaction.ctx_rects.iter().any(|r| r.contains(p))
                    && !self.pivot_ui.overlay_hit_rects.iter().any(|r| r.contains(p))
                    && self
                        .hit_filter_arrow_at(
                            ui,
                            ctx,
                            surface,
                            filter_headers,
                            tb_rects,
                            editor_hit_rect,
                            p,
                        )
                        .is_none()
                    && !(self.editing.is_some() && pointer_over_formula_help(ctx, p))
            });
        // 超链接格普通左键按下后：拖动超出死区或长按满阈值时转为普通选中/拖选，不触发跳转（对齐 Excel / WPS）。
        if grid_input_enabled
            && !self.interaction.drag_cancelled_until_release
            && ui.input(|i| i.pointer.primary_down())
            && let GridPressMode::Hyperlink {
                anchor,
                ctrl: false,
                press_time,
                press_pos,
            } = self.interaction.grid_press_mode
        {
            let now = ui.input(|i| i.time);
            let cur_pos = resp
                .interact_pointer_pos()
                .or_else(|| ui.ctx().pointer_interact_pos());
            let dragged = cur_pos.is_some_and(|pos| {
                press_pos.distance(pos) >= HYPERLINK_DRAG_SELECT_DEADZONE_PX
            });
            let held = now - press_time >= HYPERLINK_HOLD_SELECT_SECS;
            if dragged || held {
                if self.sel_blocked_at(anchor.0, anchor.1) {
                    self.block_selection();
                    self.clear_grid_press();
                } else {
                    self.select_single_cell_replace(anchor);
                    self.interaction.grid_press = Some(anchor);
                    self.interaction.grid_press_mode = GridPressMode::Replace { anchor };
                    self.on_pivot_cell_clicked();
                    ctx.request_repaint();
                }
            } else {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                let remaining = (HYPERLINK_HOLD_SELECT_SECS - (now - press_time)).max(0.016);
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(remaining));
            }
        }
        let dragging_sel = !matches!(
            self.interaction.grid_press_mode,
            GridPressMode::Hyperlink { .. } | GridPressMode::FilterArrow
        ) && (body_drag || (self.interaction.grid_press.is_some() && ui.input(|i| i.pointer.primary_down())));
        if grid_input_enabled
            && !self.interaction.drag_cancelled_until_release
            && (self.editing.is_none() || self.editor.wiz_pick.is_some())
            && dragging_sel
            && self.interaction.tb_drag.is_none()
            && self.interaction.fill_drag.is_none()
            && self.interaction.col_drag.is_none()
            && self.interaction.row_drag.is_none()
            && self.interaction.chart_drag.is_none()
            && self.interaction.pic_drag.is_none()
            && self.interaction.cell_move.is_none()
        {
            if let Some(pos) = resp.interact_pointer_pos().or_else(|| ui.ctx().pointer_interact_pos()) {
                let past_deadzone = body_drag
                    || press_origin.is_none_or(|op| op.distance(pos) >= GRID_DRAG_SELECT_DEADZONE_PX);
                if past_deadzone {
                    let dt = ui.input(|i| i.stable_dt);
                    let delta = edge_autoscroll(pos, grid_content_rect, dt);
                    if delta.length_sq() > 0.01 {
                        self.interaction.scroll_target = None;
                        self.doc.view.scroll.x = (self.doc.view.scroll.x + delta.x).max(0.0);
                        self.doc.view.scroll.y = (self.doc.view.scroll.y + delta.y).max(0.0);
                        ctx.request_repaint();
                    }
                    let cp = egui::pos2(
                        pos.x.clamp(grid_content_rect.left() + 1.0, grid_content_rect.right() - 1.0),
                        pos.y.clamp(grid_content_rect.top() + 1.0, grid_content_rect.bottom() - 1.0),
                    );
                    let c = view.x.index_at(cp.x);
                    let r = view.y.index_at(cp.y);
                    let press_mode = std::mem::replace(&mut self.interaction.grid_press_mode, GridPressMode::None);
                    let mut press_mode = press_mode;
                    let mut hud_rect_info: Option<(CellRect, bool)> = None;
                    match &mut press_mode {
                        GridPressMode::CtrlDeselect {
                            anchor,
                            before_sel,
                            before_sel_end,
                            before_nav_rect,
                            before_extra,
                            before_rects,
                            last_cut,
                        } => {
                            let cut = self.expand_merge_closure_rect(normalize_cell_rect(*anchor, (r, c)));
                            // 鼠标静止（扣除矩形未变）时不重复扣除、不 bump extra_sel_rev、不请求重绘
                            if ctrl_deselect_cut_changed(last_cut, cut) {
                                self.apply_deselect_from_snapshot(
                                    before_rects,
                                    cut,
                                    *before_sel,
                                    *before_sel_end,
                                    *before_nav_rect,
                                    before_extra,
                                );
                                ctx.request_repaint();
                            }
                            let anchor_rect = self.expand_single_merge_rect((anchor.0, anchor.1, anchor.0, anchor.1));
                            if cut != anchor_rect {
                                hud_rect_info = Some((cut, true));
                            }
                        }
                        GridPressMode::ShiftExtend { anchor } => {
                            let prev = (self.sel, self.sel_end, self.interaction.nav_rect);
                            if self.apply_selection_span(*anchor, (r, c), true)
                                && (self.sel, self.sel_end, self.interaction.nav_rect) != prev
                            {
                                ctx.request_repaint();
                            }
                            let rect = self.expand_single_merge_rect(self.sel_rect());
                            if rect.2 > rect.0 || rect.3 > rect.1 {
                                hud_rect_info = Some((rect, false));
                            }
                        }
                        GridPressMode::Replace { anchor }
                        | GridPressMode::CtrlAdd { anchor } => {
                            // 拖选按完整合并闭包检查：既防中间禁选格，又保证跨合并单元格时自动包住最后一块完整合并区域
                            let prev = (self.sel, self.sel_end, self.interaction.nav_rect);
                            if self.apply_selection_span(*anchor, (r, c), false)
                                && (self.sel, self.sel_end, self.interaction.nav_rect) != prev
                            {
                                ctx.request_repaint();
                            }
                            let rect = self.expand_single_merge_rect(self.sel_rect());
                            let anchor_rect = self.expand_single_merge_rect((anchor.0, anchor.1, anchor.0, anchor.1));
                            if rect != anchor_rect && (rect.2 > rect.0 || rect.3 > rect.1) {
                                hud_rect_info = Some((rect, false));
                            }
                        }
                        GridPressMode::CtrlShiftExtend { anchor } => {
                            let prev = (self.sel, self.sel_end, self.interaction.nav_rect);
                            if self.apply_selection_span(*anchor, (r, c), false)
                                && (self.sel, self.sel_end, self.interaction.nav_rect) != prev
                            {
                                ctx.request_repaint();
                            }
                            let rect = self.expand_single_merge_rect(self.sel_rect());
                            if rect.2 > rect.0 || rect.3 > rect.1 {
                                hud_rect_info = Some((rect, false));
                            }
                        }
                        GridPressMode::None => {
                            let anchor = self.sel;
                            let prev = (self.sel, self.sel_end, self.interaction.nav_rect);
                            if self.apply_selection_span(anchor, (r, c), false)
                                && (self.sel, self.sel_end, self.interaction.nav_rect) != prev
                            {
                                ctx.request_repaint();
                            }
                            let rect = self.expand_single_merge_rect(self.sel_rect());
                            if rect.2 > rect.0 || rect.3 > rect.1 {
                                hud_rect_info = Some((rect, false));
                            }
                        }
                        GridPressMode::Hyperlink { .. } | GridPressMode::FilterArrow => {}
                    }
                    self.interaction.grid_press_mode = press_mode;
                    if ui.input(|i| i.pointer.primary_down())
                        && let Some(((hr1, hc1, hr2, hc2), deselect)) = hud_rect_info
                    {
                        let hud_kind = headers::SelectionDragHudKind::Cells {
                            rows: hr2 - hr1 + 1,
                            cols: hc2 - hc1 + 1,
                            visible_rows: headers::cached_axis_visible_count(
                                ctx, view.y.axis, hr1, hr2, "sel_hud_vis_r",
                            ),
                            visible_cols: headers::cached_axis_visible_count(
                                ctx, view.x.axis, hc1, hc2, "sel_hud_vis_c",
                            ),
                            deselect,
                        };
                        headers::paint_selection_drag_hud(ctx, pos, hud_kind);
                    }
                }
            }
        }

        // 悬停在选区边框：给四向移动光标（与按下锁定移动的 SelectionHitZones 完全一致，所见即所得）
        if grid_input_enabled
            && self.clipboard.format_painter.is_none()
            && self.editing.is_none()
            && self.interaction.grid_press.is_none()
            && self.interaction.cell_move.is_none()
            && self.interaction.cell_move_armed.is_none()
            && self.interaction.fill_drag.is_none()
            && self.interaction.col_drag.is_none()
            && self.interaction.row_drag.is_none()
            && resp.hovered()
        {
            if let Some(p) = resp.hover_pos() {
                let over_overlay = self.interaction.ctx_rects.iter().any(|r| r.contains(p))
                    || self.pivot_ui.overlay_hit_rects.iter().any(|r| r.contains(p))
                    || ui_kit::pointer_over_floating_window(ctx, p)
                    || (self.editing.is_some() && pointer_over_formula_help(ctx, p))
                    || ui
                        .ctx()
                        .layer_id_at(p)
                        .is_some_and(|lid| lid.order > ui.layer_id().order);
                let shift_outer = ui.input(|i| i.modifiers.shift) && !hit_zones.sel_rect.contains(p);
                if !over_overlay
                    && !shift_outer
                    && !self.pointer_over_canvas_object(view, tb_rects, p)
                    && self
                        .hit_filter_arrow_at(
                            ui,
                            ctx,
                            surface,
                            filter_headers,
                            tb_rects,
                            editor_hit_rect,
                            p,
                        )
                        .is_none()
                    && hit_zones.hit_selection_border(p)
                {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                }
            }
        }

        Some(header_ref_done)
    }

    fn multi_whole_axis_selection_contains(&self, is_col: bool, idx: u32) -> bool {
        let rects = self.sel_rects();
        let spans: Vec<(u32, u32)> = if is_col {
            rects
                .iter()
                .filter(|&&(r1, _, r2, _)| r1 == 0 && r2 >= 1_000_000)
                .map(|&(_, c1, _, c2)| (c1.min(c2), c1.max(c2)))
                .collect()
        } else {
            rects
                .iter()
                .filter(|&&(_, c1, _, c2)| c1 == 0 && c2 >= sheetcore::sync::MAX_COLS - 1)
                .map(|&(r1, _, r2, _)| (r1.min(r2), r1.max(r2)))
                .collect()
        };
        let is_multi = spans.len() > 1 || spans.iter().any(|&(lo, hi)| hi > lo);
        is_multi && spans.iter().any(|&(lo, hi)| idx >= lo && idx <= hi)
    }

    fn autofit_header_divider_on_double_click(
        &mut self,
        ctx: &egui::Context,
        is_col: bool,
        idx: u32,
    ) {
        self.interaction.resize_ranges = None;
        if is_col {
            self.interaction.col_drag = None;
        } else {
            self.interaction.row_drag = None;
        }
        if self.multi_whole_axis_selection_contains(is_col, idx) {
            if is_col {
                self.autofit_sel_cols(ctx);
            } else {
                self.autofit_sel_rows(ctx);
            }
        } else if is_col {
            self.autofit_col(ctx, idx);
        } else {
            self.autofit_row(ctx, idx);
        }
    }

    pub(super) fn handle_grid_headers(
        &mut self, ui: &mut egui::Ui, ctx: &egui::Context, surface: &GridSurface,
        grid_input_enabled: bool, header_ref_done: bool, secondary_in_head: bool,
        axes: (&std::sync::Arc<sheetcore::layout::Axis>, &std::sync::Arc<sheetcore::layout::Axis>),
        hidden_gaps: &headers::HiddenHeaderGaps,
        paste_badge_rects: [Option<Rect>; 2],
    ) -> bool {
        let view = surface.view;
        let resp = surface.response;
        let origin = surface.view.rect.min;
        let head_w = surface.view.header.x;
        let hh = surface.view.header.y;
        let (base_cols, base_rows) = axes;
        let ctrl_held_now = ui.input(|i| i.modifiers.command || i.modifiers.ctrl);
        let editing_formula = self.can_mouse_pick_formula_ref(ctrl_held_now);
        let mut header_painter_applied = false;
        // 表头边界拖拽：列宽 / 行高（含隐藏双线展开与拉到最小隐藏）；表头本体：点选 / Shift+点连续多选 / Ctrl+点追加 / 拖选 / Shift+拖已选整行整列移动
        if grid_input_enabled {
            let edge_zone = 4.5;
            let (cur_sr1, cur_sc1, cur_sr2, cur_sc2) = self.sel_rect();
            let whole_cols_sel = cur_sr1 == 0 && cur_sr2 == sheetcore::sync::MAX_ROWS - 1;
            let whole_rows_sel = cur_sc1 == 0 && cur_sc2 == sheetcore::sync::MAX_COLS - 1;
            if resp.hovered() {
                if let Some(p) = ui.ctx().pointer_interact_pos() {
                    let in_col_head = view.in_col_header(p);
                    let in_row_head = view.in_row_header(p);
                    let shift_held = ui.ctx().input(|i| i.modifiers.shift);
                    if in_col_head {
                        if editing_formula {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        } else {
                            let gaps = hidden_gaps.col_gaps_at(view, p.x);
                            match headers::hit_header_divider(p.x, gaps, &view.x, origin.x + head_w, edge_zone) {
                                Some(headers::HeaderDividerHit::HiddenGap(_))
                                | Some(headers::HeaderDividerHit::ResizeVisible { .. }) => {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                                }
                                None => {
                                    let c = view.x.index_at((p.x - 1.0).max(origin.x + head_w));
                                    if shift_held && whole_cols_sel && c >= cur_sc1 && c <= cur_sc2 {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                                    } else {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                }
                            }
                        }
                    } else if in_row_head {
                        if editing_formula {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        } else {
                            let gaps = hidden_gaps.row_gaps_at(view, p.y);
                            match headers::hit_header_divider(p.y, gaps, &view.y, origin.y + hh, edge_zone) {
                                Some(headers::HeaderDividerHit::HiddenGap(gap)) => {
                                    if headers::expand_drag_target_in_gap(
                                        self.wb.sheet(self.sheet_idx),
                                        false,
                                        gap,
                                    )
                                    .is_some()
                                    {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
                                    } else {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::Default);
                                    }
                                }
                                Some(headers::HeaderDividerHit::ResizeVisible { .. }) => {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
                                }
                                None => {
                                    let r = view.y.index_at((p.y - 1.0).max(origin.y + hh));
                                    if shift_held && whole_rows_sel && r >= cur_sr1 && r <= cur_sr2 {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                                    } else {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if resp.drag_started()
                && !self.interaction.drag_cancelled_until_release
                && !header_ref_done
                && !editing_formula
                && self.interaction.chart_drag.is_none()
                && self.interaction.pic_drag.is_none()
            {
                // drag_started 在指针已经移动后才触发，起点要用按下时的位置
                let press = ui
                    .ctx()
                    .input(|i| i.pointer.press_origin())
                    .or_else(|| resp.interact_pointer_pos());
                let (shift_held, ctrl_held) = ui.ctx().input(|i| {
                    (i.modifiers.shift, i.modifiers.command || i.modifiers.ctrl)
                });
                if let Some(p) = press {
                    let in_col_head = view.in_col_header(p);
                    let in_row_head = view.in_row_header(p);
                    if in_col_head {
                        let gaps = hidden_gaps.col_gaps_at(view, p.x);
                        match headers::hit_header_divider(p.x, gaps, &view.x, origin.x + head_w, edge_zone + 1.0) {
                            Some(headers::HeaderDividerHit::HiddenGap(gap)) => {
                                if !self.edit_blocked()
                                    && !self.prot_denied(sheetcore::protection::ProtOp::FormatColumns, "调整列宽")
                                    && let Some(target_c) = headers::expand_drag_target_in_gap(
                                        self.wb.sheet(self.sheet_idx),
                                        true,
                                        gap,
                                    )
                                {
                                    let stored_w = self.wb.sheet(self.sheet_idx).cols.size(target_c);
                                    self.bind_layout_drag();
                                    self.interaction.col_drag = Some(AxisDrag {
                                        preview: None,
                                        anchor: target_c,
                                        targets: std::sync::Arc::from([(target_c, stored_w)]),
                                        start_pos: p.x,
                                        start_size: 0.0,
                                        unhiding: true,
                                    });
                                }
                            }
                            Some(headers::HeaderDividerHit::ResizeVisible { index: c, .. }) => {
                                // 记模型宽度；若当前选中了包含 c 的连续多整列，保持多列选区并同步拖动全部选中列宽
                                let raw_w = self.wb.sheet(self.sheet_idx).cols.size(c);
                                let Some(targets) = self.axis_drag_targets(c, true) else { return true };
                                self.bind_layout_drag();
                                self.interaction.col_drag = Some(AxisDrag {
                                    preview: None,
                                    anchor: c,
                                    targets,
                                    start_pos: p.x,
                                    start_size: raw_w,
                                    unhiding: false,
                                });
                            }
                            None => {
                                let c = view.x.index_at((p.x - 1.0).max(origin.x + head_w));
                                if shift_held && !ctrl_held && whole_cols_sel && c >= cur_sc1 && c <= cur_sc2 {
                                    // Shift+拖动已选整列列标：整列移动
                                    self.interaction.header_move = Some((false, cur_sc1, cur_sc2 - cur_sc1 + 1));
                                } else if shift_held {
                                    // Shift+按下未选列标并拖动：以原锚点连续扩选多列（防止手抖误触发移列）
                                    let anchor = self.sel.1;
                                    if self.select_axis_header(c, true, ctrl_held, true) {
                                        if self.editing.is_none() && self.editor.wiz_pick.is_none() {
                                            self.release_grid_widget_focus(ctx);
                                        }
                                        self.interaction.header_sel_drag = Some(HeaderSelDrag {
                                            is_row: false,
                                            anchor,
                                            deselect: None,
                                            last_cur: None,
                                        });
                                        ctx.request_repaint();
                                    }
                                } else {
                                    // WPS/Excel 默认：列头拖选连续多列（按住 Ctrl 时保留已有选区；落在已选整列上则进入反选拖选）
                                    let target = (0, c, sheetcore::sync::MAX_ROWS - 1, c);
                                    let deselect_snap = if ctrl_held && self.editor.wiz_pick.is_none() {
                                        let before_rects = self.expanded_sel_rects();
                                        rect_fully_covered_by(target, &before_rects).then(|| {
                                            HeaderDeselectSnapshot {
                                                before_sel: self.sel,
                                                before_sel_end: self.sel_end,
                                                before_nav_rect: self.interaction.nav_rect,
                                                before_extra: self.doc.view.extra_sel.clone(),
                                                before_rects,
                                            }
                                        })
                                    } else {
                                        None
                                    };
                                    if self.select_axis_header(c, true, ctrl_held, false) {
                                        if self.editing.is_none() && self.editor.wiz_pick.is_none() {
                                            self.release_grid_widget_focus(ctx);
                                        }
                                        self.interaction.header_sel_drag = Some(HeaderSelDrag {
                                            is_row: false,
                                            anchor: c,
                                            deselect: deselect_snap,
                                            last_cur: None,
                                        });
                                        if self.editor.wiz_pick.is_some() {
                                            self.editor.wiz_pick_armed = true;
                                        }
                                        ctx.request_repaint();
                                    }
                                }
                            }
                        }
                    } else if in_row_head {
                        let gaps = hidden_gaps.row_gaps_at(view, p.y);
                        match headers::hit_header_divider(p.y, gaps, &view.y, origin.y + hh, edge_zone + 1.0) {
                            Some(headers::HeaderDividerHit::HiddenGap(gap)) => {
                                if !self.edit_blocked()
                                    && !self.prot_denied(sheetcore::protection::ProtOp::FormatRows, "调整行高")
                                {
                                    if let Some(target_r) = headers::expand_drag_target_in_gap(
                                        self.wb.sheet(self.sheet_idx),
                                        false,
                                        gap,
                                    ) {
                                        let stored_h = self.wb.sheet(self.sheet_idx).rows.size(target_r);
                                        self.bind_layout_drag();
                                        self.interaction.row_drag = Some(AxisDrag {
                                            preview: None,
                                            anchor: target_r,
                                            targets: std::sync::Arc::from([(target_r, stored_h)]),
                                            start_pos: p.y,
                                            start_size: 0.0,
                                            unhiding: true,
                                        });
                                    } else {
                                        self.status = "这些行由筛选隐藏，请通过筛选按钮恢复".into();
                                    }
                                }
                            }
                            Some(headers::HeaderDividerHit::ResizeVisible { index: r, .. }) => {
                                let raw_h = self.wb.sheet(self.sheet_idx).rows.size(r);
                                let Some(targets) = self.axis_drag_targets(r, false) else { return true };
                                self.bind_layout_drag();
                                self.interaction.row_drag = Some(AxisDrag {
                                    preview: None,
                                    anchor: r,
                                    targets,
                                    start_pos: p.y,
                                    start_size: raw_h,
                                    unhiding: false,
                                });
                            }
                            None => {
                                let r = view.y.index_at((p.y - 1.0).max(origin.y + hh));
                                if shift_held && !ctrl_held && whole_rows_sel && r >= cur_sr1 && r <= cur_sr2 {
                                    // Shift+拖动已选整行行号：整行移动
                                    self.interaction.header_move = Some((true, cur_sr1, cur_sr2 - cur_sr1 + 1));
                                } else if shift_held {
                                    // Shift+按下未选行号并拖动：以原锚点连续扩选多行（防止手抖误触发移行）
                                    let anchor = self.sel.0;
                                    if self.select_axis_header(r, false, ctrl_held, true) {
                                        if self.editing.is_none() && self.editor.wiz_pick.is_none() {
                                            self.release_grid_widget_focus(ctx);
                                        }
                                        self.interaction.header_sel_drag = Some(HeaderSelDrag {
                                            is_row: true,
                                            anchor,
                                            deselect: None,
                                            last_cur: None,
                                        });
                                        ctx.request_repaint();
                                    }
                                } else {
                                    // WPS/Excel 默认：行头拖选连续多行（按住 Ctrl 时保留已有选区；落在已选整行上则进入反选拖选）
                                    let target = (r, 0, r, sheetcore::sync::MAX_COLS - 1);
                                    let deselect_snap = if ctrl_held && self.editor.wiz_pick.is_none() {
                                        let before_rects = self.expanded_sel_rects();
                                        rect_fully_covered_by(target, &before_rects).then(|| {
                                            HeaderDeselectSnapshot {
                                                before_sel: self.sel,
                                                before_sel_end: self.sel_end,
                                                before_nav_rect: self.interaction.nav_rect,
                                                before_extra: self.doc.view.extra_sel.clone(),
                                                before_rects,
                                            }
                                        })
                                    } else {
                                        None
                                    };
                                    if self.select_axis_header(r, false, ctrl_held, false) {
                                        if self.editing.is_none() && self.editor.wiz_pick.is_none() {
                                            self.release_grid_widget_focus(ctx);
                                        }
                                        self.interaction.header_sel_drag = Some(HeaderSelDrag {
                                            is_row: true,
                                            anchor: r,
                                            deselect: deselect_snap,
                                            last_cur: None,
                                        });
                                        if self.editor.wiz_pick.is_some() {
                                            self.editor.wiz_pick_armed = true;
                                        }
                                        ctx.request_repaint();
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some(drag) = self.interaction.header_sel_drag.clone() {
                if ui.ctx().input(|i| i.pointer.any_down()) {
                    if let Some(p) = ui.ctx().pointer_interact_pos() {
                        let content_rect = Rect::from_min_max(
                            egui::pos2(origin.x + head_w, origin.y + hh),
                            resp.rect.max,
                        );
                        let dt = ui.input(|i| i.stable_dt);
                        let delta = edge_autoscroll(p, content_rect, dt);
                        let anchor = drag.anchor;
                        let cur = if drag.is_row {
                            view.y.index_at(p.y.clamp(content_rect.top() + 1.0, content_rect.bottom() - 1.0))
                        } else {
                            view.x.index_at(p.x.clamp(content_rect.left() + 1.0, content_rect.right() - 1.0))
                        };
                        // 鼠标静止时终点行/列不变：四个分支均跳过选区重算与重绘（自动滚动另行请求重绘）
                        let cur_changed = header_drag_cur_changed(drag.last_cur, cur);
                        if cur_changed {
                            if let Some(d) = self.interaction.header_sel_drag.as_mut() {
                                d.last_cur = Some(cur);
                            }
                        }
                        if drag.is_row {
                            if delta.y.abs() > 0.01 {
                                self.interaction.scroll_target = None;
                                self.doc.view.scroll.y = (self.doc.view.scroll.y + delta.y).max(0.0);
                                ctx.request_repaint();
                            }
                            if !cur_changed {
                            } else if let Some(snap) = &drag.deselect {
                                let (r1, r2) = (anchor.min(cur), anchor.max(cur));
                                self.apply_deselect_from_snapshot(
                                    &snap.before_rects,
                                    (r1, 0, r2, sheetcore::sync::MAX_COLS - 1),
                                    snap.before_sel,
                                    snap.before_sel_end,
                                    snap.before_nav_rect,
                                    &snap.before_extra,
                                );
                                ctx.request_repaint();
                            } else {
                                let new_sel = (anchor, 0);
                                let new_end = (cur, sheetcore::sync::MAX_COLS - 1);
                                if self.rect_sel_blocked(new_sel, new_end) {
                                    self.block_selection();
                                } else {
                                    self.sel = new_sel;
                                    self.sel_end = new_end;
                                    let (r1, r2) = (anchor.min(cur), anchor.max(cur));
                                    self.status = if r1 == r2 {
                                        format!("已选中第 {} 行", r1 + 1)
                                    } else {
                                        format!("已选中第 {}–{} 行", r1 + 1, r2 + 1)
                                    };
                                    ctx.request_repaint();
                                }
                            }
                        } else {
                            if delta.x.abs() > 0.01 {
                                self.interaction.scroll_target = None;
                                self.doc.view.scroll.x = (self.doc.view.scroll.x + delta.x).max(0.0);
                                ctx.request_repaint();
                            }
                            if !cur_changed {
                            } else if let Some(snap) = &drag.deselect {
                                let (c1, c2) = (anchor.min(cur), anchor.max(cur));
                                self.apply_deselect_from_snapshot(
                                    &snap.before_rects,
                                    (0, c1, sheetcore::sync::MAX_ROWS - 1, c2),
                                    snap.before_sel,
                                    snap.before_sel_end,
                                    snap.before_nav_rect,
                                    &snap.before_extra,
                                );
                                ctx.request_repaint();
                            } else {
                                let new_sel = (0, anchor);
                                let new_end = (sheetcore::sync::MAX_ROWS - 1, cur);
                                if self.rect_sel_blocked(new_sel, new_end) {
                                    self.block_selection();
                                } else {
                                    self.sel = new_sel;
                                    self.sel_end = new_end;
                                    let (c1, c2) = (anchor.min(cur), anchor.max(cur));
                                    self.status = if c1 == c2 {
                                        format!("已选中 {} 列", col_label(c1))
                                    } else {
                                        format!("已选中 {}–{} 列", col_label(c1), col_label(c2))
                                    };
                                    ctx.request_repaint();
                                }
                            }
                        }
                        let is_deselect = drag.deselect.is_some();
                        let hud_kind = if drag.is_row {
                            let (lo, hi) = if is_deselect {
                                (anchor.min(cur), anchor.max(cur))
                            } else {
                                (self.sel.0.min(self.sel_end.0), self.sel.0.max(self.sel_end.0))
                            };
                            headers::SelectionDragHudKind::WholeRows {
                                rows: hi - lo + 1,
                                visible_rows: headers::cached_axis_visible_count(
                                    ctx, view.y.axis, lo, hi, "sel_hud_vis_r",
                                ),
                                deselect: is_deselect,
                            }
                        } else {
                            let (lo, hi) = if is_deselect {
                                (anchor.min(cur), anchor.max(cur))
                            } else {
                                (self.sel.1.min(self.sel_end.1), self.sel.1.max(self.sel_end.1))
                            };
                            headers::SelectionDragHudKind::WholeCols {
                                cols: hi - lo + 1,
                                visible_cols: headers::cached_axis_visible_count(
                                    ctx, view.x.axis, lo, hi, "sel_hud_vis_c",
                                ),
                                deselect: is_deselect,
                            }
                        };
                        headers::paint_selection_drag_hud(ctx, p, hud_kind);
                    }
                } else {
                    self.interaction.header_sel_drag = None;
                    header_painter_applied = true;
                    if self.clipboard.format_painter.is_some()
                        && !editing_formula
                        && self.editing.is_none()
                        && self.editor.wiz_pick.is_none()
                        && drag.deselect.is_none()
                    {
                        self.apply_format_painter();
                        ctx.request_repaint();
                    }
                }
            }
            if self.interaction.col_drag.is_some() || self.interaction.row_drag.is_some() {
                let columns = self.interaction.col_drag.is_some();
                ui.ctx().set_cursor_icon(if columns {
                    egui::CursorIcon::ResizeHorizontal
                } else {
                    egui::CursorIcon::ResizeVertical
                });
                let base = if columns { &base_cols } else { &base_rows };
                let pointer = ctx.input(primary_release).map(|(p, _)| p).or_else(|| ctx.pointer_interact_pos());
                self.preview_axis_drag(columns, base, pointer);
                if ctx.input(|i| i.pointer.any_down()) {
                    let grid_pal = self.effective_grid_palette();
                    let guide_col = grid_pal.canvas_ui_palette().accent;
                    let guide_clip = Rect::from_min_max(
                        egui::pos2(origin.x + head_w, origin.y + hh),
                        view.rect.max,
                    )
                    .intersect(surface.painter.clip_rect());
                    let ppp = ctx.pixels_per_point().max(1.0);
                    let guide_stroke = Stroke::new((1.0 / ppp).max(1.0), guide_col);
                    if columns {
                        if let Some(d) = self.interaction.col_drag.as_ref() {
                            let edge_x = d
                                .preview
                                .as_ref()
                                .map(|(sz, _)| view.x.position(d.anchor) + sz * self.doc.view.zoom)
                                .unwrap_or_else(|| view.x.end_position(d.anchor));
                            let sx = headers::snap_hairline(edge_x, ppp);
                            if sx >= guide_clip.left() - 1.0 && sx <= guide_clip.right() + 1.0 {
                                surface.painter.with_clip_rect(guide_clip).extend(
                                    egui::Shape::dashed_line(
                                        &[
                                            egui::pos2(sx, guide_clip.top()),
                                            egui::pos2(sx, guide_clip.bottom()),
                                        ],
                                        guide_stroke,
                                        4.0,
                                        3.0,
                                    ),
                                );
                            }
                        }
                    } else if let Some(d) = self.interaction.row_drag.as_ref() {
                        let row_scale =
                            self.doc.view.zoom * crate::grid::density_row_scale(self.app.prefs.grid_density);
                        let edge_y = d
                            .preview
                            .as_ref()
                            .map(|(sz, _)| view.y.position(d.anchor) + sz * row_scale)
                            .unwrap_or_else(|| view.y.end_position(d.anchor));
                        let sy = headers::snap_hairline(edge_y, ppp);
                        if sy >= guide_clip.top() - 1.0 && sy <= guide_clip.bottom() + 1.0 {
                            surface.painter.with_clip_rect(guide_clip).extend(
                                egui::Shape::dashed_line(
                                    &[
                                        egui::pos2(guide_clip.left(), sy),
                                        egui::pos2(guide_clip.right(), sy),
                                    ],
                                    guide_stroke,
                                    4.0,
                                    3.0,
                                ),
                            );
                        }
                    }
                    if let Some(p) = pointer {
                        let tip_anchor = if columns {
                            egui::pos2(p.x + 8.0, origin.y + hh + 4.0)
                        } else {
                            egui::pos2(origin.x + head_w + 6.0, p.y - 10.0)
                        };
                        headers::paint_header_tooltip_pill(
                            ctx,
                            "header_drag_size_tooltip",
                            tip_anchor,
                            &self.status,
                        );
                    }
                } else {
                    self.finish_axis_drag(columns);
                }
            }
        }

        // 点表头：整列 / 整行 / 全选（支持 Shift 连续多选、Ctrl 追加/反选、Ctrl+Shift 组合；编辑公式时点表头用于插入引用，绝不篡改 self.sel）
        if grid_input_enabled && (resp.clicked() || resp.double_clicked()) && !header_ref_done && !editing_formula {
            if let Some(pos) = resp
                .interact_pointer_pos()
                .filter(|p| !paste_badge_rects.iter().flatten().any(|r| r.contains(*p)))
            {
                let (ctrl, shift) = ui.input(|i| (i.modifiers.command || i.modifiers.ctrl, i.modifiers.shift));
                if view.in_select_all_corner(pos) {
                    if self.rect_sel_blocked((0, 0), (1_048_575, 16_383)) {
                        self.block_selection();
                    } else {
                        if self.editing.is_none() && self.editor.wiz_pick.is_none() {
                            self.release_grid_widget_focus(ctx);
                            self.dismiss_last_paste();
                        }
                        self.doc.view.extra_sel.clear();
                        self.doc.view.bump_extra_sel_rev();
                        self.interaction.nav_rect = None;
                        self.sel = (0, 0);
                        self.sel_end = (1_048_575, 16_383);
                        self.status = "已选中全表".into();
                        if self.clipboard.format_painter.is_some()
                            && self.editing.is_none()
                            && self.editor.wiz_pick.is_none()
                        {
                            self.apply_format_painter();
                        }
                        ctx.request_repaint();
                    }
                } else if view.in_col_header(pos) {
                    let gaps = hidden_gaps.col_gaps_at(view, pos.x);
                    match headers::hit_header_divider(pos.x, gaps, &view.x, origin.x + head_w, 5.5) {
                        Some(headers::HeaderDividerHit::HiddenGap(gap)) => {
                            if resp.double_clicked() {
                                self.interaction.resize_ranges = None;
                                self.interaction.col_drag = None;
                                self.unhide_header_gap(true, gap.start, gap.end);
                            }
                            return true;
                        }
                        Some(headers::HeaderDividerHit::ResizeVisible { index: c, edge }) => {
                            if debug_flags::hit_log() {
                                eprintln!(
                                    "[head] 双击? dbl={} pos=({:.0},{:.0}) c={} edge={:.0} dist={:.1}",
                                    resp.double_clicked(),
                                    pos.x,
                                    pos.y,
                                    c,
                                    edge,
                                    (pos.x - edge).abs()
                                );
                            }
                            if resp.double_clicked() {
                                self.autofit_header_divider_on_double_click(ui.ctx(), true, c);
                            }
                            return true;
                        }
                        None => {
                            let c = view.x.index_at((pos.x - 1.0).max(origin.x + head_w));
                            let target = (0, c, sheetcore::sync::MAX_ROWS - 1, c);
                            let was_deselect = ctrl
                                && !shift
                                && self.editor.wiz_pick.is_none()
                                && rect_fully_covered_by(target, &self.expanded_sel_rects());
                            if self.select_axis_header(c, true, ctrl, shift) {
                                if self.editing.is_none() && self.editor.wiz_pick.is_none() {
                                    self.release_grid_widget_focus(ctx);
                                    self.dismiss_last_paste();
                                }
                                if !header_painter_applied
                                    && !was_deselect
                                    && self.clipboard.format_painter.is_some()
                                    && self.editing.is_none()
                                    && self.editor.wiz_pick.is_none()
                                {
                                    self.apply_format_painter();
                                }
                                ctx.request_repaint();
                            }
                        }
                    }
                } else if view.in_row_header(pos) {
                    let gaps = hidden_gaps.row_gaps_at(view, pos.y);
                    match headers::hit_header_divider(pos.y, gaps, &view.y, origin.y + hh, 5.5) {
                        Some(headers::HeaderDividerHit::HiddenGap(gap)) => {
                            if resp.double_clicked() {
                                self.interaction.resize_ranges = None;
                                self.interaction.row_drag = None;
                                self.unhide_header_gap(false, gap.start, gap.end);
                            }
                            return true;
                        }
                        Some(headers::HeaderDividerHit::ResizeVisible { index: r, edge }) => {
                            if debug_flags::hit_log() {
                                eprintln!(
                                    "[head] 双击? dbl={} pos=({:.0},{:.0}) r={} edge={:.0} dist={:.1}",
                                    resp.double_clicked(),
                                    pos.x,
                                    pos.y,
                                    r,
                                    edge,
                                    (pos.y - edge).abs()
                                );
                            }
                            if resp.double_clicked() {
                                self.autofit_header_divider_on_double_click(ui.ctx(), false, r);
                            }
                            return true;
                        }
                        None => {
                            let r = view.y.index_at((pos.y - 1.0).max(origin.y + hh));
                            let target = (r, 0, r, sheetcore::sync::MAX_COLS - 1);
                            let was_deselect = ctrl
                                && !shift
                                && self.editor.wiz_pick.is_none()
                                && rect_fully_covered_by(target, &self.expanded_sel_rects());
                            if self.select_axis_header(r, false, ctrl, shift) {
                                if self.editing.is_none() && self.editor.wiz_pick.is_none() {
                                    self.release_grid_widget_focus(ctx);
                                    self.dismiss_last_paste();
                                }
                                if !header_painter_applied
                                    && !was_deselect
                                    && self.clipboard.format_painter.is_some()
                                    && self.editing.is_none()
                                    && self.editor.wiz_pick.is_none()
                                {
                                    self.apply_format_painter();
                                }
                                ctx.request_repaint();
                            }
                        }
                    }
                }
            }
        }

        // 单元格右键菜单：Excel 365 的条目与几何（自绘，见 ctx_menu_window）；命中图表、浮动图片或形状右键菜单时让路
        if !secondary_in_head
            && self.interaction.chart_ctx_menu.is_none()
            && self.interaction.pic_ctx_menu.is_none()
            && self.interaction.tb_ctx_menu.is_none()
            && resp.secondary_clicked()
        {
            if !self.finish_edit_for_selection_command() {
                return true;
            }
            if let Some(p) = resp.interact_pointer_pos() {
                if self.editing.is_none() && self.editor.wiz_pick.is_none() {
                    self.release_grid_widget_focus(ctx);
                }
                // Excel：右击不在任意选区（含 Ctrl 多选区）里的格子时，才把选区挪过去再弹菜单
                if p.x > origin.x + head_w && p.y > origin.y + hh {
                    let (cr, cc) = (view.y.index_at(p.y), view.x.index_at(p.x));
                    let in_selection = self.selection_index().expanded_contains_cell(cr, cc);
                    if !in_selection {
                        let hit = match self.caches.cf_inputs.merges.at(cr, cc) {
                            Some((mr1, mc1, _, _)) => (mr1, mc1),
                            None => (cr, cc),
                        };
                        if !self.select_grid_command_cell(hit) {
                            return true;
                        }
                    }
                }
                self.open_grid_context_menu(CtxMenuState {
                    pos: p,
                    frame: ui.ctx().cumulative_pass_nr(),
                    sub: None,
                    kind: CtxKind::Cell,
                    idx: 0,
                    key: 0,
                    sub_key: 0,
                });
                ui.ctx().request_repaint();
            }
        }
        false
    }

    pub(super) fn table_totals_arrow_rect(&self, sel_box: Rect, clip: Rect) -> Option<Rect> {
        if self.editing.is_some() {
            return None;
        }
        let table = self.table_at_sel()?;
        if table.totals_row && table.range.2 == self.sel.0 {
            editor::outside_dropdown_button_rect(sel_box, clip)
        } else {
            None
        }
    }

    pub(super) fn cell_image_preview_btn_rect(&self, sel_box: Rect, clip: Rect) -> Option<Rect> {
        if self.editing.is_some()
            || !self.interaction.canvas_focus().is_grid()
            || self.sel != self.sel_end
            || !self.doc.view.extra_sel.is_empty()
            || !self.cell_has_viewable_image(self.sheet_idx, self.sel.0, self.sel.1)
        {
            return None;
        }
        editor::outside_dropdown_button_rect(sel_box, clip)
    }

    pub(super) fn handle_cell_pointer(
        &mut self, ui: &mut egui::Ui, ctx: &egui::Context, surface: &GridSurface,
        grid_input_enabled: bool, chart_ui_consumed: bool, tb_rects: &[(usize, Rect)], active: (f32,f32,f32,f32),
        editor_hit_rect: Option<Rect>,
        hit_zones: &SelectionHitZones, sel_visual_rect: (u32, u32, u32, u32),
        fill_handle_clicked_pos: Option<egui::Pos2>,
        filter_headers: &FilterHeaders,
        paste_badge_rects: [Option<Rect>; 2],
    ) {
        let painter = surface.painter;
        let view = surface.view;
        let resp = surface.response;
        let origin = surface.view.rect.min;
        let head_w = surface.view.header.x;
        let hh = surface.view.header.y;
        let readonly = surface.readonly;
        let (sx,sy,sw,sh) = active;
        let sel_box = Rect::from_min_size(egui::pos2(sx, sy), Vec2::new(sw, sh));
        let grid_clip = Rect::from_min_max(
            egui::pos2(origin.x + head_w, origin.y + hh),
            resp.rect.max,
        )
        .intersect(painter.clip_rect());
        let range_pick = self.dialogs.picking_dialog_range();
        if range_pick && !grid_input_enabled {
            // Split panes paint their passive views first. Leave release to the active pane.
            return;
        }
        let painting = self.clipboard.format_painter.is_some() && !range_pick;
        let dv_btn_rect = (self.editing.is_none() && !painting)
            .then(|| self.dv_arrow_rect(sel_box, grid_clip))
            .flatten();
        let totals_btn_rect = (!readonly && self.editing.is_none() && !painting)
            .then(|| self.table_totals_arrow_rect(sel_box, grid_clip))
            .flatten();
        let cell_img_btn_rect = (dv_btn_rect.is_none()
            && totals_btn_rect.is_none()
            && !readonly
            && self.editing.is_none()
            && !painting
            && !self.chrome.dialog_modal)
            .then(|| self.cell_image_preview_btn_rect(sel_box, grid_clip))
            .flatten();
        // 按下即落锚点（Excel 的行为）。egui 的 clicked() 要等松开、drag_started() 要等超过阈值，
        // 只靠它们的话「快速点按后马上拖」会从上一个选区开始长，手感上也像延迟了一拍。
        // 必须过滤掉所有浮层菜单/弹窗区域（ctx_rects 及更高 Order 的 Area）以及活动格右侧外部下拉按钮，防止穿透篡改底层选区。
        let last_body_click_id = egui::Id::new("grid_last_body_click_cell");
        if grid_input_enabled {
            let pressed = !self.chrome.dialog_modal
                && !self.chrome.palette_open
                && !self.chrome.file_menu_open
                && ui.input(|i| i.pointer.primary_pressed());
            if pressed {
                self.interaction.cell_move_armed = None;
                // egui clears press_origin when press and release arrive in the same frame.
                let press = ui.input(|i| primary_button(i, true));
                let mods = press.map(|(_, m)| m).unwrap_or_else(|| ui.input(|i| i.modifiers));
                let editing_formula = self.can_mouse_pick_formula_ref(mods.command || mods.ctrl);
                let press_pos = if editing_formula || range_pick {
                    press.map(|(p, _)| p)
                } else {
                    ui.input(|i| i.pointer.press_origin()).or_else(|| {
                        (painting && resp.clicked()).then(|| resp.interact_pointer_pos()).flatten()
                    })
                };
                if let Some(p) = press_pos {
                    let over_overlay = self.interaction.ctx_rects.iter().any(|r| r.contains(p))
                        || self.pivot_ui.overlay_hit_rects.iter().any(|r| r.contains(p))
                        || paste_badge_rects.iter().flatten().any(|r| r.contains(p))
                        || ui_kit::pointer_over_floating_window(ctx, p)
                        || (self.editing.is_some() && pointer_over_formula_help(ctx, p))
                        || self
                            .editing
                            .as_ref()
                            .and_then(|ed| ed.selection_format_rect)
                            .is_some_and(|r| r.contains(p))
                        || ui
                            .ctx()
                            .layer_id_at(p)
                            .is_some_and(|lid| lid.order > ui.layer_id().order);
                    let inside = !over_overlay
                        && view.on_page_content(p)
                        && p.x > origin.x + head_w
                        && p.y > origin.y + hh
                        && resp.rect.contains(p);
                    // 选区边框（移动/Ctrl复制单元格）、填充柄、外部下拉触发按钮、文本框、图表、图片：都不抢按下事件；
                    // 按住 Shift 扩展选区时，旧选区外延边框/填充柄热区不得吞掉相邻单元格的点选；
                    // 单独按住 Ctrl 时保留完整填充柄与外框热区，以便直接发起 Ctrl+拖拽（未拖动松手仍回落为 Ctrl 多选）。
                    let in_outer_fringe = mods.shift && !sel_box.contains(p);
                    let on_filter_arrow = !range_pick && self
                        .hit_filter_arrow_at(
                            ui,
                            ctx,
                            surface,
                            filter_headers,
                            tb_rects,
                            editor_hit_rect,
                            p,
                        )
                        .is_some();
                    let on_dropdown_btn = !range_pick && (dv_btn_rect.is_some_and(|r| r.contains(p))
                        || totals_btn_rect.is_some_and(|r| r.contains(p))
                        || cell_img_btn_rect.is_some_and(|r| r.contains(p))
                        || on_filter_arrow);
                    if on_filter_arrow {
                        self.interaction.grid_press = None;
                        self.interaction.grid_press_mode = GridPressMode::FilterArrow;
                    }
                    let selection_handles_enabled = self.editing.is_none() && !painting;
                    let on_border = selection_handles_enabled
                        && !on_dropdown_btn
                        && !in_outer_fringe
                        && hit_zones.hit_selection_border(p);
                    let on_handle = selection_handles_enabled
                        && !on_dropdown_btn
                        && !in_outer_fringe
                        && hit_zones.hit_fill_handle(p);
                    let on_canvas_object = self.pointer_over_canvas_object(view, tb_rects, p);
                    // 正在编辑的格子（内联编辑器浮在格子上，可能向右延展）：点进去是放光标，不能改选区或继续拖选引用；
                    // 跨表点选引用时（edit_sheet != sheet_idx）`editor_hit_rect` 为 None，目标表当前格正常拾取引用。
                    let on_editor = editor_hit_rect.is_some_and(|r| r.contains(p));
                    if !over_overlay && on_editor {
                        self.clear_formula_pick_interaction();
                        if let Some(ed) = self.editing.as_mut() {
                            ed.mode = EditMode::Edit;
                        }
                    }
                    // 只有在按下当帧就已经命中既有选区外框时，才锁定本次手势为「边框移动单元格」；
                    // 若按下在未选中单元格的列/行交界线上，这里 on_border 为 false，后续绝不会被新选区边框反劫持。
                    if !over_overlay
                        && resp.rect.contains(p)
                        && !self.interaction.drag_cancelled_until_release
                        && self.editing.is_none()
                        && on_border
                        && !on_handle
                        && !on_canvas_object
                        && !on_editor
                        && self.interaction.col_drag.is_none()
                        && self.interaction.row_drag.is_none()
                        && self.interaction.chart_drag.is_none()
                        && self.interaction.pic_drag.is_none()
                        && self.interaction.tb_drag.is_none()
                        && self.interaction.fill_drag.is_none()
                        && self.interaction.header_move.is_none()
                    {
                        let copy = ui.input(|i| i.modifiers.command || i.modifiers.ctrl);
                        let raw_start = (view.y.index_at(p.y), view.x.index_at(p.x));
                        self.interaction.cell_move_armed =
                            Some(CellMoveDrag::begin(sel_visual_rect, raw_start, p, copy));
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    }
                    // UI-11.3：仅在公式光标处于合法引用槽位（如 `=`/运算符/左括号/逗号后、有效引用选区或活跃点选态）时，
                    // 点击单元格才建立引用；光标在完整公式末尾（如 `=SUM(A1:A10)|`、`=A1+B1|`）或非引用槽位时，
                    // 与 Excel 一致：直接提交编辑并转移焦点到被点单元格。
                    if inside
                        && !on_border
                        && !on_handle
                        && !on_canvas_object
                        && !on_editor
                        && editing_formula
                    {
                        let c = view.x.index_at(p.x);
                        let r = view.y.index_at(p.y);
                        let (r, c) = self.caches.cf_inputs.merges.at(r, c)
                            .map_or((r, c), |(top, left, _, _)| (top, left));
                        let (shift, ctrl) = (mods.shift, mods.command || mods.ctrl);
                        let pick_is_whole_axis = self.editor.pick_rect.is_some_and(|(r1, c1, r2, c2)| {
                            (r1 == 0 && r2 == 1_048_575) || (c1 == 0 && c2 == 16_383)
                        });
                        if shift && !pick_is_whole_axis && self.editor.pick_anchor.is_some() && self.editor.pick_span.is_some() {
                            // Shift+点：把上一次插入的单格引用扩成区域（锚点仍在第一次点的格，跨工作簿/跨表保留限定符）
                            let a = self.editor.pick_anchor.unwrap();
                            let label = self.qualify_pick_range(a, (r, c));
                            if !self.insert_picked_label(&label, false) {
                                return;
                            }
                            self.editor.pick_header_axis = None;
                            self.editor.pick_rect =
                                Some((a.0.min(r), a.1.min(c), a.0.max(r), a.1.max(c)));
                            self.editor.pick_drag = FormulaPickDrag::Cells;
                            self.status = format!("已插入引用 {label}");
                        } else {
                            // UI-11.6：跨表取引用时标签带工作表名（Sheet2!A1）；Ctrl+点自动补逗号追加非连续引用
                            if !self.insert_pick_reference_with_ctrl(r, c, ctrl).is_empty() {
                                self.editor.pick_drag = FormulaPickDrag::Cells;
                            }
                        }
                    }
                    // 非引用拾取状态下点按其他单元格先尝试提交草稿：
                    // 组字中、验证失败或回到另一张表时不把这次点击带过去；
                    // 若提交成功且仍在原工作表，立刻释放输入框焦点并在按下拍完成选区切换。
                    let mut blocked_handoff = false;
                    if inside
                        && !on_dropdown_btn
                        && !on_border
                        && !on_handle
                        && !on_canvas_object
                        && !on_editor
                        && self.editing.is_some()
                        && self.editor.wiz_pick.is_none()
                        && !editing_formula
                    {
                        // A click away from an idle-grid candidate cancels only
                        // the IME's uncommitted text. Never save its spelling or
                        // discard a prefix, a concurrent commit or a real draft.
                        if self.editing.as_ref().is_some_and(|ed| ed.preedit_only
                            && ed.ime_composing && ed.mode == crate::EditMode::Enter
                            && ed.spot == crate::EditSpot::Grid && ed.pending_keys.is_none()
                            && !ed.rich_format_changed && ed.dv_error.is_none())
                            && self.editor.edit_doc_uid == Some(self.doc_uid)
                            && self.editor.edit_sheet == Some(self.sheet_idx)
                            && self.editor.edit_sel == Some(self.sel)
                            && ctx.input(|i| i.pointer.primary_pressed() && !i.events.iter().any(|e|
                                crate::edit_input::edits_text(e) || crate::edit_input::process_composition(e)))
                        {
                            self.cancel_edit();
                        }
                        if self.finish_edit_for_sheet_command() {
                            ctx.data_mut(|d| {
                                d.remove::<(u64, usize, (u32, u32), f64)>(last_body_click_id);
                            });
                            for id in [egui::Id::new("fx_edit"), egui::Id::new("grid_edit")] {
                                if ctx.memory(|m| m.has_focus(id)) {
                                    ctx.memory_mut(|m| m.surrender_focus(id));
                                }
                                ui_kit::reset_text_edit_ime_state(ctx, id);
                            }
                            self.editor.idle_ime_composing = false;
                            ctx.memory_mut(|m| m.stop_text_input());
                        } else {
                            blocked_handoff = true;
                        }
                    }
                    // 仅函数向导区域拾取（wiz_pick）允许在保留编辑态的前提下框选区域。
                    if inside
                        && !blocked_handoff
                        && !on_dropdown_btn
                        && !on_border
                        && !on_handle
                        && !on_canvas_object
                        && !on_editor
                        && (self.editing.is_none() || self.editor.wiz_pick.is_some())
                    {
                        // 按下在网格正文（非画布对象）上时经由统一入口清掉图表/图片/形状焦点并收起对象侧边栏，
                        // 避免轻微手抖未触发 `clicked()` 或同帧侧栏槽位竞争导致透视表侧边栏不弹出。
                        if self.editor.wiz_pick.is_none() {
                            self.clear_canvas_focus();
                            self.dismiss_last_paste();
                        }
                        let c = view.x.index_at(p.x);
                        let r = view.y.index_at(p.y);
                        let hit = match self.caches.cf_inputs.merges.at(r, c) {
                            Some((mr1, mc1, _, _)) => (mr1, mc1),
                            None => (r, c),
                        };
                        let (shift, ctrl, now) = ui.input(|i| {
                            (i.modifiers.shift, i.modifiers.command || i.modifiers.ctrl, i.time)
                        });
                        let ctrl = ctrl && !painting;
                        if let Some(mode) = self.apply_cell_selection_press(hit, ctrl, shift, painting || range_pick, now, p) {
                            if self.editing.is_none() && self.editor.wiz_pick.is_none() {
                                self.release_grid_widget_focus(ctx);
                            }
                            if matches!(mode, GridPressMode::Hyperlink { .. }) {
                                self.interaction.grid_press = None;
                                self.interaction.grid_press_mode = mode;
                                if !ctrl {
                                    ctx.request_repaint_after(std::time::Duration::from_secs_f64(
                                        HYPERLINK_HOLD_SELECT_SECS,
                                    ));
                                }
                            } else {
                                self.interaction.grid_press = Some(hit);
                                self.interaction.grid_press_mode = mode;
                                if self.editor.wiz_pick.is_some() {
                                    self.editor.wiz_pick_armed = true;
                                } else if !range_pick {
                                    self.on_pivot_cell_clicked();
                                }
                                ctx.request_repaint();
                            }
                        }
                    }
                }
            }
        }
        if range_pick {
            // Press and release may share a frame, followed by an unrelated hover.
            // Finish at the actual release before clearing the anchor or firing click actions.
            if let Some((p, _)) = ui.input(primary_release)
                && !ui.input(|i| i.pointer.button_clicked(egui::PointerButton::Primary))
                && grid_clip.contains(p) && view.on_page_content(p)
                && let GridPressMode::Replace { anchor } | GridPressMode::ShiftExtend { anchor }
                    | GridPressMode::CtrlAdd { anchor } | GridPressMode::CtrlShiftExtend { anchor }
                    = self.interaction.grid_press_mode
            {
                let end = (view.y.index_at(p.y), view.x.index_at(p.x));
                let reverse = matches!(self.interaction.grid_press_mode, GridPressMode::ShiftExtend { .. });
                self.apply_selection_span(anchor, end, reverse);
                ctx.request_repaint();
            }
            if !ui.input(|i| i.pointer.primary_down()) {
                self.clear_grid_press();
            }
            return;
        }
        // UI-11.5：按住拖动 = 把引用扩成「锚点:当前格」，原地改写上次插入的那串。
        // 仅允许由本轮网格单元格有效按下（非编辑框/非浮层）启动的 `FormulaPickDrag::Cells` 会话扩选，
        // 防止框选结束后再点击输入框或括号内文字时穿透命中输入框下方单元格。
        let pick_is_whole_axis = self
            .editor.pick_rect
            .is_some_and(|(r1, c1, r2, c2)| (r1 == 0 && r2 == 1_048_575) || (c1 == 0 && c2 == 16_383));
        if grid_input_enabled
            && !pick_is_whole_axis
            && self.editor.pick_drag == FormulaPickDrag::Cells
            && self.editor.pick_anchor.is_some()
            && self.editor.pick_span.is_some()
            && self.editor.wiz_pick.is_none()
            && self.editing.as_ref().is_some_and(|ed| ed.buf.starts_with('='))
            && ui.input(|i| i.pointer.primary_released() || (i.pointer.primary_down() && !i.pointer.primary_pressed()))
        {
            let pressed_in_body = ui.ctx().input(|i| i.pointer.press_origin()).is_some_and(|op| {
                !editor_hit_rect.is_some_and(|r| r.contains(op))
                    && !self.interaction.ctx_rects.iter().any(|r| r.contains(op))
                    && !self.pivot_ui.overlay_hit_rects.iter().any(|r| r.contains(op))
                    && !ui_kit::pointer_over_floating_window(ctx, op)
                    && !pointer_over_formula_help(ctx, op)
                    && resp.rect.contains(op)
                    && view.on_page_content(op)
                    && op.x > origin.x + head_w
                    && op.y > origin.y + hh
            });
            let released = ui.input(primary_release).map(|(p, _)| p);
            if pressed_in_body || released.is_some() {
                if let Some(p) = released.or_else(|| ui.ctx().pointer_interact_pos()) {
                    if p.x > origin.x + head_w && p.y > origin.y + hh && resp.rect.contains(p) && view.on_page_content(p) {
                        let a = self.editor.pick_anchor.unwrap();
                        let c = view.x.index_at(p.x);
                        let r = view.y.index_at(p.y);
                        let (r, c) = self.caches.cf_inputs.merges.at(r, c)
                            .map_or((r, c), |(top, left, _, _)| (top, left));
                        let new_rect = (a.0.min(r), a.1.min(c), a.0.max(r), a.1.max(c));
                        if self.editor.pick_rect != Some(new_rect) {
                            // 跨工作簿/跨表拖动时自动补限定符，同表则只写 A1 风格
                            let label = self.qualify_pick_range(a, (r, c));
                            if !self.insert_picked_label(&label, false) {
                                return;
                            }
                            self.editor.pick_rect = Some(new_rect);
                            self.status = format!("已插入引用 {label}");
                        }
                        if released.is_none() && (new_rect.2 > new_rect.0 || new_rect.3 > new_rect.1) {
                            let hud_kind = headers::SelectionDragHudKind::Cells {
                                rows: new_rect.2 - new_rect.0 + 1,
                                cols: new_rect.3 - new_rect.1 + 1,
                                visible_rows: headers::cached_axis_visible_count(
                                    ctx, view.y.axis, new_rect.0, new_rect.2, "sel_hud_vis_r",
                                ),
                                visible_cols: headers::cached_axis_visible_count(
                                    ctx, view.x.axis, new_rect.1, new_rect.3, "sel_hud_vis_c",
                                ),
                                deselect: false,
                            };
                            headers::paint_selection_drag_hud(ctx, p, hud_kind);
                        }
                    }
                }
            }
        }

        let painter_anchor = match self.interaction.grid_press_mode {
            GridPressMode::Replace { anchor } | GridPressMode::ShiftExtend { anchor } => Some(anchor),
            _ => None,
        };
        let press_hyperlink = match self.interaction.grid_press_mode {
            GridPressMode::Hyperlink {
                anchor,
                ctrl,
                press_time,
                press_pos,
            } => Some((anchor, ctrl, press_time, press_pos)),
            _ => None,
        };
        let was_press_filter_arrow =
            matches!(self.interaction.grid_press_mode, GridPressMode::FilterArrow);
        let was_press_none = matches!(self.interaction.grid_press_mode, GridPressMode::None);
        let was_press_modifier = matches!(
            self.interaction.grid_press_mode,
            GridPressMode::CtrlAdd { .. }
                | GridPressMode::CtrlDeselect { .. }
                | GridPressMode::ShiftExtend { .. }
                | GridPressMode::CtrlShiftExtend { .. }
                | GridPressMode::Hyperlink { .. }
        );
        let armed_ctrl_copy = self.interaction.cell_move_armed.is_some_and(|a| a.copy);
        if ui.input(|i| i.pointer.any_released()) {
            self.clear_grid_press();
            self.interaction.cell_move_armed = None;
            self.editor.pick_drag = FormulaPickDrag::None;
        } else if !ui.input(|i| i.pointer.primary_down()) {
            self.interaction.cell_move_armed = None;
            self.editor.pick_drag = FormulaPickDrag::None;
        }

        // 图表、图片、矢量形状浮在单元格之上：先判断点是否落在对象里
        let mut chart_hit = chart_ui_consumed;
        let mut pic_hit = false;
        let mut tb_hit = false;
        if grid_input_enabled && resp.clicked() && !chart_ui_consumed {
            if let Some(pos) = resp.interact_pointer_pos() {
                let sh = self.wb.sheet(self.sheet_idx);
                let hit = view.top_object(sh,pos);
                let found_chart = hit.and_then(|(chart, i)| {
                    chart.then(|| (i, sh.charts[i].title.clone()))
                });
                if let Some((i, title)) = found_chart {
                    chart_hit = true;
                    self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(i));
                    self.status = format!(
                        "已选中图表：{}（点击右上角「设计」可打开 Chart Studio，Delete 可删除）",
                        if title.is_empty() { "未命名图表" } else { title.as_str() }
                    );
                    if resp.double_clicked() { self.open_chart_studio_for_selected(); }
                } else {
                    let found_pic = self
                        .wb
                        .sheet(self.sheet_idx)
                        .pictures
                        .iter()
                        .enumerate()
                        .rev()
                        .find_map(|(i, pic)| {
                            view.picture_box(pic).contains(pos).then(|| {
                                let name = if pic.name.is_empty() {
                                    format!("图片 {}", i + 1)
                                } else {
                                    pic.name.clone()
                                };
                                (i, name)
                            })
                        });
                    if let Some((i, name)) = found_pic {
                        pic_hit = true;
                        let click_now = ui.input(|inp| inp.time);
                        let last_pic_click_id = egui::Id::new("grid_last_pic_click");
                        let prev_pic_focus = self.interaction.selected_picture();
                        let prev_pic_click =
                            ctx.data(|d| d.get_temp::<(u64, usize, usize, f64)>(last_pic_click_id));
                        self.set_canvas_focus(crate::app_state::CanvasFocus::Picture(i));
                        let pic_mod = ui.input(|inp| {
                            inp.modifiers.ctrl || inp.modifiers.command || inp.modifiers.shift
                        });
                        let same_pic_prev = prev_pic_click.is_some_and(|(d, s, p, _)| {
                            d == self.doc_uid && s == self.sheet_idx && p == i
                        });
                        let same_pic_fast_dbl = prev_pic_click.is_some_and(|(d, s, p, pt)| {
                            d == self.doc_uid
                                && s == self.sheet_idx
                                && p == i
                                && (click_now - pt) >= 0.0
                                && (click_now - pt) <= 0.45
                        });
                        if !pic_mod
                            && ((resp.double_clicked()
                                && (same_pic_prev || prev_pic_focus == Some(i)))
                                || same_pic_fast_dbl)
                        {
                            ctx.data_mut(|d| {
                                d.remove::<(u64, usize, usize, f64)>(last_pic_click_id);
                            });
                            self.open_image_viewer_for_floating(
                                self.sheet_idx,
                                i,
                                ctx.cumulative_pass_nr(),
                            );
                        } else {
                            ctx.data_mut(|d| {
                                d.insert_temp(
                                    last_pic_click_id,
                                    (self.doc_uid, self.sheet_idx, i, click_now),
                                );
                            });
                            self.status = format!(
                                "已选中{name}（双击查看大图，拖动移动，手柄缩放，Delete 删除）"
                            );
                        }
                    } else {
                        // 命中可编辑矢量形状/文本框：支持单选与 Shift/Ctrl 多选
                        let found_tb = {
                            let tbs = &self.wb.sheet(self.sheet_idx).textboxes;
                            let handle_hit = self.interaction.selected_shape().and_then(|si| {
                                tb_rects.iter().find(|(k, _)| *k == si).and_then(|&(_, r)| {
                                    tbs.get(si)
                                        .filter(|tb| {
                                            crate::shape_geometry::hit_test_handles(r, tb, pos).is_some()
                                        })
                                        .map(|_| si)
                                })
                            });
                            handle_hit.or_else(|| {
                                tb_rects.iter().rev().find_map(|&(i, r)| {
                                    tbs.get(i)
                                        .is_some_and(|tb| {
                                            crate::shape_geometry::hit_test_shape_body(r, tb, pos)
                                        })
                                        .then_some(i)
                                })
                            })
                        };
                        if let Some(i) = found_tb {
                            tb_hit = true;
                            let mod_multi = ui.input(|inp| {
                                inp.modifiers.shift || inp.modifiers.ctrl || inp.modifiers.command
                            });
                            if mod_multi && self.interaction.selected_shape().is_some() {
                                self.tb_toggle_multi_select(i);
                            } else {
                                self.tb_select_single(Some(i));
                            }
                            if let Some(tb) = self.wb.sheet(self.sheet_idx).textboxes.get(i) {
                                let cnt = self.tb_selected_indices().len();
                                if cnt > 1 {
                                    self.status = format!("已多选 {cnt} 个形状（可同步移动/对齐/设置样式，Delete 删除）");
                                } else {
                                    self.status = format!(
                                        "已选中{}（拖手柄变形、顶柄旋转、双击原地改字、右键更多操作）",
                                        tb.name
                                    );
                                }
                            }
                        } else if !self.interaction.canvas_focus().is_grid() {
                            self.clear_canvas_focus();
                        }
                    }
                }
            }
        }

        // 点击选中（含 Ctrl/Shift 落在填充柄上但未拖动/未双击时的回落点击，
        // 以及超链接按下后在死区内松开但 egui `resp.clicked()` 偶发丢点击时的稳健回落）
        let hyperlink_release_fallback_pos = if !resp.clicked()
            && fill_handle_clicked_pos.is_none()
            && !self.interaction.drag_cancelled_until_release
            && ui.input(|i| i.pointer.primary_released())
            && let Some((_, _, _, press_pos)) = press_hyperlink
            && let Some(pos) = ui.input(|i| i.pointer.interact_pos())
            && press_pos.distance(pos) < HYPERLINK_DRAG_SELECT_DEADZONE_PX
            && resp.rect.contains(pos)
            && !self.interaction.ctx_rects.iter().any(|r| r.contains(pos))
            && !self.pivot_ui.overlay_hit_rects.iter().any(|r| r.contains(pos))
            && !ui_kit::pointer_over_floating_window(ctx, pos)
            && !ctx
                .layer_id_at(pos)
                .is_some_and(|lid| lid.order > ui.layer_id().order)
            && !self.pointer_over_canvas_object(view, tb_rects, pos)
        {
            Some(pos)
        } else {
            None
        };
        let cell_click_pos = if resp.clicked() {
            resp.interact_pointer_pos()
        } else {
            fill_handle_clicked_pos.or(hyperlink_release_fallback_pos)
        }.filter(|&p| p.x <= origin.x + head_w || p.y <= origin.y + hh || view.on_page_content(p));
        if grid_input_enabled
            && self.editor.dv_alert.is_none()
            && cell_click_pos.is_some()
            && !cell_click_pos
                .is_some_and(|p| paste_badge_rects.iter().flatten().any(|r| r.contains(p)))
            && !chart_hit
            && !pic_hit
            && !tb_hit
            && !cell_click_pos
                .is_some_and(|p| editor_hit_rect.is_some_and(|r| r.contains(p)))
            && !(self.editing.is_some()
                && cell_click_pos
                    .is_some_and(|p| pointer_over_formula_help(ctx, p)))
        {
            let filter_arrow_hit = (resp.clicked() || hyperlink_release_fallback_pos.is_some())
                .then_some(cell_click_pos)
                .flatten()
                .and_then(|pos| {
                    self.hit_filter_arrow_at(
                        ui,
                        ctx,
                        surface,
                        filter_headers,
                        tb_rects,
                        editor_hit_rect,
                        pos,
                    )
                });
            if let Some(hit) = filter_arrow_hit {
                ctx.data_mut(|d| {
                    d.remove::<(u64, usize, (u32, u32), f64)>(last_body_click_id);
                });
                if self.editing.is_none() && self.editor.wiz_pick.is_none() {
                    self.release_grid_widget_focus(ctx);
                }
                self.open_filter_arrow_from_click(ctx, hit);
            } else if was_press_filter_arrow {
                ctx.data_mut(|d| {
                    d.remove::<(u64, usize, (u32, u32), f64)>(last_body_click_id);
                });
            } else {
            // UI-11.3：仅当公式处于合法引用拾取槽位时保留编辑器焦点并跳过选区搬移
            let click_ctrl = ui.input(|i| i.modifiers.command || i.modifiers.ctrl);
            let ref_pick = self.can_mouse_pick_formula_ref(click_ctrl);
            if !ref_pick {
                // 点到别人正在编辑的格子，直接告诉他
                if let Some(pos) = cell_click_pos {
                    if pos.x > origin.x + head_w && pos.y > origin.y + hh {
                        self.release_grid_widget_focus(ctx);
                        let cc = view.x.index_at(pos.x);
                        let rr = view.y.index_at(pos.y);
                        if let Some(holder) = self.lock_holder(rr, cc) {
                            self.status = format!(
                                "{} 正在编辑 {}，同一格只能一个人改",
                                holder,
                                cell_name(rr, cc)
                            );
                        }
                    }
                }
            }
            if let Some(pos) = cell_click_pos.filter(|_| !ref_pick) {
                let dx = pos.x - (origin.x + head_w);
                let dy = pos.y - (origin.y + hh);
                if dx >= 0.0 && dy >= 0.0 {
                    let c = view.x.index_at(pos.x);
                    let r = view.y.index_at(pos.y);
                    if self.editing.is_some() && !self.finish_edit_for_sheet_command() {
                        return;
                    }
                    let hit = match self.caches.cf_inputs.merges.at(r, c) {
                        Some((mr1, mc1, _, _)) => (mr1, mc1),
                        None => (r, c),
                    };
                    if let Some(source) = self.clipboard.format_painter.as_ref() {
                        ctx.data_mut(|d| d.remove::<(u64, usize, (u32, u32), f64)>(last_body_click_id));
                        if let Some(anchor) = painter_anchor {
                            let target = if was_press_modifier {
                                hit
                            } else if self.caches.cf_inputs.merges.at(anchor.0, anchor.1).is_some() {
                                anchor
                            } else {
                                let (r1, c1, r2, c2) = source.rect;
                                (
                                    (anchor.0 + (r2 - r1)).min(sheetcore::sync::MAX_ROWS - 1),
                                    (anchor.1 + (c2 - c1)).min(sheetcore::sync::MAX_COLS - 1),
                                )
                            };
                            self.finish_painter_gesture(anchor, target, was_press_modifier);
                        }
                        return;
                    }
                    // 单击或 Ctrl+点击打开超链接；长按/拖动选择单元格时不打开。
                    let (ctrl_mod, shift, now) = ui.input(|i| {
                        (i.modifiers.command || i.modifiers.ctrl, i.modifiers.shift, i.time)
                    });
                    let ctrl_click = ctrl_mod || armed_ctrl_copy;
                    let hit_dropdown_btn = dv_btn_rect.is_some_and(|btn| btn.contains(pos))
                        || totals_btn_rect.is_some_and(|btn| btn.contains(pos))
                        || cell_img_btn_rect.is_some_and(|btn| btn.contains(pos));
                    if hit_dropdown_btn {
                        // 点击外部数据验证或表格汇总下拉按钮时保留当前选区，由对应下拉组件响应
                    } else if let Some((anchor, was_ctrl, press_time, press_pos)) = press_hyperlink {
                        if !was_ctrl && now - press_time >= HYPERLINK_HOLD_SELECT_SECS {
                            if !self.sel_blocked_at(anchor.0, anchor.1) {
                                self.select_single_cell_replace(anchor);
                                self.on_pivot_cell_clicked();
                                ctx.request_repaint();
                            }
                        } else if press_pos.distance(pos) < HYPERLINK_DRAG_SELECT_DEADZONE_PX
                            && hit == anchor
                            && let Some(link) = self.hyperlink_at_cell(hit)
                        {
                            let jumped_internal = self.open_hyperlink(&link);
                            if !was_ctrl
                                && !jumped_internal
                                && !crate::small_dialogs::cell_sheet::is_internal_hyperlink(&link)
                                && !self.sel_blocked_at(hit.0, hit.1)
                            {
                                self.select_single_cell_replace(hit);
                                self.on_pivot_cell_clicked();
                            }
                            ctx.request_repaint();
                        }
                    } else if was_press_none
                        && !self.interaction.drag_cancelled_until_release
                    {
                        if self.editing.is_none() && self.editor.wiz_pick.is_none() {
                            self.dismiss_last_paste();
                        }
                        // 单帧合成点击测试、边框/填充柄未拖动点按、或提交非公式编辑后的首次落点：
                        // 按下帧未执行选区变更时，在松开点击这里走同一套多选/反选与超链接逻辑。
                        if resp.clicked() && !shift && self.editor.wiz_pick.is_none() {
                            if self.sel_blocked_at(hit.0, hit.1) {
                                self.block_selection();
                            } else if let Some(link) = self.hyperlink_at_cell(hit) {
                                let jumped_internal = self.open_hyperlink(&link);
                                if !ctrl_click
                                    && !jumped_internal
                                    && !crate::small_dialogs::cell_sheet::is_internal_hyperlink(&link)
                                {
                                    self.select_single_cell_replace(hit);
                                    self.on_pivot_cell_clicked();
                                }
                                ctx.request_repaint();
                            } else if self
                                .apply_cell_selection_press(hit, ctrl_click, false, false, now, pos)
                                .is_some()
                            {
                                self.on_pivot_cell_clicked();
                                ctx.request_repaint();
                            }
                        } else if self
                            .apply_cell_selection_press(hit, ctrl_click, shift, false, now, pos)
                            .is_some()
                        {
                            if self.editor.wiz_pick.is_none() {
                                self.on_pivot_cell_clicked();
                            }
                            ctx.request_repaint();
                        }
                    }
                    // 双击单元格：透视表可折叠行/列标签先切换展开/折叠，数据格下钻明细，其余可重命名标题进入原地编辑。
                    // egui 的 double_clicked 仅按时间窗口判定而不校验两次点击坐标，这里校验两次点击落在同一格且非刚提交编辑，
                    // 杜绝「点击编辑栏或 A1 后 0.3s 内点击 D4」被误判成双击 D4 进入编辑态；Ctrl/Shift 修饰点击同理。
                    let modifier_click = ctrl_click || shift || was_press_modifier;
                    let click_now = ui.input(|inp| inp.time);
                    let prev_body_click = ctx
                        .data(|d| d.get_temp::<(u64, usize, (u32, u32), f64)>(last_body_click_id));
                    let same_cell_prev = prev_body_click.is_some_and(|(d, s, c, _)| {
                        d == self.doc_uid && s == self.sheet_idx && c == hit
                    });
                    let same_cell_fast_dbl = prev_body_click.is_some_and(|(d, s, c, pt)| {
                        d == self.doc_uid
                            && s == self.sheet_idx
                            && c == hit
                            && (click_now - pt) >= 0.0
                            && (click_now - pt) <= 0.45
                    });
                    let body_double = ((resp.double_clicked() && same_cell_prev)
                        || (resp.clicked() && same_cell_fast_dbl))
                        && !hit_dropdown_btn
                        && !modifier_click
                        && pos.x > origin.x + head_w
                        && pos.y > origin.y + hh;
                    if body_double {
                        ctx.data_mut(|d| {
                            d.remove::<(u64, usize, (u32, u32), f64)>(last_body_click_id);
                        });
                        if self.cell_in_any_pivot(self.sheet_idx, hit.0, hit.1) {
                            if !self.try_toggle_pivot_label_collapse_at(hit.0, hit.1)
                                && !self.try_drill_down_pivot_at(hit.0, hit.1)
                            {
                                if self.pivot_inline_rename_target(self.sheet_idx, hit.0, hit.1).is_some() {
                                    self.begin_edit(None);
                                } else {
                                    self.status = "双击透视表的数值汇总单元格可查看源明细".into();
                                }
                            }
                        } else if self.cell_has_viewable_image(self.sheet_idx, hit.0, hit.1) {
                            self.open_image_viewer_for_cell(
                                self.sheet_idx,
                                hit.0,
                                hit.1,
                                ctx.cumulative_pass_nr(),
                            );
                        } else {
                            self.begin_edit(None);
                        }
                    } else if !hit_dropdown_btn
                        && !modifier_click
                        && pos.x > origin.x + head_w
                        && pos.y > origin.y + hh
                    {
                        ctx.data_mut(|d| {
                            d.insert_temp(
                                last_body_click_id,
                                (self.doc_uid, self.sheet_idx, hit, click_now),
                            );
                            d.remove::<(u64, usize, usize, f64)>(egui::Id::new("grid_last_pic_click"));
                        });
                    } else {
                        ctx.data_mut(|d| {
                            d.remove::<(u64, usize, (u32, u32), f64)>(last_body_click_id);
                        });
                    }
                }
            }
            }
        }
        // 拖选目标区域后松手再套格式（按下时选区还没长完；边缘自动滚动松手时裁剪到视口内）
        if grid_input_enabled && self.clipboard.format_painter.is_some() && resp.drag_stopped()
            && let Some(anchor) = painter_anchor
            && let Some(raw_pos) = resp
                .interact_pointer_pos()
                .or_else(|| ui.ctx().pointer_interact_pos())
        {
            let pos = egui::pos2(
                raw_pos
                    .x
                    .clamp(grid_clip.left() + 1.0, (grid_clip.right() - 1.0).max(grid_clip.left() + 1.0)),
                raw_pos
                    .y
                    .clamp(grid_clip.top() + 1.0, (grid_clip.bottom() - 1.0).max(grid_clip.top() + 1.0)),
            );
            self.finish_painter_gesture(anchor, (view.y.index_at(pos.y), view.x.index_at(pos.x)), was_press_modifier);
        }

        if grid_input_enabled && !readonly && self.editing.is_none()
            && let Some(table) = self.table_at_sel().filter(|t| t.totals_row && t.range.2 == self.sel.0)
            && let Some(button) = totals_btn_rect
        {
            if grid_clip.contains(button.center()) {
                let id = ui.id().with(("table_total", table.name.as_str(), self.sel));
                let response = ui.interact(button, id.with("button"), Sense::click());
                if response.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let open = ui.memory(|m| m.is_popup_open(id));
                let btn_painter = painter.with_clip_rect(grid_clip);
                editor::paint_outside_dropdown_button(
                    &btn_painter,
                    button,
                    response.hovered(),
                    open,
                    self.effective_grid_palette().canvas_ui_palette(),
                );
                if response.clicked() { ui.memory_mut(|m| m.toggle_popup(id)); }
                if ui.memory(|m| m.is_popup_open(id)) {
                    egui::popup_below_widget(ui, id, &response, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
                        ui.set_width(156.0);
                        let selected = table.totals_fns.get((self.sel.1 - table.range.1) as usize).map(String::as_str).unwrap_or("none");
                        for &(name, label) in sheetcore::table::TOTALS_FN_OPTIONS {
                            if crate::ui_kit::selectable_item(ui, selected == name, label).clicked() {
                                self.set_table_totals_fn(name);
                                ui.memory_mut(|m| m.close_popup());
                            }
                        }
                    });
                }
            }
        }

        // 单元格图片外部快捷预览按钮（位于活动格右侧外部，不遮挡邻格与缩略图，单击即开查看大图）
        if grid_input_enabled
            && !readonly
            && self.editing.is_none()
            && let Some(button) = cell_img_btn_rect
            && grid_clip.contains(button.center())
        {
            let id = ui.id().with(("cell_img_preview_btn", self.sheet_idx, self.sel));
            let response = ui.interact(button, id, Sense::click());
            if response.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let pal = self.effective_grid_palette().canvas_ui_palette();
            let btn_painter = painter.with_clip_rect(grid_clip);
            let fill = if response.is_pointer_button_down_on() {
                pal.pressed
            } else if response.hovered() {
                pal.hover
            } else {
                pal.card_bg
            };
            let border = if response.hovered() { pal.accent } else { pal.card_border };
            let icon_col = if response.hovered() { pal.accent } else { pal.text_weak };
            let r = crate::tokens::radius::MD as f32;
            btn_painter.rect_filled(button, r, fill);
            btn_painter.rect_stroke(
                button,
                r,
                Stroke::new(1.0_f32, border),
                egui::StrokeKind::Inside,
            );
            let glyph = Rect::from_center_size(button.center(), Vec2::splat(11.0));
            crate::ui_icons::draw_mono(&btn_painter, glyph, crate::ui_icons::Icon::ZoomIn, icon_col);
            let tip = crate::i18n::pick("查看大图（也可双击单元格）", "View Full Image (or double-click cell)");
            crate::ui_kit::a11y_name(&response, tip, true, None);
            if response.on_hover_text(tip).clicked() {
                self.open_image_viewer_for_cell(
                    self.sheet_idx,
                    self.sel.0,
                    self.sel.1,
                    ctx.cumulative_pass_nr(),
                );
            }
        }
    }

    fn finish_painter_gesture(&mut self, anchor: (u32, u32), target: (u32, u32), shift: bool) {
        if self.apply_selection_span(anchor, target, shift) {
            // 普通选区将一个完整合并块压缩为锚点，格式提交需要使用该块的实际范围。
            let rect = self.sel_rect();
            let expanded = self.expand_single_merge_rect(rect);
            if expanded != rect {
                self.interaction.nav_rect = Some(expanded);
            }
            self.apply_format_painter();
        }
    }

    pub(crate) fn has_spanned_hyperlinks(&self) -> bool {
        let sh = self.wb.sheet(self.sheet_idx);
        if sh.hyperlinks.is_empty() {
            return false;
        }
        let rev = sh.hyperlinks.revision();
        let key = (self.doc_uid, self.sheet_idx, rev);
        if let Some((d, s, r, val)) = self.caches.cf_inputs.extra_selection_preds.borrow().spanned_hyperlinks
            && (d, s, r) == key
        {
            return val;
        }
        let val = sheetcore::hyperlinks::has_spanned(&sh.hyperlinks);
        self.caches.cf_inputs.extra_selection_preds.borrow_mut().spanned_hyperlinks =
            Some((key.0, key.1, key.2, val));
        val
    }

    pub(crate) fn hyperlink_at_cell(&self, hit: (u32, u32)) -> Option<sheetcore::hyperlinks::Hyperlink> {
        let sh = self.wb.sheet(self.sheet_idx);
        if let Some((_, link)) = sheetcore::hyperlinks::lookup_with_hint(
            &sh.hyperlinks,
            hit.0,
            hit.1,
            self.has_spanned_hyperlinks(),
        ) {
            return Some(link.clone());
        }
        if let Some(target) = self.formula_hyperlink_target(hit.0, hit.1) {
            let is_internal = target.starts_with('#');
            return Some(sheetcore::hyperlinks::Hyperlink {
                external: !is_internal,
                target: if is_internal { String::new() } else { target.clone() },
                location: if is_internal {
                    target.trim_start_matches('#').to_string()
                } else {
                    String::new()
                },
                ..Default::default()
            });
        }
        let cell = sh.get(hit.0, hit.1)?;
        if cell.formula.is_none()
            && let sheetcore::Value::Text(raw) = &cell.value
            && let Some(url) = crate::small_dialogs::cell_sheet::standalone_web_url(raw)
        {
            return Some(sheetcore::hyperlinks::Hyperlink {
                external: true,
                target: url,
                ..Default::default()
            });
        }
        None
    }

    pub(crate) fn select_grid_command_cell(&mut self, hit: (u32, u32)) -> bool {
        if self.sel_blocked_at(hit.0, hit.1) {
            self.block_selection();
            return false;
        }
        self.select_single_cell_replace(hit);
        true
    }

    fn select_single_cell_replace(&mut self, hit: (u32, u32)) {
        self.doc.view.extra_sel.clear();
        self.doc.view.bump_extra_sel_rev();
        self.interaction.nav_rect = None;
        self.sel = hit;
        self.sel_end = hit;
    }

    /// 统一的单元格按下/点选处理：
    /// - 普通：超链接格进入 `Hyperlink`（短按打开，长按或拖动转为选中/拖选）；其余清空 `extra_sel` 单选 `hit`；
    /// - Shift：清空 `extra_sel`，以原锚点 `sel_end` 连续扩选到 `hit`；
    /// - Ctrl+Shift：保留 `extra_sel`，以当前活动格锚点 `sel` 连续扩选到 `hit`；
    /// - Ctrl：超链接不移选区；落在已选单元格上进入反选（扣除该格/合并块，拖动可连续反选）；
    ///   落在未选单元格上立即把旧选区固入 `extra_sel`，再以 `hit` 起新块（支持点击与拖动多段选择）。
    fn apply_cell_selection_press(
        &mut self,
        hit: (u32, u32),
        ctrl: bool,
        shift: bool,
        suppress_links: bool,
        press_time: f64,
        press_pos: egui::Pos2,
    ) -> Option<GridPressMode> {
        if ctrl && !shift {
            if self.sel_blocked_at(hit.0, hit.1) {
                self.block_selection();
                return None;
            }
            if !suppress_links && self.editor.wiz_pick.is_none() && self.hyperlink_at_cell(hit).is_some() {
                return Some(GridPressMode::Hyperlink {
                    anchor: hit,
                    ctrl: true,
                    press_time,
                    press_pos,
                });
            }
            let already_selected = self.editor.wiz_pick.is_none()
                && self.selection_index().expanded_contains_cell(hit.0, hit.1);
            if already_selected {
                let before_rects = self.expanded_sel_rects();
                let before_sel = self.sel;
                let before_sel_end = self.sel_end;
                let before_nav_rect = self.interaction.nav_rect;
                let before_extra = self.doc.view.extra_sel.clone();
                let hit_rect = self.expand_single_merge_rect((hit.0, hit.1, hit.0, hit.1));
                self.apply_deselect_from_snapshot(
                    &before_rects,
                    hit_rect,
                    before_sel,
                    before_sel_end,
                    before_nav_rect,
                    &before_extra,
                );
                return Some(GridPressMode::CtrlDeselect {
                    anchor: hit,
                    before_sel,
                    before_sel_end,
                    before_nav_rect,
                    before_extra,
                    before_rects,
                    last_cut: Some(hit_rect),
                });
            }
            let previous = self.expand_single_merge_rect(self.sel_rect());
            if !self.doc.view.extra_sel.contains(&previous) {
                self.doc.view.extra_sel.push(previous);
                self.doc.view.bump_extra_sel_rev();
            }
            self.interaction.nav_rect = None;
            self.sel = hit;
            self.sel_end = hit;
            self.status = format!("已选 {} 块区域", self.doc.view.extra_sel.len() + 1);
            return Some(GridPressMode::CtrlAdd { anchor: hit });
        }
        if ctrl && shift {
            let anchor = self.sel;
            if !self.apply_selection_span(anchor, hit, false) {
                return None;
            }
            if !self.doc.view.extra_sel.is_empty() {
                self.status = format!("已选 {} 块区域", self.doc.view.extra_sel.len() + 1);
            }
            return Some(GridPressMode::CtrlShiftExtend { anchor });
        }
        if shift {
            let anchor = self.sel_end;
            if !self.apply_selection_span(anchor, hit, true) {
                return None;
            }
            self.doc.view.extra_sel.clear();
            self.doc.view.bump_extra_sel_rev();
            return Some(GridPressMode::ShiftExtend { anchor });
        }
        if self.sel_blocked_at(hit.0, hit.1) {
            self.block_selection();
            return None;
        }
        if !suppress_links && self.editor.wiz_pick.is_none() && self.hyperlink_at_cell(hit).is_some() {
            return Some(GridPressMode::Hyperlink {
                anchor: hit,
                ctrl: false,
                press_time,
                press_pos,
            });
        }
        self.select_single_cell_replace(hit);
        Some(GridPressMode::Replace { anchor: hit })
    }

    /// 鼠标落点切回表格单元格或表头时，立即释放残留的 egui 控件焦点与 IME 组字态，
    /// 避免轻微拖选（未触发 `clicked()`）或表头选区后，旧控件继续占焦拦住方向键与 Ctrl+Shift+方向键。
    fn release_grid_widget_focus(&mut self, ctx: &egui::Context) {
        if let Some(id) = ctx.memory(|m| m.focused()) {
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
        for id in [egui::Id::new("fx_edit"), egui::Id::new("grid_edit")] {
            ui_kit::reset_text_edit_ime_state(ctx, id);
        }
        self.editor.idle_ime_composing = false;
        ctx.memory_mut(|m| m.stop_text_input());
    }
}

/// 在超链接单元格上按住超过该时长（秒）后转为选中单元格而不跳转（对齐 Excel / WPS 手感）。
pub(super) const HYPERLINK_HOLD_SELECT_SECS: f64 = 0.45;

/// 超链接格单击防微抖死区（像素）：对齐 egui `max_click_dist = 6.0`，
/// 避免正常鼠标单击时 3~5px 手部抖动把超链接打开误转成普通单选。
pub(super) const HYPERLINK_DRAG_SELECT_DEADZONE_PX: f32 = 6.0;

/// Ctrl 反选拖动的变更守卫：扣除矩形与上次一致时返回 `false`（鼠标静止不重算/不重绘）。
pub(super) fn ctrl_deselect_cut_changed(last_cut: &mut Option<CellRect>, cut: CellRect) -> bool {
    if *last_cut == Some(cut) {
        return false;
    }
    *last_cut = Some(cut);
    true
}

/// 行号/列标拖选的变更守卫：终点行/列与上次一致时返回 `false`。
pub(super) fn header_drag_cur_changed(last_cur: Option<u32>, cur: u32) -> bool {
    last_cur != Some(cur)
}

#[cfg(test)]
mod stationary_drag_guard_tests {
    use super::*;

    #[test]
    fn ctrl_deselect_stationary_pointer_does_not_reapply() {
        let mut last = Some((3, 3, 3, 3));
        assert!(!ctrl_deselect_cut_changed(&mut last, (3, 3, 3, 3)), "按下时已应用的扣除区不应重复执行");
        assert!(ctrl_deselect_cut_changed(&mut last, (3, 3, 5, 4)));
        assert_eq!(last, Some((3, 3, 5, 4)));
        for _ in 0..100 {
            assert!(!ctrl_deselect_cut_changed(&mut last, (3, 3, 5, 4)), "静止 100 帧不应触发重算/重绘");
        }
        assert!(ctrl_deselect_cut_changed(&mut last, (3, 3, 3, 3)), "拖回原点必须重新应用");
    }

    #[test]
    fn header_drag_stationary_pointer_does_not_reapply() {
        assert!(header_drag_cur_changed(None, 7), "首帧必须应用");
        assert!(!header_drag_cur_changed(Some(7), 7));
        assert!(header_drag_cur_changed(Some(7), 8));
    }
}
