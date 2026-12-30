use super::*;

/// 绘制跨表公式追踪迷你工作表图标（匹配 `ui_icons` 清晰圆头线宽风格，适配全部 4 主题与悬停态）。
pub(super) fn paint_cross_sheet_trace_icon(
    painter: &egui::Painter,
    icon_rect: Rect,
    hover_t: f32,
    pal: theme::ThemePalette,
) {
    let is_hc = pal.theme == theme::AppTheme::HighContrast;
    let ht = hover_t.clamp(0.0, 1.0);
    let radius = 3.0_f32;
    let bg_fill = if is_hc {
        pal.card_bg
    } else {
        ui_kit::lerp_color(pal.card_bg, pal.info_bg, ht * 0.85)
    };
    let frame_col = if is_hc {
        pal.info_fg
    } else {
        ui_kit::lerp_color(
            pal.info_fg.lerp_to_gamma(pal.text_weak, 0.30),
            pal.info_fg,
            ht,
        )
    };
    let inner_grid_col = if is_hc {
        pal.text_weak
    } else {
        pal.card_border.lerp_to_gamma(frame_col, 0.38 + ht * 0.20)
    };
    // 细微画布底色外光环，确保图标叠在网格线或边框之上依然干脆可辨
    painter.rect_filled(icon_rect.expand(1.0), radius + 0.5, pal.grid_bg);
    painter.rect_filled(icon_rect, radius, bg_fill);
    // 顶部表头色带（贴合外框圆角内侧）
    let hdr_y = icon_rect.top() + 5.0;
    let hdr_band = Rect::from_min_max(
        egui::pos2(icon_rect.left() + 1.2, icon_rect.top() + 1.2),
        egui::pos2(icon_rect.right() - 1.2, hdr_y),
    );
    let hdr_tint = if is_hc {
        pal.info_bg
    } else {
        pal.info_fg.gamma_multiply(0.20 + ht * 0.12)
    };
    painter.rect_filled(hdr_band, egui::CornerRadius { nw: 2, ne: 2, sw: 0, se: 0 }, hdr_tint);
    // 圆角外框（1.4px 视觉重量匹配 ui_icons）
    painter.rect_stroke(
        icon_rect,
        radius,
        Stroke::new(1.4_f32, frame_col),
        egui::StrokeKind::Inside,
    );
    // 圆头内网格分隔线（严格内缩避开圆角外框）
    let inner_sw = 1.25_f32;
    let cap_r = inner_sw * 0.5;
    let h_a = egui::pos2(icon_rect.left() + 1.6, hdr_y);
    let h_b = egui::pos2(icon_rect.right() - 1.6, hdr_y);
    painter.line_segment([h_a, h_b], Stroke::new(inner_sw, frame_col));
    painter.circle_filled(h_a, cap_r, frame_col);
    painter.circle_filled(h_b, cap_r, frame_col);

    let col_x = icon_rect.left() + 6.5;
    let v_a = egui::pos2(col_x, hdr_y + 0.6);
    let v_b = egui::pos2(col_x, icon_rect.bottom() - 1.6);
    painter.line_segment([v_a, v_b], Stroke::new(inner_sw, inner_grid_col));
    painter.circle_filled(v_b, cap_r, inner_grid_col);

    let row2_y = icon_rect.top() + 9.5;
    if row2_y < icon_rect.bottom() - 2.0 {
        let r_a = egui::pos2(icon_rect.left() + 1.6, row2_y);
        let r_b = egui::pos2(icon_rect.right() - 1.6, row2_y);
        painter.line_segment([r_a, r_b], Stroke::new(inner_sw, inner_grid_col));
        painter.circle_filled(r_a, cap_r, inner_grid_col);
        painter.circle_filled(r_b, cap_r, inner_grid_col);
    }
}

/// Use the same pane as the painted cells, including the trailing edge of the
/// last frozen row/column. A scrolled-away body cell must not alias a frozen one.
fn trace_bounds(view: &GridViewport<'_>, (r1, c1, r2, c2): CellRect) -> Option<Rect> {
    let bounds = |axis: &geometry::PaneAxis<'_>, first, last| {
        let mut lo = axis.position(first);
        let mut hi = axis.end_position(last);
        if !view.split && axis.frozen_index > 0 {
            if first >= axis.frozen_index {
                lo = lo.max(axis.body_start);
            } else if last >= axis.frozen_index {
                hi = hi.max(axis.body_start);
            }
        }
        (lo, hi)
    };
    let (left, right) = bounds(&view.x, c1, c2);
    let (top, bottom) = bounds(&view.y, r1, r2);
    let rect = Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom));
    rect.is_positive().then_some(rect)
}

fn cross_trace_anchor(view: &GridViewport<'_>, clip: Rect, (r, c): (u32, u32)) -> Option<egui::Pos2> {
    // Cull before clamping the icon to the viewport. Otherwise a million-row
    // scroll turns a 30px connector into millions of off-screen dash segments.
    let center = trace_bounds(view, (r, c, r, c))?.center();
    clip.contains(center).then_some(center)
}

