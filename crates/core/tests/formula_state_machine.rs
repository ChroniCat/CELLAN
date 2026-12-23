//! Compare the live dependency graph and page caches with a fresh workbook built
//! solely from logical inputs. Spill tails and cached formula values never enter
//! the reference model.
use sheetcore::formula::{deps::Deps, recalc_all_force, recalc_dirty};
use sheetcore::table::Table;
use sheetcore::{Cell, Sheet, Value, Workbook};
use std::collections::{BTreeMap, BTreeSet};

type Key = (usize, u32, u32);
type Inputs = BTreeMap<Key, Cell>;

#[path = "support/stress.rs"]
mod stress;
use stress::Rng;

fn num(value: i32) -> Cell {
    Cell {
        value: Value::Number(f64::from(value)),
        formula: None,
    }
}

fn text(value: &str) -> Cell {
    Cell {
        value: Value::Text(value.into()),
        formula: None,
    }
}

fn formula(source: &str) -> Cell {
    Cell {
        formula: Some(source.into()),
        ..Cell::default()
    }
}

const ROWS: [u32; 14] = [1, 2, 3, 8, 21, 63, 127, 129, 254, 255, 256, 257, 258, 264];

fn initial_inputs() -> Inputs {
    let mut input = Inputs::new();
    input.insert((0, 0, 0), text("Category"));
    input.insert((0, 0, 1), text("Amount"));
    for (i, row) in ROWS.iter().copied().enumerate() {
        input.insert((0, row, 0), num(1 + i as i32 % 5));
        input.insert((0, row, 1), num(2 * i as i32 - 4));
    }
    input.insert((1, 0, 0), num(3)); // lookup key
    input.insert((1, 1, 0), num(4)); // spill height
    input.insert((1, 2, 0), num(2)); // spill step
    for (r, f) in [
        "=SUMIFS(Amounts,Data!A2:A265,A1)",
        "=COUNTIFS(Data!A2:A265,A1,Amounts,\">=0\")",
        "=XLOOKUP(A1,Data!A2:A265,Amounts)",
        "=VLOOKUP(A1,Data!A2:B265,2,FALSE)",
        "=INDEX(Amounts,MATCH(A1,Data!A2:A265,0))",
        "=SUM(Sales[Amount])",
        "=SUM(D1:D9)",
        "=SUM(D1#)",
        "=D4",
    ]
    .iter()
    .enumerate()
    {
        input.insert((1, r as u32, 1), formula(f));
    }
    input.insert((1, 0, 3), formula("=SEQUENCE(A2,1,10,A3)"));
    input.insert((0, 0, 3), formula("=Report!B1+Report!B2"));
    input.insert((0, 1, 3), formula("=Report!D4+Report!B7"));
    input
}

fn cold(inputs: &Inputs, styled: &BTreeSet<Key>) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Report"));
    wb.names
        .push(("Amounts".into(), None, "Data!$B$2:$B$265".into()));
    wb.sheets[0].tables.push(Table {
        name: "Sales".into(),
        display: "Sales".into(),
        range: (0, 0, 264, 1),
        columns: vec!["Category".into(), "Amount".into()],
        ..Default::default()
    });
    for (&(si, row, col), cell) in inputs {
        wb.sheets[si].set(row, col, cell.clone());
    }
    let accent = wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        ..Default::default()
    });
    for &(si, row, col) in styled {
        wb.sheets[si].set_style(row, col, accent);
    }
    recalc_all_force(&mut wb);
    wb
}

fn edit(rng: &mut Rng) -> (Key, Cell) {
    let row = ROWS[rng.below(ROWS.len())];
    match rng.below(10) {
        0 | 1 => ((0, row, 0), num(1 + rng.below(5) as i32)),
        2 | 3 => ((0, row, 1), num(rng.below(61) as i32 - 30)),
        4 => ((0, row, 1), formula(&format!("=A{}*3+Report!A3", row + 1))),
        5 => ((0, row, rng.below(2) as u32), Cell::default()),
        6 => ((1, 0, 0), num(1 + rng.below(6) as i32)),
        7 => ((1, 1, 0), num(1 + rng.below(8) as i32)),
        8 => ((1, 2, 0), num(1 + rng.below(5) as i32)),
        _ => {
            let blocker = if rng.below(2) == 0 {
                num(23)
            } else {
                Cell::default()
            };
            ((1, 1 + rng.below(6) as u32, 3), blocker)
        }
    }
}

