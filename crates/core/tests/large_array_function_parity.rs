use sheetcore::formula::{ErrKind, FValue, eval_formula, recalc_all_force};
use sheetcore::model::{Cell, Value, Workbook};

#[test]
fn large_filters_and_dot_products_use_the_declared_extent() {
    let mut book = Workbook::new_blank();
    for (row, col, value) in [
        (0, 0, Value::Text("sale".into())),
        (1, 0, Value::Text("admin".into())),
        (1, 1, Value::Number(100.0)),
        (0, 25, Value::Number(33.0)),
    ] {
        book.sheet_mut(0).set(
            row,
            col,
            Cell {
                value,
                formula: None,
            },
        );
    }
    let cases = [
        (
            r#"=ROWS(FILTER(A1:Z160000,A1:A160000="sale"))"#,
            Value::Number(1.0),
        ),
        (
            r#"=ROWS(FILTER(B1:B300000,B1:B300000=""))"#,
            Value::Number(299999.0),
        ),
        (
            r#"=ROWS(FILTER(A1:A300001,A1:A300000="sale"))"#,
            Value::Error(ErrKind::Value),
        ),
        (
            r#"=SUMPRODUCT(IF(B1:B300000="",1,0))"#,
            Value::Number(299999.0),
        ),
        ("=SUMPRODUCT(B2:B300001,Z1:Z300000)", Value::Number(3300.0)),
        (
            r#"=SUMPRODUCT(--(B30:B300029=""))"#,
            Value::Number(300000.0),
        ),
        (
            r#"=ROWS(FILTER(B1:B300000,B1:B300000>200,"none"))"#,
            Value::Number(1.0),
        ),
    ];
    // Separate cells on row 1 ensure benchmark/used-range differences don't affect the result.
    for (i, (formula, _)) in cases.iter().enumerate() {
        book.sheet_mut(0).set(
            0,
            27 + i as u32,
            Cell {
                formula: Some((*formula).into()),
                value: Value::Empty,
            },
        );
    }
    recalc_all_force(&mut book);
    for (i, (formula, expected)) in cases.iter().enumerate() {
        assert_eq!(
            book.sheet(0).value(0, 27 + i as u32),
            *expected,
            "{formula}"
        );
    }
}

#[test]
fn mixed_value_types_preserve_first_record_in_both_grouped_functions() {
    let book = Workbook::new_blank();
    for formula in [
        r#"=GROUPBY({"A";"B";"C"},{"pending";"review";100},COUNTA)"#,
        r#"=PIVOTBY({"A";"B";"C"},{"Q1";"Q1";"Q1"},{"pending";"review";100},COUNTA)"#,
    ] {
        let FValue::Array(array) = eval_formula(&book, 0, formula) else {
            panic!("{formula}")
        };
        assert!(array.data.contains(&FValue::text("A")));
        assert_eq!(array.data.last(), Some(&FValue::Number(3.0)));
    }
}

#[test]
fn deep_group_totals_keep_duplicate_records_and_axis_order() {
    let book = Workbook::new_blank();
    let fields = r#"{"East","T","A";"East","T","A";"East","T","B";"East","S","C"}"#;
    let values = "{10;5;3;7}";
    for (depth, expected) in [
        (2, vec![7., 15., 3., 25., 25.]),
        (3, vec![7., 7., 15., 3., 18., 25., 25.]),
        (-3, vec![25., 25., 7., 7., 18., 15., 3.]),
    ] {
        let group = format!("=GROUPBY({fields},{values},SUM,0,{depth})");
        let pivot = format!("=PIVOTBY({{1;1;1;1}},{fields},{values},SUM,0,0,,{depth})");
        for (formula, column_groups) in [(group, false), (pivot, true)] {
            let FValue::Array(result) = eval_formula(&book, 0, &formula) else {
                panic!("{formula}")
            };
            let actual: Vec<FValue> = if column_groups {
                result.data[(result.rows - 1) * result.cols + 1..].to_vec()
            } else {
                result
                    .data
                    .chunks_exact(result.cols)
                    .map(|r| r[result.cols - 1].clone())
                    .collect()
            };
            assert_eq!(
                actual,
                expected
                    .iter()
                    .copied()
                    .map(FValue::Number)
                    .collect::<Vec<_>>(),
                "{formula}"
            );
        }
    }
}

