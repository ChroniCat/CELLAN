use super::*;

fn new_test_app() -> (Box<SheetApp>, egui::Context) {
    let ctx = egui::Context::default();
    let app = SheetApp::new_with_context(&ctx, None);
    (app, ctx)
}

#[test]
fn filtered_delete_rows_preserves_hidden_rows_and_single_step_undo_redo() {
    let _env = crate::test_env::TestEnv::new("wave5-filtered-delete-rows");
    let (mut app, ctx) = new_test_app();
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("金额".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Number(10.0), formula: None });
        sh.set(2, 0, Cell { value: Value::Number(200.0), formula: None });
        sh.set(3, 0, Cell { value: Value::Number(30.0), formula: None });
        sh.set(4, 0, Cell { value: Value::Number(400.0), formula: None });
        sh.set(5, 0, Cell { value: Value::Number(50.0), formula: None });
        sh.set(6, 0, Cell { value: Value::Number(0.0), formula: Some("=SUM(A2:A6)".into()) });
        // Simulate AutoFilter hiding rows 2 and 4 (0-indexed: A3=200, A5=400).
        sh.hidden_rows.insert(2);
        sh.hidden_rows.insert(4);
    }
    sheetcore::formula::recalc_all(&mut app.wb);
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build_after_recalc(&app.wb).into();
    app.doc.calc.deps_built = true;
    assert_eq!(app.wb.sheet(0).value(6, 0), Value::Number(690.0));

    // Select rows 1..=5 across hidden rows 2 and 4 and invoke DeleteRows.
    app.sel = (1, 0);
    app.sel_end = (5, 16_383);
    app.ctx_menu_run(CtxAct::DeleteRows, 0, &ctx);

    // Visible rows (10, 30, 50) deleted; filtered-out hidden rows (200, 400) preserved!
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("金额".into()));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(200.0));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(400.0));
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Number(600.0));

    // Single-step Undo restores all deleted visible rows, hidden rows, and formula total!
    app.ribbon_action("Undo", &ctx);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(10.0));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(200.0));
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Number(30.0));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(400.0));
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Number(50.0));
    assert_eq!(app.wb.sheet(0).value(6, 0), Value::Number(690.0));
    assert!(app.wb.sheet(0).hidden_rows.contains(&2));
    assert!(app.wb.sheet(0).hidden_rows.contains(&4));

    // Single-step Redo re-applies the exact multi-interval visible row deletion!
    app.ribbon_action("Redo", &ctx);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(200.0));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(400.0));
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Number(600.0));

    // Also verify Ribbon "DeleteRow" when all selected rows are hidden leaves them untouched.
    app.sel = (1, 0);
    app.sel_end = (2, 0);
    app.ribbon_action("DeleteRow", &ctx);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(200.0));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(400.0));
}

#[test]
fn delete_filtered_column_rebuilds_visibility_subtotal_and_history_across_reopen() {
    let env = crate::test_env::TestEnv::new("wave5-delete-filter-column");
    for second_filter in [false, true] {
        let (mut app, ctx) = new_test_app();
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        let sh = app.wb.sheet_mut(0);
        let text = |s: &str| Cell { value: Value::text(s), formula: None };
        for (col, title) in ["Group", "Amount", "Double"].into_iter().enumerate() {
            sh.set(0, col as u32, text(title));
        }
        for (row, group, amount) in [(1, "drop", 2.), (2, "keep", 9.), (3, "keep", 5.)] {
            sh.set(row, 0, text(group));
            sh.set(row, 1, Cell { value: Value::Number(amount), formula: None });
        }
        sh.set_with_dynamic_declaration(1, 2, Cell {
            value: Value::Number(4.), formula: Some("=B2*2".into()),
        }, true);
        sh.set(5, 4, Cell { value: Value::Number(0.), formula: Some("=SUBTOTAL(9,B2:B4)".into()) });
        sh.set(7, 4, text("Manual"));
        sh.hidden_rows_user.insert(7);
        sh.layout_dirty = true;
        sh.set(8, 4, text("Notes"));
        sh.merges = vec![(8, 4, 8, 5)].into();
        sh.merges_dirty = true;
        let mut filter = sheetcore::sort_filter::Filter::new(0, 0, 3, 2);
        filter.allows.insert(0, ["keep".to_owned()].into_iter().collect());
        if second_filter {
            filter.allows.insert(1, ["2".to_owned(), "9".to_owned()].into_iter().collect());
        }
        assert_eq!(app.wb.apply_ordinary_filter(0, Some(filter)), Some(true));
        sheetcore::formula::recalc_all(&mut app.wb);
        let check = |sh: &sheetcore::Sheet, deleted: bool, phase: &str| {
            let col = u32::from(!deleted);
            let f = sh.ordinary_filter().unwrap();
            assert_eq!(f.range, (0, 0, 3, col + 1));
            assert_eq!(f.has_any_active(), !deleted || second_filter);
            assert_eq!(sh.hidden_rows.contains(&1), !deleted, "phase={phase} second={second_filter}");
            assert!(!sh.hidden_rows.contains(&2));
            assert_eq!(sh.hidden_rows.contains(&3), second_filter);
            assert!(sh.hidden_rows_user.contains(&7));
            assert!(!sh.hidden_rows_user.contains(&1));
            let subtotal = 9. + if deleted { 2. } else { 0. } + if second_filter { 0. } else { 5. };
            assert_eq!(sh.value(5, col + 3), Value::Number(subtotal), "phase={phase} second={second_filter}");
            assert_eq!(sh.value(1, col), Value::Number(2.));
            assert_eq!(sh.formula_of(1, col + 1).unwrap().trim_start_matches('='),
                if deleted { "A2*2" } else { "B2*2" });
            assert!(sh.is_declared_dynamic_formula(1, col + 1));
            assert_eq!(sh.dynamic_formula_declarations().len(), 1);
            assert!(sh.merges.contains(&(8, col + 3, 8, col + 4)));
            assert_eq!(sh.value(8, col + 3), Value::text("Notes"));
        };
        check(app.wb.sheet(0), false, "before");
        app.sel = (0, 0);
        app.sel_end = (1_048_575, 0);
        app.ctx_menu_run(CtxAct::DeleteCols, 0, &ctx);
        assert_eq!(app.undo.depth().0, 1, "{}", app.status);
        check(app.wb.sheet(0), true, "delete");
        app.ribbon_action("Undo", &ctx);
        check(app.wb.sheet(0), false, "undo");
        app.ribbon_action("Redo", &ctx);
        check(app.wb.sheet(0), true, "redo");
        let path = env.path(&format!("delete-filter-{second_filter}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        check(sheetcore::xlsx::load(&path).unwrap().sheet(0), true, "reopen");
        // The newly visible row must be eligible for the next visible-only deletion.
        app.sel = (1, 0);
        app.sel_end = (1, 16_383);
        app.ctx_menu_run(CtxAct::DeleteRows, 0, &ctx);
        assert_eq!(app.undo.depth().0, 2, "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(9.));
        assert!(app.wb.sheet(0).dynamic_formula_declarations().is_empty());
        app.ribbon_action("Undo", &ctx);
        check(app.wb.sheet(0), true, "undo row deletion");
    }
}

#[test]
fn delete_unrelated_column_preserves_advanced_filter_with_table_and_manual_hiding() {
    let env = crate::test_env::TestEnv::new("wave5-advanced-filter-delete-column");
    for with_table in [false, true] {
        let (mut app, ctx) = new_test_app();
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        let sh = app.wb.sheet_mut(0);
        let text = |s: &str| Cell { value: Value::text(s), formula: None };
        sh.set(0, 0, text("Unrelated"));
        sh.set(0, 1, text("Area"));
        sh.set(0, 2, text("Amount"));
        sh.set(0, 4, text("Area"));
        sh.set(1, 4, text("East"));
        for (row, area) in [(1, "East"), (2, "West"), (3, "West"), (4, "East")] {
            sh.set(row, 1, text(area));
            sh.set(row, 2, Cell { value: Value::Number(f64::from(row)), formula: None });
        }
        sh.set(7, 1, text("Manual"));
        sh.hidden_rows_user.insert(7);
        sh.layout_dirty = true;
        if with_table {
            // Table hides rows 1 and 3, Advanced Filter hides 2 and 3.
            let mut filter = sheetcore::sort_filter::Filter::new(0, 6, 4, 6);
            filter.allows.insert(6, ["keep".to_owned()].into_iter().collect());
            for (r, tag) in [(0, "Tag"), (1, "skip"), (2, "keep"), (3, "skip"), (4, "keep")] {
                sh.set(r, 6, text(tag));
            }
            sh.tables.push(sheetcore::table::Table {
                name: "SideTable".into(), display: "SideTable".into(),
                range: filter.range, columns: vec!["Tag".into()], column_ids: vec![1],
                header_row: true, filter: Some(Box::new(filter)), ..Default::default()
            });
            sh.tables_dirty = true;
            app.wb.refresh_table_filter_rows(0);
        }
        app.apply_adv_filter_dlg(&AdvFilterDlg {
            list_range: "B1:C5".into(), criteria_range: "E1:E2".into(), copy_to: String::new(),
            in_place: true, unique_only: false, msg: String::new(),
        }).unwrap();
        let check = |wb: &sheetcore::Workbook, deleted: bool, phase: &str| {
            let sh = wb.sheet(0);
            let col = u32::from(!deleted);
            assert_eq!(sh.value(0, col), Value::text("Area"));
            assert!(sh.ordinary_filter().is_none());
            assert_eq!(sh.hidden_rows.contains(&1), with_table);
            assert!(sh.hidden_rows.contains(&2), "phase={phase} table={with_table}");
            assert!(sh.hidden_rows.contains(&3));
            assert!(!sh.hidden_rows.contains(&4));
            assert!(sh.hidden_rows_user.contains(&7));
            assert!(wb.has_in_place_advanced_filter(0));
            if with_table {
                let tag = col + 5;
                assert!(sh.filter_for_range((0, tag, 4, tag)).unwrap().has_col(tag));
            }
        };
        check(&app.wb, false, "before");
        let depth = app.undo.depth().0;
        if with_table {
            // The current file and room formats store only the union. Removing
            // Tag would make row 1 visible but must not reveal the overlap at 3.
            let state = (app.doc_gen, app.wb.dirty, app.undo.depth());
            app.sel = (0, 6);
            app.sel_end = (1_048_575, 6);
            app.ctx_menu_run(CtxAct::DeleteCols, 0, &ctx);
            assert!(app.status.contains("高级筛选"), "{}", app.status);
            assert_eq!((app.doc_gen, app.wb.dirty, app.undo.depth()), state);
            check(&app.wb, false, "refused ambiguous deletion");
        }
        app.sel = (0, 0);
        app.sel_end = (1_048_575, 0);
        app.ctx_menu_run(CtxAct::DeleteCols, 0, &ctx);
        assert_eq!(app.undo.depth().0, depth + 1, "{}", app.status);
        check(&app.wb, true, "delete");
        app.ribbon_action("Undo", &ctx);
        check(&app.wb, false, "undo");
        app.ribbon_action("Redo", &ctx);
        check(&app.wb, true, "redo");
        let path = env.path(&format!("advanced-filter-{with_table}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        check(&sheetcore::xlsx::load(&path).unwrap(), true, "reopen");
        app.sel = (0, 0);
        app.sel_end = (1_048_575, 0);
        app.ctx_menu_run(CtxAct::InsertCols, 0, &ctx);
        assert_eq!(app.undo.depth().0, depth + 2, "{}", app.status);
        check(&app.wb, false, "insert");
        app.ribbon_action("Undo", &ctx);
        check(&app.wb, true, "undo insert");
    }
}

#[test]
fn status_zoom_buttons_and_slider_share_the_full_sheet_range() {
    use egui::accesskit::{Action, ActionData, ActionRequest, Role};
    let _env = crate::test_env::TestEnv::new("status-zoom-range");
    let (mut app, ctx) = new_test_app();
    app.new_document();
    app.set_zoom(3.0);
    ctx.enable_accesskit();
    let draw = |app: &mut SheetApp, events| {
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 690.0))),
            events, ..Default::default()
        };
        let mut frame = eframe::Frame::_new_kittest();
        ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame))
    };
    let tree = draw(&mut app, vec![]).platform_output.accesskit_update.unwrap();
    let (plus, _) = tree.nodes.iter().find(|(_, n)| n.role() == Role::Button && n.label() == Some("放大")).unwrap();
    let (slider, node) = tree.nodes.iter().find(|(_, n)| n.role() == Role::Slider && n.label() == Some("工作表缩放百分比")).unwrap();
    assert_eq!((node.min_numeric_value(), node.max_numeric_value()), (Some(10.0), Some(400.0)));
    let action = |target, action, data| egui::Event::AccessKitActionRequest(ActionRequest { target, action, data });
    let _ = draw(&mut app, vec![action(*plus, Action::Click, None)]);
    assert!((app.doc.view.zoom - 3.1).abs() < 0.001);
    for percent in [10.0, 100.0, 400.0] {
        let _ = draw(&mut app, vec![action(*slider, Action::SetValue, Some(ActionData::NumericValue(percent)))]);
        assert!((f64::from(app.doc.view.zoom) * 100.0 - percent).abs() < 0.001);
    }
}