fn check_state(live: &Workbook, expected: &Workbook, seed: usize, step: usize) {
    for (si, (actual, cold)) in live.sheets.iter().zip(&expected.sheets).enumerate() {
        for (k, cell) in cold.iter() {
            let found = actual.get(k.row, k.col);
            assert_eq!(
                found.as_deref(),
                Some(cell.as_ref()),
                "seed {seed} step {step}, sheet {si} {k:?}"
            );
        }
        assert_eq!(
            actual.len(),
            cold.len(),
            "seed {seed} step {step} sheet {si} cell count"
        );
        assert_eq!(
            *actual.spill_shapes, *cold.spill_shapes,
            "seed {seed} step {step} sheet {si} shapes"
        );
        assert_eq!(
            *actual.spilled, *cold.spilled,
            "seed {seed} step {step} sheet {si} spill ownership"
        );
        assert_eq!(
            actual.styles, cold.styles,
            "seed {seed} step {step} sheet {si} style"
        );
    }
}

#[test]
fn dirty_formula_batches_match_fresh_model() {
    let seeds = stress::count("CELLAN_STRESS_SEEDS", 4);
    let steps = stress::count("CELLAN_STRESS_STEPS", 20);
    for seed in 0..seeds {
        let mut rng = Rng::new(seed);
        let mut inputs = initial_inputs();
        let mut styled = BTreeSet::from([(1, 3, 3)]);
        let mut live = cold(&inputs, &styled);
        let accent = live.sheets[1].style_of(3, 3);
        assert_ne!(accent, 0);
        let mut deps = Deps::build_after_recalc(&live);
        for step in 0..steps {
            let mut changed = Vec::new();
            for _ in 0..=rng.below(4) {
                let (key @ (si, row, col), cell) = edit(&mut rng);
                let sheet = &mut live.sheets[si];
                if cell.is_blank() {
                    sheet.remove(row, col);
                    inputs.remove(&key);
                } else {
                    sheet.set(row, col, cell.clone());
                    inputs.insert(key, cell);
                }
                if rng.below(4) == 0 {
                    let style = if styled.remove(&key) {
                        0
                    } else {
                        styled.insert(key);
                        accent
                    };
                    sheet.set_style(row, col, style);
                }
                changed.push(key);
            }
            for &key in &changed {
                if deps.cell_needs_update(&live, key) {
                    deps.update_cell(&live, key);
                }
            }
            recalc_dirty(&mut live, &deps, &changed);
            deps.refresh_spill_watch(&live, (1, 0, 3));
            if step % 4 == 0 || step + 1 == steps {
                check_state(&live, &cold(&inputs, &styled), seed, step);
            }
        }
    }
}

#[test]
fn replacing_declared_spill_anchor_recalculates_tail_only_readers() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set_with_dynamic_declaration(0, 0, formula("=SEQUENCE(3)"), true);
    wb.sheets.push(Sheet::new("Reader"));
    wb.sheets[1].set(0, 2, formula("=Sheet1!A3+10"));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[1].value(0, 2), Value::Number(13.0));
    let mut deps = Deps::build_after_recalc(&wb);

    wb.sheets[0].set(0, 0, num(5));
    deps.update_cell(&wb, (0, 0, 0));
    let mut manual = sheetcore::sync::calc_snapshot_workbook(&wb);
    manual.calc_manual = true;
    recalc_dirty(&mut manual, &deps, &[(0, 0, 0)]);
    assert!(manual.calc_pending_sheets.contains(&1));

    let mut worker = sheetcore::sync::calc_snapshot_workbook(&wb);
    recalc_dirty(&mut worker, &deps, &[(0, 0, 0)]);
    assert_eq!(worker.sheets[1].value(0, 2), Value::Number(10.0));

    recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]);
    assert_eq!(wb.sheets[0].value(2, 0), Value::Empty);
    assert_eq!(wb.sheets[1].value(0, 2), Value::Number(10.0));
}

