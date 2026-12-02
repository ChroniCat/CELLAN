//! Regression tests for Wave 1 array.rs & grouped.rs audit fixes:
//! DA-1, DA-2, DA-3, DA-5, CA-7, DA-13, DA-14, DA-15, DA-17, DA-18, DA-23, DA-29, LR-27.

use sheetcore::formula::{self, ErrKind, FValue};
use sheetcore::{Cell, Value, Workbook};

fn num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn text(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn boolean(b: bool) -> Cell {
    Cell {
        value: Value::Bool(b),
        formula: None,
    }
}

fn err_cell(e: ErrKind) -> Cell {
    Cell {
        value: Value::Error(e),
        formula: None,
    }
}

fn form(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

fn eval(wb: &Workbook, f: &str) -> FValue {
    formula::eval_formula(wb, 0, f)
}

fn as_arr(v: FValue) -> (usize, usize, Vec<FValue>) {
    match v {
        FValue::Array(a) => (a.rows, a.cols, a.data.to_vec()),
        other => panic!("expected Array, got {other:?}"),
    }
}

#[test]
fn da1_sort_and_sortby_strict_total_order_and_blanks_always_last() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    // A1:A6 = {5; ""; (blank); -1; TRUE; #DIV/0!}
    sh.set(0, 0, num(5.0));
    sh.set(1, 0, text(""));
    // row 2 col 0 intentionally blank
    sh.set(3, 0, num(-1.0));
    sh.set(4, 0, boolean(true));
    sh.set(5, 0, err_cell(ErrKind::Div0));

    // Ascending: Number < Text < Bool < Error, Blank ALWAYS last
    let (r, c, asc) = as_arr(eval(&wb, "=SORT(A1:A6,1,1)"));
    assert_eq!((r, c), (6, 1));
    assert_eq!(
        asc,
        vec![
            FValue::Number(-1.0),
            FValue::Number(5.0),
            FValue::text(""),
            FValue::Bool(true),
            FValue::Error(ErrKind::Div0),
            FValue::Empty,
        ]
    );

    // Descending: Error > Bool > Text > Number, Blank STILL ALWAYS last!
    let (r, c, desc) = as_arr(eval(&wb, "=SORT(A1:A6,1,-1)"));
    assert_eq!((r, c), (6, 1));
    assert_eq!(
        desc,
        vec![
            FValue::Error(ErrKind::Div0),
            FValue::Bool(true),
            FValue::text(""),
            FValue::Number(5.0),
            FValue::Number(-1.0),
            FValue::Empty,
        ]
    );

    // SORTBY ascending & descending with blanks always last
    for i in 0..6u32 {
        wb.sheet_mut(0).set(i, 1, text(&format!("R{}", i + 1)));
    }
    let (_, _, sb_asc) = as_arr(eval(&wb, "=SORTBY(B1:B6,A1:A6,1)"));
    assert_eq!(
        sb_asc,
        vec![
            FValue::text("R4"), // -1
            FValue::text("R1"), // 5
            FValue::text("R2"), // ""
            FValue::text("R5"), // TRUE
            FValue::text("R6"), // #DIV/0!
            FValue::text("R3"), // blank LAST
        ]
    );
    let (_, _, sb_desc) = as_arr(eval(&wb, "=SORTBY(B1:B6,A1:A6,-1)"));
    assert_eq!(
        sb_desc,
        vec![
            FValue::text("R6"), // #DIV/0!
            FValue::text("R5"), // TRUE
            FValue::text("R2"), // ""
            FValue::text("R1"), // 5
            FValue::text("R4"), // -1
            FValue::text("R3"), // blank STILL LAST
        ]
    );

    // Stress test driftsort transitivity (no panic on many mixed-type items)
    let sh = wb.sheet_mut(0);
    let samples = [
        Some(num(5.0)),
        Some(text("")),
        None,
        Some(num(-1.0)),
        Some(boolean(true)),
        Some(err_cell(ErrKind::Na)),
        Some(text("alpha")),
        Some(text("BETA")),
        Some(boolean(false)),
        Some(err_cell(ErrKind::Div0)),
        Some(num(0.0)),
    ];
    for rep in 0..15u32 {
        for (k, item) in samples.iter().enumerate() {
            let row = rep * samples.len() as u32 + k as u32;
            if let Some(cell) = item {
                sh.set(row, 4, cell.clone());
            }
        }
    }
    let total = 15 * samples.len();
    let (r1, _, d1) = as_arr(eval(&wb, &format!("=SORT(E1:E{total},1,1)")));
    assert_eq!(r1, total);
    assert!(d1[total - 15..].iter().all(|v| matches!(v, FValue::Empty)));
    let (r2, _, d2) = as_arr(eval(&wb, &format!("=SORT(E1:E{total},1,-1)")));
    assert_eq!(r2, total);
    assert!(d2[total - 15..].iter().all(|v| matches!(v, FValue::Empty)));
}

#[test]
fn da2_and_da17_filter_calc_errors_array_if_empty_and_dims() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, text("a"));
    sh.set(1, 0, text("b"));
    sh.set(2, 0, text("c"));
    sh.set(0, 1, num(1.0));
    sh.set(1, 1, num(0.0));
    sh.set(2, 1, num(2.0));
    // C1:C3 = {TRUE, (blank), TRUE}
    sh.set(0, 2, boolean(true));
    sh.set(2, 2, boolean(true));
    // D1:E1 = {"miss", 99}
    sh.set(0, 3, text("miss"));
    sh.set(0, 4, num(99.0));

    // DA-2: empty match without if_empty returns #CALC!
    assert_eq!(eval(&wb, "=FILTER(B1:B3,B1:B3>10)"), FValue::Error(ErrKind::Calc));
    // Scalar if_empty
    assert_eq!(eval(&wb, "=FILTER(B1:B3,B1:B3>10,\"none\")"), FValue::text("none"));

    // DA-2: error and invalid text in include propagate
    assert_eq!(
        eval(&wb, "=FILTER(A1:A3,{TRUE;#N/A;TRUE})"),
        FValue::Error(ErrKind::Na)
    );
    assert_eq!(
        eval(&wb, "=FILTER(A1:A3,{TRUE;\"bad\";TRUE})"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval(&wb, "=FILTER(A1:A3,10/B1:B3>1)"),
        FValue::Error(ErrKind::Div0)
    );

    // Blank in include is treated as FALSE
    let (r, c, d) = as_arr(eval(&wb, "=FILTER(A1:A3,C1:C3)"));
    assert_eq!((r, c), (2, 1));
    assert_eq!(d, vec![FValue::text("a"), FValue::text("c")]);

    // DA-17: multi-cell array and range if_empty preserved (not truncated to scalar)
    let (r, c, d) = as_arr(eval(&wb, "=FILTER(A1:B3,B1:B3>10,{\"None\",0})"));
    assert_eq!((r, c), (1, 2));
    assert_eq!(d, vec![FValue::text("None"), FValue::Number(0.0)]);

    let (r, c, d) = as_arr(eval(&wb, "=FILTER(A1:B3,B1:B3>10,D1:E1)"));
    assert_eq!((r, c), (1, 2));
    assert_eq!(d, vec![FValue::text("miss"), FValue::Number(99.0)]);

    // DA-17: 2D array with 1x1 include must return #VALUE!
    assert_eq!(
        eval(&wb, "=FILTER({1,2;3,4},TRUE)"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval(&wb, "=FILTER({1,2;3,4},FALSE)"),
        FValue::Error(ErrKind::Value)
    );
    // 1xN / N x 1 with 1x1 include remain valid
    assert_eq!(
        as_arr(eval(&wb, "=FILTER({10,20},TRUE)")),
        (1, 2, vec![FValue::Number(10.0), FValue::Number(20.0)])
    );
    assert_eq!(
        as_arr(eval(&wb, "=FILTER({10;20},TRUE)")),
        (2, 1, vec![FValue::Number(10.0), FValue::Number(20.0)])
    );
    assert_eq!(
        eval(&wb, "=FILTER({10,20},FALSE)"),
        FValue::Error(ErrKind::Calc)
    );
}

#[test]
fn da3_unique_case_insensitive_and_empty_exactly_once() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, text("Apple"));
    sh.set(1, 0, text("apple"));
    sh.set(2, 0, text("APPLE"));

    // Preserves first-seen casing
    assert_eq!(
        as_arr(eval(&wb, "=UNIQUE(A1:A3)")),
        (1, 1, vec![FValue::text("Apple")])
    );
    // Multi-column case-insensitive row dedup
    assert_eq!(
        as_arr(eval(&wb, "=UNIQUE({\"East\",\"a\";\"EAST\",\"A\";\"West\",\"b\"})")),
        (
            2,
            2,
            vec![
                FValue::text("East"),
                FValue::text("a"),
                FValue::text("West"),
                FValue::text("b"),
            ]
        )
    );
    // by_col = TRUE case-insensitive
    assert_eq!(
        as_arr(eval(&wb, "=UNIQUE({\"Apple\",\"apple\",\"Banana\"},TRUE)")),
        (1, 2, vec![FValue::text("Apple"), FValue::text("Banana")])
    );
    // exactly_once = TRUE case-insensitive keeps only non-duplicated item
    assert_eq!(
        as_arr(eval(&wb, "=UNIQUE({\"Apple\";\"apple\";\"Banana\"},FALSE,TRUE)")),
        (1, 1, vec![FValue::text("Banana")])
    );
    // exactly_once = TRUE when all items repeat -> #CALC!
    assert_eq!(
        eval(&wb, "=UNIQUE({\"a\";\"A\"},FALSE,TRUE)"),
        FValue::Error(ErrKind::Calc)
    );
    // Unicode case folding
    assert_eq!(
        as_arr(eval(&wb, "=UNIQUE({\"Éclair\";\"éclair\"})")),
        (1, 1, vec![FValue::text("Éclair")])
    );
}