#[test]
fn interactive_zoom_preserves_egui_zoom_factor_and_quantizes_font_debounce() {
    let _env = crate::test_env::TestEnv::new("wave5-interactive-zoom");
    let (mut app, ctx) = new_test_app();
    assert!((ctx.zoom_factor() - 1.0).abs() < 1e-6);

    app.set_zoom_interactive(1.37, &ctx);
    assert!((app.doc.view.zoom - 1.37).abs() < 1e-4);
    assert!(
        (ctx.zoom_factor() - 1.0).abs() < 1e-6,
        "interactive zoom must never mutate global egui::Context::zoom_factor"
    );
    let (quantized, debouncing) = app.caches.normal_page_breaks.effective_font_zoom(app.doc.view.zoom);
    assert!(debouncing);
    assert!((quantized - 1.35).abs() < 1e-4);
}

#[test]
fn autofit_formatted_numeric_and_date_matches_exact_and_supports_undo() {
    let _env = crate::test_env::TestEnv::new("wave5-autofit-formatted");
    let (mut app, ctx) = new_test_app();
    let fmt_currency = {
        let mut st = sheetcore::style::CellStyle::default();
        st.format = "#,##0.00".into();
        app.wb.styles.intern(st) as u16
    };
    let fmt_date = {
        let mut st = sheetcore::style::CellStyle::default();
        st.format = "yyyy-mm-dd".into();
        app.wb.styles.intern(st) as u16
    };
    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..500u32 {
            let v = if r == 250 {
                -12_345_678.99
            } else if r == 100 {
                999.999
            } else {
                (r as f64) * 13.45
            };
            sh.set(r, 0, Cell { value: Value::Number(v), formula: None });
            sh.set_style(r, 0, fmt_currency);
            sh.set(r, 1, Cell { value: Value::Number(45_658.0 + (r % 30) as f64), formula: None });
            sh.set_style(r, 1, fmt_date);
        }
    }
    let orig_w0 = app.wb.sheet(0).cols.size(0);
    let orig_w1 = app.wb.sheet(0).cols.size(1);

    let expected_w0 = sheetcore::display::excel_autofit_chars_wrapped_at_size_font(
        "-12,345,678.99",
        false,
        0,
        false,
        11.0,
        "等线",
    ) * 8.0
        + 5.0;
    let expected_w1 = sheetcore::display::excel_autofit_chars_wrapped_at_size_font(
        "2025-01-01",
        false,
        0,
        false,
        11.0,
        "等线",
    ) * 8.0
        + 5.0;

    app.sel = (0, 0);
    app.sel_end = (1_048_575, 1);
    app.autofit_sel_cols(&ctx);

    assert!((app.wb.sheet(0).cols.size(0) - expected_w0).abs() < 1e-3);
    assert!((app.wb.sheet(0).cols.size(1) - expected_w1).abs() < 1e-3);

    // Single-step Undo & Redo on multi-column AutoFit
    app.ribbon_action("Undo", &ctx);
    assert!((app.wb.sheet(0).cols.size(0) - orig_w0).abs() < 1e-3);
    assert!((app.wb.sheet(0).cols.size(1) - orig_w1).abs() < 1e-3);
    app.ribbon_action("Redo", &ctx);
    assert!((app.wb.sheet(0).cols.size(0) - expected_w0).abs() < 1e-3);
    assert!((app.wb.sheet(0).cols.size(1) - expected_w1).abs() < 1e-3);
}

