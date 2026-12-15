use super::*;
use std::collections::BTreeSet;

type Cells = BTreeMap<CellRef, Cell>;

#[path = "../../tests/support/stress.rs"]
mod stress;
use stress::{Rng, count};

impl Rng {
    fn pick(&mut self, limit: u32) -> u32 {
        self.below(limit as usize) as u32
    }

    fn coordinate(&mut self) -> CellRef {
        let row = [0, 62, 127, 253, 509, 1021, 65_533, 1_048_544][self.pick(8) as usize];
        let col = [0, 3, 63, 254, 257, 16_300][self.pick(6) as usize];
        CellRef::new(row + self.pick(8), col + self.pick(4))
    }

    fn cell(&mut self) -> Cell {
        let value = match self.pick(5) {
            0 => Value::Empty,
            1 => Value::Bool(self.pick(2) == 0),
            2 => Value::Text(format!("分类{}", self.pick(8)).into()),
            _ => Value::Number(self.pick(1000) as f64),
        };
        let formula = match self.pick(4) {
            0 => Some("=Ledger!A1".into()),
            1 => Some("=B2+3".into()),
            _ => None,
        };
        Cell { value, formula }
    }
}

fn put(cells: &mut Cells, key: CellRef, cell: Cell) {
    if cell.is_blank() {
        cells.remove(&key);
    } else {
        cells.insert(key, cell);
    }
}

fn check(store: &Store, expected: &Cells, seed: usize, step: usize) {
    let actual: Cells = store.iter().map(|(k, v)| (k, v.into_owned())).collect();
    assert_eq!(&actual, expected, "cells seed={seed} step={step}");
    assert_eq!(store.len(), expected.len(), "len seed={seed} step={step}");
    assert_eq!(
        store.is_empty(),
        expected.is_empty(),
        "empty seed={seed} step={step}"
    );
    let bounds = expected.keys().fold(None, |bounds, k| {
        let (r1, c1, r2, c2) = bounds.unwrap_or((k.row, k.col, k.row, k.col));
        Some((r1.min(k.row), c1.min(k.col), r2.max(k.row), c2.max(k.col)))
    });
    assert_eq!(
        store.used_bounds(),
        bounds,
        "bounds seed={seed} step={step}"
    );
    let formulas: BTreeSet<_> = expected
        .iter()
        .filter(|(_, v)| v.formula.is_some())
        .map(|(k, _)| *k)
        .collect();
    let foreign: BTreeSet<_> = expected
        .iter()
        .filter(|(_, v)| v.formula.as_deref().is_some_and(|f| f.contains('!')))
        .map(|(k, _)| *k)
        .collect();
    assert_eq!(
        store.formula_count(),
        formulas.len(),
        "formula count seed={seed} step={step}"
    );
    assert_eq!(
        store
            .formula_cells()
            .map(|(k, _)| k)
            .collect::<BTreeSet<_>>(),
        formulas,
        "formula index seed={seed} step={step}"
    );
    assert_eq!(
        store
            .foreign_formula_cells()
            .map(|(k, _)| k)
            .collect::<BTreeSet<_>>(),
        foreign,
        "qualified index seed={seed} step={step}"
    );
    for (page_id, page) in store.iter_pages() {
        for (col, slab) in page.cols.iter_entries() {
            let base = page_id * PAGE_ROWS;
            let mut mask = [0u64; 4];
            for (&k, v) in
                expected.range(CellRef::new(base, 0)..=CellRef::new(base + PAGE_ROWS - 1, u32::MAX))
            {
                if k.col == col {
                    let offset = k.row - base;
                    mask[(offset / 64) as usize] |= 1 << (offset % 64);
                    assert!(
                        store.get_view(k.row, k.col).is_some_and(|c| c.eq_cell(v)),
                        "lookup seed={seed} step={step} at {k:?}"
                    );
                }
            }
            assert_eq!(
                slab.row_mask(),
                mask,
                "slab mask seed={seed} step={step} page={page_id} col={col}"
            );
            assert!(
                mask.iter()
                    .zip(page.row_mask)
                    .all(|(occupied, superset)| occupied & !superset == 0),
                "page mask seed={seed} step={step}"
            );
        }
    }
}

