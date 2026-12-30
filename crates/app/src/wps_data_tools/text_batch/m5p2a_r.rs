#![cfg(test)]

use super::*;
#[test]
fn m5p2a_1339_hidden_numeric_option_cannot_change_cleaning() {
    let _e = crate::test_env::TestEnv::new("qhtext");
    let ctx = eframe::egui::Context::default();
    let mk = || {
        let mut p = crate::ui_prefs::UiPrefs::default();
        p.user_name = "synthetic".into();
        let mut app = crate::SheetApp::new_with_prefs(&ctx, None, Some(p));
        app.workspace.detached_canvas = false;
        app
    };

    use sheetcore::{Cell, Value};
    for numbers in [false, true] {
        let mut a = mk();
        a.sel = (0, 0);
        a.sel_end = (0, 1);
        let mut st = sheetcore::style::CellStyle::default();
        st.format = "0\" 元\"".into();
        let sid = a.wb.styles.intern(st);
        let sh = a.wb.sheet_mut(0);
        sh.set(
            0,
            0,
            Cell {
                value: Value::Number(12.),
                formula: None,
            },
        );
        sh.set_style(0, 0, sid);
        sh.set(
            0,
            1,
            Cell {
                value: Value::Text("a b".into()),
                formula: None,
            },
        );
        sh.set(
            0,
            2,
            Cell {
                value: Value::Empty,
                formula: Some("=SUM(A1)".into()),
            },
        );
        sheetcore::formula::recalc_all_force(&mut a.wb);
        let initial = a.wb.sheet(0).value(0, 2);
        let mut p = TextBatchPanel::default();
        p.numbers = numbers;
        p.mode = Mode::Clean;
        p.spaces = Spaces::All;
        let rects = a.sel_rects();
        p.settle(&a.split_view(), 0, &rects);
        let plan = p.ready(&a.split_view(), 0, &rects).unwrap();
        let _ = plan;
        let done=a.commit_text_batch(a.doc_uid,&mut p);
        sheetcore::formula::recalc_all_force(&mut a.wb);
        assert_eq!(initial, Value::Number(12.));
        assert!(done.is_ok());
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(12.));
        assert_eq!(a.wb.sheet(0).value(0, 1), Value::text("ab"));
        assert_eq!(a.wb.sheet(0).value(0, 2), initial);
    }
}
