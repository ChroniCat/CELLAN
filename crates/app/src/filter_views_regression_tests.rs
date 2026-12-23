use super::*;
use crate::app_state::{PageSetupPickState, PageSetupPickTarget};
use crate::data_reorder::Operation;
use crate::structural_ops::{
    ensure_visible, move_axis_headers, page_move, set_rows_hidden_intervals_undoable,
    switch_sheet_view, toggle_detail,
};
use crate::test_env::TestEnv;
use sheetcore::model::{Cell, Sheet, Value};
use sheetcore::sort_filter::Filter;
use sheetcore::table::Table;
use std::collections::HashSet;
use std::sync::Arc;

fn txt(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

fn fml(s: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(s.into()),
    }
}

fn setup_subtotal_aggregate_sheet(app: &mut SheetApp) {
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, num(10.0));
    sh.set(1, 0, num(20.0));
    sh.set(2, 0, num(30.0));
    sh.set(3, 0, num(40.0));
    sh.set(0, 1, fml("=SUBTOTAL(109,A1:A4)"));
    sh.set(1, 1, fml("=AGGREGATE(9,5,A1:A4)"));
    sh.set(2, 1, fml("=AGGREGATE(9,7,A1:A4)"));
    app.recalc_all_and_deps_adaptive();
}

fn assert_subtotal_aggregate_eq(app: &SheetApp, expected: f64, label: &str) {
    let sh = app.wb.sheet(0);
    assert_eq!(sh.value(0, 1), Value::Number(expected), "{label}: SUBTOTAL(109)");
    assert_eq!(sh.value(1, 1), Value::Number(expected), "{label}: AGGREGATE(9,5)");
    assert_eq!(sh.value(2, 1), Value::Number(expected), "{label}: AGGREGATE(9,7)");
}

#[test]
fn item15_manual_hide_unhide_large_span_size_dialog_and_layout_drag_recalc_subtotal_aggregate() {
    let _env = TestEnv::new("item15-manual-hide-subtotal");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    setup_subtotal_aggregate_sheet(&mut app);
    assert_subtotal_aggregate_eq(&app, 100.0, "initial");

    // 1. Normal manual hide & unhide + undo/redo via set_rows_hidden_intervals_undoable
    set_rows_hidden_intervals_undoable(&mut *app, &[(1, 1)], true);
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&1));
    assert_subtotal_aggregate_eq(&app, 80.0, "after manual hide row 1");

    assert!(app.apply_undo(false));
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&1));
    assert_subtotal_aggregate_eq(&app, 100.0, "after undo manual hide");

    assert!(app.apply_undo(true));
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&1));
    assert_subtotal_aggregate_eq(&app, 80.0, "after redo manual hide");

    set_rows_hidden_intervals_undoable(&mut *app, &[(1, 1)], false);
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&1));
    assert_subtotal_aggregate_eq(&app, 100.0, "after manual unhide row 1");

    // 2. Large-span (>200k rows) branch in set_rows_hidden_intervals_undoable
    set_rows_hidden_intervals_undoable(&mut *app, &[(2, 205_000)], true);
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&2));
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&3));
    assert_subtotal_aggregate_eq(&app, 30.0, "after large-span hide 2..=205000");

    set_rows_hidden_intervals_undoable(&mut *app, &[(2, 205_000)], false);
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&2));
    assert_subtotal_aggregate_eq(&app, 100.0, "after large-span unhide 2..=205000");

    // 3. Row-height size_dialog unhiding a manually hidden row recalculates SUBTOTAL/AGGREGATE
    set_rows_hidden_intervals_undoable(&mut *app, &[(1, 1)], true);
    assert_subtotal_aggregate_eq(&app, 80.0, "before size_dialog unhide");
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.dialogs.cell_sheet.size_dlg = Some((false, 24.0));
    ctx.enable_accesskit();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
    let mut ok_pos = None;
    for _ in 0..3 {
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |c| crate::small_dialogs::cell_sheet::size_dialog(&mut *app, c),
        );
        if let Some(upd) = out.platform_output.accesskit_update {
            for (_, node) in &upd.nodes {
                if node.role() == egui::accesskit::Role::Button
                    && matches!(node.label(), Some("确定" | "OK"))
                    && let Some(b) = node.bounds()
                {
                    ok_pos = Some(egui::pos2(
                        ((b.x0 + b.x1) * 0.5) as f32,
                        ((b.y0 + b.y1) * 0.5) as f32,
                    ));
                }
            }
        }
    }
    let ok_pos = ok_pos.expect("size_dialog OK button bounds");
    for pressed in [true, false] {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(ok_pos),
                    egui::Event::PointerButton {
                        pos: ok_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |c| crate::small_dialogs::cell_sheet::size_dialog(&mut *app, c),
        );
    }
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&1));
    assert_subtotal_aggregate_eq(&app, 100.0, "after size_dialog unhide row 1");

    // 4. Layout drag (row height -> 0 hides row; dragging hidden row open unhides row)
    let orig_h = app.wb.sheet(0).rows.size(2);
    app.bind_layout_drag();
    app.interaction.row_drag = Some(AxisDrag {
        anchor: 2,
        targets: Arc::from([(2u32, orig_h)]),
        preview: Some((0.0, Arc::new(app.wb.sheet(0).rows.clone()))),
        start_pos: 100.0,
        start_size: orig_h,
        unhiding: false,
    });
    app.finish_axis_drag(false);
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&2));
    assert_subtotal_aggregate_eq(&app, 70.0, "after row drag hide row 2");

    app.bind_layout_drag();
    app.interaction.row_drag = Some(AxisDrag {
        anchor: 2,
        targets: Arc::from([(2u32, orig_h)]),
        preview: Some((26.0, Arc::new(app.wb.sheet(0).rows.clone()))),
        start_pos: 100.0,
        start_size: 0.0,
        unhiding: true,
    });
    app.finish_axis_drag(false);
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&2));
    assert_subtotal_aggregate_eq(&app, 100.0, "after row drag unhide row 2");
}

