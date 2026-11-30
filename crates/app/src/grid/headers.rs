use super::*;

pub(super) struct GridLines<'a> {
    pub(super) painter: &'a egui::Painter,
    pub(super) pixel: f32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outline_group_and_level_share_undo_protection_and_manual_visibility() {
        let _env = crate::test_env::TestEnv::new("outline_history");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let sh = app.wb.sheet_mut(0);
        sh.row_levels.insert(1, 1);
        sh.row_levels.insert(2, 2);
        sh.hidden_rows_user.insert(2);
        sh.hidden_rows_user.insert(8);
        app.toggle_outline_group(true, 1, 2);
        assert!(app.wb.sheet(0).hidden_rows_user.contains(&1));
        app.do_undo(false);
        assert!(!app.wb.sheet(0).hidden_rows_user.contains(&1));
        assert!(app.wb.sheet(0).hidden_rows_user.contains(&2));
        app.set_outline_level(true, 3);
        assert!(!app.wb.sheet(0).hidden_rows_user.contains(&2));
        assert!(app.wb.sheet(0).hidden_rows_user.contains(&8));
        app.do_undo(false);
        assert!(app.wb.sheet(0).hidden_rows_user.contains(&2));
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection {
            sheet: true,
            ..Default::default()
        });
        app.toggle_outline_group(true, 1, 2);
        assert!(!app.wb.sheet(0).hidden_rows_user.contains(&1));
    }
}

impl GridLines<'_> {
    pub(super) fn vertical(&self, m: &mut egui::Mesh, x: f32, y0: f32, y1: f32, col: Color32) {
        if y1 > y0 {
            let left = self.painter.round_to_pixel(x - self.pixel * 0.5);
            m.add_colored_rect(
                Rect::from_min_max(egui::pos2(left, y0), egui::pos2(left + self.pixel, y1)),
                col,
            );
        }
    }
    pub(super) fn horizontal(&self, m: &mut egui::Mesh, x0: f32, x1: f32, y: f32, col: Color32) {
        if x1 > x0 {
            let top = self.painter.round_to_pixel(y - self.pixel * 0.5);
            m.add_colored_rect(
                Rect::from_min_max(egui::pos2(x0, top), egui::pos2(x1, top + self.pixel)),
                col,
            );
        }
    }
}

impl SheetApp {
    pub(super) fn filter_button(rect: Rect) -> Rect {
        Rect::from_center_size(egui::pos2(rect.right()-8.,rect.center().y),Vec2::splat(14.))
    }

