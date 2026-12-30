//! Bidirectional cell/screen coordinates shared by painting, hit testing, and floating objects.
use super::{PAGE_GAP, PAGE_PAD, PageGeo};
use eframe::egui::{self, Pos2, Rect};
use sheetcore::layout::Axis;

struct PageAxis<'a> {
    breaks: &'a [f32],
    scale: f32,
    paper: f32,
    margin: f32,
    trailing: f32,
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

    #[test]
    fn picture_rect_one_cell_keeps_fixed_emu_size_across_tall_rows_and_row_density() {
        let zoom = 1.5_f32;
        let density = 1.18_f32;
        let mut base_cols = Axis::new(72.0);
        base_cols.set(1, 90.0);
        let mut base_rows = Axis::new(100.0); // tall 100px rows
        base_rows.set(1, 100.0);
        let cols = base_cols.scaled(zoom);
        let rows = base_rows.scaled(zoom * density);
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 800.0));
        let header = vec2(40.0, 22.0);
        let view = GridViewport::new(
            rect,
            header,
            rect.min + header,
            (&cols, &rows),
            (0, 0),
            vec2(0.0, 0.0),
            vec2(0.0, 0.0),
            false,
            None,
            zoom,
        )
        .with_row_density(density);

        let pic = sheetcore::pic::Picture {
            rect: (1, 1, 5, 4), // stale/arbitrary to-cell must be ignored by OneCell!
            off: [10 * 9525, 12 * 9525, 0, 0],
            placement: sheetcore::pic::PicturePlacement::OneCell {
                width_emu: 120 * 9525,
                height_emu: 80 * 9525,
            },
            ..Default::default()
        };
        let pr = view.picture_rect(&pic);
        // Exact fixed EMU size scaled only by zoom (NOT stretched by 100px rows or 1.18 density!).
        assert!((pr.width() - 120.0 * zoom).abs() < 0.05, "width={}", pr.width());
        assert!((pr.height() - 80.0 * zoom).abs() < 0.05, "height={}", pr.height());
        // Top-left anchored to cell (1,1) + scaled offsets.
        let expected_x0 = view.x.position(1) + 10.0 * zoom;
        let expected_y0 = view.y.position(1) + 12.0 * zoom * density;
        assert!((pr.left() - expected_x0).abs() < 0.05, "left={} expected={expected_x0}", pr.left());
        assert!((pr.top() - expected_y0).abs() < 0.05, "top={} expected={expected_y0}", pr.top());
    }

    #[test]
    fn picture_rect_absolute_respects_scroll_zoom_and_frozen_panes() {
        let zoom = 1.25_f32;
        let density = 1.18_f32;
        let cols = Axis::new(80.0).scaled(zoom);
        let rows = Axis::new(30.0).scaled(zoom * density);
        let rect = Rect::from_min_size(pos2(10.0, 20.0), vec2(1000.0, 700.0));
        let header = vec2(40.0, 24.0);
        let frozen_w = cols.pos(1);
        let frozen_h = rows.pos(2);
        let body = pos2(rect.left() + header.x + frozen_w, rect.top() + header.y + frozen_h);
        let scroll = vec2(150.0, 220.0);
        let view = GridViewport::new(
            rect,
            header,
            body,
            (&cols, &rows),
            (2, 1),
            scroll,
            vec2(0.0, 0.0),
            false,
            None,
            zoom,
        )
        .with_row_density(density);

        // 1) Absolute picture inside frozen top-left quadrant stays pinned despite scroll.
        let frozen_pic = sheetcore::pic::Picture {
            placement: sheetcore::pic::PicturePlacement::Absolute {
                x_emu: 20 * 9525,
                y_emu: 10 * 9525,
                width_emu: 160 * 9525,
                height_emu: 90 * 9525,
            },
            ..Default::default()
        };
        let fr = view.picture_rect(&frozen_pic);
        assert!((fr.left() - (rect.left() + header.x + 20.0 * zoom)).abs() < 0.05);
        assert!((fr.top() - (rect.top() + header.y + 10.0 * zoom)).abs() < 0.05);
        assert!((fr.width() - 160.0 * zoom).abs() < 0.05);
        assert!((fr.height() - 90.0 * zoom).abs() < 0.05);

        // 2) Absolute picture in scrollable body scrolls smoothly with scroll.x / scroll.y.
        let body_pic = sheetcore::pic::Picture {
            placement: sheetcore::pic::PicturePlacement::Absolute {
                x_emu: 200 * 9525,
                y_emu: 300 * 9525,
                width_emu: 160 * 9525,
                height_emu: 90 * 9525,
            },
            ..Default::default()
        };
        let br = view.picture_rect(&body_pic);
        assert!((br.left() - (rect.left() + header.x + 200.0 * zoom - scroll.x)).abs() < 0.05);
        assert!((br.top() - (rect.top() + header.y + 300.0 * zoom - scroll.y)).abs() < 0.05);
        assert!((br.width() - 160.0 * zoom).abs() < 0.05);
        assert!((br.height() - 90.0 * zoom).abs() < 0.05);
    }

    #[test]
    fn picture_rect_two_cell_clamps_offsets_on_hidden_and_shrunk_rows() {
        let mut cols = Axis::new(72.0);
        cols.set(2, 10.0); // shrunk col
        let mut rows = Axis::new(22.0);
        rows.set(1, 0.0); // hidden row
        rows.set(3, 6.0); // shrunk row
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0));
        let header = vec2(40.0, 20.0);
        let view = GridViewport::new(
            rect,
            header,
            rect.min + header,
            (&cols, &rows),
            (0, 0),
            vec2(0.0, 0.0),
            vec2(0.0, 0.0),
            false,
            None,
            1.0,
        );
        let pic = sheetcore::pic::Picture {
            rect: (1, 1, 3, 2),
            // Large stale offsets that exceed hidden row 1 (0px), shrunk row 3 (6px), shrunk col 2 (10px).
            off: [15 * 9525, 18 * 9525, 50 * 9525, 25 * 9525],
            placement: sheetcore::pic::PicturePlacement::TwoCell {
                edit_as: sheetcore::textbox::AnchorEditAs::TwoCell,
            },
            ..Default::default()
        };
        let pr = view.picture_rect(&pic);
        assert!((pr.top() - view.y.position(1)).abs() < 0.05, "hidden rowOff must clamp to 0");
        assert!(
            (pr.bottom() - (view.y.position(3) + 6.0)).abs() < 0.05,
            "shrunk rowOff must clamp to row height 6px"
        );
        assert!(
            (pr.left() - (view.x.position(1) + 15.0)).abs() < 0.05,
            "valid colOff must stay 15px"
        );
        assert!(
            (pr.right() - (view.x.position(2) + 10.0)).abs() < 0.05,
            "oversized colOff must clamp to shrunk col width 10px"
        );
    }

    #[test]
    fn turned_pictures_are_clicked_and_dragged_by_the_box_they_show() {
        let (cols, rows) = (Axis::new(72.0), Axis::new(20.0));
        let header = vec2(40.0, 20.0);
        let view = GridViewport::new(
            Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 800.0)),
            header,
            header.to_pos2(),
            (&cols, &rows),
            (0, 0),
            vec2(0.0, 0.0),
            vec2(0.0, 0.0),
            false,
            None,
            1.0,
        );
        let close = |a: Rect, b: Rect| a.min.distance(b.min) < 0.5 && a.max.distance(b.max) < 0.5;
        let size = (240 * 9525, 80 * 9525);
        for (rot_deg, turned) in [(0.0, false), (30.0, false), (90.0, true), (270.0, true)] {
            for one_cell in [false, true] {
                let mut pic = sheetcore::pic::Picture { rot_deg, ..Default::default() };
                if one_cell {
                    pic.placement = sheetcore::pic::PicturePlacement::OneCell {
                        width_emu: size.0,
                        height_emu: size.1,
                    };
                }
                pic.set_bounds_px(&cols, &rows, 200.0, 200.0, 440.0, 280.0);
                let shown = view.picture_box(&pic);
                let want = if turned { vec2(80.0, 240.0) } else { vec2(240.0, 80.0) };
                let middle = pos2(360.0, 260.0);
                assert!(close(shown, Rect::from_center_size(middle, want)), "{rot_deg}: {shown:?}");

                // Its upper end is part of it, and the ends of its frame beside it are not.
                let mut sheet = sheetcore::Sheet::new("S");
                sheet.pictures.push(pic.clone());
                let above = middle - vec2(0.0, 100.0);
                let beside = middle - vec2(100.0, 0.0);
                assert_eq!(view.top_object(&sheet, above).is_some(), turned);
                assert_eq!(view.top_object(&sheet, beside).is_some(), !turned);

                let after = |target: Rect, is_move: bool| {
                    let (rect, off, placement) = view.picture_drag_result(&pic, target, is_move);
                    let next = sheetcore::pic::Picture { rect, off, placement, ..pic.clone() };
                    (view.picture_box(&next), view.picture_rect(&next).size())
                };
                let target = shown.translate(vec2(33.0, 41.0));
                assert!(close(after(target, true).0, target), "{rot_deg}");
                // Pulling the lower edge makes the shown box higher.
                let target = Rect::from_min_max(shown.min, shown.max + vec2(0.0, 30.0));
                assert!(close(after(target, false).0, target), "{rot_deg}");
                // Into the corner of the sheet, without squashing it.
                let target = Rect::from_min_size(header.to_pos2(), shown.size());
                let (moved, frame) = after(target, true);
                assert!(close(moved, target) && (frame - vec2(240.0, 80.0)).length() < 0.5);
            }
        }
    }

    #[test]
    fn picture_drag_result_roundtrips_under_row_density_and_preserves_placement() {
        let zoom = 1.25_f32;
        let density = 1.18_f32;
        let cols = Axis::new(72.0).scaled(zoom);
        let rows = Axis::new(24.0).scaled(zoom * density);
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 800.0));
        let header = vec2(40.0, 20.0);
        let view = GridViewport::new(
            rect,
            header,
            rect.min + header,
            (&cols, &rows),
            (0, 0),
            vec2(30.0, 45.0),
            vec2(0.0, 0.0),
            false,
            None,
            zoom,
        )
        .with_row_density(density);

        // 1) TwoCell drag under row_density=1.18 roundtrips without vertical drift.
        let two_cell = sheetcore::pic::Picture {
            rect: (2, 1, 5, 3),
            off: [10 * 9525, 11 * 9525, 20 * 9525, 8 * 9525],
            placement: sheetcore::pic::PicturePlacement::TwoCell {
                edit_as: sheetcore::textbox::AnchorEditAs::TwoCell,
            },
            ..Default::default()
        };
        let orig = view.picture_rect(&two_cell);
        let shifted = orig.translate(vec2(37.0, 53.0));
        let (r, off, pl) = view.picture_drag_result(&two_cell, shifted, true);
        let updated = sheetcore::pic::Picture {
            rect: r,
            off,
            placement: pl,
            ..two_cell.clone()
        };
        let after = view.picture_rect(&updated);
        assert!(
            (after.left() - shifted.left()).abs() < 0.5
                && (after.top() - shifted.top()).abs() < 0.5
                && (after.right() - shifted.right()).abs() < 0.5
                && (after.bottom() - shifted.bottom()).abs() < 0.5,
            "TwoCell drag under row_density=1.18 drifted: expected={shifted:?} actual={after:?}"
        );

        // 2) OneCell move preserves exact EMU dimensions; resize updates EMU without density stretch.
        let one_cell = sheetcore::pic::Picture {
            rect: (1, 1, 3, 2),
            off: [5 * 9525, 6 * 9525, 0, 0],
            placement: sheetcore::pic::PicturePlacement::OneCell {
                width_emu: 140 * 9525,
                height_emu: 95 * 9525,
            },
            ..Default::default()
        };
        let oc_orig = view.picture_rect(&one_cell);
        let oc_moved = oc_orig.translate(vec2(45.0, 62.0));
        let (mr, moff, mpl) = view.picture_drag_result(&one_cell, oc_moved, true);
        assert_eq!(mpl, one_cell.placement, "OneCell move must keep exact EMU dimensions");
        let oc_after_move = view.picture_rect(&sheetcore::pic::Picture {
            rect: mr,
            off: moff,
            placement: mpl,
            ..one_cell.clone()
        });
        assert!((oc_after_move.left() - oc_moved.left()).abs() < 0.5);
        assert!((oc_after_move.top() - oc_moved.top()).abs() < 0.5);

        let oc_resized = Rect::from_min_size(oc_orig.min, vec2(200.0 * zoom, 120.0 * zoom));
        let (_, _, rpl) = view.picture_drag_result(&one_cell, oc_resized, false);
        assert_eq!(
            rpl,
            sheetcore::pic::PicturePlacement::OneCell {
                width_emu: 200 * 9525,
                height_emu: 120 * 9525,
            },
            "OneCell resize must store exact zoom-unscaled EMU (no row_density stretch)"
        );

        // 3) Absolute move & resize preserve Absolute placement and roundtrip screen coordinates.
        let abs_pic = sheetcore::pic::Picture {
            placement: sheetcore::pic::PicturePlacement::Absolute {
                x_emu: 100 * 9525,
                y_emu: 120 * 9525,
                width_emu: 150 * 9525,
                height_emu: 100 * 9525,
            },
            ..Default::default()
        };
        let abs_orig = view.picture_rect(&abs_pic);
        let abs_resized = Rect::from_min_size(
            abs_orig.min + vec2(40.0, 50.0),
            vec2(180.0 * zoom, 110.0 * zoom),
        );
        let (ar, aoff, apl) = view.picture_drag_result(&abs_pic, abs_resized, false);
        assert!(matches!(apl, sheetcore::pic::PicturePlacement::Absolute { .. }));
        let abs_after = view.picture_rect(&sheetcore::pic::Picture {
            rect: ar,
            off: aoff,
            placement: apl,
            ..abs_pic.clone()
        });
        assert!(
            (abs_after.left() - abs_resized.left()).abs() < 0.5
                && (abs_after.top() - abs_resized.top()).abs() < 0.5
                && (abs_after.width() - abs_resized.width()).abs() < 0.5
                && (abs_after.height() - abs_resized.height()).abs() < 0.5,
            "Absolute drag/resize roundtrip drifted: expected={abs_resized:?} actual={abs_after:?}"
        );
    }

    #[test]
    fn picture_rect_and_drag_roundtrip_across_multipage_page_geo_with_scale() {
        let zoom = 1.25_f32;
        let density = 1.18_f32;
        let page_scale = 0.6_f32;
        let base_cols = Axis::new(80.0);
        let base_rows = Axis::new(30.0);
        let cols = base_cols.scaled(zoom);
        let rows = base_rows.scaled(zoom * density);
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 900.0));
        let header = vec2(40.0, 22.0);
        // Multi-page PageGeo with print-area origin at (row 2, col 1) and page breaks before
        // col 6 (rel_x = 5*80*1.25*0.6 = 300) and row 12 (rel_y = 10*30*1.25*1.18*0.6 = 265.5).
        let bx = vec![300.0_f32];
        let by = vec![265.5_f32];
        let pg = PageGeo {
            bx,
            by,
            paper_w: 380.0,
            paper_h: 340.0,
            ml: 30.0,
            mr: 30.0,
            mt: 35.0,
            mb: 35.0,
            content_w: 500.0,
            content_h: 442.5,
            origin_x: cols.pos(1),
            origin_y: rows.pos(2),
            area_r1: 2,
            area_c1: 1,
            pages_x: 2,
            pages_y: 2,
            total_w: 380.0 * 2.0 + PAGE_GAP,
            total_h: 340.0 * 2.0 + PAGE_GAP,
            scale: page_scale,
        };
        let scroll = vec2(120.0, 140.0);
        let view = GridViewport::new(
            rect,
            header,
            rect.min + header,
            (&cols, &rows),
            (0, 0),
            scroll,
            vec2(0.0, 0.0),
            false,
            Some(&pg),
            zoom,
        )
        .with_row_density(density);

        // 1) Absolute picture on page (1, 1) (second column page, second row page):
        //    sheet x aligns with col 7 (unzoomed 560px -> zoomed 700px -> rel_x = (700-100)*0.6 = 360 >= 300),
        //    sheet y = unzoomed 600px -> zoomed 750px -> rel_y = (750-rows.pos(2))*0.6 > 265.5.
        let abs_x_px = 560.0_f32;
        let abs_y_px = 600.0_f32;
        let abs_pic = sheetcore::pic::Picture {
            placement: sheetcore::pic::PicturePlacement::Absolute {
                x_emu: (abs_x_px * 9525.0).round() as i64,
                y_emu: (abs_y_px * 9525.0).round() as i64,
                width_emu: 160 * 9525,
                height_emu: 90 * 9525,
            },
            ..Default::default()
        };
        let ar = view.picture_rect(&abs_pic);
        // Must land exactly on col 7's page-2 screen X (including PAGE_GAP + paper_w + margin + origin).
        assert!(
            (ar.left() - view.x.position(7)).abs() < 0.05,
            "Absolute page-2 X must match col 7: actual={} expected={}",
            ar.left(),
            view.x.position(7)
        );
        // Expected page-2 Y projected identically to PaneAxis::body.
        let rel_y = (abs_y_px * zoom - pg.origin_y) * page_scale;
        let expected_abs_y =
            (rect.top() + header.y) + PAGE_PAD + pg.mt + (rel_y - pg.by[0]) + (pg.paper_h + PAGE_GAP)
                - scroll.y;
        assert!(
            (ar.top() - expected_abs_y).abs() < 0.05,
            "Absolute page-2 Y mismatch: actual={} expected={expected_abs_y}",
            ar.top()
        );
        assert!((ar.width() - 160.0 * zoom * page_scale).abs() < 0.05);
        assert!((ar.height() - 90.0 * zoom * page_scale).abs() < 0.05);

        // Drag + resize Absolute on page 2 and verify exact roundtrip.
        let abs_target = Rect::from_min_size(
            ar.min + vec2(24.0, 18.0),
            vec2(180.0 * zoom * page_scale, 110.0 * zoom * page_scale),
        );
        let (dr, doff, dpl) = view.picture_drag_result(&abs_pic, abs_target, false);
        let abs_after = view.picture_rect(&sheetcore::pic::Picture {
            rect: dr,
            off: doff,
            placement: dpl,
            ..abs_pic.clone()
        });
        assert!(
            (abs_after.left() - abs_target.left()).abs() < 0.5
                && (abs_after.top() - abs_target.top()).abs() < 0.5
                && (abs_after.width() - abs_target.width()).abs() < 0.5
                && (abs_after.height() - abs_target.height()).abs() < 0.5,
            "Absolute PageGeo page-2 drag/resize drifted: expected={abs_target:?} actual={abs_after:?}"
        );

        // 2) OneCell picture anchored on page 2 at (row 14, col 7) with non-zero cell offsets.
        let one_cell = sheetcore::pic::Picture {
            rect: (14, 7, 16, 8),
            off: [20 * 9525, 10 * 9525, 0, 0],
            placement: sheetcore::pic::PicturePlacement::OneCell {
                width_emu: 120 * 9525,
                height_emu: 80 * 9525,
            },
            ..Default::default()
        };
        let or = view.picture_rect(&one_cell);
        let expected_ox = view.x.position(7) + 20.0 * zoom * page_scale;
        let expected_oy = view.y.position(14) + 10.0 * zoom * density * page_scale;
        assert!((or.left() - expected_ox).abs() < 0.05, "OneCell page-2 x0 mismatch");
        assert!((or.top() - expected_oy).abs() < 0.05, "OneCell page-2 y0 mismatch");
        assert!((or.width() - 120.0 * zoom * page_scale).abs() < 0.05);
        assert!((or.height() - 80.0 * zoom * page_scale).abs() < 0.05);

        let oc_target = Rect::from_min_size(
            or.min + vec2(30.0, 22.0),
            vec2(140.0 * zoom * page_scale, 70.0 * zoom * page_scale),
        );
        let (or2, ooff2, opl2) = view.picture_drag_result(&one_cell, oc_target, false);
        let oc_after = view.picture_rect(&sheetcore::pic::Picture {
            rect: or2,
            off: ooff2,
            placement: opl2,
            ..one_cell.clone()
        });
        assert!(
            (oc_after.left() - oc_target.left()).abs() < 0.5
                && (oc_after.top() - oc_target.top()).abs() < 0.5
                && (oc_after.width() - oc_target.width()).abs() < 0.5
                && (oc_after.height() - oc_target.height()).abs() < 0.5,
            "OneCell PageGeo page-2 drag/resize drifted: expected={oc_target:?} actual={oc_after:?}"
        );

        // 3) TwoCell picture on page 2: offsets scale by page_scale and clamp to scaled cell size.
        let two_cell = sheetcore::pic::Picture {
            rect: (13, 7, 16, 9),
            // Oversized off[2] (200px > 80px col width) must clamp to scaled col width, not unscaled!
            off: [16 * 9525, 9 * 9525, 200 * 9525, 12 * 9525],
            placement: sheetcore::pic::PicturePlacement::TwoCell {
                edit_as: sheetcore::textbox::AnchorEditAs::TwoCell,
            },
            ..Default::default()
        };
        let tr = view.picture_rect(&two_cell);
        let expected_tx0 = view.x.position(7) + 16.0 * zoom * page_scale;
        let expected_ty0 = view.y.position(13) + 9.0 * zoom * density * page_scale;
        let expected_tx1 = view.x.position(9) + cols.size(9) * page_scale;
        let expected_ty1 = view.y.position(16) + 12.0 * zoom * density * page_scale;
        assert!((tr.left() - expected_tx0).abs() < 0.05);
        assert!((tr.top() - expected_ty0).abs() < 0.05);
        assert!((tr.right() - expected_tx1).abs() < 0.05, "clamped TwoCell right must use page_scale");
        assert!((tr.bottom() - expected_ty1).abs() < 0.05);

        // Drag TwoCell within page 2 and verify exact roundtrip.
        let tc_shifted = tr.translate(vec2(18.0, 21.0));
        let (tr2, toff2, tpl2) = view.picture_drag_result(&two_cell, tc_shifted, true);
        let tc_after = view.picture_rect(&sheetcore::pic::Picture {
            rect: tr2,
            off: toff2,
            placement: tpl2,
            ..two_cell.clone()
        });
        assert!(
            (tc_after.left() - tc_shifted.left()).abs() < 0.5
                && (tc_after.top() - tc_shifted.top()).abs() < 0.5
                && (tc_after.right() - tc_shifted.right()).abs() < 0.5
                && (tc_after.bottom() - tc_shifted.bottom()).abs() < 0.5,
            "TwoCell PageGeo page-2 drag drifted: expected={tc_shifted:?} actual={tc_after:?}"
        );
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
        let (bx, by) = sheetcore::page::page_break_records(sh);
        let bx: Vec<f32> = bx.iter().map(|b| (cols.pos(b.index) - cols.pos(pc1)) * scale).collect();
        let by: Vec<f32> = by.iter().map(|b| (rows.pos(b.index) - rows.pos(pr1)) * scale).collect();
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
    #[inline]
    fn body_pos(&self, pos: f32) -> f32 {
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

    pub(super) fn body(&self, index: u32) -> f32 {
        self.body_pos(self.axis.pos(index))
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
        self.position(index) + self.display_size(index)
    }

    #[inline]
    pub(super) fn display_size(&self, index: u32) -> f32 {
        self.axis.size(index) * self.page.as_ref().map_or(1.0, |p| p.scale)
    }

    #[inline]
    pub(super) fn span(&self, first: u32, last: u32) -> f32 {
        (self.axis.pos(last + 1) - self.axis.pos(first)) * self.page.as_ref().map_or(1.0, |p| p.scale)
    }

    fn on_page_content(&self, pixel: f32) -> bool {
        let Some(page) = &self.page else { return true };
        let u = pixel - self.body_start + self.scroll - PAGE_PAD;
        if u < 0.0 {
            return false;
        }
        let stride = page.paper + PAGE_GAP;
        let n = (u / stride).floor() as usize;
        if n > page.breaks.len() {
            return false;
        }
        let offset = u - stride * n as f32 - page.margin;
        let start = n.checked_sub(1).map_or(0., |i| page.breaks[i]);
        offset >= 0.0 && offset < page.paper - page.margin - page.trailing
            && page.breaks.get(n).is_none_or(|end| offset < end - start)
    }

    /// Screen pixel coordinate of an absolute sheet offset `sheet_px` (measured from
    /// sheet origin `0`, already scaled by `zoom`), respecting frozen/split panes,
    /// scroll, and page layout view (including multi-page breaks and print-area origin).
    pub(super) fn abs_position(&self, sheet_px: f32) -> f32 {
        let body = self.body_pos(sheet_px);
        if self.page.is_some() {
            return body;
        }
        if !self.split {
            return if self.frozen_index > 0 && sheet_px < self.frozen_extent {
                self.frozen(0) + sheet_px
            } else {
                body
            };
        }
        if body >= self.body_start && body < self.edge {
            return body;
        }
        let secondary = self.frozen(0) + sheet_px;
        if self.frozen_index > 0 && secondary >= self.header_end && secondary < self.body_start {
            secondary
        } else {
            body
        }
    }

    /// Inverse of `abs_position`: converts a screen pixel coordinate back to an absolute
    /// sheet offset (in zoomed screen pixels from sheet origin `0`, clamped `>= 0.0`).
    pub(super) fn abs_sheet_px_at(&self, pixel: f32) -> f32 {
        if let Some(page) = &self.page {
            let scale = page.scale.max(0.01);
            let u = pixel - (self.body_start + PAGE_PAD + page.margin - self.scroll);
            let stride = page.paper + PAGE_GAP;
            let rel = if u < 0.0 || page.breaks.is_empty() || stride <= 0.0 {
                u
            } else {
                let n = ((u / stride).floor() as usize).min(page.breaks.len());
                let start = n.checked_sub(1).map_or(0.0, |i| page.breaks[i]);
                let mut in_page = u - n as f32 * stride;
                if let Some(&end) = page.breaks.get(n) {
                    in_page = in_page.clamp(0.0, (end - start).max(0.0));
                }
                start + in_page
            };
            (page.origin + rel / scale).max(0.0)
        } else if self.frozen_index > 0 && pixel < self.body_start {
            (self.split_scroll + pixel - self.header_end).max(0.0)
        } else {
            (self.frozen_extent + self.scroll + (pixel - self.body_start)).max(0.0)
        }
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
    pub(super) row_density: f32,
}

impl<'a> GridViewport<'a> {
    pub(super) fn on_page_content(&self, p: Pos2) -> bool {
        self.x.on_page_content(p.x) && self.y.on_page_content(p.y)
    }

    pub(super) fn object_zoom(&self) -> f32 {
        self.zoom * self.page.map_or(1.0, |g| g.scale)
    }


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
                trailing: g.mr,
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
                trailing: g.mb,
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
            row_density: 1.0,
        }
    }

    #[inline]
    pub(super) fn with_row_density(mut self, row_density: f32) -> Self {
        self.row_density = if row_density.is_finite() && row_density > 0.0 {
            row_density.clamp(0.25, 4.0)
        } else {
            1.0
        };
        self
    }

    #[inline]
    pub(super) fn row_zoom(&self) -> f32 {
        self.zoom * self.row_density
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
        let zx = self.zoom;
        let zy = self.row_zoom();
        let page_scale = self.page.map_or(1.0, |pg| pg.scale);
        let sx = zx * page_scale;
        let sy = zy * page_scale;
        let emu_scale = zx / (sheetcore::pic::EMU_PER_PX as f32);
        match p.placement {
            sheetcore::pic::PicturePlacement::TwoCell { .. } => {
                let x0 = self.x.position(c1)
                    + sheetcore::pic::clamp_cell_offset_scaled_px(
                        p.off[0],
                        self.x.axis.size(c1) * page_scale,
                        sx,
                    );
                let y0 = self.y.position(r1)
                    + sheetcore::pic::clamp_cell_offset_scaled_px(
                        p.off[1],
                        self.y.axis.size(r1) * page_scale,
                        sy,
                    );
                let x1 = self.x.position(c2)
                    + sheetcore::pic::clamp_cell_offset_scaled_px(
                        p.off[2],
                        self.x.axis.size(c2) * page_scale,
                        sx,
                    );
                let y1 = self.y.position(r2)
                    + sheetcore::pic::clamp_cell_offset_scaled_px(
                        p.off[3],
                        self.y.axis.size(r2) * page_scale,
                        sy,
                    );
                Rect::from_min_max(
                    egui::pos2(x0, y0),
                    egui::pos2(x1.max(x0), y1.max(y0)),
                )
            }
            sheetcore::pic::PicturePlacement::OneCell {
                width_emu,
                height_emu,
            } => {
                let x0 = self.x.position(c1)
                    + sheetcore::pic::clamp_cell_offset_scaled_px(
                        p.off[0],
                        self.x.axis.size(c1) * page_scale,
                        sx,
                    );
                let y0 = self.y.position(r1)
                    + sheetcore::pic::clamp_cell_offset_scaled_px(
                        p.off[1],
                        self.y.axis.size(r1) * page_scale,
                        sy,
                    );
                let w = ((width_emu.max(0) as f32) * emu_scale * page_scale).max(1.0 * sx);
                let h = ((height_emu.max(0) as f32) * emu_scale * page_scale).max(1.0 * sx);
                Rect::from_min_size(egui::pos2(x0, y0), egui::Vec2::new(w, h))
            }
            sheetcore::pic::PicturePlacement::Absolute {
                x_emu,
                y_emu,
                width_emu,
                height_emu,
            } => {
                let x_px = (x_emu.max(0) as f32) * emu_scale;
                let y_px = (y_emu.max(0) as f32) * emu_scale;
                let x0 = self.x.abs_position(x_px);
                let y0 = self.y.abs_position(y_px);
                let w = ((width_emu.max(0) as f32) * emu_scale * page_scale).max(1.0 * sx);
                let h = ((height_emu.max(0) as f32) * emu_scale * page_scale).max(1.0 * sx);
                Rect::from_min_size(egui::pos2(x0, y0), egui::Vec2::new(w, h))
            }
        }
    }

    /// The box a picture takes up on screen: its frame, turned by a quarter if it lies across that.
    pub(super) fn picture_box(&self, p: &sheetcore::pic::Picture) -> Rect {
        turned_box(p, self.picture_rect(p))
    }

    /// Converts a dragged/resized screen rectangle (as [`Self::picture_box`] gives it) back into updated `(rect, off, placement)`
    /// while preserving the picture's `PicturePlacement` variant and respecting `zoom`,
    /// `row_density`, frozen/split panes, scroll, and page scale.
    pub(super) fn picture_drag_result(
        &self,
        before: &sheetcore::pic::Picture,
        screen_rect: Rect,
        is_move: bool,
    ) -> ((u32, u32, u32, u32), [i64; 4], sheetcore::pic::PicturePlacement) {
        let zx = self.zoom.max(0.01);
        let zy = self.row_zoom().max(0.01);
        let page_scale = self.page.map_or(1.0, |pg| pg.scale.max(0.01));
        let sx = zx * page_scale;
        let sy = zy * page_scale;
        let emu_per_px = sheetcore::pic::EMU_PER_PX as f32;
        let screen_rect = turned_box(before, screen_rect);
        let x0 = screen_rect.left();
        let y0 = screen_rect.top();
        let x1 = screen_rect.right().max(x0 + 1.0);
        let y1 = screen_rect.bottom().max(y0 + 1.0);
        let c1 = self.x.index_at(x0).min(16_383);
        let r1 = self.y.index_at(y0).min(1_048_575);
        let c2 = self.x.index_at(x1).min(16_383);
        let r2 = self.y.index_at(y1).min(1_048_575);
        let clamp_off = |delta: f32, cell_sz: f32, scale: f32| -> i64 {
            let clamped = delta.clamp(0.0, cell_sz.max(0.0));
            (clamped * emu_per_px / scale).round() as i64
        };
        // The frame of a picture that lies across may start left of or above the sheet.
        let first_off = |i: u32, delta: f32, cell_sz: f32, scale: f32| -> i64 {
            if i == 0 && delta < 0.0 && before.lies_across() {
                (delta * emu_per_px / scale).round() as i64
            } else {
                clamp_off(delta, cell_sz, scale)
            }
        };
        let dx1 = first_off(c1, x0 - self.x.position(c1), self.x.axis.size(c1) * page_scale, sx);
        let dy1 = first_off(r1, y0 - self.y.position(r1), self.y.axis.size(r1) * page_scale, sy);
        let dx2 = clamp_off(x1 - self.x.position(c2), self.x.axis.size(c2) * page_scale, sx);
        let dy2 = clamp_off(y1 - self.y.position(r2), self.y.axis.size(r2) * page_scale, sy);
        let derived_rect = (r1, c1, r2.max(r1), c2.max(c1));
        let derived_off = [dx1, dy1, dx2, dy2];

        match before.placement {
            sheetcore::pic::PicturePlacement::TwoCell { edit_as } => (
                derived_rect,
                derived_off,
                sheetcore::pic::PicturePlacement::TwoCell { edit_as },
            ),
            sheetcore::pic::PicturePlacement::OneCell {
                width_emu,
                height_emu,
            } => {
                let (next_w, next_h) = if is_move {
                    (
                        width_emu.max(sheetcore::pic::MIN_PICTURE_EMU),
                        height_emu.max(sheetcore::pic::MIN_PICTURE_EMU),
                    )
                } else {
                    (
                        ((x1 - x0) * emu_per_px / (zx * page_scale))
                            .round()
                            .max(sheetcore::pic::MIN_PICTURE_EMU as f32) as i64,
                        ((y1 - y0) * emu_per_px / (zx * page_scale))
                            .round()
                            .max(sheetcore::pic::MIN_PICTURE_EMU as f32) as i64,
                    )
                };
                (
                    derived_rect,
                    derived_off,
                    sheetcore::pic::PicturePlacement::OneCell {
                        width_emu: next_w,
                        height_emu: next_h,
                    },
                )
            }
            sheetcore::pic::PicturePlacement::Absolute {
                width_emu,
                height_emu,
                ..
            } => {
                let next_x = (self.x.abs_sheet_px_at(x0) * emu_per_px / zx)
                    .round()
                    .max(0.0) as i64;
                let next_y = (self.y.abs_sheet_px_at(y0) * emu_per_px / zx)
                    .round()
                    .max(0.0) as i64;
                let (next_w, next_h) = if is_move {
                    (
                        width_emu.max(sheetcore::pic::MIN_PICTURE_EMU),
                        height_emu.max(sheetcore::pic::MIN_PICTURE_EMU),
                    )
                } else {
                    (
                        ((x1 - x0) * emu_per_px / (zx * page_scale))
                            .round()
                            .max(sheetcore::pic::MIN_PICTURE_EMU as f32) as i64,
                        ((y1 - y0) * emu_per_px / (zx * page_scale))
                            .round()
                            .max(sheetcore::pic::MIN_PICTURE_EMU as f32) as i64,
                    )
                };
                (
                    derived_rect,
                    derived_off,
                    sheetcore::pic::PicturePlacement::Absolute {
                        x_emu: next_x,
                        y_emu: next_y,
                        width_emu: next_w,
                        height_emu: next_h,
                    },
                )
            }
        }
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
                let scale = self.object_zoom() / (sheetcore::charts::EMU_PER_PX as f32);
                let x0 = self.x.position(c1) + (col_off as f32) * scale;
                let y0 = self.y.position(r1) + (row_off as f32) * scale;
                let w = ((width_emu as f32) * scale).max(8.0 * self.object_zoom());
                let h = ((height_emu as f32) * scale).max(8.0 * self.object_zoom());
                Rect::from_min_size(egui::pos2(x0, y0), egui::Vec2::new(w, h))
            }
        }
    }

    pub(super) fn chart_rect(&self, ch: &sheetcore::charts::Chart) -> Rect {
        self.chart_rect_for(ch.anchor, ch.placement)
    }

    /// 可编辑形状/文本框的精确屏幕矩形（完整适配缩放比例、滚动与冻结窗格）。
    pub(super) fn textbox_rect(&self, tb: &sheetcore::textbox::TextBox) -> Rect {
        let offset = |emu: i64| emu as f32 / 9525.0 * self.object_zoom();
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
            let min_w = 8.0 * self.object_zoom();
            let min_h = 8.0 * self.object_zoom();
            Rect::from_min_size(
                egui::pos2(x1, y1),
                egui::Vec2::new((x2 - x1).max(min_w), (y2 - y1).max(min_h)),
            )
        }
    }

    /// 只读连接线/组合子形状的精确屏幕矩形。
    pub(super) fn display_shape_rect(&self, ds: &sheetcore::textbox::DisplayShape) -> Rect {
        let offset = |emu: i64| emu as f32 / 9525.0 * self.object_zoom();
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
        let z = self.object_zoom();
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
        let z = self.object_zoom();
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

    /// Invert the same center rotation that is applied to the image mesh.
    pub(super) fn picture_contains(&self, pic: &sheetcore::pic::Picture, pos: Pos2) -> bool {
        if pic.data.is_none() && pic.part.is_empty() {
            // No source to render. Keep the rectangular placeholder selectable.
            return self.picture_box(pic).contains(pos);
        }
        let rect = self.picture_rect(pic);
        let rotated = egui::emath::Rot2::from_angle(-pic.rot_deg.to_radians()) * (pos - rect.center());
        rect.contains(rect.center() + rotated)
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
            .filter(|(_, p)| self.picture_contains(p, pos))
            .map(|(i, _)| ((i, 1, i), (false, i)));
        cp.chain(pp).max_by_key(|o| o.0).map(|o| o.1)
    }
}

