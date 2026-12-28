//! Core VLOOKUP & Recalc Before/After Performance Benchmark Suite.
//!
//! Run with:
//!   cargo test --profile bench --locked --offline -p sheetcore --test core_formula -- perf_vlookup_recalc_suite:: --nocapture --test-threads=1

use sheetcore::formula::deps::Deps;
use sheetcore::formula::{self, FValue, set_formula};
use sheetcore::xlinks::{ExternalBook, ExternalCache};
use sheetcore::{Cell, Sheet, Value, Workbook};
use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::Instant;

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn r2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn emit(name: &str, metrics: serde_json::Value) {
    println!(
        "PERF_VLOOKUP_CORE_JSON: {}",
        serde_json::json!({ "bench": name, "metrics": metrics })
    );
}

fn num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

fn txt(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn p50_p95_max(samples: &[f64]) -> (f64, f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let mut s = samples.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p50 = s[s.len() / 2];
    let p95 = s[((s.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(s.len() - 1)];
    let max = *s.last().unwrap();
    (r2(p50), r2(p95), r2(max))
}

/// 1. Expression-constructed table_array: IF({1,0},...) & CHOOSE({1,2},...) (P0-1)
#[test]
fn bench_01_vlookup_expr_if10_and_choose() {
    let src_rows = 10_000u32;
    let q_rows = 1_000u32;

    let build = |expr_kind: &str| -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Report".into();
        let mut src = Sheet::new("Source");
        for r in 0..src_rows {
            // Reversed columns: col A = ReturnVal, col B = Key (forces IF({1,0}) / CHOOSE({1,2}))
            src.set(r, 0, num((r * 10 + 1) as f64));
            src.set(r, 1, txt(&format!("SKU-{r:05}")));
        }
        wb.sheets.push(src);
        for r in 0..q_rows {
            let key_row = (r * 9 + 7) % src_rows;
            wb.sheets[0].set(r, 0, txt(&format!("SKU-{key_row:05}")));
            let f = if expr_kind == "if10" {
                format!(
                    "=VLOOKUP(A{},IF({{1,0}},Source!$B$1:$B${src_rows},Source!$A$1:$A${src_rows}),2,0)",
                    r + 1
                )
            } else {
                format!(
                    "=VLOOKUP(A{},CHOOSE({{1,2}},Source!$B$1:$B${src_rows},Source!$A$1:$A${src_rows}),2,0)",
                    r + 1
                )
            };
            set_formula(&mut wb.sheets[0], r, 1, &f, FValue::Empty);
        }
        wb
    };

    for kind in ["if10", "choose12"] {
        let mut wb = build(kind);
        let t0 = Instant::now();
        formula::recalc_all_force(&mut wb);
        let full_ms = ms(t0.elapsed());
        let expected0 = ((7 * 10) + 1) as f64;
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(expected0));

        let deps = Deps::build_after_recalc(&wb);
        // Edit 1 lookup key on Report!A1
        wb.sheets[0].set(0, 0, txt("SKU-09999"));
        let t1 = Instant::now();
        let eval_key = formula::recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]);
        let edit_key_ms = ms(t1.elapsed());
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(99_991.0));

        // Edit 1 source value on Source!A10000 (triggers all q_rows)
        wb.sheets[1].set(9_999, 0, num(777_777.0));
        let t2 = Instant::now();
        let eval_src = formula::recalc_dirty(&mut wb, &deps, &[(1, 9_999, 0)]);
        let edit_src_ms = ms(t2.elapsed());
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(777_777.0));

        emit(
            &format!("vlookup_expr_{kind}"),
            serde_json::json!({
                "src_rows": src_rows,
                "queries": q_rows,
                "recalc_all_ms": r2(full_ms),
                "edit_1_key_ms": r2(edit_key_ms),
                "edit_1_key_eval": eval_key,
                "edit_1_src_ms": r2(edit_src_ms),
                "edit_1_src_eval": eval_src,
            }),
        );
    }
}