#[test]
fn item15_outline_collapse_expand_and_toggle_detail_recalc_subtotal_aggregate_with_undo() {
    let _env = TestEnv::new("item15-outline-toggle-detail");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    setup_subtotal_aggregate_sheet(&mut app);
    {
        let sh = app.wb.sheet_mut(0);
        sh.row_levels.insert(1, 1);
        sh.row_levels.insert(2, 1);
        sh.col_levels.insert(2, 1);
        sh.col_levels.insert(3, 1);
    }
    assert_subtotal_aggregate_eq(&app, 100.0, "initial outline");

    // 1. Outline level collapse / expand (apply_outline_visibility) recalculates SUBTOTAL/AGGREGATE
    app.set_outline_level(true, 1);
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&1));
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&2));
    assert_subtotal_aggregate_eq(&app, 50.0, "after set_outline_level(1)");

    app.set_outline_level(true, 2);
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&1));
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&2));
    assert_subtotal_aggregate_eq(&app, 100.0, "after set_outline_level(2)");

    // 2. toggle_detail on row group commits undoable MetaEdit AND recalculates SUBTOTAL/AGGREGATE
    let depth_before = app.undo.depth();
    app.sel = (1, 0);
    app.sel_end = (2, 0);
    toggle_detail(&mut *app, true);
    assert_eq!(app.undo.depth().0, depth_before.0 + 1);
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&1));
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&2));
    assert_subtotal_aggregate_eq(&app, 50.0, "after toggle_detail(hide=true)");

    assert!(app.apply_undo(false));
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&1));
    assert_subtotal_aggregate_eq(&app, 100.0, "after undo toggle_detail");

    assert!(app.apply_undo(true));
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&1));
    assert_subtotal_aggregate_eq(&app, 50.0, "after redo toggle_detail");

    toggle_detail(&mut *app, false);
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&1));
    assert_subtotal_aggregate_eq(&app, 100.0, "after toggle_detail(hide=false)");

    // 3. toggle_detail on whole-column group is undoable/redoable
    app.sel = (0, 2);
    app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 3);
    toggle_detail(&mut *app, true);
    assert!(app.wb.sheet(0).hidden_cols.contains(&2));
    assert!(app.wb.sheet(0).hidden_cols.contains(&3));
    assert!(app.apply_undo(false));
    assert!(!app.wb.sheet(0).hidden_cols.contains(&2));
    assert!(app.apply_undo(true));
    assert!(app.wb.sheet(0).hidden_cols.contains(&2));
    assert!(app.apply_undo(false));

    // 4. Protected sheet denies toggle_detail cleanly with zero side effects
    let mut prot = sheetcore::protection::SheetProtection::default();
    prot.perms.format_rows = false;
    app.wb.sheet_mut(0).protection = Some(prot);
    let depth_prot = app.undo.depth();
    app.sel = (1, 0);
    app.sel_end = (2, 0);
    toggle_detail(&mut *app, true);
    assert_eq!(app.undo.depth(), depth_prot);
    assert!(!app.wb.sheet(0).hidden_rows_user.contains(&1));
    assert_subtotal_aggregate_eq(&app, 100.0, "protected toggle_detail no-op");
}

#[test]
fn item15_collab_hidden_rows_sync_recalculates_subtotal_and_aggregate_on_peer() {
    let _env = TestEnv::new("item15-collab-hidden-rows");
    let ctx = egui::Context::default();
    let mut peer = SheetApp::new_with_context(&ctx, None);
    setup_subtotal_aggregate_sheet(&mut peer);
    assert_subtotal_aggregate_eq(&peer, 100.0, "peer initial");

    peer.apply_remote_sheet_meta(
        0,
        sheetcore::sync::SheetMetaKind::HiddenRows(vec![(1, true), (2, true)]),
        false,
        false,
        false,
    );
    assert!(peer.wb.sheet(0).hidden_rows_user.contains(&1));
    assert!(peer.wb.sheet(0).hidden_rows_user.contains(&2));
    assert_subtotal_aggregate_eq(&peer, 50.0, "peer after remote HiddenRows hide");

    peer.apply_remote_sheet_meta(
        0,
        sheetcore::sync::SheetMetaKind::HiddenRows(vec![(1, false)]),
        false,
        false,
        false,
    );
    assert!(!peer.wb.sheet(0).hidden_rows_user.contains(&1));
    assert_subtotal_aggregate_eq(&peer, 70.0, "peer after remote HiddenRows unhide");
}

