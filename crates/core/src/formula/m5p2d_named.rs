#![cfg(test)]

use crate::{
    Cell, Value, Workbook,
    formula::{self, FValue},
    xlsx,
};

#[test]
fn m5p2d_101_named_lambda_binds_refs_omissions_and_caller_scope_before_reopen() {
    let mut w = Workbook::new_blank();
    for r in 0..4 {
        w.sheet_mut(0).set(
            r,
            0,
            Cell {
                value: Value::Number(13.),
                formula: None,
            },
        );
    }
    w.sheets.push(crate::Sheet::new("Local"));
    w.sheet_mut(1).set(
        1,
        0,
        Cell {
            value: Value::Number(100.),
            formula: None,
        },
    );
    for (name, scope, body) in [
        ("CallerValue", Some(1), "LAMBDA(x,OFFSET(x,1,0)+A2)"),
        ("ReturnAddr", None, "LAMBDA(x,x)"),
        ("CheckAddr", None, "LAMBDA(x,ISREF(x))"),
        ("RowCalc", None, "LAMBDA(x,ROW(x))"),
        ("CheckColumn", None, "LAMBDA(x,COLUMN(x))"),
        ("LocalAddr", Some(0), "LAMBDA(x,ISREF(x))"),
        ("MissArg", None, "LAMBDA(x,y,ISOMITTED(y))"),
        ("NextValue", None, "LAMBDA(x,OFFSET(x,1,0))"),
        (
            "WalkUp",
            None,
            "LAMBDA(x,IF(ROW(x)=1,ROW(x),WalkUp(OFFSET(x,-1,0))))",
        ),
    ] {
        w.names.push((name.into(), scope, body.into()));
    }
    let cases = [
        ("=LAMBDA(x,ISREF(x))(A1)", Value::Bool(true)),
        ("=CheckAddr(A1)", Value::Bool(true)),
        ("=CheckAddr(A1+0)", Value::Bool(false)),
        ("=RowCalc(A4)", Value::Number(4.)),
        ("=CheckColumn(C3)", Value::Number(3.)),
        ("=LocalAddr(A1)", Value::Bool(true)),
        ("=MissArg(4,)", Value::Bool(true)),
        ("=MissArg(4,A7)", Value::Bool(false)),
        ("=NextValue(A3)", Value::Number(13.)),
        ("=CheckAddr(INDEX(A1:A4,3))", Value::Bool(true)),
        ("=WalkUp(A4)", Value::Number(1.)),
        ("=Local!CallerValue(A1)", Value::Number(113.)),
        ("=ISREF(ReturnAddr(A1))", Value::Bool(true)),
        ("=ISREF(ReturnAddr(A1+0))", Value::Bool(false)),
        ("=ISREF(LAMBDA(x,x)(A1))", Value::Bool(true)),
        ("=ROW(ReturnAddr(A4))", Value::Number(4.)),
        (
            "=LET(CheckAddr,LAMBDA(x,99),CheckAddr(A1))",
            Value::Number(99.),
        ),
    ];
    for (i, (f, _)) in cases.iter().enumerate() {
        formula::set_formula(w.sheet_mut(0), i as u32, 5, f, FValue::Empty);
    }
    let check = |w: &mut Workbook| {
        formula::recalc_all_force(w);
        for (i, (f, v)) in cases.iter().enumerate() {
            assert_eq!(&w.sheet(0).value(i as u32, 5), v, "{f}");
        }
    };
    check(&mut w);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("named.xlsx");
    xlsx::save_atomic(&file, &w).unwrap();
    let mut reopened = xlsx::load(&file).unwrap();
    check(&mut reopened);
}
