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

#[test]
fn f13_repeat_f9_reuses_unchanged_spills_with_zero_tail_writes() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, f("=SEQUENCE(2000)"));
    wb.sheets[0].set(0, 1, f("=SUM(A1#)"));

    // First full recalc writes all 1,999 spill tails.
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(1_999, 0), Value::Number(2_000.0));
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(2_001_000.0));
    assert_eq!(TEST_SPILL_TAIL_SET_CALLS.with(std::cell::Cell::get), 1_999);

    // Repeat F9 must reuse all 1,999 spill tails in place with ZERO Sheet::set writes.
    let rev_before = wb.sheets[0].cell_revision();
    recalc_all_force(&mut wb);
    assert_eq!(
        TEST_SPILL_TAIL_SET_CALLS.with(std::cell::Cell::get),
        0,
        "repeat F9 on unchanged spill must perform zero spill-tail Sheet::set writes"
    );
    assert_eq!(TEST_SPILL_TAIL_REUSES.with(std::cell::Cell::get), 1_999);
    assert_eq!(wb.sheets[0].cell_revision(), rev_before);
    assert_eq!(TEST_ITER_FULL_PASSES.with(std::cell::Cell::get), 1);
    assert_eq!(wb.sheets[0].value(1_999, 0), Value::Number(2_000.0));
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(2_001_000.0));

    // Partial update inside unchanged shape: only the 1 changed tail writes via Sheet::set.
    let mut wb2 = Workbook::new_blank();
    wb2.sheets[0].set(0, 25, num_cell(1.0));
    wb2.sheets[0].set(0, 0, f("=SEQUENCE(500)"));
    wb2.sheets[0].set(0, 2, f("=IF(A1#=250, Z1, A1#)"));
    recalc_all_force(&mut wb2);
    assert_eq!(wb2.sheets[0].value(249, 2), Value::Number(1.0));

    wb2.sheets[0].set(0, 25, num_cell(999.0));
    recalc_all_force(&mut wb2);
    assert_eq!(wb2.sheets[0].value(249, 2), Value::Number(999.0));
    assert_eq!(
        TEST_SPILL_TAIL_SET_CALLS.with(std::cell::Cell::get),
        1,
        "changing 1 element inside a 500-row spill must write only that 1 tail cell"
    );
}

#[test]
fn f13_shrink_reuses_surviving_tails_and_clears_removed_tails_in_cleared() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 25, num_cell(1_000.0));
    wb.sheets[0].set(0, 0, f("=SEQUENCE(Z1)"));
    wb.sheets[0].set(0, 1, f("=SUM(A1:A1000)"));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(999, 0), Value::Number(1_000.0));
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(500_500.0));

    // Shrink 1,000 -> 200 rows and run F9 full recalc.
    wb.sheets[0].set(0, 25, num_cell(200.0));
    wb.sheets[0].cleared.clear();
    recalc_all_force(&mut wb);

    assert_eq!(wb.sheets[0].spill_shapes.get(&CellRef::new(0, 0)), Some(&(200, 1)));
    assert_eq!(wb.sheets[0].spilled.len(), 199);
    assert_eq!(wb.sheets[0].value(199, 0), Value::Number(200.0));
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(20_100.0));
    // Surviving 199 tails reused without Sheet::set across both Pass 0 and 2-pass fallback Pass 1;
    // only the 800 removed tails call Sheet::set (0 writes on Pass 1).
    assert_eq!(TEST_SPILL_TAIL_REUSES.with(std::cell::Cell::get), 199 * 2);
    assert_eq!(TEST_SPILL_TAIL_SET_CALLS.with(std::cell::Cell::get), 800);
    for r in 200..1_000u32 {
        assert_eq!(wb.sheets[0].value(r, 0), Value::Empty, "shrunk tail row {r} must be empty");
        assert!(
            wb.sheets[0].cleared.contains(&CellRef::new(r, 0)),
            "shrunk tail row {r} must be recorded in sheet.cleared"
        );
        assert!(!wb.sheets[0].spilled.contains(&CellRef::new(r, 0)));
    }

    // With Pass-0 local convergence (`affected * 2 < formulas`), shrink converges in 1 pass with
    // exact 199 reuses and 800 tail clears.
    let mut wb_local = Workbook::new_blank();
    wb_local.sheets[0].set(0, 25, num_cell(1_000.0));
    wb_local.sheets[0].set(0, 0, f("=SEQUENCE(Z1)"));
    wb_local.sheets[0].set(0, 1, f("=SUM(A1:A1000)"));
    for r in 0..10u32 {
        wb_local.sheets[0].set(r, 5, f("=1+1"));
    }
    recalc_all_force(&mut wb_local);
    wb_local.sheets[0].set(0, 25, num_cell(200.0));
    wb_local.sheets[0].cleared.clear();
    recalc_all_force(&mut wb_local);
    assert_eq!(wb_local.sheets[0].value(0, 1), Value::Number(20_100.0));
    assert_eq!(TEST_ITER_FULL_PASSES.with(std::cell::Cell::get), 1);
    assert_eq!(TEST_SPILL_TAIL_REUSES.with(std::cell::Cell::get), 199);
    assert_eq!(TEST_SPILL_TAIL_SET_CALLS.with(std::cell::Cell::get), 800);
}

