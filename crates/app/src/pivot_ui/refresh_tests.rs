use super::*;
use crate::test_env::TestEnv;

fn number(value: f64) -> Cell {
    Cell {
        value: Value::Number(value),
        formula: None,
    }
}

fn text(value: &str) -> Cell {
    Cell {
        value: Value::Text(value.into()),
        formula: None,
    }
}

fn formula(expression: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(expression.into()),
    }
}

fn report_app(auto_refresh: bool) -> SheetApp {
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.show_start = false;
    app.has_open_workbook = true;
    let data = &mut app.wb.sheets[0];
    data.name = "Data".into();
    data.set(0, 0, text("Region"));
    data.set(0, 1, text("Amount"));
    data.set(1, 0, text("North"));
    data.set(1, 1, number(100.));
    let source_id = data.identity;
    app.wb.sheets.push(Sheet::new("Report"));
    let spec = PivotSpec2 {
        source: (0, 0, 1, 1),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![ValueField {
            col: 1,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: vec![],
        layout: Default::default(),
    };
    let mut pivot = PivotTableModel::new(
        "Sales".into(),
        "Data".into(),
        Some(source_id),
        1,
        (0, 0),
        spec,
    );
    pivot.options.auto_refresh = auto_refresh;
    pivot.options.auto_expand_source = true;
    let id = pivot.id;
    app.wb.pivots.push(pivot);
    app.sheet_idx = 1;
    app.recompute_pivot_by_id(id, "initialize pivot", false);
    assert_eq!(app.wb.pivots[0].rect, (0, 0, 2, 1));
    app
}

fn save_and_reopen(app: &mut SheetApp) -> sheetcore::Workbook {
    let path = app.wb.path.clone().unwrap();
    app.save(false);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while app.has_pending_save() && std::time::Instant::now() < deadline {
        app.poll_pivot_model_bg();
        app.poll_save();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!app.has_pending_save(), "{}", app.status);
    sheetcore::xlsx::load(&path).unwrap()
}

#[test]
fn pivot_refresh_expansion_preserves_adjacent_formula_after_save() {
    let env = TestEnv::new("pivot-refresh-collision");
    let mut app = report_app(true);
    app.wb.sheet_mut(1).set(3, 1, formula("=12345+1"));
    app.recalc_all_and_deps_adaptive();
    app.wb.path = Some(env.path("report.xlsx"));
    let depth = app.undo.depth();
    app.wb.sheet_mut(0).set(2, 0, text("South"));
    app.wb.sheet_mut(0).set(2, 1, number(50.));
    app.tick_pivot_auto_refresh();
    assert!(app.status.contains("覆盖"), "{}", app.status);
    assert_eq!(app.wb.pivots[0].rect, (0, 0, 2, 1));
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 1, 1));
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(100.));
    assert_eq!(app.undo.depth(), depth);
    let saved = save_and_reopen(&mut app);
    assert_eq!(
        saved
            .sheet(1)
            .formula_of(3, 1)
            .unwrap()
            .trim_start_matches('='),
        "12345+1"
    );
    assert_eq!(saved.sheet(1).value(3, 1), Value::Number(12346.));
    assert_eq!(saved.sheet(0).value(2, 1), Value::Number(50.));

    // Clearing the obstruction allows the same source revision to be refreshed manually.
    app.wb.sheet_mut(1).remove(3, 1);
    app.refresh_pivots_modern(false);
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(150.));
    let refreshed = save_and_reopen(&mut app);
    assert_eq!(refreshed.sheet(1).value(3, 1), Value::Number(150.));
    assert!(refreshed.sheet(1).formula_of(3, 1).is_none());
}

