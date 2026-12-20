use super::*;
use crate::model::{Cell, Value, Workbook};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn f(formula: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(formula.into()),
    }
}

fn num_cell(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

#[test]
fn f14_check_abort_throttled_checks_tick_zero_cancel_every_call_and_throttles_clock() {
    let wb = Workbook::new_blank();

    // 1. Expired deadline aborts immediately on tick 0.
    let mut calc = Calc::new(&wb);
    calc.deadline = Some(Instant::now() - Duration::from_secs(1));
    assert!(calc.check_abort_throttled());
    assert!(calc.aborted);
    assert_eq!(calc.deadline_clock_checks, 1);

    // 2. Active future deadline checks clock only once every 256 calls (starting at tick 0).
    let mut calc = Calc::new(&wb);
    calc.deadline = Some(Instant::now() + Duration::from_secs(60));
    for _ in 0..1_024 {
        assert!(!calc.check_abort_throttled());
    }
    assert!(!calc.aborted);
    assert_eq!(calc.deadline_clock_checks, 4);

    // 3. AtomicBool cancel flag is checked on every call, including mid-interval (tick 1).
    let cancel = AtomicBool::new(false);
    let mut calc = Calc::new(&wb);
    calc.cancel = Some(&cancel);
    calc.deadline = Some(Instant::now() + Duration::from_secs(60));
    assert!(!calc.check_abort_throttled()); // tick 0
    assert_eq!(calc.deadline_clock_checks, 1);
    cancel.store(true, Ordering::Relaxed);
    assert!(calc.check_abort_throttled()); // tick 1: must abort immediately without waiting for 256
    assert!(calc.aborted);
    assert_eq!(calc.deadline_clock_checks, 1);

    // 4. Unthrottled `check_abort()` still checks expired deadline immediately even on non-zero tick.
    let mut calc = Calc::new(&wb);
    calc.deadline = Some(Instant::now() + Duration::from_secs(60));
    assert!(!calc.check_abort_throttled()); // tick 0 -> abort_tick becomes 1
    calc.deadline = Some(Instant::now() - Duration::from_secs(1));
    assert!(calc.check_abort());
    assert!(calc.aborted);

    // 5. No deadline: zero clock checks and no throttling overhead.
    let mut calc = Calc::new(&wb);
    for _ in 0..1_024 {
        assert!(!calc.check_abort_throttled());
    }
    assert_eq!(calc.deadline_clock_checks, 0);
}

#[test]
fn f14_multicol_materialize_range_under_deadline_throttles_clock_reads() {
    let mut wb = Workbook::new_blank();
    let rows = 1_024u32;
    for r in 0..rows {
        wb.sheet_mut(0).set(r, 0, num_cell((r + 1) as f64));
        wb.sheet_mut(0).set(r, 1, num_cell(2.0));
    }
    wb.sheet_mut(0).set(0, 3, f("=MMULT(TRANSPOSE(A1:B1024), A1:B1024)"));

    // Multi-column range materialization (2 * 1,024 = 2,048 cells) goes through `cell_value_inner`.
    let mut calc = Calc::new(&wb);
    calc.deadline = Some(Instant::now() + Duration::from_secs(60));
    let key: RangeKey = (0, 0, 0, (rows - 1) as i64, 1);
    let vals = calc.materialize_range(key, (rows as usize) * 2).expect("range materializes");
    assert_eq!(vals.len(), 2_048);
    assert_eq!(vals[0], FValue::Number(1.0));
    assert_eq!(vals[1], FValue::Number(2.0));
    assert!(
        calc.deadline_clock_checks <= 16,
        "expected throttled clock reads (<=16 for 2,048 cells), got {}",
        calc.deadline_clock_checks
    );
    assert!(
        calc.deadline_clock_checks >= 8,
        "expected periodic clock checks (>=8 for 2,048 cells), got {}",
        calc.deadline_clock_checks
    );

    // Expired deadline still aborts on the very first cell read inside `materialize_range`.
    let mut expired = Calc::new(&wb);
    expired.deadline = Some(Instant::now() - Duration::from_secs(1));
    assert!(expired.materialize_range(key, (rows as usize) * 2).is_err());
    assert!(expired.aborted);
    assert_eq!(expired.deadline_clock_checks, 1);
}

#[test]
fn f02_cycle_cells_isolated_across_workbooks_no_oob_panic() {
    // 1. Workbook A has 5 sheets with an iterative cycle on sheet index 4.
    let mut wb_big = Workbook::new_blank();
    for i in 1..5 {
        let mut sh = Sheet::default();
        sh.name = format!("Sheet{}", i + 1);
        wb_big.sheets.push(sh);
    }
    wb_big.calc_iterate = true;
    wb_big.calc_max_iterations = 100;
    wb_big.calc_max_change = 1e-6;
    wb_big.sheets[4].set(0, 0, f("=B1+1"));
    wb_big.sheets[4].set(0, 1, f("=A1/2"));
    recalc_all(&mut wb_big);
    // Intentionally do NOT call `take_cycle_cells()` — TLS still holds `(4, 0, 0)`.

    // 2. Workbook B on the SAME thread has only 1 sheet: full iterative recalc must not OOB-panic.
    let mut wb_small = Workbook::new_blank();
    wb_small.calc_iterate = true;
    wb_small.calc_max_iterations = 200;
    wb_small.calc_max_change = 1e-9;
    wb_small.sheets[0].set(0, 0, f("=B1+1"));
    wb_small.sheets[0].set(0, 1, f("=A1/2"));
    recalc_all(&mut wb_small);
    let a1 = match wb_small.sheets[0].value(0, 0) {
        Value::Number(n) => n,
        other => panic!("expected number, got {other:?}"),
    };
    let b1 = match wb_small.sheets[0].value(0, 1) {
        Value::Number(n) => n,
        other => panic!("expected number, got {other:?}"),
    };
    assert!((a1 - 2.0).abs() < 1e-6, "A1={a1}");
    assert!((b1 - 1.0).abs() < 1e-6, "B1={b1}");
    let cycles = take_cycle_cells();
    assert!(
        cycles.iter().all(|&(si, _, _)| si == 0),
        "stale cycle keys from larger workbook leaked: {cycles:?}"
    );

    // 3. Re-populate TLS with `(4, 0, 0)` via `eval_cell`, then run incremental `recalc_dirty` on wb_small.
    let _ = eval_cell(&wb_big, 4, 0, 0);
    wb_small.sheets[0].set(0, 1, f("=A1/4"));
    let deps = deps::Deps::build(&wb_small);
    let evaluated = recalc_dirty(&mut wb_small, &deps, &[(0, 0, 1)]);
    assert_eq!(evaluated, 2);
    let a1_inc = match wb_small.sheets[0].value(0, 0) {
        Value::Number(n) => n,
        other => panic!("expected number, got {other:?}"),
    };
    assert!((a1_inc - 4.0 / 3.0).abs() < 1e-6, "A1={a1_inc}");
    assert!(take_cycle_cells().iter().all(|&(si, _, _)| si == 0));
}

#[test]
fn f02_interactive_plan_iterate_large_wb_routes_to_bg_dirty_and_converges() {
    let build = || {
        let mut wb = Workbook::new_blank();
        wb.calc_iterate = true;
        wb.calc_max_iterations = 200;
        wb.calc_max_change = 1e-9;
        {
            let sh = &mut wb.sheets[0];
            // Small 4-cell cycle closure (<=96 cells, specifically testing the single-pass trap)
            sh.set(0, 0, f("=B1+1"));
            sh.set(0, 1, f("=A1/2"));
            sh.set(0, 2, f("=A1*2"));
            sh.set(0, 3, f("=C1+1"));
            // >1,200 unrelated cells so `recalc_interactive_plan` takes the large-workbook path
            for r in 0..1_400u32 {
                sh.set(r, 4, num_cell((r + 1) as f64));
                sh.set(r, 5, f(&format!("=E{}*2", r + 1)));
            }
        }
        wb
    };

    let mut full = build();
    recalc_all(&mut full);
    full.sheets[0].set(0, 1, f("=A1/4"));
    recalc_all(&mut full);

    let mut inc = build();
    recalc_all(&mut inc);
    let mut deps = deps::Deps::build_after_recalc(&inc);
    inc.sheets[0].set(0, 1, f("=A1/4"));
    deps.update_cell(&inc, (0, 0, 1));

    // Must return BackgroundDirty (not Complete single-pass, not BackgroundFull)
    let plan = recalc_interactive_plan(&mut inc, &deps, &[(0, 0, 1)], true);
    assert_eq!(plan, InteractiveRecalc::BackgroundDirty);

    let evaluated = recalc_dirty(&mut inc, &deps, &[(0, 0, 1)]);
    assert_eq!(evaluated, 4, "must evaluate only the 4-cell dirty closure");
    for c in 0..4u32 {
        let fv = match full.sheets[0].value(0, c) {
            Value::Number(n) => n,
            other => panic!("full col {c}: {other:?}"),
        };
        let iv = match inc.sheets[0].value(0, c) {
            Value::Number(n) => n,
            other => panic!("inc col {c}: {other:?}"),
        };
        assert!((fv - iv).abs() < 1e-6, "col {c}: full={fv} inc={iv}");
    }

    // Editing an unrelated acyclic cell routes to BackgroundDirty and completes in 1 pass.
    inc.sheets[0].set(10, 4, num_cell(100.0));
    let plan2 = recalc_interactive_plan(&mut inc, &deps, &[(0, 10, 4)], true);
    assert_eq!(plan2, InteractiveRecalc::BackgroundDirty);
    let eval2 = recalc_dirty(&mut inc, &deps, &[(0, 10, 4)]);
    assert_eq!(eval2, 1);
    assert_eq!(TEST_ITER_DIRTY_PASSES.with(std::cell::Cell::get), 1);
    assert_eq!(inc.sheets[0].value(10, 5), Value::Number(200.0));
}

#[test]
fn f02_iterate_max_change_zero_and_acyclic_stop_early() {
    // 1. Acyclic workbook with `calc_iterate = true` and `calc_max_change = 0.0` stops in 1 pass.
    let mut wb = Workbook::new_blank();
    wb.calc_iterate = true;
    wb.calc_max_iterations = 100;
    wb.calc_max_change = 0.0;
    wb.sheets[0].set(0, 0, num_cell(5.0));
    wb.sheets[0].set(0, 1, f("=A1*3"));
    wb.sheets[0].set(0, 2, f("=B1+1"));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(0, 2), Value::Number(16.0));
    assert_eq!(
        TEST_ITER_FULL_PASSES.with(std::cell::Cell::get),
        1,
        "acyclic workbook under calc_iterate must stop after 1 pass"
    );

    // 2. Converged binary-exact cycle with `calc_max_change = 0.0` stops at 2 passes on F9 (not 100).
    let mut cyc = Workbook::new_blank();
    cyc.calc_iterate = true;
    cyc.calc_max_iterations = 100;
    cyc.calc_max_change = 0.0;
    cyc.sheets[0].set(0, 0, f("=B1+1"));
    cyc.sheets[0].set(0, 1, f("=A1/2"));
    recalc_all_force(&mut cyc);
    assert_eq!(cyc.sheets[0].value(0, 0), Value::Number(2.0));
    assert_eq!(cyc.sheets[0].value(0, 1), Value::Number(1.0));
    let passes_first = TEST_ITER_FULL_PASSES.with(std::cell::Cell::get);
    assert!(
        passes_first < 100,
        "exact binary fixed point with max_change=0 must stop before max_iterations, took {passes_first}"
    );
    recalc_all_force(&mut cyc);
    assert_eq!(
        TEST_ITER_FULL_PASSES.with(std::cell::Cell::get),
        2,
        "already-converged cycle with max_change=0 must stop in 2 passes"
    );

    // 3. Same `max_change = 0.0` early stop in incremental `recalc_dirty`.
    let deps = deps::Deps::build_after_recalc(&cyc);
    recalc_dirty(&mut cyc, &deps, &[(0, 0, 1)]);
    assert_eq!(TEST_ITER_DIRTY_PASSES.with(std::cell::Cell::get), 2);
}