#[test]
fn clipboard_sequence_guard_and_spill_footprint_guard() {
    let _env = crate::test_env::TestEnv::new("wave5-clip-seq-spill-guard");
    let (mut app, ctx) = new_test_app();
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(42.0), formula: None });
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_copy(false, &ctx);
    assert!(app.clipboard.clip.is_some());
    assert!(app.clipboard.clip_copied_at.is_some());

    app.clipboard.clip_seq = Some(777);
    assert!(!app.clipboard_seq_changed_now(Some(777)));
    assert!(app.clipboard_seq_changed_now(Some(778)));
    #[cfg(windows)]
    {
        let _ = unsafe { GetClipboardSequenceNumber() };
    }

    // Spill footprint guard: Sheet2 has a dynamic spill, Sheet1 has a spill at Z1:Z3 (col 25).
    app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
    app.wb.sheets[1]
        .spill_shapes
        .insert(sheetcore::model::CellRef::new(0, 0), (5, 1));
    app.wb.sheets[0]
        .spill_shapes
        .insert(sheetcore::model::CellRef::new(0, 25), (3, 1));

    let disjoint_keys: Vec<(usize, u32, u32)> = (0..2_500u32).map(|r| (0, r, 0)).collect();
    assert!(!bulk_edit_touches_spill_or_array_footprint(&app.wb, &disjoint_keys));

    let overlapping_keys = vec![(0, 2, 25)];
    assert!(bulk_edit_touches_spill_or_array_footprint(&app.wb, &overlapping_keys));
}

#[test]
fn quadrant_batch_recorder_coalesces_primary_and_prunes_distant_rows() {
    let _env = crate::test_env::TestEnv::new("wave5-quadrant-batch-cache");
    let quad = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(800.0, 600.0));
    let mut rec = grid_render_cache::BatchRecorder::default();
    for i in 0..20 {
        rec.push_quadrant(
            quad,
            quad,
            egui::Shape::rect_filled(
                Rect::from_min_size(egui::pos2(i as f32 * 10.0, 0.0), Vec2::splat(8.0)),
                0.0,
                Color32::BLACK,
            ),
        );
        let cell_clip = Rect::from_min_size(egui::pos2(i as f32 * 10.0, 20.0), Vec2::splat(8.0));
        rec.push_quadrant(
            quad,
            cell_clip,
            egui::Shape::rect_filled(cell_clip, 0.0, Color32::RED),
        );
    }
    assert_eq!(rec.primary.as_ref().map(|(_, s)| s.len()), Some(20));
    assert_eq!(rec.batches.len(), 20);

    let mut grid = grid_render_cache::RetainedGridCache::default();
    let dummy = grid_render_cache::PreparedCell {
        width_bits: 0,
        height_bits: 0,
        verified_rev: 0,
        style_id: 0,
        cf_overlay: None,
        cell_snap: None,
        has_link: false,
        has_rich: false,
        depends_on_row_neighbors: false,
        bg_fill: None,
        pattern: None,
        cf_bar: None,
        diagonal: None,
        borders: [sheetcore::style::Border::default(); 4],
        accounting_line: None,
        cf_icon: None,
        spark_idx: None,
        has_cell_image: false,
        text: grid_render_cache::PreparedText::Empty,
    };
    for r in 0..25_000u32 {
        grid.cells.insert((r, 0), dummy.clone());
    }
    grid.prune_distant_rows(10_000, 10_040, 2);
    assert!(grid.cells.contains_key(&(0, 0)), "frozen row preserved");
    assert!(grid.cells.contains_key(&(10_020, 0)), "viewport row preserved");
    assert!(!grid.cells.contains_key(&(500, 0)), "distant row evicted");
}

#[test]
fn byte_ref_spans_and_cow_fill_up_undo() {
    let _env = crate::test_env::TestEnv::new("wave5-ref-spans-cow-fill");
    let f = "='汇总表 2026'!$B$2:D10 + B2 + '汇总表 2026'!$B$2:D10";
    let spans = ref_spans(f);
    assert_eq!(spans.len(), 3);
    assert_eq!(spans[0].2, 0);
    assert_eq!(spans[1].2, 1);
    assert_eq!(spans[2].2, 0, "duplicate reference reuses palette slot");
    assert_eq!(
        parse_local_ref_token("'汇总表 2026'!$B$2:D10", "汇总表 2026"),
        Some((1, 1, 9, 3))
    );
    assert_eq!(parse_local_ref_token("OtherSheet!A1", "汇总表 2026"), None);

    let (mut app, ctx) = new_test_app();
    // Fill Up across 5,000 rows (> COW_BATCH_THRESHOLD) and verify single-step Undo.
    app.wb.sheet_mut(0).set(4_999, 0, Cell { value: Value::Number(88.0), formula: None });
    app.sel = (0, 0);
    app.sel_end = (4_999, 0);
    app.fill_up();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(88.0));
    assert_eq!(app.wb.sheet(0).value(2_500, 0), Value::Number(88.0));

    app.ribbon_action("Undo", &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(4_999, 0), Value::Number(88.0));
}

#[test]
fn pending_dep_updates_defer_without_cloning_deps_and_flush_in_place() {
    let _env = crate::test_env::TestEnv::new("pending-dep-updates-no-clone");
    let (mut app, _ctx) = new_test_app();
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    app.wb.sheet_mut(0).set(
        1,
        0,
        Cell {
            value: Value::Number(10.0),
            formula: Some("=A1".into()),
        },
    );
    app.doc.calc.deps = sheetcore::formula::deps::Deps::build(&app.wb).into();
    app.doc.calc.deps_built = true;

    // Simulate a background recalc worker holding an Arc reference to `Deps`.
    let held_worker_ref = std::sync::Arc::clone(&app.doc.calc.deps);
    assert_eq!(std::sync::Arc::strong_count(&app.doc.calc.deps), 2);

    // Edit B1 to depend on A1 + A2 while the worker still holds `held_worker_ref`.
    app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(5.0), formula: None });
    app.wb.sheet_mut(0).set(
        1,
        0,
        Cell {
            value: Value::Number(0.0),
            formula: Some("=A1+B1".into()),
        },
    );
    app.update_dependency((0, 1, 0));

    // Must NOT have cloned `Deps` synchronously on the UI thread!
    assert!(
        std::sync::Arc::ptr_eq(&held_worker_ref, &app.doc.calc.deps),
        "update_dependency must queue instead of calling Arc::make_mut while strong_count > 1"
    );
    assert!(app.doc.calc.pending_dep_updates.contains(&(0, 1, 0)));
    assert!(!app.flush_pending_dep_updates(), "cannot flush while worker holds Arc");

    // Once the worker finishes and drops its Arc, flush applies the queued dep update in-place.
    drop(held_worker_ref);
    assert!(app.flush_pending_dep_updates());
    assert!(app.doc.calc.pending_dep_updates.is_empty());

    // Now mutating B1 (0, 1) must propagate through the updated `Deps` to A2 (1, 0).
    app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(25.0), formula: None });
    sheetcore::formula::recalc_dirty(&mut app.wb, &app.doc.calc.deps, &[(0, 0, 1)]);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(35.0));
}

#[test]
fn open_aux_side_channel_verifies_audit_without_blocking_loaded() {
    let env = crate::test_env::TestEnv::new("open-aux-side-channel-audit");
    let path = env.path("audited.xlsx");
    let (mut app, _ctx) = new_test_app();
    app.opt_in_audit_for_current_workbook(false);
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(42.0), formula: None });
    app.wb.dirty = true;
    app.wb.path = Some(path.clone());
    app.save(false);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while app.has_pending_save() && std::time::Instant::now() < deadline {
        app.poll_save();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!app.has_pending_save());
    assert!(app.doc.audit.audit_state.verification.is_some(), "save worker must precompute audit verification");

    // Reopen in a fresh app and confirm `open_aux_rx` completes verification cleanly.
    let (mut reader, _ctx2) = new_test_app();
    reader.open_path_plain(path.clone());
    assert!(reader.tasks.open_aux_rx.is_some(), "open must wire parallel open_aux_rx side channel");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while (reader.tasks.open_rx.is_some() || reader.tasks.open_aux_rx.is_some())
        && std::time::Instant::now() < deadline
    {
        reader.poll_open();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(reader.tasks.open_rx.is_none());
    assert!(reader.tasks.open_aux_rx.is_none());
    assert_eq!(reader.wb.sheet(0).value(0, 0), Value::Number(42.0));
    assert!(
        reader.doc.audit.audit_state.verification.is_some(),
        "parallel open_aux_rx must deliver audit verification"
    );
}

