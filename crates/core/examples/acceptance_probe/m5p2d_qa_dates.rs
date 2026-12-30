#![cfg(test)]

use super::*;
use sheetcore::{Cell, sort_filter::Filter};

#[test]
fn numeric_date_labels_are_checked_against_their_own_serial() {
    let mut wb = Workbook::new_blank();
    for (col, fmt) in ["yyyy", "dd", "yyyy-mm-dd"].into_iter().enumerate() {
        let col = col as u32;
        let sid = wb.styles.derive_format(0, fmt).unwrap();
        wb.sheets[0].set(
            0,
            col,
            Cell {
                value: Value::Text(fmt.into()),
                formula: None,
            },
        );
        for r in 1..=10 {
            wb.sheets[0].set(
                r,
                col,
                Cell {
                    value: Value::Number(45657. + r as f64),
                    formula: None,
                },
            );
            wb.sheets[0].set_style(r, col, sid);
        }
    }
    wb.sheets[0].filter = Some(Filter::new(0, 0, 10, 2));
    let checks = check_autofilter_dates(&wb);
    assert_eq!(checks.len(), 3);
    for (c, expected) in checks.iter().zip(["2025", "01", "2025-01-01"]) {
        assert_eq!(c.raw_value, "45658");
        assert_eq!(c.formatted_display, expected);
        assert!(c.ok, "{expected}");
    }
}

#[test]
fn raw_serial_is_rejected_even_when_the_label_has_decimal_padding() {
    assert!(raw_date_leaked(45658.0, "45658.0", Some("2025")));
    assert!(raw_date_leaked(45658.0, "45658", None));
    assert!(!raw_date_leaked(1.0, "01", Some("01")));
    assert!(!raw_date_leaked(45658.0, "2025", None));
}