#[test]
fn f02_full_iterate_narrows_to_cycle_subset_and_preserves_cache_invalidation() {
    let mut wb = Workbook::new_blank();
    wb.calc_iterate = true;
    wb.calc_max_iterations = 100;
    wb.calc_max_change = 1e-9;
    {
        let sh = &mut wb.sheets[0];
        // Static data table in col H (col 7), 1..=600
        for r in 0..600u32 {
            sh.set(r, 7, num_cell((r + 1) as f64));
        }
        // 2,000 independent acyclic formulas in col I (col 8) to trigger parallel Pass 0
        for r in 0..2_000u32 {
            sh.set(r, 8, f(&format!("={}+1", r)));
        }
        // 2-cell cycle starting from 0 -> converges to A1=2, B1=1
        sh.set(0, 0, f("=B1+1"));
        sh.set(0, 1, f("=A1/2"));
        // Downstream formula whose value stays 0 on Pass 0 (B1=0) and flips to 10 on Pass 2 (B1=0.75 -> 0.875)
        sh.set(0, 3, f("=IF(B1>=0.8, 10, 0)"));
        // SUMIF reading col D (downstream of cycle) must observe D1 flipping 0 -> 10 on later pass!
        sh.set(0, 4, f("=SUMIF(D1:D5, \">0\")"));
        // SUMIF reading static col H + cycle cell A1 (col H stays cached across passes)
        sh.set(0, 5, f("=SUMIF(H1:H600, \">500\") + A1"));
    }

    recalc_all_force(&mut wb);
    let a1 = match wb.sheets[0].value(0, 0) {
        Value::Number(n) => n,
        other => panic!("A1={other:?}"),
    };
    let b1 = match wb.sheets[0].value(0, 1) {
        Value::Number(n) => n,
        other => panic!("B1={other:?}"),
    };
    assert!((a1 - 2.0).abs() < 1e-8, "A1={a1}");
    assert!((b1 - 1.0).abs() < 1e-8, "B1={b1}");
    assert_eq!(wb.sheets[0].value(0, 3), Value::Number(10.0));
    assert_eq!(wb.sheets[0].value(0, 4), Value::Number(10.0));
    let expected_sum_h: f64 = (501..=600).sum::<u32>() as f64;
    let f1 = match wb.sheets[0].value(0, 5) {
        Value::Number(n) => n,
        other => panic!("F1={other:?}"),
    };
    assert!((f1 - (expected_sum_h + 2.0)).abs() < 1e-6, "F1={f1}");
    assert_eq!(wb.sheets[0].value(1_999, 8), Value::Number(2_000.0));

    let passes = TEST_ITER_FULL_PASSES.with(std::cell::Cell::get);
    let serial_evals = TEST_ITER_FULL_SERIAL_EVALS.with(std::cell::Cell::get);
    assert!(passes >= 10, "expected iterative convergence passes, got {passes}");
    assert!(
        serial_evals < passes * 100,
        "expected Pass 1..N to iterate only the cyclic/downstream subset, got {serial_evals} serial evals across {passes} passes"
    );
}

