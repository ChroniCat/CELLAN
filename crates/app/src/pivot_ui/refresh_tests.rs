use super::*;
use super::wps_interact::PivotCellContext;
use crate::test_env::TestEnv;

#[test]
fn pivot_design_refresh_move_delete_and_undo_keep_generated_merges_with_the_report() {
    let _env = TestEnv::new("pivot-design-merge-history");
    let mut app = report_app(false);
    let src = &mut app.wb.sheets[0];
    src.set(0, 2, text("City"));
    src.set(1, 2, text("A"));
    src.set(2, 0, text("North"));
    src.set(2, 1, number(50.));
    src.set(2, 2, text("B"));
    let p = &mut app.wb.pivots[0];
    let id = p.id;
    p.spec.rows.push(AxisField::plain(2));
    p.spec.source = (0, 0, 2, 2);
    p.options.report_layout = ReportLayout::Tabular;
    p.options.merge_labels = true;
    p.ensure_ext_synced();
    app.recompute_pivot_by_id(id, "refresh design", false);
    let original: Vec<_> = app.wb.pivots[0].last_meta.label_merge_ranges().collect();
    assert!(original.contains(&(1, 0, 2, 0)));
    assert!(original.iter().all(|r| app.wb.sheet(1).merges.contains(r)));
    app.wb.sheets[1].merge_range(15, 7, 16, 7);
    app.recompute_pivot_by_id(id, "refresh same layout", false);
    app.sel = (0,0);
    app.sel_end = app.sel;
    app.run_pivot_command("PivotMove");
    let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
    wiz.dest_new_sheet = true;
    app.try_create_pivot_from_plan(&wiz,None).unwrap();
    assert_eq!(app.wb.pivots[0].target_sheet, 2);
    assert_eq!(app.wb.sheet(1).merges.as_ref(), &[(15,7,16,7)]);
    assert!(app.wb.sheet(2).merges.contains(&(3,0,4,0)));
    assert!(app.apply_undo(false));
    assert!(original.iter().all(|r| app.wb.sheet(1).merges.contains(r)));
    app.delete_pivot_by_id(id);
    assert!(app.wb.pivots.is_empty());
    assert_eq!(app.wb.sheet(1).merges.as_ref(), &[(15,7,16,7)]);
    assert!(app.apply_undo(false));
    assert!(original.iter().all(|r| app.wb.sheet(1).merges.contains(r)));
}

pub(super) fn number(value: f64) -> Cell {
    Cell {
        value: Value::Number(value),
        formula: None,
    }
}

pub(super) fn text(value: &str) -> Cell {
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

pub(super) fn report_app(auto_refresh: bool) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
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

#[test]
fn pivot_chart_commands_resolve_bound_report_and_reject_stale_targets() {
    use crate::app_state::CanvasFocus;
    let _env = TestEnv::new("pivot-chart-command-target");
    let ctx = egui::Context::default();
    let mut app = report_app(false);
    app.wb.sheets[0].set(2, 0, text("South"));
    app.wb.sheets[0].set(2, 1, number(50.));
    app.wb.pivots[0].spec.source = (0, 0, 2, 1);
    let second = PivotTableModel::new(
        "Other".into(), "Data".into(), Some(app.wb.sheet(0).identity),
        1, (10, 0), app.wb.pivots[0].spec.clone(),
    );
    app.wb.pivots.push(second);
    for i in 0..2 {
        let p = &mut app.wb.pivots[i];
        p.ensure_ext_synced();
        p.options.row_ext[0].hidden_items = vec!["South".into()];
        let id = p.id;
        assert!(app.recompute_pivot_by_id_checked(id, "initialize", false));
    }
    app.sel = (1, 0);
    app.sel_end = app.sel;
    assert!(app.run_pivot_command("PivotChart"));
    let source = app.wb.sheet(1).charts[0].pivot_source.clone();
    assert_eq!(app.find_pivot_for_chart_source(&source), Some(0));
    app.clear_canvas_focus();
    app.sel = (11, 0);
    app.sel_end = app.sel;
    app.on_pivot_cell_clicked();
    assert_eq!(app.active_pivot_index(), Some(1));
    app.set_canvas_focus(CanvasFocus::Chart(0));
    app.sync_pivot_sidebar_selection();
    assert_eq!(app.active_pivot_index(), Some(0));
    assert!(crate::ribbon::ui::context_tab_visible(&app, "TabSetPivotAnalyze"));
    assert!(!app.ctl_state("PivotDrillDown").enabled);
    app.wb.sheets[0].set(1, 1, number(200.));
    app.ribbon_action("PivotRefresh", &ctx);
    assert_eq!(app.wb.sheet(1).value(1, 1), Value::Number(200.));
    assert_eq!(app.wb.sheet(1).value(11, 1), Value::Number(100.));
    app.ribbon_action("PivotClearFilters", &ctx);
    assert!(app.wb.pivots[0].options.row_ext[0].hidden_items.is_empty());
    assert_eq!(app.wb.pivots[1].options.row_ext[0].hidden_items, ["South"]);
    app.ribbon_action("PivotToggleFieldHeaders", &ctx);
    assert!(!app.wb.pivots[0].options.show_headers);
    assert!(app.wb.pivots[1].options.show_headers);

    // Selecting the chart's report must also discard an old navigation
    // rectangle that contains the report, plus any disjoint selections.
    app.interaction.nav_rect = Some((0, 0, 20, 8));
    app.doc.view.extra_sel.push((23, 1, 24, 1));
    let rev = app.doc.view.extra_sel_rev;
    app.ribbon_action("PivotSelectReport", &ctx);
    assert_eq!(app.sel_rects(), [app.wb.pivots[0].rect]);
    assert_ne!(app.doc.view.extra_sel_rev, rev);
    assert_eq!(app.canvas_focus(), &CanvasFocus::Grid);
    app.set_canvas_focus(CanvasFocus::Chart(0));
    let history = app.undo.depth();
    assert_eq!(app.find_pivot_for_chart_source("[0]Report!Sales"), Some(0));
    // A local PivotChart may retain its original name after Save As.
    app.wb.path = Some("Renamed.xlsx".into());
    app.wb.links.push(sheetcore::xlinks::ExternalBook {
        index: 1, target: "Other.xlsx".into(), ..Default::default()
    });
    assert_eq!(app.find_pivot_for_chart_source("'[Local Report.xlsx]Report'!Sales"), Some(0));
    for broken in ["", "[]Report!Missing", "[]Missing!Sales", "[1]Report!Sales", "[Other.xlsx]Report!Sales"] {
        app.wb.sheets[1].charts[0].pivot_source = broken.into();
        assert!(!crate::ribbon::ui::context_tab_visible(&app, "TabSetPivotAnalyze"));
        assert!(!app.ctl_state("PivotDelete").enabled);
        for action in ["PivotClearFilters", "PivotRefresh", "PivotDelete"] {
            app.ribbon_action(action, &ctx);
        }
        assert_eq!(app.wb.pivots.len(), 2);
        assert_eq!(app.undo.depth(), history);
    }
    // A linked chart on another sheet may refresh its report, but operations
    // requiring the report view must first switch to that sheet.
    let mut chart = app.wb.sheets[1].charts.remove(0);
    chart.pivot_source = source;
    app.wb.sheets[0].charts.push(chart);
    assert!(app.switch_sheet_view(0));
    app.set_canvas_focus(CanvasFocus::Chart(0));
    app.wb.sheets[0].set(1, 1, number(300.));
    app.ribbon_action("PivotRefresh", &ctx);
    assert_eq!(app.wb.sheet(1).value(1, 1), Value::Number(300.));
    assert!(!app.ctl_state("PivotDelete").enabled);
    app.ribbon_action("PivotDelete", &ctx);
    assert_eq!(app.wb.pivots.len(), 2);
    app.ribbon_action("PivotSelectReport", &ctx);
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.canvas_focus(), &CanvasFocus::Grid);
    assert_eq!(app.sel_rect(), app.wb.pivots[0].rect);
}

#[test]
fn pivot_hide_last_member_rejection_preserves_model_and_history() {
    let _env = TestEnv::new("pivot-hide-last");
    let mut app = report_app(false);
    app.wb.pivots[0].ensure_ext_synced();
    app.sel = (1, 0);
    app.sel_end = app.sel;
    app.on_pivot_cell_clicked();
    let before = app.wb.pivots[0].options.clone();
    let state = (app.undo.depth(), app.doc_gen, app.wb.dirty);
    app.pivot_filter_keep_or_hide_selected(false);
    assert!(app.status.contains("无法隐藏全部项目"), "{}", app.status);
    assert_eq!(app.wb.pivots[0].options, before);
    assert_eq!((app.undo.depth(), app.doc_gen, app.wb.dirty), state);
    assert!(app.pivot_ui.pending_undo_pivots_before.is_none());
    app.refresh_pivots_modern(false);
    assert_eq!(app.wb.sheet(1).value(1, 0), Value::text("North"));
    assert_eq!(app.wb.sheet(1).value(1, 1), Value::Number(100.));
}

#[test]
fn pivot_manual_move_preserves_hidden_slots_and_dialog_order() {
    let env = TestEnv::new("pivot-manual-hidden-slots");
    let mut app = report_app(false);
    for (i, label) in ["A", "B", "C", "D"].into_iter().enumerate() {
        app.wb.sheets[0].set(i as u32 + 1, 0, text(label));
        app.wb.sheets[0].set(i as u32 + 1, 1, number(i as f64 + 1.));
    }
    let p = &mut app.wb.pivots[0];
    p.spec.source = (0, 0, 4, 1);
    p.ensure_ext_synced();
    let ext = &mut p.options.row_ext[0];
    ext.sort = FieldSortMode::Manual;
    ext.manual_order = ["A", "B", "C", "D"].map(String::from).to_vec();
    let pid = p.id;
    assert!(app.recompute_pivot_by_id_checked(pid, "manual", false));
    app.sel = (2, 0);
    app.sel_end = app.sel;
    app.pivot_filter_keep_or_hide_selected(false);
    assert_eq!(app.wb.pivots[0].options.row_ext[0].hidden_items, ["B"]);
    app.sel = (3, 0);
    app.sel_end = app.sel;
    assert_eq!(app.wb.sheet(1).value(3, 0), Value::text("D"));
    app.pivot_move_selected_item(-1);
    let expected = ["A", "B", "D", "C"];
    assert_eq!(app.wb.pivots[0].options.row_ext[0].manual_order, expected);
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.pivots[0].options.row_ext[0].manual_order, ["A", "B", "C", "D"]);
    assert!(app.apply_undo(true));
    app.pivot_open_more_sort_dialog_for_target(pid, true, 0);
    let dlg = app.pivot_ui.more_sort.take().unwrap();
    assert_eq!(dlg.manual_items.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(), expected);
    let history = app.undo.depth();
    app.apply_pivot_more_sort(dlg);
    assert_eq!(app.undo.depth(), history);
    assert!(app.run_pivot_command("PivotClearFilters"));
    let labels = (1..=4).map(|r| app.wb.display_cell(1, r, 0)).collect::<Vec<_>>();
    assert_eq!(labels, expected);
    let path = env.path("manual-sort.xlsx");
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened.pivots[0].options.row_ext[0].manual_order, expected);
}

#[test]
fn pivot_first_manual_move_preserves_hidden_ranks_on_both_axes() {
    let _env = TestEnv::new("pivot-first-manual-move");
    for is_row in [true, false] {
        for (sort, hidden, moved, expected) in [
            (FieldSortMode::default(), "B", "D", ["A", "B", "D", "C"]),
            (FieldSortMode::PinyinDesc, "C", "A", ["D", "C", "A", "B"]),
        ] {
            let mut app = report_app(false);
            for (i, label) in ["D", "B", "A", "C"].into_iter().enumerate() {
                app.wb.sheets[0].set(i as u32 + 1, 0, text(label));
                app.wb.sheets[0].set(i as u32 + 1, 1, number(i as f64 + 1.));
            }
            let p = &mut app.wb.pivots[0];
            p.spec.source = (0, 0, 4, 1);
            if !is_row {
                p.spec.cols = std::mem::take(&mut p.spec.rows);
            }
            p.ensure_ext_synced();
            let ext = if is_row { &mut p.options.row_ext[0] } else { &mut p.options.col_ext[0] };
            ext.sort = sort;
            ext.hidden_items = vec![hidden.to_owned()];
            assert!(ext.manual_order.is_empty());
            let pid = p.id;
            assert!(app.recompute_pivot_by_id_checked(pid, "filtered", false));
            app.pivot_move_item(0, is_row, 0, moved, -1);
            let opts = &app.wb.pivots[0].options;
            let ext = if is_row { &opts.row_ext[0] } else { &opts.col_ext[0] };
            assert_eq!(ext.sort, FieldSortMode::Manual);
            assert_eq!(ext.manual_order, expected, "row={is_row} sort={sort:?}");
            app.pivot_open_more_sort_dialog_for_target(pid, is_row, 0);
            let dlg = app.pivot_ui.more_sort.take().unwrap();
            assert_eq!(dlg.manual_items.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(), expected);
            app.sel = (0, 0);
            app.sel_end = app.sel;
            assert!(app.run_pivot_command("PivotClearFilters"));
            let meta = &app.wb.pivots[0].last_meta;
            let paths = if is_row { &meta.row_paths_by_grid_row } else { &meta.col_paths_by_grid_col };
            let labels = paths.iter().flatten().filter_map(|path| path.first()).cloned().collect::<Vec<_>>();
            assert_eq!(labels, expected, "row={is_row} sort={sort:?}");
        }
    }
}

#[test]
fn pivot_refresh_keys_keep_fixed_ranges_and_target_the_selected_report() {
    let _env = TestEnv::new("pivot-wps-refresh-keys");
    let mut app = report_app(false);
    app.wb.pivots[0].options.auto_expand_source = false;
    app.wb.sheet_mut(0).set(1, 1, number(200.));
    app.wb.sheet_mut(0).set(2, 0, text("South"));
    app.wb.sheet_mut(0).set(2, 1, number(50.));
    let ctx = egui::Context::default();
    let refresh = |app: &mut SheetApp, all: bool| {
        let mods = egui::Modifiers { alt: true, ctrl: all, command: all, ..Default::default() };
        let raw = egui::RawInput {
            modifiers: mods,
            events: vec![egui::Event::Key {
                key: egui::Key::F5, physical_key: None, pressed: true, repeat: false, modifiers: mods,
            }],
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| app.handle_keys(ctx));
        assert!(app.dialogs.cell_sheet.goto_dlg.is_none());
    };
    app.sel = (10, 10);
    app.sel_end = app.sel;
    refresh(&mut app, false);
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(100.));
    app.sel = (1, 1);
    app.sel_end = app.sel;
    refresh(&mut app, false);
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(200.));
    app.sheet_idx = 0;
    app.wb.sheet_mut(0).set(1, 1, number(300.));
    refresh(&mut app, true);
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(300.));
    assert_eq!(app.wb.pivots[0].spec.source, (0, 0, 1, 1));
}

