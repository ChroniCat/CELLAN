use crate::formula::recalc_all_force;
use crate::model::{Cell, Value, Workbook};
use crate::refs::Axis;
use crate::room_tx::AxisPermutePatch;
use crate::sort_filter::Filter;
use crate::tx::{WorkbookTx, TxIntent};
use crate::undo::UndoStack;

fn number(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}

fn text(s: &str) -> Cell {
    Cell { value: Value::text(s), formula: None }
}

/// Amounts in A, a Y/N column in B, a remark column in C. B keeps `Y`, so rows 3 and 5 are
/// filtered out; row 7 is outside the filter and hidden by hand.
fn filtered_book(as_table: bool) -> Workbook {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for (c, name) in ["金额", "核对", "备注"].into_iter().enumerate() {
        sh.set(0, c as u32, text(name));
    }
    for (i, (amount, flag)) in [(100.0, "Y"), (200.0, "N"), (400.0, "Y"), (800.0, "N")].into_iter().enumerate() {
        sh.set(i as u32 + 1, 0, number(amount));
        sh.set(i as u32 + 1, 1, text(flag));
    }
    sh.set(6, 0, number(1600.0));
    sh.hidden_rows_user.insert(6);
    sh.set(0, 8, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(9,A2:A5)".into()) });
    let mut f = Filter::new(0, 0, 4, 2);
    f.allows.insert(1, std::iter::once("Y".to_owned()).collect());
    if as_table {
        sh.tables.push(crate::table::Table {
            name: "明细".into(),
            display: "明细".into(),
            range: (0, 0, 4, 2),
            columns: ["金额", "核对", "备注"].map(String::from).to_vec(),
            column_ids: vec![1, 2, 3],
            header_row: true,
            filter: Some(Box::new(f)),
            ..Default::default()
        });
    } else {
        sh.filter = Some(f);
    }
    let hidden = wb.filtered_rows_for_sheet(0);
    wb.sheet_mut(0).hidden_rows = hidden;
    recalc_all_force(&mut wb);
    assert_eq!(state(&mut wb), (100.0 + 400.0, vec![2, 4], vec![6]));
    wb
}

/// (小计, 筛选隐藏的行, 手工隐藏的行)
fn state(wb: &mut Workbook) -> (f64, Vec<u32>, Vec<u32>) {
    recalc_all_force(wb);
    let sh = wb.sheet(0);
    let Value::Number(total) = sh.value(0, 8) else { panic!("{:?}", sh.value(0, 8)) };
    (total, sh.hidden_rows.iter().copied().collect(), sh.hidden_rows_user.iter().copied().collect())
}

#[test]
fn m5p1_369_dragging_the_filter_column_out_shows_its_rows_again() {
    let mut wb = filtered_book(false);
    let mut undo = UndoStack::default();
    // Drop B before F: the filter keeps A:B and loses its only criterion.
    let intent = TxIntent::from_axis_move(0, Axis::Col, 1, 1, 5).unwrap();
    undo.push_tx(WorkbookTx::execute(&mut wb, intent, (0, 0, 0)).unwrap());
    let filter = wb.sheet(0).filter.clone().unwrap();
    assert_eq!((filter.range, filter.has_any_active()), ((0, 0, 4, 1), false));
    let open = (1500.0, Vec::new(), vec![6]);
    assert_eq!(state(&mut wb), open, "条件列移出后小计应含全部可见行");
    assert_eq!(wb.sheet(0).hidden_rows, wb.filtered_rows_for_sheet(0), "与重新应用一致");

    undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(state(&mut wb), (500.0, vec![2, 4], vec![6]), "撤销后筛选与小计复原");
    undo.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(state(&mut wb), open);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("moved.xlsx");
    crate::xlsx::save(&path, &wb).unwrap();
    assert_eq!(state(&mut crate::xlsx::load(&path).unwrap()), open, "重开后不再隐藏");
}

#[test]
fn m5p1_369_every_axis_move_entry_rebuilds_the_filtered_rows() {
    let open = (1500.0, Vec::new(), vec![6]);
    let shut = (500.0, vec![2, 4], vec![6]);

    let mut direct = filtered_book(false);
    crate::structural::move_cols_wb(&mut direct, 0, 1, 1, 5);
    assert_eq!(state(&mut direct), open);

    // The room applies the same move from its record, in both directions.
    let mut room = filtered_book(false);
    let patch = AxisPermutePatch::from_drop(&room, 0, Axis::Col, 1, 1, 5).unwrap();
    let wire = serde_json::to_string(&patch).unwrap();
    let patch: AxisPermutePatch = serde_json::from_str(&wire).unwrap();
    let before = room.sheet(0).filter.clone();
    for _ in 0..2 {
        assert!(patch.apply(&mut room, true));
        assert_eq!(state(&mut room), open);
        assert!(patch.apply(&mut room, false));
        assert_eq!(state(&mut room), shut, "房间撤销后条件、隐藏行和小计都复原");
        assert_eq!(room.sheet(0).filter, before);
    }
    // Another member changed the filter since: undo would overwrite that choice.
    assert!(patch.apply(&mut room, true));
    let filter = room.sheet_mut(0).filter.as_mut().unwrap();
    filter.allows.insert(0, std::iter::once("100".to_owned()).collect());
    let hidden = room.filtered_rows_for_sheet(0);
    room.sheet_mut(0).hidden_rows = hidden;
    assert!(!patch.apply(&mut room, false));
    assert_eq!(state(&mut room), (100.0, vec![2, 3, 4], vec![6]));

    // A move that keeps the criterion keeps the rows filtered.
    let mut inside = filtered_book(false);
    crate::structural::move_cols_wb(&mut inside, 0, 1, 1, 3);
    assert_eq!(state(&mut inside), shut);

    // Dragging the header row away ends the filter itself.
    let mut header = filtered_book(false);
    crate::structural::move_rows_wb(&mut header, 0, 0, 1, 12);
    if header.sheet(0).filter.is_none() {
        assert!(header.sheet(0).hidden_rows.is_empty(), "{:?}", header.sheet(0).hidden_rows);
    }

    // The other filter on the sheet still hides its own rows.
    let mut two = filtered_book(true);
    let sh = two.sheet_mut(0);
    sh.set(20, 0, text("状态"));
    for (r, s) in [(21, "留"), (22, "去")] {
        sh.set(r, 0, text(s));
    }
    let mut f = Filter::new(20, 0, 22, 0);
    f.allows.insert(0, std::iter::once("留".to_owned()).collect());
    sh.filter = Some(f);
    let hidden = two.filtered_rows_for_sheet(0);
    two.sheet_mut(0).hidden_rows = hidden;
    assert_eq!(two.sheet(0).hidden_rows.iter().copied().collect::<Vec<_>>(), [2, 4, 22]);
    crate::structural::move_cols_wb(&mut two, 0, 1, 1, 5);
    assert_eq!(two.sheet(0).hidden_rows, two.filtered_rows_for_sheet(0));
    assert!(two.sheet(0).hidden_rows.contains(&22));

    // A table filter comes back with the same undo.
    let mut table = filtered_book(true);
    let tables = table.sheet(0).tables.clone();
    let patch = AxisPermutePatch::from_drop(&table, 0, Axis::Col, 1, 1, 5).unwrap();
    assert!(patch.wire_valid());
    assert!(patch.apply(&mut table, true));
    assert_eq!(table.sheet(0).hidden_rows, table.filtered_rows_for_sheet(0));
    assert!(patch.apply(&mut table, false));
    assert_eq!(state(&mut table), shut);
    assert_eq!(table.sheet(0).tables, tables);
}
