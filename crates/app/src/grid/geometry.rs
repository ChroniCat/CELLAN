//! Bidirectional cell/screen coordinates shared by painting, hit testing, and floating objects.
use super::{PAGE_GAP, PAGE_PAD, PageGeo};
use eframe::egui::{self, Pos2, Rect};
use sheetcore::layout::Axis;

struct PageAxis<'a> {
    breaks: &'a [f32],
    scale: f32,
    paper: f32,
    margin: f32,
    origin: f32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{pos2, vec2};

    #[test]
    fn frozen_and_split_panes_hit_the_cell_at_its_painted_position() {
        let mut cols = Axis::new(40.);
        cols.set(1, 65.);
        let rows = Axis::new(22.);
        let rect = Rect::from_min_size(pos2(100., 50.), vec2(380., 250.));
        let make = |split, secondary| {
            GridViewport::new(
                rect,
                vec2(35., 20.),
                pos2(175., 92.),
                (&cols, &rows),
                (1, 1),
                vec2(65., 44.),
                secondary,
                split,
                None,
                1.,
            )
        };
        let frozen = make(false, vec2(0., 0.));
        assert_eq!(frozen.x.index_at(frozen.x.position(0) + 1.), 0);
        assert_eq!(frozen.y.index_at(frozen.y.position(0) + 1.), 0);
        assert_eq!(frozen.x.index_at(frozen.x.position(2) + 1.), 2);
        assert_eq!(frozen.y.index_at(frozen.y.position(3) + 1.), 3);
        let split = make(true, vec2(40., 22.));
        assert_eq!(split.x.index_at(split.x.frozen(1) + 1.), 1);
        assert_eq!(split.y.index_at(split.y.frozen(1) + 1.), 1);
        assert_eq!(split.x.index_at(split.x.position(3) + 1.), 3);

        // Trailing edge of last frozen row/col must stay in the frozen pane when scrolled,
        // rather than jumping into the scrolled body like position(frozen_index).
        let scrolled = GridViewport::new(
            rect,
            vec2(35., 20.),
            pos2(175., 92.),
            (&cols, &rows),
            (1, 1),
            vec2(500., 400.),
            vec2(0., 0.),
            false,
            None,
            1.,
        );
        assert!(scrolled.x.end_position(0) > scrolled.x.position(0));
        assert_eq!(scrolled.x.end_position(0), scrolled.x.position(0) + cols.size(0));
        assert!(scrolled.y.end_position(0) > scrolled.y.position(0));
        assert_eq!(scrolled.y.end_position(0), scrolled.y.position(0) + rows.size(0));
    }

    #[test]
    fn textbox_screen_rect_roundtrips_at_zoom_and_frozen_panes() {
        let cols = Axis::new(72.);
        let rows = Axis::new(22.);
        let zoom = 1.5_f32;
        let rect = Rect::from_min_size(pos2(0., 120.), vec2(1200., 620.));
        let header = vec2(46., 22.);
        let body = pos2(
            rect.left() + header.x + cols.pos(2) * zoom,
            rect.top() + header.y + rows.pos(2) * zoom,
        );
        let view = GridViewport::new(
            rect,
            header,
            body,
            (&cols, &rows),
            (2, 2),
            vec2(120., 60.),
            vec2(0., 0.),
            false,
            None,
            zoom,
        );
        let target = Rect::from_min_size(pos2(360., 300.), vec2(180., 96.));
        let mut tb = sheetcore::textbox::TextBox::default();
        view.set_textbox_screen_rect(&mut tb, target);
        let roundtrip = view.textbox_rect(&tb);
        assert!(
            (roundtrip.left() - target.left()).abs() < 1.5
                && (roundtrip.top() - target.top()).abs() < 1.5
                && (roundtrip.width() - target.width()).abs() < 1.5
                && (roundtrip.height() - target.height()).abs() < 1.5,
            "zoom/frozen screen rect mismatch: expected={target:?} actual={roundtrip:?}"
        );
    }

    #[test]
    fn selection_hit_zones_prevent_blind_spots_and_keep_cell_center_safe() {
        let clip = Rect::from_min_max(pos2(35., 20.), pos2(800., 600.));
        // Standard 72x18 cell at A1
        let sel = Rect::from_min_size(pos2(35., 20.), vec2(72., 18.));
        let zones = SelectionHitZones::new(sel, clip);

        // Center of cell is safe interior (neither fill handle nor border)
        assert!(!zones.hit_fill_handle(sel.center()));
        assert!(!zones.hit_selection_border(sel.center()));
        // Safe vertical interior is at least 12px out of 18px (y in (23..35))
        assert!(!zones.hit_selection_border(pos2(71., 23.5)));
        assert!(!zones.hit_selection_border(pos2(71., 34.5)));

        // Border band: 3px inward and 2px outward around the 2px inside border stroke
        assert!(zones.hit_selection_border(pos2(71., 37.5))); // 0.5px inside bottom edge
        assert!(zones.hit_selection_border(pos2(71., 39.5))); // 1.5px outward into row below
        assert!(!zones.hit_selection_border(pos2(71., 40.5))); // 2.5px outward belongs to neighbor cell!
        assert!(zones.hit_selection_border(pos2(108.5, 29.))); // 1.5px outward right edge
        assert!(!zones.hit_selection_border(pos2(109.5, 29.))); // 2.5px outward belongs to neighbor cell!

        // Fill handle corner is strictly owned by fill handle, NEVER border
        let corner = sel.right_bottom();
        assert!(zones.hit_fill_handle(corner));
        assert!(!zones.hit_selection_border(corner));
        assert!(zones.hit_fill_handle(pos2(corner.x + 4.0, corner.y + 4.0)));
        assert!(!zones.hit_selection_border(pos2(corner.x + 4.0, corner.y + 4.0)));
        // 5px outside the corner belongs cleanly to the neighbor cell (down from old 7px!)
        assert!(!zones.hit_fill_handle(pos2(corner.x + 5.0, corner.y + 5.0)));
        assert!(!zones.hit_selection_border(pos2(corner.x + 5.0, corner.y + 5.0)));

        // Top/left edges outside clip (headers) cannot be hit
        assert!(!zones.hit_selection_border(pos2(34.0, 29.0)));
        assert!(!zones.hit_selection_border(pos2(71.0, 19.0)));
    }

    #[test]
    fn selection_hit_zones_preserve_safe_center_on_zoomed_out_small_cells() {
        let clip = Rect::from_min_max(pos2(35., 20.), pos2(800., 600.));
        // 50% zoom: 36x9 cell
        let tiny = Rect::from_min_size(pos2(100., 100.), vec2(36., 9.));
        let zones = SelectionHitZones::new(tiny, clip);
        assert!(!zones.hit_fill_handle(tiny.center()));
        assert!(!zones.hit_selection_border(tiny.center()));
        // Still keeps bottom-right fill handle usable
        assert!(zones.hit_fill_handle(tiny.right_bottom()));
    }

    #[test]
    fn selection_hit_zones_ignore_clipped_hidden_or_offscreen_selection() {
        let clip = Rect::from_min_max(pos2(35., 80.), pos2(800., 600.));
        // Selection scrolled behind frozen pane above clip.top()
        let behind_frozen = Rect::from_min_size(pos2(35., 40.), vec2(72., 18.));
        let zones = SelectionHitZones::new(behind_frozen, clip);
        assert!(zones.fill_handle_hit.is_none());
        assert!(!zones.hit_selection_border(pos2(71., 58.)));
        assert!(!zones.hit_selection_border(pos2(71., 80.5)));

        // Zero-height hidden row selection
        let hidden = Rect::from_min_size(pos2(35., 120.), vec2(72., 0.));
        let hzones = SelectionHitZones::new(hidden, clip);
        assert!(hzones.fill_handle_hit.is_none());
        assert!(!hzones.hit_selection_border(pos2(71., 120.)));
    }

    #[test]
    fn ref_quad_border_hit_respects_edges_clip_interior_and_nudge() {
        let ref_clip = Rect::from_min_max(pos2(35., 20.), pos2(800., 600.));
        let qraw = Rect::from_min_size(pos2(150., 100.), vec2(72., 44.));
        let qclip = ref_clip;

        // Interior center is never grabbed as a border
        assert!(hit_ref_quad_border(qraw, qclip, ref_clip, [true; 4], qraw.center()).is_none());

        // Outer side of top edge (2px above) hits and nudges back inside qraw
        let outer_top = pos2(186., 98.);
        let (dist, nudge) =
            hit_ref_quad_border(qraw, qclip, ref_clip, [true; 4], outer_top).expect("top border hit");
        assert!((dist - 2.0).abs() < 1e-3);
        let eff = outer_top + nudge;
        assert!(qraw.contains(eff), "nudged point {eff:?} must sit inside {qraw:?}");
        assert!((eff.x - outer_top.x).abs() < 1e-3);

        // Disabled frozen-pane seam (bottom edge = false) must not hit
        let bottom = pos2(186., 144.);
        assert!(hit_ref_quad_border(qraw, qclip, ref_clip, [true, true, true, false], bottom).is_none());
        assert!(hit_ref_quad_border(qraw, qclip, ref_clip, [true; 4], bottom).is_some());

        // Points outside ref_clip (e.g. column/row headers) never hit
        let top_left_cell = Rect::from_min_size(pos2(35., 20.), vec2(72., 22.));
        assert!(hit_ref_quad_border(top_left_cell, qclip, ref_clip, [true; 4], pos2(60., 19.)).is_none());
        assert!(hit_ref_quad_border(top_left_cell, qclip, ref_clip, [true; 4], pos2(34., 30.)).is_none());
    }

    #[test]
    fn cell_move_drag_blocks_micro_slips_and_clamps_outward_border_start() {
        // Grabbed right border 1.5px outward (x=108.5 maps to col 1, but selection is A1=(0,0))
        let mut drag = CellMoveDrag::begin((0, 0, 0, 0), (0, 1), pos2(108.5, 29.0), false);
        assert_eq!(drag.start_cell, (0, 0));

        // Fast 7.5px accidental hand slip into B1 does not arm or commit move
        assert_eq!(drag.update_and_delta(pos2(116.0, 29.0), (0, 1), false), (0, 0));
        assert!(!drag.committed);

        // Deliberate 12px drag into B1 commits and snaps cleanly (even on a wide 200px column)
        assert_eq!(drag.update_and_delta(pos2(120.5, 29.0), (0, 1), false), (0, 1));
        assert!(drag.committed);

        // Dragging back onto original cell A1 returns zero delta (safe drop = no-op)
        assert_eq!(drag.update_and_delta(pos2(70.0, 29.0), (0, 0), false), (0, 0));
    }

    #[test]
    fn selection_rect_subtraction_and_coverage_split_cleanly_at_boundaries() {
        // Punching one cell out of a 5-row vertical strip splits into top + bottom strips.
        let split = subtract_rect_from_all(&[(383, 3, 387, 3)], (384, 3, 384, 3));
        assert_eq!(split, vec![(383, 3, 383, 3), (385, 3, 387, 3)]);

        // Punching center of 3x3 leaves 4 disjoint strips covering the remaining 8 cells.
        let ring = subtract_rect_from_all(&[(0, 0, 2, 2)], (1, 1, 1, 1));
        assert_eq!(ring, vec![(0, 0, 0, 2), (2, 0, 2, 2), (1, 0, 1, 0), (1, 2, 1, 2)]);
        assert!(!rect_contains_cell((0, 0, 0, 2), (1, 1)));
        assert!(ring.iter().all(|&r| !rect_contains_cell(r, (1, 1))));
        let total_cells: u64 = ring
            .iter()
            .map(|&(r1, c1, r2, c2)| u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1))
            .sum();
        assert_eq!(total_cells, 8);

        // Removing the only selected cell yields empty so callers can guard against empty selection.
        assert!(subtract_rect_from_all(&[(0, 0, 0, 0)], (0, 0, 0, 0)).is_empty());

        // Whole-sheet / max-coordinate boundaries do not underflow or overflow.
        let without_a1 = subtract_rect_from_all(&[(0, 0, 1_048_575, 16_383)], (0, 0, 0, 0));
        assert_eq!(without_a1, vec![(1, 0, 1_048_575, 16_383), (0, 1, 0, 16_383)]);
        let without_last = subtract_rect_from_all(
            &[(0, 0, 1_048_575, 16_383)],
            (1_048_575, 16_383, 1_048_575, 16_383),
        );
        assert_eq!(without_last, vec![(0, 0, 1_048_574, 16_383), (1_048_575, 0, 1_048_575, 16_382)]);

        // Coverage checks across multi-area unions.
        assert!(rect_fully_covered_by((384, 0, 384, 16_383), &[(383, 0, 387, 16_383)]));
        assert!(!rect_fully_covered_by((384, 0, 384, 16_383), &[(384, 3, 384, 3)]));
        assert!(rect_fully_covered_by((0, 0, 1, 1), &[(0, 0, 0, 1), (1, 0, 1, 1)]));
    }

    #[test]
    fn pane_axis_index_at_before_body_returns_first_visible_index() {
        let mut rows = Axis::new(22.0);
        rows.set(0, 0.0);
        rows.set(1, 0.0);
        let cols = Axis::new(72.0);
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0));
        let view = GridViewport::new(
            rect,
            vec2(40.0, 22.0),
            pos2(40.0, 22.0),
            (&cols, &rows),
            (0, 0),
            vec2(0.0, 0.0),
            vec2(0.0, 0.0),
            false,
            None,
            1.0,
        );
        // Pointer above body(0) (e.g. dragged into header strip) must resolve to first visible row 2,
        // NOT raw hidden row 0!
        assert_eq!(view.y.index_at(view.y.body(0) - 10.0), 2);
        assert_eq!(view.y.index_at(view.y.body(0) - 1.0), 2);

        // Same for hidden leading columns.
        let mut hidden_cols = Axis::new(72.0);
        hidden_cols.set(0, 0.0);
        hidden_cols.set(1, 0.0);
        hidden_cols.set(2, 0.0);
        let view_c = GridViewport::new(
            rect,
            vec2(40.0, 22.0),
            pos2(40.0, 22.0),
            (&hidden_cols, &rows),
            (0, 0),
            vec2(0.0, 0.0),
            vec2(0.0, 0.0),
            false,
            None,
            1.0,
        );
        assert_eq!(view_c.x.index_at(view_c.x.body(0) - 8.0), 3);

        // Visible row 0 remains 0.
        let vis_rows = Axis::new(22.0);
        let view_vis = GridViewport::new(
            rect,
            vec2(40.0, 22.0),
            pos2(40.0, 22.0),
            (&cols, &vis_rows),
            (0, 0),
            vec2(0.0, 0.0),
            vec2(0.0, 0.0),
            false,
            None,
            1.0,
        );
        assert_eq!(view_vis.y.index_at(view_vis.y.body(0) - 5.0), 0);
    }
}

