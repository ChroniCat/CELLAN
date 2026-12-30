#![cfg(test)]
use super::*;

// Count materialized indices during target acquisition and each pointer move,
// separately from the logical count displayed in the HUD. Include any bulk expansion.
thread_local! { static VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
pub(crate) fn visit(n: usize) {
    VISITS.with(|v| v.set(v.get() + n));
}

#[test]
fn m5p2b_1089_axis_preview_uses_runs_and_preserves_the_original_sheet() {
    let _env = crate::test_env::TestEnv::new("axis-resize-runs");
    for count in [256, 4096, sheetcore::sync::MAX_ROWS] {
        let mut a = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        a.sel = (0, 0);
        a.sel_end = (count - 1, sheetcore::sync::MAX_COLS - 1);
        a.wb.sheet_mut(0).rows.set(7, 0.);
        let base = std::sync::Arc::new(a.wb.sheet(0).rows.clone());
        let scale = a.doc.view.zoom * crate::grid::density_row_scale(a.app.prefs.grid_density);
        VISITS.with(|v| v.set(0));
        let targets = a.axis_drag_targets(0, false).unwrap();
        let built = VISITS.with(|v| v.replace(0));
        assert!(built <= 32, "materialized {built} targets for {count} rows");
        a.bind_layout_drag();
        a.interaction.row_drag = Some(crate::AxisDrag {
            preview: None,
            anchor: 0,
            targets,
            start_pos: 20.,
            start_size: base.size(0),
            unhiding: false,
        });
        for i in 1..=5 {
            a.preview_axis_drag(
                false,
                &base,
                Some(eframe::egui::pos2(8., 20. + i as f32 * scale)),
            );
            let drag = a.interaction.row_drag.as_ref().unwrap();
            let (size, preview) = drag.preview.as_ref().unwrap();
            assert!((*size - (base.size(0) + i as f32)).abs() < 0.01);
            assert!((preview.size(count - 1) - *size * scale).abs() < 0.01);
            assert_eq!(preview.size(7), 0.);
            assert_eq!(a.wb.sheet(0).rows.size(count - 1), base.size(count - 1));
        }
        let visited = VISITS.with(|v| v.replace(0));
        eprintln!("rows={count} acquired={built} preview_visits={visited}");
        assert!(
            visited <= 160 && visited + built > 0,
            "rows={count} preview_visits={visited}"
        );
        a.cancel_layout_drags();
        assert_eq!(a.undo.depth(), (0, 0));
        assert!(a.interaction.resize_ranges.is_none());
    }
}

#[test]
fn m5p2b_1089_column_drag_disjoint_runs_recheck_changes_and_undo_together() {
    let _env = crate::test_env::TestEnv::new("axis-cas-runs");
    let mut a = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    let last = sheetcore::sync::MAX_ROWS - 1;
    a.sel = (0, 0);
    a.sel_end = (last, 5);
    a.doc.view.extra_sel = vec![(0, 10, last, 40)];
    let old = a.wb.sheet(0).cols.size(0);
    let start = |a: &mut crate::SheetApp| {
        let base = Arc::new(a.wb.sheet(0).cols.clone());
        let targets = a.axis_drag_targets(0, true).unwrap();
        a.bind_layout_drag();
        a.interaction.col_drag = Some(AxisDrag {
            anchor: 0,
            targets,
            preview: None,
            start_pos: 1.,
            start_size: old,
            unhiding: false,
        });
        a.preview_axis_drag(
            true,
            &base,
            Some(eframe::egui::pos2(1. + 10. * a.doc.view.zoom, 0.)),
        );
    };
    start(&mut a);
    a.wb.sheet_mut(0).cols.set(20, old + 5.);
    a.finish_axis_drag(true);
    assert_eq!(a.wb.sheet(0).cols.size(20), old + 5.);
    assert_eq!(a.wb.sheet(0).cols.size(0), old);
    assert_eq!(a.undo.depth(), (0, 0));
    start(&mut a);
    a.finish_axis_drag(true);
    assert_eq!(a.undo.depth(), (1, 0));
    for c in [0, 5, 10, 20, 40] {
        assert_eq!(a.wb.sheet(0).cols.size(c), old + 10.);
    }
    assert_eq!(a.wb.sheet(0).cols.size(9), old);
    a.do_undo(false);
    assert_eq!(a.wb.sheet(0).cols.size(20), old + 5.);
    a.do_undo(true);
    assert_eq!(a.wb.sheet(0).cols.size(20), old + 10.);
}