#[test]
fn pivot_checks_actual_destination_protection_for_creation_and_refresh() {
    let _env = TestEnv::new("pivot-protected-output");
    let mut app = report_app(false);
    app.sheet_idx = 0;
    let target = &mut app.wb.sheets[1];
    target.protection = Some(Default::default());
    app.open_pivot_create_wizard(Some((0, 0, 1, 1)));
    let mut wizard = app.pivot_ui.create_wizard.take().unwrap();
    wizard.dest_new_sheet = false;
    wizard.dest_cell_text = "Report!D1".into();
    let depth = app.undo.depth();
    assert!(app.try_create_pivot_from_plan(&wizard, None).unwrap_err().contains("保护"));
    app.wb.protection = Some(Default::default());
    wizard.dest_new_sheet = true;
    assert!(app.try_create_pivot_from_plan(&wizard, None).unwrap_err().contains("结构"));
    app.wb.sheet_mut(0).set(1, 1, number(999.));
    app.refresh_pivots_modern(true);
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.pivots.len(), 1);
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(100.));
    assert_eq!(app.undo.depth(), depth);
}

#[test]
fn pivot_named_table_tracks_table_size_excludes_totals_and_survives_reopen() {
    let env = TestEnv::new("pivot-structured-source");
    let mut app = report_app(false);
    app.sheet_idx = 0;
    app.wb.sheet_mut(0).set(2, 0, text("Total"));
    app.wb.sheet_mut(0).set(2, 1, number(100.));
    app.wb.sheet_mut(0).tables.push(sheetcore::table::Table {
        name: "SalesTable".into(), display: "SalesTable".into(), range: (0, 0, 2, 1),
        columns: vec!["Region".into(), "Amount".into()], column_ids: vec![1, 2],
        totals_row: true, ..Default::default()
    });
    app.wb.sheet_mut(0).tables_dirty = true;
    app.sel = (1, 1);
    app.sel_end = app.sel;
    app.ribbon_action("TablePivot", &egui::Context::default());
    let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
    assert_eq!(wiz.source_text, "SalesTable");
    assert_eq!(wiz.source_rect, (0, 0, 1, 1));
    wiz.presets[0].spec = app.wb.pivots[0].spec.clone();
    wiz.selected_preset = Some(0);
    app.try_create_pivot_from_plan(&wiz, None).unwrap();
    let pid = app.wb.pivots[1].id;
    let data = app.wb.sheet_mut(0);
    data.set(2, 0, text("South"));
    data.set(2, 1, number(40.));
    data.set(3, 0, text("Total"));
    data.set(3, 1, number(140.));
    data.set(4, 0, text("Other table"));
    data.set(4, 1, number(800.));
    data.tables[0].range.2 = 3;
    app.recompute_pivot_by_id(pid, "refresh", false);
    let p = &app.wb.pivots[1];
    assert_eq!(p.spec.source, (0, 0, 2, 1));
    assert_eq!(p.source_name.as_deref(), Some("SalesTable"));
    assert_eq!(app.wb.sheet(p.target_sheet).value(p.rect.2, p.rect.3), Value::Number(140.));
    let path = env.path("named.xlsx");
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    let opened = sheetcore::xlsx::load(&path).unwrap();
    let p = opened.pivots.iter().find(|p| p.source_name.as_deref() == Some("SalesTable")).unwrap();
    assert_eq!(p.spec.source, (0, 0, 2, 1));
}

#[test]
fn pivot_duplicate_headers_follow_wps_names_and_leave_the_source_intact() {
    let _env = TestEnv::new("pivot-header-aliases");
    let mut app = report_app(false);
    let data = app.wb.sheet_mut(0);
    for (c, label) in ["N", "n2", "n", "N2"].iter().enumerate() {
        data.set(0, c as u32, text(label));
    }
    let names = source_field_names(data, (0, 0, 1, 3));
    assert_eq!(names, ["N", "n2", "n22", "N23"]);
    assert_eq!(data.value(0, 2), Value::Text("n".into()));
    let mut pivot = app.wb.pivots[0].clone();
    pivot.spec.source.3 = 3;
    assert_eq!(app.field_header_name(&pivot, 2), "n22");
    let (cache, _, _) = sheetcore::pivot_parts2::build_model_wb(&app.wb, &pivot, 1, "Report", "CELLAN").unwrap();
    assert!(cache.contains("name=\"n22\""));
    assert!(cache.contains("name=\"N23\""));
}

#[test]
fn pivot_move_preserves_displayed_values_refs_and_report_identity_across_undo_and_save() {
    let env = TestEnv::new("pivot-wps-move");
    let mut app = report_app(false);
    app.wb.sheets.push(Sheet::new("Destination"));
    let note = sheetcore::notes::Note { r: 1, c: 0, author: "Analyst".into(), text: "比较基准".into() };
    let link = sheetcore::hyperlinks::Hyperlink { location: "Data!A2".into(), ..Default::default() };
    let run = sheetcore::richtext::RichRun { bold: true, ..sheetcore::richtext::RichRun::plain("North") };
    app.wb.sheets[1].notes.insert(sheetcore::CellRef::new(1, 0), note);
    app.wb.sheets[1].rich.insert((1, 0), vec![run.clone()]);
    app.wb.sheets[1].hyperlinks.insert((1, 0), link.clone());
    app.wb.names.push(("SalesTotal".into(), None, "Report!$B$3".into()));
    app.wb.sheets[0].set_with_dynamic_declaration(0, 5, formula("=Report!$B$3"), true);
    app.recalc_all_and_deps_adaptive();
    let id = app.wb.pivots[0].id;
    app.wb.sheets[0].set(1, 1, number(999.));
    app.sel = (0, 0);
    app.sel_end = app.sel;
    for (new_sheet, expected_sheet) in [(false, 2), (true, 3)] {
        app.run_pivot_command("PivotMove");
        let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
        wiz.dest_new_sheet = new_sheet;
        wiz.dest_cell_text = "Destination!D5".into();
        app.try_create_pivot_from_plan(&wiz, None).unwrap();
        let p = &app.wb.pivots[0];
        assert_eq!((p.target_sheet, p.id), (expected_sheet, id));
        assert_eq!(app.wb.sheet(1).value(2, 1), Value::Empty);
        assert_eq!(app.wb.sheet(expected_sheet).value(p.rect.2, p.rect.3), Value::Number(100.));
        assert_eq!(app.wb.sheet(0).value(0, 5), Value::Number(100.));
        assert!(app.wb.sheet(0).is_declared_dynamic_formula(0, 5));
        let pos = (p.anchor.0 + 1, p.anchor.1);
        let moved = app.wb.sheet(expected_sheet);
        assert_eq!(moved.notes.get(&sheetcore::CellRef::new(pos.0, pos.1)).unwrap().text, "比较基准");
        assert_eq!(moved.rich[&pos], [run.clone()]);
        assert_eq!(moved.hyperlinks[&pos], link);
        assert!(!app.wb.names[0].2.contains("Report!"));
        assert!(!app.wb.sheet(0).formula_of(0, 5).unwrap().contains("Report!"));
        let file = env.path(if new_sheet { "new.xlsx" } else { "other.xlsx" });
        sheetcore::xlsx::save(&file, &app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&file).unwrap();
        assert_eq!(reopened.pivots.len(), 1);
        assert_eq!(reopened.pivots[0].target_sheet, expected_sheet);
        assert!(reopened.sheet(0).is_declared_dynamic_formula(0, 5));
        assert_eq!(reopened.sheet(expected_sheet).rich[&pos], [run.clone()]);
        assert!(!reopened.names.iter().find(|(n,_,_)| n == "SalesTotal").unwrap().2.contains("Report!"));
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheets.len(), 3);
        assert_eq!(app.wb.pivots[0].target_sheet, 1);
        assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(100.));
        assert_eq!(app.wb.sheet(0).formula_of(0, 5), Some("=Report!$B$3"));
        assert!(app.wb.sheet(0).is_declared_dynamic_formula(0, 5));
        assert_eq!(app.wb.sheet(1).rich[&(1,0)], [run.clone()]);
        assert_eq!(app.wb.sheet(1).hyperlinks[&(1,0)], link);
        assert_eq!(app.wb.names[0].2, "Report!$B$3");
        assert!(app.apply_undo(true));
        assert_eq!(app.wb.pivots[0].target_sheet, expected_sheet);
        assert!(app.wb.sheet(0).is_declared_dynamic_formula(0, 5));
        assert_eq!(app.wb.sheet(expected_sheet).rich[&pos], [run.clone()]);
        assert!(app.apply_undo(false));
    }
}

#[test]
fn pivot_move_and_clear_keep_the_report_intact_when_an_edit_cannot_be_applied() {
    let _env = TestEnv::new("pivot-wps-move-preflight");
    let mut app = report_app(false);
    app.wb.sheets[0].set(0, 5, formula("=Report!B3"));
    app.wb.sheets[0].protection = Some(Default::default());
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.run_pivot_command("PivotMove");
    let mut wiz = app.pivot_ui.create_wizard.take().unwrap();
    wiz.dest_new_sheet = true;
    let depth = app.undo.depth();
    assert!(app.try_create_pivot_from_plan(&wiz, None).unwrap_err().contains("保护"));
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.sheet(0).formula_of(0,5), Some("=Report!B3"));
    assert_eq!(app.wb.sheet(1).value(2,1), Value::Number(100.));
    app.wb.sheets[0].protection = None;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let _host = crate::net::host_on(listener, 1, "主持人".into(), "透视表".into(), "pw".into()).unwrap();
    app.net = Some(crate::net::join(2, "访客".into(), "透视表".into(), &addr, "pw".into()).unwrap());
    app.doc.collab.joined_doc = true;
    wiz.dest_new_sheet = false;
    wiz.dest_cell_text = "Report!F1".into();
    assert!(app.try_create_pivot_from_plan(&wiz, None).is_ok());
    assert_eq!(app.wb.pivots[0].anchor, (0, 5));
    app.sel = (0, 5);
    app.sel_end = app.sel;
    app.run_pivot_command("PivotClearFields");
    assert!(app.wb.pivots[0].spec.values.is_empty());
    assert_eq!(app.undo.depth().0, depth.0 + 2);
}

#[test]
fn pivot_select_clear_filter_and_remove_all_fields_undo_as_separate_actions() {
    let _env = TestEnv::new("pivot-wps-clear");
    let mut app = report_app(false);
    let id = app.wb.pivots[0].id;
    app.wb.pivots[0].spec.filters.push(FilterField { col: 0, keep: vec!["North".into()] });
    app.recompute_pivot_by_id(id, "筛选", false);
    app.sel = (0, 0);
    app.sel_end = app.sel;
    app.run_pivot_command("PivotSelectReport");
    assert_eq!(app.sel_rect(), app.wb.pivots[0].rect);
    app.run_pivot_command("PivotClearFilters");
    assert!(app.wb.pivots[0].spec.filters[0].keep.is_empty());
    app.run_pivot_command("PivotClearFields");
    assert!(!pivot_has_fields(&app.wb.pivots[0]));
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.pivots[0].spec.values.len(), 1);
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.pivots[0].spec.filters[0].keep, ["North"]);
    app.capture_pivot_undo_before();
    app.wb.pivots[0].spec.rows.clear();
    app.wb.pivots[0].spec.values.clear();
    app.recompute_pivot_by_id(id, "只筛选", true);
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::text("Region"));
    assert_eq!(app.wb.sheet(1).value(0, 1), Value::text("North"));
    assert!(app.wb.pivots[0].last_meta.filter_buttons.iter()
        .any(|b| b.target == PivotFilterTarget::PageFilter(0)));
}

#[test]
fn pivot_refresh_on_open_runs_once_after_source_formulas_are_ready() {
    let _env = TestEnv::new("pivot-refresh-on-open");
    let mut app = report_app(false);
    app.wb.pivots[0].options.refresh_on_load = true;
    let id = app.wb.pivots[0].id;
    app.tasks.refresh_pivots_on_open = vec![id];
    app.tasks.checking_open_formulas = true;
    app.sheet_idx = 0;
    app.wb.sheet_mut(0).set(1, 1, number(250.));
    app.tick_pivot_auto_refresh();
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(100.));
    app.tasks.checking_open_formulas = false;
    app.tick_pivot_auto_refresh();
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(250.));
    app.wb.sheet_mut(0).set(1, 1, number(500.));
    app.tick_pivot_auto_refresh();
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(250.));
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
fn parked_refresh_remote_model_supersedes_local_output_without_losing_save() {
    let env = TestEnv::new("pivot-parked-remote");
    let mut app = report_app(false);
    app.wb.path = Some(env.path("pending.xlsx"));
    let mut remote = app.wb.pivots[0].clone();
    remote.options.grand_total_caption = Some("Remote".into());
    let patch = sheetcore::pivot_sync::PivotSyncPatch {
        label: "设置透视表".into(),
        pivots: vec![sheetcore::pivot_sync::PortablePivotModel::from_model(&remote, &app.wb)],
        ..Default::default()
    };
    let (_worker, rx) = std::sync::mpsc::channel();
    app.pivot_ui.bg_rx = Some(rx);
    app.save(false);
    let uid = app.doc_uid;
    app.new_document();
    let (_foreground, front_rx) = std::sync::mpsc::channel();
    app.pivot_ui.bg_rx = Some(front_rx);
    app.with_parked_doc_shielded(0, |background| {
        background.apply_committed_pivot_sync(2, 3, 4, 5, std::sync::Arc::new(patch));
        assert_eq!(background.wb.pivots[0].options.grand_total_caption.as_deref(), Some("Remote"));
        let job = background.doc.calc.parked_pivot.as_ref().unwrap();
        assert!(job.running.is_none() && job.queue.is_empty());
        assert_eq!(job.save.as_ref().map(|s| s.0), Some(uid));
    }).unwrap();
    assert!(app.pivot_ui.bg_rx.is_some());
    assert!(app.wb.pivots.is_empty());
}

#[test]
fn parked_refresh_resumes_save_deferred_by_formulas() {
    let env = TestEnv::new("parked-save-recalc");
    let ctx = egui::Context::default();
    let mut app = report_app(false);
    let path = env.path("deferred.xlsx");
    app.wb.path = Some(path.clone());
    app.app.autosave = false;
    app.tasks.needs_full = true;
    let (_inflight, rx) = std::sync::mpsc::channel();
    app.doc.calc.bg_recalc_rx = Some(rx);
    app.save(false);
    assert!(app.tasks.save_after_recalc);
    app.new_document();
    let front = app.doc_uid;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
    while app.has_pending_save() {
        app.poll_parked_pivot_refreshes(&ctx);
        app.poll_save();
        assert!(std::time::Instant::now() < deadline, "background Ctrl+S did not finish");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(app.doc_uid, front);
    assert!(app.wb.path.is_none());
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(1).value(2, 1), Value::Number(100.));
}