#[test]
fn f13_obstruction_dynamic_collision_and_deleted_anchor_on_f9() {
    // 1. Static obstruction -> #SPILL! on F9, user value preserved, old tails cleared, then unblock.
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, f("=SEQUENCE(500)"));
    wb.sheets[0].set(0, 1, f("=SUM(A1#)"));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(499, 0), Value::Number(500.0));

    wb.sheets[0].set(9, 0, num_cell(999.0));
    wb.sheets[0].cleared.clear();
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(0, 0), Value::Error(ErrKind::Spill));
    assert_eq!(wb.sheets[0].value(0, 1), Value::Error(ErrKind::Spill));
    assert_eq!(wb.sheets[0].spill_shapes.get(&CellRef::new(0, 0)), Some(&(0, 0)));
    assert_eq!(wb.sheets[0].value(9, 0), Value::Number(999.0));
    assert_eq!(wb.sheets[0].value(1, 0), Value::Empty);
    assert_eq!(wb.sheets[0].value(499, 0), Value::Empty);
    assert!(wb.sheets[0].cleared.contains(&CellRef::new(499, 0)));
    assert!(wb.sheets[0].spilled.is_empty());

    wb.sheets[0].set(9, 0, Cell::default());
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].spill_shapes.get(&CellRef::new(0, 0)), Some(&(500, 1)));
    assert_eq!(wb.sheets[0].value(499, 0), Value::Number(500.0));
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(125_250.0));

    // 2. Dynamic-vs-dynamic #SPILL! collision alongside a large unaffected spill:
    //    repeat F9 preserves #SPILL! on A2/D1/E1 AND performs ZERO tail writes on G1:G1000 & B1:B3.
    let mut wb_col = Workbook::new_blank();
    wb_col.sheets[0].set(0, 25, num_cell(3.0));
    wb_col.sheets[0].set(0, 1, f("=SEQUENCE(Z1,1,100)"));
    wb_col.sheets[0].set(1, 0, f("=SEQUENCE(1,3,200)"));
    wb_col.sheets[0].set(0, 3, f("=A2+1"));
    wb_col.sheets[0].set(0, 4, f("=SUM(A2#)"));
    wb_col.sheets[0].set(0, 6, f("=SEQUENCE(1000)"));
    recalc_all_force(&mut wb_col);
    assert_eq!(wb_col.sheets[0].value(1, 0), Value::Error(ErrKind::Spill));
    assert_eq!(wb_col.sheets[0].value(0, 3), Value::Error(ErrKind::Spill));
    assert_eq!(wb_col.sheets[0].value(0, 4), Value::Error(ErrKind::Spill));
    assert_eq!(wb_col.sheets[0].value(999, 6), Value::Number(1_000.0));

    recalc_all_force(&mut wb_col);
    assert_eq!(wb_col.sheets[0].value(1, 0), Value::Error(ErrKind::Spill));
    assert_eq!(wb_col.sheets[0].value(0, 3), Value::Error(ErrKind::Spill));
    assert_eq!(wb_col.sheets[0].value(0, 4), Value::Error(ErrKind::Spill));
    assert_eq!(wb_col.sheets[0].spill_shapes.get(&CellRef::new(1, 0)), Some(&(0, 0)));
    assert_eq!(wb_col.sheets[0].value(999, 6), Value::Number(1_000.0));
    assert_eq!(
        TEST_SPILL_TAIL_SET_CALLS.with(std::cell::Cell::get),
        0,
        "repeat F9 with an unrelated #SPILL! collision must still reuse unchanged spill tails in place"
    );

    // Shrink blocker Z1: 3 -> 1 -> A2 unblocks cleanly on F9, B3 cleared, G2:G1000 reused.
    wb_col.sheets[0].set(0, 25, num_cell(1.0));
    wb_col.sheets[0].cleared.clear();
    recalc_all_force(&mut wb_col);
    assert_eq!(wb_col.sheets[0].value(0, 1), Value::Number(100.0));
    assert_eq!(wb_col.sheets[0].value(2, 1), Value::Empty);
    assert!(wb_col.sheets[0].cleared.contains(&CellRef::new(2, 1)));
    assert_eq!(wb_col.sheets[0].value(1, 0), Value::Number(200.0));
    assert_eq!(wb_col.sheets[0].value(1, 1), Value::Number(201.0));
    assert_eq!(wb_col.sheets[0].value(1, 2), Value::Number(202.0));
    assert_eq!(wb_col.sheets[0].value(0, 3), Value::Number(201.0));
    assert_eq!(wb_col.sheets[0].value(0, 4), Value::Number(603.0));
    assert_eq!(wb_col.sheets[0].value(999, 6), Value::Number(1_000.0));
    assert!(
        TEST_SPILL_TAIL_SET_CALLS.with(std::cell::Cell::get) <= 10,
        "only unblocked/cleared tails should write, not the 999 unchanged tails in G"
    );

    // 3. Deleted anchor immediately retires its spill footprint & records `sheet.cleared`,
    //    and F9 also sweeps genuine orphan tails (no anchor/spill_shapes) into `sheet.cleared`.
    let mut wb_del = Workbook::new_blank();
    wb_del.sheets[0].set(0, 0, f("=SEQUENCE(10)"));
    recalc_all_force(&mut wb_del);
    assert_eq!(wb_del.sheets[0].spilled.len(), 9);
    wb_del.sheets[0].cleared.clear();
    wb_del.sheets[0].remove(0, 0);
    assert!(wb_del.sheets[0].spilled.is_empty());
    assert!(wb_del.sheets[0].spill_shapes.is_empty());
    for r in 1..10u32 {
        assert_eq!(wb_del.sheets[0].value(r, 0), Value::Empty);
        assert!(wb_del.sheets[0].cleared.contains(&CellRef::new(r, 0)));
    }
    recalc_all_force(&mut wb_del);
    assert!(wb_del.sheets[0].spilled.is_empty());
    assert!(wb_del.sheets[0].spill_shapes.is_empty());

    let mut wb_orphan = Workbook::new_blank();
    wb_orphan.sheets[0].set(0, 0, f("=SEQUENCE(10)"));
    recalc_all_force(&mut wb_orphan);
    wb_orphan.sheets[0].spill_shapes.clear();
    wb_orphan.sheets[0].remove(0, 0);
    wb_orphan.sheets[0].cleared.clear();
    recalc_all_force(&mut wb_orphan);
    assert!(wb_orphan.sheets[0].spilled.is_empty());
    for r in 1..10u32 {
        assert_eq!(wb_orphan.sheets[0].value(r, 0), Value::Empty);
        assert!(wb_orphan.sheets[0].cleared.contains(&CellRef::new(r, 0)));
    }
}