#[test]
fn sparse_store_differential() {
    for seed in 1..=count("CELLAN_STRESS_SEEDS", 4) {
        let mut rng = Rng::new(seed);
        let mut store = Store::default();
        let mut cells = Cells::new();
        let mut frozen = (store.clone(), cells.clone());
        for step in 0..count("CELLAN_STRESS_STEPS", 80) {
            let k = if !cells.is_empty() && rng.pick(2) == 0 {
                *cells
                    .keys()
                    .nth(rng.pick(cells.len() as u32) as usize)
                    .unwrap()
            } else {
                rng.coordinate()
            };
            let mut cleared = CellJournal::default();
            let op = rng.pick(13);
            let journaled = matches!(op, 5..=7 | 10 | 11);
            let original_keys: BTreeSet<_> = if journaled {
                cells.keys().copied().collect()
            } else {
                BTreeSet::new()
            };
            match op {
                0..=2 => {
                    let value = rng.cell();
                    store.set(k.row, k.col, value.clone());
                    put(&mut cells, k, value);
                }
                3 => {
                    let value = rng.cell();
                    if let Some(cell) = store.get_mut(k.row, k.col) {
                        *cell = value.clone();
                        put(&mut cells, k, value);
                    } else {
                        assert!(!cells.contains_key(&k), "get_mut seed={seed} step={step}");
                    }
                }
                4 => {
                    assert_eq!(
                        store.remove(k.row, k.col),
                        cells.remove(&k),
                        "remove seed={seed} step={step}"
                    );
                }
                5 => {
                    let r2 = k.row + rng.pick(260);
                    let c2 = k.col + rng.pick(5);
                    store.clear_rect(k.row, k.col, r2, c2, &mut cleared);
                    cells.retain(|p, _| {
                        !(k.row..=r2).contains(&p.row) || !(k.col..=c2).contains(&p.col)
                    });
                }
                op @ (6 | 7) => {
                    let rows = rng.pick(2) == 0 || op == 7;
                    let at = if rows { k.row } else { k.col };
                    let width = [1, 3, 63, 256][rng.pick(4) as usize];
                    let delete = rng.pick(2) == 0;
                    let translate = |v| {
                        if v < at {
                            Some(v)
                        } else if !delete {
                            Some(v + width)
                        } else if v >= at + width {
                            Some(v - width)
                        } else {
                            None
                        }
                    };
                    let local = op == 7;
                    if local {
                        store.shift_col_band_rows(
                            k.col,
                            k.col + 2,
                            at,
                            width,
                            delete,
                            &mut cleared,
                        );
                    } else {
                        store.remap_axis(rows, at, translate, &mut cleared);
                    }
                    cells = cells
                        .into_iter()
                        .filter_map(|(mut p, cell)| {
                            if !local || (k.col..=k.col + 2).contains(&p.col) {
                                if rows {
                                    p.row = translate(p.row)?;
                                } else {
                                    p.col = translate(p.col)?;
                                }
                            }
                            Some((p, cell))
                        })
                        .collect();
                }
                8 => {
                    let mut val = rng.cell().value;
                    if rng.pick(3) == 0 {
                        val = Value::Empty;
                    }
                    store.set_formula_cache(k.row, k.col, val.clone());
                    if let Some(old) = cells.get(&k) {
                        let formula = old.formula.clone();
                        put(
                            &mut cells,
                            k,
                            Cell {
                                value: val,
                                formula,
                            },
                        );
                    }
                }
                9 => {
                    let count = 34 + rng.pick(8);
                    for offset in 0..count {
                        let key = CellRef::new(k.row + offset, k.col);
                        let value = rng.cell();
                        store.set(key.row, key.col, value.clone());
                        put(&mut cells, key, value);
                    }
                }
                10 => {
                    let rows = rng.pick(2) == 0;
                    let lo = if rows { k.row } else { k.col };
                    let hi = lo + 1 + rng.pick(70);
                    let reverse = |v| lo + (hi - 1 - v);
                    store.permute_band(rows, lo, hi, reverse, &mut cleared);
                    cells = cells
                        .into_iter()
                        .map(|(mut p, cell)| {
                            let axis = if rows { &mut p.row } else { &mut p.col };
                            if (lo..hi).contains(axis) {
                                *axis = reverse(*axis);
                            }
                            (p, cell)
                        })
                        .collect();
                }
                11 => {
                    let r2 = k.row + rng.pick(511);
                    let c2 = k.col + rng.pick(16);
                    store.strip_formulas_in_rect(k.row, k.col, r2, c2, &mut cleared);
                    cells.retain(|p, cell| {
                        if (k.row..=r2).contains(&p.row) && (k.col..=c2).contains(&p.col) {
                            cell.formula = None;
                        }
                        !cell.is_blank()
                    });
                }
                _ => {
                    check(&frozen.0, &frozen.1, seed, step);
                    frozen = (store.clone(), cells.clone());
                }
            }
            if journaled {
                let vacated: BTreeSet<_> = original_keys
                    .into_iter()
                    .filter(|p| !cells.contains_key(p))
                    .collect();
                assert_eq!(
                    cleared.iter().collect::<BTreeSet<_>>(),
                    vacated,
                    "clear journal seed={seed} step={step} op={op}"
                );
            }
            check(&store, &cells, seed, step);
        }
        check(&frozen.0, &frozen.1, seed, usize::MAX);
    }
}