#[test]
fn item17_in_place_advanced_filter_preserved_across_sort_dedup_table_growth_and_recalc() {
    let _env = TestEnv::new("item17-adv-filter-preserve");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        // Table1 in A1:B4 with default unfiltered dropdown
        sh.set(0, 0, txt("Key"));
        sh.set(0, 1, txt("Num"));
        sh.set(1, 0, txt("k1"));
        sh.set(1, 1, num(1.0));
        sh.set(2, 0, txt("k2"));
        sh.set(2, 1, num(2.0));
        sh.set(3, 0, txt("k3"));
        sh.set(3, 1, num(3.0));
        sh.tables.push(Table {
            name: "Table1".into(),
            display: "Table1".into(),
            range: (0, 0, 3, 1),
            header_row: true,
            columns: vec!["Key".into(), "Num".into()],
            filter: Some(Box::new(Filter::new(0, 0, 3, 1))),
            ..Default::default()
        });
        // Data block D1:E5 + criteria G1:G2 (Score > 20 -> hides rows 1 & 3)
        sh.set(0, 3, txt("Name"));
        sh.set(0, 4, txt("Score"));
        for (r, (nm, sc)) in [(1, ("a", 10.0)), (2, ("b", 30.0)), (3, ("c", 15.0)), (4, ("d", 40.0))] {
            sh.set(r, 3, txt(nm));
            sh.set(r, 4, num(sc));
        }
        sh.set(0, 6, txt("Score"));
        sh.set(1, 6, txt(">20"));
        // Separate sortable / dedupable block I1:I5 (overlaps filtered rows 1..=4)
        sh.set(0, 8, txt("Tag"));
        for (r, t) in [(1, "z"), (2, "a"), (3, "a"), (4, "m")] {
            sh.set(r, 8, txt(t));
        }
        // Non-overlapping sortable block I7:I10 (rows 6..=9, below filtered rows 1 & 3)
        sh.set(6, 8, txt("Other"));
        for (r, v) in [(7, 30.0), (8, 10.0), (9, 20.0)] {
            sh.set(r, 8, num(v));
        }
    }

    app.wb
        .run_in_place_advanced_filter(0, (0, 3, 4, 4), Some((0, 6, 1, 6)), false)
        .unwrap();
    assert!(app.wb.has_in_place_advanced_filter(0));
    let adv_hidden = app.wb.sheet(0).hidden_rows.clone();
    assert!(adv_hidden.contains(&1) && adv_hidden.contains(&3) && !adv_hidden.contains(&2));

    // 1. Direct recalc_filter_hidden preserves active in-place advanced filter
    app.recalc_filter_hidden();
    assert_eq!(app.wb.sheet(0).hidden_rows, adv_hidden);

    // 2a. Vertical sort overlapping active in-place advanced filter rows is rejected with zero side effects
    let gen_before_reject = app.doc_gen;
    app.run_reorder(
        (0, 8, 4, 8),
        Operation::Rows {
            col: 8,
            asc: true,
            detect_header: true,
        },
    );
    assert_eq!(app.doc_gen, gen_before_reject, "overlapping sort must not mutate workbook");
    assert_eq!(app.wb.sheet(0).value(1, 8), Value::Text("z".into()));
    assert_eq!(app.wb.sheet(0).value(2, 8), Value::Text("a".into()));
    assert_eq!(app.wb.sheet(0).hidden_rows, adv_hidden);
    assert!(app.wb.sheet(0).in_place_advanced_filter);

    // 2b. Vertical sort on non-overlapping rows (I7:I10) succeeds, preserves active in-place advanced filter, and undoes cleanly
    app.run_reorder(
        (6, 8, 9, 8),
        Operation::Rows {
            col: 8,
            asc: true,
            detect_header: true,
        },
    );
    assert_eq!(app.wb.sheet(0).value(7, 8), Value::Number(10.0));
    assert_eq!(app.wb.sheet(0).value(8, 8), Value::Number(20.0));
    assert_eq!(app.wb.sheet(0).value(9, 8), Value::Number(30.0));
    assert_eq!(app.wb.sheet(0).hidden_rows, adv_hidden);
    assert!(app.wb.sheet(0).in_place_advanced_filter);
    assert!(app.apply_undo(false), "undo non-overlapping sort");
    assert_eq!(app.wb.sheet(0).value(7, 8), Value::Number(30.0));
    assert_eq!(app.wb.sheet(0).hidden_rows, adv_hidden);
    assert!(app.wb.sheet(0).in_place_advanced_filter);

    // 3. Remove Duplicates preserves active in-place advanced filter
    app.run_reorder(
        (0, 8, 4, 8),
        Operation::Dedup {
            cols: vec![8],
            header: true,
            total_data_rows: 4,
        },
    );
    assert_eq!(app.wb.sheet(0).hidden_rows, adv_hidden);

    // 4. Table auto-growth on Table1 preserves active in-place advanced filter
    app.sel = (4, 0);
    app.sel_end = (4, 0);
    app.begin_edit(Some("k4".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).tables[0].range, (0, 0, 4, 1));
    assert_eq!(app.wb.sheet(0).hidden_rows, adv_hidden);

    // 5. Offline table with ACTIVE filter (no in-place adv filter): growth hides non-match & undo unhides!
    let mut app2 = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app2.wb.sheet_mut(0);
        sh.set(0, 0, txt("Kind"));
        sh.set(1, 0, txt("keep"));
        let mut f = Filter::new(0, 0, 1, 0);
        f.allows.insert(0, ["keep".to_string()].into_iter().collect());
        sh.tables.push(Table {
            name: "Filtered".into(),
            display: "Filtered".into(),
            range: (0, 0, 1, 0),
            header_row: true,
            columns: vec!["Kind".into()],
            filter: Some(Box::new(f)),
            ..Default::default()
        });
    }
    app2.sel = (2, 0);
    app2.sel_end = (2, 0);
    app2.begin_edit(Some("drop".into()));
    assert!(app2.commit_edit(None));
    assert_eq!(app2.wb.sheet(0).tables[0].range, (0, 0, 2, 0));
    assert!(app2.wb.sheet(0).hidden_rows.contains(&2), "grown non-matching row must be hidden");
    assert!(app2.apply_undo(false));
    assert_eq!(app2.wb.sheet(0).tables[0].range, (0, 0, 1, 0));
    assert!(!app2.wb.sheet(0).hidden_rows.contains(&2), "undoing table growth must unhide dropped row");

    // 6. Coexisting active filtered Table + overlapping in-place Advanced Filter applied via UI
    //    command (with undo/redo): survives Sort/Dedup/Table-growth/recalc, and Undo clears the
    //    flag so subsequent ordinary table-filter refreshes work normally again.
    let mut app3 = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app3.wb.sheet_mut(0);
        // Active table in A1:A5 hiding rows 1 & 3 ("skip")
        sh.set(0, 0, txt("Tag"));
        for (r, tag) in [(1, "skip"), (2, "keep"), (3, "skip"), (4, "keep")] {
            sh.set(r, 0, txt(tag));
        }
        let mut tf = Filter::new(0, 0, 4, 0);
        tf.allows.insert(0, ["keep".to_string()].into_iter().collect());
        sh.tables.push(Table {
            name: "ActiveTbl".into(),
            display: "ActiveTbl".into(),
            range: (0, 0, 4, 0),
            header_row: true,
            columns: vec!["Tag".into()],
            filter: Some(Box::new(tf)),
            ..Default::default()
        });
        // Data C1:C5 + criteria E1:E2 (Area = East -> hides rows 2 & 3, both inside ActiveTbl 1..=4)
        sh.set(0, 2, txt("Area"));
        for (r, area) in [(1, "East"), (2, "West"), (3, "West"), (4, "East")] {
            sh.set(r, 2, txt(area));
        }
        sh.set(0, 4, txt("Area"));
        sh.set(1, 4, txt("East"));
        // Separate sortable/dedupable block G1:G5 (overlaps filtered rows 1..=3)
        sh.set(0, 6, txt("Note"));
        for (r, v) in [(1, "z"), (2, "a"), (3, "a"), (4, "m")] {
            sh.set(r, 6, txt(v));
        }
        // Non-overlapping sortable block G7:G10 (rows 6..=9, below filtered rows 1..=3)
        sh.set(6, 6, txt("Tail"));
        for (r, v) in [(7, 30.0), (8, 10.0), (9, 20.0)] {
            sh.set(r, 6, num(v));
        }
    }
    app3.recalc_filter_hidden();
    assert_eq!(app3.wb.sheet(0).hidden_rows.intervals(), &[(1, 1), (3, 3)]);
    assert!(!app3.wb.sheet(0).in_place_advanced_filter);

    app3.apply_adv_filter_dlg(&crate::AdvFilterDlg {
        list_range: "C1:C5".into(),
        criteria_range: "E1:E2".into(),
        copy_to: String::new(),
        in_place: true,
        unique_only: false,
        msg: String::new(),
    })
    .unwrap();
    assert!(app3.wb.sheet(0).in_place_advanced_filter);
    assert_eq!(app3.wb.sheet(0).hidden_rows.intervals(), &[(1, 3)]);

    // Direct recalc preserves the overlapping in-place Advanced Filter; overlapping sort G1:G5 is rejected cleanly.
    app3.recalc_filter_hidden();
    assert_eq!(app3.wb.sheet(0).hidden_rows.intervals(), &[(1, 3)]);
    let app3_gen_before_reject = app3.doc_gen;
    app3.run_reorder(
        (0, 6, 4, 6),
        Operation::Rows {
            col: 6,
            asc: true,
            detect_header: true,
        },
    );
    assert_eq!(app3.doc_gen, app3_gen_before_reject, "overlapping vertical sort must reject cleanly");
    assert_eq!(app3.wb.sheet(0).value(1, 6), Value::Text("z".into()));
    assert_eq!(app3.wb.sheet(0).hidden_rows.intervals(), &[(1, 3)]);
    assert!(app3.wb.sheet(0).in_place_advanced_filter);

    // Non-overlapping vertical sort (G7:G10) succeeds, preserves hidden_rows & flag, and undoes before AdvFilter.
    app3.run_reorder(
        (6, 6, 9, 6),
        Operation::Rows {
            col: 6,
            asc: true,
            detect_header: true,
        },
    );
    assert_eq!(app3.wb.sheet(0).value(7, 6), Value::Number(10.0));
    assert_eq!(app3.wb.sheet(0).value(9, 6), Value::Number(30.0));
    assert_eq!(app3.wb.sheet(0).hidden_rows.intervals(), &[(1, 3)]);
    assert!(app3.apply_undo(false), "undo sort");
    assert_eq!(app3.wb.sheet(0).value(7, 6), Value::Number(30.0));
    assert_eq!(app3.wb.sheet(0).hidden_rows.intervals(), &[(1, 3)]);

    // Undo the in-place Advanced Filter itself -> flag clears and normal table refreshes resume!
    assert!(app3.apply_undo(false), "undo advanced filter");
    assert!(!app3.wb.sheet(0).in_place_advanced_filter);
    assert_eq!(app3.wb.sheet(0).hidden_rows.intervals(), &[(1, 1), (3, 3)]);
    app3.wb.sheet_mut(0).set(1, 0, txt("keep"));
    app3.recalc_filter_hidden();
    assert_eq!(
        app3.wb.sheet(0).hidden_rows.intervals(),
        &[(3, 3)],
        "after undoing advanced filter, ordinary table filter refresh must unhide row 1"
    );

    // Restore row 1 and Redo the in-place Advanced Filter -> protection resumes!
    app3.wb.sheet_mut(0).set(1, 0, txt("skip"));
    app3.recalc_filter_hidden();
    assert!(app3.apply_undo(true), "redo advanced filter");
    assert!(app3.wb.sheet(0).in_place_advanced_filter);
    assert_eq!(app3.wb.sheet(0).hidden_rows.intervals(), &[(1, 3)]);
    app3.recalc_filter_hidden();
    assert_eq!(app3.wb.sheet(0).hidden_rows.intervals(), &[(1, 3)]);
}