#[test]
fn pointwise_prefixes_preserve_nested_masks_and_cross_sheet_alignment() {
    use sheetcore::model::Sheet;
    let mut book = Workbook::new_blank();
    let mut data = Sheet::new("Ledger");
    data.set(
        0,
        0,
        Cell {
            value: Value::Text("sale".into()),
            formula: None,
        },
    );
    data.set(
        1,
        0,
        Cell {
            value: Value::Text("other".into()),
            formula: None,
        },
    );
    data.set(
        1,
        1,
        Cell {
            value: Value::Number(100.0),
            formula: None,
        },
    );
    book.sheets.push(data);
    // A distant, unrelated cell must not force materialization of a whole column.
    book.sheet_mut(1).set(
        900000,
        3,
        Cell {
            value: Value::Number(4.0),
            formula: None,
        },
    );
    let (answer, reads) = sheetcore::formula::eval_formula_reads(
        &book,
        0,
        r#"=SUMPRODUCT(IF(Ledger!B2:B300001=100,--(Ledger!A1:A300000="sale"),0))"#,
    );
    assert_eq!(answer, FValue::Number(1.0));
    assert!(reads < 100, "read {reads} cells");
    for (formula, expected) in [
        (
            r#"=SUMPRODUCT(FILTER(Ledger!B1:B300000,IF(Ledger!A1:A300000="other",TRUE,FALSE)))"#,
            100.0,
        ),
        (r#"=COLUMNS(FILTER(Ledger!1:1,Ledger!1:1=""))"#, 16383.0),
        (
            "=ROWS(FILTER(Ledger!B1:B300000,ROW(Ledger!B1:B300000)=299999))",
            1.0,
        ),
    ] {
        assert_eq!(
            eval_formula(&book, 0, formula),
            FValue::Number(expected),
            "{formula}"
        );
    }
}

#[test]
fn filter_reads_only_the_selected_cells_of_a_large_rectangle() {
    let mut book = Workbook::new_blank();
    let sheet = book.sheet_mut(0);
    // Source spans 26 million cells. Its last row is in use, but only two rows qualify.
    for (row, col, number) in [(0, 0, 1.), (999_999, 0, 2.), (999_999, 25, 39.)] {
        sheet.set(
            row,
            col,
            Cell {
                value: Value::Number(number),
                formula: None,
            },
        );
    }
    // Exclude a row whose source data contains an error.
    sheet.set(
        2,
        25,
        Cell {
            value: Value::Error(ErrKind::Div0),
            formula: None,
        },
    );
    let cases = [
        ("=SUM(FILTER(A1:Z1000000,A1:A1000000>0))", 42.),
        ("=ROWS(FILTER(A1:Z1000000,A1:A1000000>0))", 2.),
        ("=SUM(FILTER(A1:Z1000000,A1:A1000000>3,17))", 17.),
        // Select a column using a horizontal mask. Only A matches.
        ("=SUM(FILTER(A1:Z1000000,A1:Z1=1))", 3.),
    ];
    for (i, (formula, _)) in cases.iter().enumerate() {
        sheet.set(
            i as u32,
            30,
            Cell {
                formula: Some((*formula).into()),
                value: Value::Empty,
            },
        );
    }
    recalc_all_force(&mut book);
    for (i, (formula, result)) in cases.iter().enumerate() {
        assert_eq!(
            book.sheet(0).value(i as u32, 30),
            Value::Number(*result),
            "{formula}"
        );
    }
}