impl SheetApp {
    pub(super) fn draw_collaborators(&mut self, ui: &mut egui::Ui, surface: &GridSurface) {
        let view = surface.view;
        let origin = surface.view.rect.min;
        let avail = surface.view.rect.size();
        let head_w = surface.view.header.x;
        let hh = surface.view.header.y;
        let cols = surface.view.x.axis;
        let rows = surface.view.y.axis;
        let painter = surface.painter;
        let resp = surface.response;
        // 远端同事实时选区光标与单元格编辑锁定名牌（显示同事 ID + 禁用锁定标识；锁格斜纹覆盖层画在顶层以保护 viewport_hit）
        {
            let shell_pal = theme::palette();
            let grid_pal = self.effective_grid_palette();
            let canvas_pal = grid_pal.canvas_ui_palette();
            let my_site = self.net.as_ref().map(|n| n.site).unwrap_or(0);
            let min_vx = origin.x + head_w;
            let min_vy = origin.y + hh;
            let max_vx = origin.x + avail.x;
            let max_vy = origin.y + avail.y;
            let grid_overlay_clip = Rect::from_min_max(
                egui::pos2(min_vx, min_vy),
                egui::pos2(max_vx, max_vy),
            )
            .intersect(painter.clip_rect());
            let cell_visual_rect = |rr: u32, cc: u32| -> Rect {
                if let Some((r1, c1, r2, c2)) = self.caches.cf_inputs.merges.at(rr, cc) {
                    let x0 = view.x.position(c1);
                    let y0 = view.y.position(r1);
                    let x1 = view.x.position(c2) + cols.size(c2);
                    let y1 = view.y.position(r2) + rows.size(r2);
                    Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1))
                } else {
                    Rect::from_min_size(
                        egui::pos2(view.x.position(cc), view.y.position(rr)),
                        Vec2::new(cols.size(cc), rows.size(rr)),
                    )
                }
            };