#[test]
fn item17_ordinary_filtered_table_updates_and_unhides_from_non_empty_hidden_rows() {
    let _env = TestEnv::new("item17-ordinary-table-filter-unhide");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, txt("Kind"));
        sh.set(0, 1, txt("Amt"));
        for (r, (k, a)) in [
            (1, ("keep", 1.0)),
            (2, ("drop", 10.0)),
            (3, ("drop", 10.0)),
            (4, ("keep", 1.0)),
            (5, ("keep", 2.0)),
        ] {
            sh.set(r, 0, txt(k));
            sh.set(r, 1, num(a));
        }
        let mut f = Filter::new(0, 0, 5, 1);
        // Allow only "keep" so visible-row Dedup clearing trailing row 5 also refreshes hidden_rows.
        f.allows.insert(0, ["keep".to_string()].into_iter().collect());
        sh.tables.push(Table {
            name: "Sales".into(),
            display: "Sales".into(),
            range: (0, 0, 5, 1),
            header_row: true,
            columns: vec!["Kind".into(), "Amt".into()],
            filter: Some(Box::new(f)),
            ..Default::default()
        });
    }

    // Start with non-empty hidden_rows = {2, 3} on an ordinary filtered Excel Table.
    app.recalc_filter_hidden();
    assert!(app.wb.sheet(0).ordinary_filter().is_none());
    assert!(!app.wb.sheet(0).in_place_advanced_filter);
    assert_eq!(app.wb.sheet(0).hidden_rows.intervals(), &[(2, 3)]);

    // 1. Remove Duplicates (#26 preserves filter-hidden rows {2,3} in-place while deduplicating
    //    visible rows {1,4,5}: row 4 gets ("keep", 2) and row 5 becomes blank -> hidden_rows updates
    //    to {2, 3, 5}, proving ordinary filtered tables still refresh instead of being mistaken for AdvFilter).
    app.run_reorder(
        (0, 0, 5, 1),
        Operation::Dedup {
            cols: vec![0, 1],
            header: true,
            total_data_rows: 5,
        },
    );
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("drop".into()));
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Text("drop".into()));
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::Number(2.0));
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::Empty);
    assert_eq!(
        app.wb.sheet(0).hidden_rows.intervals(),
        &[(2, 3), (5, 5)],
        "Dedup on ordinary filtered table must preserve hidden rows {{2,3}} and refresh filter for cleared row 5"
    );

    // 2. Sort shifts hidden rows {2, 3} -> {1, 2} ("drop" < "keep"):
    //    row 3 becomes visible and row 1 becomes hidden!
    app.run_reorder(
        (0, 0, 4, 1),
        Operation::Rows {
            col: 0,
            asc: true,
            detect_header: true,
        },
    );
    assert_eq!(
        app.wb.sheet(0).hidden_rows.intervals(),
        &[(1, 2), (5, 5)],
        "Sort shifting hidden rows from {{2,3}} to {{1,2}} must unhide row 3 and hide row 1"
    );

    // 3. Direct cell edit shrinking {1, 2, 5} -> {2, 5} (strict subset) + recalc_filter_hidden:
    app.wb.sheet_mut(0).set(1, 0, txt("keep"));
    app.recalc_filter_hidden();
    assert_eq!(
        app.wb.sheet(0).hidden_rows.intervals(),
        &[(2, 2), (5, 5)],
        "subset shrink via cell edit + recalc_filter_hidden must unhide row 1"
    );

    // 4. Shrinking table range so previously hidden row 5 lies outside active table range:
    {
        let sh = app.wb.sheet_mut(0);
        sh.tables[0].range = (0, 0, 3, 1);
        sh.tables[0].sync_filter_bounds();
    }
    app.recalc_filter_hidden();
    assert_eq!(
        app.wb.sheet(0).hidden_rows.intervals(),
        &[(2, 2)],
        "shrinking table range must unhide row 5 that now lies outside the table"
    );

    // 5. Clearing last active table filter criteria + recalc_filter_hidden must unhide ALL rows!
    app.wb
        .sheet_mut(0)
        .tables[0]
        .filter
        .as_deref_mut()
        .unwrap()
        .clear_all_criteria();
    app.recalc_filter_hidden();
    assert!(
        app.wb.sheet(0).hidden_rows.is_empty(),
        "clearing last active table filter + recalc_filter_hidden must unhide all rows: {:?}",
        app.wb.sheet(0).hidden_rows.intervals()
    );
}

#[test]
fn item20_row_header_drag_move_blocks_intersecting_filter_hidden_rows_and_allows_disjoint() {
    let _env = TestEnv::new("item20-row-drag-filter");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, txt("Cat"));
        for (r, v) in [
            (1, "Keep"),
            (2, "Hide"),
            (3, "Keep"),
            (4, "Hide"),
            (5, "Keep"),
            (7, "Free1"),
            (8, "Free2"),
        ] {
            sh.set(r, 0, txt(v));
        }
        let mut f = Filter::new(0, 0, 5, 0);
        f.allows.insert(0, ["Keep".to_string()].into_iter().collect());
        sh.filter = Some(f);
    }
    app.recalc_filter_hidden();
    let hidden_before = app.wb.sheet(0).hidden_rows.clone();
    assert!(hidden_before.contains(&2) && hidden_before.contains(&4));
    let depth_before = app.undo.depth();

    // 1. Moving rows 1..=2 downward to before row 5 intersects hidden rows 2 & 4 -> blocked!
    assert!(!move_axis_headers(&mut *app, true, 1, 2, 5));
    assert_eq!(app.wb.sheet(0).hidden_rows, hidden_before);
    assert_eq!(app.undo.depth(), depth_before);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("Keep".into()));

    // 2. Moving visible row 3 upward to before row 1 crosses hidden row 2 -> blocked!
    assert!(!move_axis_headers(&mut *app, true, 3, 1, 1));
    assert_eq!(app.wb.sheet(0).hidden_rows, hidden_before);
    assert_eq!(app.undo.depth(), depth_before);

    // 3. Disjoint row move outside hidden_rows (rows 7..=8) succeeds and leaves filter hidden_rows intact!
    assert!(move_axis_headers(&mut *app, true, 7, 1, 9));
    assert_eq!(app.wb.sheet(0).value(7, 0), Value::Text("Free2".into()));
    assert_eq!(app.wb.sheet(0).value(8, 0), Value::Text("Free1".into()));
    assert_eq!(app.wb.sheet(0).hidden_rows, hidden_before);

    // 4. Column drag-move is unaffected by row filter hidden_rows
    app.wb.sheet_mut(0).set(0, 2, txt("ColC"));
    app.wb.sheet_mut(0).set(0, 3, txt("ColD"));
    assert!(move_axis_headers(&mut *app, false, 2, 1, 4));
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Text("ColD".into()));
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("ColC".into()));
}

