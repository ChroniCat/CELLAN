use crate::test_env::FixtureSheets as _;
use super::*;
use crate::open_formula_tests::recalc_receipts::{assert_cache, finish_calculation};
use crate::test_env::TestEnv;
use sheetcore::{formula, xlsx};

#[cfg(test)]
fn source(ctx: &egui::Context, manual: bool) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.app.prefs.backup_enabled = false;
    app.doc.collab.auto_share = false;
    let s = app.wb.fixture_sheet_mut(0);
    s.set(
        0,
        0,
        Cell {
            value: Value::Number(2.),
            formula: None,
        },
    );
    for r in [0, 1] {
        s.set(
            r,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=A1*5".into()),
            },
        );
    }
    formula::recalc_all_force(&mut app.wb);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(10.));
    app.wb.calc_manual = manual;
    app.doc.calc.manual_calc = manual;
    app
}

fn stage(bridge: &mut WorkbookBridge, col: u32, x: JsonValue) {
    let reply =
        unwrap_ok(bridge.handle_call(req("wb_set_cell", vec![json!(1), json!(col), x], vec![])));
    assert!(reply.is_null());
}

fn read_one(bridge: &mut WorkbookBridge, values_only: bool) -> JsonValue {
    let r = unwrap_ok(bridge.handle_call(req(
        "wb_read_range",
        vec![json!("B1:B1")],
        vec![("values_only", json!(values_only))],
    )));
    assert_eq!(r["rows"], 1);
    assert_eq!(r["cols"], 1);
    if !values_only {
        assert_eq!(r["formulas"][0][0], "=A1*5");
    }
    r["values"][0][0].clone()
}

#[test]
fn read_after_staged_write_drives_the_next_cell_and_a_single_undo() {
    let env = TestEnv::new("m2-bridge-read");
    env.sc("SC_AUTO_SHARE", "0");
    for values_only in [true, false] {
        let ctx = egui::Context::default();
        let mut app = source(&ctx, false);
        let baseline = (app.doc_gen, app.undo.depth(), app.wb.dirty);
        let mut bridge = WorkbookBridge::from_app(&app, &[], None).unwrap();
        stage(&mut bridge, 1, json!(12));
        // Read B1 first: reading the updated constant itself must not be needed
        // to repair the cache of B1.
        let read = read_one(&mut bridge, values_only);
        let recorded = bridge.range_reads().next().unwrap();
        stage(&mut bridge, 3, read.clone());
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(2.));
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(10.));
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Empty);
        assert_eq!((app.doc_gen, app.undo.depth(), app.wb.dirty), baseline);

        let receipt = bridge.into_patch().commit_to_app(&mut app).unwrap();
        assert!(receipt.mutated_workbook);
        assert!(!receipt.undo_ids.is_empty());
        finish_calculation(&mut app, &ctx);
        let path = env.path(&format!("read-{values_only}.xlsx"));
        xlsx::save_atomic(&path, &app.wb).unwrap();
        if values_only {
            env.retain_xlsx("902-read", &path);
        }
        let saved = xlsx::load(&path).unwrap();
        for w in [&app.wb, &saved] {
            assert_eq!(w.sheet(0).value(0, 0), Value::Number(12.));
            assert_eq!(w.sheet(0).value(0, 1), Value::Number(60.));
            assert_eq!(w.sheet(0).value(0, 2), Value::Number(60.), "read B1={read}");
            assert!(
                w.sheet(0).formula_of(0, 2).is_none(),
                "C1 was written as a constant"
            );
        }
        assert_eq!(read.as_f64(), Some(60.));
        assert_eq!(
            recorded,
            (
                0,
                (0, 1, 0, 1),
                crate::ai_agent::python_range_hash(&app.wb, 0, (0, 1, 0, 1),)
            )
        );
        assert_cache(&path, &[("A1", 12.), ("B1", 60.), ("C1", 60.)]);
        app.do_undo(false);
        finish_calculation(&mut app, &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(2.));
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(10.));
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Empty);
        assert_eq!(app.undo.depth().0, baseline.1.0);
    }
}

