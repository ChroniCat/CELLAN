use sheetcore::axis_structural_sync::AxisStructuralPatch;
use sheetcore::layout::{AxisStyles, StyleSpan};
use sheetcore::model::{Cell, CellRef, Value, Workbook};
use sheetcore::notes::{ThreadEntry, ThreadedComment};
use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::{PivotTableModel, compute_table};
use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use sheetcore::structural::{Structural, apply_structural_wb, delete_row_intervals_wb};
use sheetcore::style::CellStyle;
use sheetcore::sync::{BaselineBook, OutlineState};
use sheetcore::undo::{MetaEdit, UndoStack};

fn sample_thread(r: u32, c: u32, id: &str, text: &str) -> ThreadedComment {
    ThreadedComment {
        r,
        c,
        resolved: false,
        entries: vec![ThreadEntry {
            id: id.into(),
            author: "Alice".into(),
            timestamp: "2026-01-01T00:00:00Z".into(),
            text: text.into(),
        }],
    }
}

#[test]
fn workbook_clone_shares_arc_ptrs_for_last_meta_levels_threads_and_axis_styles() {
    let mut wb = Workbook::new_blank();

    // Populate a pivot table with non-empty last_meta.
    let mut src = sheetcore::Sheet::new("Data");
    src.set(0, 0, Cell { value: Value::text("Dept"), formula: None });
    src.set(0, 1, Cell { value: Value::text("Amt"), formula: None });
    for r in 1..=20u32 {
        src.set(r, 0, Cell { value: Value::text(format!("D{}", r % 4)), formula: None });
        src.set(r, 1, Cell { value: Value::Number(f64::from(r) * 10.0), formula: None });
    }
    let spec = PivotSpec2 {
        source: (0, 0, 20, 1),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        values: vec![ValueField {
            col: 1,
            agg: Agg::Sum,
            label: Some("Sum Amt".into()),
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut pivot = PivotTableModel::new("P1".into(), "Data".into(), None, 0, (0, 0), spec);
    pivot.last_meta = compute_table(&src, &pivot).meta;
    wb.pivots.push(pivot);

    // Populate row_levels, col_levels, threads, 500k contiguous row_styles, and 16k col_styles.
    let mut bold = CellStyle::default();
    bold.bold = true;
    let bold_sid = wb.styles.intern(bold);
    let mut italic = CellStyle::default();
    italic.italic = true;
    let italic_sid = wb.styles.intern(italic);

    let sh = &mut wb.sheets[0];
    for r in 1..=500u32 {
        sh.row_levels.insert(r, ((r % 3) + 1) as u8);
    }
    for c in 1..=30u32 {
        sh.col_levels.insert(c, 1);
    }
    sh.threads.insert(
        CellRef::new(2, 3),
        sample_thread(2, 3, "{11111111-1111-4111-8111-111111111111}", "Check row 3"),
    );
    sh.set_row_styles_batch((0..500_000u32).map(|r| (r, bold_sid)), 500_000);
    sh.set_col_styles_ranges([(0, 16_383, italic_sid)]);

    assert_eq!(sh.row_styles.span_count(), 1, "500k contiguous rows must compress to 1 span");
    assert_eq!(sh.row_styles.len(), 500_000);
    assert_eq!(sh.col_styles.span_count(), 1, "16,384 contiguous cols must compress to 1 span");
    assert_eq!(sh.col_styles.len(), 16_384);

    // Workbook::clone() must share Arc pointers in O(1) across all six fields.
    let mut cloned = wb.clone();
    assert!(wb.pivots[0].last_meta.ptr_eq(&cloned.pivots[0].last_meta));
    assert!(wb.sheets[0].row_levels.ptr_eq(&cloned.sheets[0].row_levels));
    assert!(wb.sheets[0].col_levels.ptr_eq(&cloned.sheets[0].col_levels));
    assert!(wb.sheets[0].threads.ptr_eq(&cloned.sheets[0].threads));
    assert!(wb.sheets[0].row_styles.ptr_eq(&cloned.sheets[0].row_styles));
    assert!(wb.sheets[0].col_styles.ptr_eq(&cloned.sheets[0].col_styles));

    // Mutating each field on `cloned` forks via CoW without touching `wb`.
    cloned.pivots[0].last_meta.anchor = (5, 5);
    assert!(!wb.pivots[0].last_meta.ptr_eq(&cloned.pivots[0].last_meta));
    assert_eq!(wb.pivots[0].last_meta.anchor, (0, 0));

    cloned.sheets[0].row_levels.insert(999, 2);
    assert!(!wb.sheets[0].row_levels.ptr_eq(&cloned.sheets[0].row_levels));
    assert!(!wb.sheets[0].row_levels.contains_key(&999));

    cloned.sheets[0].col_levels.insert(40, 2);
    assert!(!wb.sheets[0].col_levels.ptr_eq(&cloned.sheets[0].col_levels));
    assert!(!wb.sheets[0].col_levels.contains_key(&40));

    cloned.sheets[0].threads.insert(
        CellRef::new(9, 9),
        sample_thread(9, 9, "{22222222-2222-4222-8222-222222222222}", "Reply"),
    );
    assert!(!wb.sheets[0].threads.ptr_eq(&cloned.sheets[0].threads));
    assert!(!wb.sheets[0].threads.contains_key(&CellRef::new(9, 9)));

    cloned.sheets[0].set_row_style(250_000, italic_sid);
    assert!(!wb.sheets[0].row_styles.ptr_eq(&cloned.sheets[0].row_styles));
    assert_eq!(wb.sheets[0].row_styles.span_count(), 1);
    assert_eq!(wb.sheets[0].row_styles.get(&250_000), Some(&bold_sid));
    assert_eq!(cloned.sheets[0].row_styles.span_count(), 3);
    assert_eq!(cloned.sheets[0].row_styles.get(&250_000), Some(&italic_sid));

    cloned.sheets[0].set_col_style(100, bold_sid);
    assert!(!wb.sheets[0].col_styles.ptr_eq(&cloned.sheets[0].col_styles));
    assert_eq!(wb.sheets[0].col_styles.span_count(), 1);
    assert_eq!(cloned.sheets[0].col_styles.span_count(), 3);
}

#[test]
fn row_styles_500k_structural_insert_delete_and_permute_accuracy() {
    let mut wb = Workbook::new_blank();
    let mut s1 = CellStyle::default();
    s1.bold = true;
    let sid1 = wb.styles.intern(s1);
    let mut s2 = CellStyle::default();
    s2.italic = true;
    let sid2 = wb.styles.intern(s2);

    wb.sheets[0].set_row_styles_ranges([(0, 499_999, sid1), (600_000, 600_010, sid2)]);
    assert_eq!(wb.sheets[0].row_styles.span_count(), 2);
    assert_eq!(wb.sheets[0].row_styles.len(), 500_011);

    // Insert 5 rows inside the 500k span.
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 100, n: 5 });
    assert_eq!(
        wb.sheets[0].row_styles.spans(),
        &[
            StyleSpan::new(0, 99, sid1),
            StyleSpan::new(105, 500_004, sid1),
            StyleSpan::new(600_005, 600_015, sid2),
        ]
    );
    assert_eq!(wb.sheets[0].row_styles.get(&100), None);
    assert_eq!(wb.sheets[0].row_styles.get(&104), None);
    assert_eq!(wb.sheets[0].row_styles.get(&105), Some(&sid1));

    // Delete those 5 inserted rows -> must re-coalesce seamlessly back to 2 spans.
    apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 100, n: 5 });
    assert_eq!(
        wb.sheets[0].row_styles.spans(),
        &[
            StyleSpan::new(0, 499_999, sid1),
            StyleSpan::new(600_000, 600_010, sid2),
        ]
    );

    // Multi-interval delete across filtered rows.
    delete_row_intervals_wb(&mut wb, 0, &[(10, 19), (50, 59)]);
    assert_eq!(
        wb.sheets[0].row_styles.spans(),
        &[
            StyleSpan::new(0, 499_979, sid1),
            StyleSpan::new(599_980, 599_990, sid2),
        ]
    );
    assert_eq!(wb.sheets[0].row_styles.len(), 499_991);
}