#[test]
fn item22_side_by_side_tables_and_large_100k_non_cascading_formatted_dropdown() {
    let _env = TestEnv::new("item22-side-by-side-and-100k-fmt");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // Part A (#22b): Side-by-side tables (both sync and >2048-row async dropdown paths)
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, txt("L"));
        sh.set(0, 2, txt("R"));
        for r in 1..=2100u32 {
            let keep = r <= 2;
            sh.set(r, 0, txt(if keep { "Keep" } else { "Drop" }));
            sh.set(r, 2, txt(if keep { "VisibleOnly" } else { "HiddenByLeft" }));
        }
        let mut f_left = Filter::new(0, 0, 2100, 0);
        f_left.allows.insert(0, ["Keep".to_string()].into_iter().collect());
        sh.tables.push(Table {
            name: "LeftLarge".into(),
            display: "LeftLarge".into(),
            range: (0, 0, 2100, 0),
            header_row: true,
            columns: vec!["L".into()],
            filter: Some(Box::new(f_left)),
            ..Default::default()
        });
        sh.tables.push(Table {
            name: "RightLarge".into(),
            display: "RightLarge".into(),
            range: (0, 2, 2100, 2),
            header_row: true,
            columns: vec!["R".into()],
            filter: Some(Box::new(Filter::new(0, 2, 2100, 2))),
            ..Default::default()
        });
    }
    app.recalc_filter_hidden();
    // Async >2048-row path with wake = Some(ctx)
    let mut popup = FilterPopup::open_for_range_in_workbook(
        &app.wb,
        0,
        app.doc_gen,
        (0, 2, 2100, 2),
        2,
        egui::pos2(80.0, 60.0),
        Some(ctx.clone()),
    )
    .expect("right popup");
    if let Some(rx) = popup.loading.take() {
        popup.list = rx.recv().expect("bg cascading choices");
    }
    assert_eq!(popup.list.items, vec![("VisibleOnly".to_string(), true)]);
    assert_eq!(popup.list.counts, vec![2]);

    // Sync (<= 2048 rows) side-by-side table popup must ALSO exclude sibling-hidden rows
    // from `st.meta` (dates & fill colors), not just from the value list.
    {
        let mut app_sync = SheetApp::new_with_context(&ctx, None);
        let st_vis = app_sync.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            fill: Some([0x22, 0x88, 0x44]),
            ..Default::default()
        });
        let st_hid = app_sync.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            fill: Some([0xCC, 0x33, 0x22]),
            ..Default::default()
        });
        {
            let sh = app_sync.wb.sheet_mut(0);
            sh.set(0, 0, txt("L"));
            sh.set(0, 2, txt("DateCol"));
            sh.set(1, 0, txt("Keep"));
            sh.set(1, 2, num(46023.0)); // 2026-01-01
            sh.set_style(1, 2, st_vis);
            sh.set(2, 0, txt("Drop"));
            sh.set(2, 2, num(46054.0)); // 2026-02-01
            sh.set_style(2, 2, st_hid);

            let mut f_left = Filter::new(0, 0, 2, 0);
            f_left.allows.insert(0, ["Keep".to_string()].into_iter().collect());
            sh.tables.push(Table {
                name: "LeftSync".into(),
                display: "LeftSync".into(),
                range: (0, 0, 2, 0),
                header_row: true,
                columns: vec!["L".into()],
                filter: Some(Box::new(f_left)),
                ..Default::default()
            });
            sh.tables.push(Table {
                name: "RightSync".into(),
                display: "RightSync".into(),
                range: (0, 2, 2, 2),
                header_row: true,
                columns: vec!["DateCol".into()],
                filter: Some(Box::new(Filter::new(0, 2, 2, 2))),
                ..Default::default()
            });
        }
        app_sync.recalc_filter_hidden();
        let sync_popup = FilterPopup::open_for_range_in_workbook(
            &app_sync.wb,
            0,
            app_sync.doc_gen,
            (0, 2, 2, 2),
            2,
            egui::pos2(80.0, 60.0),
            None,
        )
        .expect("sync right popup");
        assert!(sync_popup.loading.is_none() && sync_popup.meta_loading.is_none());
        app_sync.dialogs.data.filter_popup = Some(sync_popup);
        let _ = ctx.run(Default::default(), |ctx| {
            app_sync.filter_dialog(ctx);
        });
        let pop = app_sync
            .dialogs
            .data
            .filter_popup
            .as_ref()
            .expect("sync popup stays open");
        let meta = pop.meta.as_ref().expect("sync filter_dialog populates st.meta");
        assert_eq!(
            meta.dates.len(),
            1,
            "sync popup meta dates must exclude sibling-hidden row: {:?}",
            meta.dates
        );
        let months_2026 = meta
            .dates
            .get(&2026)
            .expect("visible row year 2026 must appear in sync popup meta");
        assert_eq!(
            months_2026.keys().copied().collect::<Vec<_>>(),
            vec![1],
            "only visible row month (Jan) must appear, not sibling-hidden Feb: {:?}",
            months_2026
        );
        assert_eq!(
            months_2026[&1].iter().copied().collect::<Vec<_>>(),
            vec![1],
            "only visible row day (2026-01-01) must appear in sync popup meta"
        );
        assert!(
            meta.fill_colors.contains(&Some([0x22, 0x88, 0x44])),
            "visible fill color must appear in sync popup meta: {:?}",
            meta.fill_colors
        );
        assert!(
            !meta.fill_colors.contains(&Some([0xCC, 0x33, 0x22])),
            "sibling-hidden fill color must NOT appear in sync popup meta: {:?}",
            meta.fill_colors
        );
    }

    // Part B (#22c): >100k-row non-cascading dropdown preserves date/percent/currency/2-dec formatting
    let mut app_big = SheetApp::new_with_context(&ctx, None);
    let fmt_date = app_big.wb.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    let fmt_pct = app_big.wb.styles.intern(sheetcore::style::CellStyle {
        format: "0%".into(),
        ..Default::default()
    });
    let fmt_curr = app_big.wb.styles.intern(sheetcore::style::CellStyle {
        format: "$#,##0.00".into(),
        ..Default::default()
    });
    let fmt_2dec = app_big.wb.styles.intern(sheetcore::style::CellStyle {
        format: "0.00".into(),
        ..Default::default()
    });
    let expected_date = sheetcore::style::format_value_in(
        app_big.wb.date_system,
        &Value::Number(46095.0),
        "yyyy-mm-dd",
    );
    {
        let sh = app_big.wb.sheet_mut(0);
        sh.set(0, 0, txt("BigCol"));
        sh.set(1, 0, num(46095.0));
        sh.set_style(1, 0, fmt_date);
        sh.set(2, 0, num(0.15));
        sh.set_style(2, 0, fmt_pct);
        sh.set(3, 0, num(1234.5));
        sh.set_style(3, 0, fmt_curr);
        sh.set(4, 0, num(1.001));
        sh.set_style(4, 0, fmt_2dec);
        sh.set(5, 0, num(1.004));
        sh.set_style(5, 0, fmt_2dec);
        sh.set(105_000, 0, num(1.004));
        sh.set_style(105_000, 0, fmt_2dec);
        sh.filter = Some(Filter::new(0, 0, 105_000, 0));
    }
    let popup_big = FilterPopup::open_for_range_in_workbook(
        &app_big.wb,
        0,
        app_big.doc_gen,
        (0, 0, 105_000, 0),
        0,
        egui::pos2(80.0, 60.0),
        None,
    )
    .expect("105k popup");
    assert!(
        !popup_big.use_cascading,
        ">100k rows with no other active filter must exercise non-cascading styled path"
    );
    let pairs: Vec<(&str, u32)> = popup_big
        .list
        .items
        .iter()
        .zip(&popup_big.list.counts)
        .map(|((k, _), &c)| (k.as_str(), c))
        .collect();
    assert!(pairs.contains(&(expected_date.as_str(), 1)), "date formatted: {pairs:?}");
    assert!(pairs.contains(&("15%", 1)), "percent formatted: {pairs:?}");
    assert!(pairs.contains(&("$1,234.50", 1)), "currency formatted: {pairs:?}");
    assert_eq!(
        pairs.iter().filter(|&&(k, _)| k == "1.00").count(),
        1,
        "1.001 & 1.004 must deduplicate into one '1.00' item"
    );
    assert!(pairs.contains(&("1.00", 3)), "1.00 count across rows 4, 5, 105000: {pairs:?}");
    assert!(
        !pairs.iter().any(|&(k, _)| k == "46095" || k == "0.15" || k == "1.001" || k == "1.004"),
        "raw serials must not leak into >100k dropdown: {pairs:?}"
    );
}