#[test]
fn da5_omitted_optional_args_sequence_randarray_expand() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, num(1.0));
    sh.set(0, 1, num(2.0));
    sh.set(1, 0, num(3.0));
    sh.set(1, 1, num(4.0));

    // SEQUENCE with omitted cols / start / step
    assert_eq!(
        as_arr(eval(&wb, "=SEQUENCE(5,,10,2)")),
        (
            5,
            1,
            vec![
                FValue::Number(10.0),
                FValue::Number(12.0),
                FValue::Number(14.0),
                FValue::Number(16.0),
                FValue::Number(18.0),
            ]
        )
    );
    assert_eq!(
        as_arr(eval(&wb, "=SEQUENCE(3,,,5)")),
        (
            3,
            1,
            vec![FValue::Number(1.0), FValue::Number(6.0), FValue::Number(11.0)]
        )
    );

    // RANDARRAY with omitted cols or rows
    let (r, c, d) = as_arr(eval(&wb, "=RANDARRAY(5,,1,10,TRUE)"));
    assert_eq!((r, c), (5, 1));
    assert!(d.iter().all(|v| matches!(v, FValue::Number(n) if *n >= 1.0 && *n <= 10.0 && n.fract() == 0.0)));

    let (r, c, d) = as_arr(eval(&wb, "=RANDARRAY(,3,1,10,TRUE)"));
    assert_eq!((r, c), (1, 3));
    assert!(d.iter().all(|v| matches!(v, FValue::Number(n) if *n >= 1.0 && *n <= 10.0 && n.fract() == 0.0)));

    // EXPAND with omitted rows or cols or pad_with
    let (r, c, d) = as_arr(eval(&wb, "=EXPAND(A1:B2,,4,\"-\")"));
    assert_eq!((r, c), (2, 4));
    assert_eq!(
        d,
        vec![
            FValue::Number(1.0),
            FValue::Number(2.0),
            FValue::text("-"),
            FValue::text("-"),
            FValue::Number(3.0),
            FValue::Number(4.0),
            FValue::text("-"),
            FValue::text("-"),
        ]
    );
    let (r, c, d) = as_arr(eval(&wb, "=EXPAND(A1:B2,3,,\"-\")"));
    assert_eq!((r, c), (3, 2));
    assert_eq!(
        d,
        vec![
            FValue::Number(1.0),
            FValue::Number(2.0),
            FValue::Number(3.0),
            FValue::Number(4.0),
            FValue::text("-"),
            FValue::text("-"),
        ]
    );
    let (r, c, d) = as_arr(eval(&wb, "=EXPAND(A1:B2,2,3,)"));
    assert_eq!((r, c), (2, 3));
    assert_eq!(d[2], FValue::Error(ErrKind::Na));
    assert_eq!(d[5], FValue::Error(ErrKind::Na));
}

