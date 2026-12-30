#![cfg(test)]
use super::{TestEnv, Window, egui};
use sheetcore::{Cell, Sheet, Value};

#[test]
fn m5p2d_1637_ribbon_dotted_icon_and_popup_navigate_to_the_referenced_empty_cell() {
    let env = TestEnv::new("trace-blank-popup");
    let _lang = env.chinese_controls();
    let mut w = Window::new(&env);
    w.app.app.my_name = "Editor".into();
    w.app.app.prefs.user_name = "Editor".into();
    w.app.wb.sheets.push(Sheet::new("Source"));
    w.app.wb.sheet_mut(1).set(
        0,
        0,
        Cell {
            value: Value::Number(4.),
            formula: None,
        },
    );
    w.app.wb.sheet_mut(0).set(
        1,
        1,
        Cell {
            value: Value::Empty,
            formula: Some("=Source!Z100".into()),
        },
    );
    sheetcore::formula::recalc_all_force(&mut w.app.wb);
    w.settle();
    let target = w.cell(1, 1);
    w.click(target, egui::PointerButton::Primary);
    assert_eq!(w.app.sel, (1, 1));
    w.app.ribbon_action("TracePrecedents", &w.ctx);
    w.settle();
    w.click(target - egui::vec2(30., 18.), egui::PointerButton::Primary);
    assert_eq!(
        w.app.doc.analysis.cross_trace_popup,
        Some(((1, 1), vec![(1, 99, 25, 99, 25)]))
    );
    w.click_label("Source!Z100");
    w.settle();
    assert_eq!(w.app.sheet_idx, 1);
    assert_eq!(w.app.sel, (99, 25));
    assert_eq!(w.app.undo.depth(), (0, 0));
}