pub(crate) type CellRect = (u32, u32, u32, u32);

#[inline]
pub(crate) fn normalize_cell_rect(a: (u32, u32), b: (u32, u32)) -> CellRect {
    (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1))
}

#[inline]
pub(crate) fn rect_contains_cell(rect: CellRect, cell: (u32, u32)) -> bool {
    cell.0 >= rect.0 && cell.0 <= rect.2 && cell.1 >= rect.1 && cell.1 <= rect.3
}

/// Subtract `cut` from `rect`, appending 0..=4 non-overlapping remaining rectangles to `out`.
pub(crate) fn subtract_cell_rect(rect: CellRect, cut: CellRect, out: &mut Vec<CellRect>) {
    let (r1, c1, r2, c2) = rect;
    let (kr1, kc1, kr2, kc2) = cut;
    if r2 < kr1 || r1 > kr2 || c2 < kc1 || c1 > kc2 {
        out.push(rect);
        return;
    }
    let ir1 = r1.max(kr1);
    let ir2 = r2.min(kr2);
    let ic1 = c1.max(kc1);
    let ic2 = c2.min(kc2);
    if r1 < ir1 {
        out.push((r1, c1, ir1 - 1, c2));
    }
    if ir2 < r2 {
        out.push((ir2 + 1, c1, r2, c2));
    }
    if c1 < ic1 {
        out.push((ir1, c1, ir2, ic1 - 1));
    }
    if ic2 < c2 {
        out.push((ir1, ic2 + 1, ir2, c2));
    }
}