#[test]
fn item22d_formatted_display_duplicate_checkbox_toggle_filter_by_cell_and_roundtrip() {
    let env = TestEnv::new("item22d-fmt-dup-ui-roundtrip");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let fmt_2dec = app.wb.styles.intern(sheetcore::style::CellStyle {
        format: "0.00".into(),
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, txt("Price"));
        sh.set(1, 0, num(1.001));
        sh.set_style(1, 0, fmt_2dec);
        sh.set(2, 0, num(1.004));
        sh.set_style(2, 0, fmt_2dec);
        sh.set(3, 0, num(2.0));
        sh.set_style(3, 0, fmt_2dec);
        sh.set(4, 0, num(1.0)); // General -> "1"
        sh.filter = Some(Filter::new(0, 0, 4, 0));
    }

    // 1. Dropdown shows a SINGLE "1.00" with count 2 (no visually identical duplicate checkboxes)
    let popup = FilterPopup::open_for_range_in_workbook(
        &app.wb,
        0,
        app.doc_gen,
        (0, 0, 4, 0),
        0,
        egui::pos2(80.0, 60.0),
        None,
    )
    .expect("popup");
    let pairs: Vec<(&str, u32)> = popup
        .list
        .items
        .iter()
        .zip(&popup.list.counts)
        .map(|((k, _), &c)| (k.as_str(), c))
        .collect();
    assert_eq!(pairs, vec![("1", 1), ("1.00", 2), ("2.00", 1)]);

    // 2. filter_by_cell_value on 1.001 ("1.00") keeps BOTH 1.001 (row 1) and 1.004 (row 2)
    app.sel = (1, 0);
    app.sel_end = (1, 0);
    app.filter_by_cell_value();
    let sh = app.wb.sheet(0);
    assert_eq!(
        sh.filter.as_ref().unwrap().allows.get(&0),
        Some(&HashSet::from(["1.00".to_string()]))
    );
    assert!(!sh.hidden_rows.contains(&1) && !sh.hidden_rows.contains(&2));
    assert!(sh.hidden_rows.contains(&3) && sh.hidden_rows.contains(&4));

    // 3. Reopening popup reflects "1.00" checked, others unchecked
    let popup2 = FilterPopup::open_for_range_in_workbook(
        &app.wb,
        0,
        app.doc_gen,
        (0, 0, 4, 0),
        0,
        egui::pos2(80.0, 60.0),
        None,
    )
    .expect("popup2");
    assert_eq!(
        popup2.list.items,
        vec![
            ("1".to_string(), false),
            ("1.00".to_string(), true),
            ("2.00".to_string(), false),
        ]
    );

    // 4. XLSX save & reopen roundtrip keeps consistent allows & hidden_rows
    let path = env.path("item22d_roundtrip.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reloaded = sheetcore::xlsx::load(&path).unwrap();
    let rf = reloaded.sheet(0).filter.as_ref().expect("filter preserved");
    assert_eq!(rf.allows.get(&0), Some(&HashSet::from(["1.00".to_string()])));
    assert_eq!(
        rf.hidden_row_intervals_in_workbook(&reloaded, 0),
        app.wb.sheet(0).hidden_rows
    );
}

#[test]
fn item23a_page_layout_and_page_break_preview_ensure_visible_and_page_move_use_page_geo() {
    let _env = TestEnv::new("item23a-page-mode-scroll");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..140u32 {
            sh.set(r, 0, txt(&format!("R{r}")));
            sh.set(r, 15, num(r as f64));
        }
        sh.page.print_area = Some((5, 2, 130, 15));
    }
    app.interaction.last_view = egui::vec2(720.0, 460.0);
    app.doc.view.zoom = 1.25;

    for view_mode in [1u8, 2u8] {
        app.doc.view.view_mode = view_mode;
        app.doc.view.scroll = egui::Vec2::ZERO;
        let (cols, rows) = app.view_axes();
        let geo = PageGeo::compute(
            app.wb.sheet(0),
            &cols,
            &rows,
            view_mode,
            app.doc.view.zoom,
        )
        .expect("PageGeo in page mode");

        // Scroll to deep cell (85, 12) and verify its PageGeo pixel rect lands inside the viewport
        app.sel = (85, 12);
        app.sel_end = (85, 12);
        ensure_visible(&mut *app);
        let y0 = geo.to_page_y(rows.pos(85));
        let y1 = y0 + rows.size(85) * geo.scale;
        let x0 = geo.to_page_x(cols.pos(12));
        let x1 = x0 + cols.size(12) * geo.scale;
        let vh = (app.interaction.last_view.y - HEAD_H).max(44.0);
        let vw = (app.interaction.last_view.x - HEAD_W).max(40.0);
        assert!(
            y0 >= app.doc.view.scroll.y - 1.0 && y1 <= app.doc.view.scroll.y + vh + 1.0,
            "mode={view_mode}: y=[{y0},{y1}] not inside scroll.y={}..{}",
            app.doc.view.scroll.y,
            app.doc.view.scroll.y + vh
        );
        assert!(
            x0 >= app.doc.view.scroll.x - 1.0 && x1 <= app.doc.view.scroll.x + vw + 1.0,
            "mode={view_mode}: x=[{x0},{x1}] not inside scroll.x={}..{}",
            app.doc.view.scroll.x,
            app.doc.view.scroll.x + vw
        );

        // page_move down & up from row 5 (print_area origin) advances in PageGeo coordinates
        app.sel = (5, 2);
        app.sel_end = (5, 2);
        app.doc.view.scroll = egui::Vec2::ZERO;
        let y_start = geo.to_page_y(rows.pos(5));
        page_move(&mut *app, true, false);
        let r_after_down = app.sel.0;
        assert!(r_after_down > 5, "mode={view_mode}: page_move down must advance past row 5");
        let y_down = geo.to_page_y(rows.pos(r_after_down));
        assert!(
            y_down > y_start + vh * 0.5,
            "mode={view_mode}: page_move down moved only {}px (vh={vh})",
            y_down - y_start
        );

        page_move(&mut *app, false, false);
        assert!(
            app.sel.0 < r_after_down,
            "mode={view_mode}: page_move up must move back from {r_after_down}, got {}",
            app.sel.0
        );
    }
}