/// 2. Formula compound key column (`=B2&"-"&C2`) + 30 consecutive source edits (P0-2)
#[test]
fn bench_02_vlookup_formula_key_col_30_edits() {
    let src_rows = 20_000u32;
    let q_rows = 10_000u32;
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Report".into();
    let mut src = Sheet::new("Source");
    for r in 0..src_rows {
        src.set(r, 1, txt(&format!("DEPT{:02}", r % 50)));
        src.set(r, 2, txt(&format!("ID{:05}", r)));
        src.set(r, 3, num((r * 3 + 5) as f64));
        set_formula(
            &mut src,
            r,
            0,
            &format!("=B{}&\"-\"&C{}", r + 1, r + 1),
            FValue::Empty,
        );
    }
    wb.sheets.push(src);
    for r in 0..q_rows {
        let idx = (r * 2) % src_rows;
        wb.sheets[0].set(r, 0, txt(&format!("DEPT{:02}-ID{:05}", idx % 50, idx)));
        set_formula(
            &mut wb.sheets[0],
            r,
            1,
            &format!("=VLOOKUP(A{},Source!$A$1:$D${src_rows},4,FALSE)", r + 1),
            FValue::Empty,
        );
    }

    let t0 = Instant::now();
    formula::recalc_all_force(&mut wb);
    let recalc_all_ms = ms(t0.elapsed());
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(5.0));

    let deps = Deps::build_after_recalc(&wb);
    let mut edit_times = Vec::with_capacity(30);
    for step in 0..30u32 {
        let target_r = (step * 503) % src_rows;
        wb.sheets[1].set(target_r, 3, num(1_000_000.0 + step as f64));
        let t = Instant::now();
        let n = formula::recalc_dirty(&mut wb, &deps, &[(1, target_r, 3)]);
        edit_times.push(ms(t.elapsed()));
        black_box(n);
    }
    // Also test editing a key-contributing cell (dirties formula key col A!)
    let mut key_edit_times = Vec::with_capacity(10);
    for step in 0..10u32 {
        let target_r = (step * 701) % src_rows;
        wb.sheets[1].set(target_r, 1, txt(&format!("DEPT{:02}", (target_r + 1) % 50)));
        let t = Instant::now();
        let n = formula::recalc_dirty(&mut wb, &deps, &[(1, target_r, 1)]);
        key_edit_times.push(ms(t.elapsed()));
        black_box(n);
    }

    let (vp50, vp95, vmax) = p50_p95_max(&edit_times);
    let (kp50, kp95, kmax) = p50_p95_max(&key_edit_times);
    emit(
        "vlookup_formula_key_col_30_edits",
        serde_json::json!({
            "src_rows": src_rows,
            "queries": q_rows,
            "recalc_all_ms": r2(recalc_all_ms),
            "val_edit_30_p50_ms": vp50,
            "val_edit_30_p95_ms": vp95,
            "val_edit_30_max_ms": vmax,
            "val_edit_30_total_ms": r2(edit_times.iter().sum()),
            "key_formula_edit_10_p50_ms": kp50,
            "key_formula_edit_10_p95_ms": kp95,
            "key_formula_edit_10_max_ms": kmax,
            "key_formula_edit_10_total_ms": r2(key_edit_times.iter().sum()),
        }),
    );
}

/// 3. Pure-value uppercase ASCII key column + 30 consecutive key-col edits (P0-3: old-snapshot accumulation + LookupMap::clone)
#[test]
fn bench_03_vlookup_pure_value_key_col_30_edits() {
    let src_rows = 50_000u32;
    let q_rows = 20_000u32;
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Report".into();
    let mut src = Sheet::new("Source");
    for r in 0..src_rows {
        src.set(r, 0, txt(&format!("SKU-{r:06}")));
        src.set(r, 1, num((r * 2 + 1) as f64));
    }
    wb.sheets.push(src);
    for r in 0..q_rows {
        let idx = (r * 2) % src_rows;
        wb.sheets[0].set(r, 0, txt(&format!("SKU-{idx:06}")));
        set_formula(
            &mut wb.sheets[0],
            r,
            1,
            &format!("=VLOOKUP(A{},Source!$A$1:$B${src_rows},2,FALSE)", r + 1),
            FValue::Empty,
        );
    }

    let t0 = Instant::now();
    formula::recalc_all_force(&mut wb);
    let recalc_all_ms = ms(t0.elapsed());
    let deps = Deps::build_after_recalc(&wb);

    let mut times = Vec::with_capacity(30);
    for step in 0..30u32 {
        let target_r = (step * 1_009) % src_rows;
        wb.sheets[1].set(target_r, 0, txt(&format!("SKU-MOD-{step:03}")));
        let t = Instant::now();
        let n = formula::recalc_dirty(&mut wb, &deps, &[(1, target_r, 0)]);
        times.push(ms(t.elapsed()));
        black_box(n);
    }
    let (p50, p95, max) = p50_p95_max(&times);
    emit(
        "vlookup_pure_value_key_col_30_edits",
        serde_json::json!({
            "src_rows": src_rows,
            "queries": q_rows,
            "recalc_all_ms": r2(recalc_all_ms),
            "edit_1_ms": r2(times[0]),
            "edit_15_ms": r2(times[14]),
            "edit_30_ms": r2(times[29]),
            "p50_ms": p50,
            "p95_ms": p95,
            "max_ms": max,
            "total_30_ms": r2(times.iter().sum()),
        }),
    );
}

