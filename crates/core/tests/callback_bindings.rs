use sheetcore::formula::{self, ErrKind, FValue};
use sheetcore::{Cell, Value, Workbook};

fn expect_table(body: &str, rows: &[&[&str]]) {
    let value = formula::eval_formula(&Workbook::new_blank(), 0, body);
    let FValue::Array(array) = value else {
        panic!("{body} returned {}", value.display());
    };
    assert_eq!(
        (array.rows, array.cols),
        (rows.len(), rows[0].len()),
        "{body}"
    );
    for (data, want) in array.data.chunks(array.cols).zip(rows) {
        assert_eq!(
            data.iter().map(FValue::display).collect::<Vec<_>>(),
            *want,
            "{body}"
        );
    }
}

#[test]
fn aggregation_vectors_pair_each_value_column_and_keep_labels_separate_from_values() {
    let data = r#"{"a";"b";"a"},{1,10;2,20;3,30}"#;
    expect_table(
        &format!("GROUPBY({data},HSTACK(SUM,MAX),0,0)"),
        &[&["", "SUM", "MAX"], &["a", "4", "30"], &["b", "2", "20"]],
    );
    let headers = r#"{"R";"a";"b"},{"C";"x";"y"},{"V";1;2}"#;
    expect_table(
        &format!("PIVOTBY({headers},HSTACK(SUM,COUNT),3,0,,0)"),
        &[
            &["", "C", "", "", ""],
            &["", "x", "x", "y", "y"],
            &["", "SUM", "COUNT", "SUM", "COUNT"],
            &["R", "V", "V", "V", "V"],
            &["a", "1", "1", "", ""],
            &["b", "", "", "2", "1"],
        ],
    );
    expect_table(
        &format!("PIVOTBY({headers},VSTACK(SUM,COUNT),3,0,,0)"),
        &[
            &["", "", "C", ""],
            &["", "", "x", "y"],
            &["R", "", "V", "V"],
            &["a", "SUM", "1", ""],
            &["a", "COUNT", "1", ""],
            &["b", "SUM", "", "2"],
            &["b", "COUNT", "", "1"],
        ],
    );
    for stack in ["HSTACK", "VSTACK"] {
        assert_eq!(
            formula::eval_formula(
                &Workbook::new_blank(),
                0,
                &format!("GROUPBY({data},{stack}(SUM,MAX,MIN),0,0)")
            ),
            FValue::Error(ErrKind::Value)
        );
    }
}

#[test]
fn vertical_measures_sort_by_the_selected_function_and_its_paired_column() {
    let data = r#"{"A";"B";"C";"C";"C"},{18,100;20,1;9,1;9,10;9,3}"#;
    expect_table(
        &format!("GROUPBY({data},VSTACK(SUM,MAX),0,0,3)"),
        &[
            &["B", "SUM", "20"],
            &["B", "MAX", "1"],
            &["C", "SUM", "27"],
            &["C", "MAX", "10"],
            &["A", "SUM", "18"],
            &["A", "MAX", "100"],
        ],
    );
    assert_eq!(
        formula::eval_formula(
            &Workbook::new_blank(),
            0,
            &format!("GROUPBY({data},HSTACK(SUM,MAX),0,0,4)")
        ),
        FValue::Error(ErrKind::Value)
    );
}

#[test]
fn pivot_with_an_omitted_axis_groups_the_other_axis() {
    expect_table(
        r#"PIVOTBY({"a";"a";"b"},,{3;4;5},SUM,0,0,,0)"#,
        &[&["a", "7"], &["b", "5"]],
    );
    expect_table(
        r#"PIVOTBY(,{"a";"a";"b"},{3;4;5},SUM,0,0,,0)"#,
        &[&["a", "b"], &["7", "5"]],
    );
    expect_table("PIVOTBY(,,{3;4},SUM)", &[&["7"]]);
}

#[test]
fn take_keeps_a_callback_error_distinct_from_an_array_containing_an_error() {
    let book = Workbook::new_blank();
    for (body, expected) in [
        (
            "INDEX(TAKE(GROUPBY({1;1},{3;4},HSTACK(_xlpm.SUM,_xleta.MIN),0,0),-1),1,2)",
            FValue::Error(ErrKind::Name),
        ),
        ("ROWS(TAKE(NA(),-1))", FValue::Error(ErrKind::Na)),
        ("ROWS(TAKE({#N/A},-1))", FValue::Number(1.0)),
    ] {
        assert_eq!(formula::eval_formula(&book, 0, body), expected, "{body}");
    }
}

