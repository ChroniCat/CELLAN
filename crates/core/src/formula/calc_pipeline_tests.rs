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
