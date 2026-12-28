use sheetcore::cell_shift_patch::{CellShiftOverlay, CellShiftPatch};
use sheetcore::cells::Shift;
use sheetcore::model::{Cell, CellRef, Sheet, Value, Workbook};
use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::PivotTableModel;
use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use sheetcore::sort_filter::Filter;
use sheetcore::structural::{CellShift, CellShiftConflict};
use sheetcore::table::Table;
use sheetcore::undo::{UndoStack, snapshot_cell_shift_if_metadata};

fn table(name: &str, range: (u32, u32, u32, u32)) -> Table {
    Table {
        name: name.into(),
        display: name.into(),
        range,
        ..Table::default()
    }
}

fn autofilter(range: (u32, u32, u32, u32)) -> Filter {
    Filter {
        range,
        allows: Default::default(),
        criteria: Default::default(),
        date_groups: Default::default(),
        color_filters: Default::default(),
        multi_color_filters: Default::default(),
        top_filters: Default::default(),
        dynamic_filters: Default::default(),
    }
}

fn num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn formula(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

fn assert_blocked(wb: &mut Workbook, sheet: usize, op: CellShift, expected: CellShiftConflict) {
    assert_eq!(op.preflight(wb, sheet), Err(expected));
    assert!(CellShiftPatch::prepare(wb, sheet, op).is_none());
    let before_overlay = CellShiftOverlay::capture(wb);
    let before_names = wb.names.clone();
    let before_tables = wb.sheets.get(sheet).map(|s| s.tables.clone());
    let before_filter = wb.sheets.get(sheet).map(|s| s.filter.clone());
    let before_arrays = wb.sheets.get(sheet).map(|s| s.arrays.clone());
    assert!(!op.apply(wb, sheet));
    assert_eq!(CellShiftOverlay::capture(wb), before_overlay);
    assert_eq!(wb.names, before_names);
    assert_eq!(wb.sheets.get(sheet).map(|s| s.tables.clone()), before_tables);
    assert_eq!(wb.sheets.get(sheet).map(|s| s.filter.clone()), before_filter);
    assert_eq!(wb.sheets.get(sheet).map(|s| s.arrays.clone()), before_arrays);
}

#[test]
fn preflight_conflict_messages_are_non_empty_and_display_matches() {
    let all = [
        CellShiftConflict::InvalidTarget,
        CellShiftConflict::Overflow,
        CellShiftConflict::PartialMerge,
        CellShiftConflict::Table,
        CellShiftConflict::Pivot,
        CellShiftConflict::ArrayOrSpill,
        CellShiftConflict::AutoFilter,
        CellShiftConflict::Chart,
        CellShiftConflict::Sparkline,
        CellShiftConflict::ProtectedRange,
        CellShiftConflict::Scenario,
        CellShiftConflict::PartialHyperlink,
    ];
    for c in all {
        assert!(!c.message().trim().is_empty());
        assert_eq!(format!("{c}"), c.message());
    }
}

#[test]
fn snapshot_cell_shift_if_metadata_triggers_when_only_defined_names_exist() {
    let mut wb = Workbook::new_blank();
    wb.names.push(("Target".into(), None, "Sheet1!$A$3".into()));

    let invalid_op = CellShift::new((0, 0, 0, 0), Shift::Vertical, true);
    assert!(snapshot_cell_shift_if_metadata(&wb, 99, &invalid_op).is_none());

    // Shifting an unrelated column captures a snapshot (because wb.names is non-empty),
    // but reports that no metadata actually changed.
    let miss_op = CellShift::new((0, 2, 0, 2), Shift::Vertical, true);
    let before_miss = snapshot_cell_shift_if_metadata(&wb, 0, &miss_op).unwrap();
    assert!(miss_op.apply(&mut wb, 0));
    assert!(!before_miss.cell_shift_changed_metadata(&wb));
    assert_eq!(wb.names[0].2, "Sheet1!$A$3");
    assert!(!wb.names_dirty);

    // Shifting col A rewrites wb.names and marks metadata changed even when sheet has no other metadata.
    let hit_op = CellShift::new((0, 0, 0, 0), Shift::Vertical, true);
    let before_hit = snapshot_cell_shift_if_metadata(&wb, 0, &hit_op).unwrap();
    assert!(hit_op.apply(&mut wb, 0));
    assert!(before_hit.cell_shift_changed_metadata(&wb));
    assert!(wb.names_dirty);
    assert_eq!(wb.names[0].2, "Sheet1!$A$4");
}

#[test]
fn cell_shift_defined_names_scopes_cross_sheet_and_ref_error_roundtrip() {
    let mut seed = Workbook::new_blank();
    seed.sheets.push(Sheet::new("Report"));
    seed.sheets[0].set(0, 0, num(10.0));
    seed.sheets[0].set(1, 0, num(20.0));
    seed.names = vec![
        ("Rate".into(), None, "Sheet1!$A$2".into()),
        ("Rate".into(), Some(0), "$A$2".into()),
        ("Rate".into(), Some(1), "$A$2".into()),
        ("CrossLocal".into(), Some(1), "Sheet1!$A$2".into()),
        ("GlobalUnqual".into(), None, "$A$2".into()),
        ("OtherSheet".into(), None, "Report!$A$2".into()),
        ("DeadGlobal".into(), None, "Sheet1!$A$1".into()),
        ("DeadLocal".into(), Some(0), "$A$1".into()),
    ];
    let op = CellShift::new((0, 0, 0, 0), Shift::Vertical, false);

    // 1. StructureSnapshot + UndoStack roundtrip (including #REF! recovery)
    let mut wb = seed.clone();
    let before = snapshot_cell_shift_if_metadata(&wb, 0, &op).unwrap();
    assert!(op.apply(&mut wb, 0));
    assert!(before.cell_shift_changed_metadata(&wb));
    let after = before.capture_after(&wb);
    let mut history = UndoStack::new();
    history.push_structure("delete", before, after, (0, 0, 0));

    let expect_deleted = [
        "Sheet1!$A$1",
        "$A$1",
        "$A$2",
        "Sheet1!$A$1",
        "$A$2",
        "Report!$A$2",
        "Sheet1!#REF!",
        "#REF!",
    ];
    let got_after: Vec<&str> = wb.names.iter().map(|(_, _, t)| t.as_str()).collect();
    assert_eq!(got_after, expect_deleted);

    assert!(history.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.names, seed.names);
    assert!(history.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    let got_redo: Vec<&str> = wb.names.iter().map(|(_, _, t)| t.as_str()).collect();
    assert_eq!(got_redo, expect_deleted);

    // 2. CellShiftPatch + canonical_forward (guest lacks names, including scoped name on Report with no cells changed on Report)
    let mut host = seed.clone();
    let mut guest = seed.clone();
    guest.names.clear();
    let guest_req = CellShiftPatch::prepare(&guest, 0, op).unwrap();
    let accepted = guest_req.canonical_forward(&host).unwrap();
    assert_eq!(accepted.referenced_sheets(), vec![0, 1]);

    // Room undo history must track Sheet 1 (Report) identity because CrossLocal is scoped to Sheet 1.
    let mut room_undo = UndoStack::new();
    room_undo.push_room_cell_shift(1, std::sync::Arc::new(accepted.clone()), &host);
    assert!(room_undo.room_shift_history_matches(&host, false, false));

    assert!(accepted.apply(&mut host, true));
    assert!(accepted.apply_committed(&mut guest, true));
    assert!(CellShiftOverlay::capture(&host).apply_to(&mut guest));
    assert_eq!(host.names, wb.names);
    assert_eq!(guest.names, wb.names);

    // Renaming Report invalidates can_install because CrossLocal is scoped to Report.
    let mut renamed = host.clone();
    renamed.sheets[1].name = "RenamedReport".into();
    assert!(!accepted.can_install(&renamed));
    assert!(!accepted.apply(&mut renamed, false));

    // Replacing Report sheet identity invalidates room_shift_history_matches.
    let mut replaced = host.clone();
    replaced.sheets[1] = Sheet::new("Report");
    assert!(!room_undo.room_shift_history_matches(&replaced, false, false));

    // Undo and redo via CellShiftPatch recover #REF! cleanly.
    assert!(accepted.apply(&mut host, false));
    assert_eq!(host.names, seed.names);
    assert!(accepted.apply(&mut host, true));
    assert_eq!(host.names, wb.names);
}

#[test]
fn partial_cell_shift_keeps_cross_band_and_whole_axis_ranges_intact() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 4, formula("=SUM(A2:A5)+SUM(A2:C5)+SUM(2:5)+A2"));
    wb.names = vec![
        ("InBandV".into(), None, "Sheet1!$A$2:$A$5".into()),
        ("CrossBandV".into(), None, "Sheet1!$A$2:$C$5".into()),
        ("WholeRows".into(), None, "Sheet1!2:5".into()),
        ("SingleV".into(), None, "Sheet1!$A$2".into()),
    ];
    let v_op = CellShift::new((0, 0, 0, 0), Shift::Vertical, true);
    assert!(v_op.apply(&mut wb, 0));
    assert_eq!(
        wb.sheets[0].formula_of(0, 4),
        Some("=SUM(A3:A6)+SUM(A2:C5)+SUM(2:5)+A3")
    );
    assert_eq!(wb.names[0].2, "Sheet1!$A$3:$A$6");
    assert_eq!(wb.names[1].2, "Sheet1!$A$2:$C$5");
    assert_eq!(wb.names[2].2, "Sheet1!2:5");
    assert_eq!(wb.names[3].2, "Sheet1!$A$3");

    let mut wb_h = Workbook::new_blank();
    wb_h.sheets[0].set(4, 0, formula("=SUM(B1:D1)+SUM(B1:D3)+SUM(B:D)+B1"));
    wb_h.names = vec![
        ("InBandH".into(), None, "Sheet1!$B$1:$D$1".into()),
        ("CrossBandH".into(), None, "Sheet1!$B$1:$D$3".into()),
        ("WholeCols".into(), None, "Sheet1!B:D".into()),
        ("SingleH".into(), None, "Sheet1!$B$1".into()),
    ];
    let h_op = CellShift::new((0, 0, 0, 0), Shift::Horizontal, true);
    assert!(h_op.apply(&mut wb_h, 0));
    assert_eq!(
        wb_h.sheets[0].formula_of(4, 0),
        Some("=SUM(C1:E1)+SUM(B1:D3)+SUM(B:D)+C1")
    );
    assert_eq!(wb_h.names[0].2, "Sheet1!$C$1:$E$1");
    assert_eq!(wb_h.names[1].2, "Sheet1!$B$1:$D$3");
    assert_eq!(wb_h.names[2].2, "Sheet1!B:D");
    assert_eq!(wb_h.names[3].2, "Sheet1!$C$1");
}