#[test]
fn audit_store_and_recent_concurrent_io_is_serialized_without_corruption() {
    let env = crate::test_env::TestEnv::new("concurrent-audit-store-and-recent");
    let mut handles = Vec::new();
    for idx in 0..8usize {
        let p = env.path(&format!("doc_{idx}.xlsx"));
        std::fs::write(&p, b"placeholder").unwrap();
        handles.push(std::thread::spawn(move || {
            let kp = crate::audit_store::load_or_create_device_keypair().unwrap();
            let mut wb = Workbook::new_blank();
            wb.sheets[0].set(
                0,
                0,
                Cell {
                    value: Value::Number(idx as f64),
                    formula: None,
                },
            );
            let who = crate::audit_store::current_author("tester", &kp);
            let log = sheetcore::audit::AuditLog::enable(&wb, who, &kp, 1_700_000_000_000 + idx as u64).unwrap();
            wb.audit.log = Some(std::sync::Arc::new(log.clone()));
            crate::audit_store::record_verified_watermark(Some(&p), &log);
            let ver = crate::audit_store::verify_workbook_full(Some(&p), &wb, Some(&kp.pubkey_hex));
            assert!(ver.is_some());
            crate::recent::touch(&p);
            kp.pubkey_hex
        }));
    }
    let pubkeys: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for pk in &pubkeys {
        assert_eq!(pk, &pubkeys[0], "all concurrent threads must load the exact same device keypair");
    }
    let recents = crate::recent::load();
    assert_eq!(recents.len(), 8, "concurrent recent::touch must not lose any entry");
}

#[test]
fn open_deps_ready_rejects_untracked_mutation_or_invariant_change() {
    let _env = crate::test_env::TestEnv::new("open-deps-ready-invariants");
    let (mut app, _ctx) = new_test_app();
    // Seed >1,200 cells so `ensure_deps_ready_or_bg` stays in the async open-worker path.
    for r in 0..1_300u32 {
        app.wb.sheet_mut(0).set(r, 2, Cell { value: Value::Number(r as f64), formula: None });
    }
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(1.0), formula: None });
    app.wb.sheet_mut(0).set(
        1,
        0,
        Cell {
            value: Value::Number(1.0),
            formula: Some("=A1".into()),
        },
    );
    let (tx, rx) = std::sync::mpsc::channel();
    app.tasks.open_rx = Some(rx);
    app.tasks.open_recalc_revs = app.wb.sheets.iter().map(|s| s.cell_revision()).collect();
    app.tasks.open_tracked_revs = app.tasks.open_recalc_revs.clone();
    app.tasks.open_baseline_fp = Some(document_tasks::OpenBaselineFingerprint::capture(&app.wb));
    app.doc.calc.deps_built = false;

    // Tracked edit via `fast_recalc_cells`, followed by an untracked defined-name mutation!
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(2.0), formula: None });
    app.doc_gen += 1;
    app.fast_recalc_cells(&[(0, 0, 0)]);
    assert!(!app.doc.calc.deps_built, "open worker must own first deps build on large workbook");
    assert!(!app.doc.calc.open_edited_keys_overflow);

    // Mutate `wb.names` without bumping `open_edited_keys_overflow` — baseline fingerprint must reject stale Deps!
    app.wb.names.push(("Rate".into(), None, "10".into()));
    let loaded_deps = sheetcore::formula::deps::Deps::build(&app.wb);
    tx.send(OpenMsg::DepsReady(Box::new(loaded_deps), Vec::new())).unwrap();
    app.poll_open();
    assert!(!app.doc.calc.deps_built, "stale DepsReady must be rejected when wb.names changed during open");
    assert!(app.tasks.needs_full, "rejected DepsReady must schedule full background recalc");
}

#[test]
fn open_recalced_rejects_invariant_change_and_park_invalidates_tracked_revs() {
    let _env = crate::test_env::TestEnv::new("open-recalced-invariants-and-park");
    // Part A: `OpenMsg::Recalced` must reject stale results when `wb.names` changed
    // with `doc_gen != 0` even though `cell_revision()` is unchanged.
    let (mut app, _ctx) = new_test_app();
    app.wb.names.push(("Rate".into(), None, "10".into()));
    app.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(10.0),
            formula: Some("=Rate".into()),
        },
    );
    let stale_wb = app.wb.clone();
    let stale_deps = sheetcore::formula::deps::Deps::build(&stale_wb);
    let (tx, rx) = std::sync::mpsc::channel();
    app.tasks.open_rx = Some(rx);
    app.tasks.open_recalc_revs = app.wb.sheets.iter().map(|s| s.cell_revision()).collect();
    app.tasks.open_tracked_revs = app.tasks.open_recalc_revs.clone();
    app.tasks.open_baseline_fp = Some(document_tasks::OpenBaselineFingerprint::capture(&app.wb));
    app.doc.calc.deps_built = false;

    // Change `wb.names` and bump `doc_gen` without bumping sheet `cell_revision()`.
    app.wb.names[0].2 = "20".into();
    app.doc_gen = app.doc_gen.wrapping_add(1).max(1);
    tx.send(OpenMsg::Recalced(Box::new(stale_wb), Box::new(stale_deps))).unwrap();
    app.poll_open();
    assert!(
        !app.doc.calc.deps_built && app.tasks.needs_full,
        "OpenMsg::Recalced must reject stale snapshot when invariants changed"
    );

    // Part B: Editing during open then parking/restoring the tab clears `open_edited_keys`;
    // `park_active` must also clear `open_tracked_revs` / `open_baseline_fp` so a subsequent
    // `OpenMsg::DepsReady` cannot mistake the forgotten pre-park edit for a clean baseline.
    let (mut app2, _ctx2) = new_test_app();
    for r in 0..1_300u32 {
        app2.wb.sheet_mut(0).set(r, 2, Cell { value: Value::Number(r as f64), formula: None });
    }
    app2.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(1.0), formula: None });
    app2.wb.sheet_mut(0).set(
        1,
        0,
        Cell {
            value: Value::Number(1.0),
            formula: Some("=A1".into()),
        },
    );
    let loaded_deps = sheetcore::formula::deps::Deps::build(&app2.wb);
    let (tx2, rx2) = std::sync::mpsc::channel();
    app2.tasks.open_rx = Some(rx2);
    app2.tasks.open_recalc_revs = app2.wb.sheets.iter().map(|s| s.cell_revision()).collect();
    app2.tasks.open_tracked_revs = app2.tasks.open_recalc_revs.clone();
    app2.tasks.open_baseline_fp = Some(document_tasks::OpenBaselineFingerprint::capture(&app2.wb));
    app2.doc.calc.deps_built = false;

    app2.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(2.0), formula: None });
    app2.doc_gen += 1;
    app2.fast_recalc_cells(&[(0, 0, 0)]);
    assert!(!app2.doc.calc.open_edited_keys.is_empty());

    app2.workspace.has_open_workbook = true;
    app2.open_in_new_tab(std::path::PathBuf::new());
    app2.switch_tab(0);
    assert!(
        app2.tasks.open_tracked_revs.is_empty() && app2.tasks.open_baseline_fp.is_none(),
        "park_active must invalidate open tracking when dropping non-empty open_edited_keys"
    );
    tx2.send(OpenMsg::DepsReady(Box::new(loaded_deps), Vec::new())).unwrap();
    app2.poll_open();
    assert!(
        !app2.doc.calc.deps_built && app2.tasks.needs_full,
        "restored tab must reject stale DepsReady after pre-park edits were cleared"
    );
}