#[test]
fn mutable_spill_tail_edits_survive_full_recalculation() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set_with_dynamic_declaration(0, 0, formula("=SEQUENCE(3)"), true);
    recalc_all_force(&mut wb);
    let tail = sheetcore::model::CellRef::new(1, 0);
    assert_eq!(wb.sheets[0].value(1, 0), Value::Number(2.0));
    recalc_all_force(&mut wb);
    assert!(wb.sheets[0].spilled.contains(&tail));
    assert_eq!(wb.sheets[0].value(2, 0), Value::Number(3.0));

    // Cache-only edits to the anchor and same-text writes of a rich text cell retain ownership.
    wb.sheets[0].edited = false;
    let formula_rev = wb.sheets[0].formula_revision();
    wb.sheets[0].set_formula_cache(0, 0, Value::Number(999.0));
    assert!(!wb.sheets[0].edited);
    assert_eq!(wb.sheets[0].formula_revision(), formula_rev);
    assert!(wb.sheets[0].is_declared_dynamic_formula(0, 0));

    wb.sheets[0].set(0, 2, text("unchanged"));
    wb.sheets[0].rich.insert(
        (0, 2),
        vec![sheetcore::richtext::RichRun::plain("unchanged")],
    );
    wb.sheets[0].set(0, 2, text("unchanged"));
    assert_eq!(wb.sheets[0].value(0, 2), text("unchanged").value);
    assert!(wb.sheets[0].is_declared_dynamic_formula(0, 0));
    assert!(wb.sheets[0].rich.contains_key(&(0, 2)));

    let snapshot = wb.sheets[0].clone();
    wb.sheets[0].set(1, 0, num(77));
    let mut worker = sheetcore::sync::calc_snapshot_workbook(&wb);
    recalc_all_force(&mut worker);
    assert_eq!(worker.sheets[0].value(1, 0), Value::Number(77.0));
    assert_eq!(snapshot.value(1, 0), Value::Number(2.0));
    assert!(snapshot.spilled.contains(&tail));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(1, 0), Value::Number(77.0));
    assert!(sheetcore::formula::is_cached_spill_error(
        &wb.sheets[0].value(0, 0)
    ));
    assert!(!wb.sheets[0].spilled.contains(&tail));

    // Clearing the obstruction restores the spill, and overwriting with the SAME value
    // must still claim ownership and trigger #SPILL! on recalculation.
    wb.sheets[0].remove(1, 0);
    recalc_all_force(&mut wb);
    assert!(wb.sheets[0].spilled.contains(&tail));
    assert_eq!(wb.sheets[0].value(1, 0), Value::Number(2.0));
    wb.sheets[0].set(1, 0, num(2));
    assert!(!wb.sheets[0].spilled.contains(&tail));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(1, 0), Value::Number(2.0));
    assert!(sheetcore::formula::is_cached_spill_error(
        &wb.sheets[0].value(0, 0)
    ));
}

#[test]
fn structural_moves_and_loader_fills_preserve_spill_ownership() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set_with_dynamic_declaration(1, 0, formula("=SEQUENCE(3)"), true);
    recalc_all_force(&mut wb);
    wb.sheets[0].edited = false;
    wb.sheets[0].loading = true;
    wb.sheets[0].set(2, 0, num(55));
    wb.sheets[0].set(3, 0, num(44));
    wb.sheets[0].loading = false;
    assert!(!wb.sheets[0].edited);
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(2, 0), Value::Number(2.0));
    assert_eq!(wb.sheets[0].value(3, 0), Value::Number(3.0));
    assert!(wb.sheets[0].is_declared_dynamic_formula(1, 0));

    wb.sheets[0].set(2, 0, num(77));
    wb.sheets[0].insert_rows(0, 1);
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(3, 0), Value::Number(77.0));
    assert!(sheetcore::formula::is_cached_spill_error(
        &wb.sheets[0].value(2, 0)
    ));
}