#[test]
fn row_styles_levels_threads_xlsx_roundtrip_undo_and_collab() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sheet_cow_axis_styles.xlsx");

    let mut wb = Workbook::new_blank();
    let mut bold = CellStyle::default();
    bold.bold = true;
    let bold_sid = wb.styles.intern(bold.clone());
    let mut italic = CellStyle::default();
    italic.italic = true;
    let italic_sid = wb.styles.intern(italic.clone());

    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, Cell { value: Value::text("Header"), formula: None });
        sh.set(1, 0, Cell { value: Value::Number(42.0), formula: None });
        // 300 styled rows with an interior override -> 3 compressed spans.
        sh.set_row_styles_ranges([(0, 299, bold_sid)]);
        sh.set_row_styles_ranges([(100, 150, italic_sid)]);
        sh.set_col_styles_ranges([(2, 8, italic_sid)]);
        sh.row_levels.insert(1, 1);
        sh.row_levels.insert(2, 2);
        sh.col_levels.insert(3, 1);
        sh.layout_dirty = true;
        sh.threads.insert(
            CellRef::new(0, 0),
            sample_thread(0, 0, "{33333333-3333-4333-8333-333333333333}", "Roundtrip thread"),
        );
        sh.threads_dirty = true;
    }
    assert_eq!(wb.sheets[0].row_styles.span_count(), 3);
    assert_eq!(wb.sheets[0].col_styles.span_count(), 1);

    // 1) XLSX fresh save & reload round-trip.
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let mut reopened = sheetcore::xlsx::load(&path).unwrap();
    let rsh = &reopened.sheets[0];
    assert_eq!(rsh.row_styles.len(), 300);
    assert_eq!(rsh.row_styles.span_count(), 3);
    assert!(reopened.styles.get(rsh.row_styles.get(&0).copied().unwrap()).bold);
    assert!(reopened.styles.get(rsh.row_styles.get(&120).copied().unwrap()).italic);
    assert!(reopened.styles.get(rsh.row_styles.get(&299).copied().unwrap()).bold);
    assert_eq!(rsh.col_styles.len(), 7);
    assert_eq!(rsh.col_styles.span_count(), 1);
    assert!(reopened.styles.get(rsh.col_styles.get(&5).copied().unwrap()).italic);
    assert_eq!(rsh.row_levels.get(&1), Some(&1));
    assert_eq!(rsh.row_levels.get(&2), Some(&2));
    assert_eq!(rsh.col_levels.get(&3), Some(&1));
    assert_eq!(
        rsh.threads.get(&CellRef::new(0, 0)).unwrap().entries[0].text,
        "Roundtrip thread"
    );

    // 2) Delta edit + second save + reload (exercises xlsx_delta with AxisStyles & CoW metadata).
    reopened.sheets[0].set(1, 0, Cell { value: Value::Number(99.0), formula: None });
    sheetcore::xlsx::save_atomic(&path, &reopened).unwrap();
    let reopened2 = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened2.sheets[0].value(1, 0), Value::Number(99.0));
    assert_eq!(reopened2.sheets[0].row_styles.span_count(), 3);
    assert_eq!(reopened2.sheets[0].row_styles.len(), 300);
    assert_eq!(reopened2.sheets[0].col_styles.span_count(), 1);
    assert_eq!(reopened2.sheets[0].row_levels, reopened.sheets[0].row_levels);
    assert_eq!(reopened2.sheets[0].threads.len(), 1);

    // 3) Undo / Redo for CowBatch axis styles + MetaEdit::outline.
    let mut undo = UndoStack::default();
    let before_sheet = wb.sheets[0].clone();
    wb.apply_axis_style_uniform_to_sheet(
        0,
        false,
        &[],
        &[(100, 150)],
        &[],
        false,
        false,
        false,
        |st| {
            st.italic = false;
            st.bold = true;
        },
    );
    assert_eq!(
        wb.sheets[0].row_styles.span_count(),
        1,
        "uniform row style edit across [100..=150] must re-coalesce to 1 span"
    );
    let prepared = sheetcore::undo::PreparedCowBatch::from_sheets(
        "整行加粗",
        0,
        &before_sheet,
        &wb.sheets[0],
        (0, 100, 0),
        0,
    )
    .expect("axis style change must build PreparedCowBatch");
    undo.push_prepared_cow_batch(prepared);

    let before_rl = wb.sheets[0].row_levels.clone();
    let before_cl = wb.sheets[0].col_levels.clone();
    wb.sheets[0].row_levels.insert(5, 3);
    let after_rl = wb.sheets[0].row_levels.clone();
    undo.push_meta(
        "分级",
        (0, 5, 0),
        MetaEdit {
            sheet: 0,
            outline: Some((before_rl.clone(), after_rl.clone(), before_cl.clone(), before_cl.clone())),
            ..Default::default()
        },
    );

    assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheets[0].row_levels, before_rl);
    assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheets[0].row_styles.span_count(), 3);
    assert_eq!(wb.sheets[0].row_styles, before_sheet.row_styles);

    assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheets[0].row_styles.span_count(), 1);
    assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheets[0].row_levels, after_rl);

    // 4) Collab structural sync: BaselineBook + AxisStructuralPatch + OutlineState.
    let mut host = wb.clone();
    let mut peer = wb.clone();
    let mut baseline = BaselineBook::from_workbook(1, &host);
    let op = Structural::InsertRows { at: 50, n: 4 };
    let patch = AxisStructuralPatch::prepare(&host, 0, op.clone()).unwrap();
    baseline.shift_structural(0, &op);
    baseline.materialize();
    apply_structural_wb(&mut host, 0, &op);
    assert_eq!(host.sheets[0].row_styles, baseline.sheets[0].row_styles);
    assert_eq!(host.sheets[0].row_styles.span_count(), 2);

    // AxisStructuralPatch forward & undo round-trip on peer (row_styles, col_styles, levels, threads).
    assert!(patch.apply(&mut peer, true));
    assert_eq!(peer.sheets[0].row_styles, host.sheets[0].row_styles);
    assert_eq!(peer.sheets[0].col_styles, host.sheets[0].col_styles);
    assert_eq!(OutlineState::capture(&peer.sheets[0]), OutlineState::capture(&host.sheets[0]));
    assert_eq!(peer.sheets[0].threads, host.sheets[0].threads);

    assert!(patch.apply(&mut peer, false));
    assert_eq!(peer.sheets[0].row_styles, wb.sheets[0].row_styles);
    assert_eq!(peer.sheets[0].row_levels, wb.sheets[0].row_levels);
    assert_eq!(peer.sheets[0].threads, wb.sheets[0].threads);

    // AxisStyles direct equality with HashMap sanity check.
    let mut as_map = std::collections::HashMap::new();
    for (&r, &sid) in &host.sheets[0].row_styles {
        as_map.insert(r, sid);
    }
    assert_eq!(host.sheets[0].row_styles, as_map);
    assert_eq!(AxisStyles::from(as_map), host.sheets[0].row_styles);
}