#[test]
fn parked_refresh_switches_before_completion_and_saves_only_the_original_report() {
    use std::time::{Duration, Instant};
    let env = TestEnv::new("pivot-switch-save");
    let path = env.path("parked.xlsx");
    let ctx = egui::Context::default();
    let mut app = report_app(false);
    app.wb.path = Some(path.clone());
    app.wb.sheet_mut(0).set(1, 1, number(185.));
    let model = app.wb.pivots[0].clone();
    let result = BgModelPivotDone {
        doc_uid: app.doc_uid,
        coord_epoch: app.wb.coord_epoch(),
        source_id: app.wb.sheets[0].identity,
        target_id: app.wb.sheets[1].identity,
        pivot_id: model.id,
        source_rev: app.wb.sheet(0).cell_revision(),
        source_rect: model.spec.source,
        computed: compute_table(app.wb.sheet(0), &model),
        label: "refresh".into(),
        record_undo: true,
        before: PivotRefreshBefore::default(),
        top_undo_id: app.undo.top_undo_id(),
        doc_rev_len: app.doc.audit.rev.len(),
        prepared: None,
    };
    let before = app.undo.depth().0;
    let (tx, rx) = std::sync::mpsc::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        wait.recv_timeout(Duration::from_secs(5)).expect("tab switch waited for pivot");
        tx.send(result).unwrap();
    });
    app.pivot_ui.bg_rx = Some(rx);
    app.save(false);
    assert!(app.pivot_ui.save_after_refresh.is_some());
    app.new_document();
    let front = app.doc_uid;
    assert_eq!(app.workspace.active_tab, 1);
    assert!(app.pivot_ui.bg_rx.is_none());
    assert!(crate::doc_io::save::has_pending_save(&*app));
    app.poll_parked_pivot_refreshes(&ctx);
    assert!(!path.exists());
    release.send(()).unwrap();
    worker.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while crate::doc_io::save::has_pending_save(&*app) {
        app.poll_parked_pivot_refreshes(&ctx);
        app.poll_save();
        assert!(Instant::now() < deadline, "save did not complete");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(app.doc_uid, front);
    assert!(app.wb.pivots.is_empty());
    assert!(app.wb.path.is_none());
    let saved = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(saved.sheet(1).value(2, 1), Value::Number(185.));
    app.switch_tab(0);
    assert_eq!(app.undo.depth().0, before + 1);
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(185.));
    app.ribbon_action("Undo", &ctx);
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(100.));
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
            before: PivotRefreshBefore::default(),
            top_undo_id: app.undo.top_undo_id(),
            doc_rev_len: app.doc.audit.rev.len(),
            prepared: None,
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

fn two_reports_with_pending_source_growth(auto: bool) -> Box<SheetApp> {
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
    app
}

#[test]
fn pivot_single_bg_refresh_undo_preserves_sibling_changes_and_deletion() {
    let _env = TestEnv::new("pivot-bg-independent-history");
    let ctx = egui::Context::default();
    for delete in [false, true] {
        let mut app = two_reports_with_pending_source_growth(true);
        let second = app.wb.pivots[1].id;
        let depth = app.undo.depth().0;
        app.sel = (1, 0);
        app.sel_end = app.sel;
        assert!(app.run_pivot_command("PivotRefresh"));
        assert!(app.pivot_ui.bg_rx.is_some());
        // Commit an independent action before consuming the result from the worker.
        app.sel = (1, 3);
        app.sel_end = app.sel;
        assert!(app.run_pivot_command(if delete { "PivotDelete" } else { "PivotToggleAutoRefresh" }));
        assert_eq!(app.undo.depth().0, depth + 1);
        app.finish_pivot_refreshes_before_park();
        assert_eq!(app.undo.depth().0, depth + 2);
        for (action, amount, sibling_changed) in [
            ("", 8300., true),
            ("Undo", 100., true),
            ("Undo", 100., false),
            ("Redo", 100., true),
            ("Redo", 8300., true),
        ] {
            if !action.is_empty() {
                app.ribbon_action(action, &ctx);
            }
            assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(amount));
            let sibling = app.wb.pivots.iter().find(|p| p.id == second);
            if delete && sibling_changed {
                assert!(sibling.is_none(), "{action} restored a deleted report");
                assert_eq!(app.wb.sheet(1).value(2, 4), Value::Empty);
            } else {
                assert_eq!(sibling.unwrap().options.auto_refresh, !sibling_changed, "{action}");
                assert_eq!(app.wb.sheet(1).value(2, 4), Value::Number(100.));
            }
        }
    }
}

#[test]
fn pivot_bg_refresh_undo_includes_shared_slicer_connections() {
    let _env = TestEnv::new("pivot-bg-linked-history");
    for already_running in [false, true] {
        let mut app = two_reports_with_pending_source_growth(false);
        let (host, other) = (app.wb.pivots[0].id, app.wb.pivots[1].id);
        let sid = next_pivot_id();
        app.wb.pivots[0].options.slicers.push(PivotSlicerSpec {
            id: sid,
            col: 0,
            title: "Region".into(),
            ..Default::default()
        });
        if already_running {
            app.recompute_pivot_by_id(other, "刷新数据透视表", true);
            assert!(app.pivot_ui.bg_rx.is_some());
        }
        // The connection changes both models, although only the linked report is recomputed.
        app.apply_pivot_report_connections(host, sid, &[host, other]);
        assert!(app.pivot_ui.bg_rx.is_some());
        app.finish_pivot_refreshes_before_park();
        assert_eq!(app.undo.depth(), (1, 0));
        let cache = app.wb.pivots[0].imported_cache.clone();
        assert!(cache.is_some());
        assert_eq!(app.wb.pivots[1].imported_cache, cache);
        assert_eq!(app.wb.pivots[1].options.slicers.len(), 1);
        assert!(app.apply_undo(false));
        assert!(app.wb.pivots[0].imported_cache.is_none());
        assert!(app.wb.pivots[0].options.slicers[0].cache_name.is_empty());
        assert!(app.wb.pivots[1].imported_cache.is_none());
        assert!(app.wb.pivots[1].options.slicers.is_empty());
        assert_eq!(app.wb.sheet(1).value(2, 4), Value::Number(100.));
        assert!(app.apply_undo(true));
        assert_eq!(app.wb.pivots[0].imported_cache, cache);
        assert_eq!(app.wb.pivots[1].imported_cache, cache);
        assert_eq!(app.wb.pivots[1].options.slicers.len(), 1);
        assert_eq!(app.wb.sheet(1).value(2, 4), Value::Number(8300.));
    }
}

#[test]
fn pivot_rejected_bg_refresh_restores_linked_models_and_preserves_independent_edit() {
    let _env = TestEnv::new("pivot-bg-rejection");
    let mut app = two_reports_with_pending_source_growth(false);
    let (host, other) = (app.wb.pivots[0].id, app.wb.pivots[1].id);
    let sid = next_pivot_id();
    app.wb.pivots[0].options.slicers.push(PivotSlicerSpec {
        id: sid,
        col: 0,
        title: "Region".into(),
        ..Default::default()
    });
    let before = app.wb.pivots.clone();
    let depth = app.undo.depth();
    app.apply_pivot_report_connections(host, sid, &[host, other]);
    assert!(app.pivot_ui.bg_rx.is_some());
    assert!(app.wb.pivots[0].imported_cache.is_some());
    // Both reports must roll back if output becomes read-only during computation.
    app.wb.sheets[1].set(15, 7, text("保留"));
    app.wb.sheets[1].protection = Some(Default::default());
    app.finish_pivot_refreshes_before_park();
    assert!(app.status.contains("保护"), "{}", app.status);
    assert_eq!(app.undo.depth(), depth);
    assert_eq!(app.wb.sheet(1).value(15, 7), Value::text("保留"));
    assert_eq!(app.wb.sheet(1).value(2, 4), Value::Number(100.));
    assert_eq!(app.wb.pivots, before);
}

#[test]
fn deferred_pivot_save_preserves_next_draft_and_writes_refreshed_results() {
    let env = TestEnv::new("pivot-save-next-draft");
    let mut app = two_reports_with_pending_source_growth(false);
    let path = env.path("reports.xlsx");
    app.wb.path = Some(path.clone());
    app.refresh_pivots_modern(true);
    assert!(app.pivot_ui.bg_rx.is_some());
    app.save(false);
    assert!(app.pivot_ui.save_after_refresh.is_some());
    app.sel = (15, 7);
    app.sel_end = app.sel;
    app.begin_edit(Some("777".into()));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while app.has_pending_save() && std::time::Instant::now() < deadline {
        app.poll_pivot_model_bg();
        app.poll_save();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!app.has_pending_save(), "{}", app.status);
    assert_eq!(app.editing.as_ref().map(|ed| ed.buf.as_str()), Some("777"));
    let saved = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(saved.sheet(1).value(2, 1), Value::Number(8300.));
    assert_eq!(saved.sheet(1).value(2, 4), Value::Number(8300.));
    assert_eq!(saved.sheet(app.sheet_idx).value(15, 7), Value::Empty);
    assert_eq!(app.undo.depth(), (2, 0));
}

#[test]
fn pivot_batch_refresh_all_large_reports_save_and_history() {
    let env = TestEnv::new("large-pivot-batch");
    let ctx = egui::Context::default();
    for auto in [false, true] {
        let mut app = two_reports_with_pending_source_growth(auto);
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

#[test]
fn pivot_custom_sort_preserves_report_amounts_and_drilldown_when_selection_overlaps() {
    let _env = TestEnv::new("pivot-custom-sort-overlap");
    let ctx = egui::Context::default();
    let mut app = report_app(false);
    app.wb.sheet_mut(0).set(2, 0, text("South"));
    app.wb.sheet_mut(0).set(2, 1, number(240.));
    let pivot = &mut app.wb.pivots[0];
    pivot.spec.source.2 = 2;
    let id = pivot.id;
    app.recompute_pivot_by_id(id, "refresh", false);
    let report = app.wb.sheet_mut(1);
    assert!(report.merges.is_empty());
    report.set(0, 2, text("Priority"));
    report.set(1, 2, number(1.));
    report.set(2, 2, number(9.));

    let members = |app: &SheetApp| {
        let report = app.wb.sheet(1);
        [1, 2].map(|row| (report.value(row, 0), report.value(row, 1)))
    };
    let expected = [
        (Value::text("North"), Value::Number(100.)),
        (Value::text("South"), Value::Number(240.)),
    ];
    assert_eq!(members(&app), expected);
    let depth = app.undo.depth();

    // Keep B2:B3, expand C2:C3 into the report, then keep C2:C3 on its own.
    for (col, expand) in [(1, false), (2, true), (2, false)] {
        app.sel = (1, col);
        app.sel_end = (2, col);
        app.status.clear();
        app.ribbon_action("MultiSort", &ctx);
        if let Some(mut warn) = app.dialogs.data.sort_warn_dlg.take() {
            assert_eq!(warn.current_rect, (1, col, 2, col));
            assert!(app.rect_overlaps_any_pivot(1, warn.expanded_rect));
            warn.expand = expand;
            app.apply_sort_warn(warn);
        } else {
            assert_eq!(col, 1, "the adjacent ordinary column must offer the range choice");
        }
        if let Some(mut dlg) = app.dialogs.data.data_dlg.take() {
            assert_eq!(dlg.keys[0].0, col);
            dlg.keys[0].1 = false;
            dlg.header = expand;
            app.run_sort(&dlg);
        }

        assert_eq!(members(&app), expected, "column {col}, expand {expand}");
        assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(340.));
        let priority = [1, 2].map(|row| app.wb.sheet(1).value(row, 2));
        if col == 1 || expand {
            assert_eq!(priority, [Value::Number(1.), Value::Number(9.)]);
            assert_eq!(app.undo.depth(), depth);
            assert!(app.status.contains("透视"), "{}", app.status);
        } else {
            assert_eq!(priority, [Value::Number(9.), Value::Number(1.)]);
            assert_eq!(app.undo.depth(), (depth.0 + 1, 0));
        }
    }

    for (row, (region, amount)) in [1, 2].into_iter().zip(expected) {
        app.sheet_idx = 1;
        let sheets = app.wb.sheets.len();
        assert!(app.try_drill_down_pivot_at(row, 1));
        assert_eq!(app.wb.sheets.len(), sheets + 1);
        let details = app.wb.sheet(app.sheet_idx);
        assert_eq!((details.value(1, 0), details.value(1, 1)), (region, amount));
        assert_eq!(details.value(2, 0), Value::Empty);
    }
}

#[test]
fn pivot_protection_blocks_mutation_paths_and_partial_structural_slices() {
    let _env = TestEnv::new("pivot-batch1-protection-guards");
    let mut app = report_app(false);
    // Move pivot down to row 2 so we can test inserting a row above (allowed) vs slicing middle (blocked).
    let pid = app.wb.pivots[0].id;
    app.wb.pivots[0].anchor = (2, 0);
    app.wb.pivots[0].spec.rows.push(AxisField::plain(0));
    app.wb.pivots[0].spec.rows.truncate(1);
    app.recompute_pivot_by_id(pid, "reanchor", false);
    assert_eq!(app.wb.pivots[0].rect, (2, 0, 4, 1));
    let orig_val = app.wb.sheet(1).value(3, 1);
    assert_eq!(orig_val, Value::Number(100.0));

    // 1. Drag move overlapping pivot is refused
    app.sheet_idx = 1;
    app.sel = (3, 1);
    app.sel_end = (3, 1);
    assert!(!app.move_selection_with_history(0, 3, true));
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(100.0));

    // 2. Drag copy INTO pivot is refused
    app.wb.sheet_mut(1).set(3, 4, number(999.0));
    app.sel = (3, 4);
    app.sel_end = (3, 4);
    app.copy_selection_by(0, -3);
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(100.0));

    // 3. Smart fill / fill_cmd / fill_down overlapping pivot are refused
    app.wb.sheet_mut(1).set(1, 1, number(777.0));
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    app.smart_fill_to_mode(3, true, crate::fill_seq::FillMode::CopyCells, false);
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(100.0));

    app.sel = (1, 1);
    app.sel_end = (3, 1);
    app.fill_down();
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(100.0));

    app.fill_cmd(true);
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(100.0));

    // 4. Ctrl+Enter bulk fill overlapping pivot is refused
    app.sel = (1, 1);
    app.sel_end = (3, 1);
    app.editing = Some(crate::EditState::new("888".into()));
    assert!(!app.commit_edit_fill_selection());
    app.editing = None;
    assert_eq!(app.wb.sheet(1).value(3, 1), Value::Number(100.0));

    // 5. Partial row/col delete or insert slicing the pivot is refused, while inserting above shifts it cleanly
    app.structural(sheetcore::structural::Structural::DeleteRows { at: 3, n: 1 });
    assert_eq!(app.wb.pivots[0].rect, (2, 0, 4, 1));
    assert!(app.status.contains("透视表"), "{}", app.status);

    app.structural(sheetcore::structural::Structural::InsertRows { at: 3, n: 1 });
    assert_eq!(app.wb.pivots[0].rect, (2, 0, 4, 1));

    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(app.wb.pivots[0].rect, (3, 0, 5, 1));

    // 6. Format Painter copies style onto pivot WITHOUT injecting merges
    app.wb.sheet_mut(1).merge_range(10, 0, 10, 1);
    let yellow = app.wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([255, 255, 0]),
        ..Default::default()
    });
    app.wb.sheet_mut(1).set_style(10, 0, yellow);
    app.sel = (10, 0);
    app.sel_end = (10, 1);
    app.ribbon_action("FormatPainter", &egui::Context::default());
    app.sel = (4, 0);
    app.sel_end = (4, 1);
    app.apply_format_painter();
    assert!(!app.wb.sheet(1).merges.contains(&(4, 0, 4, 1)));
    assert_eq!(app.wb.styles.get(app.wb.sheet(1).style_of(4, 0)).fill, Some([255, 255, 0]));
}