fn database_text(s: &str) -> Cell {
    Cell { value: Value::text(s), formula: None }
}

fn database_example() -> Workbook {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, database_text("Dept"));
    sh.set(0, 1, database_text("Amount"));
    sh.set(1, 0, database_text("a"));
    sh.set(2, 0, database_text("b"));
    sh.set(1, 1, num_cell(10.0));
    sh.set(2, 1, num_cell(20.0));
    sh.set(1, 2, num_cell(1.0));
    sh.set(2, 2, num_cell(0.0));
    wb
}

fn check_database_recalc(wb: &mut Workbook, deps: &deps::Deps, key: deps::CellKey, expected: &[f64]) {
    assert!(recalc_dirty(wb, deps, &[key]) > 0);
    let mut full = wb.clone();
    recalc_all_force(&mut full);
    for (col, &n) in (6u32..).zip(expected) {
        let actual = wb.sheet(0).value(0, col);
        assert_eq!(actual, Value::Number(n), "edit {key:?}, column {col}");
        assert_eq!(actual, full.sheet(0).value(0, col), "edit {key:?}, column {col}");
    }
}

#[test]
fn database_formula_criteria_track_shifted_inputs_and_retarget() {
    for warm in [false, true] {
        let mut wb = database_example();
        let sh = wb.sheet_mut(0);
        sh.set(1, 3, num_cell(1.0));
        sh.set(2, 3, num_cell(0.0));
        sh.set(1, 4, f("=C2>0"));
        sh.set(0, 6, f("=DSUM(A1:B3,2,E1:E2)"));
        sh.set(0, 7, f("=DCOUNT(A1:B3,2,E1:E2)"));
        sh.set(0, 8, f("=G1+H1"));
        sh.set(0, 9, database_text("Amount"));
        sh.set(1, 9, database_text(">0"));
        sh.set(0, 10, f("=DSUM(A1:B3,2,J1:J2)"));
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 6), Value::Number(10.0));
        assert_eq!(wb.sheet(0).value(0, 7), Value::Number(1.0));
        let mut deps = if warm {
            deps::Deps::build_after_recalc(&wb)
        } else {
            deps::Deps::build(&wb)
        };
        for flag in [1.0, 0.0, 1.0] {
            wb.sheet_mut(0).set(2, 2, num_cell(flag));
            let expected = if flag == 1.0 { [30.0, 2.0, 32.0] } else { [10.0, 1.0, 11.0] };
            check_database_recalc(&mut wb, &deps, (0, 2, 2), &expected);
            let shifted = deps.edit_closure(&[(0, 2, 2)]);
            assert!(!shifted.contains(&(0, 0, 10)), "ordinary criteria only read their source");
            assert!(!deps.edit_closure(&[(0, 3, 2)]).contains(&(0, 0, 6)));
        }

        // E2 stays TRUE. Only its expression changes, moving the second-row watch C3 -> D3.
        wb.sheet_mut(0).set(1, 4, f("=D2>0"));
        deps.update_cell(&wb, (0, 1, 4));
        check_database_recalc(&mut wb, &deps, (0, 1, 4), &[10.0, 1.0, 11.0]);
        assert!(!deps.edit_closure(&[(0, 2, 2)]).contains(&(0, 0, 6)));
        wb.sheet_mut(0).set(2, 3, num_cell(1.0));
        check_database_recalc(&mut wb, &deps, (0, 2, 3), &[30.0, 2.0, 32.0]);
    }
}