#[test]
fn custom_reducer_captions_can_be_values_or_workbook_names() {
    let args = r#"{"A";"B";"A"},{5;4;9}"#;
    expect_table(
        &format!("GROUPBY({args},HSTACK(17,MIN),0,0)"),
        &[&["A", "17", "5"], &["B", "17", "4"]],
    );
    expect_table(
        &format!(r#"GROUPBY({args},VSTACK(HSTACK(SUM,MIN),{{"total","minimum"}}),0,0)"#),
        &[
            &["", "total", "minimum"],
            &["A", "14", "5"],
            &["B", "4", "4"],
        ],
    );
    expect_table(
        &format!(r#"GROUPBY({args},HSTACK({{"total";"minimum"}},VSTACK(SUM,MIN)),0,0)"#),
        &[
            &["A", "total", "14"],
            &["A", "minimum", "5"],
            &["B", "total", "4"],
            &["B", "minimum", "4"],
        ],
    );
    let mut book = Workbook::new_blank();
    book.names.push(("SUM".into(), None, "731".into()));
    assert_eq!(
        formula::eval_formula(
            &book,
            0,
            &format!("INDEX(GROUPBY({args},HSTACK(SUM,_xleta.MIN),0,0),1,2)")
        ),
        FValue::Number(731.0)
    );
    assert_eq!(
        formula::eval_formula(&book, 0, &format!("GROUPBY({args},SUM,0,0)")),
        FValue::Error(ErrKind::Value)
    );
}

#[test]
fn value_sort_orders_parent_groups_using_their_subtotals() {
    expect_table(
        r#"GROUPBY({"a","x","p";"a","x","q";"a","y","p";"b","x","p"},{1;2;3;4},SUM,,,4)"#,
        &[
            &["b", "x", "p", "4"],
            &["b", "x", "", "4"],
            &["b", "", "", "4"],
            &["a", "x", "p", "1"],
            &["a", "x", "q", "2"],
            &["a", "x", "", "3"],
            &["a", "y", "p", "3"],
            &["a", "y", "", "3"],
            &["a", "", "", "6"],
            &["总计", "", "", "10"],
        ],
    );
}

#[test]
fn names_in_callback_position_resolve_in_their_recorded_scope() {
    let mut book = Workbook::new_blank();
    book.names
        .push(("SUM".into(), None, "LAMBDA(x,731)".into()));
    book.names
        .push(("SUM".into(), Some(0), "LAMBDA(x,733)".into()));
    for (template, builtin) in [
        ("INDEX(MAP({3;4},@),1)", 3.0),
        ("INDEX(GROUPBY({1;1},{3;4},@,0,0),1,2)", 7.0),
        ("INDEX(PIVOTBY({1;1},{1;1},{3;4},@,0,0,,0),2,2)", 7.0),
    ] {
        for (name, expected) in [
            ("_xleta.SUM", builtin),
            ("SUM", 733.0),
            ("_xlpm.SUM", 739.0),
        ] {
            let callback = template.replace('@', name);
            let text = format!("=LET(_xlpm.SUM,LAMBDA(x,739),{callback})");
            assert_eq!(
                formula::eval_formula(&book, 0, &text),
                FValue::Number(expected),
                "{text}"
            );
        }
        let absent = template.replace('@', "_xlpm.SUM");
        assert_eq!(
            formula::eval_formula(&book, 0, &absent),
            FValue::Error(ErrKind::Name),
            "{absent}"
        );
    }
    for (definition, expected) in [("13", ErrKind::Value), ("NA()", ErrKind::Na)] {
        book.names[1].2 = definition.into();
        for body in [
            "INDEX(MAP({3;4},SUM),1)",
            "INDEX(GROUPBY({1;1},{3;4},SUM,0,0),1,2)",
        ] {
            assert_eq!(
                formula::eval_formula(&book, 0, body),
                FValue::Error(expected),
                "{body}"
            );
        }
    }
}

#[test]
fn stepping_through_a_named_callback_keeps_the_closure_until_invocation() {
    use sheetcore::formula::eval_steps::FormulaEvaluator;
    let mut book = Workbook::new_blank();
    book.names
        .push(("SUM".into(), None, "LAMBDA(x,731)".into()));
    for (name, expected) in [("SUM", "731"), ("_xleta.SUM", "3"), ("_xlpm.SUM", "#NAME?")] {
        let mut steps =
            FormulaEvaluator::new(&book, 0, 0, 1, &format!("=INDEX(MAP({{3;4}},{name}),1)"));
        for _ in 0..32 {
            if steps.current(&book).done {
                break;
            }
            assert!(steps.step(&book));
        }
        let result = steps.current(&book);
        assert!(result.done);
        assert_eq!(result.expr, expected, "{name}");
    }
}

#[test]
fn editing_a_named_or_local_lambda_input_recalculates_only_the_bound_callbacks() {
    let mut book = Workbook::new_blank();
    let number = |value| Cell {
        value: Value::Number(value),
        formula: None,
    };
    book.sheet_mut(0).set(0, 0, number(10.0));
    book.sheet_mut(0).set(0, 1, number(20.0));
    book.names
        .push(("SUM".into(), None, "LAMBDA(x,$A$1+x)".into()));
    for (i, callback) in ["SUM", "_xleta.SUM", "_xlpm.SUM"].into_iter().enumerate() {
        // Only the third formula actually captures B1. Separating the LETs
        // makes exact invalidation counts meaningful.
        let body = format!("INDEX(MAP({{3;4}},{callback}),1)");
        let expression = if i == 2 {
            format!("LET(_xlpm.SUM,LAMBDA(x,$B$1+x),{body})")
        } else {
            body
        };
        book.sheet_mut(0).set(
            i as u32,
            3,
            Cell {
                value: Value::Empty,
                formula: Some(expression.into()),
            },
        );
    }
    formula::recalc_all_force(&mut book);
    let deps = formula::deps::Deps::build(&book);
    let values = |wb: &Workbook| (0..3).map(|r| wb.sheets[0].value(r, 3)).collect::<Vec<_>>();
    assert_eq!(values(&book), [13.0, 3.0, 23.0].map(Value::Number));
    for (col, expected) in [(0, [17.0, 3.0, 23.0]), (1, [17.0, 3.0, 17.0])] {
        book.sheet_mut(0).set(0, col, number(14.0));
        assert_eq!(formula::recalc_dirty(&mut book, &deps, &[(0, 0, col)]), 1);
        assert_eq!(values(&book), expected.map(Value::Number));
    }
}