/// Swaps the frame and the box on screen of a picture that lies across; leaves others alone.
pub(super) fn turned_box(p: &sheetcore::pic::Picture, rect: Rect) -> Rect {
    if p.lies_across() {
        Rect::from_center_size(rect.center(), rect.size().yx())
    } else {
        rect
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

#[cfg(test)]
mod preview_replacement_tests {
    use super::*;
    use crate::{SheetApp, ai_agent::AiPendingPreview};
    use egui::{Event as E, vec2};
    use std::sync::Arc;
    fn base(ctx: &egui::Context) -> Box<SheetApp> {
        let mut a = SheetApp::new_with_context(ctx, None);
        assert!(a.net.is_none());
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.grid_density = 1;
        a.doc.view.zoom = 1.;
        a.doc.view.show_headings = true;
        a.wb.sheets[0].cols = Axis::new(80.);
        a.wb.sheets[0].rows = Axis::new(20.);
        a
    }
    fn frame(a: &mut SheetApp, ctx: &egui::Context, events: Vec<E>) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, vec2(1200., 840.))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| a.draw_grid_pane(ui, ctx, false));
            },
        )
    }
    #[test]
    fn equal_length_preview_replacement_moves_highlight_and_hover() {
        let env = crate::test_env::TestEnv::new("qvgridind-ai");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut a = base(&ctx);
        a.ai.bound_doc_uid = Some(a.doc_uid);
        a.ai.bound_session_key = None;
        let preview = |r| AiPendingPreview {
            sheet_idx: 0,
            rects: vec![(r, r, r, r)],
            cells: vec![(r, r, "before".into(), format!("after-{r}"))],
        };
        let hi = |out: &egui::FullOutput| {
            out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Rect(x)
                    if x.fill.a() == 42 && x.rect.width() > 70. && x.rect.width() < 90. =>
                {
                    Some(x.rect)
                }
                _ => None,
            })
        };

        for _ in 0..3 {
            let _ = frame(&mut a, &ctx, vec![]);
        }
        let body = a
            .interaction
            .last_grid_hit
            .as_ref()
            .unwrap()
            .content_rect
            .min;
        let center = |r: u32| body + vec2(30. + 80. * r as f32, 11. + 20. * r as f32);
        for gap in [0, 1] {
            a.ai.pending_preview = Some(Arc::new(preview(0)));
            let first = frame(&mut a, &ctx, vec![E::PointerGone]);
            assert!(hi(&first).unwrap().contains(center(0)));
            let mut next = a.ai.pending_preview.take().unwrap();
            for _ in 0..gap {
                let _ = frame(&mut a, &ctx, vec![]);
            }
            // 独占时复用同一分配，若缓存正确保留了 Arc 或 Weak，make_mut 会分离。
            *Arc::make_mut(&mut next) = preview(2);
            a.ai.pending_preview = Some(next);
            let out = frame(&mut a, &ctx, vec![]);
            assert!(hi(&out).unwrap().contains(center(2)));
            for row in [0, 2] {
                for _ in 0..4 {
                    let _ = frame(&mut a, &ctx, vec![E::PointerMoved(center(row))]);
                }
                let out = frame(&mut a, &ctx, vec![]);
                let tip = out.shapes.iter().find_map(|v| match &v.shape {
                    egui::Shape::Text(t) if t.galley.text().contains("after-") => {
                        Some(t.galley.text())
                    }
                    _ => None,
                });
                if row == 0 {
                    assert!(tip.is_none(), "{tip:?}");
                } else {
                    assert!(
                        tip.is_some_and(|t| t.contains("C3") && t.contains("after-2")),
                        "{tip:?}"
                    );
                }
            }
            assert_eq!(a.undo.depth(), (0, 0));
        }
    }
}