/// 4. Wide whole-column VLOOKUP(A:Z, col 3) editing UNRELATED col K (P0-4 false-dirty fan-out)
#[test]
fn bench_04_vlookup_wide_col_unrelated_edit() {
    let src_rows = 20_000u32;
    let q_rows = 20_000u32;
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Report".into();
    let mut src = Sheet::new("Source");
    for r in 0..src_rows {
        src.set(r, 0, txt(&format!("KEY-{r:05}")));
        src.set(r, 2, num((r + 100) as f64)); // col C (col_idx = 3)
        src.set(r, 10, num(1.0)); // col K (unrelated)
    }
    wb.sheets.push(src);
    for r in 0..q_rows {
        wb.sheets[0].set(r, 0, txt(&format!("KEY-{:05}", r % src_rows)));
        set_formula(
            &mut wb.sheets[0],
            r,
            1,
            &format!("=VLOOKUP(A{},Source!A:Z,3,FALSE)", r + 1),
            FValue::Empty,
        );
    }

    formula::recalc_all_force(&mut wb);
    let deps = Deps::build_after_recalc(&wb);

    // Edit unrelated col K (col 10) on Source
    wb.sheets[1].set(10, 10, num(999.0));
    let t_clos = Instant::now();
    let closure = deps.edit_closure(&[(1, 10, 10)]);
    let clos_ms = ms(t_clos.elapsed());
    let t_rec = Instant::now();
    let eval_unrelated = formula::recalc_dirty(&mut wb, &deps, &[(1, 10, 10)]);
    let rec_unrelated_ms = ms(t_rec.elapsed());

    // Sanity: edit actual return col C (col 2) must still update
    wb.sheets[1].set(5, 2, num(888_888.0));
    let t_rel = Instant::now();
    let eval_related = formula::recalc_dirty(&mut wb, &deps, &[(1, 5, 2)]);
    let rec_related_ms = ms(t_rel.elapsed());
    assert_eq!(wb.sheets[0].value(5, 1), Value::Number(888_888.0));

    emit(
        "vlookup_wide_col_unrelated_edit",
        serde_json::json!({
            "src_rows": src_rows,
            "queries": q_rows,
            "unrelated_closure_len": closure.len(),
            "unrelated_closure_ms": r2(clos_ms),
            "unrelated_recalc_ms": r2(rec_unrelated_ms),
            "unrelated_eval": eval_unrelated,
            "related_recalc_ms": r2(rec_related_ms),
            "related_eval": eval_related,
        }),
    );
}

/// 5. Same-sheet self-containing VLOOKUP (`=VLOOKUP(B2, B:Z, 2, FALSE)` in col D) serial fallback (P0-4 / P1-8)
#[test]
fn bench_05_vlookup_same_sheet_self_col() {
    let rows = 20_000u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 1, txt(&format!("CODE-{r:05}"))); // col B: lookup key
            sh.set(r, 2, num((r * 7) as f64)); // col C: return col (col_idx = 2)
            // Formula placed in col D (inside B:Z!)
            set_formula(
                sh,
                r,
                3,
                &format!("=VLOOKUP(B{},B:Z,2,FALSE)", r + 1),
                FValue::Empty,
            );
        }
    }
    let t0 = Instant::now();
    formula::recalc_all_force(&mut wb);
    let recalc_all_ms = ms(t0.elapsed());
    assert_eq!(wb.sheets[0].value(100, 3), Value::Number(700.0));

    let deps = Deps::build_after_recalc(&wb);
    wb.sheets[0].set(100, 2, num(555_555.0));
    let t1 = Instant::now();
    let eval_n = formula::recalc_dirty(&mut wb, &deps, &[(0, 100, 2)]);
    let edit_ms = ms(t1.elapsed());
    assert_eq!(wb.sheets[0].value(100, 3), Value::Number(555_555.0));

    emit(
        "vlookup_same_sheet_self_col",
        serde_json::json!({
            "rows": rows,
            "recalc_all_ms": r2(recalc_all_ms),
            "edit_recalc_ms": r2(edit_ms),
            "eval_n": eval_n,
        }),
    );
}