/// Subtract `cut` from every rectangle in `rects`, returning all remaining non-empty pieces.
pub(crate) fn subtract_rect_from_all(rects: &[CellRect], cut: CellRect) -> Vec<CellRect> {
    let mut out = Vec::with_capacity(rects.len() + 3);
    for &rect in rects {
        subtract_cell_rect(rect, cut, &mut out);
    }
    out
}

/// True if every cell in `target` is covered by the union of `rects`.
pub(crate) fn rect_fully_covered_by(target: CellRect, rects: &[CellRect]) -> bool {
    let (tr1, tc1, tr2, tc2) = target;
    let mut uncovered = vec![target];
    for &(r1, c1, r2, c2) in rects {
        if uncovered.is_empty() {
            return true;
        }
        if r2 < tr1 || r1 > tr2 || c2 < tc1 || c1 > tc2 {
            continue;
        }
        let mut next = Vec::with_capacity(uncovered.len() + 3);
        for u in uncovered {
            subtract_cell_rect(u, (r1, c1, r2, c2), &mut next);
            if next.len() > 256 {
                return false;
            }
        }
        uncovered = next;
    }
    uncovered.is_empty()
}

impl PageGeo {
    pub(crate) fn compute(
        sh: &sheetcore::Sheet,
        cols: &Axis,
        rows: &Axis,
        view_mode: u8,
        zoom: f32,
    ) -> Option<Self> {
        let (pr1, pc1, _, _) = sh.page.print_area.or_else(|| sh.used_bounds())?;
        let ps = &sh.page;
        let scale = ps.scale_factor(sh).max(0.1);
        let (pw_print, ph_print) = ps.printable_px();
        let (pw_print, ph_print) = (pw_print * zoom, ph_print * zoom);
        let content_w = pw_print / scale;
        let content_h = ph_print / scale;
        let (ml, mr, mt, mb) = if view_mode == 2 {
            (0.0, 0.0, 0.0, 0.0)
        } else {
            (
                ps.margins[0] * 96.0 * zoom,
                ps.margins[1] * 96.0 * zoom,
                ps.margins[2] * 96.0 * zoom,
                ps.margins[3] * 96.0 * zoom,
            )
        };
        let paper_w = pw_print + ml + mr;
        let paper_h = ph_print + mt + mb;
        let (bx, by) = sheetcore::page::page_breaks(sh);
        let bx: Vec<f32> = bx.iter().map(|v| v * scale * zoom).collect();
        let by: Vec<f32> = by.iter().map(|v| v * scale * zoom).collect();
        let pages_x = bx.len() + 1;
        let pages_y = by.len() + 1;
        let total_w = pages_x as f32 * paper_w + pages_x.saturating_sub(1) as f32 * PAGE_GAP;
        let total_h = pages_y as f32 * paper_h + pages_y.saturating_sub(1) as f32 * PAGE_GAP;
        Some(Self {
            bx,
            by,
            paper_w,
            paper_h,
            ml,
            mr,
            mt,
            mb,
            content_w,
            content_h,
            origin_x: cols.pos(pc1),
            origin_y: rows.pos(pr1),
            area_r1: pr1,
            area_c1: pc1,
            pages_x,
            pages_y,
            total_w,
            total_h,
            scale,
        })
    }