#[test]
fn filter_visibility_change_flushes_pending_dep_updates_and_partial_adopt_respects_manual_calc() {
    let _env = crate::test_env::TestEnv::new("filter-flush-and-manual-partial-adopt");
    // Part A: `recalc_after_filter_visibility_change` must flush `pending_dep_updates`
    // before querying `visibility_seeds`.
    let (mut app, _ctx) = new_test_app();
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    app.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(20.0), formula: None });
    app.set_deps(sheetcore::formula::deps::Deps::build(&app.wb).into());
    app.doc.calc.deps_built = true;

    let held = std::sync::Arc::clone(&app.doc.calc.deps);
    app.wb.sheet_mut(0).set(
        0,
        1,
        Cell {
            value: Value::Number(30.0),
            formula: Some("=SUBTOTAL(109,A1:A2)".into()),
        },
    );
    app.update_dependency((0, 0, 1));
    assert!(!app.doc.calc.pending_dep_updates.is_empty(), "SUBTOTAL dep update should be queued while Arc<Deps> is held");
    drop(held);

    app.wb.sheet_mut(0).hidden_rows.insert(1);
    app.recalc_after_filter_visibility_change(0);
    assert!(app.doc.calc.pending_dep_updates.is_empty(), "filter visibility change must flush pending_dep_updates");
    assert_eq!(
        app.wb.sheet(0).value(0, 1),
        Value::Number(10.0),
        "SUBTOTAL must recalculate after flushing pending dep update"
    );

    // Part B: `PartialUntaintedAdopted` in `poll_silent_recalc` must NOT auto-recalculate
    // when the user toggled manual calculation mode while `bg_recalc_rx` was in flight.
    let (mut app2, _ctx2) = new_test_app();
    app2.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(1.0), formula: None });
    app2.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(0.0), formula: Some("=A1*10".into()) });
    app2.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(5.0), formula: None });
    app2.wb.sheet_mut(0).set(1, 1, Cell { value: Value::Number(50.0), formula: Some("=B1*10".into()) });
    app2.set_deps(sheetcore::formula::deps::Deps::build(&app2.wb).into());
    app2.doc.calc.deps_built = true;

    let base_revs: Vec<u64> = app2.wb.sheets.iter().map(|s| s.cell_revision()).collect();
    let mut bg_wb = app2.wb.clone();
    sheetcore::formula::recalc_all(&mut bg_wb);

    // Concurrent edit to B1 while BG recalc was running, with manual calculation enabled
    // (matching snapshot `calc_manual` so `apply_with_deps_and_edits` returns `PartialUntaintedAdopted`).
    app2.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(7.0), formula: None });
    app2.doc.calc.bg_recalc_concurrent_edits.push((0, 0, 1));
    app2.doc.calc.manual_calc = true;

    let (tx, rx) = std::sync::mpsc::channel();
    app2.doc.calc.bg_recalc_rx = Some(rx);
    tx.send((
        app2.doc_uid,
        app2.workspace.wb_epoch,
        app2.doc_gen,
        CalculatedSnapshot {
            revisions: base_revs,
            workbook: Box::new(bg_wb),
        },
        None,
    ))
    .unwrap();

    app2.poll_silent_recalc();
    assert_eq!(app2.wb.sheet(0).value(1, 0), Value::Number(10.0), "untainted A2 adopts BG value");
    assert_eq!(
        app2.wb.sheet(0).value(1, 1),
        Value::Number(50.0),
        "manual mode must NOT auto-recalculate concurrently edited B2"
    );
    assert!(app2.wb.calc_pending, "manual mode must mark pending calculation");
    assert!(app2.doc.calc.bg_recalc_rx.is_none(), "manual mode must NOT spawn follow-up BG recalc");
}

#[test]
fn fresh_deps_for_worker_returns_none_when_pending_dep_updates_blocked() {
    let _env = crate::test_env::TestEnv::new("fresh-deps-for-worker");
    let (mut app, _ctx) = new_test_app();
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(1.0), formula: None });
    app.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(1.0), formula: Some("=A1".into()) });
    app.set_deps(sheetcore::formula::deps::Deps::build(&app.wb).into());
    app.doc.calc.deps_built = true;

    let held = std::sync::Arc::clone(&app.doc.calc.deps);
    app.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(0.0), formula: Some("=A1+B1".into()) });
    app.update_dependency((0, 1, 0));
    assert!(app.fresh_deps_for_worker().is_none(), "save/AI must never receive stale Deps while updates are queued");
    drop(held);
    assert!(app.fresh_deps_for_worker().is_some(), "once worker drops Arc<Deps>, flush succeeds and returns fresh Deps");
}

#[test]
fn paste_sparse_xmlss_values_only_preserves_target_styles_merges_and_strips_formulas() {
    let _env = crate::test_env::TestEnv::new("wave5-sparse-xmlss-values-only");
    let (mut app, ctx) = new_test_app();
    let target_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        fill: Some([220, 240, 255]),
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Number(999.0), formula: None });
        sh.set_style(0, 0, target_sid);
        sh.set_style(0, 1, target_sid);
        sh.merges.push((0, 0, 0, 1));
    }

    let xml = concat!(
        r#"<?xml version="1.0"?><Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet" "#,
        r#"xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">"#,
        r#"<Styles><Style ss:ID="s1"><Font ss:Bold="1" ss:Italic="1"/>"#,
        r##"<Interior ss:Color="#FF0000" ss:Pattern="Solid"/></Style></Styles>"##,
        r#"<Worksheet ss:Name="Sheet1"><Table ss:ExpandedColumnCount="3" ss:ExpandedRowCount="2">"#,
        r#"<Row><Cell ss:StyleID="s1" ss:MergeAcross="2" ss:Formula="=RC[2]*10"><Data ss:Type="Number">420</Data></Cell></Row>"#,
        r#"<Row><Cell ss:Index="3" ss:StyleID="s1"><Data ss:Type="Number">42</Data></Cell></Row>"#,
        r#"</Table></Worksheet></Workbook>"#,
    );
    let sparse = sheetcore::clipboard_xmlss::parse_sparse_ext(xml, true)
        .expect("sparse values_only parse");
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    assert!(app.paste_sparse_xmlss_ext(&sparse, true));

    let sh = app.wb.sheet(0);
    let a1 = sh.get(0, 0).expect("A1 pasted");
    assert_eq!(a1.value, Value::Number(420.0));
    assert!(a1.formula.is_none(), "values_only must strip formula");
    assert_eq!(sh.value(1, 2), Value::Number(42.0));
    assert_eq!(sh.style_of(0, 0), target_sid, "existing target style preserved");
    assert_eq!(sh.merges.as_slice(), &[(0, 0, 0, 1)], "existing target merge preserved");

    app.ribbon_action("Undo", &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(999.0));
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Empty);
    assert_eq!(app.wb.sheet(0).style_of(0, 0), target_sid);
}