#[test]
fn pivot_chart_compact_layout_unlink_on_delete_cross_sheet_auto_refresh_and_ext_delete() {
    let _env = TestEnv::new("pivot-batch1-chart-autorefresh-ext");
    let mut app = report_app(true);
    // Rename report sheet to contain a space to verify pivot_source quoting
    app.wb.sheets[1].name = "Q1 Report".into();
    // Add a second row field in Compact layout so GroupHeader rows exist
    let src = &mut app.wb.sheets[0];
    src.set(0, 2, text("City"));
    src.set(1, 2, text("Beijing"));
    src.set(2, 0, text("South"));
    src.set(2, 1, number(250.0));
    src.set(2, 2, text("Shanghai"));
    let pid = app.wb.pivots[0].id;
    app.wb.pivots[0].spec.source = (0, 0, 2, 2);
    app.wb.pivots[0].spec.rows = vec![AxisField::plain(0), AxisField::plain(2)];
    app.wb.pivots[0].options.report_layout = ReportLayout::Compact;
    app.wb.pivots[0].ensure_ext_synced();
    app.recompute_pivot_by_id(pid, "compact", false);

    // Create PivotChart from Compact layout
    app.sheet_idx = 1;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    assert!(app.run_pivot_command("PivotChart"));
    assert_eq!(app.wb.sheet(1).charts.len(), 1);
    assert_eq!(app.wb.sheet(1).charts[0].pivot_source, "'[]Q1 Report'!Sales");

    // Delete pivot unlinks chart.pivot_source; Undo restores it
    app.delete_pivot_by_id(pid);
    assert!(app.wb.pivots.is_empty());
    assert!(app.wb.sheet(1).charts[0].pivot_source.is_empty());
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.pivots.len(), 1);
    assert_eq!(app.wb.sheet(1).charts[0].pivot_source, "'[]Q1 Report'!Sales");

    // Cross-sheet auto_refresh: edit Data sheet while sheet_idx == 0 (NOT viewing Report sheet!)
    app.sheet_idx = 0;
    app.wb.sheet_mut(0).set(1, 1, number(500.0));
    app.tick_pivot_auto_refresh();
    let p_rect = app.wb.pivots[0].rect;
    assert_eq!(app.wb.sheet(1).value(p_rect.2, p_rect.3), Value::Number(750.0));

    // Toggle row/col headers via ribbon command
    app.sheet_idx = 1;
    app.sel = (0, 0);
    assert!(app.wb.pivots[0].options.show_col_headers);
    assert!(app.run_pivot_command("PivotShowColHeaders"));
    assert!(!app.wb.pivots[0].options.show_col_headers);
    assert!(app.run_pivot_command("PivotShowRowHeaders"));
    assert!(!app.wb.pivots[0].options.show_row_headers);

    // External pivot FieldList toggle & PivotDelete
    let report_id = app.wb.sheet(1).identity;
    app.wb.sheet_mut(1).set(20, 0, text("ExtPivotHeader"));
    app.wb.external_pivots.push(
        sheetcore::pivot_parse::external::ExternalPivot::stub_for_test(
            report_id,
            "ExtSales".into(),
            "xl/pivotTables/pivotTable9.xml".into(),
            (20, 0, 22, 2),
        ),
    );
    app.clear_canvas_focus();
    app.sel = (20, 0);
    app.sel_end = (20, 0);
    app.sync_pivot_sidebar_selection();
    assert!(app.is_external_pivot_sidebar_open());
    assert!(app.run_pivot_command("PivotFieldList"));
    assert!(!app.is_external_pivot_sidebar_open());
    assert!(app.run_pivot_command("PivotDelete"));
    assert!(app.wb.external_pivots.is_empty());
    assert_eq!(app.wb.sheet(1).value(20, 0), Value::Empty);
    assert!(app.wb.pivots_removed_parts.iter().any(|p| p == "xl/pivotTables/pivotTable9.xml"));
}

#[test]
fn pivot_wps_role_ctx_menus_values_virtual_drag_and_manual_grouping() {
    let _env = TestEnv::new("pivot-batch2-roles-virtual-group");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].name = "Data".into();
    let rows_data = [
        ["Region", "City", "Sales", "Qty"],
        ["East", "SH", "100", "2"],
        ["North", "BJ", "200", "5"],
        ["West", "CD", "150", "3"],
    ];
    for (r, row) in rows_data.iter().enumerate() {
        for (c, v) in row.iter().enumerate() {
            let cell = v.parse::<f64>().map(number).unwrap_or_else(|_| text(v));
            app.wb.sheet_mut(0).set(r as u32, c as u32, cell);
        }
    }
    app.wb.sheets.push(Sheet::new("Report"));
    let mut model = PivotTableModel::new(
        "Sales".into(),
        "Data".into(),
        Some(app.wb.sheet(0).identity),
        1,
        (0, 0),
        PivotSpec2 {
            source: (0, 0, 3, 3),
            rows: vec![AxisField::plain(0)],
            cols: vec![],
            values: vec![
                ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
                ValueField { col: 3, agg: Agg::Count, label: None, show_as: ShowAs::Normal, base: None },
            ],
            filters: vec![],
            layout: PivotLayout::default(),
        },
    );
    model.options.report_layout = ReportLayout::Tabular;
    model.ensure_ext_synced();
    let pid = model.id;
    app.wb.pivots.push(model);
    app.sheet_idx = 1;
    assert!(app.recompute_pivot_by_id_checked(pid, "init", false));

    // 1) Drag Σ 值 virtual chip to Row zone via apply_field_drop
    let mut edited = app.wb.pivots[0].clone();
    let payload = super::PivotDragPayload {
        source: super::PivotDragSource::ValuesVirtual,
        col: u32::MAX,
        label: "Σ 值".into(),
    };
    let changed = super::fields::apply_field_drop(
        &mut edited,
        &payload,
        super::PivotZone::Row,
        Some(1),
        app.wb.sheet(0),
        &app.wb.styles,
    );
    assert!(changed);
    assert_eq!(edited.options.values_axis, sheetcore::pivot_engine::ValuesAxis::Row);
    app.wb.pivots[0] = edited;
    assert!(app.recompute_pivot_by_id_checked(pid, "move-values-to-rows", true));
    assert_eq!(app.wb.pivots[0].last_meta.row_label_cols, 2);

    // 2) Role-differentiated context menu on ValueCell vs RowLabel vs GrandTotal
    // Row 1 is East / Sum(Sales), col 2 is value cell
    app.sel = (1, 2);
    app.sel_end = (1, 2);
    let val_rows = app.cell_ctx_menu_rows();
    assert!(val_rows.iter().any(|r| r.label == "值汇总方式" && r.children.iter().any(|k| k.act == Some(crate::CtxAct::PivotAgg(Agg::Sum)) && k.checked)));
    assert!(val_rows.iter().any(|r| r.label == "值显示方式" && r.children.len() == sheetcore::pivot_multi::ShowAs::ALL.len()));
    assert!(val_rows.iter().any(|r| r.label == "查看明细（下钻）"));
    assert!(!val_rows.iter().any(|r| r.label.starts_with("分类汇总")));

    // Row 1, col 0 is RowLabel ("East")
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    let lbl_rows = app.cell_ctx_menu_rows();
    assert!(lbl_rows.iter().any(|r| r.label.contains("分类汇总") && r.checked));
    assert!(lbl_rows.iter().any(|r| r.label.contains("删除“Region”")));
    assert!(lbl_rows.iter().any(|r| r.label == "移动"));
    assert!(lbl_rows.iter().any(|r| r.label == "创建组…"));

    // GrandTotal row
    let gt_r = app.wb.pivots[0].rect.2;
    app.sel = (gt_r, 0);
    app.sel_end = (gt_r, 0);
    let gt_rows = app.cell_ctx_menu_rows();
    assert!(gt_rows.iter().any(|r| r.label == "删除总计"));

    // 3) Manual item move ("North" -> move to top)
    // Switch back to Col values for simpler 1-row-per-region coordinates
    app.wb.pivots[0].options.values_axis = sheetcore::pivot_engine::ValuesAxis::Col;
    assert!(app.recompute_pivot_by_id_checked(pid, "values-back-to-col", false));
    // Rows: 1=East, 2=North, 3=West
    app.sel = (2, 0);
    app.sel_end = (2, 0);
    app.pivot_move_selected_item(-2);
    assert_eq!(app.wb.pivots[0].options.row_ext[0].sort, sheetcore::pivot_engine::FieldSortMode::Manual);
    assert_eq!(app.wb.sheet(1).value(1, 0), Value::text("North"));

    // 4) Manual selection grouping on rows 1..=2 ("North" & "East") -> "数据分组1", then Ungroup
    app.sel = (1, 0);
    app.sel_end = (2, 0);
    assert!(app.run_pivot_command("PivotGroupSelection"));
    assert!(matches!(app.wb.pivots[0].spec.rows[0].group, sheetcore::pivot::GroupBy::Manual(_)));
    let grp_row = (1..=3)
        .find(|&r| app.wb.sheet(1).value(r, 0) == Value::text("数据分组1"))
        .expect("grouped label row should exist");
    assert_eq!(app.wb.sheet(1).value(grp_row, 1), Value::Number(300.0));
    app.sel = (grp_row, 0);
    app.sel_end = (grp_row, 0);
    assert!(app.run_pivot_command("PivotUngroup"));
    assert_eq!(app.wb.pivots[0].spec.rows[0].group, sheetcore::pivot::GroupBy::None);
}

#[test]
fn pivot_direct_grid_double_click_collapse_getpivotdata_inline_rename_and_preserve_fmt() {
    let _env = TestEnv::new("pivot-batch2-direct-grid");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].name = "Data".into();
    let rows_data = [
        ["Region", "City", "Sales"],
        ["East", "HZ", "40"],
        ["East", "SH", "60"],
        ["West", "CD", "80"],
    ];
    for (r, row) in rows_data.iter().enumerate() {
        for (c, v) in row.iter().enumerate() {
            let cell = v.parse::<f64>().map(number).unwrap_or_else(|_| text(v));
            app.wb.sheet_mut(0).set(r as u32, c as u32, cell);
        }
    }
    app.wb.sheets.push(Sheet::new("Report"));
    let mut model = PivotTableModel::new(
        "Sales".into(),
        "Data".into(),
        Some(app.wb.sheet(0).identity),
        1,
        (0, 0),
        PivotSpec2 {
            source: (0, 0, 3, 2),
            rows: vec![AxisField::plain(0), AxisField::plain(1)],
            cols: vec![],
            values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
            filters: vec![],
            layout: PivotLayout::default(),
        },
    );
    model.options.report_layout = ReportLayout::Tabular;
    model.ensure_ext_synced();
    let pid = model.id;
    app.wb.pivots.push(model);
    app.sheet_idx = 1;
    assert!(app.recompute_pivot_by_id_checked(pid, "init", false));
    let rows_before_collapse = app.wb.pivots[0].rect.2;

    // 1) Double-click outer row label ("East" at (1, 0)) toggles collapse & expand
    assert!(app.try_toggle_pivot_label_collapse_at(1, 0));
    assert!(app.wb.pivots[0].rect.2 < rows_before_collapse, "collapsing East must shrink report height");
    assert!(app.try_toggle_pivot_label_collapse_at(1, 0));
    assert_eq!(app.wb.pivots[0].rect.2, rows_before_collapse, "double-clicking again must re-expand");

    // 2) Auto-generate GETPIVOTDATA on formula pick, toggleable via PivotToggleGenerateGetPivotData
    app.sel = (0, 6);
    app.sel_end = (0, 6);
    app.begin_edit(Some("=".into()));
    let picked = app.insert_pick_reference(1, 2);
    assert!(picked.starts_with("GETPIVOTDATA("), "expected GETPIVOTDATA, got {picked}");
    app.commit_edit(None);
    assert_eq!(app.wb.sheet(1).value(0, 6), Value::Number(40.0));

    app.sel = (0, 0);
    app.sel_end = (0, 0);
    assert!(app.run_pivot_command("PivotToggleGenerateGetPivotData"));
    assert!(!app.app.prefs.generate_getpivotdata);
    app.sel = (1, 6);
    app.sel_end = (1, 6);
    app.begin_edit(Some("=".into()));
    let plain_pick = app.insert_pick_reference(1, 2);
    assert_eq!(plain_pick, "C2");
    app.commit_edit(None);

    // 3) Inline rename: field header, item label, value caption, grand total — while data cells remain protected
    app.sel = (1, 2);
    app.sel_end = (1, 2);
    app.begin_edit(None);
    assert!(app.editing.is_none(), "data value cell must reject direct editing");

    // Rename Region header at (0, 0) -> "大区"
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.begin_edit(Some("大区".into()));
    assert!(app.editing.is_some());
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::text("大区"));

    // Rename "East" item label at (1, 0) -> "华东"
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.begin_edit(Some("华东".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(1).value(1, 0), Value::text("华东"));

    // 4) Alt+Down on header filter button cell opens grid filter popup
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    assert!(app.try_open_pivot_filter_at_sel());
    assert!(app.pivot_ui.grid_filter.is_some());
    app.pivot_ui.grid_filter = None;

    // 5) Preserve cell formatting across sort refresh
    let mut custom = app.wb.styles.get(app.wb.sheet(1).style_of(1, 2)).clone();
    custom.fill = Some([255, 220, 180]);
    let custom_sid = app.wb.styles.intern(custom);
    app.wb.sheet_mut(1).set_style(1, 2, custom_sid);
    // Reverse outer Region sort so East (HZ/SH) moves down and West moves to row 1
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.pivot_quick_sort(sheetcore::pivot_engine::FieldSortMode::PinyinDesc);
    // Row 1 is now West (CD) — must NOT have custom orange fill; East/HZ moved down — MUST keep fill!
    assert_ne!(app.wb.styles.get(app.wb.sheet(1).style_of(1, 2)).fill, Some([255, 220, 180]));
    let hz_row = (1..=app.wb.pivots[0].rect.2)
        .find(|&r| app.wb.sheet(1).value(r, 1) == Value::text("HZ"))
        .expect("HZ row present");
    assert_eq!(app.wb.styles.get(app.wb.sheet(1).style_of(hz_row, 2)).fill, Some([255, 220, 180]));
}