#[test]
fn f02_iterate_with_multihop_spill_and_late_spill_widening() {
    // 1. Acyclic 3-hop spill chain with `calc_iterate = true` must NOT break prematurely at Pass 1.
    let mut wb = Workbook::new_blank();
    wb.calc_iterate = true;
    wb.calc_max_iterations = 20;
    wb.calc_max_change = 0.001;
    wb.sheets[0].set(0, 0, f("=SEQUENCE(2)"));
    wb.sheets[0].set(0, 1, f("=SEQUENCE(A2)"));
    wb.sheets[0].set(0, 2, f("=B2*10"));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(1, 0), Value::Number(2.0));
    assert_eq!(wb.sheets[0].value(1, 1), Value::Number(2.0));
    assert_eq!(wb.sheets[0].value(0, 2), Value::Number(20.0));

    // 2. Narrowed iterative pass that starts spilling on a later pass must widen so outside readers update.
    let mut wb2 = Workbook::new_blank();
    wb2.calc_iterate = true;
    wb2.calc_max_iterations = 100;
    wb2.calc_max_change = 1e-6;
    {
        let sh = &mut wb2.sheets[0];
        for r in 0..2_000u32 {
            sh.set(r, 8, f(&format!("={}+1", r)));
        }
        sh.set(0, 0, f("=B1+1"));
        sh.set(0, 1, f("=A1/2"));
        // Scalar 0 on Pass 0 (A1=1.0), starts spilling 3 rows once A1 > 1.5
        sh.set(0, 2, f("=IF(A1>1.5, SEQUENCE(3), 0)"));
        // Reads spill tail cells C2:C3 (NOT referencing C1 directly!)
        sh.set(0, 3, f("=SUM(C2:C3)"));
    }
    recalc_all_force(&mut wb2);
    assert_eq!(wb2.sheets[0].value(0, 2), Value::Number(1.0));
    assert_eq!(wb2.sheets[0].value(1, 2), Value::Number(2.0));
    assert_eq!(wb2.sheets[0].value(2, 2), Value::Number(3.0));
    assert_eq!(wb2.sheets[0].value(0, 3), Value::Number(5.0));
}
