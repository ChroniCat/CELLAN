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

fn ordinary_spill() -> Workbook {
    let mut wb = Workbook::new_blank();
    let formula = Cell {
        formula: Some("=SEQUENCE(3)".into()),
        ..Cell::default()
    };
    let intent = TxIntent::from_cell_batch(0, vec![CellWrite::cell(0, 0, formula)]);
    WorkbookTx::execute(&mut wb, intent, (0, 0, 0)).unwrap();
    recalc_all_force(&mut wb);
    assert!(!wb.sheets[0].is_declared_dynamic_formula(0, 0));
    assert!(wb.sheets[0].spilled.contains(&CellRef::new(2, 0)));
    wb
}

#[test]
fn m41_ordinary_spill_clear_all_restores_tail_style() {
    for reverse in [false, true] {
        let mut wb = ordinary_spill();
        let mut style = wb.styles.get(0).clone();
        style.bold = true;
        let bold = wb.styles.intern(style);
        wb.sheets[0].set_style(2, 0, bold);
        let mut writes = vec![
            CellWrite::cell(0, 0, Cell::default()),
            CellWrite::cell_and_style(2, 0, Cell::default(), 0),
        ];
        if reverse {
            writes.reverse();
        }
        let mut history = UndoStack::new();
        let tx =
            WorkbookTx::execute(&mut wb, TxIntent::from_cell_batch(0, writes), (0, 0, 0)).unwrap();
        assert_eq!(tx.collab_sync.cells, vec![(0, 0, 0)]);
        history.push_tx(tx);
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(2, 0), Value::Empty);
        for redo in [false, true, false] {
            let applied = if redo {
                history.redo_workbook(&mut wb, |_, _, _, _| true)
            } else {
                history.undo_workbook(&mut wb, |_, _, _, _| true)
            }
            .unwrap();
            assert_eq!(applied.skipped, 0, "reverse={reverse}, redo={redo}");
            recalc_all_force(&mut wb);
            let sh = &wb.sheets[0];
            assert_eq!(sh.style_of(2, 0), if redo { 0 } else { bold });
            assert_eq!(
                sh.value(2, 0),
                if redo {
                    Value::Empty
                } else {
                    Value::Number(3.0)
                }
            );
            assert_eq!(sh.spilled.contains(&CellRef::new(2, 0)), !redo);
            assert!(sh.authored_input(2, 0).is_none());
        }
    }
}

#[test]
fn m41_spill_style_history_ignores_recalc_but_respects_literal_conflicts() {
    let mut wb = ordinary_spill();
    let mut style = wb.styles.get(0).clone();
    style.bold = true;
    let bold = wb.styles.intern(style);
    let intent = TxIntent::from_cell_batch(0, vec![CellWrite::style(2, 0, bold)]);
    let tx = WorkbookTx::execute(&mut wb, intent, (0, 0, 0)).unwrap();
    assert!(tx.collab_sync.cells.is_empty());
    assert!(tx.collab_sync.overwritten_spills.is_empty());
    assert_eq!(tx.collab_sync.styles.len(), 1);
    let mut history = UndoStack::new();
    history.push_tx(tx);

    wb.sheets[0].set(
        0,
        0,
        Cell {
            formula: Some("=SEQUENCE(3,1,8)".into()),
            ..Cell::default()
        },
    );
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(2, 0), Value::Number(10.0));
    let applied = history
        .undo_workbook(&mut wb, |_, _, _, cell| cell.is_blank())
        .unwrap();
    assert_eq!(applied.skipped, 0);
    assert_eq!(wb.sheets[0].style_of(2, 0), 0);
    let applied = history
        .redo_workbook(&mut wb, |_, _, _, cell| cell.is_blank())
        .unwrap();
    assert_eq!(applied.skipped, 0);
    assert_eq!(wb.sheets[0].style_of(2, 0), bold);
    assert!(wb.sheets[0].authored_input(2, 0).is_none());
    assert_eq!(wb.sheets[0].value(2, 0), Value::Number(10.0));

    // A peer authored the original displayed value. This is a genuine conflict.
    wb.sheets[0].set(
        2,
        0,
        Cell {
            value: Value::Number(3.0),
            formula: None,
        },
    );
    let applied = history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(applied.skipped, 1);
    assert_eq!(wb.sheets[0].style_of(2, 0), bold);
    assert_eq!(
        wb.sheets[0].authored_input(2, 0).unwrap().value,
        Value::Number(3.0)
    );
}

#[test]
fn m41_rebased_spill_replacement_survives_manual_save_and_recalc() {
    let dir = tempfile::tempdir().unwrap();
    let mut wb = setup();
    wb.calc_manual = true;
    let mut targets = vec![(1, 0)];
    for row in 0..1024 {
        wb.sheets[0].set(
            row,
            1,
            Cell {
                value: Value::Number(2.0),
                formula: None,
            },
        );
        targets.push((row, 1));
    }
    targets.sort_unstable();
    let before = wb.sheets[0].search_snapshot();
    let mut prepared = before.search_snapshot();
    for &(row, col) in &targets {
        prepared.set(
            row,
            col,
            Cell {
                value: Value::Number(77.0),
                formula: None,
            },
        );
    }
    let conflicts = wb.sheets[0]
        .rebase_replacement(
            &before,
            &mut prepared,
            &targets,
            true,
            &wb.styles,
            &wb.styles,
        )
        .unwrap();
    assert!(conflicts.is_empty());
    wb.sheets[0].take_row_changes(&mut prepared);
    assert!(!wb.sheets[0].spilled.contains(&CellRef::new(1, 0)));
    assert!(wb.sheets[0].spilled.contains(&CellRef::new(2, 0)));
    let path = dir.path().join("replace-spill.xlsx");
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let mut reopened = sheetcore::xlsx::load(&path).unwrap();
    assert!(reopened.calc_manual);
    assert_eq!(reopened.sheets[0].value(1, 0), Value::Number(77.0));
    assert!(!reopened.sheets[0].spilled.contains(&CellRef::new(1, 0)));
    recalc_all_force(&mut reopened);
    assert_eq!(reopened.sheets[0].value(1, 0), Value::Number(77.0));
    assert!(sheetcore::formula::is_cached_spill_error(
        &reopened.sheets[0].value(0, 0)
    ));
}