#[test]
fn pivot_refresh_updates_getpivotdata_and_downstream_through_save() {
    let env = TestEnv::new("pivot-refresh-formula");
    for auto in [false, true] {
        let mut app = report_app(auto);
        app.wb
            .sheet_mut(1)
            .set(0, 4, formula(r#"=GETPIVOTDATA("Amount",$A$1)"#));
        app.wb.sheet_mut(1).set(1, 4, formula("=E1*2"));
        app.wb.sheet_mut(1).set(2, 4, formula("=B3"));
        app.recalc_all_and_deps_adaptive();
        assert_eq!(app.wb.sheet(1).value(0, 4), Value::Number(100.));
        // A full calculation initially records only the evaluated formula values.
        // Run two edits so the second one must use populated dynamic watches.
        for amount in [200., 300.] {
            app.wb.sheet_mut(0).set(1, 1, number(amount));
            app.fast_recalc_cells(&[(0, 1, 1)]);
            if auto {
                app.tick_pivot_auto_refresh();
            } else {
                app.refresh_pivots_modern(false);
            }
            assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(amount));
            assert_eq!(app.wb.sheet(1).value(0, 4), Value::Number(amount));
            assert_eq!(app.wb.sheet(1).value(1, 4), Value::Number(amount * 2.));
            assert_eq!(app.wb.sheet(1).value(2, 4), Value::Number(amount));
        }
        app.wb.path = Some(env.path(if auto { "auto.xlsx" } else { "manual.xlsx" }));
        let saved = save_and_reopen(&mut app);
        assert_eq!(saved.sheet(1).value(0, 4), Value::Number(300.));
        assert_eq!(saved.sheet(1).value(1, 4), Value::Number(600.));
        assert_eq!(saved.sheet(1).value(2, 4), Value::Number(300.));
        for (row, expression) in [
            (0, r#"GETPIVOTDATA("Amount",$A$1)"#),
            (1, "E1*2"),
            (2, "B3"),
        ] {
            assert_eq!(
                saved
                    .sheet(1)
                    .formula_of(row, 4)
                    .unwrap()
                    .trim_start_matches('='),
                expression
            );
        }
    }
}

#[test]
fn pivot_wizard_rejects_existing_formulas_and_overlapping_source() {
    let _env = TestEnv::new("pivot-wizard-overlap");
    let mut app = report_app(false);
    app.sheet_idx = 0;
    app.wb.sheet_mut(0).set(0, 3, formula("=12345+1"));
    // Both a computed report and an empty placeholder need a free destination.
    for (dest, blank) in [("D1", false), ("D1", true), ("A1", true)] {
        app.open_pivot_create_wizard(Some((0, 0, 1, 1)));
        let mut wizard = app.pivot_ui.create_wizard.take().unwrap();
        wizard.dest_new_sheet = false;
        wizard.dest_cell_text = dest.into();
        if blank {
            wizard.selected_preset = None;
        } else {
            wizard.selected_preset = Some(0);
        }
        app.create_pivot_from_wizard(wizard);
        assert!(app.status.contains("覆盖"), "{}", app.status);
        assert_eq!(app.wb.pivots.len(), 1);
        assert_eq!(app.wb.sheet(0).formula_of(0, 3), Some("=12345+1"));
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(100.));
    }
}

#[test]
fn pivot_refresh_recomputes_stale_background_geometry_and_source_values() {
    let _env = TestEnv::new("pivot-late-result");
    for change_anchor in [false, true] {
        let mut app = report_app(false);
        app.wb.sheet_mut(0).set(2, 0, text("South"));
        app.wb.sheet_mut(0).set(2, 1, number(50.));
        let mut snapshot = app.wb.pivots[0].clone();
        snapshot.spec.source.2 = 2;
        let result = BgModelPivotDone {
            doc_uid: app.doc_uid,
            coord_epoch: app.wb.coord_epoch(),
            source_id: app.wb.sheets[0].identity,
            target_id: app.wb.sheets[1].identity,
            pivot_id: snapshot.id,
            source_rev: app.wb.sheet(0).cell_revision(),
            source_rect: snapshot.spec.source,
            computed: compute_table(app.wb.sheet(0), &snapshot),
            label: "refresh".into(),
            record_undo: true,
            pivots_before: app.wb.pivots.clone(),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        app.pivot_ui.bg_rx = Some(rx);
        tx.send(result).unwrap();
        if change_anchor {
            let p = &mut app.wb.pivots[0];
            p.anchor = (5, 2);
            p.rect = (5, 2, 7, 3);
            app.wb.sheet_mut(1).set(8, 3, formula("=12345+1"));
            app.poll_pivot_model_bg();
            assert!(app.status.contains("覆盖"), "{}", app.status);
            assert_eq!(app.wb.sheet(1).formula_of(8, 3), Some("=12345+1"));
        } else {
            app.wb.sheet_mut(0).set(2, 1, number(80.));
            app.poll_pivot_model_bg();
            assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(180.));
        }
    }
}

#[test]
fn pivot_refresh_resolves_new_item_outside_previously_watched_output() {
    let _env = TestEnv::new("pivot-refresh-new-item");
    let mut app = report_app(false);
    app.wb.pivots[0].options.row_grand_totals = false;
    app.refresh_pivots_modern(false);
    app.wb.sheet_mut(1).set(
        0,
        4,
        formula(r#"=GETPIVOTDATA("Amount",$A$1,"Region","South")"#),
    );
    app.recalc_all_and_deps_adaptive();
    app.fast_recalc_cells(&[(1, 0, 4)]);
    assert_eq!(
        app.wb.sheet(1).value(0, 4),
        Value::Error(sheetcore::formula::ErrKind::Ref)
    );
    app.wb.sheet_mut(0).set(2, 0, text("South"));
    app.wb.sheet_mut(0).set(2, 1, number(50.));
    app.refresh_pivots_modern(false);
    assert_eq!(app.wb.sheet(1).value(0, 4), Value::Number(50.));
}

#[test]
fn pivot_batch_refresh_all_large_reports_save_and_history() {
    let env = TestEnv::new("large-pivot-batch");
    let ctx = egui::Context::default();
    for auto in [false, true] {
        let mut app = report_app(auto);
        let mut second = app.wb.pivots[0].clone();
        second.id = next_pivot_id();
        second.name = "Department".into();
        second.anchor = (0, 3);
        second.rect = (0, 3, 0, 3);
        let id = second.id;
        app.wb.pivots.push(second);
        app.recompute_pivot_by_id(id, "initialize", false);
        for row in 2..=8001 {
            app.wb.sheet_mut(0).set(row, 0, text("North"));
            app.wb.sheet_mut(0).set(row, 1, number(1.));
        }
        app.wb.sheet_mut(0).set(1, 1, number(300.));
        let depth = app.undo.depth();
        if auto { app.tick_pivot_auto_refresh(); }
        else { app.refresh_pivots_modern(true); }
        assert!(app.pivot_ui.bg_rx.is_some());
        // Saving immediately must wait for both independent workers to finish.
        app.wb.path = Some(env.path(if auto { "auto.xlsx" } else { "manual.xlsx" }));
        let saved = save_and_reopen(&mut app);
        assert_eq!(saved.sheet(1).value(2, 1), Value::Number(8300.));
        assert_eq!(saved.sheet(1).value(2, 4), Value::Number(8300.));
        assert!(saved.pivots.iter().all(|p| p.spec.source.2 == 8001));
        if auto {
            assert_eq!(app.undo.depth(), depth);
        } else {
            for (action, first, second) in [("Undo", 8300., 100.), ("Undo", 100., 100.),
                ("Redo", 8300., 100.), ("Redo", 8300., 8300.)] {
                app.ribbon_action(action, &ctx);
                assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(first));
                assert_eq!(app.wb.sheet(1).value(2, 4), Value::Number(second));
                assert_eq!(app.wb.pivots[0].spec.source.2, if first == 100. { 1 } else { 8001 });
                assert_eq!(app.wb.pivots[1].spec.source.2, if second == 100. { 1 } else { 8001 });
            }
        }
    }
}
