use sheetcore::{
    Cell, Value, Workbook,
    formula::recalc_all_force,
    model::CellRef,
    tx::{CellWrite, TxIntent, WorkbookTx},
    undo::UndoStack,
};

fn setup() -> Workbook {
    let mut b = Workbook::new_blank();
    b.sheets[0].set_with_dynamic_declaration(
        0,
        0,
        Cell {
            formula: Some("=SEQUENCE(3)".into()),
            ..Cell::default()
        },
        true,
    );
    recalc_all_force(&mut b);
    assert_eq!(b.sheets[0].value(1, 0), Value::Number(2.0));
    b
}

#[test]
fn m41_spill_save_after_clear() {
    let root = tempfile::tempdir().unwrap();
    let mut failures = Vec::new();
    for method in ["direct", "remove", "rect"] {
        let mut b = setup();
        b.calc_manual = true;
        let sh = &mut b.sheets[0];
        match method {
            "remove" => {
                sh.remove(1, 0);
            }
            "rect" => {
                sh.clear_cells_rect(1, 0, 1, 0);
            }
            _ => {}
        }
        sh.set(
            1,
            0,
            Cell {
                value: Value::Number(77.0),
                formula: None,
            },
        );
        let path = root.path().join(format!("{method}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &b).unwrap();
        let mut b = sheetcore::xlsx::load(&path).unwrap();
        let tagged = b.sheets[0].spilled.contains(&CellRef::new(1, 0));
        let loaded = b.sheets[0].value(1, 0);
        recalc_all_force(&mut b);
        let after = b.sheets[0].value(1, 0);
        if tagged
            || loaded != Value::Number(77.)
            || after != Value::Number(77.)
            || !sheetcore::formula::is_cached_spill_error(&b.sheets[0].value(0, 0))
        {
            failures.push(method);
        }
    }
    assert!(failures.is_empty(), "failed: {failures:?}");
}

#[test]
fn m41_spill_undo_batch() {
    let mut failures = Vec::new();
    for keys in [vec![0], vec![0, 1, 2], vec![2, 1, 0]] {
        let mut b = setup();
        let mut h = UndoStack::new();
        let intent = TxIntent::from_cell_batch(
            0,
            keys.iter()
                .map(|&i| CellWrite::cell(i, 0, Cell::default()))
                .collect(),
        );
        h.push_tx(WorkbookTx::execute(&mut b, intent, (0, 0, 0)).unwrap());
        let result = h.undo_workbook(&mut b, |_, _, _, _| true).unwrap();
        recalc_all_force(&mut b);
        if result.skipped != 0
            || b.sheets[0].value(0, 0) != Value::Number(1.)
            || !b.sheets[0].spilled.contains(&CellRef::new(1, 0))
        {
            failures.push(keys.clone());
        }
        for redo in [true, false] {
            let result = if redo {
                h.redo_workbook(&mut b, |_, _, _, _| true)
            } else {
                h.undo_workbook(&mut b, |_, _, _, _| true)
            }
            .unwrap();
            assert_eq!(result.skipped, 0, "keys={keys:?} redo={redo}");
            recalc_all_force(&mut b);
            for row in 0..3 {
                let expected = if redo {
                    Value::Empty
                } else {
                    Value::Number((row + 1) as f64)
                };
                assert_eq!(b.sheets[0].value(row, 0), expected);
                assert_eq!(
                    b.sheets[0].spilled.contains(&CellRef::new(row, 0)),
                    !redo && row > 0
                );
            }
        }
    }
    assert!(failures.is_empty(), "failed: {failures:?}");
}
