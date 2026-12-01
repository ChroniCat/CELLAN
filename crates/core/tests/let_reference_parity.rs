use sheetcore::formula::{ErrKind, FValue, eval_cell, eval_formula, recalc_all_force};
use sheetcore::{Cell, Sheet, Value, Workbook};

fn with_text() -> Workbook {
    let mut book = Workbook::new_blank();
    for (row, txt) in [(0, "2"), (1, "3")] {
        book.sheet_mut(0).set(
            row,
            0,
            Cell {
                value: Value::Text(txt.into()),
                formula: None,
            },
        );
    }
    book
}

#[test]
fn let_captures_reference_and_value_from_the_same_volatile_decision() {
    let mut book = with_text();
    for row in 0..256 {
        for (c, formula) in [
            r#"=SUM(LET(x,IF(RAND()<0.5,$A$1,"7"),x))"#,
            r#"=LET(x,IF(RAND()<0.5,$A$1,$A$2),x=INDEX($A$1:$A$2,ROW(x)))"#,
            r#"=SUM(INDEX(IF(RAND()<0.5,$A$1,"7"),1))"#,
            r#"=SUM(XLOOKUP(1,{1},IF(RAND()<0.5,$A$1,"7")))"#,
        ]
        .iter()
        .enumerate()
        {
            book.sheet_mut(0).set(
                row,
                2 + c as u32,
                Cell {
                    formula: Some((*formula).into()),
                    value: Value::Empty,
                },
            );
        }
    }
    recalc_all_force(&mut book);
    for row in 0..256 {
        assert!(matches!(
            book.sheet(0).value(row, 2),
            Value::Number(0.0 | 7.0)
        ));
        assert_eq!(book.sheet(0).value(row, 3), Value::Bool(true));
        for col in [4, 5] {
            assert!(matches!(book.sheet(0).value(row, col), Value::Number(0.0 | 7.0)));
        }
    }
}

#[test]
fn let_preserves_the_selected_address_for_reference_functions() {
    let book = with_text();
    for expr in [
        r#"INDEX(A1:A2,2)"#,
        r#"OFFSET(A1,1,0)"#,
        r#"INDIRECT("A2")"#,
        r#"XLOOKUP("3",A1:A2,A1:A2)"#,
        r#"CHOOSE(2,A1,A2)"#,
        r#"IF(TRUE,A2,"3")"#,
        r#"@A2"#,
        r#"_xlfn.SINGLE(A2)"#,
    ] {
        let formula = format!("=LET(x,{expr},ROW(x)*10+SUM(x))");
        assert_eq!(
            eval_formula(&book, 0, &formula),
            FValue::Number(20.0),
            "{formula}"
        );
    }
    for expr in [r#"XLOOKUP("none",A1:A2,A1:A2,A2)"#, r#"INDIRECT("A2:A2")"#] {
        let f = format!("=LET(x,{expr},ROW(x))");
        assert_eq!(
            eval_formula(&book, 0, &f).scalar(),
            FValue::Number(2.0),
            "{f}"
        );
    }
}

#[test]
fn implicit_intersection_keeps_the_selected_address_for_both_formula_spellings() {
    let mut book = Workbook::new_blank();
    book.sheet_mut(0).name = "Inputs".into();
    book.sheet_mut(0).set(2, 9, Cell { value: Value::Text("3".into()), formula: None });
    book.sheet_mut(0).set(2, 4, Cell { value: Value::Number(7.0), formula: None });
    book.sheets.push(Sheet::new("Report"));

    // The formula is entered at E3. A one-dimensional intersection can select
    // a different column or row, while a two-dimensional area must contain E3.
    let number = FValue::Number;
    let error = FValue::Error(ErrKind::Value);
    for (input, is_ref, row, col, sum) in [
        ("Inputs!$J$3", true, number(3.0), number(10.0), number(0.0)),
        ("Inputs!$J$1:$J$8", true, number(3.0), number(10.0), number(0.0)),
        ("Inputs!$C$3:$J$3", true, number(3.0), number(5.0), number(7.0)),
        ("Inputs!$C$1:$J$8", true, number(3.0), number(5.0), number(7.0)),
        ("Inputs!$J$8:$J$9", false, error.clone(), error.clone(), error.clone()),
        ("{2,9}", false, error.clone(), error.clone(), number(2.0)),
        ("3", false, error.clone(), error.clone(), number(3.0)),
    ] {
        for expression in [format!("@{input}"), format!("_xlfn.SINGLE({input})")] {
            for (consumer, expected) in [
                ("ROW", &row), ("COLUMN", &col), ("SUM", &sum), ("ISREF", &FValue::Bool(is_ref)),
            ] {
                for source in [
                    format!("={consumer}({expression})"),
                    format!("=_xlfn.LET(_xlpm.alpha,{expression},{consumer}(_xlpm.alpha))"),
                ] {
                    book.sheet_mut(1).set(2, 4, Cell { value: Value::Empty, formula: Some(source.clone().into()) });
                    assert_eq!(&eval_cell(&book, 1, 2, 4), expected, "{source}");
                }
            }
        }
    }
    let source = "=_xlfn.LET(_xlpm.alpha,_xlfn.SINGLE('Inputs'!$J$3),ROW(_xlpm.alpha)*10+SUM(_xlpm.alpha))";
    book.sheet_mut(1).set(45, 3, Cell { value: Value::Empty, formula: Some(source.into()) });
    recalc_all_force(&mut book);
    assert_eq!(book.sheet(1).value(45, 3), Value::Number(30.0));
    assert_eq!(eval_formula(&book, 1, "=LET(single,LAMBDA(x,7),ISREF(single(Inputs!J3)))"), FValue::Bool(false));
}