#[test]
fn pivot_batch3_calc_suite_list_formulas_multi_subtotals_drill_guard_and_styles() {
    let _env = TestEnv::new("pivot-batch3-calc-subtotals-styles");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let src = app.wb.sheet_mut(0);
    src.name = "Sales".into();
    for (r, row) in [
        [Value::text("Region"), Value::text("City"), Value::text("Rev"), Value::text("Cost")],
        [Value::text("East"), Value::text("SH"), Value::Number(100.0), Value::Number(60.0)],
        [Value::text("East"), Value::text("HZ"), Value::Number(200.0), Value::Number(140.0)],
        [Value::text("West"), Value::text("CD"), Value::Number(50.0), Value::Number(30.0)],
    ]
    .into_iter()
    .enumerate()
    {
        for (c, v) in row.into_iter().enumerate() {
            src.set(r as u32, c as u32, Cell { value: v, formula: None });
        }
    }
    app.wb.sheets.push(Sheet::new("Report"));
    let mut model = PivotTableModel::new(
        "P1".into(),
        "Sales".into(),
        Some(app.wb.sheet(0).identity),
        1,
        (0, 0),
        PivotSpec2 {
            source: (0, 0, 3, 3),
            rows: vec![AxisField::plain(0), AxisField::plain(1)],
            cols: vec![],
            values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
            filters: vec![],
            layout: PivotLayout::default(),
        },
    );
    model.options.report_layout = ReportLayout::Tabular;
    model.options.calc_fields = vec![("Tier".into(), "=IF(Rev>150, 2, 1)".into())];
    model.options.calc_items = vec![("AllRegions".into(), "East + West".into())];
    model.options.solve_order = vec![("AllRegions".into(), 1)];
    model.ensure_ext_synced();
    model.options.row_ext[0].set_subtotal_mode(SubtotalMode::Custom(vec![Agg::Sum, Agg::Avg]));
    let pid = model.id;
    app.wb.pivots.push(model);
    app.sheet_idx = 1;
    assert!(app.recompute_pivot_by_id_checked(pid, "init", false));

    // 1) Multi-function subtotals (Sum + Average) emitted for East
    let sub_labels: Vec<String> = (0..=app.wb.pivots[0].rect.2)
        .filter_map(|r| match app.wb.sheet(1).value(r, 0) {
            Value::Text(s) if s.contains("East") => Some(s.to_string()),
            _ => None,
        })
        .collect();
    assert!(sub_labels.iter().any(|s| s.contains("求和")), "expected Sum subtotal in {sub_labels:?}");
    assert!(sub_labels.iter().any(|s| s.contains("平均值")), "expected Average subtotal in {sub_labels:?}");

    // 2) Command wiring: PivotCalcField / PivotCalcItem / PivotSolveOrder / PivotListFormulas
    app.sel = (1, 2);
    app.sel_end = (1, 2);
    assert!(app.run_pivot_command("PivotCalcField"));
    assert!(app.pivot_ui.calc_field_dialog.is_some());
    app.pivot_ui.calc_field_dialog = None;

    assert!(app.run_pivot_command("PivotCalcItem"));
    assert!(app.pivot_ui.calc_item_dialog.is_some());
    app.pivot_ui.calc_item_dialog = None;

    assert!(app.run_pivot_command("PivotSolveOrder"));
    assert!(app.pivot_ui.solve_order_dialog.is_some());
    app.pivot_ui.solve_order_dialog = None;

    let sheets_before = app.wb.sheets.len();
    assert!(app.run_pivot_command("PivotListFormulas"));
    assert_eq!(app.wb.sheets.len(), sheets_before + 1);
    let formula_sh = app.wb.sheet(app.sheet_idx);
    assert!(formula_sh.name.starts_with("透视公式"));
    let mut found_cf = false;
    let mut found_ci = false;
    for r in 0..20 {
        for c in 0..4 {
            if let Value::Text(t) = formula_sh.value(r, c) {
                if t.as_ref() == "Tier" { found_cf = true; }
                if t.as_ref() == "AllRegions" { found_ci = true; }
            }
        }
    }
    assert!(found_cf && found_ci, "List Formulas sheet must list both calc field & calc item");
    // Undo cleanly removes the inserted 透视公式 sheet
    app.do_undo(false);
    assert_eq!(app.wb.sheets.len(), sheets_before);

    // 3) enable_drill = false blocks double-click drill-down
    app.sheet_idx = 1;
    app.wb.pivots[0].options.enable_drill = false;
    let sheets_before_drill = app.wb.sheets.len();
    assert!(app.try_drill_down_pivot_at(1, 2));
    assert_eq!(app.wb.sheets.len(), sheets_before_drill, "drill-down must be blocked when enable_drill=false");

    // 4) 21-preset OOXML PivotStyle Gallery command + ClearStyle
    app.sel = (1, 2);
    app.sel_end = (1, 2);
    assert!(app.run_pivot_command("PivotApplyStyle:PivotStyleDark2"));
    assert_eq!(app.wb.pivots[0].options.style_name.as_deref(), Some("PivotStyleDark2"));
    assert!(app.run_pivot_command("PivotClearStyle"));
    assert_eq!(app.wb.pivots[0].options.style_name.as_deref(), Some(""));
    assert_eq!(app.wb.pivots[0].options.style_theme, PivotStyleTheme::Minimal);

    // 5) Standard Insert Chart wizard auto-binds PivotChart when cursor is inside a PivotTable
    app.open_chart_create_wizard(None);
    let wiz = app.chart_studio.wizard.take().expect("chart wizard should open inside pivot");
    assert!(wiz.pivot_source.ends_with("!P1"), "expected linked pivot_source, got {:?}", wiz.pivot_source);
    assert_eq!(wiz.preview_chart.pivot_source, wiz.pivot_source);
}

#[test]
fn pivot_batch3_non_intrusive_slicer_report_connections_select_regions_and_grid_filter() {
    let _env = TestEnv::new("pivot-batch3-slicer-connections-select");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let src = app.wb.sheet_mut(0);
    src.name = "Data".into();
    for (r, row) in [
        [Value::text("Region"), Value::text("Item"), Value::text("Sales"), Value::text("Qty")],
        [Value::text("East"), Value::text("Pen"), Value::Number(100.0), Value::Number(10.0)],
        [Value::text("West"), Value::text("Book"), Value::Number(200.0), Value::Number(2.0)],
    ]
    .into_iter()
    .enumerate()
    {
        for (c, v) in row.into_iter().enumerate() {
            src.set(r as u32, c as u32, Cell { value: v, formula: None });
        }
    }
    app.wb.sheets.push(Sheet::new("Dash"));
    let src_id = app.wb.sheet(0).identity;
    let make_pivot = |name: &str, anchor: (u32, u32)| -> PivotTableModel {
        let mut m = PivotTableModel::new(
            name.into(),
            "Data".into(),
            Some(src_id),
            1,
            anchor,
            PivotSpec2 {
                source: (0, 0, 2, 3),
                rows: vec![AxisField::plain(0)],
                cols: vec![],
                values: vec![
                    ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
                    ValueField { col: 3, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
                ],
                filters: vec![],
                layout: PivotLayout::default(),
            },
        );
        m.options.report_layout = ReportLayout::Tabular;
        m.ensure_ext_synced();
        m
    };
    let mut p1 = make_pivot("P1", (0, 0));
    let sid = next_pivot_id();
    p1.options.slicers.push(PivotSlicerSpec {
        id: sid,
        col: 0,
        title: "Region".into(),
        ..Default::default()
    });
    let p2 = make_pivot("P2", (0, 5));
    let (pid1, pid2) = (p1.id, p2.id);
    app.wb.pivots.push(p1);
    app.wb.pivots.push(p2);
    app.sheet_idx = 1;
    assert!(app.recompute_pivot_by_id_checked(pid1, "init1", false));
    assert!(app.recompute_pivot_by_id_checked(pid2, "init2", false));

    // 1) Report Connections links slicer from P1 to P2 and shares cache_name + imported_cache
    app.apply_pivot_report_connections(pid1, sid, &[pid1, pid2]);
    assert_eq!(app.wb.pivots[1].options.slicers.len(), 1);
    assert!(!app.wb.pivots[0].options.slicers[0].cache_name.is_empty());
    assert_eq!(
        app.wb.pivots[0].options.slicers[0].cache_name,
        app.wb.pivots[1].options.slicers[0].cache_name
    );
    assert_eq!(app.wb.pivots[0].imported_cache, app.wb.pivots[1].imported_cache);

    // 2) Non-intrusive slicer filter filters BOTH pivots without injecting Page Filter rows!
    for idx in 0..2 {
        slicer_ui::set_slicer_keep_non_intrusive(&mut app.wb.pivots[idx], 0, vec!["East".into()]);
    }
    assert!(app.recompute_pivot_by_id_checked(pid1, "slice1", false));
    assert!(app.recompute_pivot_by_id_checked(pid2, "slice2", false));
    for idx in 0..2 {
        assert!(app.wb.pivots[idx].spec.filters.is_empty(), "slicer must NOT inject Page Filter field");
        assert_eq!(app.wb.pivots[idx].last_meta.page_filter_rows, 0);
        assert_eq!(app.wb.pivots[idx].last_meta.matched_row_count, 1);
    }

    // 3) PivotClearFilters clears non-intrusive slicer_filters too
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    assert!(app.run_pivot_command("PivotClearFilters"));
    assert!(app.wb.pivots[0].options.slicer_filters.is_empty());
    assert_eq!(app.wb.pivots[0].last_meta.matched_row_count, 2);

    // 4) Select Labels / Select Values / Select Labels & Data
    assert!(app.run_pivot_command("PivotSelectLabels"));
    assert_eq!(app.sel.1, 0);
    assert_eq!(app.sel_end.1, 0);
    assert!(app.run_pivot_command("PivotSelectValues"));
    assert_eq!(app.sel.1, 1);
    assert_eq!(app.sel_end.1, app.wb.pivots[0].rect.3);

    // 5) Grid filter decoupled sort_value_idx vs filter_value_idx & clear_field_filter
    app.open_pivot_grid_filter(pid1, PivotFilterTarget::RowField(0), Pos2::ZERO);
    let mut gf = app.pivot_ui.grid_filter.take().unwrap();
    let f = &mut gf.fields[0];
    f.sort_value_idx = 0;
    f.filter_value_idx = 1;
    f.sort = FieldSortMode::ValueDesc(f.sort_value_idx);
    f.top_n = Some(TopNFilter::items(TopNKind::Top, 1, f.filter_value_idx));
    assert!(f.has_active_filter());
    let s = f.settings();
    assert_eq!(s.sort, FieldSortMode::ValueDesc(0));
    assert_eq!(s.top_n.unwrap().value_idx, 1);
    f.clear_field_filter();
    assert!(!f.has_active_filter());
}

#[test]
fn pivot_operations_have_zero_collab_restrictions_across_all_session_modes() {
    use sheetcore::pivot_sync::pivots_digest;
    use sheetcore::sync::{Cursor, Peer};
    use std::time::{Duration, Instant};

    #[track_caller]
    fn poll_room_until(
        app: &mut SheetApp,
        mut other: Option<&mut SheetApp>,
        ready: impl Fn(&SheetApp, Option<&SheetApp>) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            app.poll_net();
            if let Some(peer) = other.as_deref_mut() {
                peer.poll_net();
            }
            if ready(app, other.as_deref()) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "pivot room timed out: app={}, peer={:?}",
                app.status,
                other.as_deref().map(|peer| peer.status.as_str())
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    let _env = TestEnv::new("pivot-zero-collab-restrictions");

    enum Mode {
        SoloHost,
        MultiHost,
        CollabGuest,
        OfflineRoomLost,
        OfflineRoomLostNoNet,
    }

    for mode in [
        Mode::SoloHost,
        Mode::MultiHost,
        Mode::CollabGuest,
        Mode::OfflineRoomLost,
        Mode::OfflineRoomLostNoNet,
    ] {
        let mut app = report_app(false);
        // Add a second row so drill-down, filter pages, calc fields, and slicers have rich data.
        let src = app.wb.sheet_mut(0);
        src.set(2, 0, text("South"));
        src.set(2, 1, number(250.0));
        app.wb.pivots[0].spec.source = (0, 0, 2, 1);
        app.wb.pivots[0].spec.filters = vec![FilterField { col: 0, keep: Vec::new() }];
        app.wb.pivots[0].options.calc_fields = vec![("Double".into(), "Amount * 2".into())];
        let pid0 = app.wb.pivots[0].id;
        assert!(app.recompute_pivot_by_id_checked(pid0, "seed", false));

        let mut other = None;
        let mut _keep_alive_peer: Option<crate::net::Net> = None;
        match mode {
            Mode::SoloHost | Mode::MultiHost | Mode::CollabGuest => {
                let (host_net, port) = crate::net::host_for_test(1, "Host", "pivot.xlsx", "pw");
                let mut peer = Peer::new(1);
                peer.seed_workbook(&app.wb);
                host_net.seed_snapshot(&peer, &app.wb, Cursor {
                    site: 1, name: "Host".into(), color: 1, sheet: 0,
                    row: 0, col: 0, end_row: None, end_col: None,
                });
                app.doc.collab.peer = Some(peer);
                app.undo.set_site(1);
                app.net = Some(host_net);
                app.poll_net();
                if !matches!(mode, Mode::SoloHost) {
                    let mut guest = SheetApp::new_with_context(&egui::Context::default(), None);
                    guest.workspace.show_start = false;
                    guest.workspace.has_open_workbook = true;
                    guest.wb = app.wb.clone();
                    let addr = format!("127.0.0.1:{port}");
                    guest.net = Some(
                        crate::net::join(2, "Guest".into(), "pivot.xlsx".into(), &addr, "pw".into())
                            .unwrap(),
                    );
                    guest.doc.collab.peer = Some(Peer::new(2));
                    guest.undo.set_site(2);
                    poll_room_until(&mut guest, Some(&mut app), |guest, _| {
                        guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot
                    });
                    if matches!(mode, Mode::CollabGuest) {
                        std::mem::swap(&mut app, &mut guest);
                    }
                    other = Some(guest);
                }
            }
            Mode::OfflineRoomLost => {
                let (host_net, port) = crate::net::host_for_test(1, "HostPeer", "pivot.xlsx", "pw");
                let addr = format!("127.0.0.1:{port}");
                _keep_alive_peer = Some(host_net);
                app.net = Some(
                    crate::net::join(2, "LostGuest".into(), "pivot.xlsx".into(), &addr, "pw".into())
                        .unwrap(),
                );
                app.doc.collab.joined_doc = true;
                app.doc.collab.room_lost = true;
            }
            Mode::OfflineRoomLostNoNet => {
                app.doc.collab.room_lost = true;
            }
        }

        // 0) New-sheet helper has zero collab restriction (only lock_structure / open_rx).
        assert!(app.pivot_new_sheet_unavailable_reason().is_none());

        // 1) Create pivot on existing sheet
        app.sheet_idx = 0;
        app.sel = (1, 0);
        app.sel_end = app.sel;
        app.open_pivot_create_wizard(Some((0, 0, 2, 1)));
        let mut wiz_same = app.pivot_ui.create_wizard.take().unwrap();
        wiz_same.dest_new_sheet = false;
        wiz_same.dest_cell_text = "E1".into();
        app.try_create_pivot_from_plan(&wiz_same, None).unwrap();
        let pid_same = app.wb.pivots.last().unwrap().id;
        assert_eq!(app.wb.pivots.last().unwrap().anchor, (0, 4));

        // 2) Create pivot on NEW sheet
        app.sheet_idx = 0;
        app.open_pivot_create_wizard(Some((0, 0, 2, 1)));
        let mut wiz_new = app.pivot_ui.create_wizard.take().unwrap();
        wiz_new.dest_new_sheet = true;
        let sheets_before_new = app.wb.sheets.len();
        app.try_create_pivot_from_plan(&wiz_new, None).unwrap();
        assert_eq!(app.wb.sheets.len(), sheets_before_new + 1);
        let pid_new = app.wb.pivots.last().unwrap().id;

        // 3) Edit fields & refresh
        let idx_same = app.wb.pivots.iter().position(|p| p.id == pid_same).unwrap();
        let mut edited = app.wb.pivots[idx_same].clone();
        edited.spec.rows = vec![AxisField::plain(0)];
        edited.spec.values = vec![ValueField {
            col: 1,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }];
        app.apply_pivot_field_layout(idx_same, edited, "添加字段", true);
        assert_eq!(app.wb.pivots[idx_same].spec.values.len(), 1);
        app.wb.sheet_mut(0).set(2, 1, number(300.0));
        assert!(app.recompute_pivot_by_id_checked(pid_same, "手动刷新", true));

        // 4) Move pivot (existing sheet AND new sheet)
        let target_si = app.wb.pivots[idx_same].target_sheet;
        app.sheet_idx = target_si;
        app.sel = app.wb.pivots[idx_same].anchor;
        app.sel_end = app.sel;
        app.run_pivot_command("PivotMove");
        let mut move_wiz = app.pivot_ui.create_wizard.take().unwrap();
        move_wiz.dest_new_sheet = false;
        move_wiz.dest_cell_text = "K1".into();
        app.try_create_pivot_from_plan(&move_wiz, None).unwrap();
        let idx_same = app.wb.pivots.iter().position(|p| p.id == pid_same).unwrap();
        assert_eq!(app.wb.pivots[idx_same].anchor, (0, 10));

        app.sel = (0, 10);
        app.sel_end = app.sel;
        app.run_pivot_command("PivotMove");
        let mut move_new_wiz = app.pivot_ui.create_wizard.take().unwrap();
        move_new_wiz.dest_new_sheet = true;
        let sheets_before_move_new = app.wb.sheets.len();
        app.try_create_pivot_from_plan(&move_new_wiz, None).unwrap();
        assert_eq!(app.wb.sheets.len(), sheets_before_move_new + 1);

        // 5) Insert slicer + click-filter + draw_modern_pivot_slicers not blocked
        let idx_p0 = app.wb.pivots.iter().position(|p| p.id == pid0).unwrap();
        let p0_sheet = app.wb.pivots[idx_p0].target_sheet;
        app.sheet_idx = p0_sheet;
        app.sel = app.wb.pivots[idx_p0].anchor;
        app.sel_end = app.sel;
        app.pivot_ui.active_pivot_id = Some(pid0);
        let sid = next_pivot_id();
        app.wb.pivots[idx_p0].options.slicers.push(PivotSlicerSpec {
            id: sid,
            col: 0,
            title: "Region".into(),
            ..Default::default()
        });
        assert!(!app.is_edit_blocked());
        app.apply_pivot_report_connections(pid0, sid, &[pid0, pid_same]);
        let idx_same = app.wb.pivots.iter().position(|p| p.id == pid_same).unwrap();
        assert_eq!(app.wb.pivots[idx_same].options.slicers.len(), 1);

        // 6) PivotChart creation must succeed with zero collab blocking
        // Let both peers apply the preceding pivot edits before submitting the chart.
        if let Some(peer) = other.as_mut() {
            let expected = pivots_digest(&app.wb);
            poll_room_until(&mut app, Some(peer), |app, peer| {
                app.doc.collab.shift_intro.pending_pivot_sync.is_empty()
                    && peer.is_some_and(|p| pivots_digest(&p.wb) == expected)
            });
        }
        let charts_before = app.wb.sheet(p0_sheet).charts.len();
        assert!(app.run_pivot_command("PivotChart"));
        if matches!(mode, Mode::SoloHost | Mode::MultiHost | Mode::CollabGuest) {
            poll_room_until(&mut app, other.as_deref_mut(), |app, peer| {
                app.wb.sheet(p0_sheet).charts.len() == charts_before + 1
                    && peer.is_none_or(|p| p.wb.sheet(p0_sheet).charts.len() == charts_before + 1)
            });
        }
        assert_eq!(app.wb.sheet(p0_sheet).charts.len(), charts_before + 1);

        // 7) Filter pages & can_show_pivot_filter_pages
        app.sheet_idx = p0_sheet;
        app.sel = app.wb.pivots[idx_p0].anchor;
        app.sel_end = app.sel;
        app.pivot_ui.active_pivot_id = Some(pid0);
        assert!(app.can_show_pivot_filter_pages());
        let sheets_before_fp = app.wb.sheets.len();
        let created_pages = app.show_pivot_filter_pages(pid0, 0).unwrap();
        assert!(created_pages >= 2);
        assert_eq!(app.wb.sheets.len(), sheets_before_fp + created_pages);

        // 8) List formulas (creates new sheet)
        let idx_p0 = app.wb.pivots.iter().position(|p| p.id == pid0).unwrap();
        let p0_sheet = app.wb.pivots[idx_p0].target_sheet;
        app.sheet_idx = p0_sheet;
        app.sel = app.wb.pivots[idx_p0].anchor;
        app.sel_end = app.sel;
        app.pivot_ui.active_pivot_id = Some(pid0);
        let sheets_before_lf = app.wb.sheets.len();
        app.pivot_list_formulas();
        assert_eq!(app.wb.sheets.len(), sheets_before_lf + 1);

        // 9) Drill-down (creates new sheet via commit_pivot_tx)
        let idx_p0 = app.wb.pivots.iter().position(|p| p.id == pid0).unwrap();
        let p0_sheet = app.wb.pivots[idx_p0].target_sheet;
        let (drill_r, drill_c) = {
            let p = &app.wb.pivots[idx_p0];
            let rel_r = p
                .last_meta
                .row_kinds
                .iter()
                .position(|k| *k == PivotRowKind::Detail)
                .unwrap();
            (p.anchor.0 + rel_r as u32, p.anchor.1 + p.last_meta.row_label_cols)
        };
        app.sheet_idx = p0_sheet;
        app.sel = (drill_r, drill_c);
        app.sel_end = app.sel;
        let sheets_before_dd = app.wb.sheets.len();
        assert!(app.try_drill_down_pivot_at(drill_r, drill_c));
        assert_eq!(app.wb.sheets.len(), sheets_before_dd + 1);

        // 10) Clear filters, clear fields, and delete pivot
        let idx_p0 = app.wb.pivots.iter().position(|p| p.id == pid0).unwrap();
        app.sheet_idx = app.wb.pivots[idx_p0].target_sheet;
        app.sel = app.wb.pivots[idx_p0].anchor;
        app.sel_end = app.sel;
        app.pivot_ui.active_pivot_id = Some(pid0);
        assert!(app.run_pivot_command("PivotClearFilters"));
        assert!(app.run_pivot_command("PivotClearFields"));
        let pivots_before_del = app.wb.pivots.len();
        app.delete_pivot_by_id(pid_new);
        assert_eq!(app.wb.pivots.len(), pivots_before_del - 1);

        // 11) Workbook structure protection still gates new-sheet creation!
        app.wb.protection = Some(sheetcore::protection::WorkbookProtection {
            lock_structure: true,
            ..Default::default()
        });
        assert!(app.pivot_new_sheet_unavailable_reason().is_some());
    }
}

#[test]
fn pivot_drill_down_uses_pivot_tx_and_roundtrips_undo_redo_preserving_other_pivots() {
    let _env = TestEnv::new("pivot-drill-down-tx");
    let mut app = report_app(false);
    // Add a 3rd sheet with a second pivot so inserting a drill-down sheet after Sheet[1] shifts it.
    app.wb.sheets.push(Sheet::new("Later"));
    let mut p2 = PivotTableModel::new(
        "LaterPivot".into(),
        "Data".into(),
        Some(app.wb.sheets[0].identity),
        2,
        (0, 0),
        app.wb.pivots[0].spec.clone(),
    );
    p2.ensure_ext_synced();
    let pid2 = p2.id;
    app.wb.pivots.push(p2);
    assert!(app.recompute_pivot_by_id_checked(pid2, "init2", false));

    app.sheet_idx = 1;
    let (drill_r, drill_c) = {
        let p = &app.wb.pivots[0];
        let rel_r = p
            .last_meta
            .row_kinds
            .iter()
            .position(|k| *k == PivotRowKind::Detail)
            .unwrap();
        (p.anchor.0 + rel_r as u32, p.anchor.1 + p.last_meta.row_label_cols)
    };
    app.sel = (drill_r, drill_c);
    app.sel_end = app.sel;
    let ep0 = app.wb.coord_epoch();
    assert!(app.try_drill_down_pivot_at(drill_r, drill_c));
    assert_eq!(app.wb.sheets.len(), 4);
    assert_eq!(app.sheet_idx, 2);
    assert!(app.wb.coord_epoch() > ep0);
    assert_eq!(app.wb.pivots[1].target_sheet, 3, "later pivot target_sheet must shift on drill-down insert");

    // Undo restores sheet count, focus, and later pivot target_sheet
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheets.len(), 3);
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.sel, (drill_r, drill_c));
    assert_eq!(app.wb.pivots[1].target_sheet, 2);

    // Redo re-inserts detail sheet and shifts later pivot again
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.sheets.len(), 4);
    assert_eq!(app.sheet_idx, 2);
    assert_eq!(app.wb.pivots[1].target_sheet, 3);
}

