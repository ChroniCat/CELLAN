#![cfg(test)]

use super::*;
use crate::{
    Cell, Workbook,
    formula::{self, ErrKind as E, FValue},
    xlsx,
};

#[test]
fn m5p2d_139_error_badges_scan_and_marks_cover_all_typed_errors_and_reopen() {
    let stop = std::sync::atomic::AtomicBool::new(false);
    let check = |w: &Workbook, expected: &[E]| {
        let marked = mark_positions(w, 0, false, true, &stop);
        let plain = scan(w.sheet(0));
        let full = scan_wb(w, 0);
        for (i, &err) in expected.iter().enumerate() {
            let r = i as u32;
            assert_eq!(w.sheet(0).value(r, 2), Value::Error(err));
            let hit = issue_at(w, 0, r, 2).unwrap_or_else(|| panic!("missing {err}"));
            assert_eq!(hit.error_text(), err.text());
            assert!(!hit.detail().is_empty());
            for x in [&plain, &full] {
                assert!(
                    x.iter()
                        .any(|m| m.row == r && m.col == 2 && m.kind == hit && m.text == err.text())
                );
            }
            assert!(marked.contains(&(r, 2)));
            assert!(issue_at_with_rules(w, 0, r, 2, ErrorCheckRules::NONE).is_none());
        }
        assert!(mark_positions(w, 0, false, false, &stop).is_empty());
    };
    let mut w = Workbook::new_blank();
    let all = [
        E::Null,
        E::Div0,
        E::Value,
        E::Ref,
        E::Name,
        E::Num,
        E::Na,
        E::Circular,
        E::Spill,
        E::Calc,
        E::Field,
    ];
    for (i, &e) in all.iter().enumerate() {
        w.sheet_mut(0).set(
            i as u32,
            2,
            Cell {
                value: Value::Error(e),
                formula: None,
            },
        );
    }
    check(&w, &all);
    let mut w = Workbook::new_blank();
    for (i, f) in [
        "=FILTER(A1:A4,A1:A4<0)",
        "=#FIELD!",
        "=1/0",
        "=NA()",
        "=SEQUENCE(2)",
        "=1",
    ]
    .iter()
    .enumerate()
    {
        formula::set_formula(w.sheet_mut(0), i as u32, 2, f, FValue::Empty);
    }
    let expected = [E::Calc, E::Field, E::Div0, E::Na, E::Spill];
    formula::recalc_all_force(&mut w);
    check(&w, &expected);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("diagnostics.xlsx");
    xlsx::save_atomic(&file, &w).unwrap();
    let mut reopened = xlsx::load(&file).unwrap();
    check(&reopened, &expected);
    formula::recalc_all_force(&mut reopened);
    check(&reopened, &expected);
}
