use sheetcore::formula::{self, ErrKind, FValue};
use sheetcore::{Cell, Value, Workbook};

fn cell(value: Value) -> Cell {
    Cell {
        value,
        formula: None,
    }
}

fn sum(wb: &Workbook, expr: &str) -> f64 {
    match formula::eval_formula(wb, 0, expr) {
        FValue::Number(n) => n,
        other => panic!("{expr}: expected a number, got {other:?}"),
    }
}

#[test]
fn cancellation_applies_only_to_the_last_numeric_addition() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for (row, value) in [0.1, 0.2, -0.3, 0.0].into_iter().enumerate() {
        sh.set(row as u32, 0, cell(Value::Number(value)));
    }
    let residual = (0.1_f64 + 0.2) - 0.3;
    for expr in [
        "=SUM(0.1,0.2,-0.3)",
        "=SUM(A1:A3)",
        "=AVERAGE(A1:A3)",
        "=0.1+0.2-0.3",
    ] {
        assert_eq!(sum(&wb, expr), 0.0, "{expr}");
    }
    for expr in [
        "=SUM(A1:A4)",
        "=SUM(0.1,0.2,-0.3,0)",
        "=ABS(0.1+0.2-0.3)",
        "=(0.1+0.2-0.3)",
    ] {
        assert_eq!(sum(&wb, expr), residual, "{expr}");
    }
    for expr in ["=IF(0.1+0.2-0.3>0,1,0)", "=0.1+0.2-0.3>0", "=0<0.1+0.2-0.3"] {
        let v = formula::eval_formula(&wb, 0, expr);
        assert!(
            v == FValue::Number(1.0) || v == FValue::Bool(true),
            "{expr}: {v:?}"
        );
    }
    assert_eq!(sum(&wb, "=SUM(0.1,0.2,-0.3,)"), residual);
    assert_eq!(sum(&wb, "=AVERAGE(0.1,0.2,-0.3,)"), residual / 4.0);
    assert_eq!(sum(&wb, "=AVERAGEA(0.1,0.2,-0.3)"), 0.0);
    assert_eq!(sum(&wb, "=SUBTOTAL(9,A1:A3)"), 0.0);
    assert_eq!(sum(&wb, "=AGGREGATE(9,4,A1:A3)"), 0.0);
    assert_eq!(sum(&wb, "=SUMPRODUCT(A1:A3)"), residual);
    assert_eq!(sum(&wb, "=SUM(1,-(1+7*2^-52))"), 0.0);
    assert_eq!(sum(&wb, "=SUM(1,-(1+8*2^-52))"), -8.0 * f64::EPSILON);

    // Exercise dense streaming and the expandable prefix cache, including a trailing numeric zero.
    for r in 0..67 {
        wb.sheet_mut(0).set(r, 1, cell(Value::Number(0.0)));
    }
    for (r, n) in [(63, 0.1), (64, 0.2), (65, -0.3)] {
        wb.sheet_mut(0).set(r, 1, cell(Value::Number(n)));
    }
    for (r, expr) in [
        "=SUM(B1:B66)",
        "=SUM(B1:B67)",
        "=SUM($B$1:B66)",
        "=SUM($B$1:B67)",
    ]
    .into_iter()
    .enumerate()
    {
        wb.sheet_mut(0).set(
            r as u32,
            3,
            Cell {
                value: Value::Empty,
                formula: Some(expr.into()),
            },
        );
    }
    formula::recalc_all_force(&mut wb);
    for (r, n) in [(0, 0.0), (1, residual), (2, 0.0), (3, residual)] {
        assert_eq!(wb.sheet(0).value(r, 3), Value::Number(n));
    }
}

#[test]
fn rectangle_sums_follow_row_order_independently_of_range_size() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for (row, col, n) in [
        (0, 0, 1e16),
        (0, 1, -1e16),
        (1, 0, 1.0),
        (1, 1, 1.0),
        (99, 0, 0.0),
    ] {
        sh.set(row, col, cell(Value::Number(n)));
    }
    for expr in ["=SUM(A1:B2)", "=SUM(A1:B100)", "=SUM(A1:B100,1)-1"] {
        assert_eq!(sum(&wb, expr), 2.0, "{expr}");
    }
}