#[test]
fn pivot_default_destination_ignores_full_row_iv_styles_and_still_rejects_real_content() {
    let _env = TestEnv::new("pivot-ix1-iv-styles");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    let style_id = app.wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([245, 247, 250]),
        ..sheetcore::style::CellStyle::default_dark()
    });

    // 1) A1:F20 data + full-row explicit styling across A1:IV20 (cols 0..=255) -> must pick H1 (not IX1!)
    {
        let sh = app.wb.sheet_mut(0);
        for c in 0..=5u32 {
            sh.set(0, c, text(&format!("Col{c}")));
        }
        for r in 1..=19u32 {
            sh.set(r, 0, text(if r % 2 == 0 { "East" } else { "West" }));
            for c in 1..=5u32 {
                sh.set(r, c, number((r * 10 + c) as f64));
            }
        }
        for r in 0..=19u32 {
            for c in 0..=255u32 {
                sh.set_style(r, c, style_id);
            }
        }
    }
    app.sel = (1, 0);
    app.sel_end = app.sel;
    app.open_pivot_create_wizard(None);
    let wiz = app.pivot_ui.create_wizard.take().unwrap();
    assert_eq!(wiz.dest_cell_text, "H1", "full-row IV styling must NOT push default dest to IX1");
    app.try_create_pivot_from_plan(&wiz, None).unwrap();
    assert_eq!(app.wb.pivots[0].anchor, (0, 7));
    // Refresh & Undo must succeed and restore original styled blank cells
    assert!(app.apply_undo(false));
    assert!(app.wb.pivots.is_empty());
    assert_eq!(app.wb.sheet(0).style_of(0, 7), style_id);

    // 2) Real cell content at H1 is still avoided AND manually targeting H1 is rejected
    app.wb.sheet_mut(0).set(0, 7, text("ExistingHeader"));
    app.sel = (1, 0);
    app.sel_end = app.sel;
    app.open_pivot_create_wizard(None);
    let mut wiz2 = app.pivot_ui.create_wizard.take().unwrap();
    assert_ne!(wiz2.dest_cell_text, "H1");
    assert_ne!(wiz2.dest_cell_text, "IX1");
    assert_eq!(wiz2.dest_cell_text, "L1", "should scan nearby rightward slot instead of jumping past IV");
    wiz2.dest_cell_text = "H1".into();
    let err = app.try_create_pivot_from_plan(&wiz2, None).unwrap_err();
    assert!(err.contains("覆盖"), "expected collision error for real cell at H1, got: {err}");

    // 3) Even with a real stray cell at IV1 + blocker at H1, nearby rightward scan picks L1 (not IX1!)
    app.wb.sheet_mut(0).set(0, 255, text("FarNote"));
    app.open_pivot_create_wizard(None);
    let wiz3 = app.pivot_ui.create_wizard.take().unwrap();
    assert_eq!(wiz3.dest_cell_text, "L1");

    // 4) D3:I10 data + full-row explicit styling across A1:IV20 -> must pick K3 (not IX3!)
    let mut app2 = SheetApp::new_with_context(&ctx, None);
    app2.workspace.show_start = false;
    app2.workspace.has_open_workbook = true;
    let st2 = app2.wb.styles.intern(sheetcore::style::CellStyle {
        fill: Some([240, 248, 255]),
        ..sheetcore::style::CellStyle::default_dark()
    });
    {
        let sh = app2.wb.sheet_mut(0);
        for c in 3..=8u32 {
            sh.set(2, c, text(&format!("H{c}")));
        }
        for r in 3..=9u32 {
            sh.set(r, 3, text("North"));
            for c in 4..=8u32 {
                sh.set(r, c, number((r + c) as f64));
            }
        }
        for r in 0..=19u32 {
            for c in 0..=255u32 {
                sh.set_style(r, c, st2);
            }
        }
    }
    app2.sel = (4, 4); // E5 inside D3:I10
    app2.sel_end = app2.sel;
    app2.open_pivot_create_wizard(None);
    let wiz4 = app2.pivot_ui.create_wizard.take().unwrap();
    assert_eq!(wiz4.source_rect, (2, 3, 9, 8));
    assert_eq!(wiz4.dest_cell_text, "K3", "D3:I10 with full-row IV styling must pick K3");
    app2.try_create_pivot_from_plan(&wiz4, None).unwrap();
    assert_eq!(app2.wb.pivots[0].anchor, (2, 10));
}

