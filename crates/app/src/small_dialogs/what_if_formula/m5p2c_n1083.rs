#![cfg(test)]
use super::*;
use crate::test_env::FixtureSheets as _;

#[test]
fn m5p2c_1083_watch_caps_after_global_row_major_order() {
    let _env = crate::test_env::TestEnv::new("watch-order");
    for rows in [50u32, 128, 256, 257] {
        let mut wb = sheetcore::Workbook::new_blank();
        for r in 0..rows {
            for c in 0..10 {
                wb.fixture_sheet_mut(0).set(
                    r,
                    c,
                    sheetcore::Cell {
                        value: Value::Number(1.),
                        formula: Some("=1".into()),
                    },
                );
            }
        }
        let (got, cut) = collect_watch_window_rows(wb.sheet(0), &wb.styles, wb.date_system);
        assert_eq!(cut, rows > 50);
        assert_eq!(got.len(), 500);
        for (i, (r, c, ..)) in got.iter().enumerate() {
            assert_eq!(
                (*r, *c),
                ((i / 10) as u32, (i % 10) as u32),
                "rows={rows} i={i}"
            );
        }
    }
}