#[test]
fn database_formula_criteria_track_dynamic_database_ranges() {
    for (source, first, second) in [
        ("INDIRECT(F1)", database_text("A1:B3"), database_text("J:K")),
        ("OFFSET(A1,0,F1,3,2)", num_cell(0.0), num_cell(9.0)),
    ] {
        let mut wb = database_example();
        let sh = wb.sheet_mut(0);
        sh.set(1, 4, f("=C2>0"));
        sh.set(0, 5, first);
        sh.set(0, 6, f(&format!("=DSUM({source},2,E1:E2)")));
        sh.set(0, 7, f("=G1+1"));
        sh.set(0, 9, database_text("Dept"));
        sh.set(0, 10, database_text("Amount"));
        sh.set(1, 10, num_cell(50.0));
        sh.set(2, 10, num_cell(60.0));
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 6), Value::Number(10.0), "{source}");
        let deps = deps::Deps::build_after_recalc(&wb);
        assert!(!deps.edit_closure(&[(0, 1, 10), (0, 3, 1)]).contains(&(0, 0, 6)));

        wb.sheet_mut(0).set(1, 1, num_cell(40.0));
        check_database_recalc(&mut wb, &deps, (0, 1, 1), &[40.0, 41.0]);
        wb.sheet_mut(0).set(0, 5, second);
        check_database_recalc(&mut wb, &deps, (0, 0, 5), &[50.0, 51.0]);
        assert!(!deps.edit_closure(&[(0, 1, 1), (0, 3, 11)]).contains(&(0, 0, 6)));
        wb.sheet_mut(0).set(1, 10, num_cell(70.0));
        check_database_recalc(&mut wb, &deps, (0, 1, 10), &[70.0, 71.0]);
        wb.sheet_mut(0).set(2, 2, num_cell(1.0));
        check_database_recalc(&mut wb, &deps, (0, 2, 2), &[130.0, 131.0]);
        // Resolving the entire J:K range must still fold the unused tail.
        let mut calc = Calc::new(&wb);
        assert_eq!(calc.cell_value(0, 0, 6), FValue::Number(130.0));
        assert!((2..=5).contains(&calc.db_criteria_rows), "{source}");
    }
}