#[test]
fn pivot_chart_slicer_filter_excludes_totals_preserves_series_style_and_supports_empty_sheet_source() {
    let _env = TestEnv::new("pivot-chart-slicer-fidelity");
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures/pivot-review/native-pivot-controls.xlsx");
    let wb = sheetcore::xlsx::load(&fixture).expect("load native-pivot-controls.xlsx");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb = wb;
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let report_idx = app
        .wb
        .sheets
        .iter()
        .position(|s| s.name == "Report")
        .expect("Report sheet");
    app.sheet_idx = report_idx;

    // 1) Initial sync_live_charts on open must keep cached PivotChart names & non-total categories
    app.doc_gen = app.doc_gen.wrapping_add(1);
    app.sync_live_charts();
    {
        let ch = &app.wb.sheet(report_idx).charts[0];
        let names: Vec<&str> = ch.series.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["2024", "2025", "2026"]);
        assert_eq!(ch.series[0].cats, vec!["East", "West"]);
    }

    // 2) Customize series "2024" styling, then filter Slicer to ONLY "East"
    {
        let mut charts: Vec<_> = app.wb.sheet(report_idx).charts.iter().cloned().collect();
        charts[0].series[0].color = Some([0x12, 0x34, 0x56]);
        charts[0].series[0].smooth = true;
        charts[0].series[0].line_width = 3.5_f32;
        app.wb.sheets[report_idx].charts = sheetcore::model::SharedList::from(charts);
    }
    let pid = app.wb.pivots[0].id;
    slicer_ui::set_slicer_keep_non_intrusive(&mut app.wb.pivots[0], 0, vec!["East".into()]);
    assert!(app.recompute_pivot_by_id_checked(pid, "切片器仅选 East", true));
    app.doc_gen = app.doc_gen.wrapping_add(1);
    app.sync_live_charts();

    {
        let ch = &app.wb.sheet(report_idx).charts[0];
        assert_eq!(
            ch.series[0].cats,
            vec!["East"],
            "slicer selecting East must narrow PivotChart to East only (no West, no Grand Total)"
        );
        assert_eq!(ch.series[0].name, "2024");
        assert_eq!(ch.series[0].vals, vec![20.0]);
        assert_eq!(
            ch.series[0].color,
            Some([0x12, 0x34, 0x56]),
            "custom series color must survive PivotChart refresh"
        );
        assert!(ch.series[0].smooth);
        assert_eq!(ch.series[0].line_width, 3.5_f32);
    }

    // 3) Empty-sheet pivot_source ("[]!SalesPivot") must match both find_pivot_for_chart_source and update_pivot_charts,
    //    and clearing slicer filter restores East + West with sparse 2026 NaN alignment preserved!
    {
        let mut charts: Vec<_> = app.wb.sheet(report_idx).charts.iter().cloned().collect();
        charts[0].pivot_source = "[]!SalesPivot".into();
        app.wb.sheets[report_idx].charts = sheetcore::model::SharedList::from(charts);
    }
    assert_eq!(app.find_pivot_for_chart_source("[]!SalesPivot"), Some(0));
    slicer_ui::set_slicer_keep_non_intrusive(&mut app.wb.pivots[0], 0, Vec::new());
    assert!(app.recompute_pivot_by_id_checked(pid, "清除切片器筛选", true));
    {
        let ch = &app.wb.sheet(report_idx).charts[0];
        let names: Vec<&str> = ch.series.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["2024", "2025", "2026"]);
        assert_eq!(ch.series[0].cats, vec!["East", "West"]);
        assert_eq!(ch.series[0].vals, vec![20.0, 30.0]);
        assert!(
            ch.series[2].vals[0].is_nan(),
            "sparse 2026 East slot must stay NaN instead of shifting West's 50 left"
        );
        assert_eq!(ch.series[2].vals[1], 50.0);
        assert_eq!(ch.series[0].color, Some([0x12, 0x34, 0x56]));
    }
}

#[test]
fn pivot_chart_excludes_subtotal_and_group_header_rows() {
    let _env = TestEnv::new("pivot-chart-strip-subtotals");
    let mut app = report_app(false);
    {
        let src = &mut app.wb.sheets[0];
        src.set(0, 2, text("City"));
        src.set(1, 2, text("A"));
        src.set(2, 0, text("North"));
        src.set(2, 1, number(50.0));
        src.set(2, 2, text("B"));
        src.set(3, 0, text("South"));
        src.set(3, 1, number(80.0));
        src.set(3, 2, text("C"));
    }
    let pid = app.wb.pivots[0].id;
    {
        let p = &mut app.wb.pivots[0];
        p.spec.rows = vec![AxisField::plain(0), AxisField::plain(2)];
        p.spec.source = (0, 0, 3, 2);
        p.options.report_layout = ReportLayout::Tabular;
        p.options.subtotal_pos = SubtotalPos::Bottom;
        p.ensure_ext_synced();
    }
    assert!(app.recompute_pivot_by_id_checked(pid, "build multi-row pivot with subtotals", false));
    let p = &app.wb.pivots[0];
    assert!(
        p.last_meta
            .row_kinds
            .iter()
            .any(|k| matches!(k, PivotRowKind::Subtotal(_))),
        "fixture pivot must actually contain Subtotal rows"
    );
    let ch = pivot_chart(
        p,
        app.wb.sheet(p.target_sheet),
        &app.wb.styles,
        app.wb.date_system,
        sheetcore::charts::ChartKind::Column,
    )
    .expect("build pivot_chart");
    assert_eq!(
        ch.series[0].cats.len(),
        3,
        "pivot_chart must include only the 3 Detail rows, excluding Subtotal and GrandTotal: {:?}",
        ch.series[0].cats
    );
    assert_eq!(ch.series[0].vals, vec![100.0, 50.0, 80.0]);
}

#[test]
fn pivot_coalesced_bg_undo_preserves_concurrent_other_pivot_edits_and_additions() {
    let _env = TestEnv::new("pivot-coalesced-bg-undo");
    for add_third_pivot in [false, true] {
        let mut app = report_app(false);
        let ctx = egui::Context::default();
        // Add a second pivot P2 on the same target sheet
        let mut p2 = app.wb.pivots[0].clone();
        p2.id = next_pivot_id();
        p2.name = "P2_v0".into();
        p2.anchor = (0, 3);
        p2.rect = (0, 3, 0, 3);
        let p1_id = app.wb.pivots[0].id;
        let p2_id = p2.id;
        app.wb.pivots.push(p2);
        app.recompute_pivot_by_id(p2_id, "init p2", false);

        // Snapshot P1_v0 and [P1_v0, P2_v0] before in-flight bg edit #1 on P1
        app.wb.pivots[0].options.grand_total_caption = Some("GT_v0".into());
        let p1_v0 = app.wb.pivots[0].clone();
        let pivots_before_v0 = app.wb.pivots.clone();

        // Edit #1 on P1 starts bg job #1 (simulated via bg_rx)
        app.wb.pivots[0].options.grand_total_caption = Some("GT_v1".into());
        let p1_v1 = app.wb.pivots[0].clone();
        let bg_done = BgModelPivotDone {
            doc_uid: app.doc_uid,
            coord_epoch: app.wb.coord_epoch(),
            source_id: app.wb.sheets[0].identity,
            target_id: app.wb.sheets[1].identity,
            pivot_id: p1_id,
            source_rev: app.wb.sheet(0).cell_revision(),
            source_rect: p1_v1.spec.source,
            computed: compute_table(app.wb.sheet(0), &p1_v1),
            label: "edit p1 v1".into(),
            record_undo: true,
            before: PivotRefreshBefore::capture(pivots_before_v0, &app.wb.pivots),
            top_undo_id: app.undo.top_undo_id(),
            doc_rev_len: app.doc.audit.rev.len(),
            prepared: None,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        app.pivot_ui.bg_rx = Some(rx);

        // Concurrent modification to P2 while P1's bg job #1 is still in flight
        let p2_mut = app.wb.pivots.iter_mut().find(|p| p.id == p2_id).unwrap();
        p2_mut.name = "P2_v1".into();
        p2_mut.options.grand_total_caption = Some("P2_GT_v1".into());

        // Optionally add P3 while P1's bg job #1 is in flight (changes wb.pivots.len())
        let mut p3_id = None;
        if add_third_pivot {
            let mut p3 = app.wb.pivots[0].clone();
            p3.id = next_pivot_id();
            p3.name = "P3_new".into();
            p3.anchor = (0, 6);
            p3.rect = (0, 6, 0, 6);
            p3_id = Some(p3.id);
            app.wb.pivots.push(p3);
        }

        // Edit #2 on P1 queues while bg_rx is active (captures P1_v1 as its before snapshot)
        app.pivot_ui.pending_undo_pivots_before = Some(app.wb.pivots.clone());
        app.wb.pivots[0].options.grand_total_caption = Some("GT_v2".into());
        assert!(app.recompute_pivot_by_id_checked(p1_id, "edit p1 v2", true));
        assert_eq!(app.pivot_ui.queued_refreshes.len(), 1);

        // Deliver bg job #1 -> poll_running_pivot coalesces with queued edit #2 and recomputes P1_v2
        let depth_before = app.undo.depth();
        tx.send(bg_done).unwrap();
        app.poll_pivot_model_bg();

        assert!(app.pivot_ui.bg_rx.is_none());
        assert!(app.pivot_ui.queued_refreshes.is_empty());
        assert_eq!(app.undo.depth().0, depth_before.0 + 1);
        assert_eq!(
            app.wb.pivots.iter().find(|p| p.id == p1_id).unwrap().options.grand_total_caption.as_deref(),
            Some("GT_v2")
        );
        assert_eq!(
            app.wb.pivots.iter().find(|p| p.id == p2_id).unwrap().name,
            "P2_v1"
        );

        // Undo the coalesced P1 edit: must restore earliest P1_v0 (NOT P1_v1) AND must NOT clobber P2_v1 or P3!
        app.ribbon_action("Undo", &ctx);
        let p1_after_undo = app.wb.pivots.iter().find(|p| p.id == p1_id).unwrap();
        assert_eq!(
            p1_after_undo.options.grand_total_caption,
            p1_v0.options.grand_total_caption,
            "undo must restore earliest pre-edit P1_v0 (add_third_pivot={add_third_pivot})"
        );
        let p2_after_undo = app.wb.pivots.iter().find(|p| p.id == p2_id).unwrap();
        assert_eq!(
            p2_after_undo.name, "P2_v1",
            "undoing coalesced P1 must not clobber concurrent P2_v1 edit (add_third_pivot={add_third_pivot})"
        );
        assert_eq!(
            p2_after_undo.options.grand_total_caption.as_deref(),
            Some("P2_GT_v1")
        );
        if let Some(id3) = p3_id {
            assert!(
                app.wb.pivots.iter().any(|p| p.id == id3 && p.name == "P3_new"),
                "undoing coalesced P1 must preserve concurrently added P3"
            );
        }
    }
}

#[test]
fn pivot_wps_header_page_filter_and_subtotal_ctx_menus_roundtrip_and_undo() {
    let env = TestEnv::new("pivot-wps-header-page-filter-subtotals-ctx");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    let src = app.wb.sheet_mut(0);
    src.name = "Data".into();
    let rows_data = [
        ["Region", "Province", "City", "Year", "Quarter", "Channel", "Sales", "Qty"],
        ["East", "ZJ", "HZ", "2024", "Q1", "Online", "100", "2"],
        ["East", "ZJ", "NB", "2024", "Q2", "Store", "150", "3"],
        ["East", "JS", "NJ", "2025", "Q1", "Online", "200", "4"],
        ["West", "SC", "CD", "2025", "Q2", "Store", "80", "1"],
    ];
    for (r, row) in rows_data.iter().enumerate() {
        for (c, v) in row.iter().enumerate() {
            let cell = if r > 0 && c >= 6 {
                number(v.parse::<f64>().unwrap())
            } else {
                text(v)
            };
            src.set(r as u32, c as u32, cell);
        }
    }
    app.wb.sheets.push(Sheet::new("Report"));
    let mut model = PivotTableModel::new(
        "SalesPivot".into(),
        "Data".into(),
        Some(app.wb.sheet(0).identity),
        1,
        (0, 0),
        PivotSpec2 {
            source: (0, 0, 4, 7),
            rows: vec![AxisField::plain(0), AxisField::plain(1), AxisField::plain(2)],
            cols: vec![AxisField::plain(3), AxisField::plain(4)],
            values: vec![
                ValueField {
                    col: 6,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                },
                ValueField {
                    col: 7,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                },
            ],
            filters: vec![sheetcore::pivot_multi::FilterField {
                col: 5,
                keep: Vec::new(),
            }],
            layout: PivotLayout::default(),
        },
    );
    model.options.report_layout = ReportLayout::Compact;
    model.ensure_ext_synced();
    let pid = model.id;
    app.wb.pivots.push(model);
    app.sheet_idx = 1;
    assert!(app.recompute_pivot_by_id_checked(pid, "init", false));

    let find_cell = |app: &SheetApp, pred: &dyn Fn(&PivotCellContext) -> bool| -> (u32, u32) {
        let p = &app.wb.pivots[0];
        let r0 = p.rect.0.min(p.anchor.0);
        let c0 = p.rect.1.min(p.anchor.1);
        for r in r0..=p.rect.2 {
            for c in c0..=p.rect.3 {
                let cctx = app.pivot_cell_context_at(0, r, c);
                if pred(&cctx) {
                    return (r, c);
                }
            }
        }
        panic!("matching pivot cell context not found in rect {:?}", p.rect);
    };

    // 1) Compact 行标签筛选表头右键菜单：完整包含排序/筛选/移动字段/分类汇总拆分项/展开折叠/组/布局与显示
    let row_hdr = find_cell(&app, &|c| {
        matches!(
            c,
            PivotCellContext::Header {
                is_row: Some(true),
                field_idx: Some(0),
                ..
            }
        )
    });
    app.sel = row_hdr;
    app.sel_end = row_hdr;
    let hdr_rows = app.cell_ctx_menu_rows();
    assert!(hdr_rows.iter().any(|r| r.label == "排序"));
    let flt_row = hdr_rows
        .iter()
        .find(|r| r.label == "筛选")
        .expect("header 筛选 submenu");
    assert!(flt_row
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotFilterOpenPopup(2))));
    assert!(flt_row
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotFilterOpenPopup(3))));
    assert!(hdr_rows.iter().any(|r| r.label == "移动字段"));
    let sub_row = hdr_rows
        .iter()
        .find(|r| r.label == "分类汇总“Region”")
        .expect("checked split 分类汇总 row on header");
    assert!(sub_row.is_split() && sub_row.checked);
    assert!(sub_row
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotSubtotalAuto)));
    assert!(sub_row
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotSubtotalNone)));
    assert!(sub_row
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotSubtotalCustomAgg(Agg::Avg))));
    assert!(sub_row
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotToggleSubtotalAxisField(true, 1))));
    let exp_row = hdr_rows
        .iter()
        .find(|r| r.label == "展开/折叠")
        .expect("header 展开/折叠 submenu");
    assert!(exp_row
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotExpandToLevel(true, 1))));
    assert!(hdr_rows.iter().any(|r| r.label == "布局与显示"));
    assert!(hdr_rows.iter().any(|r| r.label == "删除“Region”"));

    // 驱动右键菜单直达标签筛选与值筛选弹窗
    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotFilterOpenPopup(2), 0, &ctx);
    assert_eq!(
        app.pivot_ui
            .grid_filter
            .as_ref()
            .and_then(|g| g.active_dialog_kind()),
        Some("label")
    );
    app.pivot_ui.grid_filter = None;

    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotFilterOpenPopup(3), 0, &ctx);
    assert_eq!(
        app.pivot_ui
            .grid_filter
            .as_ref()
            .and_then(|g| g.active_dialog_kind()),
        Some("value")
    );
    app.pivot_ui.grid_filter = None;

    // 切换为表格形式布局
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotReportLayout(ReportLayout::Tabular),
        0,
        &ctx,
    );
    assert_eq!(app.wb.pivots[0].options.report_layout, ReportLayout::Tabular);

    // 2) Tabular 行表头自定义多函数分类汇总（求和 + 平均值）+ 位置切换 + 按级折叠 + OOXML 往返 + 撤销/重做
    let tab_reg_hdr = find_cell(&app, &|c| {
        matches!(
            c,
            PivotCellContext::Header {
                is_row: Some(true),
                field_idx: Some(0),
                ..
            }
        )
    });
    app.sel = tab_reg_hdr;
    app.sel_end = tab_reg_hdr;
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotSubtotalCustomAgg(Agg::Sum),
        0,
        &ctx,
    );
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotSubtotalCustomAgg(Agg::Avg),
        0,
        &ctx,
    );
    assert_eq!(
        app.wb.pivots[0].options.row_ext[0].effective_subtotal_mode(),
        SubtotalMode::Custom(vec![Agg::Sum, Agg::Avg])
    );
    let has_avg_sub = (app.wb.pivots[0].rect.0..=app.wb.pivots[0].rect.2).any(|r| {
        matches!(app.wb.sheet(1).value(r, 0), Value::Text(ref s) if s.contains("平均值"))
    });
    assert!(has_avg_sub, "custom Average subtotal row must render in report");

    // 位置切换 Top -> Off -> Auto 自动恢复 Bottom，再恢复自定义 [Sum, Avg]
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotSubtotalPos(SubtotalPos::Top),
        0,
        &ctx,
    );
    assert_eq!(app.wb.pivots[0].options.subtotal_pos, SubtotalPos::Top);
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotSubtotalPos(SubtotalPos::Off),
        0,
        &ctx,
    );
    assert_eq!(app.wb.pivots[0].options.subtotal_pos, SubtotalPos::Off);
    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotSubtotalAuto, 0, &ctx);
    assert_eq!(app.wb.pivots[0].options.subtotal_pos, SubtotalPos::Bottom);
    assert_eq!(
        app.wb.pivots[0].options.row_ext[0].effective_subtotal_mode(),
        SubtotalMode::Auto
    );
    // 重新设为自定义 [Sum, Avg] 并从表头直接折叠整个字段 / 按级展开
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotSubtotalCustomAgg(Agg::Sum),
        0,
        &ctx,
    );
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotSubtotalCustomAgg(Agg::Avg),
        0,
        &ctx,
    );
    let bottom_before_cf = app.wb.pivots[0].rect.2;
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotCollapseEntireField,
        0,
        &ctx,
    );
    assert!(!app.wb.pivots[0].options.row_ext[0].collapsed_items.is_empty());
    assert!(app.wb.pivots[0].rect.2 < bottom_before_cf);
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotExpandEntireField,
        0,
        &ctx,
    );
    assert!(app.wb.pivots[0].options.collapsed_rows.is_empty());
    assert!(app.wb.pivots[0].options.row_ext[0].collapsed_items.is_empty());
    assert_eq!(app.wb.pivots[0].rect.2, bottom_before_cf);
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotExpandToLevel(true, 1),
        0,
        &ctx,
    );
    assert!(app.wb.pivots[0].options.collapsed_rows.is_empty());
    assert!(!app.wb.pivots[0].options.row_ext[1].collapsed_items.is_empty());

    // OOXML 保存与重开往返校验
    let xlsx = env.path("pivot_header_subtotals_and_level_collapse.xlsx");
    sheetcore::xlsx::save(&xlsx, &app.wb).expect("save xlsx");
    let reopened = sheetcore::xlsx::load(&xlsx).expect("reload xlsx");
    assert_eq!(
        reopened.pivots[0].options.row_ext[0].effective_subtotal_mode(),
        SubtotalMode::Custom(vec![Agg::Sum, Agg::Avg]),
        "custom multi-function subtotals must survive XLSX roundtrip"
    );
    let reloaded_collapsed: std::collections::BTreeSet<_> = reopened.pivots[0].options.row_ext[1]
        .collapsed_items
        .iter()
        .cloned()
        .collect();
    let expected_collapsed: std::collections::BTreeSet<_> = app.wb.pivots[0].options.row_ext[1]
        .collapsed_items
        .iter()
        .cloned()
        .collect();
    assert_eq!(
        reloaded_collapsed,
        expected_collapsed,
        "level-2 collapsed items must survive XLSX roundtrip"
    );

    // 撤销与重做按级展开
    app.do_undo(false);
    assert!(app.wb.pivots[0].options.row_ext[1].collapsed_items.is_empty());
    app.do_undo(true);
    assert!(!app.wb.pivots[0].options.row_ext[1].collapsed_items.is_empty());

    // 3) 页筛选器（Channel）专属 WPS 右键菜单 + 清除筛选 + 移动字段 + 删除字段与撤销
    let pf_cell = find_cell(&app, &|c| matches!(c, PivotCellContext::PageFilter { filter_idx: 0 }));
    app.sel = pf_cell;
    app.sel_end = pf_cell;
    app.wb.pivots[0].spec.filters[0].keep = vec!["Online".into()];
    assert!(app.recompute_pivot_by_id_checked(pid, "filter page", false));
    let pf_rows = app.cell_ctx_menu_rows();
    let pf_flt = pf_rows.iter().find(|r| r.label == "筛选").expect("page filter 筛选");
    assert!(pf_flt
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotFilterClearField) && k.enabled));
    assert!(pf_flt
        .children
        .iter()
        .any(|k| k.act == Some(crate::CtxAct::PivotShowFilterPages)));
    assert!(pf_rows.iter().any(|r| r.label == "移动字段"));
    assert!(pf_rows.iter().any(|r| r.label == "分类汇总"));
    assert!(pf_rows.iter().any(|r| r.label == "展开/折叠"));
    assert!(pf_rows.iter().any(|r| r.label == "布局与显示"));
    assert!(pf_rows.iter().any(|r| r.label == "删除“Channel”"));

    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotFilterClearField, 0, &ctx);
    assert!(app.wb.pivots[0].spec.filters[0].keep.is_empty());

    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotMoveField(10), 0, &ctx);
    assert!(app.wb.pivots[0].spec.filters.is_empty());
    assert_eq!(app.wb.pivots[0].spec.rows.len(), 4);
    app.do_undo(false);
    assert_eq!(app.wb.pivots[0].spec.filters.len(), 1);
    assert_eq!(app.wb.pivots[0].spec.rows.len(), 3);

    app.sel = pf_cell;
    app.sel_end = pf_cell;
    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotRemoveField, 0, &ctx);
    assert!(app.wb.pivots[0].spec.filters.is_empty());
    app.do_undo(false);
    assert_eq!(app.wb.pivots[0].spec.filters.len(), 1);

    // 4) 值表头右键更改汇总方式（Sum -> Max）并撤销
    let val_hdr = find_cell(&app, &|c| {
        matches!(c, PivotCellContext::Header { val_idx: Some(0), .. })
    });
    app.sel = val_hdr;
    app.sel_end = val_hdr;
    let vh_rows = app.cell_ctx_menu_rows();
    assert!(vh_rows.iter().any(|r| r.label == "值汇总方式"));
    assert!(vh_rows.iter().any(|r| r.label == "移动字段"));
    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotAgg(Agg::Max), 0, &ctx);
    assert_eq!(app.wb.pivots[0].spec.values[0].agg, Agg::Max);
    app.do_undo(false);
    assert_eq!(app.wb.pivots[0].spec.values[0].agg, Agg::Sum);

    // 5) 受保护工作表：表头菜单保持「复制」可用并禁用全部写操作，直接派发也必须无副作用拒绝
    let mut prot = sheetcore::protection::SheetProtection::default();
    prot.sheet = true;
    app.wb.sheets[1].protection = Some(prot);
    app.sel = tab_reg_hdr;
    app.sel_end = tab_reg_hdr;
    let prot_rows = app.cell_ctx_menu_rows();
    assert!(prot_rows
        .iter()
        .any(|r| r.act == Some(crate::CtxAct::Copy) && r.enabled));
    assert!(prot_rows
        .iter()
        .any(|r| r.label == "分类汇总“Region”" && !r.enabled));
    assert!(prot_rows
        .iter()
        .any(|r| r.label == "展开/折叠" && !r.enabled));
    let depth_before_prot = app.undo.depth();
    let mode_before_prot = app.wb.pivots[0].options.row_ext[0].effective_subtotal_mode();
    crate::ctx_menu_ops::run_ctx_menu_action(&mut *app, crate::CtxAct::PivotCollapseAll, 0, &ctx);
    crate::ctx_menu_ops::run_ctx_menu_action(
        &mut *app,
        crate::CtxAct::PivotSubtotalCustomAgg(Agg::Max),
        0,
        &ctx,
    );
    assert!(app.wb.pivots[0].options.collapsed_rows.is_empty());
    assert_eq!(
        app.wb.pivots[0].options.row_ext[0].effective_subtotal_mode(),
        mode_before_prot
    );
    assert_eq!(app.undo.depth(), depth_before_prot);
}