#[test]
fn ca7_mmult_strict_numbers_and_error_propagation() {
    let mut wb = Workbook::new_blank();
    // Valid 2x2 * 2x2
    assert_eq!(
        as_arr(eval(&wb, "=MMULT({1,2;3,4},{5,6;7,8})")),
        (
            2,
            2,
            vec![
                FValue::Number(19.0),
                FValue::Number(22.0),
                FValue::Number(43.0),
                FValue::Number(50.0),
            ]
        )
    );
    // Propagates error
    assert_eq!(
        eval(&wb, "=MMULT({1,#DIV/0!;0,1},{1,0;0,1})"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval(&wb, "=MMULT({1,0;0,1},{1,#N/A;0,1})"),
        FValue::Error(ErrKind::Na)
    );
    // Blank cell in range -> #VALUE!
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, num(1.0));
    // (0, 1) blank
    sh.set(1, 0, num(0.0));
    sh.set(1, 1, num(1.0));
    assert_eq!(
        eval(&wb, "=MMULT(A1:B2,{1,0;0,1})"),
        FValue::Error(ErrKind::Value)
    );
    // Text (even numeric text) and bool -> #VALUE!
    assert_eq!(
        eval(&wb, "=MMULT({1,\"2\";0,1},{1,0;0,1})"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval(&wb, "=MMULT({1,TRUE;0,1},{1,0;0,1})"),
        FValue::Error(ErrKind::Value)
    );
}

#[test]
fn da13_take_and_drop_zero_and_empty_calc() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, num(1.0));
    sh.set(0, 1, num(2.0));
    sh.set(1, 0, num(3.0));
    sh.set(1, 1, num(4.0));

    // TAKE explicit 0 -> #CALC!
    assert_eq!(eval(&wb, "=TAKE(A1:B2,0)"), FValue::Error(ErrKind::Calc));
    assert_eq!(eval(&wb, "=TAKE(A1:B2,,0)"), FValue::Error(ErrKind::Calc));
    // TAKE omitted rows keeps all rows
    assert_eq!(
        as_arr(eval(&wb, "=TAKE(A1:B2,,1)")),
        (2, 1, vec![FValue::Number(1.0), FValue::Number(3.0)])
    );
    assert_eq!(
        as_arr(eval(&wb, "=TAKE(A1:B2,-1,-1)")),
        (1, 1, vec![FValue::Number(4.0)])
    );
    // DROP 0 keeps all; DROP all rows or cols -> #CALC!
    assert_eq!(
        as_arr(eval(&wb, "=DROP(A1:B2,0)")),
        (
            2,
            2,
            vec![
                FValue::Number(1.0),
                FValue::Number(2.0),
                FValue::Number(3.0),
                FValue::Number(4.0),
            ]
        )
    );
    assert_eq!(eval(&wb, "=DROP(A1:B2,2)"), FValue::Error(ErrKind::Calc));
    assert_eq!(eval(&wb, "=DROP(A1:B2,5)"), FValue::Error(ErrKind::Calc));
    assert_eq!(eval(&wb, "=DROP(A1:B2,,-5)"), FValue::Error(ErrKind::Calc));
    assert_eq!(
        as_arr(eval(&wb, "=DROP(A1:B2,1,1)")),
        (1, 1, vec![FValue::Number(4.0)])
    );
    // Missing both rows & cols -> #VALUE!
    assert_eq!(eval(&wb, "=TAKE(A1:B2)"), FValue::Error(ErrKind::Value));
    assert_eq!(eval(&wb, "=DROP(A1:B2)"), FValue::Error(ErrKind::Value));
}