#[test]
fn database_formula_criteria_retarget_dynamic_criteria_ranges() {
    for (criteria, first, second) in [
        ("INDIRECT(F1)", database_text("Criteria!E1:E2"), database_text("Criteria!H1:H2")),
        ("OFFSET(Criteria!A1,0,F1,2,1)", num_cell(4.0), num_cell(7.0)),
    ] {
        let mut wb = database_example();
        wb.sheets.push(Sheet::new("Criteria"));
        let sh = wb.sheet_mut(1);
        sh.set(1, 2, num_cell(1.0));
        sh.set(2, 2, num_cell(0.0));
        sh.set(1, 3, num_cell(1.0));
        sh.set(2, 3, num_cell(1.0));
        sh.set(1, 4, f("=C2>0"));
        sh.set(1, 7, f("=C2>0"));
        wb.sheet_mut(0).set(0, 5, first);
        wb.sheet_mut(0).set(0, 6, f(&format!("=DSUM(A1:B3,2,{criteria})")));
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 6), Value::Number(10.0), "{criteria}");
        assert_eq!(wb.sheet(1).value(1, 4), Value::Bool(true));
        let mut deps = deps::Deps::build_after_recalc(&wb);
        assert!(!deps.edit_closure(&[(1, 1, 7), (1, 2, 3)]).contains(&(0, 0, 6)));

        // E2 remains TRUE, but its shifted predicate for the second record now reads D3.
        wb.sheet_mut(1).set(1, 4, f("=D2>0"));
        deps.update_cell(&wb, (1, 1, 4));
        check_database_recalc(&mut wb, &deps, (1, 1, 4), &[30.0]);
        assert_eq!(wb.sheet(1).value(1, 4), Value::Bool(true));
        assert!(!deps.edit_closure(&[(1, 2, 2)]).contains(&(0, 0, 6)));

        wb.sheet_mut(0).set(0, 5, second);
        check_database_recalc(&mut wb, &deps, (0, 0, 5), &[10.0]);
        assert!(!deps.edit_closure(&[(1, 1, 4), (1, 2, 3), (0, 2, 2)]).contains(&(0, 0, 6)));
        wb.sheet_mut(1).set(2, 2, num_cell(1.0));
        check_database_recalc(&mut wb, &deps, (1, 2, 2), &[30.0]);
    }
}

