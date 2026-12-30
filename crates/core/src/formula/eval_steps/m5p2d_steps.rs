#![cfg(test)]

use super::FormulaEvaluator;
use crate::{Cell, Value, Workbook};

fn finish(w: &Workbook, formula: &str) -> String {
    let mut ev = FormulaEvaluator::new(w, 0, 0, 2, formula);
    for _ in 0..24 {
        let step = ev.current(w);
        assert!(
            step.expr.len() < 1024,
            "preview for {formula} must be bounded"
        );
        if step.done {
            return step.expr;
        }
        assert!(ev.step(w), "{formula}");
    }
    panic!("no completion: {formula}");
}

#[test]
fn m5p2d_157_truncated_step_previews_never_become_array_operands() {
    let w = Workbook::new_blank();
    for n in [100000u64, 100001] {
        for (fx, expected) in [
            (format!("=SUM(SEQUENCE({n}))"), n * (n + 1) / 2),
            (format!("=MAX(SEQUENCE({n}))"), n),
            (format!("=ROWS(SEQUENCE({n}))"), n),
            (format!("=INDEX(SEQUENCE({n}),99999)"), 99999),
            (format!("=INDEX(SEQUENCE({n}),{n})+1"), n + 1),
            (
                format!("=LET(x,SEQUENCE({n}),SUM(x)+1)"),
                n * (n + 1) / 2 + 1,
            ),
        ] {
            assert_eq!(finish(&w, &fx), expected.to_string(), "{fx}");
        }
        assert!(finish(&w, &format!("=SEQUENCE({n})")).contains(&format!("{n}×1")));
    }
}

#[test]
fn m5p2d_160_reference_consumers_and_lambda_arguments_survive_stepping() {
    let mut w = Workbook::new_blank();
    w.sheet_mut(0).set(
        0,
        0,
        Cell {
            formula: None,
            value: Value::Number(7.),
        },
    );
    w.sheet_mut(0).set(
        0,
        1,
        Cell {
            formula: Some("=7+1".into()),
            value: Value::Number(8.),
        },
    );
    w.names
        .push(("TestAddr".into(), None, "LAMBDA(x,ISREF(x))".into()));
    for (fx, expected) in [
        ("=ISREF(A1)", "TRUE"),
        ("=ISREF(INDEX(A1:A2,1))", "TRUE"),
        ("=LAMBDA(x,ISREF(x))(A1)", "TRUE"),
        ("=LAMBDA(x,ROW(x))(A1)", "1"),
        ("=LAMBDA(x,ISREF(x))(A1+0)", "FALSE"),
        ("=TestAddr(A1)", "TRUE"),
        ("=ISFORMULA(INDIRECT(\"B1\"))", "TRUE"),
        ("=FORMULATEXT(INDIRECT(\"B1\"))", "\"=7+1\""),
        ("=SUM(INDEX(A1:A2,1))", "7"),
    ] {
        assert_eq!(finish(&w, fx), expected, "{fx}");
    }
}
