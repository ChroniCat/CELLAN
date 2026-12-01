use sheetcore::formula::{FValue, eval_formula, recalc_all_force};
use sheetcore::{Cell, Value, Workbook};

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
