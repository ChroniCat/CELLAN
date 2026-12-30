#![cfg(test)]
use super::*;

#[test]
fn m5p2d_1062_f4_repeats_count_and_side_for_rows_and_columns() {
    let _env = crate::test_env::TestEnv::new("m5p2d-1062");
    for cols in [false, true] {
        let ctx = egui::Context::default();
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        let pt = |i| if cols { (0, i) } else { (i, 0) };
        let end = |i| {
            if cols {
                (sheetcore::sync::MAX_ROWS - 1, i)
            } else {
                (i, sheetcore::sync::MAX_COLS - 1)
            }
        };
        for i in 0..6 {
            let (r, c) = pt(i);
            a.wb.sheet_mut(0).set(r, c, number((i + 1) as f64));
        }
        a.sel = pt(0);
        a.sel_end = end(0);
        let action = if cols {
            CtxAct::InsertColsRightCount(3)
        } else {
            CtxAct::InsertRowsBelowCount(3)
        };
        a.ctx_menu_run(action, if cols { 2 } else { 1 }, &ctx);
        let read = |app: &SheetApp, i| {
            let (r, c) = pt(i);
            app.wb.sheet(0).value(r, c)
        };
        assert_eq!(read(&a, 4), Value::Number(2.));
        a.sel = pt(4);
        a.sel_end = end(4);
        a.repeat_last_action(&ctx);
        assert_eq!(read(&a, 4), Value::Number(2.));
        for i in 5..=7 {
            assert_eq!(read(&a, i), Value::Empty);
        }
        assert_eq!(read(&a, 8), Value::Number(3.));
        a.do_undo(false);
        assert_eq!(read(&a, 5), Value::Number(3.));
    }
}
