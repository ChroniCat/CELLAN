#![cfg(test)]

use super::normalize_formula_input;
use crate::{
    Cell, Value, Workbook,
    formula::{self, FValue},
    model::Sheet,
    xlsx,
};

#[test]
fn m5p2d_68_signed_formula_ignores_parentheses_inside_quoted_sheet_names() {
    assert_eq!(
        normalize_formula_input("+SUM(1,2").as_deref(),
        Some("=SUM(1,2)")
    );
    assert_eq!(
        normalize_formula_input("=LEN(\"(\")").as_deref(),
        Some("=LEN(\"(\")")
    );
    assert!(normalize_formula_input("-12.5%").is_none());
    let dir = tempfile::tempdir().unwrap();
    for (i, name) in ["Sales (Q1", "O'Brien (Q1"].into_iter().enumerate() {
        let mut w = Workbook::new_blank();
        w.sheets.push(Sheet::new(name));
        w.sheet_mut(1).set(
            0,
            0,
            Cell {
                value: Value::Number(90.),
                formula: None,
            },
        );
        let addr = format!("'{}'!A1", name.replace('\'', "''"));
        for (r, sign) in ["=", "+", "-"].into_iter().enumerate() {
            let fx = normalize_formula_input(&format!("{sign}{addr}")).unwrap();
            assert_eq!(
                fx,
                format!("={}{}", if sign == "-" { "-" } else { "" }, addr)
            );
            formula::set_formula(w.sheet_mut(0), r as u32, 0, &fx, FValue::Empty);
        }
        assert_eq!(
            normalize_formula_input(&format!("+SUM({addr}")).unwrap(),
            format!("=SUM({addr})")
        );
        let verify = |w: &mut Workbook| {
            formula::recalc_all_force(w);
            for (r, x) in [90., 90., -90.].into_iter().enumerate() {
                assert_eq!(w.sheet(0).value(r as u32, 0), Value::Number(x));
            }
        };
        verify(&mut w);
        let f = dir.path().join(format!("signed-{i}.xlsx"));
        xlsx::save_atomic(&f, &w).unwrap();
        verify(&mut xlsx::load(&f).unwrap());
    }
}