    pub(super) fn handle_filter_arrow(&mut self, ctx: &egui::Context, surface: &GridSurface,
        range: Option<(u32,u32,u32,u32)>) {
        let Some((header, first, _, last)) = range else { return };
        if surface.readonly || self.dialog_modal || !surface.response.clicked() { return; }
        let Some(pos) = surface.response.interact_pointer_pos() else { return };
        let view = surface.view;
        if pos.x < view.x.header_end || pos.y < view.y.header_end { return; }
        let (r,c) = (view.y.index_at(pos.y),view.x.index_at(pos.x));
        let (r1,c1,r2,c2) = self.cf_inputs.merges.at(r,c).unwrap_or((r,c,r,c));
        if r1!=header || !(first..=last).contains(&c1) { return; }
        // Use the anchor visible in the hit pane. Split panes can display the
        // same column twice at different scroll offsets.
        let start = |axis:&geometry::PaneAxis<'_>, index, pixel| {
            if axis.frozen_index > 0 && pixel < axis.body_start { axis.frozen(index) } else { axis.body(index) }
        };
        let rect = Rect::from_min_size(egui::pos2(start(&view.x,c1,pos.x),start(&view.y,r1,pos.y)),
            egui::vec2(view.x.axis.pos(c2+1)-view.x.axis.pos(c1),view.y.axis.pos(r2+1)-view.y.axis.pos(r1)));
        let button = Self::filter_button(rect);
        if button.contains(pos) {
            self.filter_popup = FilterPopup::open_with_styles(
                self.wb.sheet(self.sheet_idx), &self.wb.styles, self.wb.date_system,self.doc_gen,
                c1,egui::pos2(button.left(),button.bottom()+1.),Some(ctx.clone()),
            );
        }
    }

    fn toggle_outline_group(&mut self, rows: bool, first: u32, last: u32) {
        let sh = self.wb.sheet(self.sheet_idx);
        let hidden = if rows {
            &sh.hidden_rows_user
        } else {
            &sh.hidden_cols
        };
        let hide = !(first..=last).all(|i| hidden.contains(&i));
        let diffs = (first..=last)
            .filter_map(|i| {
                let before = hidden.contains(&i);
                (before != hide).then_some((i, before, hide))
            })
            .collect();
        self.apply_outline_visibility(rows, diffs);
    }

    /// Level k hides grouped axes at or above k and retains ungrouped axes.
    pub(crate) fn set_outline_level(&mut self, rows: bool, k: u8) {
        let sh = self.wb.sheet(self.sheet_idx);
        let (levels, hidden) = if rows {
            (&sh.row_levels, &sh.hidden_rows_user)
        } else {
            (&sh.col_levels, &sh.hidden_cols)
        };
        let diffs = levels
            .iter()
            .filter_map(|(&index, &level)| {
                let (before, after) = (hidden.contains(&index), level >= k);
                (before != after).then_some((index, before, after))
            })
            .collect();
        if self.apply_outline_visibility(rows, diffs) {
            self.status = format!(
                "{}分级显示：显示到第 {k} 级",
                if rows { "行" } else { "列" }
            );
        }
    }

    fn apply_outline_visibility(&mut self, rows: bool, diffs: Vec<(u32, bool, bool)>) -> bool {
        use sheetcore::{protection::ProtOp, sync::SheetMetaKind, undo::MetaEdit};
        let permission = if rows {
            ProtOp::FormatRows
        } else {
            ProtOp::FormatColumns
        };
        if diffs.is_empty()
            || self.edit_blocked()
            || self.prot_denied(permission, "分级显示")
            || self.block_unsynced_guest_edit("分级显示")
        {
            return false;
        }
        if self.net.is_some() && diffs.len() > 100_000 {
            self.status = "协作模式下单次最多更改 100,000 项，请分组收展".into();
            return false;
        }
        let si = self.sheet_idx;
        let sh = self.wb.sheet(si);
        let synced_before = !sh.layout_dirty || self.sheet_layout_is_synced(sh);
        let sh = self.wb.sheet_mut(si);
        let hidden = if rows {
            &mut sh.hidden_rows_user
        } else {
            &mut sh.hidden_cols
        };
        let newly_hidden = diffs.iter().filter(|(_, _, after)| *after).count();
        if hidden.len() + newly_hidden - (diffs.len() - newly_hidden)
            >= if rows { 1_048_576 } else { 16_384 }
        {
            self.status = "工作表须保留可见的行与列".into();
            return false;
        }
        for &(index, _, after) in &diffs {
            if after {
                hidden.insert(index);
            } else {
                hidden.remove(&index);
            }
        }
        sh.layout_dirty = true;
        if let Some(net) = &self.net {
            let changes = diffs
                .iter()
                .map(|&(index, _, after)| (index, after))
                .collect();
            let kind = if rows {
                SheetMetaKind::HiddenRows(changes)
            } else {
                SheetMetaKind::HiddenCols(changes)
            };
            let sent = net.broadcast_sheet_meta(si, kind);
            self.mark_sheet_layout_synced(si, sent && synced_before);
        }
        let mut edit = MetaEdit {
            sheet: si,
            ..Default::default()
        };
        if rows {
            edit.hidden_rows_user = diffs;
        } else {
            edit.hidden_cols = diffs;
        }
        self.commit_meta_tx(
            "分级显示",
            (si, self.sel.0, self.sel.1),
            edit,
            sheetcore::tx::RecalcScope::None,
            false,
            Vec::new(),
        );
        true
    }

    pub(super) fn draw_grid_headers(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        surface: &GridSurface,
        visible: VisibleCells,
        outline: &OutlineGroups,
        lines: &GridLines,
        grid_line: Color32,
        header_line: Color32,
        dumping: bool,
        dump: &mut Vec<String>,
    ) -> (u32, u32, u32, u32) {
        let view = surface.view;
        let origin = view.rect.min;
        let avail = view.rect.size();
        let (head_w, hh) = (view.header.x, view.header.y);
        let (cols, rows) = (view.x.axis, view.y.axis);
        let (body_x, body_y) = (view.x.body_start, view.y.body_start);
        let (frozen_w, frozen_h) = (cols.pos(view.x.frozen_index), rows.pos(view.y.frozen_index));
        let (painter, resp, readonly) = (surface.painter, surface.response, surface.readonly);
        let grid_pal = theme::palette();
        let (col_depth, row_depth) = (
            outline.cols.last().map_or(0, |g| g.2) as f32,
            outline.rows.last().map_or(0, |g| g.2) as f32,
        );
        let VisibleCells {
            body_rows,
            body_cols,
            frozen_rows,
            frozen_cols,
        } = visible;
        let head_bg = grid_pal.header_bg;
        let head_fg = grid_pal.header_text;
        let head_sel = grid_pal.header_sel;
        let selected_head_fg = if grid_pal.theme == theme::AppTheme::HighContrast {
            grid_pal.accent
        } else {
            grid_pal.text
        };
        let header_a11y = self.show_headings && ui_kit::is_accesskit_active(ctx);
        // 合批网格线与表头分隔线进单一 Mesh，消除 ~120 个独立 line_segment 图元三角化开销
        let mut grid_mesh = egui::Mesh::default();
        // 筛选启用后，区域内的行号是蓝色（Excel 实测 #0066B6 一类的蓝）
        let filter_rows = self
            .wb
            .sheet(self.sheet_idx)
            .filter
            .as_ref()
            .map(|f| (f.range.0, f.range.2));
        let row_num_fg = |r: u32, selected: bool| -> Color32 {
            if let Some((r1, r2)) = filter_rows {
                if r >= r1 && r <= r2 {
                    return grid_pal.info_fg;
                }
            }
            if selected { selected_head_fg } else { head_fg }
        };

        self.cf_inputs
            .merges
            .ensure(self.wb.sheet(self.sheet_idx), self.doc_gen, self.wb_epoch);
        let head_font = FontId::new(12.0, family_named("latin"));
        // 列标题
        // Excel：选区覆盖到的列在列头上整块加深（不是只有活动格那一列）。
        let col_groups = &outline.cols;
        let mut pending_col_toggle: Vec<(u32, u32)> = Vec::new();
        let (mut sr1, mut sc1, mut sr2, mut sc2) = self.sel_rect();
        // 单格活动格落在合并区里时，Excel 会把整块合并区覆盖的行/列都高亮；多格/多行/多列选区不能被缩回单块合并区
        if sr1 == sr2 && sc1 == sc2 {
            if let Some((mr1, mc1, mr2, mc2)) = self.cf_inputs.merges.at(self.sel.0, self.sel.1) {
                sr1 = mr1;
                sc1 = mc1;
                sr2 = mr2;
                sc2 = mc2;
            }
        }
        let extra_sel = self.extra_sel.clone();
        let col_selected = |c: u32| -> bool {
            (sc1..=sc2).contains(&c)
                || extra_sel.iter().any(|&(_, ec1, _, ec2)| (ec1..=ec2).contains(&c))
        };
        let row_selected = |r: u32| -> bool {
            (sr1..=sr2).contains(&r)
                || extra_sel.iter().any(|&(er1, _, er2, _)| (er1..=er2).contains(&r))
        };
        painter.rect_filled(
            Rect::from_min_size(origin, Vec2::new(avail.x, hh)),
            0.0,
            head_bg,
        );
        // 冻结列 / 左侧拆分窗格的标题
        let frozen_colhead_clip = Rect::from_min_max(
            egui::pos2(origin.x + head_w, origin.y),
            egui::pos2(body_x, origin.y + hh),
        );
        let frozen_colhead =
            painter.with_clip_rect(frozen_colhead_clip.intersect(painter.clip_rect()));
        for &c in frozen_cols {
            let x = view.x.frozen(c);
            let w = cols.size(c);
            if x + w <= origin.x + head_w || x >= body_x {
                continue;
            }
            let is_col_sel = col_selected(c);
            if is_col_sel {
                frozen_colhead.rect_filled(
                    Rect::from_min_size(egui::pos2(x, origin.y), Vec2::new(w, hh)),
                    0.0,
                    head_sel,
                );
            }
            if self.show_headings {
                frozen_colhead.text(
                    egui::pos2(x + w / 2.0, origin.y + (hh - col_depth * 11.0) / 2.0),
                    Align2::CENTER_CENTER,
                    col_label(c),
                    head_font.clone(),
                    if is_col_sel {
                        selected_head_fg
                    } else {
                        head_fg
                    },
                );
                col_outline_button(
                    ui,
                    &frozen_colhead,
                    col_groups.as_slice(),
                    c,
                    x,
                    w,
                    origin.y,
                    hh,
                    col_depth,
                    &self.wb,
                    self.sheet_idx,
                    &mut pending_col_toggle,
                );
            }
            if x >= origin.x + head_w {
                lines.vertical(&mut grid_mesh, x, origin.y, origin.y + hh, header_line);
                if self.show_gridlines {
                    lines.vertical(
                        &mut grid_mesh,
                        x,
                        origin.y + hh,
                        origin.y + hh + avail.y,
                        grid_line,
                    );
                }
            }
        }
        // 列标带：冻结列右边的部分才画（半列滚出去时它的列标会被裁掉，和 Excel 一致）
        let colhead_clip = Rect::from_min_max(
            egui::pos2(origin.x + head_w + frozen_w, origin.y),
            egui::pos2(resp.rect.max.x, origin.y + hh),
        );
        let colhead = painter.with_clip_rect(colhead_clip.intersect(painter.clip_rect()));
        for &c in body_cols {
            let x = view.x.body(c);
            let w = cols.size(c);
            let is_col_sel = col_selected(c);
            if header_a11y {
                let col_sel = is_col_sel;
                Self::publish_header_a11y(
                    ctx,
                    resp.id.with(("ch", c)),
                    Rect::from_min_size(egui::pos2(x, origin.y), Vec2::new(w, hh)),
                    move || {
                        if col_sel {
                            format!("列 {}，已选中", col_label(c))
                        } else {
                            format!("列 {}", col_label(c))
                        }
                    },
                    true,
                    col_sel,
                );
            }
            if x + w > origin.x + head_w + frozen_w {
                if is_col_sel {
                    colhead.rect_filled(
                        Rect::from_min_size(egui::pos2(x, origin.y), Vec2::new(w, hh)),
                        0.0,
                        head_sel,
                    );
                }
                if self.show_headings {
                    colhead.text(
                        egui::pos2(x + w / 2.0, origin.y + (hh - col_depth * 11.0) / 2.0),
                        Align2::CENTER_CENTER,
                        col_label(c),
                        FontId::new(12.0, family_named("latin")),
                        if is_col_sel {
                            selected_head_fg
                        } else {
                            head_fg
                        },
                    );
                    col_outline_button(
                        ui,
                        &colhead,
                        col_groups.as_slice(),
                        c,
                        x,
                        w,
                        origin.y,
                        hh,
                        col_depth,
                        &self.wb,
                        self.sheet_idx,
                        &mut pending_col_toggle,
                    );
                }
                lines.vertical(&mut grid_mesh, x, origin.y, origin.y + hh, header_line);
                if self.show_gridlines {
                    lines.vertical(
                        &mut grid_mesh,
                        x,
                        origin.y + hh,
                        origin.y + hh + avail.y,
                        grid_line,
                    );
                }
            }
        }
        // 冻结行 / 上方拆分窗格的行标题
        let frozen_rowhead_clip = Rect::from_min_max(
            egui::pos2(origin.x, origin.y + hh),
            egui::pos2(origin.x + head_w, body_y),
        );
        let frozen_rowhead =
            painter.with_clip_rect(frozen_rowhead_clip.intersect(painter.clip_rect()));
        for &r in frozen_rows {
            let y = view.y.frozen(r);
            let h = rows.size(r);
            if h < 1.0 || y + h <= origin.y + hh || y >= body_y {
                continue;
            }
            let is_row_sel = row_selected(r);
            if is_row_sel {
                frozen_rowhead.rect_filled(
                    Rect::from_min_size(egui::pos2(origin.x, y), Vec2::new(head_w, h)),
                    0.0,
                    head_sel,
                );
            }
            if self.show_headings {
                frozen_rowhead.text(
                    egui::pos2(origin.x + (head_w - row_depth * 11.0) / 2.0, y + h / 2.0),
                    Align2::CENTER_CENTER,
                    (r + 1).to_string(),
                    FontId::new(12.0, family_named("latin")),
                    row_num_fg(r, is_row_sel),
                );
            }
            if y >= origin.y + hh {
                lines.horizontal(&mut grid_mesh, origin.x, origin.x + head_w, y, header_line);
                if self.show_gridlines {
                    lines.horizontal(
                        &mut grid_mesh,
                        origin.x + head_w,
                        origin.x + avail.x,
                        y,
                        grid_line,
                    );
                }
            }
        }
        // 左上角：分级显示的级别按钮（Excel 那里是 1/2/3），横向排行级别、竖向排列级别
        if self.show_headings && (row_depth > 0.0 || col_depth > 0.0) {
            let corner = Rect::from_min_size(origin, Vec2::new(head_w, hh));
            painter.rect_filled(corner, 0.0, head_bg);
            let bs = 12.0;
            let mut hit: Option<(bool, u8)> = None;
            let mut draw_btn = |rect: Rect, n: u8, key: (&'static str, bool, u8)| {
                let id = ui.make_persistent_id(("ol_lvl", key.1, key.2));
                let resp = ui.interact(rect, id, Sense::click());
                let bg = if resp.hovered() {
                    grid_pal.hover
                } else {
                    head_bg
                };
                painter.rect_filled(rect, 1.0, bg);
                painter.rect_stroke(
                    rect,
                    1.0,
                    Stroke::new(1.0, header_line),
                    egui::StrokeKind::Inside,
                );
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    n.to_string(),
                    egui::FontId::proportional(11.0),
                    head_fg,
                );
                if resp.clicked() {
                    hit = Some((key.1, key.2));
                }
            };
            if row_depth > 0.0 {
                for i in 0..=row_depth as u8 {
                    let x = origin.x + 2.0 + i as f32 * (bs + 1.0);
                    let y = origin.y + hh - bs - 2.0;
                    if x + bs <= origin.x + head_w {
                        draw_btn(
                            Rect::from_min_size(egui::pos2(x, y), Vec2::splat(bs)),
                            i + 1,
                            ("r", true, i + 1),
                        );
                    }
                }
            }
            if col_depth > 0.0 {
                for i in 0..=col_depth as u8 {
                    let x = origin.x + head_w - bs - 2.0;
                    let y = origin.y + 2.0 + i as f32 * (bs + 1.0);
                    if y + bs <= origin.y + hh {
                        draw_btn(
                            Rect::from_min_size(egui::pos2(x, y), Vec2::splat(bs)),
                            i + 1,
                            ("c", false, i + 1),
                        );
                    }
                }
            }
            if !readonly && let Some((is_rows, k)) = hit {
                self.set_outline_level(is_rows, k);
            }
        } else if self.show_headings {
            // 左上角全选角标（右下斜三角）：让网格左上角有明确可点语义，不再是一块空白灰块
            let x2 = origin.x + head_w - 4.0;
            let y2 = origin.y + hh - 4.0;
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(x2, y2 - 7.5),
                    egui::pos2(x2, y2),
                    egui::pos2(x2 - 7.5, y2),
                ],
                grid_pal.text_muted,
                Stroke::NONE,
            ));
        }
        let groups = &outline.rows;
        let mut pending_toggle: Vec<(u32, u32)> = Vec::new();
        // 行号栏的裁剪：冻结带以下的才画（不然半个滚出去的行号会压在冻结行上）
        let gutter_clip = Rect::from_min_max(
            egui::pos2(origin.x, origin.y + hh + frozen_h),
            egui::pos2(origin.x + head_w, resp.rect.max.y),
        );
        let gutter = painter.with_clip_rect(gutter_clip.intersect(painter.clip_rect()));
        for &r in body_rows {
            let y = view.y.body(r);
            let h = rows.size(r);
            let is_row_sel = row_selected(r);
            if header_a11y && h >= 1.0 {
                let row_sel = is_row_sel;
                Self::publish_header_a11y(
                    ctx,
                    resp.id.with(("rh", r)),
                    Rect::from_min_size(egui::pos2(origin.x, y), Vec2::new(head_w, h)),
                    move || {
                        if row_sel {
                            format!("第 {} 行，已选中", r + 1)
                        } else {
                            format!("第 {} 行", r + 1)
                        }
                    },
                    false,
                    row_sel,
                );
            }
            if h < 1.0 {
                continue;
            }
            if y + h > origin.y + hh + frozen_h {
                if is_row_sel {
                    gutter.rect_filled(
                        Rect::from_min_size(egui::pos2(origin.x, y), Vec2::new(head_w, h)),
                        0.0,
                        head_sel,
                    );
                }
                if self.show_headings {
                    gutter.text(
                        egui::pos2(origin.x + (head_w - row_depth * 11.0) / 2.0, y + h / 2.0),
                        Align2::CENTER_CENTER,
                        (r + 1).to_string(),
                        FontId::new(12.0, family_named("latin")),
                        row_num_fg(r, is_row_sel),
                    );
                    // 分级显示：明细在下方时按钮画在组最后一行下面那行，在上方时画在上面那行
                    let (sum_below, symbols_on) = {
                        let sh = self.wb.sheet(self.sheet_idx);
                        (sh.outline_summary_below, sh.outline_symbols)
                    };
                    for (gs, ge, glv) in groups.iter() {
                        if !symbols_on {
                            break;
                        }
                        let target_row = if sum_below {
                            *ge + 1
                        } else {
                            gs.saturating_sub(1)
                        };
                        if target_row != r {
                            continue;
                        }
                        let hidden = (*gs..=*ge)
                            .all(|x| self.wb.sheet(self.sheet_idx).hidden_rows_user.contains(&x));
                        let bw = 9.0;
                        let bx = origin.x + head_w - bw - 2.0 - (*glv as f32 - 1.0) * 11.0;
                        let brect = egui::Rect::from_min_size(
                            egui::pos2(bx, y + h / 2.0 - bw / 2.0),
                            Vec2::new(bw, bw),
                        );
                        let br = ui.interact(
                            brect,
                            ui.make_persistent_id(("outline_btn", *gs, *ge)),
                            Sense::click(),
                        );
                        gutter.rect_filled(
                            brect,
                            1.0,
                            if br.hovered() {
                                grid_pal.hover
                            } else {
                                head_bg
                            },
                        );
                        gutter.rect_stroke(
                            brect,
                            1.0,
                            Stroke::new(lines.pixel, header_line),
                            egui::StrokeKind::Inside,
                        );
                        let c = brect.center();
                        gutter.line_segment(
                            [egui::pos2(c.x - 2.5, c.y), egui::pos2(c.x + 2.5, c.y)],
                            Stroke::new(1.2, head_fg),
                        );
                        if hidden {
                            gutter.line_segment(
                                [egui::pos2(c.x, c.y - 2.5), egui::pos2(c.x, c.y + 2.5)],
                                Stroke::new(1.2, head_fg),
                            );
                        }
                        if br.clicked() {
                            pending_toggle.push((*gs, *ge));
                        }
                    }
                }
                // 这一行被滚到冻结带里时，线要压在冻结带下沿，不能画进冻结行
                let ly = y.max(origin.y + hh + frozen_h);
                lines.horizontal(&mut grid_mesh, origin.x, origin.x + head_w, ly, header_line);
                if self.show_gridlines {
                    lines.horizontal(
                        &mut grid_mesh,
                        origin.x + head_w,
                        origin.x + avail.x,
                        ly,
                        grid_line,
                    );
                }
            }
        }
        // 行列标头与表体沿用标头分隔线，跨主题保持相同的边界层级。
        lines.vertical(
            &mut grid_mesh,
            origin.x + head_w,
            origin.y,
            origin.y + avail.y,
            header_line,
        );
        lines.horizontal(
            &mut grid_mesh,
            origin.x,
            origin.x + avail.x,
            origin.y + hh,
            header_line,
        );
        if !grid_mesh.is_empty() {
            painter.add(egui::Shape::mesh(grid_mesh));
        }

        if !readonly {
            for (start, end) in pending_col_toggle {
                self.toggle_outline_group(false, start, end);
            }
            for (start, end) in pending_toggle {
                self.toggle_outline_group(true, start, end);
            }
        }
        if dumping {
            dump.push(format!("head_sel cols={sc1}..{sc2} rows={sr1}..{sr2}"));
        }
        (sr1, sc1, sr2, sc2)
    }
}