#[test]
fn cell_shift_patch_rejects_duplicate_and_oversized_defined_names() {
    let mut wb = Workbook::new_blank();
    wb.names = vec![
        ("Dup".into(), None, "Sheet1!$A$2".into()),
        ("Dup".into(), None, "Sheet1!$Z$9".into()),
    ];
    let op = CellShift::new((0, 0, 0, 0), Shift::Vertical, true);
    assert!(CellShiftPatch::prepare(&wb, 0, op).is_none());

    // Valid workbook -> prepare succeeds, then duplicate live name must fail names_match on apply.
    wb.names.pop();
    let patch = CellShiftPatch::prepare(&wb, 0, op).unwrap();
    wb.names.push(("Dup".into(), None, "Sheet1!$Z$9".into()));
    assert!(!patch.apply(&mut wb, true));

    // Tampered wire JSON: duplicate name entry, no-op name entry, and oversized formula.
    let mut json: serde_json::Value = serde_json::to_value(&patch).unwrap();
    let entry = json["names"][0].clone();
    json["names"].as_array_mut().unwrap().push(entry);
    let dup_patch: CellShiftPatch = serde_json::from_value(json).unwrap();
    assert!(!dup_patch.wire_valid());

    let mut noop_json: serde_json::Value = serde_json::to_value(&patch).unwrap();
    noop_json["names"][0]["after"] = noop_json["names"][0]["before"].clone();
    let noop_patch: CellShiftPatch = serde_json::from_value(noop_json).unwrap();
    assert!(!noop_patch.wire_valid());

    let huge = "A".repeat(sheetcore::sync::MAX_THREAD_ENTRY_TEXT_BYTES + 1);
    let mut big_json: serde_json::Value = serde_json::to_value(&patch).unwrap();
    big_json["names"][0]["after"] = serde_json::Value::String(huge.clone());
    let big_patch: CellShiftPatch = serde_json::from_value(big_json).unwrap();
    assert!(!big_patch.wire_valid());

    wb.names.pop();
    let mut overlay_json: serde_json::Value =
        serde_json::to_value(CellShiftOverlay::capture(&wb)).unwrap();
    overlay_json["names"][0][2] = serde_json::Value::String(huge);
    let big_overlay: CellShiftOverlay = serde_json::from_value(overlay_json).unwrap();
    assert!(!big_overlay.wire_valid());
    assert!(!big_overlay.apply_to(&mut wb));
}

#[test]
fn preflight_invalid_target_and_overflow() {
    let mut wb = Workbook::new_blank();
    assert_blocked(
        &mut wb,
        5,
        CellShift::new((0, 0, 0, 0), Shift::Vertical, true),
        CellShiftConflict::InvalidTarget,
    );
    assert_blocked(
        &mut wb,
        0,
        CellShift::new((3, 0, 1, 0), Shift::Vertical, true),
        CellShiftConflict::InvalidTarget,
    );
    assert_blocked(
        &mut wb,
        0,
        CellShift::new((0, 3, 0, 1), Shift::Horizontal, false),
        CellShiftConflict::InvalidTarget,
    );
    assert_blocked(
        &mut wb,
        0,
        CellShift::new(
            (sheetcore::sync::MAX_ROWS, 0, sheetcore::sync::MAX_ROWS, 0),
            Shift::Vertical,
            true,
        ),
        CellShiftConflict::InvalidTarget,
    );
    assert_blocked(
        &mut wb,
        0,
        CellShift::new(
            (0, sheetcore::sync::MAX_COLS, 0, sheetcore::sync::MAX_COLS),
            Shift::Horizontal,
            true,
        ),
        CellShiftConflict::InvalidTarget,
    );

    // Vertical overflow from last row
    wb.sheets[0].set(sheetcore::sync::MAX_ROWS - 1, 0, num(1.0));
    assert_blocked(
        &mut wb,
        0,
        CellShift::new((0, 0, 0, 0), Shift::Vertical, true),
        CellShiftConflict::Overflow,
    );
    // Horizontal overflow from last col
    let mut wb_h = Workbook::new_blank();
    wb_h.sheets[0].set(0, sheetcore::sync::MAX_COLS - 1, num(2.0));
    assert_blocked(
        &mut wb_h,
        0,
        CellShift::new((0, 0, 0, 0), Shift::Horizontal, true),
        CellShiftConflict::Overflow,
    );
}

#[test]
fn preflight_partial_merge_blocks_and_contained_merge_allows() {
    // Vertical partial merges
    for (merge, op) in [
        // Crosses right band boundary
        ((2, 0, 3, 1), CellShift::new((0, 0, 0, 0), Shift::Vertical, true)),
        ((2, 0, 3, 1), CellShift::new((0, 0, 0, 0), Shift::Vertical, false)),
        // Crosses left band boundary
        ((2, 0, 3, 1), CellShift::new((0, 1, 0, 1), Shift::Vertical, true)),
        // Straddles insert top boundary
        ((0, 0, 2, 0), CellShift::new((1, 0, 1, 0), Shift::Vertical, true)),
        // Straddles delete start boundary
        ((0, 0, 2, 0), CellShift::new((1, 0, 2, 0), Shift::Vertical, false)),
        // Straddles delete end boundary
        ((1, 0, 3, 0), CellShift::new((1, 0, 2, 0), Shift::Vertical, false)),
    ] {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].merges.push(merge);
        assert_blocked(&mut wb, 0, op, CellShiftConflict::PartialMerge);
    }

    // Vertical allowed cases
    let mut wb = Workbook::new_blank();
    wb.sheets[0].merges = vec![(0, 0, 1, 0), (3, 0, 4, 0), (0, 2, 4, 3)].into();
    let v_ins = CellShift::new((2, 0, 2, 0), Shift::Vertical, true);
    assert_eq!(v_ins.preflight(&wb, 0), Ok(()));
    assert!(v_ins.apply(&mut wb, 0));
    assert_eq!(wb.sheets[0].merges.to_vec(), vec![(0, 0, 1, 0), (4, 0, 5, 0), (0, 2, 4, 3)]);

    // Delete removes wholly contained merge and shifts merge below it
    let mut wb_del = Workbook::new_blank();
    wb_del.sheets[0].merges = vec![(1, 0, 2, 0), (3, 0, 4, 0)].into();
    let v_del = CellShift::new((1, 0, 2, 0), Shift::Vertical, false);
    assert_eq!(v_del.preflight(&wb_del, 0), Ok(()));
    assert!(v_del.apply(&mut wb_del, 0));
    assert_eq!(wb_del.sheets[0].merges.to_vec(), vec![(1, 0, 2, 0)]);

    // Horizontal partial merges
    for (merge, op) in [
        // Crosses bottom band boundary
        ((0, 2, 1, 3), CellShift::new((0, 0, 0, 0), Shift::Horizontal, true)),
        ((0, 2, 1, 3), CellShift::new((0, 0, 0, 0), Shift::Horizontal, false)),
        // Crosses top band boundary
        ((0, 2, 1, 3), CellShift::new((1, 0, 1, 0), Shift::Horizontal, true)),
        // Straddles insert left boundary
        ((0, 1, 0, 3), CellShift::new((0, 2, 0, 2), Shift::Horizontal, true)),
        // Straddles delete start boundary
        ((0, 1, 0, 3), CellShift::new((0, 2, 0, 3), Shift::Horizontal, false)),
        // Straddles delete end boundary
        ((0, 2, 0, 4), CellShift::new((0, 2, 0, 3), Shift::Horizontal, false)),
    ] {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].merges.push(merge);
        assert_blocked(&mut wb, 0, op, CellShiftConflict::PartialMerge);
    }

    // Horizontal allowed cases
    let mut wb_h = Workbook::new_blank();
    wb_h.sheets[0].merges = vec![(0, 0, 0, 1), (0, 3, 0, 4), (2, 0, 3, 4)].into();
    let h_ins = CellShift::new((0, 2, 0, 2), Shift::Horizontal, true);
    assert_eq!(h_ins.preflight(&wb_h, 0), Ok(()));
    assert!(h_ins.apply(&mut wb_h, 0));
    assert_eq!(
        wb_h.sheets[0].merges.to_vec(),
        vec![(0, 0, 0, 1), (0, 4, 0, 5), (2, 0, 3, 4)]
    );

    let mut wb_hdel = Workbook::new_blank();
    wb_hdel.sheets[0].merges = vec![(0, 2, 0, 3), (0, 4, 0, 5)].into();
    let h_del = CellShift::new((0, 2, 0, 3), Shift::Horizontal, false);
    assert_eq!(h_del.preflight(&wb_hdel, 0), Ok(()));
    assert!(h_del.apply(&mut wb_hdel, 0));
    assert_eq!(wb_hdel.sheets[0].merges.to_vec(), vec![(0, 2, 0, 3)]);
}