#[test]
fn database_formula_criteria_watch_mixed_cross_sheet_ranges() {
    let mut wb = database_example();
    wb.sheets.push(Sheet::new("Criteria"));
    wb.sheets.push(Sheet::new("Flags"));
    wb.sheet_mut(2).set(1, 2, num_cell(1.0));
    wb.sheet_mut(2).set(2, 2, num_cell(0.0));
    wb.sheet_mut(1).set(1, 3, num_cell(1.0));
    wb.sheet_mut(1).set(1, 4, f("=AND(ROW()>0,SUM(Flags!$C$2:$C2)>$D$2)"));
    wb.sheet_mut(0).set(0, 6, f("=DSUM(A1:B3,2,Criteria!E1:E2)"));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheet(0).value(0, 6), Value::Number(0.0));
    let deps = deps::Deps::build_after_recalc(&wb);
    for outside in [(0, 2, 2), (1, 2, 3), (2, 3, 2)] {
        assert!(!deps.edit_closure(&[outside]).contains(&(0, 0, 6)), "{outside:?}");
    }
    wb.sheet_mut(2).set(2, 2, num_cell(1.0));
    check_database_recalc(&mut wb, &deps, (2, 2, 2), &[20.0]);
    wb.sheet_mut(1).set(1, 3, num_cell(0.0));
    check_database_recalc(&mut wb, &deps, (1, 1, 3), &[30.0]);
}

#[test]
fn database_formula_criteria_cover_sparse_tail_and_dynamic_targets() {
    let mut wb = database_example();
    wb.sheet_mut(0).set(1, 4, f("=C2>0"));
    wb.sheet_mut(0).set(0, 6, f("=DCOUNT(A:B,,E1:E2)"));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheet(0).value(0, 6), Value::Number(1.0));
    let watches = wb.sheet(0).shared_lookup.get_recalc_dynamic_watches(&wb).unwrap();
    assert_eq!(
        watches[&(0, 0, 6)].as_slice(),
        &[deps::CompactRect { sheet: 0, r1: 1, c1: 2, r2: 1_048_575, c2: 2 }]
    );
    let deps = deps::Deps::build_after_recalc(&wb);
    wb.sheet_mut(0).set(9_999, 2, num_cell(1.0));
    check_database_recalc(&mut wb, &deps, (0, 9_999, 2), &[2.0]);

    let mut wb = database_example();
    let sh = wb.sheet_mut(0);
    sh.set(1, 3, database_text("C2"));
    sh.set(2, 3, database_text("C3"));
    sh.set(1, 4, f("=INDIRECT(D2)>0"));
    sh.set(0, 6, f("=DSUM(A1:B3,2,E1:E2)"));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheet(0).value(0, 6), Value::Number(10.0));
    let deps = deps::Deps::build_after_recalc(&wb);
    assert!(!deps.edit_closure(&[(0, 2, 2)]).contains(&(0, 1, 4)));
    wb.sheet_mut(0).set(2, 2, num_cell(1.0));
    check_database_recalc(&mut wb, &deps, (0, 2, 2), &[30.0]);
}