#[test]
fn pivot_auto_refresh_deferred_during_initial_discovery_and_pending_host_start() {
    let _env = TestEnv::new("pivot-h8-auto-refresh-discovery-guard");
    let mut app = report_app(true);
    app.tasks.refresh_pivots_on_open.clear();
    app.wb.dirty = false;

    // Simulate open-time formula recalculation mutating a source cell (bumping `cell_revision`)
    // without dirtying the workbook before async shared-file discovery settles.
    app.wb.sheet_mut(0).set(1, 1, number(777.));
    assert!(!app.wb.dirty);

    // 1. Blocked while `awaiting_initial_discovery == true`.
    app.doc.collab.awaiting_initial_discovery = true;
    app.tick_pivot_auto_refresh();
    assert_eq!(
        app.wb.sheet(1).value(2, 1),
        Value::Number(100.),
        "auto_refresh pivot must not refresh during awaiting_initial_discovery"
    );
    assert!(
        !app.wb.dirty,
        "auto_refresh pivot must not dirty workbook before discovery settles"
    );

    // 2. Blocked while `pending_host_start.is_some()`.
    app.doc.collab.awaiting_initial_discovery = false;
    let (_tx, rx) = std::sync::mpsc::channel();
    app.doc.collab.pending_host_start = Some(crate::doc_session::PendingHostStart {
        doc_uid: app.doc_uid,
        wb_epoch: app.workspace.wb_epoch,
        path: app.wb.path.clone(),
        kind: crate::doc_session::HostStartKind::AutoJoin,
        allow_auto_join: true,
        cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        rx,
    });
    app.tick_pivot_auto_refresh();
    assert_eq!(
        app.wb.sheet(1).value(2, 1),
        Value::Number(100.),
        "auto_refresh pivot must not refresh while pending_host_start is active"
    );
    assert!(!app.wb.dirty);

    // 3. Once discovery settles (`awaiting_initial_discovery == false` and `pending_host_start == None`),
    //    auto_refresh runs normally.
    app.doc.collab.pending_host_start = None;
    app.tick_pivot_auto_refresh();
    assert_eq!(app.wb.sheet(1).value(2, 1), Value::Number(777.));
}

/// A refresh that is still running, and the sender that lets it finish.
fn held_refresh(app: &mut SheetApp) -> (std::sync::mpsc::Sender<BgModelPivotDone>, BgModelPivotDone) {
    app.sel = (1, 0);
    app.sel_end = app.sel;
    assert!(app.run_pivot_command("PivotRefresh"));
    let done = app.pivot_ui.bg_rx.take().unwrap().recv().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    app.pivot_ui.bg_rx = Some(rx);
    (tx, done)
}

fn type_at(app: &mut SheetApp, at: (u32, u32), text: &str) {
    app.sel = at;
    app.sel_end = at;
    app.begin_edit(Some(text.into()));
    assert!(app.commit_edit(None), "{}", app.status);
}

fn total(app: &SheetApp) -> Value {
    app.wb.sheet(1).value(2, 1)
}

#[test]
fn perf_stalls_undo_during_a_refresh_waits_without_blocking_and_takes_the_refresh_back() {
    let _env = TestEnv::new("pivot-undo-waits");
    let mut app = two_reports_with_pending_source_growth(true);
    let (tx, done) = held_refresh(&mut app);
    // The refresh cannot finish before it is released below, so a blocking wait would hang here.
    app.do_undo(false);
    app.do_undo(true);
    assert_eq!(app.doc.calc.waiting_undo.len(), 2);
    assert!(!app.status.is_empty());
    app.poll_pivot_model_bg();
    assert_eq!((total(&app), app.undo.depth()), (Value::Number(100.), (0, 0)));
    app.doc.calc.waiting_undo.truncate(1);
    tx.send(done).unwrap();
    app.poll_pivot_model_bg();
    assert!(app.doc.calc.waiting_undo.is_empty());
    assert_eq!((total(&app), app.undo.depth()), (Value::Number(100.), (0, 1)));
    app.do_undo(true);
    assert_eq!((total(&app), app.undo.depth()), (Value::Number(8300.), (1, 0)));

    // One that is as good as finished is taken in at once, and both requests keep their order.
    let mut app = two_reports_with_pending_source_growth(true);
    let (tx, done) = held_refresh(&mut app);
    tx.send(done).unwrap();
    app.do_undo(false);
    assert!(app.doc.calc.waiting_undo.is_empty());
    assert_eq!((total(&app), app.undo.depth()), (Value::Number(100.), (0, 1)));
    app.do_undo(true);
    let mut app = two_reports_with_pending_source_growth(true);
    let (tx, done) = held_refresh(&mut app);
    app.do_undo(false);
    app.do_undo(true);
    tx.send(done).unwrap();
    app.poll_pivot_model_bg();
    assert_eq!((total(&app), app.undo.depth()), (Value::Number(8300.), (1, 0)));
}

#[test]
fn perf_stalls_waiting_undo_never_takes_back_a_later_edit_or_reaches_another_document() {
    let _env = TestEnv::new("pivot-undo-waits-elsewhere");
    let mut app = two_reports_with_pending_source_growth(true);
    // An older step, one made while the undo waits, and a refresh that turns out to be void.
    type_at(&mut app, (20, 6), "before");
    let (tx, done) = held_refresh(&mut app);
    app.do_undo(false);
    type_at(&mut app, (21, 6), "after");
    let depth = app.undo.depth();
    drop((tx, done));
    app.poll_pivot_model_bg();
    assert!(app.doc.calc.waiting_undo.is_empty());
    assert_eq!(app.undo.depth(), depth, "{}", app.status);
    assert_eq!(app.wb.sheet(1).value(21, 6), Value::text("after"));
    assert!(app.status.contains("没有撤销") || app.status.contains("Not undone"), "{}", app.status);

    // The request stays with its document.
    let (tx, done) = held_refresh(&mut app);
    app.do_undo(false);
    let (uid, old) = (app.doc_uid, app.undo.depth());
    app.open_in_new_tab(std::path::PathBuf::new());
    assert_ne!(app.doc_uid, uid);
    type_at(&mut app, (0, 0), "other");
    let other = app.undo.depth();
    tx.send(done).unwrap();
    let ctx = egui::Context::default();
    app.poll_pivot_model_bg();
    app.poll_parked_pivot_refreshes(&ctx);
    assert_eq!(app.undo.depth(), other);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("other"));
    let parked = app.workspace.tabs.iter().find_map(|t| match t {
        crate::TabSlot::Parked(d) if d.core.doc_uid == uid => Some(d),
        _ => None,
    }).unwrap();
    assert_eq!(parked.state.calc.waiting_undo.len(), 1);
    app.switch_tab(0);
    assert_eq!(app.doc_uid, uid);
    app.poll_pivot_model_bg();
    assert!(app.doc.calc.waiting_undo.is_empty());
    assert_eq!(app.undo.depth(), (old.0, 1));
    assert_eq!(app.wb.sheet(1).value(21, 6), Value::text("after"));
}
