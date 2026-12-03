//! Synthetic travel expenses in integer cents. Run with `--rows 10000` (default).
use sheetcore::{Cell, Value, Workbook, formula, xlsx};
use std::time::Instant;

#[cfg(windows)]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const DEPARTMENTS: usize = 12;
const CORRECTION: u64 = 125;
type Totals = [u64; DEPARTMENTS];

fn amount(row: u32) -> u64 {
    500 + (u64::from(row) * 7919) % 99_500
}

fn number(n: u64) -> Cell {
    Cell {
        value: Value::Number(n as f64),
        formula: None,
    }
}

fn expenses(rows: u32) -> (Workbook, Totals) {
    let mut wb = Workbook::new_blank();
    let sheet = &mut wb.sheets[0];
    let mut totals = [0; DEPARTMENTS];
    // A:C = department, approval flag and amount. Every fifth claim is pending.
    for r in 0..rows {
        let dept = r as usize % DEPARTMENTS;
        let approved = r % 5 != 4;
        let cents = amount(r);
        sheet.set(r, 0, number(dept as u64 + 1));
        sheet.set(r, 1, number(u64::from(approved)));
        sheet.set(r, 2, number(cents));
        if approved {
            totals[dept] += cents;
        }
    }
    for dept in 1..=DEPARTMENTS {
        let expr = format!("=SUMIFS(C1:C{rows},A1:A{rows},{dept},B1:B{rows},1)");
        sheet.set(
            dept as u32 - 1,
            4,
            Cell {
                value: Value::Empty,
                formula: Some(expr.into()),
            },
        );
    }
    (wb, totals)
}

fn verify(wb: &Workbook, totals: &Totals) {
    for (dept, &cents) in totals.iter().enumerate() {
        let row = dept as u32;
        assert!(
            wb.sheets[0].formula_of(row, 4).is_some(),
            "missing SUMIFS in E{}",
            row + 1
        );
        assert_eq!(
            wb.sheets[0].value(row, 4),
            Value::Number(cents as f64),
            "department {}",
            row + 1
        );
    }
}

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let rows: u32 = match args.as_slice() {
        [] => 10_000,
        [flag, count] if flag == "--rows" => count.parse().expect("invalid row count"),
        _ => panic!("usage: finance_bench [--rows N]"),
    };
    assert!(
        (1..=1_048_576).contains(&rows),
        "rows must fit an Excel sheet"
    );
    let (mut wb, mut totals) = expenses(rows);
    let start = Instant::now();
    formula::recalc_all_force(&mut wb);
    let full_recalc_ms = elapsed_ms(start);
    verify(&wb, &totals);

    let deps = formula::deps::Deps::build(&wb);
    let start = Instant::now();
    wb.sheets[0].set(0, 2, number(amount(0) + CORRECTION));
    let edit_formulas = formula::recalc_dirty(&mut wb, &deps, &[(0, 0, 2)]);
    let edit_recalc_ms = elapsed_ms(start);
    totals[0] += CORRECTION;
    verify(&wb, &totals);

    let dir = std::env::var_os("TEMP")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let scratch = tempfile::tempdir_in(dir).expect("create temporary expenses directory");
    let path = scratch.path().join("expenses.xlsx");
    let start = Instant::now();
    xlsx::save(&path, &wb).expect("save expenses");
    let save_ms = elapsed_ms(start);
    let start = Instant::now();
    let mut reopened = xlsx::load(&path).expect("reopen expenses");
    let open_ms = elapsed_ms(start);

    // Check saved caches and every source value before independently recomputing.
    verify(&reopened, &totals);
    for row in 0..rows {
        for col in 0..3 {
            assert_eq!(
                reopened.sheets[0].value(row, col),
                wb.sheets[0].value(row, col),
                "row {row} column {col}"
            );
        }
    }
    formula::recalc_all_force(&mut reopened);
    verify(&reopened, &totals);
    drop(reopened);
    scratch
        .close()
        .expect("remove temporary expenses directory");

    println!(
        "PERF_WAVE_JSON: {}",
        serde_json::json!({
            "bench": "finance_expenses",
            "metrics": {
                "rows": rows, "full_recalc_ms": full_recalc_ms, "edit_recalc_ms": edit_recalc_ms,
                "save_ms": save_ms, "open_ms": open_ms, "edit_formulas": edit_formulas,
                "total_cents": totals.iter().sum::<u64>(),
            }
        })
    );
}