#[test]
fn database_sumif_criteria_fold_sparse_tails_and_isolate_watches() {
    for name in ["SUMIF", "AVERAGEIF"] {
        let mut wb = database_example();
        wb.sheets.push(Sheet::new("Unrelated"));
        wb.sheet_mut(1).set(99_999, 0, num_cell(1.0));
        let sh = wb.sheet_mut(0);
        sh.set(1, 3, num_cell(10.0));
        sh.set(2, 3, num_cell(20.0));
        sh.set(1, 4, f(&format!("={name}(C2:C2,\">0\",D2:D2)>0")));
        sh.set(0, 6, f("=DCOUNT(A:B,,E1:E2)"));

        let recorder = deps::DynamicWatchRecorder::default();
        {
            let mut calc = Calc::new(&wb);
            calc.deps_watch = Some(deps::DynamicWatchTarget::Recorder(&recorder));
            assert_eq!(calc.cell_value(0, 0, 6), FValue::Number(1.0), "{name}");
            assert!((2..=5).contains(&calc.db_criteria_rows), "{name}: {}", calc.db_criteria_rows);
        }
        let watches = recorder.into_inner();
        assert!(!watches.contains_key(&(0, 1, 4)), "shifted targets belong to G1");
        assert_eq!(
            watches[&(0, 0, 6)].as_slice(),
            &[
                deps::CompactRect { sheet: 0, r1: 1, c1: 2, r2: 1_048_575, c2: 2 },
                deps::CompactRect { sheet: 0, r1: 1, c1: 3, r2: 1_048_575, c2: 3 },
            ]
        );
        recalc_all_force(&mut wb);
        let deps = deps::Deps::build_after_recalc(&wb);
        assert!(!deps.edit_closure(&[(1, 0, 23), (0, 2, 5)]).contains(&(0, 0, 6)));
        wb.sheet_mut(0).set(2, 2, num_cell(1.0));
        check_database_recalc(&mut wb, &deps, (0, 2, 2), &[2.0]);
        wb.sheet_mut(0).set(2, 3, num_cell(0.0));
        check_database_recalc(&mut wb, &deps, (0, 2, 3), &[1.0]);
    }
}

#[test]
fn database_sumif_criteria_watch_projected_amounts_across_sheets() {
    for name in ["SUMIF", "AVERAGEIF"] {
        for (range, anchor, row, col, expected) in [
            ("C2:C3", "D2", 3, 3, 20.0),
            ("C2:D3", "F2", 3, 6, 20.0),
            ("$C$2:$C2", "$D$2", 2, 3, 20.0),
            ("C2:$C$3", "$D$2", 2, 3, 10.0),
            ("C2:C2", "D2:D6", 2, 3, 20.0),
        ] {
            let mut wb = database_example();
            for sheet in ["Criteria", "Flags", "Amounts"] {
                wb.sheets.push(Sheet::new(sheet));
            }
            for r in 1..=3 {
                wb.sheet_mut(2).set(r, 2, num_cell(1.0));
                wb.sheet_mut(2).set(r, 3, num_cell(1.0));
            }
            let formula = format!("={name}(Flags!{range},\">0\",Amounts!{anchor})>0");
            wb.sheet_mut(1).set(1, 4, f(&formula));
            wb.sheet_mut(0).set(0, 6, f("=DSUM(A1:B3,2,Criteria!E1:E2)"));
            recalc_all_force(&mut wb);
            assert_eq!(wb.sheet(0).value(0, 6), Value::Number(0.0), "{formula}");
            let deps = deps::Deps::build_after_recalc(&wb);
            for outside in [(0, row, col), (1, row, col), (3, row + 1, col), (3, row, col + 1)] {
                assert!(!deps.edit_closure(&[outside]).contains(&(0, 0, 6)), "{formula}: {outside:?}");
            }
            wb.sheet_mut(3).set(row, col, num_cell(5.0));
            check_database_recalc(&mut wb, &deps, (3, row, col), &[expected]);
            wb.sheet_mut(3).set(row, col, num_cell(0.0));
            check_database_recalc(&mut wb, &deps, (3, row, col), &[0.0]);
        }
    }
}

