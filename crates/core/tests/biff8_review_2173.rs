//! `.xls` regressions found when the 2.17.3 save fixes were reviewed again: ranges written
//! backwards must neither block a save nor come back as another range.
use sheetcore::{Cell, Value, Workbook};
use std::path::Path;

fn formula(f: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(f.into()) }
}

fn saved(path: &Path, wb: &Workbook) -> Workbook {
    sheetcore::xlsx::save_atomic(path, wb).unwrap_or_else(|e| panic!("{e:#}"));
    sheetcore::xlsx::load(path).unwrap()
}

fn native_copy(dir: &Path) -> std::path::PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/qa01/formats/features.xls");
    let path = dir.join("native.xls");
    std::fs::copy(source, &path).unwrap();
    path
}

fn formula_at(wb: &Workbook, row: u32, col: u32) -> String {
    wb.sheets[0].formula_of(row, col).unwrap_or_default().trim_start_matches('=').to_string()
}

#[test]
fn reversed_ranges_save_in_opened_and_new_xls_files() {
    let dir = tempfile::tempdir().unwrap();
    for (typed, stored) in [
        ("SUM(A10:A2)", "SUM(A2:A10)"),
        ("SUM(B$5:$A1)", "SUM($A1:B$5)"),
        ("SUM(C3:A1)", "SUM(A1:C3)"),
        ("SUM(A2:A10)", "SUM(A2:A10)"),
    ] {
        let path = native_copy(dir.path());
        let mut wb = sheetcore::xlsx::load(&path).unwrap();
        wb.sheets[0].set(60, 20, formula(typed));
        wb.dirty = true;
        assert_eq!(formula_at(&saved(&path, &wb), 60, 20), stored, "{typed} in an opened file");

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(60, 20, formula(typed));
        assert_eq!(formula_at(&saved(&dir.path().join("new.xls"), &wb), 60, 20), stored, "{typed} in a new file");
    }
}

#[test]
fn filled_down_ranges_that_turn_over_stay_correct() {
    let dir = tempfile::tempdir().unwrap();
    // Row 5 is fixed: the moving end starts above it and passes it on the way down.
    let fill = |wb: &mut Workbook| {
        for row in 0..12u32 {
            wb.sheets[0].set(row, 30, formula(&format!("SUM(A$5:A{})", row + 1)));
            wb.sheets[0].set(row, 31, formula(&format!("SUM(A{}:A$5)", row + 1)));
        }
    };
    let check = |wb: &Workbook, case: &str| {
        for row in 0..12u32 {
            let want = if row + 1 < 5 { format!("SUM(A{}:A$5)", row + 1) } else { format!("SUM(A$5:A{})", row + 1) };
            for col in [30, 31] {
                let got = formula_at(wb, row, col);
                // Row 5 itself is one cell either way round.
                let same = got == want || (row + 1 == 5 && got == "SUM(A5:A$5)");
                assert!(same, "{case}, row {}, column {col}: {got} instead of {want}", row + 1);
            }
        }
    };
    let path = native_copy(dir.path());
    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    fill(&mut wb);
    wb.dirty = true;
    check(&saved(&path, &wb), "opened file");
    let mut wb = Workbook::new_blank();
    fill(&mut wb);
    check(&saved(&dir.path().join("new.xls"), &wb), "new file");
}