#[test]
fn first_staged_export_uses_current_values_with_or_without_a_mapped_formula() {
    let env = TestEnv::new("m2-bridge-export");
    env.sc("SC_AUTO_SHARE", "0");
    let app = source(&egui::Context::default(), false);
    let live = (app.doc_gen, app.undo.depth(), app.wb.dirty);
    for (label, row, values_only, converted, fx) in [
        ("values", 1, true, 0, None),
        ("missing-parent", 2, false, 1, None),
        ("mapped", 1, false, 0, Some("=A1*5")),
    ] {
        let dir = env.path(label);
        std::fs::create_dir_all(&dir).unwrap();
        // A fresh bridge per route. No preceding read and no earlier export
        // can freshen the result used by this exporter.
        let mut bridge =
            WorkbookBridge::from_app(&app, &[], Some(OutputDirSpec::new(dir.clone()))).unwrap();
        stage(&mut bridge, 1, json!(12));
        let report = unwrap_ok(bridge.handle_call(req(
            "export_filtered_xlsx",
            vec![json!("one.xlsx"), json!([row])],
            vec![
                ("header_rows", json!(0)),
                ("values_only", json!(values_only)),
            ],
        )));
        assert_eq!(report["rows"], 1);
        assert_eq!(report["formulas_as_values"], converted);
        let file = dir.join("one.xlsx");
        env.retain_xlsx(&format!("902-{label}"), &file);
        let mut saved = xlsx::load(&file).unwrap();
        let a1 = if row == 2 {
            Value::Empty
        } else {
            Value::Number(12.)
        };
        assert_eq!(saved.sheet(0).value(0, 0), a1);
        assert_eq!(saved.sheet(0).formula_of(0, 1), fx);
        assert_cache(&file, &[("B1", 60.)]);
        assert_eq!(saved.sheet(0).value(0, 1), Value::Number(60.), "{label}");
        formula::recalc_all_force(&mut saved);
        assert_eq!(saved.sheet(0).value(0, 1), Value::Number(60.), "{label}");
        drop(bridge);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(2.));
        assert_eq!((app.doc_gen, app.undo.depth(), app.wb.dirty), live);
    }
}

#[test]
fn batch_edits_reopen_the_read_barrier_and_cancellation_publishes_nothing() {
    let env = TestEnv::new("m2-bridge-revision");
    env.sc("SC_AUTO_SHARE", "0");
    let dir = env.path("out");
    std::fs::create_dir_all(&dir).unwrap();
    let cancel = SandboxCancel::new();
    let app = source(&egui::Context::default(), false);
    let mut b = WorkbookBridge::from_app(&app, &[], Some(OutputDirSpec::new(dir.clone())))
        .unwrap()
        .with_cancel(cancel.clone());
    assert_eq!(read_one(&mut b, true).as_f64(), Some(10.));
    for (n, expected) in [(12, 60.), (3, 15.)] {
        let r = unwrap_ok(b.handle_call(req(
            "wb_set_cells",
            vec![json!([{"row": 1, "col": 1, "value": n}])],
            vec![],
        )));
        assert_eq!(r["written"], 1);
        assert_eq!(read_one(&mut b, true).as_f64(), Some(expected));
        assert_eq!(read_one(&mut b, false).as_f64(), Some(expected));
    }
    stage(&mut b, 1, json!(4));
    cancel.cancel();
    unwrap_err(b.handle_call(req("wb_read_range", vec![json!("B1:B1")], vec![])));
    unwrap_err(b.handle_call(req(
        "export_filtered_xlsx",
        vec![json!("no.xlsx"), json!([1])],
        vec![],
    )));
    assert!(!dir.join("no.xlsx").exists());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(2.));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(10.));
    assert!(!app.undo.can_undo());
}

#[test]
fn manual_bridge_keeps_cached_values_and_exposes_the_updated_input() {
    let env = TestEnv::new("m2-bridge-manual");
    env.sc("SC_AUTO_SHARE", "0");
    let app = source(&egui::Context::default(), true);
    let mut bridge = WorkbookBridge::from_app(&app, &[], None).unwrap();
    stage(&mut bridge, 1, json!(12));
    let read = unwrap_ok(bridge.handle_call(req(
        "wb_read_range",
        vec![json!("A1:B1")],
        vec![("values_only", json!(true))],
    )));
    assert_eq!(read["values"][0][0].as_f64(), Some(12.));
    assert_eq!(read["values"][0][1].as_f64(), Some(10.));
    assert!(bridge.working_wb.calc_manual && app.wb.calc_manual);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(2.));
}