    #[inline]
    fn to_page_axis(
        pos: f32,
        origin: f32,
        scale: f32,
        breaks: &[f32],
        paper: f32,
        margin: f32,
    ) -> f32 {
        let rel = (pos - origin) * scale;
        let n = breaks.partition_point(|&b| b <= rel);
        let start = n.checked_sub(1).map_or(0.0, |i| breaks[i]);
        PAGE_PAD + margin + (rel - start) + n as f32 * (paper + PAGE_GAP)
    }

    #[inline]
    pub(crate) fn to_page_x(&self, pos: f32) -> f32 {
        Self::to_page_axis(pos, self.origin_x, self.scale, &self.bx, self.paper_w, self.ml)
    }

    #[inline]
    pub(crate) fn to_page_y(&self, pos: f32) -> f32 {
        Self::to_page_axis(pos, self.origin_y, self.scale, &self.by, self.paper_h, self.mt)
    }

    pub(crate) fn row_index_at(&self, rows: &Axis, page_y: f32) -> u32 {
        if page_y < self.to_page_y(rows.pos(0)) {
            return rows.next_visible(0).unwrap_or(0);
        }
        let (mut lo, mut hi) = (0u32, 1_048_575u32);
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            if self.to_page_y(rows.pos(mid)) <= page_y {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    }
}

pub(super) struct PaneAxis<'a> {
    pub(super) axis: &'a Axis,
    pub(super) header_end: f32,
    pub(super) body_start: f32,
    pub(super) scroll: f32,
    pub(super) frozen_index: u32,
    split_scroll: f32,
    edge: f32,
    split: bool,
    limit: u32,
    frozen_extent: f32,
    page: Option<PageAxis<'a>>,
}