#[cfg(test)]
#[test]
fn m4x_1127_page_cell_and_fill_handle_share_edges_at_every_scale() {
    use egui::{pos2, vec2};
    let mut sh = sheetcore::Sheet::new("print");
    sh.page.print_area = Some((0, 0, 20, 7));
    sh.page.col_breaks = vec![4];
    sh.page.row_breaks = vec![3];
    for percent in [50, 100, 150] {
        sh.page.scale = percent;
        let scale = percent as f32 / 100.;
        let g = PageGeo::compute(&sh, &sh.cols, &sh.rows, 1, 1.).unwrap();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(3000., 3000.));
        let view = GridViewport::new(
            screen,
            vec2(0., 0.),
            Pos2::ZERO,
            (&sh.cols, &sh.rows),
            (0, 0),
            vec2(0., 0.),
            vec2(0., 0.),
            false,
            Some(&g),
            1.,
        );
        for (r, c) in [(2, 3), (3, 4)] {
            let start = pos2(view.x.position(c), view.y.position(r));
            let end = pos2(view.x.end_position(c), view.y.end_position(r));
            let corner = start + vec2(sh.cols.size(c), sh.rows.size(r)) * scale;
            assert!(end.distance(corner) < 0.01, "{percent} {end:?} {corner:?}");
            assert!(SelectionHitZones::new(Rect::from_min_max(start, end), screen).hit_fill_handle(corner));
            assert_eq!(view.x.index_at(end.x - 0.2), c);
            assert_eq!(view.y.index_at(end.y - 0.2), r);
        }
        assert!(view.x.position(4) > view.x.end_position(3) + PAGE_GAP);
    }
}