#[test]
fn database_sumif_criteria_keep_dynamic_anchors_conservative() {
    for name in ["SUMIF", "AVERAGEIF"] {
        let mut wb = database_example();
        let sh = wb.sheet_mut(0);
        sh.set(1, 3, num_cell(10.0));
        sh.set(0, 7, num_cell(0.0));
        sh.set(1, 4, f(&format!("={name}($C$2:$C$2,\">0\",OFFSET(D2,$H$1,0))>0")));
        sh.set(0, 6, f("=DCOUNT(A1:B1025,,E1:E2)"));
        {
            let mut calc = Calc::new(&wb);
            assert_eq!(calc.cell_value(0, 0, 6), FValue::Number(1.0), "{name}");
            assert_eq!(calc.db_criteria_rows, 1024);
        }
        recalc_all_force(&mut wb);
        let deps = deps::Deps::build_after_recalc(&wb);
        assert!(!deps.edit_closure(&[(0, 1024, 3)]).contains(&(0, 1, 4)));
        wb.sheet_mut(0).set(1024, 3, num_cell(20.0));
        check_database_recalc(&mut wb, &deps, (0, 1024, 3), &[2.0]);
    }
}

fn check_database_aggregate(
    name: &str,
    amounts: [Value; 2],
    criteria: (&str, &str, &str),
    expected: Value,
) {
    let mut wb = database_example();
    let sh = wb.sheet_mut(0);
    for (row, value) in (1u32..).zip(amounts) {
        sh.set(row, 1, Cell { value, formula: None });
    }
    let (header, condition, formula) = criteria;
    sh.set(0, 3, database_text(header));
    sh.set(1, 3, database_text(condition));
    sh.set(1, 4, f(formula));
    sh.set(0, 6, f(&format!("={name}(A1:B3,2,D1:D2)")));
    sh.set(0, 7, f(&format!("={name}(A1:B3,2,E1:E2)")));
    recalc_all_force(&mut wb);
    for col in [6, 7] {
        assert_eq!(wb.sheet(0).value(0, col), expected, "{name}, {criteria:?}, column {col}");
    }
}

#[test]
fn database_product_distinguishes_overflow_empty_and_zero() {
    use Value::{Empty, Error, Number};
    let positive = ("Amount", ">0", "=B2>0");
    let all = ("Dept", "<>", "=A2<>\"\"");
    check_database_aggregate(
        "DPRODUCT",
        [Number(1e200), Number(1e200)],
        positive,
        Error(ErrKind::Num),
    );
    check_database_aggregate("DPRODUCT", [Number(0.0), Number(5.0)], all, Number(0.0));
    check_database_aggregate("DPRODUCT", [Number(-1.0), Number(-2.0)], positive, Number(0.0));
    check_database_aggregate("DPRODUCT", [Empty, Empty], all, Number(0.0));
    check_database_aggregate("DPRODUCT", [Number(-2.0), Number(5.0)], all, Number(-10.0));
    check_database_aggregate("DPRODUCT", [Number(0.0), Error(ErrKind::Div0)], all, Error(ErrKind::Div0));
}

#[test]
fn database_extrema_agree_on_empty_numeric_and_error_fields() {
    use Value::{Empty, Error, Number};
    let none = ("Amount", ">100", "=B2>100");
    let all = ("Dept", "<>", "=A2<>\"\"");
    for (name, n) in [("DMIN", -20.0), ("DMAX", -10.0)] {
        check_database_aggregate(name, [Number(10.0), Number(20.0)], none, Number(0.0));
        check_database_aggregate(name, [Empty, Empty], all, Number(0.0));
        check_database_aggregate(name, [Value::text("none"), Empty], all, Number(0.0));
        check_database_aggregate(name, [Number(-10.0), Number(-20.0)], all, Number(n));
        check_database_aggregate(name, [Number(5.0), Error(ErrKind::Div0)], all, Error(ErrKind::Div0));
    }
}
