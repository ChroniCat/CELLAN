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

#[test]
fn dynamic_list_source_still_selects_and_rejects_on_reopen_and_input_change() {
    let env = crate::test_env::TestEnv::new("dv-dynamic-prefix");
    env.sc("SC_AUTO_SHARE", "0");
    for (i, (source, tag)) in [
        ("UNIQUE($A$1:$A$2)", "_xlfn.UNIQUE("),
        ("SORT($A$1:$A$2)", "_xlfn._xlws.SORT("),
        (r#"FILTER($A$1:$A$2,$A$1:$A$2<>"")"#, "_xlfn._xlws.FILTER("),
        ("$A$1:$A$2", "$A$1:$A$2"),
    ]
    .into_iter()
    .enumerate()
    {
        let order = if i == 1 {
            ["乙", "甲"]
        } else {
            ["甲", "乙"]
        };
        let path = env.path(&format!("dynamic-{i}.xlsx"));
        check_rows(&path, source, [&order, &order], ["戊", "己"]);
        let xml = String::from_utf8(
            sheetcore::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml").unwrap(),
        )
        .unwrap();
        assert!(xml.contains(tag), "{xml}");
        let ctx = egui::Context::default();
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.wb = sheetcore::xlsx::load(&path).unwrap();
        for r in 1..=2 {
            select(&mut a, &ctx, r);
            ui_frame(&mut a, &ctx, vec![key_event_alt(Key::ArrowDown)]);
            assert_eq!(a.interaction.dv_open, Some((r, 1)));
            assert_eq!(a.caches.dv_cache.as_slice(), order.as_slice());
            ui_frame(&mut a, &ctx, vec![key_event(Key::Escape, false)]);
            type_and_enter(&mut a, &ctx, "戊");
            assert_eq!(a.editing.as_ref().map(|e| e.buf.as_str()), Some("戊"));
            ui_frame(&mut a, &ctx, vec![key_event(Key::Escape, false)]);
            select(&mut a, &ctx, r);
            type_and_enter(&mut a, &ctx, "甲");
            assert!(a.editing.is_none());
            assert_eq!(a.wb.sheet(0).value(r, 1), Value::Text("甲".into()));
        }
        a.sel = (0, 0);
        a.sel_end = a.sel;
        type_and_enter(&mut a, &ctx, "丙");
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Text("丙".into()));
        a.show_invalid(&ctx);
        // User input is debounced. Poll the same path as the next frame.
        let start = std::time::Instant::now();
        while a.caches.invalid_cells.is_empty() {
            assert!(start.elapsed().as_secs() < 5, "{source}: {}", a.status);
            std::thread::sleep(std::time::Duration::from_millis(5));
            a.refresh_invalid(&ctx);
        }
        assert_eq!(
            a.caches.invalid_cells,
            [(1, 1), (2, 1)].into_iter().collect()
        );
        let copy = env.path(&format!("changed-{i}.xlsx"));
        sheetcore::xlsx::save_atomic(&copy, &a.wb).unwrap();
        let w = sheetcore::xlsx::load(&copy).unwrap();
        for r in 1..=2 {
            let rule = dv::find(&w.sheet(0).dv, r, 1).unwrap();
            let values = dv::list_items_wb(&w, 0, rule, r, 1).unwrap();
            assert_eq!(values.len(), 2);
            assert!(values.iter().any(|x| x == "乙") && values.iter().any(|x| x == "丙"));
        }
    }
}

#[test]
fn date_validation_rejects_previous_day_before_and_after_save() {
    use sheetcore::{dv::DvOp, formula::date_to_serial_in, model::DateSystem, xlsx};
    let env = crate::test_env::TestEnv::new("date-limit-125");
    env.sc("SC_AUTO_SHARE", "0");
    for sys in [DateSystem::D1900, DateSystem::D1904] {
        for (i, (rule, y, earlier)) in [
            ("=DATE(125,1,1)", 2025, "2024-12-31"),
            ("=DATE(2025,1,1)", 2025, "2024-12-31"),
            ("=date(124,13,1)", 2025, "2024-12-31"),
            ("=DATE(25,1,1)", 1925, "1924-12-31"),
            ("=DATE(1925,1,1)", 1925, "1924-12-31"),
            ("=$D$1", 2025, "2024-12-31"),
        ]
        .into_iter()
        .enumerate()
        {
            let limit = date_to_serial_in(sys, y, 1, 1).unwrap();
            if sys == DateSystem::D1900 && y == 2025 {
                assert_eq!(limit, 45658.);
            }
            let path = env.path(&format!("date-{sys:?}-{i}.xlsx"));
            let ctx = egui::Context::default();
            let mut a = SheetApp::new_with_context(&ctx, None);
            a.app.autosave = false;
            a.doc.collab.auto_share = false;
            a.wb.date_system = sys;
            let s = a.wb.sheet_mut(0);
            s.set(0, 3, number(limit));
            s.dv.push(DataValidation {
                ranges: vec![(0, 1, 0, 1)],
                kind: DvKind::Date,
                op: DvOp::GreaterEq,
                f1: rule.into(),
                ..Default::default()
            });
            s.dv_dirty = true;
            xlsx::save_atomic(&path, &a.wb).unwrap();
            a.wb = xlsx::load(&path).unwrap();
            let depth = a.undo.depth();
            for bad in [earlier.to_string(), (limit - 1.).to_string()] {
                select(&mut a, &ctx, 0);
                type_and_enter(&mut a, &ctx, &bad);
                assert_eq!(
                    a.editing.as_ref().map(|e| e.buf.as_str()),
                    Some(bad.as_str()),
                    "{sys:?} {rule}"
                );
                assert_eq!(a.wb.sheet(0).value(0, 1), Value::Empty);
                assert_eq!(a.undo.depth(), depth);
                ui_frame(&mut a, &ctx, vec![key_event(Key::Escape, false)]);
            }
            select(&mut a, &ctx, 0);
            type_and_enter(&mut a, &ctx, &limit.to_string());
            assert!(a.editing.is_none());
            assert_eq!(a.undo.depth().0, depth.0 + 1);
            let out = env.path(&format!("post-{sys:?}-{i}.xlsx"));
            xlsx::save_atomic(&out, &a.wb).unwrap();
            let b = xlsx::load(&out).unwrap();
            assert_eq!(b.sheet(0).value(0, 1), Value::Number(limit));
            let d = dv::find(&b.sheet(0).dv, 0, 1).unwrap();
            for (v, expected) in [(limit - 1., false), (limit, true)] {
                let ok = dv::validate_wb(&b, 0, d, &Value::Number(v), 0, 1, |expr, _, _| {
                    sheetcore::formula::eval_formula(&b, 0, expr)
                });
                assert_eq!(ok, expected, "{sys:?} {rule} {v}");
            }
        }
    }
}