#[cfg(test)]
#[test]
fn m4x_1130_free_chart_and_textbox_use_page_scale_for_offset_size_and_drag() {
    use egui::{pos2, vec2};
    use sheetcore::charts::{ChartPlacement, EMU_PER_PX as EMU};
    let mut sh = sheetcore::Sheet::new("print");
    sh.page.print_area = Some((0, 0, 20, 7));
    sh.cols.set(1, 80.);
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(2000., 1800.));
    for percent in [50, 100, 150] {
        sh.page.scale = percent;
        let scale = percent as f32 / 100.;
        let g = PageGeo::compute(&sh, &sh.cols, &sh.rows, 1, 1.).unwrap();
        let viewport = |pg| {
            GridViewport::new(
                screen,
                vec2(0., 0.),
                Pos2::ZERO,
                (&sh.cols, &sh.rows),
                (0, 0),
                vec2(0., 0.),
                vec2(0., 0.),
                false,
                pg,
                1.,
            )
        };
        let v = viewport(Some(&g));
        let p = pos2(v.x.position(1), v.y.position(2)) + vec2(20., 6.) * scale;
        let rect = Rect::from_min_size(p, vec2(180., 96.) * scale);
        let (c, x, r, y) = v.anchor_of_screen_pos(p);
        assert_eq!((c, x, r, y), (1, 20 * EMU, 2, 6 * EMU));
        let actual = v.chart_rect_for(
            (r, c, 7, 4),
            ChartPlacement::FreeSize {
                col_off: x,
                row_off: y,
                width_emu: 180 * EMU,
                height_emu: 96 * EMU,
            },
        );
        assert!(actual.min.distance(p) < 0.01 && actual.max.distance(rect.max) < 0.01);
        let mut tb = sheetcore::textbox::TextBox::default();
        v.set_textbox_screen_rect(&mut tb, rect);
        let normal = viewport(None).textbox_rect(&tb);
        assert!(normal.min.distance(pos2(sh.cols.pos(1) + 20., sh.rows.pos(2) + 6.)) < 0.01);
        assert!((normal.size() - vec2(180., 96.)).length() < 0.01);
    }
}

#[cfg(test)]
mod m5p2c_q;