#[test]
fn item24a_active_drag_name_box_label_counts_only_visible_rows_and_cols() {
    let _env = TestEnv::new("item24a-name-box-visible-drag");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let _ = ctx.run(egui::RawInput::default(), |_| {});
    let mut app = SheetApp::new_with_context(&ctx, None);
    crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    {
        let sh = app.wb.sheet_mut(0);
        sh.hidden_rows.insert(1);
        sh.hidden_rows.insert(3);
        sh.hidden_rows_user.insert(5);
        sh.hidden_cols.insert(1);
    }
    let _ = app.view_axes(); // warm view_axes_cache

    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 720.0));
    let run_bar_with_pointer_down = |app: &mut SheetApp| -> Vec<String> {
        let pos = egui::pos2(300.0, 300.0);
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |c| {
                let _ = crate::frame_pipeline::update_phase3_top_chrome_and_formula_bar(app, c);
            },
        );
        out.shapes
            .iter()
            .filter_map(|s| {
                if let egui::Shape::Text(t) = &s.shape {
                    Some(t.galley.text().to_string())
                } else {
                    None
                }
            })
            .collect()
    };

    // 1. Range drag over (0,0)..=(6,3): 7 rows - 3 hidden = 4 visible rows; 4 cols - 1 hidden = 3 visible cols
    app.sel = (0, 0);
    app.sel_end = (6, 3);
    app.interaction.grid_press = Some((0, 0));
    app.interaction.grid_press_mode = crate::grid::GridPressMode::Replace { anchor: (0, 0) };
    let texts = run_bar_with_pointer_down(&mut app);
    assert!(
        texts.iter().any(|t| t == "4行 × 3列"),
        "Name Box must show visible drag count '4行 × 3列', got {texts:?}"
    );
    assert!(!texts.iter().any(|t| t == "7行 × 4列"));

    // 2. Row header drag over rows 0..=6 -> "4行"
    app.interaction.grid_press = None;
    app.interaction.header_sel_drag = Some(crate::grid::HeaderSelDrag {
        is_row: true,
        anchor: 0,
        deselect: None,
        last_cur: Some(6),
    });
    let texts_r = run_bar_with_pointer_down(&mut app);
    assert!(
        texts_r.iter().any(|t| t == "4行"),
        "Row header drag must show '4行', got {texts_r:?}"
    );

    // 3. Column header drag over cols 0..=3 -> "3列"
    app.interaction.header_sel_drag = Some(crate::grid::HeaderSelDrag {
        is_row: false,
        anchor: 0,
        deselect: None,
        last_cur: Some(3),
    });
    let texts_c = run_bar_with_pointer_down(&mut app);
    assert!(
        texts_c.iter().any(|t| t == "3列"),
        "Col header drag must show '3列', got {texts_c:?}"
    );

    // 4. Vertical fill drag expanding to row 6 -> "4行 × 3列"
    app.interaction.header_sel_drag = None;
    app.sel = (0, 0);
    app.sel_end = (2, 3);
    app.interaction.fill_drag = Some((0, 6, 3));
    let texts_f = run_bar_with_pointer_down(&mut app);
    assert!(
        texts_f.iter().any(|t| t == "4行 × 3列"),
        "Fill drag must show '4行 × 3列', got {texts_f:?}"
    );
}

#[test]
fn item24b_autofit_skips_hidden_rows_user_hidden_cols_and_hidden_rows_in_col_measure() {
    let _env = TestEnv::new("item24b-autofit-hidden");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let _ = ctx.run(egui::RawInput::default(), |_| {});
    let mut app = SheetApp::new_with_context(&ctx, None);
    let wrap_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        wrap: true,
        ..Default::default()
    });
    let long_line = "W".repeat(80);
    let multiline = "Line1\nLine2\nLine3\nLine4";
    {
        let sh = app.wb.sheet_mut(0);
        // Col 0: short visible text on row 0 & 3, huge text on filtered row 1 & manually hidden row 2
        sh.set(0, 0, txt("Hi"));
        sh.set(1, 0, txt(&long_line));
        sh.set(2, 0, txt(&long_line));
        sh.set(3, 0, txt("Ok"));
        // Col 1 (hidden column): custom width 42.0 with long text
        sh.set(0, 1, txt(&long_line));
        sh.cols.set(1, 42.0);
        sh.hidden_cols.insert(1);
        // Col 2 (visible column): medium text
        sh.set(0, 2, txt("HelloWorld"));
        // Rows 0..=3 multiline for row autofit; custom height 33.0 on hidden rows 1 & 2
        for r in 0..=3u32 {
            sh.set(r, 4, txt(multiline));
            sh.set_style(r, 4, wrap_sid);
        }
        sh.rows.set(1, 33.0);
        sh.rows.set(2, 33.0);
        sh.hidden_rows.insert(1);
        sh.hidden_rows_user.insert(2);
    }

    // 1. Multi-column autofit skips hidden col 1 AND ignores hidden rows 1 & 2 when measuring col 0
    app.sel = (0, 0);
    app.sel_end = (3, 2);
    app.autofit_sel_cols(&ctx);
    let sh = app.wb.sheet(0);
    assert!(
        (sh.cols.size(1) - 42.0).abs() < 0.01,
        "hidden col 1 width must stay 42.0, got {}",
        sh.cols.size(1)
    );
    assert!(
        sh.cols.size(0) < 120.0,
        "col 0 width must ignore 80-char hidden rows 1 & 2, got {}",
        sh.cols.size(0)
    );

    // 2. Single hidden column autofit is skipped
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.autofit_sel_cols(&ctx);
    assert!((app.wb.sheet(0).cols.size(1) - 42.0).abs() < 0.01);

    // 3. Multi-row autofit skips BOTH hidden_rows (row 1) AND hidden_rows_user (row 2)
    app.sel = (0, 4);
    app.sel_end = (3, 4);
    app.autofit_sel_rows(&ctx);
    let sh = app.wb.sheet(0);
    assert!(
        (sh.rows.size(1) - 33.0).abs() < 0.01,
        "filter-hidden row 1 height must stay 33.0, got {}",
        sh.rows.size(1)
    );
    assert!(
        (sh.rows.size(2) - 33.0).abs() < 0.01,
        "manually hidden row 2 height must stay 33.0, got {}",
        sh.rows.size(2)
    );
    assert!(sh.rows.size(0) > 40.0, "visible row 0 should autofit to multiline text");
    assert!(sh.rows.size(3) > 40.0, "visible row 3 should autofit to multiline text");

    // 4. Single manually hidden row autofit is skipped
    app.sel = (2, 4);
    app.sel_end = (2, 4);
    app.autofit_sel_rows(&ctx);
    assert!((app.wb.sheet(0).rows.size(2) - 33.0).abs() < 0.01);
}

#[test]
fn item24c_row_num_fg_only_tints_blue_when_filter_is_actually_active() {
    let _env = TestEnv::new("item24c-row-num-blue-tint");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let _ = ctx.run(egui::RawInput::default(), |_| {});
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, txt("Cat"));
        sh.set(1, 0, txt("A"));
        sh.set(2, 0, txt("B"));
        sh.set(3, 0, txt("A"));
        // AutoFilter dropdown enabled with NO active criteria
        sh.filter = Some(Filter::new(0, 0, 3, 0));
    }
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 500.0));
    let info_fg = app.effective_grid_palette().info_fg;

    let row2_color = |app: &mut SheetApp| -> egui::Color32 {
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |c| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(c, |ui| app.draw_grid_pane(ui, c, false));
            },
        );
        out.shapes
            .iter()
            .find_map(|s| {
                let egui::Shape::Text(t) = &s.shape else {
                    return None;
                };
                if t.galley.text() == "2" && t.pos.x < HEAD_W {
                    return Some(
                        t.override_text_color
                            .or_else(|| t.galley.job.sections.first().map(|sec| sec.format.color))
                            .unwrap_or(egui::Color32::TRANSPARENT),
                    );
                }
                None
            })
            .expect("row header '2' text shape")
    };

    // 1. Inactive AutoFilter dropdown -> row 2 header is NOT blue (info_fg)
    assert_ne!(row2_color(&mut app), info_fg, "inactive filter must not tint row numbers blue");

    // 2. Active AutoFilter criterion -> row 2 header IS blue (info_fg)
    app.wb
        .sheet_mut(0)
        .filter
        .as_mut()
        .unwrap()
        .allows
        .insert(0, ["A".to_string()].into_iter().collect());
    app.recalc_filter_hidden();
    assert_eq!(row2_color(&mut app), info_fg, "active filter must tint row numbers blue");

    // 3. In-place Advanced Filter (no ordinary filter, non-empty hidden_rows) -> row 2 header IS blue
    app.wb.sheet_mut(0).filter = None;
    app.wb.sheet_mut(0).hidden_rows = sheetcore::layout::HiddenIndices::from_intervals(vec![(2, 2)]);
    app.doc_gen = app.doc_gen.wrapping_add(1);
    assert_eq!(row2_color(&mut app), info_fg, "active in-place advanced filter must tint row numbers blue");
}