#[test]
fn saving_overwritten_spill_tails_keeps_the_input_and_manual_caches() {
    let dir = tempfile::tempdir().unwrap();
    for manual in [false, true] {
        for (overwrite_val, existing) in [(77.0, false), (77.0, true), (2.0, false), (2.0, true)] {
            let path = dir
                .path()
                .join(format!("spill-{manual}-{overwrite_val}-{existing}.xlsx"));
            let mut wb = Workbook::new_blank();
            wb.sheets[0].set_with_dynamic_declaration(0, 0, formula("=SEQUENCE(3)"), true);
            wb.sheets[0].set(0, 2, formula("=1+1"));
            recalc_all_force(&mut wb);
            wb.calc_manual = manual;
            if existing {
                sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
                wb = sheetcore::xlsx::load(&path).unwrap();
            }
            wb.sheets[0].set_formula_cache(0, 2, Value::Number(111.0));
            wb.sheets[0].set(1, 0, Cell { value: Value::Number(overwrite_val), formula: None });
            assert!(!wb.sheets[0].spilled.contains(&sheetcore::model::CellRef::new(1, 0)));
            sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
            assert_eq!(wb.sheets[0].value(0, 0), Value::Number(1.0));
            assert_eq!(wb.sheets[0].value(2, 0), Value::Number(3.0));
            assert_eq!(wb.sheets[0].value(0, 2), Value::Number(111.0));
            let mut loaded = sheetcore::xlsx::load(&path).unwrap();
            assert_eq!(loaded.calc_manual, manual);
            assert!(!loaded.sheets[0].edited);
            assert_eq!(loaded.sheets[0].value(1, 0), Value::Number(overwrite_val));
            assert!(!loaded.sheets[0].spilled.contains(&sheetcore::model::CellRef::new(1, 0)));
            if manual {
                assert_eq!(loaded.sheets[0].value(0, 0), Value::Number(1.0));
                assert_eq!(loaded.sheets[0].value(0, 2), Value::Number(111.0));
            }
            recalc_all_force(&mut loaded);
            assert_eq!(loaded.sheets[0].value(1, 0), Value::Number(overwrite_val));
            assert!(sheetcore::formula::is_cached_spill_error(
                &loaded.sheets[0].value(0, 0)
            ));
            loaded.sheets[0].remove(1, 0);
            recalc_all_force(&mut loaded);
            assert_eq!(loaded.sheets[0].value(2, 0), Value::Number(3.0));
        }
    }
}

#[test]
fn mutable_replacements_retire_only_metadata_for_changed_inputs() {
    let dir = tempfile::tempdir().unwrap();
    for manual in [false, true] {
        let path = dir.path().join(format!("replacements-{manual}.xlsx"));
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set_with_dynamic_declaration(0, 0, formula("=SEQUENCE(3)"), true);
        let mut run = sheetcore::richtext::RichRun::plain("旧文本");
        run.bold = true;
        wb.sheets[0].set(0, 2, text("旧文本"));
        wb.sheets[0].rich.insert((0, 2), vec![run]);
        recalc_all_force(&mut wb);
        wb.calc_manual = manual;
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        let mut wb = sheetcore::xlsx::load(&path).unwrap();
        assert!(!wb.sheets[0].edited);
        assert!(wb.sheets[0].rich.contains_key(&(0, 2)));
        wb.sheets[0].set(0, 0, num(99));
        assert!(!wb.sheets[0].is_declared_dynamic_formula(0, 0));
        assert_eq!(wb.sheets[0].value(1, 0), Value::Empty);
        assert_eq!(wb.sheets[0].value(2, 0), Value::Empty);
        wb.sheets[0].set(0, 2, text("新文本"));
        assert!(!wb.sheets[0].rich.contains_key(&(0, 2)));
        assert!(wb.sheets[0].rich_dirty);
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        let mut loaded = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(loaded.sheets[0].value(0, 0), Value::Number(99.0));
        assert_eq!(loaded.sheets[0].value(1, 0), Value::Empty);
        assert_eq!(loaded.sheets[0].value(2, 0), Value::Empty);
        assert!(!loaded.sheets[0].is_declared_dynamic_formula(0, 0));
        assert_eq!(loaded.sheets[0].value(0, 2), text("新文本").value);
        assert!(!loaded.sheets[0].rich.contains_key(&(0, 2)));
        recalc_all_force(&mut loaded);
        assert_eq!(loaded.sheets[0].value(2, 0), Value::Empty);
    }
}

