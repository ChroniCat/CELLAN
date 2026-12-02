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
            actual.styles,
            cold.styles,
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
                    // Mutable access on the data sheet can change a value into
                    // a formula (or back) within a previously indexed page.
                    if si == 0 && rng.below(2) == 0 && sheet.contains(row, col) {
                        *sheet.get_mut(row, col).unwrap() = cell.clone();
                    } else {
                        sheet.set(row, col, cell.clone());
                    }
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