#[test]
fn get_mut_blanking_last_cell_preserves_counts_on_reinsert() {
    let mut store = Store::default();
    let cell = Cell {
        value: Value::Number(7.0),
        formula: None,
    };
    store.set(255, 300, cell.clone());
    *store.get_mut(255, 300).unwrap() = Cell::default();
    assert!(store.is_empty());
    let blank_snapshot = store.clone();
    store.set(255, 300, cell);
    assert_eq!(store.len(), 1);
    assert_eq!(blank_snapshot.len(), 0);
}

#[test]
fn sparse_numeric_pages_keep_cow_snapshot_across_boundary_shifts() {
    // One occupied numeric cell near the end of every page-column. At 30 MiB
    // this exercises 15,360 slabs without constructing a dense reference grid.
    let mib = count("CELLAN_STRESS_STORE_MIB", 1);
    let pages = (mib * 8) as u32;
    let mut store = Store::default();
    for page in 0..pages {
        for col in 0..64 {
            let id = page * 64 + col;
            store.set(
                page * PAGE_ROWS + 255,
                300 + col,
                Cell {
                    value: Value::Number(f64::from(id)),
                    formula: None,
                },
            );
        }
    }
    // Sparse NumberSlab keeps one-cell slabs at ~8-32 B instead of dense 2,048 B.
    assert!(store.allocated_bytes() > 0);
    assert!(store.allocated_bytes() < mib * 1024 * 1024 / 2);
    let snapshot = store.clone();
    store.remap_axis(
        true,
        128,
        |r| Some(if r >= 128 { r + 1 } else { r }),
        &mut CellJournal::default(),
    );
    assert_eq!(snapshot.len(), pages as usize * 64);
    assert_eq!(store.len(), snapshot.len());
    for page in 0..pages {
        for col in 0..64 {
            let row = page * PAGE_ROWS + 255;
            let value = Some(f64::from(page * 64 + col));
            assert_eq!(snapshot.get_f64(row, 300 + col), value);
            assert_eq!(store.get_f64(row + 1, 300 + col), value);
            assert!(!store.contains(row, 300 + col));
        }
    }
}

#[test]
fn failed_parallel_formula_rewrite_keeps_all_pages_and_propagates_error() {
    let mut store = Store::default();
    for page in 0..16 {
        let formula = if page == 8 { "=A9" } else { "=A1" };
        store.set(
            page * PAGE_ROWS,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(formula.into()),
            },
        );
    }
    let before = store.clone();
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.rewrite_formulas_parallel(None, |old| {
            assert_ne!(old, "=A9", "injected formula rewrite failure");
            Some("=B2".into())
        });
    }));
    assert!(failure.is_err());
    assert_eq!(store.revision(), before.revision());
    for page in 0..16 {
        assert!(store.same_page(&before, page));
    }
}

#[test]
fn failed_parallel_gather_does_not_install_partial_bands() {
    // Use two independently computed bands. A bad source index in the second
    // simulates a worker failure after the first has prepared valid changes.
    let rows = 128 * PAGE_ROWS;
    let mut store = Store::default();
    for page in 0..128 {
        store.set(
            page * PAGE_ROWS,
            0,
            Cell {
                value: Value::Number(f64::from(page)),
                formula: None,
            },
        );
    }
    let snapshot = store.clone();
    let mut order: Vec<_> = (0..rows).rev().collect();
    order[65 * PAGE_ROWS as usize] = rows;
    let mut cleared = CellJournal::default();
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.gather_rows(
            &snapshot,
            (0, 0, rows - 1, 0),
            &order,
            "Sheet1",
            &mut cleared,
        );
    }));
    assert!(failure.is_err());
    assert_eq!(store.revision(), snapshot.revision());
    assert!(cleared.is_empty());
    for page in 0..128 {
        assert!(
            store.same_page(&snapshot, page),
            "partial install at page {page}"
        );
    }
}