#[test]
fn aggregate_arguments_preserve_reference_identity_and_literal_fallbacks() {
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0)
        .set(0, 0, cell(Value::Text("1,234.56".into())));
    wb.sheet_mut(0).set(1, 0, cell(Value::Text("FALSE".into())));
    wb.sheet_mut(0).set(0, 1, cell(Value::Number(42.0)));
    wb.names
        .push(("NamedChoice".into(), None, "=IF(TRUE,Sheet1!$A$1,0)".into()));
    wb.names.push((
        "LiteralChoice".into(),
        None,
        "=IF(FALSE,Sheet1!$A$1,\"12\")".into(),
    ));
    wb.sheet_mut(0).set(99, 2, cell(Value::Number(100.0)));
    for expr in [
        "=SUM(@A1)",
        "=SUM(IF(TRUE,@A1,0))",
        "=SUM(NamedChoice)",
        "=SUM(INDEX(A1:A2,1))",
        "=SUM(IF(TRUE,A1,0))",
        "=SUM(INDIRECT(\"A1\"))",
        "=SUM(OFFSET(A1,0,0))",
        "=SUM(CHOOSE(1,A1,0))",
        "=SUM(IFS(TRUE,A1))",
        "=SUM(SWITCH(1,1,A1))",
        "=SUM(LET(x,A1,x))",
        "=SUM(XLOOKUP(42,B1:B2,A1:A2))",
        "=SUM(XLOOKUP(9,B1:B2,A1:A2,A1))",
        "=SUM(C1:C100,INDEX(A1:A2,1))-100",
    ] {
        assert_eq!(sum(&wb, expr), 0.0, "{expr}");
    }
    for expr in [
        "=SUM(LiteralChoice)",
        "=SUM(@{\"12\"})",
        "=SUM(IF(TRUE,\"12\",A1))",
        "=SUM(INDEX({\"12\"},1))",
        "=SUM(XLOOKUP(9,B1:B2,A1:A2,\"12\"))",
    ] {
        assert_eq!(sum(&wb, expr), 12.0, "{expr}");
    }
    assert_eq!(sum(&wb, "=AVERAGE(INDEX(A1:A2,1),100)"), 100.0);
    assert_eq!(sum(&wb, "=COUNT(INDEX(A1:A2,1),100)"), 1.0);
    assert_eq!(
        formula::eval_formula(&wb, 0, "=AND(TRUE,INDEX(A1:A2,2))"),
        FValue::Bool(true)
    );
    assert_eq!(
        formula::eval_formula(&wb, 0, "=SUM(INDEX(A1:A2,3))"),
        FValue::Error(ErrKind::Ref)
    );
}

#[test]
fn statistical_functions_distinguish_numeric_text_in_a_cell_from_a_literal() {
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, cell(Value::Text("2".into())));
    for (name, reference, literal) in [
        ("PRODUCT", 224.0, 448.0),
        ("MEDIAN", 7.0, 5.5),
        ("SUMSQ", 129.0, 133.0),
        ("VAR.S", 13.0 / 3.0, 91.0 / 12.0),
        ("STDEV.S", (13.0_f64 / 3.0).sqrt(), (91.0_f64 / 12.0).sqrt()),
        ("MINA", 0.0, 2.0),
        ("AVERAGEA", 4.75, 5.25),
    ] {
        for (arg, expected) in [
            ("A1", reference),
            ("IF(TRUE,A1,0)", reference),
            ("\"2\"", literal),
        ] {
            let expr = format!("={name}({arg},4,7,8)");
            assert!((sum(&wb, &expr) - expected).abs() < 1e-12, "{expr}");
        }
    }
    for name in [
        "AVEDEV",
        "DEVSQ",
        "GEOMEAN",
        "HARMEAN",
        "SKEW",
        "SKEW.P",
        "KURT",
        "STDEVPA",
        "VARPA",
        "VARA",
        "STDEVA",
        "MODE.SNGL",
    ] {
        let input = |arg| sum(&wb, &format!("={name}({arg},4,4,7,8)"));
        assert_eq!(input("A1"), input("IF(TRUE,A1,0)"), "{name}");
        if name != "MODE.SNGL" {
            assert_ne!(input("A1"), input("\"2\""), "{name}");
        }
    }
}

#[test]
fn xls_roundtrip_keeps_parenthesized_and_final_arithmetic_distinct() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("cancellation.xls");
    let mut book = Workbook::new_blank();
    for (r, formula) in ["=0.1+0.2-0.3", "=(0.1+0.2-0.3)", "=IF((0.1+0.2)-0.3>0,1,0)"]
        .into_iter()
        .enumerate()
    {
        book.sheet_mut(0).set(
            r as u32,
            0,
            Cell {
                formula: Some(formula.into()),
                value: Value::Empty,
            },
        );
    }
    sheetcore::xls_write::write(&path, &book).unwrap();
    let mut restored = sheetcore::xlsx::load(&path).unwrap();
    formula::recalc_all_force(&mut restored);
    for (row, expected) in [0.0, (0.1_f64 + 0.2) - 0.3, 1.0].into_iter().enumerate() {
        assert_eq!(
            restored.sheet(0).value(row as u32, 0),
            Value::Number(expected)
        );
    }
}