/// 6. Bulk `Deps::update_cell` loop vs `Deps::update_cells_batch` vs `Deps::build` for 5k and 20k VLOOKUP formulas
#[test]
fn bench_06_deps_update_cell_batch_5k_and_20k() {
    for n in [5_000u32, 20_000u32] {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Report".into();
        let mut src = Sheet::new("Source");
        for r in 0..10_000u32 {
            src.set(r, 0, num(r as f64));
            src.set(r, 1, num((r * 10) as f64));
        }
        wb.sheets.push(src);
        for r in 0..n {
            wb.sheets[0].set(r, 0, num((r % 10_000) as f64));
        }
        let mut deps_loop = Deps::build(&wb);
        let mut deps_batch = Deps::build(&wb);

        // Simulate pasting/filling `n` VLOOKUP formulas into Report!B1:B{n}
        let mut keys = Vec::with_capacity(n as usize);
        for r in 0..n {
            set_formula(
                &mut wb.sheets[0],
                r,
                1,
                &format!("=VLOOKUP(A{},Source!$A$1:$B$10000,2,FALSE)", r + 1),
                FValue::Empty,
            );
            keys.push((0usize, r, 1u32));
        }

        let t_loop = Instant::now();
        for &k in &keys {
            deps_loop.update_cell(&wb, k);
        }
        let loop_ms = ms(t_loop.elapsed());

        let t_batch = Instant::now();
        deps_batch.update_cells_batch(&wb, &keys);
        let batch_ms = ms(t_batch.elapsed());

        // Compare against full Deps::build and assert closure parity
        let t_full = Instant::now();
        let fresh = Deps::build(&wb);
        let full_build_ms = ms(t_full.elapsed());

        let c_loop = deps_loop.edit_closure(&[(1, 0, 1)]).len();
        let c_batch = deps_batch.edit_closure(&[(1, 0, 1)]).len();
        let c_fresh = fresh.edit_closure(&[(1, 0, 1)]).len();
        assert_eq!(c_loop, c_fresh);
        assert_eq!(c_batch, c_fresh);
        assert_eq!(c_batch, n as usize);

        emit(
            &format!("deps_update_cell_loop_{n}"),
            serde_json::json!({
                "formulas": n,
                "update_cell_loop_ms": r2(loop_ms),
                "update_cells_batch_ms": r2(batch_ms),
                "full_deps_build_ms": r2(full_build_ms),
            }),
        );
    }
}

/// 7. `=TODAY()-B2` compound formula unrelated edit cascade (P1-1 / #6 P1-4)
#[test]
fn bench_07_today_compound_unrelated_edit() {
    let rows = 20_000u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..rows {
            sh.set(r, 1, num(45_000.0 + (r % 365) as f64));
            set_formula(sh, r, 2, &format!("=TODAY()-B{}", r + 1), FValue::Empty);
            set_formula(sh, r, 3, &format!("=IF(C{}>30,C{}*2,0)", r + 1, r + 1), FValue::Empty);
        }
        sh.set(0, 25, num(1.0)); // Z1 unrelated
    }
    formula::recalc_all_force(&mut wb);
    let deps = Deps::build_after_recalc(&wb);

    wb.sheets[0].set(0, 25, num(2.0));
    let t_clos = Instant::now();
    let closure = deps.edit_closure(&[(0, 0, 25)]);
    let clos_ms = ms(t_clos.elapsed());
    let t_rec = Instant::now();
    let eval_n = formula::recalc_dirty(&mut wb, &deps, &[(0, 0, 25)]);
    let rec_ms = ms(t_rec.elapsed());

    emit(
        "today_compound_unrelated_edit",
        serde_json::json!({
            "rows": rows,
            "closure_len": closure.len(),
            "closure_ms": r2(clos_ms),
            "recalc_dirty_ms": r2(rec_ms),
            "eval_n": eval_n,
        }),
    );
}

/// 8. XLOOKUP on ASCII order IDs with 1 Chinese header cell ("订单号") (P0-5 LCMapStringEx storm)
#[test]
fn bench_08_xlookup_cjk_header_ascii_keys() {
    let src_rows = 30_000u32;
    let q_rows = 15_000u32;
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Report".into();
    let mut src = Sheet::new("Source");
    src.set(0, 0, txt("订单号")); // Single non-ASCII header cell!
    src.set(0, 1, txt("金额"));
    for r in 1..=src_rows {
        src.set(r, 0, txt(&format!("ORD-{r:06}")));
        src.set(r, 1, num((r * 5) as f64));
    }
    wb.sheets.push(src);
    for r in 0..q_rows {
        let idx = (r * 2) % src_rows + 1;
        wb.sheets[0].set(r, 0, txt(&format!("ORD-{idx:06}")));
        set_formula(
            &mut wb.sheets[0],
            r,
            1,
            &format!(
                "=XLOOKUP(A{},Source!$A$1:$A${},Source!$B$1:$B${},-1)",
                r + 1,
                src_rows + 1,
                src_rows + 1
            ),
            FValue::Empty,
        );
    }

    let t0 = Instant::now();
    formula::recalc_all_force(&mut wb);
    let recalc_all_ms = ms(t0.elapsed());
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(5.0));

    let deps = Deps::build_after_recalc(&wb);
    let mut edit_times = Vec::with_capacity(5);
    for step in 0..5u32 {
        let target_r = 100 + step * 500;
        wb.sheets[1].set(target_r, 0, txt(&format!("ORD-EDIT-{step:03}")));
        let t = Instant::now();
        let n = formula::recalc_dirty(&mut wb, &deps, &[(1, target_r, 0)]);
        edit_times.push(ms(t.elapsed()));
        black_box(n);
    }
    let (p50, _, max) = p50_p95_max(&edit_times);
    emit(
        "xlookup_cjk_header_ascii_keys",
        serde_json::json!({
            "src_rows": src_rows,
            "queries": q_rows,
            "recalc_all_ms": r2(recalc_all_ms),
            "edit_5_p50_ms": p50,
            "edit_5_max_ms": max,
        }),
    );
}