impl PaneAxis<'_> {
    pub(super) fn body(&self, index: u32) -> f32 {
        let pos = self.axis.pos(index);
        if let Some(page) = &self.page {
            let rel = (pos - page.origin) * page.scale;
            let n = page.breaks.partition_point(|&b| b <= rel);
            let start = n.checked_sub(1).map_or(0.0, |i| page.breaks[i]);
            self.body_start
                + PAGE_PAD
                + page.margin
                + ((rel - start) + n as f32 * (page.paper + PAGE_GAP))
                - self.scroll
        } else {
            self.body_start + pos - self.frozen_extent - self.scroll
        }
    }

    pub(super) fn frozen(&self, index: u32) -> f32 {
        self.header_end + self.axis.pos(index) - self.split_scroll
    }

    pub(super) fn position(&self, index: u32) -> f32 {
        if !self.split {
            return if index < self.frozen_index {
                self.frozen(index)
            } else {
                self.body(index)
            };
        }
        let body = self.body(index);
        if body >= self.body_start && body < self.edge {
            return body;
        }
        let secondary = self.frozen(index);
        if self.frozen_index > 0
            && secondary + self.axis.size(index) > self.header_end
            && secondary < self.body_start
        {
            secondary
        } else {
            body
        }
    }

    /// Trailing edge pixel of `index` (`position(index) + size(index)`), staying
    /// inside the frozen pane when `index == frozen_index - 1` instead of jumping
    /// into the scrolled body region like `position(index + 1)`.
    pub(super) fn end_position(&self, index: u32) -> f32 {
        self.position(index) + self.axis.size(index)
    }

    pub(super) fn index_at(&self, pixel: f32) -> u32 {
        if self.page.is_some() {
            if pixel < self.body(0) {
                return self.axis.next_visible(0).unwrap_or(0);
            }
            let (mut lo, mut hi) = (0, self.limit);
            while lo < hi {
                let mid = (lo + hi + 1) / 2;
                if self.body(mid) <= pixel {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            lo
        } else if self.frozen_index > 0 && pixel < self.body_start {
            self.axis
                .index_at((self.split_scroll + pixel - self.header_end).max(0.0))
        } else {
            self.axis
                .index_at((self.frozen_extent + self.scroll + (pixel - self.body_start)).max(0.0))
        }
    }
}

pub(super) struct GridViewport<'a> {
    pub(super) x: PaneAxis<'a>,
    pub(super) y: PaneAxis<'a>,
    pub(super) rect: Rect,
    pub(super) header: egui::Vec2,
    /// Left/top space inside `header` reserved for row/column outline gutters (`x` = row gutter width, `y` = col gutter height).
    pub(super) outline_gutter: egui::Vec2,
    pub(super) page: Option<&'a PageGeo>,
    pub(super) split: bool,
    pub(super) zoom: f32,
}