#[cfg(any(feature = "wgpu", all(feature = "glow", windows)))]
static CLEARTYPE_GPU_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(feature = "wgpu")]
#[test]
fn wgpu_cleartype_dual_source_pipeline_and_render_smoke() {
    let _serial = CLEARTYPE_GPU_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    struct ThreadWaker(std::thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }
    fn block_on<F: Future>(fut: F) -> F::Output {
        let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        let mut fut = Box::pin(fut);
        loop {
            match Pin::as_mut(&mut fut).poll(&mut cx) {
                Poll::Ready(v) => return v,
                Poll::Pending => std::thread::park(),
            }
        }
    }

    struct ResetClearTypeGuard;
    impl Drop for ResetClearTypeGuard {
        fn drop(&mut self) {
            egui::epaint::text::set_cleartype_state(false, 1.8, 0.5);
        }
    }
    let _guard = ResetClearTypeGuard;

    let instance = eframe::wgpu::Instance::new(&eframe::wgpu::InstanceDescriptor {
        backends: eframe::wgpu::Backends::all(),
        ..Default::default()
    });
    let all_adapters = instance.enumerate_adapters(eframe::wgpu::Backends::all());
    for a in &all_adapters {
        let info = a.get_info();
        eprintln!(
            "[wgpu-cleartype-test] enum adapter={:?} backend={:?} type={:?} dual_source={}",
            info.name,
            info.backend,
            info.device_type,
            a.features()
                .contains(eframe::wgpu::Features::DUAL_SOURCE_BLENDING)
        );
    }
    let adapter = all_adapters
        .into_iter()
        .find(|a| {
            a.features()
                .contains(eframe::wgpu::Features::DUAL_SOURCE_BLENDING)
        })
        .or_else(|| {
            block_on(instance.request_adapter(&eframe::wgpu::RequestAdapterOptions {
                power_preference: eframe::wgpu::PowerPreference::default(),
                compatible_surface: None,
                force_fallback_adapter: false,
            }))
        })
        .or_else(|| {
            block_on(instance.request_adapter(&eframe::wgpu::RequestAdapterOptions {
                power_preference: eframe::wgpu::PowerPreference::default(),
                compatible_surface: None,
                force_fallback_adapter: true,
            }))
        });
    let Some(adapter) = adapter else {
        panic!("expected at least one wgpu adapter for ClearType pipeline verification");
    };
    let info = adapter.get_info();
    eprintln!(
        "[wgpu-cleartype-test] adapter={:?} backend={:?} dual_source={}",
        info.name,
        info.backend,
        adapter
            .features()
            .contains(eframe::wgpu::Features::DUAL_SOURCE_BLENDING)
    );

    // 1. Device WITHOUT DUAL_SOURCE_BLENDING cleanly reports unsupported and builds standard pipeline.
    {
        let (device, _queue) = block_on(adapter.request_device(
            &eframe::wgpu::DeviceDescriptor {
                label: Some("cleartype_fallback_device"),
                required_features: eframe::wgpu::Features::empty(),
                required_limits: adapter.limits(),
                memory_hints: Default::default(),
            },
            None,
        ))
        .expect("create device without dual-source blending");
        let _renderer = eframe::egui_wgpu::Renderer::new(
            &device,
            eframe::wgpu::TextureFormat::Bgra8Unorm,
            None,
            1,
            false,
        );
        assert!(
            !egui::epaint::text::dual_source_blending_supported(),
            "fallback device without DUAL_SOURCE_BLENDING must report unsupported"
        );
    }

    // 2. Device WITH DUAL_SOURCE_BLENDING compiles both gamma & linear ClearType WGSL shaders
    //    and blends an asymmetric RGB subpixel mask independently per channel.
    if !adapter
        .features()
        .contains(eframe::wgpu::Features::DUAL_SOURCE_BLENDING)
    {
        return;
    }
    let (device, queue) = block_on(adapter.request_device(
        &eframe::wgpu::DeviceDescriptor {
            label: Some("cleartype_dual_source_device"),
            required_features: eframe::wgpu::Features::DUAL_SOURCE_BLENDING,
            required_limits: adapter.limits(),
            memory_hints: Default::default(),
        },
        None,
    ))
    .expect("create device with DUAL_SOURCE_BLENDING");

    // Verify linear (sRGB) framebuffer pipeline compiles cleanly too.
    let _linear_renderer = eframe::egui_wgpu::Renderer::new(
        &device,
        eframe::wgpu::TextureFormat::Bgra8UnormSrgb,
        None,
        1,
        false,
    );
    assert!(egui::epaint::text::dual_source_blending_supported());

    // Now render with the preferred non-sRGB gamma framebuffer format.
    let mut renderer = eframe::egui_wgpu::Renderer::new(
        &device,
        eframe::wgpu::TextureFormat::Bgra8Unorm,
        None,
        1,
        false,
    );
    assert!(egui::epaint::text::dual_source_blending_supported());

    // Font atlas (Managed(0)): texel (0,0) = solid white, texel (1,0) = subpixel RGB (255, 128, 0)
    let atlas = egui::ColorImage {
        size: [2, 1],
        pixels: vec![
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 255),
            egui::Color32::from_rgba_unmultiplied(255, 128, 0, 255),
        ],
    };
    let delta = egui::epaint::ImageDelta::full(
        egui::ImageData::Color(Arc::new(atlas)),
        egui::TextureOptions::NEAREST,
    );
    renderer.update_texture(&device, &queue, egui::TextureId::Managed(0), &delta);
    egui::epaint::text::set_cleartype_state(true, 1.8, 0.5);

    let quad = |x0: f32, x1: f32, u: f32, color: egui::Color32| {
        let uv = egui::pos2(u, 0.5);
        let mut m = egui::Mesh::with_texture(egui::TextureId::Managed(0));
        m.vertices = vec![
            egui::epaint::Vertex { pos: egui::pos2(x0, 0.0), uv, color },
            egui::epaint::Vertex { pos: egui::pos2(x1, 0.0), uv, color },
            egui::epaint::Vertex { pos: egui::pos2(x1, 4.0), uv, color },
            egui::epaint::Vertex { pos: egui::pos2(x0, 4.0), uv, color },
        ];
        m.indices = vec![0, 1, 2, 0, 2, 3];
        egui::ClippedPrimitive {
            clip_rect: egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(8.0, 4.0)),
            primitive: egui::epaint::Primitive::Mesh(m),
        }
    };
    // Left half (x 0..4): black text with subpixel mask (255,128,0) on white bg.
    // Right half (x 4..8): solid red-orange semi-transparent shape (tex=white).
    let jobs = vec![
        quad(0.0, 4.0, 0.75, egui::Color32::from_rgba_premultiplied(0, 0, 0, 255)),
        quad(4.0, 8.0, 0.25, egui::Color32::from_rgba_premultiplied(128, 64, 0, 128)),
    ];
    let screen = eframe::egui_wgpu::ScreenDescriptor {
        size_in_pixels: [8, 4],
        pixels_per_point: 1.0,
    };

    let target = device.create_texture(&eframe::wgpu::TextureDescriptor {
        label: Some("cleartype_test_target"),
        size: eframe::wgpu::Extent3d {
            width: 8,
            height: 4,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: eframe::wgpu::TextureDimension::D2,
        format: eframe::wgpu::TextureFormat::Bgra8Unorm,
        usage: eframe::wgpu::TextureUsages::RENDER_ATTACHMENT
            | eframe::wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&eframe::wgpu::TextureViewDescriptor::default());
    let readback = device.create_buffer(&eframe::wgpu::BufferDescriptor {
        label: Some("cleartype_test_readback"),
        size: 256 * 4,
        usage: eframe::wgpu::BufferUsages::COPY_DST | eframe::wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let mut encoder =
        device.create_command_encoder(&eframe::wgpu::CommandEncoderDescriptor::default());
    let _ = renderer.update_buffers(&device, &queue, &mut encoder, &jobs, &screen);
    {
        let rpass = encoder.begin_render_pass(&eframe::wgpu::RenderPassDescriptor {
            label: Some("cleartype_test_pass"),
            color_attachments: &[Some(eframe::wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: eframe::wgpu::Operations {
                    load: eframe::wgpu::LoadOp::Clear(eframe::wgpu::Color::WHITE),
                    store: eframe::wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        let mut rpass = rpass.forget_lifetime();
        renderer.render(&mut rpass, &jobs, &screen);
    }
    encoder.copy_texture_to_buffer(
        eframe::wgpu::TexelCopyTextureInfo {
            texture: &target,
            mip_level: 0,
            origin: eframe::wgpu::Origin3d::ZERO,
            aspect: eframe::wgpu::TextureAspect::All,
        },
        eframe::wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: eframe::wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(256),
                rows_per_image: Some(4),
            },
        },
        eframe::wgpu::Extent3d {
            width: 8,
            height: 4,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(Some(encoder.finish()));

    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(eframe::wgpu::MapMode::Read, move |res| {
        let _ = tx.send(res);
    });
    device.poll(eframe::wgpu::Maintain::Wait);
    rx.recv().unwrap().expect("map readback buffer");
    let data = slice.get_mapped_range();

    // Bgra8Unorm layout: [B, G, R, A] at row 1, col 1 (subpixel glyph) and row 1, col 5 (solid shape).
    let row1 = 256usize;
    let sub_b = data[row1 + 4];
    let sub_g = data[row1 + 5];
    let sub_r = data[row1 + 6];
    let solid_b = data[row1 + 5 * 4];
    let solid_g = data[row1 + 5 * 4 + 1];
    let solid_r = data[row1 + 5 * 4 + 2];
    eprintln!(
        "[wgpu-cleartype-test] subpixel_rgb=({sub_r},{sub_g},{sub_b}) solid_rgb=({solid_r},{solid_g},{solid_b})"
    );
    assert!(sub_r <= 2, "full red subpixel mask must ink red channel to ~0, got {sub_r}");
    assert!(
        (148..=164).contains(&sub_g),
        "half green subpixel mask with linear-light gamma must blend to ~156, got {sub_g}"
    );
    assert!(sub_b >= 253, "zero blue subpixel mask must leave white bg untouched, got {sub_b}");

    // Premultiplied (128, 64, 0, a=128/255) over white (255,255,255):
    // R ≈ 128 + 127 = 255, G ≈ 64 + 127 = 191, B ≈ 0 + 127 = 127
    assert!(solid_r >= 250, "solid semi-transparent R mismatch: {solid_r}");
    assert!((186..=196).contains(&solid_g), "solid semi-transparent G mismatch: {solid_g}");
    assert!((123..=132).contains(&solid_b), "solid semi-transparent B mismatch: {solid_b}");
}

#[cfg(all(feature = "glow", windows))]
#[test]
fn glow_cleartype_dual_source_pipeline_and_render_smoke() {
    let _serial = CLEARTYPE_GPU_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    use eframe::glow::HasContext as _;
    use std::ffi::CString;
    use std::sync::Arc;
    use windows_sys::Win32::Graphics::Gdi::{GetDC, ReleaseDC};
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WS_POPUP,
    };

    #[repr(C)]
    struct PixelFormatDescriptor {
        n_size: u16,
        n_version: u16,
        dw_flags: u32,
        i_pixel_type: u8,
        c_color_bits: u8,
        c_red_bits: u8,
        c_red_shift: u8,
        c_green_bits: u8,
        c_green_shift: u8,
        c_blue_bits: u8,
        c_blue_shift: u8,
        c_alpha_bits: u8,
        c_alpha_shift: u8,
        c_accum_bits: u8,
        c_accum_red_bits: u8,
        c_accum_green_bits: u8,
        c_accum_blue_bits: u8,
        c_accum_alpha_bits: u8,
        c_depth_bits: u8,
        c_stencil_bits: u8,
        c_aux_buffers: u8,
        i_layer_type: u8,
        b_reserved: u8,
        dw_layer_mask: u32,
        dw_visible_mask: u32,
        dw_damage_mask: u32,
    }
    const PFD_DRAW_TO_WINDOW: u32 = 0x0000_0004;
    const PFD_SUPPORT_OPENGL: u32 = 0x0000_0020;
    const PFD_TYPE_RGBA: u8 = 0;

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn ChoosePixelFormat(
            hdc: *mut std::ffi::c_void,
            ppfd: *const PixelFormatDescriptor,
        ) -> i32;
        fn SetPixelFormat(
            hdc: *mut std::ffi::c_void,
            format: i32,
            ppfd: *const PixelFormatDescriptor,
        ) -> i32;
    }
    #[link(name = "opengl32")]
    unsafe extern "system" {
        fn wglCreateContext(hdc: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        fn wglMakeCurrent(
            hdc: *mut std::ffi::c_void,
            hglrc: *mut std::ffi::c_void,
        ) -> i32;
        fn wglDeleteContext(hglrc: *mut std::ffi::c_void) -> i32;
        fn wglGetProcAddress(name: *const u8) -> *const std::ffi::c_void;
    }

    struct ResetClearTypeGuard;
    impl Drop for ResetClearTypeGuard {
        fn drop(&mut self) {
            egui::epaint::text::set_cleartype_state(false, 1.8, 0.5);
        }
    }
    let _guard = ResetClearTypeGuard;

    unsafe {
        let class_name: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let title: Vec<u16> = "cellan_gl_ct\0".encode_utf16().collect();
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            16,
            16,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        assert!(!hwnd.is_null(), "CreateWindowExW failed");
        let hdc = GetDC(hwnd);
        assert!(!hdc.is_null(), "GetDC failed");

        let mut pfd: PixelFormatDescriptor = std::mem::zeroed();
        pfd.n_size = std::mem::size_of::<PixelFormatDescriptor>() as u16;
        assert_eq!(pfd.n_size, 40);
        pfd.n_version = 1;
        pfd.dw_flags = PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL;
        pfd.i_pixel_type = PFD_TYPE_RGBA;
        pfd.c_color_bits = 32;
        pfd.c_alpha_bits = 8;
        let pf = ChoosePixelFormat(hdc, &pfd);
        assert!(pf != 0 && SetPixelFormat(hdc, pf, &pfd) != 0, "SetPixelFormat failed");

        let hglrc = wglCreateContext(hdc);
        assert!(!hglrc.is_null(), "wglCreateContext failed");
        assert!(wglMakeCurrent(hdc, hglrc) != 0, "wglMakeCurrent failed");

        let opengl32 = LoadLibraryA(c"opengl32.dll".as_ptr().cast());
        let gl = Arc::new(eframe::glow::Context::from_loader_function(|name| {
            let Ok(cstr) = CString::new(name) else {
                return std::ptr::null();
            };
            let p = wglGetProcAddress(cstr.as_ptr().cast());
            if !p.is_null() {
                return p;
            }
            if !opengl32.is_null() {
                if let Some(f) = GetProcAddress(opengl32, cstr.as_ptr().cast()) {
                    return f as *const std::ffi::c_void;
                }
            }
            std::ptr::null()
        }));

        let ver = gl.version();
        let renderer_str = gl.get_parameter_string(eframe::glow::RENDERER);
        eprintln!(
            "[glow-cleartype-test] gl={}.{} renderer={:?}",
            ver.major, ver.minor, renderer_str
        );

        let mut painter =
            eframe::egui_glow::Painter::new(gl.clone(), "", None, false)
                .expect("create egui_glow::Painter");
        let supported = egui::epaint::text::dual_source_blending_supported();
        eprintln!("[glow-cleartype-test] dual_source_supported={supported}");

        if ver.major > 3 || (ver.major == 3 && ver.minor >= 3) {
            assert!(
                supported,
                "OpenGL {}.{} must compile and enable ClearType dual-source program",
                ver.major, ver.minor
            );

            // Offscreen 8x4 RGBA8 FBO
            let fbo = gl.create_framebuffer().unwrap();
            let tex = gl.create_texture().unwrap();
            gl.bind_texture(eframe::glow::TEXTURE_2D, Some(tex));
            gl.tex_image_2d(
                eframe::glow::TEXTURE_2D,
                0,
                eframe::glow::RGBA8 as i32,
                8,
                4,
                0,
                eframe::glow::RGBA,
                eframe::glow::UNSIGNED_BYTE,
                eframe::glow::PixelUnpackData::Slice(None),
            );
            gl.bind_framebuffer(eframe::glow::FRAMEBUFFER, Some(fbo));
            gl.framebuffer_texture_2d(
                eframe::glow::FRAMEBUFFER,
                eframe::glow::COLOR_ATTACHMENT0,
                eframe::glow::TEXTURE_2D,
                Some(tex),
                0,
            );
            assert_eq!(
                gl.check_framebuffer_status(eframe::glow::FRAMEBUFFER),
                eframe::glow::FRAMEBUFFER_COMPLETE
            );

            painter.clear([8, 4], [1.0, 1.0, 1.0, 1.0]);

            let atlas = egui::ColorImage {
                size: [2, 1],
                pixels: vec![
                    egui::Color32::from_rgba_unmultiplied(255, 255, 255, 255),
                    egui::Color32::from_rgba_unmultiplied(255, 128, 0, 255),
                ],
            };
            let mut textures_delta = egui::TexturesDelta::default();
            textures_delta.set.push((
                egui::TextureId::Managed(0),
                egui::epaint::ImageDelta::full(
                    egui::ImageData::Color(Arc::new(atlas)),
                    egui::TextureOptions::NEAREST,
                ),
            ));
            egui::epaint::text::set_cleartype_state(true, 1.8, 0.5);

            let quad = |x0: f32, x1: f32, u: f32, color: egui::Color32| {
                let uv = egui::pos2(u, 0.5);
                let mut m = egui::Mesh::with_texture(egui::TextureId::Managed(0));
                m.vertices = vec![
                    egui::epaint::Vertex { pos: egui::pos2(x0, 0.0), uv, color },
                    egui::epaint::Vertex { pos: egui::pos2(x1, 0.0), uv, color },
                    egui::epaint::Vertex { pos: egui::pos2(x1, 4.0), uv, color },
                    egui::epaint::Vertex { pos: egui::pos2(x0, 4.0), uv, color },
                ];
                m.indices = vec![0, 1, 2, 0, 2, 3];
                egui::ClippedPrimitive {
                    clip_rect: egui::Rect::from_min_max(
                        egui::pos2(0.0, 0.0),
                        egui::pos2(8.0, 4.0),
                    ),
                    primitive: egui::epaint::Primitive::Mesh(m),
                }
            };
            let jobs = vec![
                quad(0.0, 4.0, 0.75, egui::Color32::from_rgba_premultiplied(0, 0, 0, 255)),
                quad(
                    4.0,
                    8.0,
                    0.25,
                    egui::Color32::from_rgba_premultiplied(128, 64, 0, 128),
                ),
            ];

            painter.paint_and_update_textures([8, 4], 1.0, &jobs, &textures_delta);
            assert_eq!(gl.get_error(), eframe::glow::NO_ERROR, "GL error after ClearType draw");

            let img = painter.read_screen_rgba([8, 4]);
            let sub = img.pixels[8 + 1];
            let solid = img.pixels[8 + 5];
            eprintln!(
                "[glow-cleartype-test] subpixel_rgb=({},{},{}) solid_rgb=({},{},{})",
                sub.r(),
                sub.g(),
                sub.b(),
                solid.r(),
                solid.g(),
                solid.b(),
            );
            assert!(sub.r() <= 2, "GL full red subpixel mismatch: {}", sub.r());
            assert!(
                (148..=164).contains(&sub.g()),
                "GL half green subpixel mismatch: {}",
                sub.g()
            );
            assert!(sub.b() >= 253, "GL zero blue subpixel mismatch: {}", sub.b());
            assert!(solid.r() >= 250, "GL solid R mismatch: {}", solid.r());
            assert!((186..=196).contains(&solid.g()), "GL solid G mismatch: {}", solid.g());
            assert!((123..=132).contains(&solid.b()), "GL solid B mismatch: {}", solid.b());

            gl.bind_framebuffer(eframe::glow::FRAMEBUFFER, None);
            gl.delete_framebuffer(fbo);
            gl.delete_texture(tex);
        }

        painter.destroy();
        assert_eq!(gl.get_error(), eframe::glow::NO_ERROR, "GL error after Painter::destroy");
        wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
        wglDeleteContext(hglrc);
        ReleaseDC(hwnd, hdc);
        DestroyWindow(hwnd);
    }
}

#[test]
fn sidebar_slots_allow_only_ai_plus_one_other_sidebar() {
    use crate::app_state::RightSidebarSlot;
    let _env = crate::test_env::TestEnv::new("wave5-sidebar-slots");
    let (mut app, _ctx) = new_test_app();
    // 打开 AI + 批注：允许双开
    app.ai.open = true;
    app.open_non_ai_sidebar(RightSidebarSlot::Comments);
    assert!(app.enforce_sidebar_slots(), "AI + 批注应视为双开");
    assert!(app.ai.open);
    assert!(app.is_non_ai_sidebar_open(RightSidebarSlot::Comments));

    // 再打开文件树：批注应自动被 Preempted 关闭，仅保留 AI + 文件树
    app.open_non_ai_sidebar(RightSidebarSlot::Files);
    assert!(app.enforce_sidebar_slots());
    assert!(app.ai.open);
    assert!(app.is_non_ai_sidebar_open(RightSidebarSlot::Files));
    assert!(
        !app.is_non_ai_sidebar_open(RightSidebarSlot::Comments),
        "打开第二个非 AI 侧边栏时旧侧边栏应关闭"
    );

    // 再打开本地版本历史：文件树应自动关闭，仅保留 AI + 版本历史
    app.open_non_ai_sidebar(RightSidebarSlot::VersionHistory);
    assert!(app.enforce_sidebar_slots());
    assert!(app.ai.open);
    assert!(app.is_non_ai_sidebar_open(RightSidebarSlot::VersionHistory));
    assert!(!app.is_non_ai_sidebar_open(RightSidebarSlot::Files));

    // 再打开恢复面板：版本历史应关闭
    app.open_non_ai_sidebar(RightSidebarSlot::Recovery);
    assert!(app.enforce_sidebar_slots());
    assert!(app.ai.open);
    assert!(app.is_non_ai_sidebar_open(RightSidebarSlot::Recovery));
    assert!(!app.is_non_ai_sidebar_open(RightSidebarSlot::VersionHistory));

    // 关闭 AI 时只剩单个非 AI 侧边栏，返回 false（非双开）
    app.ai.open = false;
    assert!(!app.enforce_sidebar_slots());
    assert!(app.is_non_ai_sidebar_open(RightSidebarSlot::Recovery));
}

// Same overlap as delete_unrelated_column_preserves_advanced_filter_with_table_and_manual_hiding.
// A and G must both survive if G cannot move. H is the success sentinel after deleting A and G.
#[test]
fn m204_columns_preflight_each_step_before_any_unrelated_delete() {
    use sheetcore::{sync::MAX_ROWS, xlsx};
    let env = crate::test_env::TestEnv::new("m204-delete-cols");
    env.sc("SC_AUTO_SHARE", "0");
    for blocked in [false, true] {
        for reverse in [false, true] {
            let (mut a, ctx) = new_test_app();
            a.workspace.show_start = false;
            a.workspace.has_open_workbook = true;
            a.app.autosave = false;
            a.doc.collab.auto_share = false;
            let sh = crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0);
            let t = |v: &str| Cell {
                value: Value::text(v),
                formula: None,
            };
            for (c, v) in [
                (0, "Unrelated"),
                (1, "Area"),
                (2, "Amount"),
                (4, "Area"),
                (7, "Keep"),
            ] {
                sh.set(0, c, t(v));
            }
            sh.set(1, 4, t("East"));
            for (r, area) in [(1, "East"), (2, "West"), (3, "West"), (4, "East")] {
                sh.set(r, 1, t(area));
                sh.set(
                    r,
                    2,
                    Cell {
                        value: Value::Number(f64::from(r)),
                        formula: None,
                    },
                );
            }
            sh.hidden_rows_user.insert(7);
            sh.layout_dirty = true;
            for (r, tag) in [
                (0, "Tag"),
                (1, "skip"),
                (2, "keep"),
                (3, "skip"),
                (4, "keep"),
            ] {
                sh.set(r, 6, t(tag));
            }
            if blocked {
                let mut filter = sheetcore::sort_filter::Filter::new(0, 6, 4, 6);
                filter
                    .allows
                    .insert(6, ["keep".to_owned()].into_iter().collect());
                sh.tables.push(sheetcore::table::Table {
                    name: "SideTable".into(),
                    display: "SideTable".into(),
                    range: filter.range,
                    columns: vec!["Tag".into()],
                    column_ids: vec![1],
                    header_row: true,
                    filter: Some(Box::new(filter)),
                    ..Default::default()
                });
                sh.tables_dirty = true;
                a.wb.refresh_table_filter_rows(0);
            }
            a.apply_adv_filter_dlg(&AdvFilterDlg {
                list_range: "B1:C5".into(),
                criteria_range: "E1:E2".into(),
                copy_to: String::new(),
                in_place: true,
                unique_only: false,
                msg: String::new(),
            })
            .unwrap();
            let check = |w: &sheetcore::Workbook, deleted: bool| {
                let s = w.sheet(0);
                if !deleted {
                    assert_eq!(s.value(0, 0), Value::text("Unrelated"));
                    assert_eq!(s.value(0, 6), Value::text("Tag"));
                }
                assert_eq!(s.value(0, u32::from(!deleted)), Value::text("Area"));
                assert_eq!(s.value(0, if deleted { 5 } else { 7 }), Value::text("Keep"));
                assert_eq!(s.hidden_rows.contains(&1), blocked);
                assert!(s.hidden_rows.contains(&2) && s.hidden_rows.contains(&3));
                assert!(s.hidden_rows_user.contains(&7));
                assert!(w.has_in_place_advanced_filter(0));
                if blocked {
                    assert!(s.filter_for_range((0, 6, 4, 6)).unwrap().has_col(6));
                }
            };
            check(&a.wb, false);
            let initial = (a.doc_gen, a.wb.dirty, a.undo.depth());
            let (active, extra) = if reverse { (6, 0) } else { (0, 6) };
            a.sel = (0, active);
            a.sel_end = (MAX_ROWS - 1, active);
            a.doc.view.extra_sel = vec![(0, extra, MAX_ROWS - 1, extra)];
            a.doc.view.bump_extra_sel_rev();
            assert_eq!(a.sel_rects().len(), 2);
            a.ctx_menu_run(CtxAct::DeleteCols, 0, &ctx);
            if blocked {
                assert_eq!(
                    (a.doc_gen, a.wb.dirty, a.undo.depth()),
                    initial,
                    "{}",
                    a.status
                );
                assert!(
                    a.status.contains("筛选") || a.status.to_lowercase().contains("filter"),
                    "{}",
                    a.status
                );
            } else {
                assert_eq!(a.undo.depth(), (initial.2.0 + 1, 0), "{}", a.status);
                check(&a.wb, true);
                a.do_undo(false);
                check(&a.wb, false);
                a.do_undo(true);
            }
            check(&a.wb, !blocked);
            let dest = env.path(&format!("delete-{blocked}-{reverse}.xlsx"));
            xlsx::save_atomic(&dest, &a.wb).unwrap();
            env.retain_xlsx(
                &format!("04-{}", dest.file_stem().unwrap().to_str().unwrap()),
                &dest,
            );
            check(&xlsx::load(&dest).unwrap(), !blocked);
        }
    }
}