/// 9. External workbook `[1]Sheet1!A:T` wide-table VLOOKUP (P1-6 row-major BTree scan + compiled cache miss)
#[test]
fn bench_09_external_link_vlookup_wide() {
    let ext_rows = 10_000u32;
    let ext_cols = 20u32;
    let q_rows = 5_000u32;
    let mut wb = Workbook::new_blank();
    let mut cache = BTreeMap::new();
    for r in 0..ext_rows {
        cache.insert((0, r, 0), Value::Text(format!("EXT-{r:05}").into()));
        for c in 1..ext_cols {
            cache.insert((0, r, c), Value::Number((r * ext_cols + c) as f64));
        }
    }
    wb.links.push(ExternalBook {
        index: 1,
        part: "xl/externalLinks/externalLink1.xml".into(),
        target: "ext_master.xlsx".into(),
        abs: None,
        sheets: vec!["Sheet1".into()],
        defined_names: vec![],
        cache: ExternalCache::from_map(cache),
        refreshed: true,
    });
    for r in 0..q_rows {
        let idx = (r * 2) % ext_rows;
        wb.sheets[0].set(r, 0, txt(&format!("EXT-{idx:05}")));
        set_formula(
            &mut wb.sheets[0],
            r,
            1,
            &format!("=VLOOKUP(A{},[1]Sheet1!$A$1:$T${ext_rows},20,FALSE)", r + 1),
            FValue::Empty,
        );
    }

    let t0 = Instant::now();
    formula::recalc_all_force(&mut wb);
    let recalc_all_ms = ms(t0.elapsed());
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(19.0));

    let deps = Deps::build_after_recalc(&wb);
    wb.sheets[0].set(0, 0, txt("EXT-09999"));
    let t1 = Instant::now();
    let eval_n = formula::recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]);
    let edit_1_ms = ms(t1.elapsed());
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number((9999 * 20 + 19) as f64));

    emit(
        "external_link_vlookup_wide",
        serde_json::json!({
            "ext_rows": ext_rows,
            "ext_cols": ext_cols,
            "queries": q_rows,
            "recalc_all_ms": r2(recalc_all_ms),
            "edit_1_key_ms": r2(edit_1_ms),
            "eval_n": eval_n,
        }),
    );
}

/// 10. Approximate VLOOKUP, wildcard VLOOKUP, descending MATCH(...,-1) & relative sliding window (P0-4 / P0-3)
#[test]
fn bench_10_vlookup_approx_wildcard_desc_match_and_sliding() {
    let src_rows = 10_000u32;

    // 10a. Approximate VLOOKUP + descending MATCH(...,-1) + wildcard VLOOKUP
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Report".into();
    let mut src = Sheet::new("Source");
    for r in 0..src_rows {
        src.set(r, 0, num((r * 2) as f64)); // ascending
        src.set(r, 1, num((r * 10) as f64));
        src.set(r, 2, txt(&format!("ITEM-{r:05}-END")));
        src.set(r, 3, num(((src_rows - r) * 2) as f64)); // descending
    }
    wb.sheets.push(src);

    let approx_n = 3_000u32;
    let desc_n = 2_000u32;
    let wild_n = 500u32;
    for r in 0..approx_n {
        wb.sheets[0].set(r, 0, num(((r * 3) % (src_rows * 2) + 1) as f64));
        set_formula(
            &mut wb.sheets[0],
            r,
            1,
            &format!("=VLOOKUP(A{},Source!$A$1:$B${src_rows},2,TRUE)", r + 1),
            FValue::Empty,
        );
    }
    for r in 0..desc_n {
        wb.sheets[0].set(r, 2, num(((r * 5) % (src_rows * 2) + 1) as f64));
        set_formula(
            &mut wb.sheets[0],
            r,
            3,
            &format!("=MATCH(C{},Source!$D$1:$D${src_rows},-1)", r + 1),
            FValue::Empty,
        );
    }
    for r in 0..wild_n {
        let target = (r * 19) % src_rows;
        wb.sheets[0].set(r, 4, txt(&format!("ITEM-{target:05}*")));
        set_formula(
            &mut wb.sheets[0],
            r,
            5,
            &format!("=VLOOKUP(E{},Source!$C$1:$D${src_rows},2,FALSE)", r + 1),
            FValue::Empty,
        );
    }

    let t0 = Instant::now();
    formula::recalc_all_force(&mut wb);
    let recalc_all_ms = ms(t0.elapsed());
    let deps = Deps::build_after_recalc(&wb);

    // Edit 1 key in each category (source table untouched!)
    wb.sheets[0].set(0, 0, num(10_001.0));
    let t_ap = Instant::now();
    let _ = formula::recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]);
    let approx_1_edit_ms = ms(t_ap.elapsed());

    wb.sheets[0].set(0, 2, num(5.0)); // near end of descending col!
    let t_dm = Instant::now();
    let _ = formula::recalc_dirty(&mut wb, &deps, &[(0, 0, 2)]);
    let desc_match_1_edit_ms = ms(t_dm.elapsed());

    wb.sheets[0].set(0, 4, txt("ITEM-09999*"));
    let t_wc = Instant::now();
    let _ = formula::recalc_dirty(&mut wb, &deps, &[(0, 0, 4)]);
    let wild_1_edit_ms = ms(t_wc.elapsed());

    emit(
        "vlookup_approx_wildcard_desc_match",
        serde_json::json!({
            "src_rows": src_rows,
            "approx_n": approx_n,
            "desc_match_n": desc_n,
            "wildcard_n": wild_n,
            "recalc_all_ms": r2(recalc_all_ms),
            "approx_1_key_edit_ms": r2(approx_1_edit_ms),
            "desc_match_1_key_edit_ms": r2(desc_match_1_edit_ms),
            "wildcard_1_key_edit_ms": r2(wild_1_edit_ms),
        }),
    );
}

