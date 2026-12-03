use super::*;

pub(super) struct GridLines<'a> {
    pub(super) painter: &'a egui::Painter,
    pub(super) pixel: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct HiddenHeaderGap {
    /// Screen x (for columns) or screen y (for rows) of the hidden boundary.
    pub(super) pos: f32,
    /// First hidden 0-based index (inclusive).
    pub(super) start: u32,
    /// Last hidden 0-based index (inclusive).
    pub(super) end: u32,
    /// True when the gap sits at the leading edge of its clip strip (e.g. col A / row 1 hidden).
    pub(super) leading: bool,
    /// True when the gap sits strictly after the last visible item in its clip strip.
    pub(super) trailing: bool,
    /// True when a trailing gap sits flush with its clip strip's trailing edge (e.g. hidden last frozen col/row)
    /// and its double-line is shifted inward to remain visible inside the clip strip.
    pub(super) trailing_clamped: bool,
    /// Visual size (px) of the visible item immediately preceding the gap (0.0 if leading).
    pub(super) prev_size: f32,
    /// Visual size (px) of the visible item immediately following the gap (0.0 if trailing).
    pub(super) next_size: f32,
}

#[derive(Clone, Debug, Default)]
pub(super) struct HiddenHeaderGaps {
    pub(super) frozen_cols: Vec<HiddenHeaderGap>,
    pub(super) body_cols: Vec<HiddenHeaderGap>,
    pub(super) frozen_rows: Vec<HiddenHeaderGap>,
    pub(super) body_rows: Vec<HiddenHeaderGap>,
}

impl HiddenHeaderGaps {
    pub(super) fn col_gaps_at(&self, view: &GridViewport<'_>, x: f32) -> &[HiddenHeaderGap] {
        if view.x.frozen_index > 0 && x < view.x.body_start {
            &self.frozen_cols
        } else {
            &self.body_cols
        }
    }