#[test]
fn preflight_table_conflict_and_non_overlapping_allowed() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].tables.push(table("Table1", (1, 1, 4, 3)));

    for op in [
        CellShift::new((0, 1, 0, 1), Shift::Vertical, true),
        CellShift::new((2, 2, 2, 2), Shift::Vertical, false),
        CellShift::new((2, 0, 2, 0), Shift::Horizontal, true),
        CellShift::new((3, 2, 3, 2), Shift::Horizontal, false),
    ] {
        assert_blocked(&mut wb, 0, op, CellShiftConflict::Table);
    }

    for op in [
        CellShift::new((5, 1, 5, 1), Shift::Vertical, true),
        CellShift::new((0, 0, 0, 0), Shift::Vertical, true),
        CellShift::new((0, 4, 0, 4), Shift::Vertical, false),
        CellShift::new((2, 4, 2, 4), Shift::Horizontal, true),
        CellShift::new((0, 0, 0, 0), Shift::Horizontal, true),
        CellShift::new((5, 0, 5, 0), Shift::Horizontal, false),
    ] {
        assert_eq!(op.preflight(&wb, 0), Ok(()));
        assert!(CellShiftPatch::prepare(&wb, 0, op).is_some());
    }
}

#[test]
fn preflight_pivot_conflict_all_three_stores_and_non_overlapping_allowed() {
    // 1. First-class wb.pivots (source on Sheet 0, output on Sheet 1)
    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("PivotOut"));
    let src_id = wb.sheets[0].identity;
    let spec2 = PivotSpec2 {
        source: (0, 0, 3, 2),
        rows: vec![AxisField::plain(0)],
        cols: Vec::new(),
        values: vec![ValueField {
            col: 2,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: Vec::new(),
        layout: PivotLayout::default(),
    };
    let mut p = PivotTableModel::new("Pivot1".into(), "Sheet1".into(), Some(src_id), 1, (1, 4), spec2.clone());
    p.rect = (1, 4, 5, 6);
    wb.pivots.push(p);

    // Source ray blocked on Sheet 0
    assert_blocked(
        &mut wb,
        0,
        CellShift::new((0, 1, 0, 1), Shift::Vertical, true),
        CellShiftConflict::Pivot,
    );
    assert_blocked(
        &mut wb,
        0,
        CellShift::new((2, 0, 2, 0), Shift::Horizontal, false),
        CellShiftConflict::Pivot,
    );
    // Outside source ray on Sheet 0 allowed
    assert_eq!(CellShift::new((0, 3, 0, 3), Shift::Vertical, true).preflight(&wb, 0), Ok(()));
    assert_eq!(CellShift::new((4, 0, 4, 0), Shift::Vertical, true).preflight(&wb, 0), Ok(()));

    // Output ray blocked on Sheet 1
    assert_blocked(
        &mut wb,
        1,
        CellShift::new((0, 4, 0, 4), Shift::Vertical, true),
        CellShiftConflict::Pivot,
    );
    assert_blocked(
        &mut wb,
        1,
        CellShift::new((2, 0, 2, 0), Shift::Horizontal, true),
        CellShiftConflict::Pivot,
    );
    // Outside output ray on Sheet 1 allowed
    assert_eq!(CellShift::new((0, 0, 0, 0), Shift::Horizontal, true).preflight(&wb, 1), Ok(()));
    assert_eq!(CellShift::new((0, 3, 0, 3), Shift::Vertical, true).preflight(&wb, 1), Ok(()));
    assert_eq!(CellShift::new((6, 4, 6, 4), Shift::Vertical, false).preflight(&wb, 1), Ok(()));
}

#[test]
fn preflight_array_and_spill_conflict_and_scalar_allowed() {
    // CSE array
    let mut wb_cse = Workbook::new_blank();
    wb_cse.sheets[0].arrays.push((CellRef::new(1, 1), (1, 1, 2, 2)));
    assert_blocked(
        &mut wb_cse,
        0,
        CellShift::new((0, 1, 0, 1), Shift::Vertical, true),
        CellShiftConflict::ArrayOrSpill,
    );
    assert_blocked(
        &mut wb_cse,
        0,
        CellShift::new((2, 0, 2, 0), Shift::Horizontal, false),
        CellShiftConflict::ArrayOrSpill,
    );
    assert_eq!(CellShift::new((0, 0, 0, 0), Shift::Vertical, true).preflight(&wb_cse, 0), Ok(()));
    assert_eq!(CellShift::new((3, 1, 3, 1), Shift::Vertical, true).preflight(&wb_cse, 0), Ok(()));

    // Dynamic array spill_shapes (active 2x2 and blocked 0x0 anchor)
    let mut wb_dyn = Workbook::new_blank();
    wb_dyn.sheets[0].spill_shapes.insert(CellRef::new(1, 1), (2, 2));
    wb_dyn.sheets[0].spill_shapes.insert(CellRef::new(4, 4), (0, 0));
    assert_blocked(
        &mut wb_dyn,
        0,
        CellShift::new((0, 2, 0, 2), Shift::Vertical, true),
        CellShiftConflict::ArrayOrSpill,
    );
    assert_blocked(
        &mut wb_dyn,
        0,
        CellShift::new((4, 0, 4, 0), Shift::Horizontal, true),
        CellShiftConflict::ArrayOrSpill,
    );
    assert_eq!(CellShift::new((0, 3, 0, 3), Shift::Vertical, true).preflight(&wb_dyn, 0), Ok(()));

    // Spilled cells without spill_shapes (including formula anchor adjacent to spilled cell)
    let mut wb_spilled = Workbook::new_blank();
    wb_spilled.sheets[0].set(1, 2, formula("=SEQUENCE(2,1)"));
    wb_spilled.sheets[0].spilled.insert(CellRef::new(2, 2));
    assert_blocked(
        &mut wb_spilled,
        0,
        CellShift::new((1, 0, 1, 0), Shift::Horizontal, true),
        CellShiftConflict::ArrayOrSpill,
    );
    assert_blocked(
        &mut wb_spilled,
        0,
        CellShift::new((0, 2, 0, 2), Shift::Vertical, false),
        CellShiftConflict::ArrayOrSpill,
    );
    assert_eq!(
        CellShift::new((0, 0, 0, 0), Shift::Vertical, true).preflight(&wb_spilled, 0),
        Ok(())
    );

    // Ordinary scalar formula is unaffected and allowed
    let mut wb_scalar = Workbook::new_blank();
    wb_scalar.sheets[0].set(1, 1, formula("=1+2"));
    let op = CellShift::new((0, 1, 0, 1), Shift::Vertical, true);
    assert_eq!(op.preflight(&wb_scalar, 0), Ok(()));
    assert!(op.apply(&mut wb_scalar, 0));
    assert_eq!(wb_scalar.sheets[0].formula_of(2, 1), Some("=1+2"));
}

#[test]
fn preflight_autofilter_conflict_and_non_overlapping_allowed() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].filter = Some(autofilter((1, 1, 4, 3)));

    for op in [
        CellShift::new((0, 1, 0, 1), Shift::Vertical, true),
        CellShift::new((2, 2, 2, 2), Shift::Vertical, false),
        CellShift::new((2, 0, 2, 0), Shift::Horizontal, true),
        CellShift::new((3, 2, 3, 2), Shift::Horizontal, false),
    ] {
        assert_blocked(&mut wb, 0, op, CellShiftConflict::AutoFilter);
    }

    for op in [
        CellShift::new((0, 0, 0, 0), Shift::Vertical, true),
        CellShift::new((0, 4, 0, 4), Shift::Vertical, false),
        CellShift::new((5, 1, 5, 1), Shift::Vertical, true),
        CellShift::new((0, 0, 0, 0), Shift::Horizontal, true),
        CellShift::new((5, 0, 5, 0), Shift::Horizontal, false),
        CellShift::new((2, 4, 2, 4), Shift::Horizontal, true),
    ] {
        assert_eq!(op.preflight(&wb, 0), Ok(()));
        assert!(CellShiftPatch::prepare(&wb, 0, op).is_some());
    }
}

#[test]
fn room_shift_matches_rejects_late_added_unsupported_objects_in_ray() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(1, 0, num(42.0));
    let op = CellShift::new((0, 0, 0, 0), Shift::Vertical, true);
    let patch = CellShiftPatch::prepare(&wb, 0, op).unwrap();
    assert!(patch.apply(&mut wb, true));

    // Late AutoFilter intersecting ray blocks undo
    wb.sheets[0].filter = Some(autofilter((1, 0, 3, 1)));
    assert!(!patch.apply(&mut wb, false));
    // Moving AutoFilter outside col A allows undo
    wb.sheets[0].filter = Some(autofilter((1, 1, 3, 2)));
    assert!(patch.apply(&mut wb, false));
    assert_eq!(wb.sheets[0].value(1, 0), Value::Number(42.0));

    // Late Table intersecting ray blocks redo
    wb.sheets[0].tables.push(table("LateTable", (2, 0, 4, 1)));
    assert!(!patch.apply(&mut wb, true));
    wb.sheets[0].tables.clear();
    assert!(patch.apply(&mut wb, true));
}

