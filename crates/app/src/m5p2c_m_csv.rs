#![cfg(test)]
use super::*;
use crate::test_env::FixtureSheets;

#[test]
fn m5p2c_316_import_refuses_date_plans_after_format_permission_changes() {
    let env = crate::test_env::TestEnv::new("m5p2c_import_date");
    let p = env.path("dates.csv");
    std::fs::write(&p, "2026-12-24\n").unwrap();
    for allowed in [false, true] {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let mut style = app.wb.styles.get(0).clone();
        style.locked = false;
        let id = app.wb.styles.intern(style);
        let sh = app.wb.fixture_sheet_mut(0);
        sh.set_style(0, 0, id);
        let mut guard = sheetcore::protection::SheetProtection {
            sheet: true,
            ..Default::default()
        };
        guard.perms.format_cells = allowed;
        sh.protection = Some(guard);
        let depth = app.undo.depth();
        let changed = app.wb.dirty;
        app.import_csv_from(&p);
        assert!(app.app.csv_job.is_some(), "{}", app.status);
        app.wb
            .fixture_sheet_mut(0)
            .protection
            .as_mut()
            .unwrap()
            .perms
            .format_cells = !allowed;
        app.finish_csv_probe();
        assert_eq!(
            app.wb.sheet(0).value(0, 0),
            sheetcore::Value::Empty,
            "{}",
            app.status
        );
        assert_eq!(app.wb.sheet(0).style_of(0, 0), id);
        assert_eq!(app.undo.depth(), depth);
        assert!(app.wb.sources.is_empty());
        assert_eq!(app.wb.dirty, changed);
        assert!(app.status.contains("格式"), "{}", app.status);
        app.import_csv_from(&p);
        app.finish_csv_probe();
        assert_eq!(app.undo.depth().0, depth.0 + 1, "{}", app.status);
        assert_eq!(
            matches!(app.wb.sheet(0).value(0, 0), sheetcore::Value::Number(_)),
            !allowed
        );
        let key = if allowed { "m316-text" } else { "m316-date" };
        let path = env.path(&format!("{key}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let reloaded = sheetcore::xlsx::load(&path).unwrap();
        let expected = if allowed {
            sheetcore::Value::Text("2026-12-24".into())
        } else {
            sheetcore::Value::Number(46380.0)
        };
        assert_eq!(reloaded.sheet(0).value(0, 0), expected);
        env.retain_xlsx(key, &path);
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::Value::Empty);
    }
}

#[test]
fn m5p2c_316_refresh_checks_live_format_policy_above_whole_sheet_threshold() {
    let env = crate::test_env::TestEnv::new("m5p2c_refresh_date");
    let p = env.path("refresh.csv");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let mut style = app.wb.styles.get(0).clone();
    style.locked = false;
    let id = app.wb.styles.intern(style);
    app.wb
        .fixture_sheet_mut(0)
        .set_style_rect(0, 0, 16_384, 0, id);
    std::fs::write(&p, "seed").unwrap();
    app.import_csv_from(&p);
    app.finish_csv_probe();
    assert_eq!(app.wb.sources.len(), 1, "{}", app.status);
    let mut guard = sheetcore::protection::SheetProtection {
        sheet: true,
        ..Default::default()
    };
    guard.perms.format_cells = false;
    app.wb.fixture_sheet_mut(0).protection = Some(guard);
    std::fs::write(&p, "2026-12-24\n".repeat(16_385)).unwrap();
    let before = (app.undo.depth(), app.wb.sources.clone(), app.wb.dirty);
    app.refresh_import();
    assert!(app.app.csv_job.is_some(), "{}", app.status);
    app.wb
        .fixture_sheet_mut(0)
        .protection
        .as_mut()
        .unwrap()
        .perms
        .format_cells = true;
    app.finish_csv_probe();
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        sheetcore::Value::Text("seed".into()),
        "{}",
        app.status
    );
    assert_eq!(app.wb.sheet(0).value(16_384, 0), sheetcore::Value::Empty);
    assert_eq!(
        (app.undo.depth(), app.wb.sources.clone(), app.wb.dirty),
        before
    );
    assert!(app.status.contains("格式"), "{}", app.status);
    app.refresh_import();
    app.finish_csv_probe();
    assert_eq!(
        app.wb.sheet(0).value(16_384, 0),
        sheetcore::Value::Number(46380.0),
        "{}",
        app.status
    );
    app.do_undo(false);
    assert_eq!(
        app.wb.sheet(0).value(0, 0),
        sheetcore::Value::Text("seed".into())
    );
    assert_eq!(app.wb.sheet(0).value(16_384, 0), sheetcore::Value::Empty);
    assert_eq!(app.wb.sources, before.1);
}