            // 鼠标悬停到他人锁定的单元格时切换为「禁止操作」指针并弹出悬浮说明
            if my_site != 0 {
                if let Some(hp) = resp.hover_pos() {
                    if hp.x > min_vx && hp.y > min_vy && hp.x < max_vx && hp.y < max_vy {
                        let hc = view.x.index_at(hp.x);
                        let hr = view.y.index_at(hp.y);
                        let (ar, ac) = self
                            .caches.cf_inputs
                            .merges
                            .at(hr, hc)
                            .map(|(r1, c1, _, _)| (r1, c1))
                            .unwrap_or((hr, hc));
                        if self.lock_holder(ar, ac).is_some() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::NotAllowed);
                        }
                    }
                }
            }

            // 1) 绘制本表其他在线成员的实时多格选区底色、边框与彩色 ID 胶囊标签
            for (&psite, (sh, name, color, rr, cc, er, ec)) in self.doc.collab.remote.iter() {
                if *sh != self.sheet_idx || psite == my_site {
                    continue;
                }
                let r1 = (*rr).min(*er);
                let c1 = (*cc).min(*ec);
                let r2 = (*rr).max(*er);
                let c2 = (*cc).max(*ec);
                let crect = if (r1, c1) == (r2, c2) {
                    cell_visual_rect(r1, c1)
                } else {
                    cell_visual_rect(r1, c1).union(cell_visual_rect(r2, c2))
                };
                if crect.right() < min_vx
                    || crect.bottom() < min_vy
                    || crect.left() > max_vx
                    || crect.top() > max_vy
                {
                    continue;
                }
                let col = ui_kit::peer_color(*color);
                let same_locked = (r1, c1) == (r2, c2)
                    && self
                        .doc.collab.locks
                        .holder(self.sheet_idx, r1, c1)
                        .is_some_and(|h| h.site == psite);
                let peer_painter = painter.with_clip_rect(grid_overlay_clip);
                if !same_locked {
                    if (r1, c1) != (r2, c2) {
                        peer_painter.rect_filled(
                            crect,
                            0.0,
                            Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 28),
                        );
                    }
                    peer_painter.rect_stroke(
                        crect,
                        1.0,
                        Stroke::new(2.0_f32, col),
                        egui::StrokeKind::Inside,
                    );
                    peer_painter.rect_filled(
                        Rect::from_min_size(
                            egui::pos2(crect.right() - 5.0, crect.bottom() - 5.0),
                            Vec2::splat(5.0),
                        ),
                        1.0,
                        col,
                    );
                    let badge_fg = theme::best_contrast_ink(
                        col,
                        Color32::from_rgb(15, 23, 42),
                        Color32::WHITE,
                    );
                    let ng = painter.layout_no_wrap(
                        name.clone(),
                        FontId::proportional(11.0),
                        badge_fg,
                    );
                    let tag_w = (ng.size().x + 12.0).max(28.0);
                    let tag_h = 18.0;
                    let tx = crect.left().max(min_vx + 1.0).min((max_vx - tag_w - 2.0).max(min_vx + 1.0));
                    let ty = if crect.top() - tag_h - 1.0 >= min_vy {
                        crect.top() - tag_h - 1.0
                    } else {
                        (crect.bottom() + 1.0).min(max_vy - tag_h - 1.0)
                    };
                    let tag_rect = Rect::from_min_size(egui::pos2(tx, ty), Vec2::new(tag_w, tag_h));
                    peer_painter.rect_filled(tag_rect.expand(1.0), 5.0, grid_pal.grid_bg);
                    peer_painter.rect_filled(tag_rect, 4.0, col);
                    if canvas_pal.theme == theme::AppTheme::HighContrast {
                        peer_painter.rect_stroke(
                            tag_rect,
                            4.0,
                            Stroke::new(1.0_f32, canvas_pal.card_border),
                            egui::StrokeKind::Inside,
                        );
                    }
                    ui_kit::paint_medium(
                        &peer_painter,
                        tag_rect.center(),
                        Align2::CENTER_CENTER,
                        name,
                        11.0,
                        badge_fg,
                    );
                }
            }

            // 2) 绘制他人正在编辑并锁定禁用的单元格斜纹覆盖层与徽章（挂锁图标 + 用户 ID + 正在编辑）
            if my_site != 0 {
                let mut other_locks: Vec<(u32, u32, u32, String)> = self
                    .doc.collab.locks
                    .iter()
                    .filter(|((sh, _, _), h)| *sh == self.sheet_idx && h.site != my_site)
                    .map(|((_, lr, lc), h)| (lr, lc, h.site, h.name.clone()))
                    .collect();
                other_locks.sort_by_key(|(lr, lc, _, _)| (*lr, *lc));
                let lock_painter = painter.with_clip_rect(grid_overlay_clip);
                for (lr, lc, _lsite, lname) in other_locks {
                    let crect = cell_visual_rect(lr, lc);
                    if crect.right() < min_vx
                        || crect.bottom() < min_vy
                        || crect.left() > max_vx
                        || crect.top() > max_vy
                    {
                        continue;
                    }
                    // 顶层覆盖绘制他人锁格底色、斜纹与外边框
                    let wf = canvas_pal.warn_fg;
                    lock_painter.rect_filled(
                        crect.shrink(0.5),
                        0.0,
                        Color32::from_rgba_unmultiplied(wf.r(), wf.g(), wf.b(), 34),
                    );
                    let inner = crect.shrink(1.5);
                    if inner.width() > 4.0 && inner.height() > 4.0 {
                        let sp = painter.with_clip_rect(inner.intersect(grid_overlay_clip));
                        let st_s = Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(wf.r(), wf.g(), wf.b(), 44));
                        let clip = sp.clip_rect();
                        sheetcore::pattern::diagonals(
                            (inner.left(), inner.top()),
                            [clip.left(), clip.top(), clip.right(), clip.bottom()],
                            9.0,
                            false,
                            |x, y, x2, y2| {
                                sp.line_segment([egui::pos2(x, y), egui::pos2(x2, y2)], st_s);
                            },
                        );
                    }
                    lock_painter.rect_stroke(
                        crect,
                        0.0,
                        Stroke::new(2.0_f32, wf),
                        egui::StrokeKind::Inside,
                    );
                    let label = if crate::i18n::is_en() {
                        format!("{lname} is editing")
                    } else {
                        format!("{lname} 正在编辑")
                    };
                    let (lock_bg, lock_fg, lock_border) = if shell_pal.theme == theme::AppTheme::HighContrast {
                        (shell_pal.warn_bg, shell_pal.warn_fg, Some(shell_pal.warn_fg))
                    } else {
                        (canvas_pal.warn_fg, canvas_pal.on_warn(), None)
                    };
                    let lg = painter.layout_no_wrap(
                        label.clone(),
                        FontId::proportional(11.0),
                        lock_fg,
                    );
                    let badge_w = lg.size().x + 26.0;
                    let badge_h = 19.0;
                    let bx = crect
                        .left()
                        .max(min_vx + 1.0)
                        .min((max_vx - badge_w - 2.0).max(min_vx + 1.0));
                    let by = if crect.top() - badge_h - 1.0 >= min_vy {
                        crect.top() - badge_h - 1.0
                    } else {
                        (crect.bottom() + 1.0).min(max_vy - badge_h - 1.0)
                    };
                    let brect = Rect::from_min_size(egui::pos2(bx, by), Vec2::new(badge_w, badge_h));
                    lock_painter.rect_filled(brect.expand(1.0), 5.0, grid_pal.grid_bg);
                    lock_painter.rect_filled(brect, 4.0, lock_bg);
                    if let Some(bd) = lock_border {
                        lock_painter.rect_stroke(brect, 4.0, Stroke::new(1.0_f32, bd), egui::StrokeKind::Inside);
                    }
                    ui_kit::draw_padlock(
                        &lock_painter,
                        Rect::from_center_size(
                            egui::pos2(brect.left() + 10.0, brect.center().y),
                            Vec2::splat(11.0),
                        ),
                        lock_fg,
                    );
                    ui_kit::paint_medium(
                        &lock_painter,
                        egui::pos2(brect.left() + 19.0, brect.center().y),
                        Align2::LEFT_CENTER,
                        &label,
                        11.0,
                        lock_fg,
                    );
                }
            }
        }
    }

    pub(super) fn draw_audit_and_selection_overlays(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        surface: &GridSurface,
        visible: VisibleCells<'_>,
    ) {
        let view = surface.view;
        let origin = surface.view.rect.min;
        let head_w = surface.view.header.x;
        let hh = surface.view.header.y;
        let cols = surface.view.x.axis;
        let rows = surface.view.y.axis;
        let painter = surface.painter;
        let resp = surface.response;
        let readonly = surface.readonly;
        let shell_pal = theme::palette();
        let grid_pal = self.effective_grid_palette();
        let canvas_pal = grid_pal.canvas_ui_palette();
        // Ctrl+点击追加的选区：通过缓存的 SelectionIndex 按当前可视行带二分裁剪，
        // 并把各象限可见矩形合批到单个 egui::Mesh，彻底消除数千碎片选区每帧 O(K) 全扫与大量 Shape 细分。
        if !self.doc.view.extra_sel.is_empty() {
            let fx = if view.split { 0 } else { view.x.frozen_index };
            let fy = if view.split { 0 } else { view.y.frozen_index };
            let body_x = if fx > 0 { view.x.body_start } else { origin.x + head_w };
            let body_y = if fy > 0 { view.y.body_start } else { origin.y + hh };
            let root_clip = painter.clip_rect();
            let fill_col = canvas_pal.accent.gamma_multiply(0.12);
            let stroke_col = canvas_pal.accent;
            let border_t = 1.5_f32;

            let body_row_lo = visible.body_rows.first().copied().map(|r| r.saturating_sub(1));
            let body_row_hi = visible.body_rows.last().copied().map(|r| r.saturating_add(1));
            let body_col_lo = visible.body_cols.first().copied().map(|c| c.saturating_sub(1));
            let body_col_hi = visible.body_cols.last().copied().map(|c| c.saturating_add(1));

            let row_band_a = if view.split {
                visible
                    .frozen_rows
                    .first()
                    .zip(visible.frozen_rows.last())
                    .map(|(&a, &b)| (a.saturating_sub(1), b.saturating_add(1)))
            } else if fy > 0 {
                Some((0, fy - 1))
            } else {
                None
            };
            let row_band_b = body_row_lo.zip(body_row_hi);

            let sel_idx = self.selection_index();
            let mut quad_meshes: [(Option<Rect>, egui::Mesh); 4] = [
                (None, egui::Mesh::default()),
                (None, egui::Mesh::default()),
                (None, egui::Mesh::default()),
                (None, egui::Mesh::default()),
            ];

            sel_idx.visit_extra_in_row_bands(row_band_a, row_band_b, |(er1, ec1, er2, ec2)| {
                let row_bands: [(bool, Option<(u32, u32)>); 2] = if fy > 0 && er1 < fy && er2 >= fy {
                    [(true, Some((er1, fy - 1))), (false, Some((fy, er2)))]
                } else {
                    [(er1 < fy, Some((er1, er2))), (false, None)]
                };
                let col_bands: [(bool, Option<(u32, u32)>); 2] = if fx > 0 && ec1 < fx && ec2 >= fx {
                    [(true, Some((ec1, fx - 1))), (false, Some((fx, ec2)))]
                } else {
                    [(ec1 < fx, Some((ec1, ec2))), (false, None)]
                };
                for &(r_frozen, r_opt) in &row_bands {
                    let Some((br1, br2)) = r_opt else { continue };
                    if !r_frozen
                        && !view.split
                        && (body_row_hi.is_none_or(|hi| br1 > hi)
                            || body_row_lo.is_none_or(|lo| br2 < lo))
                    {
                        continue;
                    }
                    let (clip_y0, clip_y1) = if r_frozen {
                        (origin.y + hh, body_y.min(resp.rect.max.y))
                    } else {
                        (body_y, resp.rect.max.y)
                    };
                    if clip_y1 <= clip_y0 {
                        continue;
                    }
                    let y0 = if view.split {
                        view.y.position(br1)
                    } else if r_frozen {
                        view.y.frozen(br1)
                    } else {
                        view.y.body(br1)
                    };
                    let y1 = if view.split {
                        view.y.end_position(br2)
                    } else if r_frozen {
                        view.y.frozen(br2) + rows.size(br2)
                    } else {
                        view.y.body(br2) + rows.size(br2)
                    };
                    for &(c_frozen, c_opt) in &col_bands {
                        let Some((bc1, bc2)) = c_opt else { continue };
                        if !c_frozen
                            && !view.split
                            && (body_col_hi.is_none_or(|hi| bc1 > hi)
                                || body_col_lo.is_none_or(|lo| bc2 < lo))
                        {
                            continue;
                        }
                        let (clip_x0, clip_x1) = if c_frozen {
                            (origin.x + head_w, body_x.min(resp.rect.max.x))
                        } else {
                            (body_x, resp.rect.max.x)
                        };
                        if clip_x1 <= clip_x0 {
                            continue;
                        }
                        let x0 = if view.split {
                            view.x.position(bc1)
                        } else if c_frozen {
                            view.x.frozen(bc1)
                        } else {
                            view.x.body(bc1)
                        };
                        let x1 = if view.split {
                            view.x.end_position(bc2)
                        } else if c_frozen {
                            view.x.frozen(bc2) + cols.size(bc2)
                        } else {
                            view.x.body(bc2) + cols.size(bc2)
                        };
                        let band_clip = Rect::from_min_max(
                            egui::pos2(clip_x0, clip_y0),
                            egui::pos2(clip_x1, clip_y1),
                        )
                        .intersect(root_clip);
                        if band_clip.width() <= 0.0 || band_clip.height() <= 0.0 {
                            continue;
                        }
                        let raw = Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1));
                        if !raw.intersects(band_clip) {
                            continue;
                        }
                        let r = raw.intersect(band_clip.expand(4.0));
                        if r.width() <= 0.0 || r.height() <= 0.0 {
                            continue;
                        }
                        let qid = (usize::from(r_frozen) << 1) | usize::from(c_frozen);
                        let (clip_slot, mesh) = &mut quad_meshes[qid];
                        *clip_slot = Some(band_clip);
                        mesh.add_colored_rect(r, fill_col);
                        let ty = border_t.min(r.height() * 0.5);
                        let tx = border_t.min(r.width() * 0.5);
                        mesh.add_colored_rect(
                            Rect::from_min_max(r.min, egui::pos2(r.max.x, r.min.y + ty)),
                            stroke_col,
                        );
                        mesh.add_colored_rect(
                            Rect::from_min_max(egui::pos2(r.min.x, r.max.y - ty), r.max),
                            stroke_col,
                        );
                        if r.height() > ty * 2.0 {
                            mesh.add_colored_rect(
                                Rect::from_min_max(
                                    egui::pos2(r.min.x, r.min.y + ty),
                                    egui::pos2(r.min.x + tx, r.max.y - ty),
                                ),
                                stroke_col,
                            );
                            mesh.add_colored_rect(
                                Rect::from_min_max(
                                    egui::pos2(r.max.x - tx, r.min.y + ty),
                                    egui::pos2(r.max.x, r.max.y - ty),
                                ),
                                stroke_col,
                            );
                        }
                    }
                }
            });

            for (clip_opt, mesh) in quad_meshes {
                if let Some(band_clip) = clip_opt
                    && !mesh.is_empty()
                {
                    painter
                        .with_clip_rect(band_clip)
                        .add(egui::Shape::mesh(mesh));
                }
            }
        }

        // AI 待确认修改的网格高亮预览：在表格上直接标出受影响区域，悬停显示「原值 → 新值」对比
        if !readonly && self.ai_session_matches_active_doc() {
            if let Some(preview) = self
                .ai
                .pending_preview
                .as_ref()
                .filter(|p| p.sheet_idx == self.sheet_idx)
            {
                let clip = Rect::from_min_max(
                    egui::pos2(origin.x + head_w, origin.y + hh),
                    resp.rect.max,
                )
                .intersect(painter.clip_rect());
                let pp = painter.with_clip_rect(clip);
                let wf = canvas_pal.warn_fg;
                let fill = Color32::from_rgba_unmultiplied(wf.r(), wf.g(), wf.b(), 42);
                let border = wf;
                let tag_fg = canvas_pal.on_warn();
                let preview_index = ai_preview_spatial_index(ctx, preview);
                let vis_r1 = view.y.index_at(clip.top());
                let vis_r2 = view.y.index_at(clip.bottom());
                let vis_c1 = view.x.index_at(clip.left());
                let vis_c2 = view.x.index_at(clip.right());
                let frozen_y = view.y.frozen_index;
                let frozen_x = view.x.frozen_index;
                let mut draw_rect_entry = |(pr1, pc1, pr2, pc2, idx): (u32, u32, u32, u32, usize)| {
                    if !(pc2 >= vis_c1 && pc1 <= vis_c2) && !(frozen_x > 0 && pc1 < frozen_x) {
                        return;
                    }
                    let x0 = view.x.position(pc1);
                    let y0 = view.y.position(pr1);
                    let x1 = view.x.end_position(pc2);
                    let y1 = view.y.end_position(pr2);
                    let rr = Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1));
                    if !rr.intersects(clip) {
                        return;
                    }
                    pp.rect_filled(rr, 0.0, fill);
                    pp.rect_stroke(rr, 0.0, Stroke::new(2.0_f32, border), egui::StrokeKind::Inside);
                    if idx == 0 {
                        let tag = Rect::from_min_size(
                            egui::pos2(rr.left(), (rr.top() - 17.0).max(origin.y + hh + 1.0)),
                            Vec2::new(56.0, 16.0),
                        );
                        pp.rect_filled(tag, 3.0, border);
                        pp.text(
                            tag.center(),
                            Align2::CENTER_CENTER,
                            crate::i18n::pick("AI 预览", "AI Preview"),
                            FontId::proportional(11.0),
                            tag_fg,
                        );
                    }
                };
                if frozen_y > 0 {
                    preview_index.visit_row_range(0, frozen_y - 1, &mut draw_rect_entry);
                }
                let body_r1 = if frozen_y > 0 { vis_r1.max(frozen_y) } else { vis_r1 };
                if body_r1 <= vis_r2 {
                    preview_index.visit_row_range(body_r1, vis_r2, &mut draw_rect_entry);
                }
                if let Some(hp) = resp.hover_pos() {
                    if clip.contains(hp) {
                        let hr = view.y.index_at(hp.y);
                        let hc = view.x.index_at(hp.x);
                        let in_preview_rect = preview_index.contains_cell(hr, hc);
                        if in_preview_rect
                            && let Some(cell_idx) = preview_index.find_cell_index(hr, hc)
                            && let Some((_, _, old_v, new_v)) = preview.cells.get(cell_idx)
                        {
                            let old_txt = if old_v.is_empty() {
                                crate::i18n::pick("（空）", "(empty)")
                            } else {
                                old_v.as_str()
                            };
                            let tip_txt = if crate::i18n::is_en() {
                                format!(
                                    "AI will update {}:\n{}  →  {}",
                                    cell_name(hr, hc),
                                    old_txt,
                                    new_v
                                )
                            } else {
                                format!(
                                    "AI 即将修改 {}：\n{}  →  {}",
                                    cell_name(hr, hc),
                                    old_txt,
                                    new_v
                                )
                            };
                            egui::Area::new(egui::Id::new("ai_preview_hover_tip"))
                                .order(egui::Order::Tooltip)
                                .fixed_pos(hp + Vec2::new(12.0, 16.0))
                                .interactable(false)
                                .show(ctx, |ui| {
                                    ui_kit::popup_frame(ui.style())
                                        .fill(shell_pal.warn_bg)
                                        .stroke(Stroke::new(1.0_f32, shell_pal.warn_border()))
                                        .show(ui, |ui| {
                                            ui.label(
                                                egui::RichText::new(tip_txt)
                                                    .size(11.0)
                                                    .color(shell_pal.warn_fg),
                                            );
                                        });
                                });
                        }
                    }
                }
            }
        }

        // 公式审核箭头：从引用区域边缘画到公式格（按主题使用可读追踪蓝，并裁剪在网格正文区内）
        if self.doc.analysis.trace_sheet_idx == self.sheet_idx && !self.doc.analysis.trace_arrows.is_empty() {
            let clip = Rect::from_min_max(
                egui::pos2(origin.x + head_w, origin.y + hh),
                resp.rect.max,
            )
            .intersect(painter.clip_rect());
            let tp = painter.with_clip_rect(clip);
            let col = canvas_pal.info_fg;
            for &(from, to) in &self.doc.analysis.trace_arrows {
                let Some(src) = trace_bounds(view, from) else { continue };
                let Some(dst) = trace_bounds(view, (to.0, to.1, to.0, to.1)) else { continue };
                let edge = |rect: Rect, other: egui::Pos2| {
                    edge_point(rect.left(), rect.top(), rect.right(), rect.bottom(), other.x, other.y)
                };
                let (ax, ay) = edge(src, dst.center());
                let (bx, by) = edge(dst, src.center());
                let a = egui::pos2(ax, ay);
                let b = egui::pos2(bx, by);
                if !clip.intersects(Rect::from_two_pos(a, b).expand(18.0)) {
                    continue;
                }
                // 相邻格时 a/b 会贴在一起，直线等于看不见：绕一个 14px 的「桥」再折回目标，
                // 和 Excel 追踪线的观感一致，也保证任何距离都看得清
                let d = b - a;
                let nrm = if d.length() > 0.5 {
                    egui::vec2(-d.y, d.x).normalized()
                } else {
                    egui::vec2(1.0, 0.0)
                };
                let off = 14.0;
                let m1 = a + nrm * off;
                let m2 = b + nrm * off;
                tp.add(egui::Shape::line(
                    vec![a, m1, m2, b],
                    Stroke::new(1.5_f32, col),
                ));
                tp.circle_filled(m1, 0.75, col);
                tp.circle_filled(m2, 0.75, col);
                tp.circle_filled(a, 2.2, col);
                let dir = (b - m2).normalized();
                let dir = if dir.length() > 0.0 { dir } else { -nrm };
                let nn = egui::vec2(-dir.y, dir.x);
                tp.add(egui::Shape::convex_polygon(
                    vec![b, b - dir * 10.0 + nn * 4.5, b - dir * 10.0 - nn * 4.5],
                    col,
                    Stroke::NONE,
                ));
            }
        }
        // 跨表公式追踪虚线箭头 + 工作表小图标（点击弹出目标列表并跳转）
        if self.doc.analysis.trace_sheet_idx == self.sheet_idx && !self.doc.analysis.cross_sheet_traces.is_empty() {
            let clip = Rect::from_min_max(
                egui::pos2(origin.x + head_w, origin.y + hh),
                resp.rect.max,
            )
            .intersect(painter.clip_rect());
            let tp = painter.with_clip_rect(clip);
            let is_hc = canvas_pal.theme == theme::AppTheme::HighContrast;
            let mut open_cross: Option<((u32, u32), Vec<(usize, u32, u32, u32, u32)>)> = None;
            for (idx, &(cell_rc, ref targets)) in self.doc.analysis.cross_sheet_traces.iter().enumerate() {
                let Some(target_pt) = cross_trace_anchor(view, clip, cell_rc) else { continue };
                let icon_center = egui::pos2(
                    (target_pt.x - 30.0).max(clip.left() + 14.0),
                    (target_pt.y - 18.0).max(clip.top() + 12.0),
                );
                let icon_rect = Rect::from_center_size(icon_center, Vec2::new(18.0, 14.0));
                let icon_id = ui.make_persistent_id(("cross_trace_icon", idx));
                let ir = ui.interact(icon_rect.expand(3.0).intersect(clip), icon_id, Sense::click());
                if ir.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let hover_t = ui_kit::anim_hover(ctx, icon_id.with("hov"), ir.hovered());
                let dash_col = if is_hc {
                    canvas_pal.info_fg
                } else {
                    ui_kit::lerp_color(
                        canvas_pal.info_fg.lerp_to_gamma(canvas_pal.text_weak, 0.35),
                        canvas_pal.info_fg,
                        hover_t,
                    )
                };
                // 圆头虚线连接线段 + 目标格锚点圆点（匹配公式追踪线视觉重量）
                let seg_start = icon_rect.right_bottom();
                let delta = target_pt - seg_start;
                let len = delta.length().max(1.0);
                let steps = (len / 5.5).ceil().max(2.0) as usize;
                let dash_sw = 1.4_f32;
                let dash_cap = dash_sw * 0.5;
                for s in (0..steps).step_by(2) {
                    let t0 = (s as f32 / steps as f32).min(1.0);
                    let t1 = ((s + 1) as f32 / steps as f32).min(1.0);
                    let p0 = seg_start + delta * t0;
                    let p1 = seg_start + delta * t1;
                    tp.line_segment([p0, p1], Stroke::new(dash_sw, dash_col));
                    tp.circle_filled(p0, dash_cap, dash_col);
                    tp.circle_filled(p1, dash_cap, dash_col);
                }
                tp.circle_filled(target_pt, 2.0, canvas_pal.info_fg);
                // 迷你工作表图标
                paint_cross_sheet_trace_icon(&tp, icon_rect, hover_t, canvas_pal);
                let cross_tip = if crate::i18n::is_en() {
                    format!(
                        "{} cross-sheet reference(s) (click to inspect)",
                        targets.len()
                    )
                } else {
                    format!("跨表关联 {} 处引用（点击查看并跳转）", targets.len())
                };
                if ir.on_hover_text(cross_tip).clicked() {
                    open_cross = Some((cell_rc, targets.clone()));
                }
            }
            if let Some(entry) = open_cross {
                self.doc.analysis.cross_trace_popup = Some(entry);
            }
        }

        // 现代化数据透视表网格叠加层：内置数据条、极值高亮、多级展开/折叠 [+]/[-]、行列筛选 ▾、源变更刷新浮标
        {
            let piv_grid_vis = Rect::from_min_max(
                egui::pos2(origin.x + head_w, origin.y + hh),
                resp.rect.max,
            )
            .intersect(painter.clip_rect());
            if piv_grid_vis.width() > 1.0 && piv_grid_vis.height() > 1.0 {
                let piv_painter = painter.with_clip_rect(piv_grid_vis);
                self.draw_pivot_grid_overlays(
                    ui,
                    &piv_painter,
                    &|i| view.x.position(i),
                    &|i| view.y.position(i),
                    &cols,
                    &rows,
                    piv_grid_vis,
                    view.y.frozen_index,
                    view.x.frozen_index,
                    view.x.body_start,
                    view.y.body_start,
                    self.interaction.paint_scale,
                    readonly || self.chrome.dialog_modal,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_anchors_follow_frozen_panes_and_cull_million_row_connectors() {
        let cols = sheetcore::layout::Axis::new(80.0);
        let rows = sheetcore::layout::Axis::new(20.0);
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let clip = Rect::from_min_max(egui::pos2(40.0, 20.0), rect.max);
        for offset in [50_000, 1_000_000] {
            let view = GridViewport::new(
                rect, clip.min.to_vec2(), egui::pos2(120.0, 40.0), (&cols, &rows),
                (1, 1), egui::vec2(160.0, rows.pos(offset)), Vec2::ZERO, false, None, 1.0,
            );
            assert_eq!(trace_bounds(&view, (0, 0, 0, 0)).unwrap().max, egui::pos2(120.0, 40.0));
            assert_eq!(cross_trace_anchor(&view, clip, (0, 0)), Some(egui::pos2(80.0, 30.0)));
            assert_eq!(cross_trace_anchor(&view, clip, (offset + 1, 3)), Some(egui::pos2(160.0, 50.0)));
            assert_eq!(cross_trace_anchor(&view, clip, (1, 3)), None);
            assert_eq!(cross_trace_anchor(&view, clip, (offset, 3)), None);

            let scrolled = GridViewport::new(
                rect, clip.min.to_vec2(), clip.min, (&cols, &rows),
                (0, 0), egui::vec2(0.0, rows.pos(offset)), Vec2::ZERO, false, None, 1.0,
            );
            assert_eq!(cross_trace_anchor(&scrolled, clip, (0, 0)), None);
        }
    }

    #[test]
    fn cross_sheet_trace_icon_paints_cleanly_across_all_themes_and_hover_states() {
        let ctx = egui::Context::default();
        let rect = Rect::from_center_size(egui::pos2(60.0, 40.0), Vec2::new(18.0, 14.0));
        for th in theme::AppTheme::ALL {
            let pal = theme::palette_for(th);
            for hover_t in [0.0_f32, 0.5, 1.0] {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(200.0, 120.0))),
                    ..Default::default()
                };
                let out = ctx.run(input, |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            paint_cross_sheet_trace_icon(ui.painter(), rect, hover_t, pal);
                        });
                });
                let cap_circles = out
                    .shapes
                    .iter()
                    .filter(|s| matches!(s.shape, egui::Shape::Circle(_)))
                    .count();
                assert!(
                    cap_circles >= 5,
                    "{th:?} hover={hover_t}: expected rounded-cap inner grid strokes"
                );
                let has_rounded_frame = out.shapes.iter().any(|s| {
                    matches!(
                        &s.shape,
                        egui::Shape::Rect(rs)
                            if rs.rect == rect && rs.stroke.width >= 1.3 && rs.corner_radius.nw >= 2
                    )
                });
                assert!(
                    has_rounded_frame,
                    "{th:?} hover={hover_t}: expected crisp rounded outer frame"
                );
            }
        }
    }
}