#[test]
fn room_shift_matches_rejects_late_partial_and_contained_merges_in_ray() {
    // Repro 1: late partial merge A1:B1 and boundary-straddling merge B1:B2 on undo
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, num(50.0));
    wb.sheets[0].set(0, 1, num(10.0));
    let op = CellShift::new((0, 1, 0, 1), Shift::Vertical, true);
    let patch = CellShiftPatch::prepare(&wb, 0, op).unwrap();
    assert!(patch.apply(&mut wb, true));
    assert_eq!(wb.sheets[0].value(0, 1), Value::Empty);
    assert_eq!(wb.sheets[0].value(1, 1), Value::Number(10.0));

    // Late partial merge A1:B1 must block undo instead of writing B1=10 into covered cell
    wb.sheets[0].merges.push((0, 0, 0, 1));
    assert!(!patch.apply(&mut wb, false));
    assert_eq!(wb.sheets[0].value(0, 1), Value::Empty);
    wb.sheets[0].merges.clear();

    // Repro 1b: boundary-straddling merge B1:B2 (with B1=Empty, B2=Empty, B3=10)
    let mut wb_straddle = Workbook::new_blank();
    wb_straddle.sheets[0].set(1, 1, num(10.0));
    let p_straddle = CellShiftPatch::prepare(&wb_straddle, 0, op).unwrap();
    assert!(p_straddle.apply(&mut wb_straddle, true));
    wb_straddle.sheets[0].merges.push((0, 1, 1, 1));
    assert!(!p_straddle.apply(&mut wb_straddle, false));
    wb_straddle.sheets[0].merges.clear();
    assert!(p_straddle.apply(&mut wb_straddle, false));
    assert_eq!(wb_straddle.sheets[0].value(1, 1), Value::Number(10.0));

    // Repro 2: late contained merge B5:B6 in the moving ray when patch.merges is empty
    let mut wb2 = Workbook::new_blank();
    wb2.sheets[0].set(3, 1, num(10.0));
    wb2.sheets[0].set(5, 1, num(99.0));
    let patch2 = CellShiftPatch::prepare(&wb2, 0, op).unwrap();
    assert!(patch2.merges.is_empty());
    assert!(patch2.apply(&mut wb2, true));
    // Now B5=10, B6=Empty, B7=99. Merge B5:B6 (4,1,5,1) without changing values.
    wb2.sheets[0].merges.push((4, 1, 5, 1));
    assert!(!patch2.apply(&mut wb2, false));
    assert_eq!(wb2.sheets[0].value(5, 1), Value::Empty);

    // Replacing it with an outside merge (col D) must allow undo and preserve the outside merge
    wb2.sheets[0].merges = vec![(4, 3, 5, 3)].into();
    assert!(patch2.apply(&mut wb2, false));
    assert_eq!(wb2.sheets[0].value(3, 1), Value::Number(10.0));
    assert_eq!(wb2.sheets[0].value(5, 1), Value::Number(99.0));
    assert_eq!(wb2.sheets[0].merges.to_vec(), vec![(4, 3, 5, 3)]);
}

#[test]
fn room_shift_matches_allows_identical_merge_chains_and_outside_merges_through_undo_redo() {
    // Insert chain: (1,0,2,0) + (3,0,4,0) shifted down by 2 -> (3,0,4,0) + (5,0,6,0)
    let mut wb_ins = Workbook::new_blank();
    wb_ins.sheets[0].merges = vec![(1, 0, 2, 0), (3, 0, 4, 0)].into();
    let op_ins = CellShift::new((1, 0, 2, 0), Shift::Vertical, true);
    let patch_ins = CellShiftPatch::prepare(&wb_ins, 0, op_ins).unwrap();
    assert!(patch_ins.apply(&mut wb_ins, true));
    assert_eq!(wb_ins.sheets[0].merges.to_vec(), vec![(3, 0, 4, 0), (5, 0, 6, 0)]);

    // Late merge inside the inserted gap (1,0,2,0) must block undo
    wb_ins.sheets[0].merges.push((1, 0, 2, 0));
    assert!(!patch_ins.apply(&mut wb_ins, false));
    wb_ins.sheets[0].merges.pop();

    // Outside merge added after insert is preserved through undo & redo
    wb_ins.sheets[0].merges.push((0, 4, 1, 4));
    assert!(patch_ins.apply(&mut wb_ins, false));
    assert_eq!(
        wb_ins.sheets[0].merges.to_vec(),
        vec![(1, 0, 2, 0), (3, 0, 4, 0), (0, 4, 1, 4)]
    );
    assert!(patch_ins.apply(&mut wb_ins, true));
    assert_eq!(
        wb_ins.sheets[0].merges.to_vec(),
        vec![(3, 0, 4, 0), (5, 0, 6, 0), (0, 4, 1, 4)]
    );

    // Delete chain: (1,0,2,0) deleted, (3,0,4,0) shifts up to (1,0,2,0)
    let mut wb_del = Workbook::new_blank();
    wb_del.sheets[0].merges = vec![(1, 0, 2, 0), (3, 0, 4, 0)].into();
    let op_del = CellShift::new((1, 0, 2, 0), Shift::Vertical, false);
    let patch_del = CellShiftPatch::prepare(&wb_del, 0, op_del).unwrap();
    assert!(patch_del.apply(&mut wb_del, true));
    assert_eq!(wb_del.sheets[0].merges.to_vec(), vec![(1, 0, 2, 0)]);

    // Late contained merge below in ray blocks undo of delete
    wb_del.sheets[0].merges.push((4, 0, 5, 0));
    assert!(!patch_del.apply(&mut wb_del, false));
    wb_del.sheets[0].merges.pop();

    // Outside merge added after delete is allowed and preserved on undo & redo
    wb_del.sheets[0].merges.push((1, 5, 2, 5));
    assert!(patch_del.apply(&mut wb_del, false));
    assert_eq!(
        wb_del.sheets[0].merges.to_vec(),
        vec![(1, 0, 2, 0), (3, 0, 4, 0), (1, 5, 2, 5)]
    );
    assert!(patch_del.apply(&mut wb_del, true));
    assert_eq!(wb_del.sheets[0].merges.to_vec(), vec![(1, 0, 2, 0), (1, 5, 2, 5)]);
}

#[test]
fn preflight_blocks_chart_sparkline_protected_range_scenario_and_partial_hyperlink() {
    use sheetcore::charts::{Chart, ChartKind, Series};
    use sheetcore::hyperlinks::Hyperlink;
    use sheetcore::protection::ProtectedRange;
    use sheetcore::scenarios::Scenario;
    use sheetcore::sparkline::Sparkline;

    // 1. Chart data ref (target & foreign sheet) now transforms cleanly under CellShift
    //    without moving floating drawing anchors.
    let mut wb_ch = Workbook::new_blank();
    wb_ch.sheets[0].name = "Data".into();
    let mut other = Sheet::new("Charts");
    other.charts.push(Chart {
        kind: ChartKind::Column,
        anchor: (1, 1, 8, 6),
        source_range: "Data!$B$2:$B$5".into(),
        series: vec![Series {
            val_ref: "Data!$B$2:$B$5".into(),
            ..Series::default()
        }],
        ..Chart::default()
    });
    wb_ch.sheets.push(other);
    let ch_op = CellShift::new((0, 1, 0, 1), Shift::Vertical, true);
    assert_eq!(ch_op.preflight(&wb_ch, 0), Ok(()));
    assert!(ch_op.apply(&mut wb_ch, 0));
    assert_eq!(wb_ch.sheets[1].charts[0].anchor, (1, 1, 8, 6));
    assert_eq!(wb_ch.sheets[1].charts[0].source_range, "Data!$B$3:$B$6");
    assert_eq!(wb_ch.sheets[1].charts[0].series[0].val_ref, "Data!$B$3:$B$6");
    assert_eq!(
        wb_ch.sheets[1].charts[0].ref_fixes,
        vec![("Data!$B$2:$B$5".into(), "Data!$B$3:$B$6".into())]
    );
    assert_eq!(
        CellShift::new((2, 0, 2, 0), Shift::Horizontal, false).preflight(&wb_ch, 0),
        Ok(())
    );
    assert_eq!(
        CellShift::new((0, 0, 0, 0), Shift::Vertical, true).preflight(&wb_ch, 0),
        Ok(())
    );
    assert_eq!(
        CellShift::new((6, 1, 6, 1), Shift::Vertical, true).preflight(&wb_ch, 0),
        Ok(())
    );

    // 2. Sparkline: anchor & wholly-in-band data rect transform cleanly;
    //    partial band-straddling or wholly-emptied data rect is still blocked.
    let mut wb_sp = Workbook::new_blank();
    wb_sp.sheets[0].name = "Data".into();
    wb_sp.sheets[0].sparklines.push(Sparkline {
        r: 2,
        c: 4,
        source_sheet: None,
        rect: (2, 1, 2, 2),
        ..Default::default()
    });
    // Partial band straddle on data rect (cols B:C vs band col B) -> blocked!
    assert_blocked(
        &mut wb_sp,
        0,
        CellShift::new((0, 1, 0, 1), Shift::Vertical, true),
        CellShiftConflict::Sparkline,
    );
    // Wholly deleting data rect (B3:C3) while anchor (2,4) survives -> blocked!
    assert_blocked(
        &mut wb_sp,
        0,
        CellShift::new((2, 1, 2, 2), Shift::Vertical, false),
        CellShiftConflict::Sparkline,
    );
    // Anchor shift in moving ray -> allowed and shifts anchor from (2,4) to (3,4)
    let sp_anchor_op = CellShift::new((0, 4, 0, 4), Shift::Vertical, true);
    assert_eq!(sp_anchor_op.preflight(&wb_sp, 0), Ok(()));
    assert!(sp_anchor_op.apply(&mut wb_sp, 0));
    assert_eq!((wb_sp.sheets[0].sparklines[0].r, wb_sp.sheets[0].sparklines[0].c), (3, 4));
    assert_eq!(wb_sp.sheets[0].sparklines[0].rect, (2, 1, 2, 2));
    // Wholly-in-band data rect shift (cols B:C) -> allowed and shifts rect from (2,1,2,2) to (3,1,3,2)
    let sp_data_op = CellShift::new((0, 1, 0, 2), Shift::Vertical, true);
    assert_eq!(sp_data_op.preflight(&wb_sp, 0), Ok(()));
    assert!(sp_data_op.apply(&mut wb_sp, 0));
    assert_eq!(wb_sp.sheets[0].sparklines[0].rect, (3, 1, 3, 2));
    assert_eq!(
        CellShift::new((0, 0, 0, 0), Shift::Vertical, true).preflight(&wb_sp, 0),
        Ok(())
    );

    // 3. ProtectedRange intersecting ray blocked; outside allowed
    let mut wb_pr = Workbook::new_blank();
    wb_pr.sheets[0]
        .protected_ranges
        .push(ProtectedRange::new("Edit1", vec![(1, 1, 3, 2)], ""));
    assert_blocked(
        &mut wb_pr,
        0,
        CellShift::new((0, 1, 0, 1), Shift::Vertical, true),
        CellShiftConflict::ProtectedRange,
    );
    assert_eq!(
        CellShift::new((0, 0, 0, 0), Shift::Vertical, true).preflight(&wb_pr, 0),
        Ok(())
    );

    // 4. Scenario cells & scenario_settings.sqref intersecting ray blocked; outside allowed
    let mut wb_sc = Workbook::new_blank();
    let mut sc = Scenario::new("S1");
    sc.cells.push(((2, 2), "10".into()));
    wb_sc.sheets[0].scenarios.push(sc);
    wb_sc.sheets[0].scenario_settings.sqref = Some("$E$2:$E$3".into());
    assert_blocked(
        &mut wb_sc,
        0,
        CellShift::new((0, 2, 0, 2), Shift::Vertical, true),
        CellShiftConflict::Scenario,
    );
    assert_blocked(
        &mut wb_sc,
        0,
        CellShift::new((0, 4, 0, 4), Shift::Vertical, true),
        CellShiftConflict::Scenario,
    );
    assert_eq!(
        CellShift::new((0, 0, 0, 0), Shift::Vertical, true).preflight(&wb_sc, 0),
        Ok(())
    );

    // 5. Partial multi-cell hyperlink span blocked; wholly contained allowed
    let mut wb_hl = Workbook::new_blank();
    wb_hl.sheets[0].hyperlinks.insert(
        (2, 1),
        Hyperlink {
            target: "https://example.com".into(),
            external: true,
            span: (1, 1), // covers B3:C4
            ..Default::default()
        },
    );
    assert_blocked(
        &mut wb_hl,
        0,
        CellShift::new((0, 1, 0, 1), Shift::Vertical, true), // crosses col C
        CellShiftConflict::PartialHyperlink,
    );
    let ok_op = CellShift::new((0, 1, 0, 2), Shift::Vertical, true); // wholly contains cols B:C
    assert_eq!(ok_op.preflight(&wb_hl, 0), Ok(()));
    assert!(ok_op.apply(&mut wb_hl, 0));
    assert!(wb_hl.sheets[0].hyperlinks.contains_key(&(3, 1)));
}