#[test]
fn undo_after_raw_spill_overwrite_restores_the_users_literal() {
    use sheetcore::tx::{CellWrite, TxIntent, WorkbookTx};
    use sheetcore::undo::UndoStack;

    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, formula("=SEQUENCE(3)"));
    recalc_all_force(&mut wb);
    wb.sheets[0].set(1, 0, num(77));
    let batch = TxIntent::from_cell_batch(0, vec![CellWrite::cell(1, 0, num(99))]);
    let mut history = UndoStack::new();
    history.push_tx(WorkbookTx::execute(&mut wb, batch, (0, 0, 0)).unwrap());
    assert_eq!(
        history
            .undo_workbook(&mut wb, |_, _, _, _| true)
            .unwrap()
            .skipped,
        0
    );
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(1, 0), Value::Number(77.0));
    assert!(sheetcore::formula::is_cached_spill_error(
        &wb.sheets[0].value(0, 0)
    ));
}

#[test]
fn same_value_spill_overwrite_undo_redo_and_immediate_save_preserve_ownership() {
    use sheetcore::model::CellRef;
    use sheetcore::tx::{CellWrite, TxIntent, WorkbookTx};
    use sheetcore::undo::UndoStack;

    let dir = tempfile::tempdir().unwrap();
    let tail = CellRef::new(1, 0);
    for manual in [false, true] {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set_with_dynamic_declaration(0, 0, formula("=SEQUENCE(3)"), true);
        recalc_all_force(&mut wb);
        wb.calc_manual = manual;
        assert!(wb.sheets[0].spilled.contains(&tail));
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(2.0));

        // Same-value overwrite via transaction batch (2.0 over spilled 2.0).
        let batch = TxIntent::from_cell_batch(0, vec![CellWrite::cell(1, 0, num(2))]);
        let mut history = UndoStack::new();
        history.push_tx(WorkbookTx::execute(&mut wb, batch, (0, 1, 0)).unwrap());
        assert!(!wb.sheets[0].spilled.contains(&tail));

        // Immediate save & reopen before recalculation must retain user ownership.
        let p1 = dir.path().join(format!("same-val-initial-{manual}.xlsx"));
        sheetcore::xlsx::save_atomic(&p1, &wb).unwrap();
        let mut reopened1 = sheetcore::xlsx::load(&p1).unwrap();
        assert_eq!(reopened1.sheets[0].value(1, 0), Value::Number(2.0));
        assert!(!reopened1.sheets[0].spilled.contains(&tail));
        recalc_all_force(&mut reopened1);
        assert_eq!(reopened1.sheets[0].value(1, 0), Value::Number(2.0));
        assert!(sheetcore::formula::is_cached_spill_error(&reopened1.sheets[0].value(0, 0)));

        // Recalc, then Undo restores spill ownership and spill values.
        recalc_all_force(&mut wb);
        assert!(sheetcore::formula::is_cached_spill_error(&wb.sheets[0].value(0, 0)));
        assert_eq!(
            history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap().skipped,
            0
        );
        // While anchor A1 is still `#SPILL!` (before recalc), Undo restores A2 to blank
        // rather than resurrecting an orphaned spilled value (M7).
        assert_eq!(wb.sheets[0].value(1, 0), Value::Empty);
        assert!(!wb.sheets[0].spilled.contains(&tail));
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(1.0));
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(2.0));
        assert_eq!(wb.sheets[0].value(2, 0), Value::Number(3.0));
        assert!(wb.sheets[0].spilled.contains(&tail));

        // Save baseline after undo (clears edited), then Redo WITHOUT recalc and immediately save!
        let p2 = dir.path().join(format!("same-val-redo-{manual}.xlsx"));
        let receipt = sheetcore::xlsx::save_atomic_with_receipt(&p2, &wb).unwrap();
        receipt.adopt_document(&mut wb, &p2, true);
        assert!(!wb.sheets[0].edited);

        assert_eq!(
            history.redo_workbook(&mut wb, |_, _, _, _| true).unwrap().skipped,
            0
        );
        assert!(!wb.sheets[0].spilled.contains(&tail));
        assert!(wb.sheets[0].edited);

        sheetcore::xlsx::save_atomic(&p2, &wb).unwrap();
        let mut reopened2 = sheetcore::xlsx::load(&p2).unwrap();
        assert_eq!(reopened2.sheets[0].value(1, 0), Value::Number(2.0));
        assert!(!reopened2.sheets[0].spilled.contains(&tail));
        recalc_all_force(&mut reopened2);
        assert_eq!(reopened2.sheets[0].value(1, 0), Value::Number(2.0));
        assert!(sheetcore::formula::is_cached_spill_error(&reopened2.sheets[0].value(0, 0)));
    }
}