/// AI 待确认预览矩形与单元格差异的缓存空间索引（按 `Arc::as_ptr` + 长度在 `egui` 临时区缓存），
/// 将每帧绘制与鼠标悬停判定从 O(N)（最高 10 万矩形）降至 O(log N + K_visible)。
#[derive(Clone)]
struct AiPreviewSpatialIndex {
    key: std::sync::Weak<crate::ai_agent::AiPendingPreview>,
    /// 按 `(r1, c1)` 排序后的 `(r1, c1, r2, c2, orig_idx)`
    sorted_rects: Vec<(u32, u32, u32, u32, usize)>,
    /// 单调非减前缀最大 `r2`：`prefix_max_r2[i] = max_{j<=i} sorted_rects[j].2`
    prefix_max_r2: Vec<u32>,
    /// 按 `(r, c)` 排序后的 `(r, c, orig_cell_idx)` 供 O(log C) 悬停差异查询
    sorted_cells: Vec<(u32, u32, usize)>,
}

impl AiPreviewSpatialIndex {
    fn build(
        key: std::sync::Weak<crate::ai_agent::AiPendingPreview>,
        rects: &[(u32, u32, u32, u32)],
        cells: &[(u32, u32, String, String)],
    ) -> Self {
        let mut sorted_rects: Vec<(u32, u32, u32, u32, usize)> = rects
            .iter()
            .enumerate()
            .map(|(idx, &(r1, c1, r2, c2))| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2), idx))
            .collect();
        sorted_rects.sort_unstable_by_key(|&(r1, c1, r2, c2, idx)| (r1, c1, r2, c2, idx));
        let mut prefix_max_r2 = Vec::with_capacity(sorted_rects.len());
        let mut cur_max = 0u32;
        for &(_, _, r2, _, _) in &sorted_rects {
            cur_max = cur_max.max(r2);
            prefix_max_r2.push(cur_max);
        }
        let mut sorted_cells: Vec<(u32, u32, usize)> = cells
            .iter()
            .enumerate()
            .map(|(idx, (r, c, _, _))| (*r, *c, idx))
            .collect();
        sorted_cells.sort_unstable_by_key(|&(r, c, idx)| (r, c, idx));
        Self {
            key,
            sorted_rects,
            prefix_max_r2,
            sorted_cells,
        }
    }

    fn visit_row_range(
        &self,
        vis_r1: u32,
        vis_r2: u32,
        mut f: impl FnMut((u32, u32, u32, u32, usize)),
    ) {
        if self.sorted_rects.is_empty() || vis_r1 > vis_r2 {
            return;
        }
        let hi = self.sorted_rects.partition_point(|r| r.0 <= vis_r2);
        if hi == 0 {
            return;
        }
        let lo = self.prefix_max_r2[..hi].partition_point(|&mr2| mr2 < vis_r1);
        for &entry in &self.sorted_rects[lo..hi] {
            if entry.2 >= vis_r1 {
                f(entry);
            }
        }
    }

    fn contains_cell(&self, row: u32, col: u32) -> bool {
        if self.sorted_rects.is_empty() {
            return false;
        }
        let hi = self.sorted_rects.partition_point(|r| r.0 <= row);
        if hi == 0 {
            return false;
        }
        let lo = self.prefix_max_r2[..hi].partition_point(|&mr2| mr2 < row);
        self.sorted_rects[lo..hi]
            .iter()
            .any(|&(r1, c1, r2, c2, _)| row >= r1 && row <= r2 && col >= c1 && col <= c2)
    }

    fn find_cell_index(&self, row: u32, col: u32) -> Option<usize> {
        let pos = self
            .sorted_cells
            .partition_point(|&(r, c, _)| (r, c) < (row, col));
        self.sorted_cells
            .get(pos)
            .filter(|&&(r, c, _)| r == row && c == col)
            .map(|&(_, _, idx)| idx)
    }
}

