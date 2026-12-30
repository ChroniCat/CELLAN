#![cfg(test)]

use super::*;
use sheetcore::consolidate::ConsFn;

#[test]
fn m5p2a_1342_consolidate_averages_extreme_inputs_and_refuses_infinite_totals() {
    let _env = crate::test_env::TestEnv::new("m5p2a-consolidate");
    for (x, y, want) in [
        (9.1e307, 9.1e307, 9.1e307),
        (1e308, -1e308, 0.),
        (100., 200., 150.),
    ] {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        let cell = |n| Cell {
            value: Value::Number(n),
            formula: None,
        };
        app.wb.sheet_mut(0).set(0, 0, cell(71.));
        for (name, v) in [("First", x), ("Second", y)] {
            let mut sh = sheetcore::Sheet::new(name);
            sh.set(0, 0, cell(v));
            app.wb.sheets.push(sh);
        }
        app.sel = (0, 0);
        app.sel_end = app.sel;
        let source = "First!A1:A1\nSecond!A1:A1";
        let before = (app.undo.depth(), app.doc_gen, app.wb.dirty);
        app.consolidate_run(source, ConsFn::Average, false, false)
            .unwrap();
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(want));
        assert_eq!(app.undo.depth().0, before.0.0 + 1);
        app.apply_undo(false);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(71.));
        if !(x + y).is_finite() {
            let before = (app.undo.depth(), app.doc_gen, app.wb.dirty);
            assert!(
                app.consolidate_run(source, ConsFn::Sum, false, false)
                    .is_err()
            );
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(71.));
            assert_eq!((app.undo.depth(), app.doc_gen, app.wb.dirty), before);
        }
    }
}