// ---------------------------------------------------------------------------
// Phase 6 A3: Whole-Axis & MultiInsert Tail Overflow Preflight + Bounded Mapper
// ---------------------------------------------------------------------------

#[test]
fn whole_axis_and_multi_insert_reject_tail_overflow_across_all_participants_without_mutating() {
    use sheetcore::charts::Chart;
    use sheetcore::external::{Kind as SourceKind, Source};
    use sheetcore::hyperlinks::Hyperlink;
    use sheetcore::notes::{Note, ThreadEntry, ThreadedComment};
    use sheetcore::pic::Picture;
    use sheetcore::protection::ProtectedRange;
    use sheetcore::refs::Axis;
    use sheetcore::richtext::RichRun;
    use sheetcore::scenarios::Scenario;
    use sheetcore::sparkline::Sparkline;
    use sheetcore::structural::{Structural, apply_structural_wb};
    use sheetcore::sync::{MAX_COLS, MAX_ROWS};
    use sheetcore::textbox::TextBox;
    use sheetcore::transform::CoordTransform;
    use sheetcore::tx::{TxError, TxIntent, WorkbookTx};

    let last_r = MAX_ROWS - 1;
    let last_c = MAX_COLS - 1;

    let assert_overflow_untouched = |label: &str, mut wb: Workbook, tx: CoordTransform| {
        wb.dirty = false;
        let epoch0 = wb.coord_epoch();
        let snap_cells: Vec<_> = wb
            .sheets
            .iter()
            .map(|s| s.used_bounds())
            .collect();
        let snap_formulas: Vec<_> = wb
            .sheets
            .iter()
            .map(|s| s.formula_of(0, 0).map(str::to_owned))
            .collect();

        assert_eq!(
            tx.preflight(&wb),
            Err(CellShiftConflict::Overflow),
            "{label}: preflight must return Overflow"
        );
        assert_eq!(
            WorkbookTx::execute(&mut wb, TxIntent::Transform(tx.clone()), (0, 0, 0)).unwrap_err(),
            TxError::Conflict(CellShiftConflict::Overflow),
            "{label}: WorkbookTx::execute must return Overflow"
        );
        assert_eq!(wb.coord_epoch(), epoch0, "{label}: coord_epoch mutated on overflow");
        assert!(!wb.dirty, "{label}: wb.dirty set on overflow");

        if let CoordTransform::AxisShift {
            sheet_idx,
            axis,
            at,
            n,
            delete: false,
            band: None,
        } = tx
        {
            let op = match axis {
                Axis::Row => Structural::InsertRows { at, n },
                Axis::Col => Structural::InsertCols { at, n },
            };
            apply_structural_wb(&mut wb, sheet_idx, &op);
            assert_eq!(wb.coord_epoch(), epoch0, "{label}: apply_structural_wb mutated coord_epoch");
        }

        let after_cells: Vec<_> = wb.sheets.iter().map(|s| s.used_bounds()).collect();
        let after_formulas: Vec<_> = wb
            .sheets
            .iter()
            .map(|s| s.formula_of(0, 0).map(str::to_owned))
            .collect();
        assert_eq!(after_cells, snap_cells, "{label}: bounds mutated");
        assert_eq!(after_formulas, snap_formulas, "{label}: cross-sheet formula mutated");
    };

    let base_wb = || {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "S".into();
        let mut other = Sheet::new("Ref");
        other.set(0, 0, formula("=S!A1048576+S!XFD1"));
        wb.sheets.push(other);
        wb
    };

    let row_tx = CoordTransform::from_structural(0, &Structural::InsertRows { at: 0, n: 1 });
    let col_tx = CoordTransform::from_structural(0, &Structural::InsertCols { at: 0, n: 1 });
    let multi_row_tx = CoordTransform::from_multi_insert(0, Axis::Row, vec![0, 5]);
    let multi_col_tx = CoordTransform::from_multi_insert(0, Axis::Col, vec![0, 5]);

    // 1. Value + cross-sheet formula (exact A3 peer-review repro!)
    {
        let mut wb = base_wb();
        wb.sheets[0].set(last_r, 0, num(7.0));
        assert_overflow_untouched("row value", wb.clone(), row_tx.clone());
        assert_overflow_untouched("multi_row value", wb, multi_row_tx.clone());

        let mut wbc = base_wb();
        wbc.sheets[0].set(0, last_c, num(7.0));
        assert_overflow_untouched("col value", wbc.clone(), col_tx.clone());
        assert_overflow_untouched("multi_col value", wbc, multi_col_tx.clone());
    }

    // 2. Explicit styles + row_styles / col_styles
    {
        let mut wb = base_wb();
        wb.sheets[0].set_style(last_r, 0, 2);
        assert_overflow_untouched("row explicit style", wb, row_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].set_style(0, last_c, 2);
        assert_overflow_untouched("col explicit style", wb, col_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].set_row_style(last_r, 2);
        assert_overflow_untouched("row_styles tail", wb, row_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].set_col_style(last_c, 2);
        assert_overflow_untouched("col_styles tail", wb, col_tx.clone());
    }

    // 3. Merges
    {
        let mut wb = base_wb();
        wb.sheets[0].merges.push((last_r - 1, 0, last_r, 1));
        assert_overflow_untouched("row merge", wb, row_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].merges.push((0, last_c - 1, 1, last_c));
        assert_overflow_untouched("col merge", wb, col_tx.clone());
    }

    // 4. Tables (at tail AND expansion at r2 + 1 when !totals_row)
    {
        let mut wb = base_wb();
        wb.sheets[0].tables.push(table("TailRowT", (last_r - 2, 0, last_r, 2)));
        assert_overflow_untouched("row table", wb, row_tx.clone());

        let mut wb = base_wb();
        let mut exp_t = table("ExpandT", (last_r - 2, 0, last_r - 1, 2));
        exp_t.totals_row = false;
        wb.sheets[0].tables.push(exp_t);
        // Normal cells at `last_r - 1` map to `last_r` under MultiInsert [0, last_r] (no cell overflow),
        // but the totals-less table ALSO expands at `r2 + 1 == last_r` -> `r2 + 2 == MAX_ROWS` -> Overflow!
        let expand_multi = CoordTransform::from_multi_insert(0, Axis::Row, vec![0, last_r]);
        assert_overflow_untouched("multi_insert table expansion at tail", wb, expand_multi);

        let mut wb = base_wb();
        wb.sheets[0].tables.push(table("TailColT", (0, last_c - 2, 2, last_c)));
        assert_overflow_untouched("col table", wb, col_tx.clone());
    }

    // 5. Pivots (wb.pivots: row overflow + col overflow)
    {
        let mut wb = base_wb();
        let sid = wb.sheets[0].identity;
        let spec2 = PivotSpec2 {
            source: (last_r - 2, 0, last_r, 1),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        };
        let p = PivotTableModel::new("PT".into(), "S".into(), Some(sid), 1, (0, 0), spec2);
        wb.pivots.push(p);
        assert_overflow_untouched("row pivot source", wb, row_tx.clone());

        let mut wb = base_wb();
        let sid = wb.sheets[0].identity;
        let spec_col = PivotSpec2 {
            source: (0, last_c - 1, 2, last_c),
            rows: vec![AxisField::plain(last_c - 1)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: last_c,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        };
        let p_col = PivotTableModel::new("PTCol".into(), "S".into(), Some(sid), 0, (0, 0), spec_col);
        wb.pivots.push(p_col);
        assert_overflow_untouched("col pivot source", wb, col_tx.clone());
    }

    // 6. Sparklines (same-sheet anchor & cross-sheet data rect)
    {
        let mut wb = base_wb();
        wb.sheets[0].sparklines.push(Sparkline {
            r: last_r,
            c: 0,
            source_sheet: None,
            rect: (0, 0, 2, 0),
            ..Default::default()
        });
        assert_overflow_untouched("row sparkline anchor", wb, row_tx.clone());

        let mut wb = base_wb();
        wb.sheets[1].sparklines.push(Sparkline {
            r: 0,
            c: 0,
            source_sheet: Some("s".into()),
            rect: (0, last_c - 1, 0, last_c),
            ..Default::default()
        });
        assert_overflow_untouched("col cross-sheet sparkline rect", wb, col_tx.clone());
    }

    // 7. Notes, Threads, Hyperlinks (with span), Rich, IgnoredErrors
    {
        let mut wb = base_wb();
        wb.sheets[0].notes.insert(
            CellRef::new(last_r, 0),
            Note { r: last_r, c: 0, author: "a".into(), text: "n".into() },
        );
        assert_overflow_untouched("row note", wb, row_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].threads.insert(
            CellRef::new(0, last_c),
            ThreadedComment {
                r: 0,
                c: last_c,
                resolved: false,
                entries: vec![ThreadEntry {
                    id: "1".into(),
                    author: "a".into(),
                    timestamp: "t".into(),
                    text: "x".into(),
                }],
            },
        );
        assert_overflow_untouched("col thread", wb, col_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].hyperlinks.insert(
            (last_r - 1, 0),
            Hyperlink { span: (1, 0), ..Default::default() },
        );
        assert_overflow_untouched("row hyperlink span", wb, row_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].rich.insert((0, last_c), vec![RichRun::plain("x")]);
        assert_overflow_untouched("col rich", wb, col_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].ignored_errors.insert((last_r, 0));
        assert_overflow_untouched("row ignored_error", wb, row_tx.clone());
    }

    // 8. Arrays/Spills, AutoFilter, Scenarios/ProtectedRanges, LayoutAndPage, Charts, ExternalSources
    {
        let mut wb = base_wb();
        wb.sheets[0].spill_shapes.insert(CellRef::new(last_r - 1, 0), (2, 1));
        assert_overflow_untouched("row spill_shapes", wb, row_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].filter = Some(autofilter((0, last_c - 1, 3, last_c)));
        assert_overflow_untouched("col autofilter", wb, col_tx.clone());

        let mut wb = base_wb();
        let mut sc = Scenario::new("S");
        sc.cells.push(((last_r, 0), "1".into()));
        wb.sheets[0].scenarios.push(sc);
        assert_overflow_untouched("row scenario", wb, row_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0]
            .protected_ranges
            .push(ProtectedRange::new("P", vec![(0, last_c, 1, last_c)], ""));
        assert_overflow_untouched("col protected_range", wb, col_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].rows.set(last_r, 40.0);
        assert_overflow_untouched("row custom height", wb, row_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].hidden_cols.insert(last_c);
        assert_overflow_untouched("col hidden_cols", wb, col_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].freeze = Some((last_r, 0));
        assert_overflow_untouched("row freeze", wb, row_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].pictures.push(Picture { rect: (0, last_c, 1, last_c), ..Picture::default() });
        assert_overflow_untouched("col picture", wb, col_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].textboxes.push(TextBox { from: (0, 0, last_r, 0), to: (1, 0, last_r, 0), ..TextBox::default() });
        assert_overflow_untouched("row textbox", wb, row_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].charts.push(Chart { anchor: (0, last_c, 2, last_c), ..Chart::default() });
        assert_overflow_untouched("col chart anchor", wb, col_tx.clone());

        let mut wb = base_wb();
        wb.sheets[0].page.row_breaks.push(last_r);
        assert_overflow_untouched("row page break", wb, row_tx.clone());

        let mut wb = base_wb();
        wb.sources.push(Source {
            name: "Ext".into(),
            kind: SourceKind::Internal { sheet: "S".into(), rect: (last_r - 1, 0, last_r, 1) },
            at: (0, 0),
            target_sheet: Some("Ref".into()),
            rows: 2,
            cols: 2,
            csv_opts: None,
        });
        assert_overflow_untouched("row external source", wb, row_tx.clone());

        // MultiInsert duplicate tail slot overflow (positions [last_r, last_r] pushes 2nd slot to MAX_ROWS!)
        let wb_empty = base_wb();
        let dup_tail = CoordTransform::from_multi_insert(0, Axis::Row, vec![last_r, last_r]);
        assert_overflow_untouched("multi_insert duplicate tail", wb_empty, dup_tail);
    }
}

#[test]
fn whole_axis_insert_allows_full_axis_rules_and_non_overflowing_objects_and_bounds_physical_mapper() {
    use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule};
    use sheetcore::dv::{DataValidation, DvKind};
    use sheetcore::refs::Axis;
    use sheetcore::structural::{Structural, apply_structural_wb};
    use sheetcore::sync::{MAX_COLS, MAX_ROWS};
    use sheetcore::transform::CoordTransform;
    use sheetcore::tx::{TxIntent, WorkbookTx};

    let last_r = MAX_ROWS - 1;
    let last_c = MAX_COLS - 1;

    // 1. Full-axis CF/DV rules + col_styles + non-overflowing Table/Pivot/AutoFilter/Merge/Array
    //    MUST succeed on whole-axis InsertRows & InsertCols!
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "S".into();
    wb.sheets[0].set(1, 1, num(10.0));
    wb.sheets[0].set_col_style(0, 3); // full-column style must NOT block InsertRows
    wb.sheets[0].set_row_style(0, 4); // full-row style must NOT block InsertCols
    wb.sheets[0].cf.blocks.push(CfBlock {
        ranges: vec![(0, 0, last_r, 0), (0, 0, 0, last_c)],
        rules: vec![CfRule {
            kind: CfKind::CellIs {
                op: CfOp::Greater,
                a: "0".into(),
                b: String::new(),
                dxf: 0,
            },
            stop: false,
            priority: 1,
        }],
        pivot: false,
    });
    wb.sheets[0].dv.push(DataValidation {
        ranges: vec![(0, 0, last_r, 0), (0, 0, 0, last_c)],
        kind: DvKind::Any,
        ..Default::default()
    });
    wb.sheets[0].tables.push(table("T1", (0, 0, 3, 2)));
    wb.sheets[0].filter = Some(autofilter((0, 0, 3, 2)));
    wb.sheets[0].merges.push((5, 0, 6, 1));
    wb.sheets[0].arrays.push((CellRef::new(8, 0), (8, 0, 9, 1)));
    let sid = wb.sheets[0].identity;
    let spec2 = PivotSpec2 {
        source: (0, 0, 3, 2),
        rows: vec![AxisField::plain(0)],
        cols: Vec::new(),
        values: vec![ValueField {
            col: 1,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: Vec::new(),
        layout: PivotLayout::default(),
    };
    wb.pivots
        .push(PivotTableModel::new("P1".into(), "S".into(), Some(sid), 0, (12, 0), spec2));

    // Whole-axis InsertRows at 0 succeeds cleanly!
    WorkbookTx::execute(
        &mut wb,
        TxIntent::from_structural(0, &Structural::InsertRows { at: 0, n: 1 }),
        (0, 0, 0),
    )
    .expect("whole-axis InsertRows with full-axis CF/DV, col_style, and non-overflowing objects must succeed");
    assert_eq!(wb.sheets[0].value(2, 1), Value::Number(10.0));
    assert_eq!(wb.sheets[0].tables[0].range, (1, 0, 4, 2));
    assert_eq!(wb.sheets[0].cf.blocks[0].ranges[0], (0, 0, last_r, 0));
    assert_eq!(wb.sheets[0].dv[0].ranges[0], (0, 0, last_r, 0));

    // Whole-axis InsertCols at 0 succeeds cleanly!
    WorkbookTx::execute(
        &mut wb,
        TxIntent::from_structural(0, &Structural::InsertCols { at: 0, n: 1 }),
        (0, 0, 0),
    )
    .expect("whole-axis InsertCols with full-axis CF/DV, row_style, and non-overflowing objects must succeed");
    assert_eq!(wb.sheets[0].value(2, 2), Value::Number(10.0));
    assert_eq!(wb.sheets[0].tables[0].range, (1, 1, 4, 3));
    assert_eq!(wb.sheets[0].cf.blocks[0].ranges[1], (1, 0, 1, last_c));
    assert_eq!(wb.sheets[0].dv[0].ranges[1], (1, 0, 1, last_c));

    // 2. Physical mapper parity with CoordTransform::map_index at grid limits!
    let r_shift = sheetcore::refs::Shift {
        axis: Axis::Row,
        at: 0,
        n: 1,
        delete: false,
        ..Default::default()
    };
    let r_tx = CoordTransform::from_structural(0, &Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(r_shift.map_bounded(last_r), r_tx.map_index(last_r));
    assert_eq!(r_shift.map_bounded(last_r), None);
    assert_eq!(r_shift.map_bounded(last_r - 1), Some(last_r));
    let r_mtx = CoordTransform::from_multi_insert(0, Axis::Row, vec![0, 5]);
    assert_eq!(r_mtx.map_index(last_r - 1), None);
    assert_eq!(r_mtx.map_index(last_r - 2), Some(last_r));

    let c_shift = sheetcore::refs::Shift {
        axis: Axis::Col,
        at: 0,
        n: 1,
        delete: false,
        ..Default::default()
    };
    let c_tx = CoordTransform::from_structural(0, &Structural::InsertCols { at: 0, n: 1 });
    assert_eq!(c_shift.map_bounded(last_c), c_tx.map_index(last_c));
    assert_eq!(c_shift.map_bounded(last_c), None);
    assert_eq!(c_shift.map_bounded(last_c - 1), Some(last_c));

    // 3. Low-level Sheet::insert_rows / insert_cols can NEVER create out-of-grid coordinates (>= MAX_ROWS / MAX_COLS).
    let mut raw_sh = Sheet::new("Raw");
    raw_sh.set(last_r, 0, num(9.0));
    raw_sh.set_style(last_r, 0, 5);
    raw_sh.insert_rows(0, 1);
    assert!(raw_sh.get(MAX_ROWS, 0).is_none());
    assert!(raw_sh.explicit_style_of(MAX_ROWS, 0).is_none());
    assert!(raw_sh.used_bounds().is_none_or(|b| b.2 < MAX_ROWS));

    let mut raw_sh_c = Sheet::new("RawC");
    raw_sh_c.set(0, last_c, num(9.0));
    raw_sh_c.set_style(0, last_c, 5);
    raw_sh_c.insert_cols(0, 1);
    assert!(raw_sh_c.get(0, MAX_COLS).is_none());
    assert!(raw_sh_c.explicit_style_of(0, MAX_COLS).is_none());
    assert!(raw_sh_c.used_bounds().is_none_or(|b| b.3 < MAX_COLS));

    // 4. apply_structural_wb on non-overflowing sheet still works normally.
    let mut ok_wb = Workbook::new_blank();
    ok_wb.sheets[0].set(0, 0, num(1.0));
    let ep = ok_wb.coord_epoch();
    apply_structural_wb(&mut ok_wb, 0, &Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(ok_wb.sheets[0].value(1, 0), Value::Number(1.0));
    assert!(ok_wb.coord_epoch() > ep);
}

#[test]
fn edge_pinned_rules_pivot_filter_layout_and_uniform_tail_styles_allow_insert_and_roundtrip() {
    use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Dxf};
    use sheetcore::dv::{DataValidation, DvKind};
    use sheetcore::external::{Kind as SourceKind, Source};
    use sheetcore::protection::ProtectedRange;
    use sheetcore::refs::Axis;
    use sheetcore::room_tx::AxisStructuralPatch;
    use sheetcore::sparkline::Sparkline;
    use sheetcore::structural::Structural;
    use sheetcore::style::CellStyle;
    use sheetcore::sync::{MAX_COLS, MAX_ROWS};
    use sheetcore::transform::CoordTransform;
    use sheetcore::tx::{TxError, TxIntent, WorkbookTx};
    use std::io::Read;

    let last_r = MAX_ROWS - 1;
    let last_c = MAX_COLS - 1;

    // 1. Real-world edge-pinned CF/DV (`A20:A1048576`, `B24:B1048576`, `B2:XFD2`, `A1048576`),
    //    whole-column & interior-pinned Pivot sources (`A:H`, `A2:H1048576`),
    //    full-width & bottom-pinned AutoFilter (`A10:XFD50`, `A10:H1048576`),
    //    edge-pinned ProtectedRanges & PrintArea, full-axis Sparkline & ExternalSource,
    //    uniform trailing col_styles/row_styles/rows/cols/hidden intervals, and
    //    uniform/redundant explicit tail styles MUST all allow InsertRows/InsertCols/MultiInsert!
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("PivotOut"));
    let sid0 = wb.sheets[0].identity;

    let mut font_st = CellStyle::default();
    font_st.bold = true;
    let bold_sid = wb.styles.intern(font_st);
    let mut fill_st = CellStyle::default();
    fill_st.fill = Some([255, 240, 200]);
    let fill_sid = wb.styles.intern(fill_st);

    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, Cell { value: Value::Text("Key".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("Val".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("A".into()), formula: None });
        sh.set(1, 1, num(10.0));
        sh.set(19, 0, Cell { value: Value::Text("Row20".into()), formula: None });
        sh.set(19, 1, num(20.0));

        // Bottom-pinned, right-pinned, and last-row-only CF & DV rules (real Excel/WPS patterns).
        sh.cf.dxfs.push(Dxf::default());
        sh.cf.blocks.push(CfBlock {
            ranges: vec![
                (19, 0, last_r, 0),      // A20:A1048576 (货柜跟踪表 pattern)
                (23, 1, last_r, 1),      // B24:B1048576 (汇总附表 pattern)
                (1, 1, 1, last_c),       // B2:XFD2 (right-pinned row rule)
                (last_r, 3, last_r, 3),  // D1048576 (pushed off bottom cleanly on InsertRows)
            ],
            rules: vec![CfRule {
                kind: CfKind::CellIs {
                    op: CfOp::Greater,
                    a: "0".into(),
                    b: String::new(),
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        sh.dv.push(DataValidation {
            ranges: vec![(10, 5, last_r, 5), (2, 2, 2, last_c)],
            kind: DvKind::Any,
            ..Default::default()
        });

        // Full-width AutoFilter (`A10:XFD50`) on sheet 0 (汇总附表/货柜跟踪表 pattern).
        sh.filter = Some(autofilter((9, 0, 49, last_c)));

        // Edge-pinned ProtectedRange & PrintArea.
        sh.protected_ranges
            .push(ProtectedRange::new("Cols", vec![(1, 0, last_r, 3), (2, 1, 5, last_c)], ""));
        sh.page.print_area = Some((0, 0, last_r, 7));

        // Full-axis sparkline data rect (anchor safely at A2).
        sh.sparklines.push(Sparkline {
            r: 1,
            c: 8,
            source_sheet: None,
            rect: (0, 1, last_r, 1),
            ..Default::default()
        });

        // Trailing uniform col_styles (16..=16383, exact 绩效大表 pattern) & row_styles (500..=last_r).
        sh.col_styles.set_range(16, last_c, bold_sid);
        sh.row_styles.set_range(500, last_r, fill_sid);

        // Uniform trailing row heights, col widths, and hidden rows/cols reaching the sheet edge.
        sh.rows.set_many((last_r - 20..=last_r).map(|r| (r, 28.0)));
        sh.cols.set_many((16_000..=last_c).map(|c| (c, 96.0)));
        sh.hidden_rows_user.insert_range(1000, last_r);
        sh.hidden_cols.insert_range(200, last_c);

        // Redundant explicit style at (last_r, 20) matching row_styles[last_r] (fill_sid),
        // plus uniform explicit style across rows 100..=last_r on col 2 (outside row_styles? row_styles starts at 500,
        // so rows 499..=last_r on col 2 share bold_sid explicitly!).
        sh.set_style(last_r, 20, fill_sid);
        sh.set_style_rect(499, 2, last_r, 2, bold_sid);
    }

    // Whole-column PivotTable source (`Data!$A:$H` -> `(0, 0, last_r, 7)`, exact 绩效大表 pattern)
    // AND interior-pinned PivotTable source (`Data!$A$2:$H$1048576`).
    let make_pivot = |name: &str, anchor_r: u32, source: (u32, u32, u32, u32)| {
        let spec2 = PivotSpec2 {
            source,
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        };
        PivotTableModel::new(name.into(), "Data".into(), Some(sid0), 1, (anchor_r, 0), spec2)
    };
    wb.pivots.push(make_pivot("PTWhole", 0, (0, 0, last_r, 7)));
    wb.pivots.push(make_pivot("PTHeaderRow2", 10, (1, 0, last_r, 7)));

    // Full-axis internal ExternalSource (`Data!$A:$B`).
    wb.sources.push(Source {
        name: "SrcWhole".into(),
        kind: SourceKind::Internal { sheet: "Data".into(), rect: (0, 0, last_r, 1) },
        at: (0, 10),
        target_sheet: Some("PivotOut".into()),
        rows: 2,
        cols: 2,
        csv_opts: None,
    });

    // --- A) Whole-row InsertRows at row 20 (at = 19, n = 1) ---
    let before_row_ins = wb.clone();
    let row_op = Structural::InsertRows { at: 19, n: 1 };
    let patch_row = AxisStructuralPatch::prepare(&wb, 0, row_op.clone())
        .expect("AxisStructuralPatch::prepare InsertRows(19, 1) must succeed");

    let mut wb_tx = wb.clone();
    let mut undo = UndoStack::new();
    let commit = WorkbookTx::execute(&mut wb_tx, TxIntent::from_structural(0, &row_op), (0, 19, 0))
        .expect("InsertRows(19, 1) must succeed");
    undo.push_tx(commit);

    // Verify shifted & pinned semantics!
    assert_eq!(wb_tx.sheets[0].value(20, 0), Value::Text("Row20".into()));
    assert_eq!(
        wb_tx.sheets[0].cf.blocks[0].ranges,
        vec![(20, 0, last_r, 0), (24, 1, last_r, 1), (1, 1, 1, last_c)],
        "A20:A1048576 -> A21:A1048576, B24:B1048576 -> B25:B1048576, B2:XFD2 unchanged, D1048576 dropped"
    );
    assert_eq!(wb_tx.sheets[0].dv[0].ranges, vec![(10, 5, last_r, 5), (2, 2, 2, last_c)]);
    assert_eq!(wb_tx.pivots.len(), 2, "pivots must NEVER be dropped on InsertRows");
    assert_eq!(wb_tx.pivots[0].spec.source, (0, 0, last_r, 7));
    assert_eq!(wb_tx.pivots[1].spec.source, (1, 0, last_r, 7));
    assert_eq!(wb_tx.sheets[0].filter.as_ref().unwrap().range, (9, 0, 50, last_c));
    assert_eq!(wb_tx.sheets[0].protected_ranges[0].sqref, vec![(1, 0, last_r, 3), (2, 1, 5, last_c)]);
    assert_eq!(wb_tx.sheets[0].page.print_area, Some((0, 0, last_r, 7)));
    assert_eq!(wb_tx.sheets[0].sparklines[0].rect, (0, 1, last_r, 1));
    assert_eq!(wb_tx.sheets[0].hidden_rows_user.intervals(), &[(1001, last_r)]);
    assert_eq!(wb_tx.sheets[0].row_styles.get(&last_r), Some(&fill_sid));
    assert_eq!(wb_tx.sheets[0].style_of(last_r, 2), bold_sid);
    assert!(matches!(
        wb_tx.sources[0].kind,
        SourceKind::Internal { rect: (0, 0, r2, 1), .. } if r2 == last_r
    ));

    // Offline Undo & Redo must restore exact pre-insert state (including D1048576 CF & row_styles[500]).
    assert!(undo.undo_workbook(&mut wb_tx, |_, _, _, _| true).is_some());
    assert_eq!(wb_tx.sheets[0].cf.blocks[0].ranges, before_row_ins.sheets[0].cf.blocks[0].ranges);
    assert_eq!(wb_tx.sheets[0].row_styles, before_row_ins.sheets[0].row_styles);
    assert_eq!(wb_tx.sheets[0].hidden_rows_user, before_row_ins.sheets[0].hidden_rows_user);
    assert!(undo.redo_workbook(&mut wb_tx, |_, _, _, _| true).is_some());
    assert_eq!(wb_tx.sheets[0].cf.blocks[0].ranges, vec![(20, 0, last_r, 0), (24, 1, last_r, 1), (1, 1, 1, last_c)]);

    // Collab AxisStructuralPatch forward + undo + redo must match bit-for-bit!
    let mut wb_collab = before_row_ins.clone();
    assert!(patch_row.apply(&mut wb_collab, true));
    assert_eq!(wb_collab.sheets[0].cf.blocks[0].ranges, wb_tx.sheets[0].cf.blocks[0].ranges);
    assert_eq!(wb_collab.pivots[0].spec.source, (0, 0, last_r, 7));
    assert!(patch_row.apply(&mut wb_collab, false));
    assert_eq!(wb_collab.sheets[0].cf.blocks[0].ranges, before_row_ins.sheets[0].cf.blocks[0].ranges);
    assert_eq!(wb_collab.sheets[0].row_styles, before_row_ins.sheets[0].row_styles);
    assert_eq!(wb_collab.sheets[0].styles, before_row_ins.sheets[0].styles);
    assert_eq!(wb_collab.sheets[0].hidden_rows_user, before_row_ins.sheets[0].hidden_rows_user);
    assert!(patch_row.apply(&mut wb_collab, true));

    // --- B) Whole-col InsertCols at col C (at = 2, n = 1) with trailing col_styles 16..=16383,
    //        full-width AutoFilter, hidden_cols 200..=16383, right-pinned CF/DV/ProtectedRange ---
    let before_col_ins = wb_tx.clone();
    let col_op = Structural::InsertCols { at: 2, n: 1 };
    let patch_col = AxisStructuralPatch::prepare(&wb_tx, 0, col_op.clone())
        .expect("AxisStructuralPatch::prepare InsertCols(2, 1) must succeed");
    WorkbookTx::execute(&mut wb_tx, TxIntent::from_structural(0, &col_op), (0, 0, 2))
        .expect("InsertCols(2, 1) must succeed");
    assert_eq!(wb_tx.sheets[0].filter.as_ref().unwrap().range, (9, 0, 50, last_c));
    assert_eq!(wb_tx.sheets[0].col_styles.get(&last_c), Some(&bold_sid));
    assert_eq!(wb_tx.sheets[0].hidden_cols.intervals(), &[(201, last_c)]);
    assert_eq!(wb_tx.pivots[0].spec.source, (0, 0, last_r, 8));
    assert_eq!(wb_tx.sheets[0].cf.blocks[0].ranges[2], (1, 1, 1, last_c));
    assert_eq!(wb_tx.sheets[0].dv[0].ranges[1], (2, 3, 2, last_c));
    assert!(patch_col.apply(&mut wb_collab, true));
    assert_eq!(wb_collab.sheets[0].col_styles, wb_tx.sheets[0].col_styles);
    assert!(patch_col.apply(&mut wb_collab, false));
    assert_eq!(wb_collab.sheets[0].col_styles, before_col_ins.sheets[0].col_styles);
    assert_eq!(wb_collab.sheets[0].styles, before_col_ins.sheets[0].styles);
    assert_eq!(wb_collab.sheets[0].hidden_cols, before_col_ins.sheets[0].hidden_cols);

    // --- C) MultiInsert (Subtotal path) with bottom-pinned CF/DV + trailing hidden/row_styles + whole-col Pivot ---
    let mut wb_multi = before_row_ins.clone();
    let multi_tx = CoordTransform::from_multi_insert(0, Axis::Row, vec![10, 25]);
    WorkbookTx::execute(&mut wb_multi, TxIntent::Transform(multi_tx), (0, 10, 0))
        .expect("MultiInsert with edge-pinned CF/DV/Pivot and uniform trailing metadata must succeed");
    assert_eq!(wb_multi.sheets[0].cf.blocks[0].ranges[0], (20, 0, last_r, 0));
    assert_eq!(wb_multi.sheets[0].cf.blocks[0].ranges[1], (24, 1, last_r, 1));
    assert_eq!(wb_multi.sheets[0].hidden_rows_user.intervals(), &[(1002, last_r)]);
    assert_eq!(wb_multi.pivots[0].spec.source, (0, 0, last_r, 7));

    // --- D) Partial-band CellShift Vertical with uniform explicit style down to row 1_048_575 ---
    let mut wb_band = Workbook::new_blank();
    let b_sid = wb_band.styles.intern(CellStyle { bold: true, ..Default::default() });
    wb_band.sheets[0].set(19, 0, num(42.0));
    wb_band.sheets[0].set_style_rect(1, 0, last_r, 0, b_sid);
    let band_op = CellShift::new((19, 0, 19, 0), Shift::Vertical, true);
    assert_eq!(band_op.preflight(&wb_band, 0), Ok(()));
    assert!(band_op.apply(&mut wb_band, 0));
    assert_eq!(wb_band.sheets[0].value(20, 0), Value::Number(42.0));
    assert_eq!(wb_band.sheets[0].style_of(last_r, 0), b_sid);
    assert!(wb_band.sheets[0].explicit_style_of(MAX_ROWS, 0).is_none());

    // Distinct isolated style on A1048576 MUST still reject partial CellShift!
    let i_sid = wb_band.styles.intern(CellStyle { italic: true, ..Default::default() });
    wb_band.sheets[0].set_style(last_r, 0, i_sid);
    assert_eq!(band_op.preflight(&wb_band, 0), Err(CellShiftConflict::Overflow));

    // --- E) XLSX Save & Reload with whole-col PivotTable after InsertRows: XML must NEVER write row 1048577! ---
    let tmp = tempfile::tempdir().unwrap();
    let base_path = tmp.path().join("whole_col_pivot.xlsx");
    let mut wb_save = Workbook::new_blank();
    wb_save.sheets[0].name = "Src".into();
    wb_save.sheets.push(Sheet::new("Out"));
    let src_sid = wb_save.sheets[0].identity;
    wb_save.sheets[0].set(0, 0, Cell { value: Value::Text("Cat".into()), formula: None });
    wb_save.sheets[0].set(0, 1, Cell { value: Value::Text("Amt".into()), formula: None });
    wb_save.sheets[0].set(1, 0, Cell { value: Value::Text("X".into()), formula: None });
    wb_save.sheets[0].set(1, 1, num(5.0));
    let pt_spec = PivotSpec2 {
        source: (0, 0, last_r, 1),
        rows: vec![AxisField::plain(0)],
        cols: Vec::new(),
        values: vec![ValueField {
            col: 1,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: Vec::new(),
        layout: PivotLayout::default(),
    };
    wb_save
        .pivots
        .push(PivotTableModel::new("PWhole".into(), "Src".into(), Some(src_sid), 1, (0, 0), pt_spec));
    sheetcore::xlsx::save(&base_path, &wb_save).expect("initial pivot xlsx save");

    // Whole columns are kept as a setting, and the records in use as the current source.
    let mut wb_reloaded = sheetcore::xlsx::load(&base_path).expect("reload pivot xlsx");
    assert_eq!(wb_reloaded.pivots[0].spec.source, (0, 0, 1, 1));
    assert!(wb_reloaded.pivots[0].options.source_whole_columns);
    WorkbookTx::execute(
        &mut wb_reloaded,
        TxIntent::from_structural(0, &Structural::InsertRows { at: 1, n: 1 }),
        (0, 1, 0),
    )
    .expect("InsertRows on reloaded whole-column pivot workbook must succeed");
    assert!(wb_reloaded.pivots[0].options.source_whole_columns);

    let out_path = tmp.path().join("whole_col_pivot_after_insert.xlsx");
    sheetcore::xlsx::save(&out_path, &wb_reloaded).expect("save after InsertRows must succeed");

    // Inspect raw pivotCacheDefinition XML inside the saved .xlsx to verify valid <= 1048576 ref!
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&out_path).unwrap()).unwrap();
    let mut saw_cache = false;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let ename = entry.name().unwrap();
        if ename.starts_with("xl/pivotCache/pivotCacheDefinition") && ename.ends_with(".xml") {
            saw_cache = true;
            let mut xml = String::new();
            entry.read_to_string(&mut xml).unwrap();
            assert!(
                !xml.contains("1048577"),
                "pivotCacheDefinition XML must never write out-of-bounds row 1048577: {xml}"
            );
            assert!(
                xml.contains("ref=\"A1:B1048576\""),
                "pivotCacheDefinition XML must preserve full-column ref A1:B1048576: {xml}"
            );
        }
    }
    assert!(saw_cache, "expected pivotCacheDefinition XML in saved xlsx");

    let wb_final = sheetcore::xlsx::load(&out_path).expect("reload saved xlsx after InsertRows");
    assert_eq!(wb_final.pivots[0].spec.source, (0, 0, 2, 1));
    assert!(wb_final.pivots[0].options.source_whole_columns);
    assert_eq!(wb_final.sheets[0].value(2, 1), Value::Number(5.0));

    // --- F) Negative guard: bottom-pinned AutoFilter works, but isolated tail row value still rejects! ---
    let mut wb_af = Workbook::new_blank();
    wb_af.sheets[0].filter = Some(autofilter((9, 0, last_r, 5)));
    WorkbookTx::execute(
        &mut wb_af,
        TxIntent::from_structural(0, &Structural::InsertRows { at: 2, n: 1 }),
        (0, 2, 0),
    )
    .expect("bottom-pinned row AutoFilter must shift start and keep end pinned");
    assert_eq!(wb_af.sheets[0].filter.as_ref().unwrap().range, (10, 0, last_r, 5));

    wb_af.sheets[0].set(last_r, 0, num(99.0));
    assert_eq!(
        WorkbookTx::execute(
            &mut wb_af,
            TxIntent::from_structural(0, &Structural::InsertRows { at: 2, n: 1 }),
            (0, 2, 0),
        )
        .unwrap_err(),
        TxError::Conflict(CellShiftConflict::Overflow),
        "real tail cell value at row 1_048_575 must STILL reject with Overflow"
    );
}