impl<'a> GridViewport<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        rect: Rect,
        header: egui::Vec2,
        body: Pos2,
        axes: (&'a Axis, &'a Axis),
        frozen: (u32, u32),
        scroll: egui::Vec2,
        split_scroll: egui::Vec2,
        split: bool,
        page: Option<&'a PageGeo>,
        zoom: f32,
    ) -> Self {
        let x = PaneAxis {
            axis: axes.0,
            header_end: rect.left() + header.x,
            body_start: body.x,
            scroll: scroll.x,
            frozen_index: frozen.1,
            split_scroll: split_scroll.x,
            edge: rect.right(),
            split,
            limit: 16_383,
            frozen_extent: axes.0.pos(frozen.1),
            page: page.map(|g| PageAxis {
                breaks: &g.bx,
                scale: g.scale,
                paper: g.paper_w,
                margin: g.ml,
                origin: g.origin_x,
            }),
        };
        let y = PaneAxis {
            axis: axes.1,
            header_end: rect.top() + header.y,
            body_start: body.y,
            scroll: scroll.y,
            frozen_index: frozen.0,
            split_scroll: split_scroll.y,
            edge: rect.bottom(),
            split,
            limit: 1_048_575,
            frozen_extent: axes.1.pos(frozen.0),
            page: page.map(|g| PageAxis {
                breaks: &g.by,
                scale: g.scale,
                paper: g.paper_h,
                margin: g.mt,
                origin: g.origin_y,
            }),
        };
        Self {
            x,
            y,
            rect,
            header,
            outline_gutter: egui::Vec2::ZERO,
            page,
            split,
            zoom: zoom.clamp(0.1, 4.0),
        }
    }

    #[inline]
    pub(super) fn with_outline_gutter(mut self, outline_gutter: egui::Vec2) -> Self {
        self.outline_gutter = outline_gutter;
        self
    }

    #[inline]
    pub(super) fn col_header_top(&self) -> f32 {
        self.rect.top() + self.outline_gutter.y
    }

    #[inline]
    pub(super) fn row_header_left(&self) -> f32 {
        self.rect.left() + self.outline_gutter.x
    }

    #[inline]
    pub(super) fn in_col_header(&self, p: Pos2) -> bool {
        self.header.y > self.outline_gutter.y
            && p.y >= self.col_header_top()
            && p.y < self.rect.top() + self.header.y
            && p.x >= self.rect.left() + self.header.x
            && p.x <= self.rect.right()
    }

    #[inline]
    pub(super) fn in_row_header(&self, p: Pos2) -> bool {
        self.header.x > self.outline_gutter.x
            && p.x >= self.row_header_left()
            && p.x < self.rect.left() + self.header.x
            && p.y >= self.rect.top() + self.header.y
            && p.y <= self.rect.bottom()
    }

    #[inline]
    pub(super) fn in_select_all_corner(&self, p: Pos2) -> bool {
        self.header.x > self.outline_gutter.x
            && self.header.y > self.outline_gutter.y
            && p.x >= self.row_header_left()
            && p.x < self.rect.left() + self.header.x
            && p.y >= self.col_header_top()
            && p.y < self.rect.top() + self.header.y
    }

    pub(super) fn picture_rect(&self, p: &sheetcore::pic::Picture) -> Rect {
        let (r1, c1, r2, c2) = p.rect;
        let offset = |emu: i64| emu as f32 / 9525.0 * self.zoom;
        Rect::from_min_max(
            egui::pos2(
                self.x.position(c1) + offset(p.off[0]),
                self.y.position(r1) + offset(p.off[1]),
            ),
            egui::pos2(
                self.x.position(c2) + offset(p.off[2]),
                self.y.position(r2) + offset(p.off[3]),
            ),
        )
    }

    pub(super) fn chart_rect_for(
        &self,
        anchor: (u32, u32, u32, u32),
        placement: sheetcore::charts::ChartPlacement,
    ) -> Rect {
        let (r1, c1, r2, c2) = anchor;
        match placement {
            sheetcore::charts::ChartPlacement::CellFit => Rect::from_min_max(
                egui::pos2(self.x.position(c1), self.y.position(r1)),
                egui::pos2(self.x.position(c2), self.y.position(r2)),
            ),
            sheetcore::charts::ChartPlacement::FreeSize {
                col_off,
                row_off,
                width_emu,
                height_emu,
            } => {
                let scale = self.zoom / (sheetcore::charts::EMU_PER_PX as f32);
                let x0 = self.x.position(c1) + (col_off as f32) * scale;
                let y0 = self.y.position(r1) + (row_off as f32) * scale;
                let w = ((width_emu as f32) * scale).max(8.0 * self.zoom);
                let h = ((height_emu as f32) * scale).max(8.0 * self.zoom);
                Rect::from_min_size(egui::pos2(x0, y0), egui::Vec2::new(w, h))
            }
        }
    }

    pub(super) fn chart_rect(&self, ch: &sheetcore::charts::Chart) -> Rect {
        self.chart_rect_for(ch.anchor, ch.placement)
    }

    /// 可编辑形状/文本框的精确屏幕矩形（完整适配缩放比例、滚动与冻结窗格）。
    pub(super) fn textbox_rect(&self, tb: &sheetcore::textbox::TextBox) -> Rect {
        let offset = |emu: i64| emu as f32 / 9525.0 * self.zoom;
        let x1 = self.x.position(tb.from.0) + offset(tb.from.1);
        let y1 = self.y.position(tb.from.2) + offset(tb.from.3);
        let x2 = self.x.position(tb.to.0) + offset(tb.to.1);
        let y2 = self.y.position(tb.to.2) + offset(tb.to.3);
        if tb.kind.is_line_like() {
            Rect::from_min_max(
                egui::pos2(x1.min(x2), y1.min(y2)),
                egui::pos2(x1.max(x2), y1.max(y2)),
            )
        } else {
            let min_w = 8.0 * self.zoom;
            let min_h = 8.0 * self.zoom;
            Rect::from_min_size(
                egui::pos2(x1, y1),
                egui::Vec2::new((x2 - x1).max(min_w), (y2 - y1).max(min_h)),
            )
        }
    }

    /// 只读连接线/组合子形状的精确屏幕矩形。
    pub(super) fn display_shape_rect(&self, ds: &sheetcore::textbox::DisplayShape) -> Rect {
        let offset = |emu: i64| emu as f32 / 9525.0 * self.zoom;
        let x1 = self.x.position(ds.from.0) + offset(ds.from.1);
        let y1 = self.y.position(ds.from.2) + offset(ds.from.3);
        let x2 = self.x.position(ds.to.0) + offset(ds.to.1);
        let y2 = self.y.position(ds.to.2) + offset(ds.to.3);
        let gx = x1.min(x2);
        let gy = y1.min(y2);
        let gw = (x2 - x1).abs();
        let gh = (y2 - y1).abs();
        if let Some([fx0, fy0, fx1, fy1]) = ds.sub_rect {
            let sx = gx + gw * fx0;
            let sy = gy + gh * fy0;
            let sw = (gw * (fx1 - fx0)).abs();
            let sh = (gh * (fy1 - fy0)).abs();
            if ds.is_connector {
                Rect::from_min_size(egui::pos2(sx, sy), egui::Vec2::new(sw, sh))
            } else {
                Rect::from_min_size(egui::pos2(sx, sy), egui::Vec2::new(sw.max(4.0), sh.max(4.0)))
            }
        } else if ds.is_connector {
            Rect::from_min_size(egui::pos2(gx, gy), egui::Vec2::new(gw, gh))
        } else {
            Rect::from_min_size(egui::pos2(gx, gy), egui::Vec2::new(gw.max(8.0), gh.max(8.0)))
        }
    }

    /// 屏幕像素坐标 → OOXML 锚点 `(col, colOff_emu, row, rowOff_emu)`。
    pub(super) fn anchor_of_screen_pos(&self, p: Pos2) -> (u32, i64, u32, i64) {
        let z = self.zoom.max(0.05);
        let c = self.x.index_at(p.x).min(16_383);
        let r = self.y.index_at(p.y).min(1_048_575);
        let dx = ((p.x - self.x.position(c)).max(0.0) * 9525.0 / z).round() as i64;
        let dy = ((p.y - self.y.position(r)).max(0.0) * 9525.0 / z).round() as i64;
        (c, dx, r, dy)
    }

    /// 吸附屏幕坐标到最近的单元格网格线交点（按住 Alt 时生效）。
    pub(super) fn snap_screen_pos_to_grid(&self, p: Pos2) -> Pos2 {
        let c = self.x.index_at(p.x).min(16_383);
        let cx0 = self.x.position(c);
        let cx1 = self.x.end_position(c);
        let sx = if (p.x - cx0).abs() <= (cx1 - p.x).abs() { cx0 } else { cx1 };

        let r = self.y.index_at(p.y).min(1_048_575);
        let ry0 = self.y.position(r);
        let ry1 = self.y.end_position(r);
        let sy = if (p.y - ry0).abs() <= (ry1 - p.y).abs() { ry0 } else { ry1 };
        egui::pos2(sx, sy)
    }

    /// 将屏幕矩形写回 `TextBox` 的 `from`/`to` 锚点。
    pub(super) fn set_textbox_screen_rect(&self, tb: &mut sheetcore::textbox::TextBox, rect: Rect) {
        let z = self.zoom.max(0.05);
        let (x0, y0, x1, y1) = if tb.kind.is_line_like() {
            (
                rect.left(),
                rect.top(),
                rect.right().max(rect.left()),
                rect.bottom().max(rect.top()),
            )
        } else {
            let min_w = 16.0 * z;
            let min_h = 12.0 * z;
            (
                rect.left(),
                rect.top(),
                rect.right().max(rect.left() + min_w),
                rect.bottom().max(rect.top() + min_h),
            )
        };
        let from = self.anchor_of_screen_pos(egui::pos2(x0, y0));
        let mut to = self.anchor_of_screen_pos(egui::pos2(x1, y1));
        if to.0 < from.0 || (to.0 == from.0 && to.1 < from.1) {
            to.0 = from.0;
            to.1 = from.1;
        }
        if to.2 < from.2 || (to.2 == from.2 && to.3 < from.3) {
            to.2 = from.2;
            to.3 = from.3;
        }
        tb.from = from;
        tb.to = to;
    }

    /// A chart is behind the picture at its stored depth.
    pub(super) fn top_object(&self, sh: &sheetcore::Sheet, pos: Pos2) -> Option<(bool, usize)> {
        let cp = sh
            .charts
            .iter()
            .enumerate()
            .filter(|(_, ch)| self.chart_rect(ch).contains(pos))
            .map(|(i, ch)| ((ch.picture_depth.min(sh.pictures.len()), 0, i), (true, i)));
        let pp = sh
            .pictures
            .iter()
            .enumerate()
            .filter(|(_, p)| self.picture_rect(p).contains(pos))
            .map(|(i, _)| ((i, 1, i), (false, i)));
        cp.chain(pp).max_by_key(|o| o.0).map(|o| o.1)
    }
}