#[test]
fn item36_page_setup_refedit_sheet_switch_preserves_new_sheet_sel_and_pagination_cache() {
    let _env = TestEnv::new("item36-page-setup-refedit-switch");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let _ = ctx.run(egui::RawInput::default(), |_| {});
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets.push(Sheet::new("Sheet2"));
    let s1_id = app.wb.sheet(0).identity;

    // Remember Sheet2's own selection (12, 5)..=(15, 7)
    assert!(switch_sheet_view(&mut *app, 1));
    app.sel = (12, 5);
    app.sel_end = (15, 7);
    assert!(switch_sheet_view(&mut *app, 0));

    // Case A: Switch sheets via switch_sheet_view while RefEdit picking is active on Sheet1
    app.sel = (2, 1);
    app.sel_end = (4, 3);
    app.open_page_setup();
    app.dialogs.page_setup.ui.picking = Some(PageSetupPickState {
        target: PageSetupPickTarget::PrintArea,
        orig_sel: (2, 1),
        orig_sel_end: (4, 3),
        pick_time: 0.0,
        saw_grid_press: false,
        last_sel: (2, 1),
        last_sel_end: (4, 3),
        return_tab: 3,
    });
    // User dragged temporarily on Sheet1 during pick before switching sheet
    app.sel = (8, 8);
    app.sel_end = (9, 9);
    assert!(switch_sheet_view(&mut *app, 1));
    assert_eq!(app.sheet_idx, 1);
    assert!(!app.dialogs.page_setup.page_setup_open);
    assert!(app.dialogs.page_setup.ui.picking.is_none());
    assert_eq!(
        (app.sel, app.sel_end),
        ((12, 5), (15, 7)),
        "Sheet2 selection must NOT be overwritten with Sheet1's orig_sel"
    );
    // Switching back to Sheet1 restores its original pre-pick selection
    assert!(switch_sheet_view(&mut *app, 0));
    assert_eq!((app.sel, app.sel_end), ((2, 1), (4, 3)));

    // Case B: Direct sheet_idx change before page_setup_dialog runs must also preserve Sheet2 sel
    app.open_page_setup();
    app.dialogs.page_setup.ui.picking = Some(PageSetupPickState {
        target: PageSetupPickTarget::TitleRows,
        orig_sel: (2, 1),
        orig_sel_end: (4, 3),
        pick_time: 0.0,
        saw_grid_press: false,
        last_sel: (2, 1),
        last_sel_end: (4, 3),
        return_tab: 3,
    });
    app.sheet_idx = 1;
    app.sel = (9, 4);
    app.sel_end = (10, 6);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 820.0));
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |c| app.page_setup_dialog(c),
    );
    assert!(!app.dialogs.page_setup.page_setup_open);
    assert!(app.dialogs.page_setup.ui.picking.is_none());
    assert_eq!(
        (app.sel, app.sel_end),
        ((9, 4), (10, 6)),
        "page_setup_dialog sheet mismatch must leave new sheet selection intact"
    );
    let saved_s1 = app.doc.view.sheet_views.get(&s1_id).expect("Sheet1 saved view");
    assert_eq!((saved_s1.sel, saved_s1.sel_end), ((2, 1), (4, 3)));

    // Case C: Pagination cache hits cleanly across multiple redraws with zero per-frame draft clone
    app.sheet_idx = 0;
    app.open_page_setup();
    app.dialogs.page_setup.pagination_recompute_count = 0;
    for _ in 0..5 {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |c| app.page_setup_dialog(c),
        );
    }
    assert_eq!(
        app.dialogs.page_setup.pagination_recompute_count, 1,
        "unchanged draft must hit pagination cache across all redraws"
    );
}

#[test]
fn c2_m9_stale_table_filter_reapply_undo_and_ribbon_filter_clear_for_adv_filter() {
    let _env = TestEnv::new("c2-m9-stale-table-and-ribbon-clear");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, txt("Status"));
        sh.set(1, 0, txt("keep"));
        sh.set(2, 0, txt("drop"));
        sh.set(3, 0, txt("keep"));
        let mut tf = Filter::new(0, 0, 3, 0);
        tf.allows.insert(0, ["keep".to_string()].into_iter().collect());
        sh.tables.push(Table {
            name: "Tbl1".into(),
            display: "Tbl1".into(),
            range: (0, 0, 3, 0),
            header_row: true,
            columns: vec!["Status".into()],
            filter: Some(Box::new(tf)),
            ..Default::default()
        });
        // Separate data + criteria for in-place Advanced Filter test
        sh.set(0, 3, txt("Score"));
        sh.set(1, 3, num(10.0));
        sh.set(2, 3, num(30.0));
        sh.set(0, 5, txt("Score"));
        sh.set(1, 5, txt(">20"));
    }
    app.recalc_filter_hidden();
    assert_eq!(app.wb.sheet(0).hidden_rows.intervals(), &[(2, 2)]);
    assert!(!app.wb.sheet(0).in_place_advanced_filter);

    // 1. Edit A3 ("drop" -> "keep") to create a stale Table filter without Reapply.
    app.wb.sheet_mut(0).set(2, 0, txt("keep"));
    assert!(!app.wb.has_in_place_advanced_filter(0));
    assert!(!app.wb.sheet(0).in_place_advanced_filter);

    // 2. Reapply -> Undo must NEVER latch `in_place_advanced_filter = true`.
    assert!(app.reapply_filter());
    assert!(app.wb.sheet(0).hidden_rows.is_empty());
    assert!(app.apply_undo(false), "undo reapply");
    assert_eq!(app.wb.sheet(0).hidden_rows.intervals(), &[(2, 2)]);
    assert!(
        !app.wb.sheet(0).in_place_advanced_filter,
        "Reapply -> Undo on stale Table filter must never latch in_place_advanced_filter"
    );
    assert!(!app.wb.has_in_place_advanced_filter(0));

    // Normal refresh and Clear Filter still work on the stale Table filter.
    app.recalc_filter_hidden();
    assert!(app.wb.sheet(0).hidden_rows.is_empty());

    // 3. M-9: Ribbon `FilterClear` / `SortFilterClear` enabled for active in-place Advanced Filter
    //    even when cursor is outside any ordinary/table filter (`selected_filter() == None`),
    //    while `FilterReapply` stays disabled.
    app.apply_adv_filter_dlg(&crate::AdvFilterDlg {
        list_range: "D1:D3".into(),
        criteria_range: "F1:F2".into(),
        copy_to: String::new(),
        in_place: true,
        unique_only: false,
        msg: String::new(),
    })
    .unwrap();
    app.sel = (1, 3);
    app.sel_end = (1, 3);
    assert!(app.selected_filter().is_none());
    assert!(app.ctl_state("FilterClear").enabled);
    assert!(app.ctl_state("SortFilterClear").enabled);
    assert!(!app.ctl_state("FilterReapply").enabled);
    assert!(!app.ctl_state("SortFilterReapply").enabled);
}
