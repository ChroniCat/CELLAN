#![cfg(test)]
use super::*;

#[test]
fn m5p2d_242_xlsb_existing_cell_explicit_xf_zero_beats_column() {
    let d = tempfile::tempdir().unwrap();
    for xf in [10, 0] {
        let p = d.path().join(format!("cell{xf}.xlsb"));
        package(&p, xf, false, false, false);
        let mut wb = xlsx::load(&p).unwrap();
        let saved = d.path().join(format!("copy{xf}.xlsx"));
        for round in 0..2 {
            if xf == 10 {
                assert_eq!(wb.display_cell(0, 0, 0), "25.00%");
                assert_eq!(wb.display_cell(0, 0, 0), wb.display_cell(0, 0, 2));
            } else {
                assert_eq!(wb.display_cell(0, 0, 1), "2");
                assert_eq!(wb.display_cell(0, 0, 1), wb.display_cell(0, 1, 1));
            }
            assert_eq!(wb.sheet(0).value(0, 1), Value::Number(2.));
            if round == 0 {
                xlsx::save_atomic(&saved, &wb).unwrap();
                wb = xlsx::load(&saved).unwrap();
            }
        }
    }
}
