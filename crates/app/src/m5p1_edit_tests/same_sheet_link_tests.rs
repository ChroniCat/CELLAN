use super::*;

fn values(app: &SheetApp) -> Vec<(Value, Option<String>)> {
    (0..5).map(|r| (app.wb.sheet(0).value(r, 0), app.wb.sheet(0).formula_of(r, 0).map(str::to_owned))).collect()
}

/// Links `Sheet1!A1:A2` (42 and 13) to a cell of column A through the 工作表取数 dialog.
fn link_to(app: &mut SheetApp, ctx: &egui::Context, row: u32) {
    app.sel = (row, 0);
    app.sel_end = app.sel;
    app.ribbon_action("LinkSheet", ctx);
    let (target, _) = app.dialogs.formula.link_dlg.take().unwrap();
    let spec = format!("'{}'!A1:A2", app.wb.sheet(0).name);
    app.start_sheet_link(&spec, target);
    app.finish_csv_probe();
}

fn source_app(env: &TestEnv, ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = super::app(env, ctx);
    app.wb.sheet_mut(0).set(0, 0, number(42.0));
    app.wb.sheet_mut(0).set(1, 0, number(13.0));
    app.wb.dirty = false;
    app
}

#[test]
fn m5p1_327_linking_onto_its_own_source_is_refused_whole() {
    let env = TestEnv::new("m5p1-327");
    let ctx = egui::Context::default();
    for row in [0, 1] {
        let mut app = source_app(&env, &ctx);
        let before = values(&app);
        link_to(&mut app, &ctx, row);
        assert_eq!(values(&app), before, "起点 A{}", row + 1);
        assert!(app.wb.sources.is_empty(), "没有登记可刷新来源");
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
        assert!(app.status.contains("A1:A2") && app.status.contains("重叠"), "{}", app.status);
    }
}

#[test]
fn m5p1_327_a_separate_target_links_and_refreshes() {
    let env = TestEnv::new("m5p1-327-ok");
    let ctx = egui::Context::default();
    let mut app = source_app(&env, &ctx);
    link_to(&mut app, &ctx, 2);
    let shown = |app: &SheetApp| (0..4).map(|r| app.wb.sheet(0).value(r, 0)).collect::<Vec<_>>();
    assert_eq!(shown(&app), [42.0, 13.0, 42.0, 13.0].map(Value::Number));
    assert_eq!((app.wb.sources.len(), app.undo.depth().0), (1, 1));
    app.wb.sheet_mut(0).set(1, 0, number(14.0));
    sheetcore::formula::recalc_all_force(&mut app.wb);
    app.refresh_import();
    app.finish_csv_probe();
    assert_eq!(shown(&app), [42.0, 14.0, 42.0, 14.0].map(Value::Number), "{}", app.status);

    // An overlapping registration, such as one from an older file, is refused on refresh too.
    app.wb.sources[0].at = (1, 0);
    let (before, depth) = (values(&app), app.undo.depth());
    app.refresh_import();
    app.finish_csv_probe();
    assert_eq!((values(&app), app.undo.depth()), (before, depth));
    assert_eq!(app.wb.sources[0].at, (1, 0));
    assert!(app.status.contains("重叠"), "{}", app.status);
}
