use super::*;
use eframe::egui;
use sheetcore::{Cell, Value, protection::SheetProtection};

#[test]
fn filter_preview_is_read_only_and_apply_preserves_other_columns_and_selection() {
    let _env = crate::test_env::TestEnv::new("ai_filter_columns");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let name = app.wb.sheet(0).name.clone();
    let args = |col, value| json!({"sheet":name,"range":"B2:D8","operation":"values","column":col,"values":[value]});
    app.sel = (10, 6);
    app.sel_end = app.sel;
    let first = Plan::build(&app, "set_filter", &args("C", "甲")).unwrap();
    let (_, preview) = first.preview(&app);
    assert_eq!(preview.rects, vec![(1, 1, 7, 3)]);
    assert!(preview.cells[0].3.contains("甲"));
    assert!(app.wb.sheet(0).filter.is_none());
    first.apply(&mut app).unwrap();
    let second = Plan::build(&app, "set_filter", &args("D", "乙")).unwrap();
    second.apply(&mut app).unwrap();
    let filter = app.wb.sheet(0).filter.as_ref().unwrap();
    assert!(filter.allows[&2].contains("甲") && filter.allows[&3].contains("乙"));
    assert_eq!(app.sel, (10, 6));
    app.do_undo(false);
    let filter = app.wb.sheet(0).filter.as_ref().unwrap();
    assert!(filter.allows.contains_key(&2) && !filter.allows.contains_key(&3));
    assert!(Plan::build(&app, "set_filter", &args("A", "越界")).is_err());
}

#[test]
fn bounded_rules_validate_before_writing_and_support_undo() {
    let _env = crate::test_env::TestEnv::new("ai_rules_undo");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let name = app.wb.sheet(0).name.clone();
    let args = |items| json!({"sheet":name,"range":"C2:D4","kind":"list","items":items});
    assert!(Plan::build(&app, "set_validation", &args(vec!["中".repeat(256)])).is_err());
    assert!(Plan::build(&app, "set_validation", &args(vec!["a,b".into()])).is_err());
    let plan = Plan::build(&app, "set_validation", &args(vec!["A".into(), "B".into()])).unwrap();
    plan.apply(&mut app).unwrap();
    assert_eq!(app.wb.sheet(0).dv[0].ranges, vec![(1, 2, 3, 3)]);
    assert_eq!(app.wb.sheet(0).dv[0].f1, "\"A,B\"");
    app.do_undo(false);
    assert!(app.wb.sheet(0).dv.is_empty());
    let cf =
        |color| json!({"sheet":name,"range":"C2:D4","operation":"data_bar","high_color":color});
    assert!(Plan::build(&app, "set_conditional_format", &cf("#xyz123")).is_err());
    Plan::build(&app, "set_conditional_format", &cf("#00FF77"))
        .unwrap()
        .apply(&mut app)
        .unwrap();
    assert_eq!(app.wb.sheet(0).cf.blocks[0].ranges, vec![(1, 2, 3, 3)]);
    app.do_undo(false);
    assert!(app.wb.sheet(0).cf.blocks.is_empty());
    app.wb.sheet_mut(0).protection = Some(SheetProtection {
        sheet: true,
        ..Default::default()
    });
    assert!(Plan::build(&app, "set_validation", &args(vec!["X".into()])).is_err());
}

#[test]
fn structural_preview_and_undo_preserve_cell_contents() {
    let _env = crate::test_env::TestEnv::new("ai_structural_undo");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let name = app.wb.sheet(0).name.clone();
    app.wb.sheet_mut(0).set(
        1,
        4,
        Cell {
            value: Value::Text("保留".into()),
            formula: None,
        },
    );
    let args = json!({"sheet":name,"range":"B2:B3","operation":"insert_rows"});
    let plan = Plan::build(&app, "edit_structure", &args).unwrap();
    assert_eq!(plan.preview(&app).1.rects[0], (1, 0, 2, 16383));
    assert_eq!(plan.apply(&mut app).unwrap()["changed"], true);
    assert_eq!(app.wb.sheet(0).value(3, 4), Value::Text("保留".into()));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(1, 4), Value::Text("保留".into()));
}