/// 框选防微抖死区（像素）：按下单元格后移动不足 3px 不触发跨格框选，避免快速点按时闪出两格选区。
pub(super) const GRID_DRAG_SELECT_DEADZONE_PX: f32 = 3.0;

/// 边框拖动移动单元格的最小确认位移（像素）：防止快速点选相邻格时 6~9px 轻微手滑误把原格内容拖走。
pub(crate) const CELL_MOVE_COMMIT_DIST_PX: f32 = 10.0;

/// 选区边框与填充柄的统一命中几何：悬停光标、按下拦截、拖拽触发共用同一套判定，
/// 消除“光标未变却触发拖动”的盲带，并收紧对外侵占以防高速操作误拖。
#[derive(Clone, Copy, Debug)]
pub(super) struct SelectionHitZones {
    pub(super) valid: bool,
    pub(super) clip: Rect,
    pub(super) sel_rect: Rect,
    pub(super) fill_handle_visual: Option<Rect>,
    pub(super) fill_handle_hit: Option<Rect>,
    border_outer: Rect,
    border_inner: Rect,
}

impl SelectionHitZones {
    const FILL_HANDLE_VISUAL_HALF: f32 = 3.0;
    const FILL_HANDLE_HIT_OUTWARD: f32 = 4.5;
    const FILL_HANDLE_HIT_INWARD_MAX: f32 = 4.5;
    const BORDER_OUTWARD: f32 = 2.0;
    const BORDER_INWARD_MAX: f32 = 3.0;

    pub(super) fn new(sel_rect: Rect, clip: Rect) -> Self {
        let valid = sel_rect.width() >= 1.0
            && sel_rect.height() >= 1.0
            && clip.width() >= 1.0
            && clip.height() >= 1.0
            && sel_rect.expand(Self::BORDER_OUTWARD).intersects(clip);
        if !valid {
            return Self {
                valid: false,
                clip,
                sel_rect,
                fill_handle_visual: None,
                fill_handle_hit: None,
                border_outer: Rect::NOTHING,
                border_inner: Rect::NOTHING,
            };
        }

        let hx = sel_rect.right();
        let hy = sel_rect.bottom();
        let corner_visible = hx > clip.left()
            && hy > clip.top()
            && hx <= clip.right() + Self::FILL_HANDLE_VISUAL_HALF
            && hy <= clip.bottom() + Self::FILL_HANDLE_VISUAL_HALF;
        let (fill_handle_visual, fill_handle_hit) = if corner_visible {
            let visual = Rect::from_center_size(
                egui::pos2(hx, hy),
                egui::Vec2::splat(Self::FILL_HANDLE_VISUAL_HALF * 2.0),
            );
            let inward_x = Self::FILL_HANDLE_HIT_INWARD_MAX.min(sel_rect.width() * 0.35);
            let inward_y = Self::FILL_HANDLE_HIT_INWARD_MAX.min(sel_rect.height() * 0.35);
            let raw_hit = Rect::from_min_max(
                egui::pos2(hx - inward_x, hy - inward_y),
                egui::pos2(hx + Self::FILL_HANDLE_HIT_OUTWARD, hy + Self::FILL_HANDLE_HIT_OUTWARD),
            );
            let clipped = raw_hit.intersect(clip);
            let hit = (clipped.width() >= 1.0 && clipped.height() >= 1.0).then_some(clipped);
            (Some(visual), hit)
        } else {
            (None, None)
        };

        let inward_x = Self::BORDER_INWARD_MAX.min(sel_rect.width() * 0.25);
        let inward_y = Self::BORDER_INWARD_MAX.min(sel_rect.height() * 0.25);
        let border_outer = sel_rect.expand(Self::BORDER_OUTWARD);
        let border_inner = Rect::from_min_max(
            egui::pos2(sel_rect.left() + inward_x, sel_rect.top() + inward_y),
            egui::pos2(sel_rect.right() - inward_x, sel_rect.bottom() - inward_y),
        );

        Self {
            valid: true,
            clip,
            sel_rect,
            fill_handle_visual,
            fill_handle_hit,
            border_outer,
            border_inner,
        }
    }