#[test]
fn loading_shared_and_array_formulas_does_not_mark_sheets_edited() {
    let dir = tempfile::tempdir().unwrap();

    // 1. XLSX shared formulas (with cached values + empty cached child) must not mark `edited`.
    let xlsx_path = dir.path().join("shared.xlsx");
    let mut wb = Workbook::new_blank();
    for r in 0..5u32 {
        wb.sheets[0].set(r, 0, num((r + 1) as i32));
        wb.sheets[0].set(r, 1, formula(&format!("=A{}*2", r + 1)));
    }
    recalc_all_force(&mut wb);
    sheetcore::xlsx::save_atomic(&xlsx_path, &wb).unwrap();
    let (loaded_xlsx, diag_xlsx) = sheetcore::xlsx::load_diag(&xlsx_path).unwrap();
    assert!(diag_xlsx.is_complete());
    assert!(!loaded_xlsx.sheets[0].edited, "XLSX shared formula load must not mark edited");
    for r in 0..5u32 {
        assert_eq!(
            loaded_xlsx.sheets[0].formula_of(r, 1),
            Some(format!("=A{}*2", r + 1).as_str())
        );
        assert_eq!(
            loaded_xlsx.sheets[0].value(r, 1),
            Value::Number(((r + 1) * 2) as f64)
        );
    }

    // 2. XLS (BIFF8) shared formulas + CSE array formula must not mark `edited`.
    let xls_path = dir.path().join("shared-and-array.xls");
    let mut biff_wb = Workbook::new_blank();
    for r in 0..4u32 {
        biff_wb.sheets[0].set(r, 0, num((r + 1) as i32));
        biff_wb.sheets[0].set(r, 1, formula(&format!("=A{}+10", r + 1)));
    }
    biff_wb.sheets[0].set(0, 2, formula("=A1:A2*10"));
    biff_wb.sheets[0]
        .arrays
        .push((sheetcore::model::CellRef::new(0, 2), (0, 2, 1, 2)));
    recalc_all_force(&mut biff_wb);
    sheetcore::xlsx::save_atomic(&xls_path, &biff_wb).unwrap();
    let (loaded_xls, diag_xls) = sheetcore::xlsx::load_diag(&xls_path).unwrap();
    assert!(diag_xls.is_complete());
    assert!(!loaded_xls.sheets[0].edited, "XLS shared/array formula load must not mark edited");
    for r in 0..4u32 {
        assert_eq!(
            loaded_xls.sheets[0].formula_of(r, 1),
            Some(format!("=A{}+10", r + 1).as_str())
        );
        assert_eq!(
            loaded_xls.sheets[0].value(r, 1),
            Value::Number((r + 11) as f64)
        );
    }
    assert_eq!(loaded_xls.sheets[0].formula_of(0, 2), Some("=A1:A2*10"));
    assert_eq!(loaded_xls.sheets[0].value(0, 2), Value::Number(10.0));
    assert_eq!(loaded_xls.sheets[0].value(1, 2), Value::Number(20.0));
}