/// 11. All 6 v2.6 lookup speed fixes: binary search, expanding range, bool-mul + wrapped + computed return,
/// multi-column spilling XLOOKUP, high-cardinality wildcards, and static COLUMN/COLUMNS narrowing.
#[test]
fn bench_11_v26_lookup_all_6_fixes() {
    // --- Fix 1: XLOOKUP binary search (search_mode = 2) at 100k x 100k ---
    {
        let n = 100_000u32;
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Report".into();
        let mut src = Sheet::new("Src");
        for r in 0..n {
            src.set(r, 0, num((r * 10) as f64));
            src.set(r, 1, num((r * 100 + 3) as f64));
        }
        wb.sheets.push(src);
        for r in 0..n {
            wb.sheets[0].set(r, 0, num((((r * 7) % n) * 10) as f64));
            set_formula(
                &mut wb.sheets[0],
                r,
                1,
                &format!("=XLOOKUP(A{},Src!$A$1:$A${n},Src!$B$1:$B${n},0,0,2)", r + 1),
                FValue::Empty,
            );
        }
        let t0 = Instant::now();
        formula::recalc_all_force(&mut wb);
        let full_ms = ms(t0.elapsed());
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(3.0));
        let deps = Deps::build_after_recalc(&wb);

        wb.sheets[1].set(0, 1, num(999_999.0));
        let t1 = Instant::now();
        let _ = formula::recalc_dirty(&mut wb, &deps, &[(1, 0, 1)]);
        let edit_ret_ms = ms(t1.elapsed());
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(999_999.0));

        wb.sheets[1].set(n - 1, 0, num((n * 10) as f64));
        let t2 = Instant::now();
        let _ = formula::recalc_dirty(&mut wb, &deps, &[(1, n - 1, 0)]);
        let edit_keycol_ms = ms(t2.elapsed());

        emit(
            "fix1_xlookup_binary_100k",
            serde_json::json!({
                "full_ms": r2(full_ms),
                "edit_1_ret_ms": r2(edit_ret_ms),
                "edit_1_keycol_ms": r2(edit_keycol_ms),
            }),
        );
    }

    // --- Fix 2: Expanding/sliding exact lookups (XLOOKUP rev 2k/5k, VLOOKUP 5k, MATCH 5k) ---
    for (label, rows, kind) in [
        ("xlookup_expanding_rev_2000", 2_000u32, "xl"),
        ("xlookup_expanding_rev_5000", 5_000u32, "xl"),
        ("vlookup_expanding_5000", 5_000u32, "vl"),
        ("match_expanding_5000", 5_000u32, "m"),
    ] {
        let mut wb = Workbook::new_blank();
        for r in 0..rows {
            wb.sheets[0].set(r, 0, txt(&format!("ACC-{:04}", r % 500)));
            wb.sheets[0].set(r, 1, num((r + 1) as f64));
            if r >= 1 {
                let row_num = r + 1;
                let prev = r;
                let f = match kind {
                    "xl" => format!("=XLOOKUP(A{row_num},$A$1:A{prev},$B$1:B{prev},\"NEW\",0,-1)"),
                    "vl" => format!("=IFERROR(VLOOKUP(A{row_num},$A$1:B{prev},2,FALSE),\"NEW\")"),
                    _ => format!("=IFERROR(MATCH(A{row_num},$A$1:A{prev},0),0)"),
                };
                set_formula(&mut wb.sheets[0], r, 2, &f, FValue::Empty);
            }
        }
        let t0 = Instant::now();
        formula::recalc_all_force(&mut wb);
        let full_ms = ms(t0.elapsed());
        let deps = Deps::build_after_recalc(&wb);

        wb.sheets[0].set(10, 1, num(888_888.0));
        let t1 = Instant::now();
        let _ = formula::recalc_dirty(&mut wb, &deps, &[(0, 10, 1)]);
        let edit_ms = ms(t1.elapsed());

        emit(
            &format!("fix2_{label}"),
            serde_json::json!({
                "rows": rows,
                "full_ms": r2(full_ms),
                "edit_row10_ms": r2(edit_ms),
            }),
        );
    }

    // --- Fix 3: Bool-mul, TRIM-wrapped lookup_array, and computed binary return_array (10k x 1k) ---
    {
        let src_rows = 10_000u32;
        let q_rows = 1_000u32;
        let build_src = |wb: &mut Workbook| {
            wb.sheets[0].name = "Report".into();
            let mut src = Sheet::new("Src");
            for r in 0..src_rows {
                src.set(r, 0, txt(&format!("DEPT-{:02}", r % 20)));
                src.set(r, 1, txt(&format!("SKU-{:04}", r % 500)));
                src.set(r, 2, num((r * 10 + 1) as f64));
                src.set(r, 3, num((r * 2) as f64));
                src.set(r, 4, txt(&format!("  SKU-{r:05}  ")));
            }
            wb.sheets.push(src);
        };
        for (label, formula_fn) in [
            (
                "xlookup_bool_mul_10kx1k",
                (|r: u32| format!("=XLOOKUP(1,(Src!A:A=A{r})*(Src!B:B=B{r}),Src!C:C,0)")) as fn(u32) -> String,
            ),
            (
                "lookup_0div_bool_10kx1k",
                |r: u32| format!("=LOOKUP(1,0/((Src!A:A=A{r})*(Src!B:B=B{r})),Src!C:C)"),
            ),
            (
                "index_match_bool_mul_10kx1k",
                |r: u32| format!("=INDEX(Src!C:C,MATCH(1,(Src!A:A=A{r})*(Src!B:B=B{r}),0))"),
            ),
            (
                "xlookup_trim_lookup_array_10kx1k",
                |r: u32| format!("=XLOOKUP(C{r},TRIM(Src!E:E),Src!C:C,0)"),
            ),
            (
                "xlookup_computed_return_array_10kx1k",
                |r: u32| format!("=XLOOKUP(B{r},Src!B:B,Src!C:C+Src!D:D,0)"),
            ),
        ] {
            let mut wb = Workbook::new_blank();
            build_src(&mut wb);
            for r in 0..q_rows {
                let target = (r * 9 + 3) % src_rows;
                wb.sheets[0].set(r, 0, txt(&format!("DEPT-{:02}", target % 20)));
                wb.sheets[0].set(r, 1, txt(&format!("SKU-{:04}", target % 500)));
                wb.sheets[0].set(r, 2, txt(&format!("SKU-{target:05}")));
                set_formula(&mut wb.sheets[0], r, 3, &formula_fn(r + 1), FValue::Empty);
            }
            let t0 = Instant::now();
            formula::recalc_all_force(&mut wb);
            let full_ms = ms(t0.elapsed());
            let deps = Deps::build_after_recalc(&wb);
            wb.sheets[1].set(3, 2, num(777_777.0));
            let t1 = Instant::now();
            let _ = formula::recalc_dirty(&mut wb, &deps, &[(1, 3, 2)]);
            let edit_ms = ms(t1.elapsed());

            emit(
                &format!("fix3_{label}"),
                serde_json::json!({
                    "full_ms": r2(full_ms),
                    "edit_1_src_ms": r2(edit_ms),
                }),
            );
        }
    }

    // --- Fix 4: Multi-column spilling XLOOKUP (10k rows x 5 cols) ---
    {
        let n = 10_000u32;
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Report".into();
        let mut src = Sheet::new("Src");
        for r in 0..n {
            src.set(r, 0, txt(&format!("KEY-{r:05}")));
            for c in 1..=5u32 {
                src.set(r, c, num((r * 10 + c) as f64));
            }
        }
        wb.sheets.push(src);
        for r in 0..n {
            let k = (r * 7) % n;
            wb.sheets[0].set(r, 0, txt(&format!("KEY-{k:05}")));
            set_formula(
                &mut wb.sheets[0],
                r,
                1,
                &format!("=XLOOKUP(A{},Src!$A$1:$A${n},Src!$B$1:$F${n})", r + 1),
                FValue::Empty,
            );
        }
        let t0 = Instant::now();
        formula::recalc_all_force(&mut wb);
        let full_ms = ms(t0.elapsed());
        assert_eq!(wb.sheets[0].value(0, 5), Value::Number(5.0));
        let deps = Deps::build_after_recalc(&wb);

        wb.sheets[1].set(0, 5, num(99_999.0));
        let t1 = Instant::now();
        let _ = formula::recalc_dirty(&mut wb, &deps, &[(1, 0, 5)]);
        let edit_src_ms = ms(t1.elapsed());
        assert_eq!(wb.sheets[0].value(0, 5), Value::Number(99_999.0));

        wb.sheets[0].set(0, 0, txt("KEY-00010"));
        let t2 = Instant::now();
        let _ = formula::recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]);
        let edit_key_ms = ms(t2.elapsed());
        assert_eq!(wb.sheets[0].value(0, 5), Value::Number(105.0));

        emit(
            "fix4_xlookup_multicol_spill_10kx5",
            serde_json::json!({
                "full_ms": r2(full_ms),
                "edit_1_src_ms": r2(edit_src_ms),
                "edit_1_key_ms": r2(edit_key_ms),
            }),
        );
    }

    // --- Fix 5: High-cardinality unique-key wildcards (20k x 2k) ---
    {
        let src_rows = 20_000u32;
        let q_rows = 2_000u32;
        for (label, mk_key, mk_formula) in [
            (
                "vlookup_wildcard_prefix_20kx2k",
                (|t: u32| format!("ACC-{t:05}*")) as fn(u32) -> String,
                (|r: u32| format!("=VLOOKUP(A{r},Src!$A$1:$B$20000,2,FALSE)")) as fn(u32) -> String,
            ),
            (
                "xlookup_wildcard_prefix_20kx2k",
                |t: u32| format!("ACC-{t:05}*"),
                |r: u32| format!("=XLOOKUP(A{r},Src!$A$1:$A$20000,Src!$B$1:$B$20000,0,2)"),
            ),
            (
                "xlookup_wildcard_contains_20kx2k",
                |t: u32| format!("*-{t:05}-*"),
                |r: u32| format!("=XLOOKUP(A{r},Src!$A$1:$A$20000,Src!$B$1:$B$20000,0,2)"),
            ),
        ] {
            let mut wb = Workbook::new_blank();
            wb.sheets[0].name = "Report".into();
            let mut src = Sheet::new("Src");
            for r in 0..src_rows {
                src.set(r, 0, txt(&format!("ACC-{r:05}-SUFFIX")));
                src.set(r, 1, num((r + 1) as f64));
            }
            wb.sheets.push(src);
            for r in 0..q_rows {
                let target = (r * 9 + 5) % src_rows;
                wb.sheets[0].set(r, 0, txt(&mk_key(target)));
                set_formula(&mut wb.sheets[0], r, 1, &mk_formula(r + 1), FValue::Empty);
            }
            let t0 = Instant::now();
            formula::recalc_all_force(&mut wb);
            let full_ms = ms(t0.elapsed());
            assert_eq!(wb.sheets[0].value(0, 1), Value::Number(6.0));
            emit(
                &format!("fix5_{label}"),
                serde_json::json!({ "full_ms": r2(full_ms) }),
            );
        }
    }

    // --- Fix 6: Static COLUMN/COLUMNS index narrowing in VLOOKUP (20k x 20k) ---
    {
        let n = 20_000u32;
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Report".into();
        let mut src = Sheet::new("Src");
        for r in 0..n {
            src.set(r, 0, txt(&format!("ID-{r:05}")));
            src.set(r, 2, num((r * 5) as f64));
            src.set(r, 10, num((r * 100) as f64)); // unrelated col K
        }
        wb.sheets.push(src);
        for r in 0..n {
            wb.sheets[0].set(r, 0, txt(&format!("ID-{:05}", (r * 3) % n)));
            set_formula(
                &mut wb.sheets[0],
                r,
                1,
                &format!("=VLOOKUP(A{},Src!$A:$Z,COLUMN(C1),FALSE)", r + 1),
                FValue::Empty,
            );
        }
        formula::recalc_all_force(&mut wb);
        let deps = Deps::build_after_recalc(&wb);
        wb.sheets[1].set(100, 10, num(555.0)); // unrelated col K
        let t0 = Instant::now();
        let evals = formula::recalc_dirty(&mut wb, &deps, &[(1, 100, 10)]);
        let unrelated_ms = ms(t0.elapsed());
        assert_eq!(evals, 0, "COLUMN(C1) narrowed VLOOKUP must skip unrelated col K edits");
        emit(
            "fix6_vlookup_column_narrowing_20k",
            serde_json::json!({
                "unrelated_col_k_evals": evals,
                "unrelated_col_k_ms": r2(unrelated_ms),
            }),
        );
    }
}