    pub(super) fn hit_fill_handle(&self, p: Pos2) -> bool {
        self.valid && self.fill_handle_hit.is_some_and(|r| r.contains(p))
    }

    pub(super) fn hit_selection_border(&self, p: Pos2) -> bool {
        self.valid
            && self.clip.contains(p)
            && !self.hit_fill_handle(p)
            && self.border_outer.contains(p)
            && !self.border_inner.contains(p)
    }
}

/// 命中公式引用彩框四条外边框（不含冻结拆分内边），返回 `(到边线垂直距离, 将外侧点击拉回框内的微调偏移)`。
pub(super) fn hit_ref_quad_border(
    qraw: Rect,
    qclip: Rect,
    ref_clip: Rect,
    edges: [bool; 4],
    p: Pos2,
) -> Option<(f32, egui::Vec2)> {
    const OUTWARD: f32 = 3.0;
    const INWARD_MAX: f32 = 3.5;

    if !ref_clip.contains(p) {
        return None;
    }
    let vis = qraw.intersect(qclip);
    if vis.width() < 1.0 || vis.height() < 1.0 {
        return None;
    }
    if !vis.expand(OUTWARD).intersect(ref_clip).contains(p) {
        return None;
    }

    let inward_x = INWARD_MAX.min(qraw.width() * 0.25);
    let inward_y = INWARD_MAX.min(qraw.height() * 0.25);
    let mut best_dist: Option<f32> = None;
    let mut consider = |dist: f32| {
        if best_dist.is_none_or(|d| dist < d) {
            best_dist = Some(dist);
        }
    };

    if edges[0]
        && p.y >= vis.top() - OUTWARD
        && p.y <= vis.bottom() + OUTWARD
        && p.x >= qraw.left() - OUTWARD
        && p.x <= qraw.left() + inward_x
    {
        consider((p.x - qraw.left()).abs());
    }
    if edges[1]
        && p.y >= vis.top() - OUTWARD
        && p.y <= vis.bottom() + OUTWARD
        && p.x >= qraw.right() - inward_x
        && p.x <= qraw.right() + OUTWARD
    {
        consider((p.x - qraw.right()).abs());
    }
    if edges[2]
        && p.x >= vis.left() - OUTWARD
        && p.x <= vis.right() + OUTWARD
        && p.y >= qraw.top() - OUTWARD
        && p.y <= qraw.top() + inward_y
    {
        consider((p.y - qraw.top()).abs());
    }
    if edges[3]
        && p.x >= vis.left() - OUTWARD
        && p.x <= vis.right() + OUTWARD
        && p.y >= qraw.bottom() - inward_y
        && p.y <= qraw.bottom() + OUTWARD
    {
        consider((p.y - qraw.bottom()).abs());
    }

    let dist = best_dist?;
    let inset_x = (vis.width() * 0.5).min(0.5);
    let inset_y = (vis.height() * 0.5).min(0.5);
    let clamped = egui::pos2(
        p.x.clamp(vis.left() + inset_x, vis.right() - inset_x),
        p.y.clamp(vis.top() + inset_y, vis.bottom() - inset_y),
    );
    Some((dist, clamped - p))
}

/// 拖动选区边框移动/复制/插入单元格的进行态。
#[derive(Clone, Copy, Debug)]
pub(crate) struct CellMoveDrag {
    pub(crate) origin_rect: (u32, u32, u32, u32),
    pub(crate) start_cell: (u32, u32),
    pub(crate) press_pos: Pos2,
    pub(crate) copy: bool,
    pub(crate) committed: bool,
}

impl CellMoveDrag {
    pub(crate) fn begin(
        origin_rect: (u32, u32, u32, u32),
        raw_start_cell: (u32, u32),
        press_pos: Pos2,
        copy: bool,
    ) -> Self {
        let (r1, c1, r2, c2) = origin_rect;
        // 即使落点在边框外侧 2px 处，起点格仍钳位到源选区内，避免跨边误判偏移 ±1。
        let start_cell = (raw_start_cell.0.clamp(r1, r2), raw_start_cell.1.clamp(c1, c2));
        Self {
            origin_rect,
            start_cell,
            press_pos,
            copy,
            committed: false,
        }
    }

    pub(crate) fn update_and_delta(
        &mut self,
        pointer: Pos2,
        target_cell: (u32, u32),
        autoscrolled: bool,
    ) -> (i64, i64) {
        if !self.committed && (autoscrolled || pointer.distance(self.press_pos) >= CELL_MOVE_COMMIT_DIST_PX) {
            self.committed = true;
        }
        if !self.committed {
            return (0, 0);
        }
        (
            target_cell.0 as i64 - self.start_cell.0 as i64,
            target_cell.1 as i64 - self.start_cell.1 as i64,
        )
    }
}