    pub(super) fn row_gaps_at(&self, view: &GridViewport<'_>, y: f32) -> &[HiddenHeaderGap] {
        if view.y.frozen_index > 0 && y < view.y.body_start {
            &self.frozen_rows
        } else {
            &self.body_rows
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum HeaderDividerHit {
    ResizeVisible { index: u32, edge: f32 },
    HiddenGap(HiddenHeaderGap),
}

pub(super) fn collect_hidden_header_gaps(
    axis: &sheetcore::layout::Axis,
    visible: &[u32],
    pos_fn: impl Fn(u32) -> f32,
    clip_min: f32,
    clip_max: f32,
    pane_min_idx: u32,
    pane_max_idx: u32,
    size_scale: f32,
) -> Vec<HiddenHeaderGap> {
    let mut gaps = Vec::new();
    if clip_max <= clip_min || pane_min_idx > pane_max_idx {
        return gaps;
    }
    for &idx in visible {
        if idx > pane_min_idx && axis.size(idx - 1) <= 0.0 {
            let x = pos_fn(idx);
            if x >= clip_min - 1.0 && x <= clip_max + 1.0 {
                let end = idx - 1;
                let prev_vis = axis.prev_visible(end);
                let start = prev_vis
                    .map_or(pane_min_idx, |p| p.saturating_add(1).max(pane_min_idx));
                if start <= end {
                    let leading = x <= clip_min + 1.5;
                    let prev_size = if leading {
                        0.0
                    } else {
                        prev_vis
                            .filter(|&p| p >= pane_min_idx)
                            .map_or(0.0, |p| axis.size(p) * size_scale)
                    };
                    gaps.push(HiddenHeaderGap {
                        pos: x,
                        start,
                        end,
                        leading,
                        trailing: false,
                        trailing_clamped: false,
                        prev_size,
                        next_size: axis.size(idx) * size_scale,
                    });
                }
            }
        }
    }
    if let Some(&last) = visible.last() {
        if last < pane_max_idx && axis.size(last + 1) <= 0.0 {
            let last_size = axis.size(last) * size_scale;
            let x = pos_fn(last) + last_size;
            if x >= clip_min - 1.0 && x <= clip_max + 1.0 {
                let start = last + 1;
                let end = axis
                    .next_visible(start)
                    .map_or(pane_max_idx, |n| n.saturating_sub(1).min(pane_max_idx));
                if start <= end {
                    gaps.push(HiddenHeaderGap {
                        pos: x,
                        start,
                        end,
                        leading: false,
                        trailing: true,
                        trailing_clamped: x + 2.0 > clip_max,
                        prev_size: last_size,
                        next_size: 0.0,
                    });
                }
            }
        }
    }
    gaps
}

pub(super) fn gap_hit_range(gap: HiddenHeaderGap) -> (f32, f32) {
    if gap.leading {
        let right_reach = if gap.next_size > 0.0 {
            7.0_f32.min((gap.next_size * 0.45).max(3.5))
        } else {
            7.0
        };
        (gap.pos - 1.0, gap.pos + right_reach)
    } else if gap.trailing_clamped {
        let left_reach = if gap.prev_size > 0.0 {
            5.0_f32.min((gap.prev_size * 0.45).max(3.5))
        } else {
            5.0
        };
        (gap.pos - left_reach, gap.pos + 1.0)
    } else {
        let right_reach = if gap.next_size > 0.0 {
            5.5_f32.min((gap.next_size * 0.45).max(2.5))
        } else {
            6.0
        };
        (gap.pos - 1.0, gap.pos + right_reach)
    }
}

pub(super) fn hit_header_divider(
    p_coord: f32,
    gaps: &[HiddenHeaderGap],
    view_axis: &geometry::PaneAxis<'_>,
    header_start: f32,
    edge_zone: f32,
) -> Option<HeaderDividerHit> {
    for &gap in gaps {
        let (lo, hi) = gap_hit_range(gap);
        if p_coord >= lo && p_coord <= hi {
            return Some(HeaderDividerHit::HiddenGap(gap));
        }
    }
    let idx = view_axis.index_at((p_coord - 1.0).max(header_start));
    let edge = view_axis.position(idx) + view_axis.axis.size(idx);
    if (p_coord - edge).abs() <= edge_zone {
        return Some(HeaderDividerHit::ResizeVisible { index: idx, edge });
    }
    None
}

/// Pick the single hidden column/row index to expand when dragging a hidden header double-line open.
/// Returns `None` if all rows in the gap are hidden strictly by AutoFilter.
pub(super) fn expand_drag_target_in_gap(
    sh: &sheetcore::Sheet,
    columns: bool,
    gap: HiddenHeaderGap,
) -> Option<u32> {
    if gap.start > gap.end {
        return None;
    }
    if columns {
        return Some(if gap.trailing { gap.start } else { gap.end });
    }
    let non_filter = sh.hidden_rows.complement_in(gap.start, gap.end);
    if non_filter.is_empty() {
        return None;
    }
    if gap.trailing {
        non_filter.first().map(|&(lo, _)| lo)
    } else {
        non_filter.last().map(|&(_, hi)| hi)
    }
}

pub(super) fn format_hidden_gap_tooltip(
    sh: &sheetcore::Sheet,
    columns: bool,
    gap: HiddenHeaderGap,
) -> String {
    let count = (gap.end - gap.start) as u64 + 1;
    if columns {
        if gap.start == gap.end {
            format!("已隐藏 {} 列（向右拖动或双击展开）", col_label(gap.start))
        } else {
            format!(
                "已隐藏 {}–{} 列（共 {} 列，向右拖动或双击展开）",
                col_label(gap.start),
                col_label(gap.end),
                count
            )
        }
    } else {
        let has_manual_or_zero = sh.hidden_rows_user.intersects_range(gap.start, gap.end)
            || crate::axis_has_zero_in_range(&sh.rows, gap.start, gap.end);
        let has_filter = sh.hidden_rows.intersects_range(gap.start, gap.end);
        let filter_only = !has_manual_or_zero && has_filter;
        if filter_only {
            if gap.start == gap.end {
                format!("筛选隐藏第 {} 行（可通过筛选器恢复）", gap.start + 1)
            } else {
                format!(
                    "筛选隐藏第 {}–{} 行（共 {} 行，可通过筛选器恢复）",
                    gap.start + 1,
                    gap.end + 1,
                    count
                )
            }
        } else if has_filter {
            if gap.start == gap.end {
                format!("已隐藏第 {} 行（含筛选隐藏）", gap.start + 1)
            } else {
                format!(
                    "已隐藏第 {}–{} 行（共 {} 行，含筛选隐藏，向下拖动或双击展开）",
                    gap.start + 1,
                    gap.end + 1,
                    count
                )
            }
        } else if gap.start == gap.end {
            format!("已隐藏第 {} 行（向下拖动或双击展开）", gap.start + 1)
        } else {
            format!(
                "已隐藏第 {}–{} 行（共 {} 行，向下拖动或双击展开）",
                gap.start + 1,
                gap.end + 1,
                count
            )
        }
    }
}

pub(super) fn paint_header_tooltip_pill(ctx: &egui::Context, id_salt: &'static str, anchor: egui::Pos2, text: &str) {
    let screen = ctx.screen_rect().shrink(6.0);
    let pos = egui::pos2(
        anchor.x.clamp(screen.left(), (screen.right() - 240.0).max(screen.left())),
        anchor.y.clamp(screen.top(), (screen.bottom() - 32.0).max(screen.top())),
    );
    egui::Area::new(egui::Id::new(id_salt))
        .order(egui::Order::Tooltip)
        .interactable(false)
        .movable(false)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            let pal = theme::palette();
            ui_kit::popup_frame(ui.style())
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.label(egui::RichText::new(text).size(11.5).color(pal.text));
                });
        });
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

    #[test]
    fn hidden_header_gaps_cover_leading_middle_trailing_and_scrolled() {
        let mut cols = sheetcore::layout::Axis::new(72.0);
        cols.hide_many([0, 2, 3, 4]);
        cols.hide_ranges(&[(6, 16_383)]);
        let visible: Vec<u32> = cols.visible_indices(0..16_384).collect();
        assert_eq!(visible, vec![1, 5]);
        let gaps = collect_hidden_header_gaps(
            &cols,
            &visible,
            |c| 29.0 + cols.pos(c),
            29.0,
            800.0,
            0,
            16_383,
            1.0,
        );
        assert_eq!(gaps.len(), 3, "应检出首列、中间区间、末尾区间 3 处隐藏缝隙：{gaps:?}");
        assert_eq!((gaps[0].start, gaps[0].end, gaps[0].leading, gaps[0].trailing), (0, 0, true, false));
        assert!((gaps[0].pos - 29.0).abs() < 0.01);
        assert_eq!((gaps[1].start, gaps[1].end, gaps[1].leading, gaps[1].trailing), (2, 4, false, false));
        assert!((gaps[1].pos - 101.0).abs() < 0.01);
        assert_eq!((gaps[2].start, gaps[2].end, gaps[2].leading, gaps[2].trailing), (6, 16_383, false, true));
        assert!((gaps[2].pos - 173.0).abs() < 0.01);

        // 滚过中间隐藏缝隙（第 5 列向左滚出 20px），不应在视口内误画隐藏标记
        let scrolled = collect_hidden_header_gaps(
            &cols,
            &[5],
            |c| 29.0 + cols.pos(c) - 92.0,
            29.0,
            800.0,
            0,
            16_383,
            1.0,
        );
        assert_eq!(scrolled.len(), 1);
        assert_eq!((scrolled[0].start, scrolled[0].end, scrolled[0].trailing), (6, 16_383, true));
    }

    #[test]
    fn hidden_header_hit_test_separates_left_resize_from_hidden_gap_and_narrow_neighbors() {
        let mut cols = sheetcore::layout::Axis::new(72.0);
        cols.hide_many([1]);
        cols.set(2, 6.0);
        let rows = sheetcore::layout::Axis::new(18.0);
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
        let view = GridViewport::new(
            rect,
            egui::vec2(29.0, 19.0),
            egui::pos2(29.0, 19.0),
            (&cols, &rows),
            (0, 0),
            egui::vec2(0.0, 0.0),
            egui::vec2(0.0, 0.0),
            false,
            None,
            1.0,
        );
        let visible: Vec<u32> = cols.visible_indices(0..10).collect();
        let gaps = collect_hidden_header_gaps(
            &cols,
            &visible,
            |c| view.x.body(c),
            29.0,
            800.0,
            0,
            16_383,
            1.0,
        );
        assert_eq!(gaps.len(), 1);
        let edge = 29.0 + 72.0; // 101.0
        assert_eq!(
            hit_header_divider(edge - 3.0, &gaps, &view.x, 29.0, 3.5),
            Some(HeaderDividerHit::ResizeVisible { index: 0, edge })
        );
        assert_eq!(
            hit_header_divider(edge + 1.0, &gaps, &view.x, 29.0, 3.5),
            Some(HeaderDividerHit::HiddenGap(gaps[0]))
        );
        // 紧邻 6px 窄列 C 的右边界（107.0）不能被左侧隐藏双线吞掉
        assert_eq!(
            hit_header_divider(edge + 6.0, &gaps, &view.x, 29.0, 3.5),
            Some(HeaderDividerHit::ResizeVisible {
                index: 2,
                edge: edge + 6.0,
            })
        );

        // 冻结 A、B 两列且隐藏 B 列时，冻结区末尾双线贴着 clip_max（body_x）向内偏移，仍可精准命中
        let frozen_gaps = collect_hidden_header_gaps(
            &cols,
            &[0],
            |c| 29.0 + cols.pos(c),
            29.0,
            edge,
            0,
            1,
            1.0,
        );
        assert_eq!(frozen_gaps.len(), 1);
        assert!(frozen_gaps[0].trailing_clamped);
        assert_eq!(
            hit_header_divider(edge - 2.5, &frozen_gaps, &view.x, 29.0, 3.5),
            Some(HeaderDividerHit::HiddenGap(frozen_gaps[0]))
        );
    }

    #[test]
    fn hidden_header_gap_tooltip_and_drag_target_distinguish_manual_and_filter_rows() {
        let mut sh = sheetcore::Sheet::new("Sheet1");
        sh.hidden_cols.insert_range(1, 3);
        let col_gap = HiddenHeaderGap {
            pos: 101.0,
            start: 1,
            end: 3,
            leading: false,
            trailing: false,
            trailing_clamped: false,
            prev_size: 72.0,
            next_size: 72.0,
        };
        assert_eq!(
            format_hidden_gap_tooltip(&sh, true, col_gap),
            "已隐藏 B–D 列（共 3 列，向右拖动或双击展开）"
        );
        assert_eq!(expand_drag_target_in_gap(&sh, true, col_gap), Some(3));
        let trailing_col_gap = HiddenHeaderGap { trailing: true, ..col_gap };
        assert_eq!(expand_drag_target_in_gap(&sh, true, trailing_col_gap), Some(1));

        sh.hidden_rows.insert_range(2, 4);
        let row_gap = HiddenHeaderGap {
            pos: 55.0,
            start: 2,
            end: 4,
            leading: false,
            trailing: false,
            trailing_clamped: false,
            prev_size: 18.0,
            next_size: 18.0,
        };
        assert_eq!(
            format_hidden_gap_tooltip(&sh, false, row_gap),
            "筛选隐藏第 3–5 行（共 3 行，可通过筛选器恢复）"
        );
        assert_eq!(expand_drag_target_in_gap(&sh, false, row_gap), None);

        sh.hidden_rows.remove(&4);
        sh.hidden_rows_user.insert(4);
        let mixed_tip = format_hidden_gap_tooltip(&sh, false, row_gap);
        assert!(mixed_tip.contains("含筛选隐藏"), "混合隐藏提示应标注筛选：{mixed_tip}");
        assert_eq!(expand_drag_target_in_gap(&sh, false, row_gap), Some(4));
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

    /// 当横向合并单元格未被筛选列区间完整包含（例如筛选仅覆盖 `B1:L1` 里的 `K1:K6`）时，
    /// 不能只在合并锚点/最右端绘制单个漏斗，而应按筛选区间内各列分别绘制与响应。
    #[inline]
    pub(super) fn filter_splits_horiz_merge(
        mc1: u32,
        mc2: u32,
        filter_range: Option<(u32, u32, u32, u32)>,
    ) -> bool {
        let Some((_, fc1, _, fc2)) = filter_range else {
            return false;
        };
        mc2 > mc1 && (mc1 < fc1 || mc2 > fc2)
    }

    pub(super) fn handle_filter_arrow(&mut self, ctx: &egui::Context, surface: &GridSurface,
        range: Option<(u32,u32,u32,u32)>) {
        let Some((header, first, _, last)) = range else { return };
        if surface.readonly || self.dialog_modal { return; }
        let clicked = surface.response.clicked();
        let pos = if clicked {
            surface.response.interact_pointer_pos()
        } else if surface.response.hovered() {
            surface.response.hover_pos()
        } else {
            None
        };
        let Some(pos) = pos else { return };
        let view = surface.view;
        if pos.x < view.x.header_end || pos.y < view.y.header_end { return; }
        let (r, c) = (view.y.index_at(pos.y), view.x.index_at(pos.x));
        let (r1, c1, r2, c2) = self.cf_inputs.merges.at(r, c).unwrap_or((r, c, r, c));
        let split_horiz = Self::filter_splits_horiz_merge(c1, c2, range);
        let target_col = if split_horiz { c } else { c1 };
        if !(r1..=r2).contains(&header) || !(first..=last).contains(&target_col) { return; }
        // Use the anchor visible in the hit pane. Split panes can display the
        // same column twice at different scroll offsets.
        let start = |axis:&geometry::PaneAxis<'_>, index, pixel| {
            if axis.frozen_index > 0 && pixel < axis.body_start { axis.frozen(index) } else { axis.body(index) }
        };
        let (arrow_y, arrow_h) = if r1 < header || split_horiz {
            (start(&view.y, header, pos.y), view.y.axis.size(header))
        } else {
            (start(&view.y, r1, pos.y), view.y.axis.pos(r2 + 1) - view.y.axis.pos(r1))
        };
        let (arrow_x, arrow_w) = if split_horiz {
            (start(&view.x, c, pos.x), view.x.axis.size(c))
        } else {
            (start(&view.x, c1, pos.x), view.x.axis.pos(c2 + 1) - view.x.axis.pos(c1))
        };
        let rect = Rect::from_min_size(
            egui::pos2(arrow_x, arrow_y),
            egui::vec2(arrow_w, arrow_h),
        );
        let button = Self::filter_button(rect);
        if button.contains(pos) {
            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            if clicked {
                self.filter_popup = FilterPopup::open_with_styles(
                    self.wb.sheet(self.sheet_idx), &self.wb.styles, self.wb.date_system,self.doc_gen,
                    target_col,egui::pos2(button.left(),button.bottom()+1.),Some(ctx.clone()),
                );
            }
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
    ) -> ((u32, u32, u32, u32), HiddenHeaderGaps) {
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
        let head_fonts_gen = system_fonts::generation();
        // 列标题
        // Excel：选区覆盖到的列在列头上整块加深（不是只有活动格那一列）。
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
        // 合并 extra_sel 的行/列区间再二分查询，避免 Ctrl+G 定位出数万碎片区域时每帧 O(表头数 × N) 卡顿
        let merge_intervals = |mut raw: Vec<(u32, u32)>| -> Vec<(u32, u32)> {
            if raw.len() <= 1 {
                return raw;
            }
            raw.sort_unstable();
            let mut out: Vec<(u32, u32)> = Vec::with_capacity(raw.len().min(256));
            for (a, b) in raw {
                if let Some(last) = out.last_mut() {
                    if a <= last.1.saturating_add(1) {
                        last.1 = last.1.max(b);
                        continue;
                    }
                }
                out.push((a, b));
            }
            out
        };
        let extra_col_intervals: Vec<(u32, u32)> = if self.extra_sel.is_empty() {
            Vec::new()
        } else {
            merge_intervals(self.extra_sel.iter().map(|&(_, c1, _, c2)| (c1, c2)).collect())
        };
        let extra_row_intervals: Vec<(u32, u32)> = if self.extra_sel.is_empty() {
            Vec::new()
        } else {
            merge_intervals(self.extra_sel.iter().map(|&(r1, _, r2, _)| (r1, r2)).collect())
        };
        let interval_contains = |ivs: &[(u32, u32)], x: u32| -> bool {
            let idx = ivs.partition_point(|&(a, _)| a <= x);
            idx > 0 && x <= ivs[idx - 1].1
        };
        let interval_overlaps = |ivs: &[(u32, u32)], lo: u32, hi: u32| -> bool {
            let idx = ivs.partition_point(|&(_, b)| b < lo);
            idx < ivs.len() && ivs[idx].0 <= hi
        };
        let col_selected = |c: u32| -> bool {
            (sc1..=sc2).contains(&c) || interval_contains(&extra_col_intervals, c)
        };
        let row_selected = |r: u32| -> bool {
            (sr1..=sr2).contains(&r) || interval_contains(&extra_row_intervals, r)
        };
        let col_range_selected = |lo: u32, hi: u32| -> bool {
            (sc1 <= hi && sc2 >= lo) || interval_overlaps(&extra_col_intervals, lo, hi)
        };
        let row_range_selected = |lo: u32, hi: u32| -> bool {
            (sr1 <= hi && sr2 >= lo) || interval_overlaps(&extra_row_intervals, lo, hi)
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
                if w >= 6.0 {
                    let label_painter = if w < 32.0 {
                        frozen_colhead.with_clip_rect(
                            frozen_colhead
                                .clip_rect()
                                .intersect(Rect::from_min_size(egui::pos2(x, origin.y), Vec2::new(w, hh))),
                        )
                    } else {
                        frozen_colhead.clone()
                    };
                    let fg = if is_col_sel { selected_head_fg } else { head_fg };
                    let g = self.cf_inputs.header_galley(
                        &painter,
                        &head_font,
                        head_fonts_gen,
                        true,
                        c,
                        fg,
                    );
                    let pos = Align2::CENTER_CENTER
                        .anchor_size(
                            egui::pos2(x + w / 2.0, origin.y + (hh - col_depth * 11.0) / 2.0),
                            g.size(),
                        )
                        .min;
                    label_painter.galley(pos, g, fg);
                }
                col_outline_button(
                    ui,
                    &frozen_colhead,
                    outline,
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
                    if w >= 6.0 {
                        let label_painter = if w < 32.0 {
                            colhead.with_clip_rect(
                                colhead
                                    .clip_rect()
                                    .intersect(Rect::from_min_size(egui::pos2(x, origin.y), Vec2::new(w, hh))),
                            )
                        } else {
                            colhead.clone()
                        };
                        let fg = if is_col_sel { selected_head_fg } else { head_fg };
                        let g = self.cf_inputs.header_galley(
                            &painter,
                            &head_font,
                            head_fonts_gen,
                            true,
                            c,
                            fg,
                        );
                        let pos = Align2::CENTER_CENTER
                            .anchor_size(
                                egui::pos2(x + w / 2.0, origin.y + (hh - col_depth * 11.0) / 2.0),
                                g.size(),
                            )
                            .min;
                        label_painter.galley(pos, g, fg);
                    }
                    col_outline_button(
                        ui,
                        &colhead,
                        outline,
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
            if h <= 0.0 || y + h <= origin.y + hh || y >= body_y {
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
            if self.show_headings && h >= 8.0 {
                let label_painter = if h < 14.0 {
                    frozen_rowhead.with_clip_rect(
                        frozen_rowhead
                            .clip_rect()
                            .intersect(Rect::from_min_size(egui::pos2(origin.x, y), Vec2::new(head_w, h))),
                    )
                } else {
                    frozen_rowhead.clone()
                };
                let fg = row_num_fg(r, is_row_sel);
                let g = self.cf_inputs.header_galley(
                    &painter,
                    &head_font,
                    head_fonts_gen,
                    false,
                    r,
                    fg,
                );
                let pos = Align2::CENTER_CENTER
                    .anchor_size(
                        egui::pos2(origin.x + (head_w - row_depth * 11.0) / 2.0, y + h / 2.0),
                        g.size(),
                    )
                    .min;
                label_painter.galley(pos, g, fg);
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
        let (sum_below, symbols_on) = {
            let sh = self.wb.sheet(self.sheet_idx);
            (sh.outline_summary_below, sh.outline_symbols)
        };
        let has_row_outline = symbols_on && !outline.rows.is_empty();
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
            if h <= 0.0 {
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
                    if h >= 8.0 {
                        let label_painter = if h < 14.0 {
                            gutter.with_clip_rect(
                                gutter
                                    .clip_rect()
                                    .intersect(Rect::from_min_size(egui::pos2(origin.x, y), Vec2::new(head_w, h))),
                            )
                        } else {
                            gutter.clone()
                        };
                        let fg = row_num_fg(r, is_row_sel);
                        let g = self.cf_inputs.header_galley(
                            &painter,
                            &head_font,
                            head_fonts_gen,
                            false,
                            r,
                            fg,
                        );
                        let pos = Align2::CENTER_CENTER
                            .anchor_size(
                                egui::pos2(origin.x + (head_w - row_depth * 11.0) / 2.0, y + h / 2.0),
                                g.size(),
                            )
                            .min;
                        label_painter.galley(pos, g, fg);
                    }
                    // 分级显示：明细在下方时按钮画在组最后一行下面那行，在上方时画在上面那行（O(1) 哈希索引查询）
                    if has_row_outline
                        && let Some(row_btns) = outline.row_buttons_for(r, sum_below)
                    {
                        for &(gs, ge, glv) in row_btns {
                            let hidden = (gs..=ge)
                                .all(|x| self.wb.sheet(self.sheet_idx).hidden_rows_user.contains(&x));
                            let bw = 9.0;
                            let bx = origin.x + head_w - bw - 2.0 - (glv as f32 - 1.0) * 11.0;
                            let brect = egui::Rect::from_min_size(
                                egui::pos2(bx, y + h / 2.0 - bw / 2.0),
                                Vec2::new(bw, bw),
                            );
                            let br = ui.interact(
                                brect,
                                ui.make_persistent_id(("outline_btn", gs, ge)),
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
                                pending_toggle.push((gs, ge));
                            }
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

        // 隐藏行/列的表头双线与微箭头标记（WPS/Excel 视觉识别与悬停提示）
        let mut hidden_gaps = HiddenHeaderGaps::default();
        if self.show_headings {
            let fx = view.x.frozen_index;
            let fy = view.y.frozen_index;
            let is_split = view.split;
            let size_scale = if view.page.is_some() { self.paint_scale } else { 1.0 };
            if fx > 0 && frozen_colhead_clip.width() > 0.0 {
                let pane_max = if is_split { 16_383 } else { fx - 1 };
                hidden_gaps.frozen_cols = collect_hidden_header_gaps(
                    cols,
                    frozen_cols,
                    |c| view.x.frozen(c),
                    frozen_colhead_clip.left(),
                    frozen_colhead_clip.right(),
                    0,
                    pane_max,
                    size_scale,
                );
            }
            let body_col_min = if !is_split && fx > 0 && !frozen_cols.is_empty() {
                fx
            } else {
                0
            };
            hidden_gaps.body_cols = collect_hidden_header_gaps(
                cols,
                body_cols,
                |c| view.x.body(c),
                colhead_clip.left(),
                colhead_clip.right(),
                body_col_min,
                16_383,
                size_scale,
            );
            if fy > 0 && frozen_rowhead_clip.height() > 0.0 {
                let pane_max = if is_split { 1_048_575 } else { fy - 1 };
                hidden_gaps.frozen_rows = collect_hidden_header_gaps(
                    rows,
                    frozen_rows,
                    |r| view.y.frozen(r),
                    frozen_rowhead_clip.top(),
                    frozen_rowhead_clip.bottom(),
                    0,
                    pane_max,
                    size_scale,
                );
            }
            let body_row_min = if !is_split && fy > 0 && !frozen_rows.is_empty() {
                fy
            } else {
                0
            };
            hidden_gaps.body_rows = collect_hidden_header_gaps(
                rows,
                body_rows,
                |r| view.y.body(r),
                gutter_clip.top(),
                gutter_clip.bottom(),
                body_row_min,
                1_048_575,
                size_scale,
            );

            let can_hover_tip = !dumping
                && !self.dialog_modal
                && !self.palette_open
                && !self.file_menu_open
                && self.ctx_menu.is_none()
                && self.col_drag.is_none()
                && self.row_drag.is_none()
                && self.header_sel_drag.is_none()
                && self.header_move.is_none()
                && resp.hovered();
            let hover_pos = can_hover_tip
                .then(|| ui.ctx().pointer_interact_pos())
                .flatten()
                .filter(|&p| {
                    !self.ctx_rects.iter().any(|r| r.contains(p))
                        && !ui_kit::pointer_over_floating_window(ctx, p)
                });
            let mut hovered_col_gap: Option<HiddenHeaderGap> = None;
            let mut hovered_row_gap: Option<HiddenHeaderGap> = None;
            let mut header_tooltip: Option<(egui::Pos2, String)> = None;
            let sh = self.wb.sheet(self.sheet_idx);
            if let Some(p) = hover_pos {
                let in_col_head = p.y >= origin.y
                    && p.y < origin.y + hh
                    && p.x >= origin.x + head_w
                    && p.x <= resp.rect.max.x;
                let in_row_head = p.x >= origin.x
                    && p.x < origin.x + head_w
                    && p.y >= origin.y + hh
                    && p.y <= resp.rect.max.y;
                if in_col_head {
                    let gaps = hidden_gaps.col_gaps_at(view, p.x);
                    match hit_header_divider(p.x, gaps, &view.x, origin.x + head_w, 3.5) {
                        Some(HeaderDividerHit::HiddenGap(gap)) => {
                            hovered_col_gap = Some(gap);
                            header_tooltip = Some((
                                egui::pos2(p.x + 8.0, origin.y + hh + 4.0),
                                format_hidden_gap_tooltip(sh, true, gap),
                            ));
                        }
                        None => {
                            let c = view.x.index_at(p.x);
                            let w = cols.size(c);
                            if w > 0.0 && w < 16.0 {
                                header_tooltip = Some((
                                    egui::pos2(p.x + 8.0, origin.y + hh + 4.0),
                                    format!("列 {}（列宽 {:.0} 像素）", col_label(c), sh.cols.size(c)),
                                ));
                            }
                        }
                        _ => {}
                    }
                } else if in_row_head {
                    let gaps = hidden_gaps.row_gaps_at(view, p.y);
                    match hit_header_divider(p.y, gaps, &view.y, origin.y + hh, 3.5) {
                        Some(HeaderDividerHit::HiddenGap(gap)) => {
                            hovered_row_gap = Some(gap);
                            header_tooltip = Some((
                                egui::pos2(origin.x + head_w + 6.0, p.y - 10.0),
                                format_hidden_gap_tooltip(sh, false, gap),
                            ));
                        }
                        None => {
                            let r = view.y.index_at(p.y);
                            let h = rows.size(r);
                            if h > 0.0 && h < 12.0 {
                                header_tooltip = Some((
                                    egui::pos2(origin.x + head_w + 6.0, p.y - 10.0),
                                    format!("第 {} 行（行高 {:.0} 像素）", r + 1, sh.rows.size(r)),
                                ));
                            }
                        }
                        _ => {}
                    }
                }
            }

            let base_hidden_line = match grid_pal.theme {
                theme::AppTheme::HighContrast => grid_pal.accent,
                theme::AppTheme::Dark => grid_pal.header_bg.lerp_to_gamma(grid_pal.header_text, 0.72),
                _ => grid_pal.header_bg.lerp_to_gamma(grid_pal.header_text, 0.65),
            };
            let paint_col_gap = |p_hdr: &egui::Painter, clip: Rect, gap: HiddenHeaderGap| {
                let hovered = hovered_col_gap == Some(gap);
                let selected = col_range_selected(gap.start, gap.end);
                let line_col = if hovered || selected {
                    grid_pal.accent
                } else {
                    base_hidden_line
                };
                let slit_fill = if hovered {
                    grid_pal.accent_tint
                } else {
                    grid_pal.grid_bg
                };
                let (raw_l, raw_r) = if gap.leading {
                    (clip.left() + 1.0, clip.left() + 4.0)
                } else if gap.trailing && gap.pos + 2.0 > clip.right() {
                    (clip.right() - 4.0, clip.right() - 1.0)
                } else {
                    (gap.pos - 1.5, gap.pos + 1.5)
                };
                let ppp = p_hdr.pixels_per_point();
                let x_l = (raw_l * ppp).round() / ppp;
                let x_r = ((raw_r * ppp).round() / ppp)
                    .max(x_l + 2.5_f32.max(lines.pixel * 2.0));
                p_hdr.rect_filled(
                    Rect::from_min_max(egui::pos2(x_l, origin.y), egui::pos2(x_r, origin.y + hh)),
                    0.0,
                    slit_fill,
                );
                let stroke = Stroke::new(lines.pixel, line_col);
                p_hdr.line_segment([egui::pos2(x_l, origin.y), egui::pos2(x_l, origin.y + hh)], stroke);
                p_hdr.line_segment([egui::pos2(x_r, origin.y), egui::pos2(x_r, origin.y + hh)], stroke);
                let band_h = (hh - col_depth * 11.0).max(12.0);
                let cy = origin.y + band_h * 0.5;
                let arrow_h = 2.5;
                let arrow_w = 2.5;
                if !gap.leading
                    && x_l - 4.5 >= clip.left()
                    && (gap.prev_size >= 18.0 || gap.prev_size <= 0.0 || hovered)
                {
                    p_hdr.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(x_l - 1.0, cy - arrow_h),
                            egui::pos2(x_l - 1.0, cy + arrow_h),
                            egui::pos2(x_l - 1.0 - arrow_w, cy),
                        ],
                        line_col,
                        Stroke::NONE,
                    ));
                }
                if (!gap.trailing || x_r + 4.5 <= clip.right())
                    && (gap.next_size >= 18.0 || gap.next_size <= 0.0 || hovered)
                {
                    p_hdr.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(x_r + 1.0, cy - arrow_h),
                            egui::pos2(x_r + 1.0, cy + arrow_h),
                            egui::pos2(x_r + 1.0 + arrow_w, cy),
                        ],
                        line_col,
                        Stroke::NONE,
                    ));
                }
            };
            let paint_row_gap = |p_hdr: &egui::Painter, clip: Rect, gap: HiddenHeaderGap| {
                let hovered = hovered_row_gap == Some(gap);
                let selected = row_range_selected(gap.start, gap.end);
                let has_manual_or_zero = sh.hidden_rows_user.intersects_range(gap.start, gap.end)
                    || crate::axis_has_zero_in_range(&sh.rows, gap.start, gap.end);
                let filter_only = !has_manual_or_zero && sh.hidden_rows.intersects_range(gap.start, gap.end);
                let line_col = if hovered {
                    if filter_only { grid_pal.info_fg } else { grid_pal.accent }
                } else if filter_only {
                    grid_pal.info_fg
                } else if selected {
                    grid_pal.accent
                } else {
                    base_hidden_line
                };
                let slit_fill = if hovered {
                    if filter_only { grid_pal.info_bg } else { grid_pal.accent_tint }
                } else {
                    grid_pal.grid_bg
                };
                let (raw_t, raw_b) = if gap.leading {
                    (clip.top() + 1.0, clip.top() + 4.0)
                } else if gap.trailing && gap.pos + 2.0 > clip.bottom() {
                    (clip.bottom() - 4.0, clip.bottom() - 1.0)
                } else {
                    (gap.pos - 1.5, gap.pos + 1.5)
                };
                let ppp = p_hdr.pixels_per_point();
                let y_t = (raw_t * ppp).round() / ppp;
                let y_b = ((raw_b * ppp).round() / ppp)
                    .max(y_t + 2.5_f32.max(lines.pixel * 2.0));
                p_hdr.rect_filled(
                    Rect::from_min_max(egui::pos2(origin.x, y_t), egui::pos2(origin.x + head_w, y_b)),
                    0.0,
                    slit_fill,
                );
                let stroke = Stroke::new(lines.pixel, line_col);
                p_hdr.line_segment([egui::pos2(origin.x, y_t), egui::pos2(origin.x + head_w, y_t)], stroke);
                p_hdr.line_segment([egui::pos2(origin.x, y_b), egui::pos2(origin.x + head_w, y_b)], stroke);
                let cx = origin.x + 4.5;
                let arrow_w = 2.5;
                let arrow_h = 2.5;
                if !gap.leading
                    && y_t - 4.0 >= clip.top()
                    && (gap.prev_size >= 12.0 || gap.prev_size <= 0.0 || hovered)
                {
                    p_hdr.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(cx - arrow_w, y_t - 1.0),
                            egui::pos2(cx + arrow_w, y_t - 1.0),
                            egui::pos2(cx, y_t - 1.0 - arrow_h),
                        ],
                        line_col,
                        Stroke::NONE,
                    ));
                }
                if (!gap.trailing || y_b + 4.0 <= clip.bottom())
                    && (gap.next_size >= 12.0 || gap.next_size <= 0.0 || hovered)
                {
                    p_hdr.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(cx - arrow_w, y_b + 1.0),
                            egui::pos2(cx + arrow_w, y_b + 1.0),
                            egui::pos2(cx, y_b + 1.0 + arrow_h),
                        ],
                        line_col,
                        Stroke::NONE,
                    ));
                }
            };

            for &gap in &hidden_gaps.frozen_cols {
                paint_col_gap(&frozen_colhead, frozen_colhead_clip, gap);
                if dumping {
                    dump.push(format!(
                        "hidden-col-gap start={} end={} x={:.1} leading={} trailing={}",
                        gap.start, gap.end, gap.pos, gap.leading, gap.trailing
                    ));
                }
            }
            for &gap in &hidden_gaps.body_cols {
                paint_col_gap(&colhead, colhead_clip, gap);
                if dumping {
                    dump.push(format!(
                        "hidden-col-gap start={} end={} x={:.1} leading={} trailing={}",
                        gap.start, gap.end, gap.pos, gap.leading, gap.trailing
                    ));
                }
            }
            for &gap in &hidden_gaps.frozen_rows {
                paint_row_gap(&frozen_rowhead, frozen_rowhead_clip, gap);
                if dumping {
                    dump.push(format!(
                        "hidden-row-gap start={} end={} y={:.1} leading={} trailing={}",
                        gap.start, gap.end, gap.pos, gap.leading, gap.trailing
                    ));
                }
            }
            for &gap in &hidden_gaps.body_rows {
                paint_row_gap(&gutter, gutter_clip, gap);
                if dumping {
                    dump.push(format!(
                        "hidden-row-gap start={} end={} y={:.1} leading={} trailing={}",
                        gap.start, gap.end, gap.pos, gap.leading, gap.trailing
                    ));
                }
            }
            if let Some((anchor, tip)) = header_tooltip {
                paint_header_tooltip_pill(ctx, "header_hidden_gap_tooltip", anchor, &tip);
            }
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
        ((sr1, sc1, sr2, sc2), hidden_gaps)
    }
}