fn ai_preview_spatial_index(
    ctx: &egui::Context,
    preview: &std::sync::Arc<crate::ai_agent::AiPendingPreview>,
) -> std::sync::Arc<AiPreviewSpatialIndex> {
    // A Weak holds only the allocation identity. Replacing the preview
    // (including Arc::make_mut) cannot reuse the old cache's address.
    let key = std::sync::Arc::downgrade(preview);
    let cache_id = egui::Id::new("ai_preview_spatial_index_cache");
    if let Some(cached) = ctx.data(|d| {
        d.get_temp::<std::sync::Arc<AiPreviewSpatialIndex>>(cache_id)
            .filter(|c| c.key.ptr_eq(&key))
    }) {
        return cached;
    }
    let built = std::sync::Arc::new(AiPreviewSpatialIndex::build(
        key,
        &preview.rects,
        &preview.cells,
    ));
    ctx.data_mut(|d| d.insert_temp(cache_id, built.clone()));
    built
}

#[cfg(test)]
mod ai_preview_spatial_tests {
    use super::*;

    #[test]
    fn ai_preview_spatial_index_culls_100k_rects_and_matches_tall_rects() {
        let mut rects: Vec<(u32, u32, u32, u32)> = (0..100_000u32)
            .map(|i| (i * 2, 0, i * 2, 3))
            .collect();
        // 加入一个跨 50000 行的超高矩形与逆序项验证 prefix_max_r2
        rects.push((10, 5, 60_000, 7));
        let cells = vec![
            (50_000, 1, "old".into(), "new".into()),
            (50_000, 6, "a".into(), "b".into()),
        ];
        let idx = AiPreviewSpatialIndex::build(std::sync::Weak::new(), &rects, &cells);
        let mut hit = Vec::new();
        idx.visit_row_range(50_000, 50_010, |e| hit.push(e));
        // 仅命中 50000..=50010 的偶数行（6 个）+ 跨行矩形 (10,5,60000,7)
        assert_eq!(hit.len(), 7);
        assert!(hit.iter().any(|e| e.0 == 10 && e.2 == 60_000));
        assert!(idx.contains_cell(50_000, 6));
        assert!(idx.contains_cell(50_000, 2));
        assert!(!idx.contains_cell(50_001, 2));
        assert_eq!(idx.find_cell_index(50_000, 6), Some(1));
        assert_eq!(idx.find_cell_index(50_000, 2), None);
    }
}