#[test]
fn da14_chooserows_and_choosecols_error_and_invalid_indices() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for r in 0..3u32 {
        for c in 0..3u32 {
            sh.set(r, c, num((r * 10 + c + 1) as f64));
        }
    }

    assert_eq!(
        eval(&wb, "=CHOOSEROWS(A1:C3,1,1/0)"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval(&wb, "=CHOOSEROWS(A1:C3,1,#N/A)"),
        FValue::Error(ErrKind::Na)
    );
    assert_eq!(
        eval(&wb, "=CHOOSEROWS(A1:C3,1,\"bad\")"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval(&wb, "=CHOOSEROWS(A1:C3,0)"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval(&wb, "=CHOOSEROWS(A1:C3,4)"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval(&wb, "=CHOOSEROWS(A1:C3,{1;#NAME?})"),
        FValue::Error(ErrKind::Name)
    );

    assert_eq!(
        eval(&wb, "=CHOOSECOLS(A1:C3,1,1/0)"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval(&wb, "=CHOOSECOLS(A1:C3,1,\"bad\")"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval(&wb, "=CHOOSECOLS(A1:C3,0)"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval(&wb, "=CHOOSECOLS(A1:C3,-4)"),
        FValue::Error(ErrKind::Value)
    );
}

#[test]
fn da15_tocol_and_torow_calc_ignore_bounds_and_scan_errors() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    // A1:B1 all blank, C1:D1 all errors
    sh.set(0, 2, err_cell(ErrKind::Na));
    sh.set(0, 3, err_cell(ErrKind::Div0));
    // E1:F1 = {1, 2}
    sh.set(0, 4, num(1.0));
    sh.set(0, 5, num(2.0));

    // Empty result -> #CALC!
    assert_eq!(eval(&wb, "=TOCOL(A1:B1,1)"), FValue::Error(ErrKind::Calc));
    assert_eq!(eval(&wb, "=TOROW(A1:B1,1)"), FValue::Error(ErrKind::Calc));
    assert_eq!(eval(&wb, "=TOCOL(C1:D1,2)"), FValue::Error(ErrKind::Calc));
    assert_eq!(eval(&wb, "=TOROW(A1:D1,3)"), FValue::Error(ErrKind::Calc));

    // Invalid ignore outside 0..=3 -> #VALUE!
    assert_eq!(eval(&wb, "=TOCOL(E1:F1,5)"), FValue::Error(ErrKind::Value));
    assert_eq!(eval(&wb, "=TOROW(E1:F1,-1)"), FValue::Error(ErrKind::Value));
    assert_eq!(eval(&wb, "=TOCOL(E1:F1,1/0)"), FValue::Error(ErrKind::Div0));

    // Error / bad text in scan_by_column propagates
    assert_eq!(
        eval(&wb, "=TOCOL(E1:F1,0,1/0)"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval(&wb, "=TOROW(E1:F1,0,\"bad\")"),
        FValue::Error(ErrKind::Value)
    );
}

#[test]
fn da18_sort_and_sortby_dimension_validation() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for r in 0..4u32 {
        sh.set(r, 0, num((4 - r) as f64));
        sh.set(r, 1, num((r + 1) as f64));
    }

    // SORT mismatched sort_order array length -> #VALUE!
    assert_eq!(
        eval(&wb, "=SORT(A1:B4,1,{1,-1})"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval(&wb, "=SORT(A1:B4,{1,2},{1,-1,1})"),
        FValue::Error(ErrKind::Value)
    );
    // SORT 2D sort_index -> #VALUE!
    assert_eq!(
        eval(&wb, "=SORT(A1:B4,{1,2;1,2})"),
        FValue::Error(ErrKind::Value)
    );
    // SORT valid scalar sort_order broadcast across multi-key sort_index
    let (r, c, _) = as_arr(eval(&wb, "=SORT(A1:B4,{1,2},-1)"));
    assert_eq!((r, c), (4, 2));

    // SORTBY rejects 2D by_array even when flat len == 4
    assert_eq!(
        eval(&wb, "=SORTBY(A1:A4,A1:B2,1)"),
        FValue::Error(ErrKind::Value)
    );
    // SORTBY rejects mixed row/col axis by_arrays on square 2x2 array
    assert_eq!(
        eval(&wb, "=SORTBY({1,2;3,4},{2;1},1,{2,1},1)"),
        FValue::Error(ErrKind::Value)
    );
    // SORTBY rejects non-scalar sort_order
    assert_eq!(
        eval(&wb, "=SORTBY(A1:A4,B1:B4,{1,-1})"),
        FValue::Error(ErrKind::Value)
    );
}

#[test]
fn da23_groupby_and_pivotby_fixes() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    // A1:B5 (Region, Sales): North 10, North 20, North 5, South 100, East 40
    for (r, (reg, val)) in [
        ("North", 10.0),
        ("North", 20.0),
        ("North", 5.0),
        ("South", 100.0),
        ("East", 40.0),
    ]
    .into_iter()
    .enumerate()
    {
        sh.set(r as u32, 0, text(reg));
        sh.set(r as u32, 1, num(val));
    }

    // (a) HSTACK(SUM, COUNT) with sort_order = -3 sorts by COUNT descending (North=3, East=1, South=1)
    let (r, c, d) = as_arr(eval(&wb, "=GROUPBY(A1:A5,B1:B5,HSTACK(SUM,COUNT),0,0,-3)"));
    assert_eq!((r, c), (4, 3));
    assert_eq!(&d[..3], &[FValue::text(""), FValue::text("SUM"), FValue::text("COUNT")]);
    assert_eq!(d[3], FValue::text("North"));
    assert_eq!(d[4], FValue::Number(35.0));
    assert_eq!(d[5], FValue::Number(3.0));

    // (a2) Multi-key sort_order {1, -3} on 2 row fields + 1 value field
    let mut wb2 = Workbook::new_blank();
    let sh2 = wb2.sheet_mut(0);
    for (r, (reg, prod, amt)) in [
        ("East", "A", 10.0),
        ("East", "B", 50.0),
        ("West", "A", 5.0),
        ("West", "B", 30.0),
    ]
    .into_iter()
    .enumerate()
    {
        sh2.set(r as u32, 0, text(reg));
        sh2.set(r as u32, 1, text(prod));
        sh2.set(r as u32, 2, num(amt));
    }
    let (r, c, d) = as_arr(eval(&wb2, "=GROUPBY(A1:B4,C1:C4,SUM,0,0,{1,-3})"));
    assert_eq!((r, c), (4, 3));
    // East sorted desc by value -> B(50), A(10); then West -> B(30), A(5)
    assert_eq!((&d[0], &d[1], &d[2]), (&FValue::text("East"), &FValue::text("B"), &FValue::Number(50.0)));
    assert_eq!((&d[3], &d[4], &d[5]), (&FValue::text("East"), &FValue::text("A"), &FValue::Number(10.0)));
    assert_eq!((&d[6], &d[7], &d[8]), (&FValue::text("West"), &FValue::text("B"), &FValue::Number(30.0)));
    assert_eq!((&d[9], &d[10], &d[11]), (&FValue::text("West"), &FValue::text("A"), &FValue::Number(5.0)));

    // (b) Each extra level of depth adds a level of subtotals.
    let mut wb3 = Workbook::new_blank();
    let sh3 = wb3.sheet_mut(0);
    for (r, (reg, cat, item, amt)) in [
        ("East", "Tech", "Phone", 10.0),
        ("East", "Tech", "Laptop", 20.0),
        ("East", "Office", "Pen", 5.0),
        ("West", "Office", "Chair", 40.0),
    ]
    .into_iter()
    .enumerate()
    {
        sh3.set(r as u32, 0, text(reg));
        sh3.set(r as u32, 1, text(cat));
        sh3.set(r as u32, 2, text(item));
        sh3.set(r as u32, 3, num(amt));
    }
    let (r_two, _, two) = as_arr(eval(&wb3, "=GROUPBY(A1:C4,D1:D4,SUM,0,2)"));
    assert!((0..r_two).all(|i| !(two[i * 4 + 1] == FValue::text("Tech")
        && two[i * 4 + 2] == FValue::text(""))));
    let (r, c, d) = as_arr(eval(&wb3, "=GROUPBY(A1:C4,D1:D4,SUM,0,3)"));
    assert_eq!(c, 4);
    // Expect: Office/Pen, Office subtotal (5), Tech/Laptop, Tech/Phone, Tech subtotal (30),
    // East subtotal (35), West/Office/Chair, West/Office subtotal (40), West subtotal (40), Grand Total (75)
    let has_level1_east_subtotal = (0..r).any(|i| {
        d[i * 4] == FValue::text("East")
            && d[i * 4 + 1] == FValue::text("")
            && d[i * 4 + 2] == FValue::text("")
            && d[i * 4 + 3] == FValue::Number(35.0)
    });
    let has_level2_tech_subtotal = (0..r).any(|i| {
        d[i * 4] == FValue::text("East")
            && d[i * 4 + 1] == FValue::text("Tech")
            && d[i * 4 + 2] == FValue::text("")
            && d[i * 4 + 3] == FValue::Number(30.0)
    });
    assert!(has_level1_east_subtotal, "missing level-1 East subtotal: {d:?}");
    assert!(has_level2_tech_subtotal, "missing level-2 East/Tech subtotal: {d:?}");
    assert_eq!(d[(r - 1) * 4], FValue::text("总计"));
    assert_eq!(d[(r - 1) * 4 + 3], FValue::Number(75.0));

    // A default key sort only adds the grand total. A value sort also
    // needs subtotal rows for the multi-level hierarchy.
    let (r_auto, c_auto, auto) = as_arr(eval(&wb3, "=GROUPBY(A1:C4,D1:D4,SUM,0)"));
    assert_eq!((r_auto, c_auto), (5, 4));
    assert_eq!(auto[19], FValue::Number(75.0));
    let (sorted_rows, _, _) = as_arr(eval(&wb3, "=GROUPBY(A1:C4,D1:D4,SUM,0,,4)"));
    assert!(sorted_rows > r_auto);

    // (c) Header auto-detect when row 2 value is blank
    let mut wb4 = Workbook::new_blank();
    let sh4 = wb4.sheet_mut(0);
    sh4.set(0, 0, text("Dept"));
    sh4.set(0, 1, text("Sales"));
    sh4.set(1, 0, text("East"));
    // (1, 1) intentionally blank!
    sh4.set(2, 0, text("West"));
    sh4.set(2, 1, num(20.0));
    let (r, c, d) = as_arr(eval(&wb4, "=GROUPBY(A1:A3,B1:B3,SUM,,0)"));
    assert_eq!((r, c), (3, 2));
    assert_eq!(d[0], FValue::text("Dept"));
    assert_eq!(d[2], FValue::text("East"));
    assert_eq!(d[4], FValue::text("West"));
    assert_eq!(d[5], FValue::Number(20.0));

    // (d) Error value (#N/A) in row_fields forms its own group instead of aborting
    let mut wb5 = Workbook::new_blank();
    let sh5 = wb5.sheet_mut(0);
    sh5.set(0, 0, text("East"));
    sh5.set(0, 1, num(10.0));
    sh5.set(1, 0, err_cell(ErrKind::Na));
    sh5.set(1, 1, num(7.0));
    sh5.set(2, 0, err_cell(ErrKind::Na));
    sh5.set(2, 1, num(3.0));
    let (r, c, d) = as_arr(eval(&wb5, "=GROUPBY(A1:A3,B1:B3,SUM,0,0)"));
    assert_eq!((r, c), (2, 2));
    assert_eq!(d[0], FValue::text("East"));
    assert_eq!(d[1], FValue::Number(10.0));
    assert_eq!(d[2], FValue::Error(ErrKind::Na));
    assert_eq!(d[3], FValue::Number(10.0));

    // (e) VSTACK(SUM, COUNT) emits function-name label column + clean header
    let mut wb6 = Workbook::new_blank();
    let sh6 = wb6.sheet_mut(0);
    sh6.set(0, 0, text("Dept"));
    sh6.set(0, 1, text("Sales"));
    sh6.set(1, 0, text("North"));
    sh6.set(1, 1, num(10.0));
    sh6.set(2, 0, text("North"));
    sh6.set(2, 1, num(20.0));
    let (r, c, d) = as_arr(eval(&wb6, "=GROUPBY(A1:A3,B1:B3,VSTACK(SUM,COUNT),3,0)"));
    assert_eq!((r, c), (3, 3));
    assert_eq!(
        d,
        vec![
            FValue::text("Dept"),
            FValue::text(""),
            FValue::text("Sales"),
            FValue::text("North"),
            FValue::text("SUM"),
            FValue::Number(30.0),
            FValue::text("North"),
            FValue::text("COUNT"),
            FValue::Number(2.0),
        ]
    );

    // (f) MODE.SNGL eta-reduced builtin works in GROUPBY
    let mut wb7 = Workbook::new_blank();
    let sh7 = wb7.sheet_mut(0);
    for (r, (g, v)) in [("A", 5.0), ("A", 7.0), ("A", 5.0), ("B", 9.0), ("B", 9.0)]
        .into_iter()
        .enumerate()
    {
        sh7.set(r as u32, 0, text(g));
        sh7.set(r as u32, 1, num(v));
    }
    let (r, c, d) = as_arr(eval(&wb7, "=GROUPBY(A1:A5,B1:B5,MODE.SNGL,0,0)"));
    assert_eq!((r, c), (2, 2));
    assert_eq!(d[0], FValue::text("A"));
    assert_eq!(d[1], FValue::Number(5.0));
    assert_eq!(d[2], FValue::text("B"));
    assert_eq!(d[3], FValue::Number(9.0));
    // Also supports _xleta._xlfn.MODE.SNGL prefix form
    let (r2, c2, d2) = as_arr(eval(&wb7, "=GROUPBY(A1:A5,B1:B5,_xleta._xlfn.MODE.SNGL,0,0)"));
    assert_eq!((r2, c2), (2, 2));
    assert_eq!(d2, d);
}

#[test]
fn da29_bool_arg_error_propagation() {
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, num(1.0));
    wb.sheet_mut(0).set(1, 0, num(2.0));

    assert_eq!(
        eval(&wb, "=UNIQUE(A1:A2,1/0)"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval(&wb, "=UNIQUE(A1:A2,FALSE,\"bad\")"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval(&wb, "=SORT(A1:A2,1,1,1/0)"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval(&wb, "=SORT(A1:A2,1,1,\"bad\")"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval(&wb, "=RANDARRAY(2,2,0,1,1/0)"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval(&wb, "=RANDARRAY(2,2,0,1,\"bad\")"),
        FValue::Error(ErrKind::Value)
    );
}

#[test]
fn lr27_getpivotdata_propagates_error_arguments() {
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(0, 0, num(1.0));

    // Error in data_field, pivot_table, field, or item must propagate instead of #REF!
    assert_eq!(
        eval(&wb, "=GETPIVOTDATA(1/0,A1)"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval(&wb, "=GETPIVOTDATA(\"Sales\",1/0)"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval(&wb, "=GETPIVOTDATA(\"Sales\",A1,1/0,\"East\")"),
        FValue::Error(ErrKind::Div0)
    );
    assert_eq!(
        eval(&wb, "=GETPIVOTDATA(\"Sales\",A1,\"Region\",#N/A)"),
        FValue::Error(ErrKind::Na)
    );
    // Normal non-pivot cell still returns #REF!
    assert_eq!(
        eval(&wb, "=GETPIVOTDATA(\"Sales\",A1)"),
        FValue::Error(ErrKind::Ref)
    );
}

#[test]
fn da1_da2_da3_spill_integration_recalc() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, text("Apple"));
    sh.set(1, 0, text("apple"));
    sh.set(0, 2, form("=UNIQUE(A1:A2,FALSE,TRUE)"));
    sh.set(2, 2, form("=FILTER(A1:A2,A1:A2=\"none\")"));
    formula::recalc_all(&mut wb);
    let sh = wb.sheet(0);
    assert_eq!(sh.value(0, 2), Value::Error(ErrKind::Calc));
    assert_eq!(sh.value(2, 2), Value::Error(ErrKind::Calc));
}
