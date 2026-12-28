use super::*;
use egui::{Event, Key};
use sheetcore::dv::{self, DataValidation, DvKind};

fn select(app: &mut SheetApp, ctx: &egui::Context, r: u32) {
    app.sel = (r, 1);
    app.sel_end = app.sel;
    ui_frame(app, ctx, vec![]);
}

fn type_and_enter(app: &mut SheetApp, ctx: &egui::Context, input: &str) {
    ui_frame(app, ctx, vec![Event::Text(input.into())]);
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some(input));
    ui_frame(app, ctx, vec![key_event(Key::Enter, false)]);
}

fn check_rows(path: &std::path::Path, source: &str, rows: [&[&str]; 2], invalid: [&str; 2]) {
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let sheet = &mut app.wb.sheets[0];
    for (r, item) in ["甲", "乙", "丙", "丁", "戊", "己"].into_iter().enumerate() {
        sheet.set(r as u32, 0, text(item));
    }
    sheet.set(1, 1, text(invalid[0]));
    sheet.set(2, 1, text(invalid[1]));
    let (_, id_col) = sheetcore::a1::parse_cell("ID1").unwrap();
    sheet.set(0, id_col, text("别处"));
    sheet.set(1, id_col, text("远列"));
    sheet.dv.push(DataValidation {
        ranges: vec![(1, 1, 2, 1)],
        kind: DvKind::List,
        f1: source.into(),
        ..Default::default()
    });
    sheet.dv_dirty = true;
    app.wb.names.push(("Id".into(), Some(0), "=Sheet1!$A$1:$A$2".into()));
    app.wb.names_dirty = true;
    ui_frame(&mut app, &ctx, vec![]);
    app.show_invalid(&ctx);
    assert_eq!(app.caches.invalid_cells, [(1, 1), (2, 1)].into_iter().collect(), "{source}");

    for (index, choices) in rows.iter().enumerate() {
        let r = index as u32 + 1;
        let valid = *choices.last().unwrap();
        let wrong = invalid[index];
        select(&mut app, &ctx, r);
        let before = app.undo.depth().0;
        ui_frame(&mut app, &ctx, vec![key_event_alt(Key::ArrowDown)]);
        assert_eq!(app.interaction.dv_open, Some((r, 1)), "{source}");
        assert_eq!(app.caches.dv_cache.as_slice(), *choices, "{source} @ {r}");
        for _ in 1..choices.len() {
            ui_frame(&mut app, &ctx, vec![key_event(Key::ArrowDown, false)]);
        }
        ui_frame(&mut app, &ctx, vec![key_event(Key::Enter, false)]);
        assert!(app.interaction.dv_open.is_none());
        assert_eq!(app.wb.sheet(0).value(r, 1), Value::Text(valid.into()));
        assert_eq!(app.undo.depth(), (before + 1, 0));

        // A rejected manual replacement must preserve the draft and the last accepted pick.
        select(&mut app, &ctx, r);
        let version = app.wb.sheet(0).cell_version().clone();
        type_and_enter(&mut app, &ctx, wrong);
        assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some(wrong));
        assert_eq!(app.wb.sheet(0).value(r, 1), Value::Text(valid.into()));
        assert_eq!(app.wb.sheet(0).cell_version(), &version);
        assert_eq!(app.undo.depth(), (before + 1, 0));
        ui_frame(&mut app, &ctx, vec![key_event(Key::Escape, false)]);
        assert!(app.editing.is_none());
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(r, 1), Value::Text(wrong.into()));
        assert_eq!(app.undo.depth(), (before, 1));
        app.do_undo(true);
        assert_eq!(app.wb.sheet(0).value(r, 1), Value::Text(valid.into()));
        app.do_undo(false);
        select(&mut app, &ctx, r);
        type_and_enter(&mut app, &ctx, valid);
        assert!(app.editing.is_none(), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(r, 1), Value::Text(valid.into()));
        assert_eq!(app.undo.depth(), (before + 1, 0));
        app.compute_invalid();
        assert!(!app.caches.invalid_cells.contains(&(r, 1)));
    }
    assert!(app.caches.invalid_cells.is_empty());
    sheetcore::xlsx::save_atomic(path, &app.wb).unwrap();
    let saved = sheetcore::xlsx::load(path).unwrap();
    let rule = dv::find(&saved.sheet(0).dv, 1, 1).unwrap();
    assert_eq!(rule.f1.trim_start_matches('='), source);
    let mut pass = dv::ListMembership::new(&saved, 0, rule);
    for (index, choices) in rows.iter().enumerate() {
        let r = index as u32 + 1;
        let v = saved.sheet(0).value(r, 1);
        assert_eq!(v, Value::Text((*choices.last().unwrap()).into()));
        assert_eq!(dv::list_items_wb(&saved, 0, rule, r, 1).unwrap().as_slice(), *choices);
        assert_eq!(pass.contains(&v, r, 1), Some(true));
        assert_eq!(pass.contains(&Value::Text(invalid[index].into()), r, 1), Some(false));
    }
}

#[test]
fn relative_offset_math_agrees_for_dropdown_typing_circles_and_xlsx() {
    let env = crate::test_env::TestEnv::new("offset-arithmetic");
    check_rows(
        &env.path("rows.xlsx"), "OFFSET($A4,-1+2,0,1,1)",
        [&["戊"], &["己"]], ["甲", "乙"],
    );
    check_rows(
        &env.path("height.xlsx"), "OFFSET($A1,0,0,3/2*2,1)",
        [&["甲", "乙", "丙"], &["乙", "丙", "丁"]], ["丁", "甲"],
    );
}

#[test]
fn short_named_offset_agrees_for_dropdown_typing_circles_and_xlsx() {
    let env = crate::test_env::TestEnv::new("offset-named");
    check_rows(
        &env.path("short-name.xlsx"), "OFFSET(Id,0,0,2,1)",
        [&["甲", "乙"], &["甲", "乙"]], ["别处", "远列"],
    );
}

#[test]
fn offset_dropdown_respects_locked_target_and_does_not_record_history() {
    let _env = crate::test_env::TestEnv::new("offset-locked");
    let (ctx, mut app) = app_with_list("OFFSET($A$1,0,0,1,1)");
    app.wb.sheets[0].set(0, 0, text("甲"));
    app.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection {
        sheet: true, ..Default::default()
    });
    select(&mut app, &ctx, 1);
    ui_frame(&mut app, &ctx, vec![key_event_alt(Key::ArrowDown)]);
    assert_eq!(app.interaction.dv_open, Some((1, 1)));
    assert_eq!(app.caches.dv_cache, ["甲"]);
    let dirty = app.wb.dirty;
    ui_frame(&mut app, &ctx, vec![key_event(Key::Enter, false)]);
    assert!(app.interaction.dv_open.is_none());
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty);
    assert_eq!(app.wb.dirty, dirty);
    assert_eq!(app.undo.depth(), (0, 0));
}
