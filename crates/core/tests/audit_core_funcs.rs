//! Wave 2a regression suite for `functions.rs`, `value.rs`, `func_id.rs`, and `fncat.rs`.
//! Covers every Excel-16-verified Wave 2a item from the consolidated formula audit (#13 / #36).

use sheetcore::formula::{Arg, ErrKind, FValue, eval_formula, fncat, functions};
use sheetcore::model::{Cell, DateSystem, Value, Workbook};

fn set_val(wb: &mut Workbook, r: u32, c: u32, v: Value) {
    wb.sheets[0].set(r, c, Cell { value: v, formula: None });
}

fn set_formula(wb: &mut Workbook, r: u32, c: u32, f: &str) {
    wb.sheets[0].set(r, c, Cell { value: Value::Empty, formula: Some(f.into()) });
}

fn assert_num(got: FValue, want: f64, ctx: &str) {
    match got {
        FValue::Number(n) => assert!(
            (n - want).abs() <= 1e-9 * want.abs().max(1.0),
            "{ctx}: expected {want}, got {n}"
        ),
        other => panic!("{ctx}: expected Number({want}), got {other:?}"),
    }
}

fn assert_text(got: FValue, want: &str, ctx: &str) {
    match got {
        FValue::Text(s) => assert_eq!(s.as_ref(), want, "{ctx}"),
        other => panic!("{ctx}: expected Text({want:?}), got {other:?}"),
    }
}

fn assert_bool(got: FValue, want: bool, ctx: &str) {
    assert_eq!(got, FValue::Bool(want), "{ctx}");
}

fn assert_err(got: FValue, want: ErrKind, ctx: &str) {
    assert_eq!(got, FValue::Error(want), "{ctx}");
}

fn assert_array(got: FValue, rows: usize, cols: usize, want: &[FValue], ctx: &str) {
    match got {
        FValue::Array(arr) => {
            assert_eq!((arr.rows, arr.cols), (rows, cols), "{ctx}: shape mismatch");
            assert_eq!(arr.data.len(), want.len(), "{ctx}: len mismatch");
            for (i, (g, w)) in arr.data.iter().zip(want.iter()).enumerate() {
                match (g, w) {
                    (FValue::Number(a), FValue::Number(b)) => assert!(
                        (a - b).abs() <= 1e-9 * b.abs().max(1.0),
                        "{ctx}[{i}]: expected {b}, got {a}"
                    ),
                    _ => assert_eq!(g, w, "{ctx}[{i}]"),
                }
            }
        }
        other => panic!("{ctx}: expected Array({rows}x{cols}), got {other:?}"),
    }
}

// =========================================================================
// 1. Criteria Engine: CA-2, CA-10, CA-25
// =========================================================================

#[test]
fn ca2_criteria_finite_untrimmed_empty_bool_error_semantics() {
    let mut wb = Workbook::new_blank();
    // A1:A4 = "INF", "NaN", "1e309", "x"
    set_val(&mut wb, 0, 0, Value::Text("INF".into()));
    set_val(&mut wb, 1, 0, Value::Text("NaN".into()));
    set_val(&mut wb, 2, 0, Value::Text("1e309".into()));
    set_val(&mut wb, 3, 0, Value::Text("x".into()));

    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(A1:A4,"INF")"#), 1.0, "INF text");
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(A1:A4,"NaN")"#), 1.0, "NaN text");
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(A1:A4,"<>NaN")"#), 3.0, "<>NaN");
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(A1:A4,"1e309")"#), 1.0, "1e309 text");

    // B1=blank, B2="", B3="x"
    set_val(&mut wb, 1, 1, Value::Text("".into()));
    set_val(&mut wb, 2, 1, Value::Text("x".into()));
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(B1:B3,"=")"#), 1.0, "EmptyOnly =");
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(B1:B3,"<>")"#), 2.0, "NonEmpty <>");
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(B1:B3,"")"#), 2.0, "BlankOrEmptyStr");

    // Whitespace criterion must NOT be trimmed to blank
    // C1=" ", C2=blank; D1=10, D2=20
    set_val(&mut wb, 0, 2, Value::Text(" ".into()));
    set_val(&mut wb, 0, 3, Value::Number(10.0));
    set_val(&mut wb, 1, 3, Value::Number(20.0));
    assert_num(eval_formula(&wb, 0, r#"=SUMIF(C1:C2," ",D1:D2)"#), 10.0, "space crit untrimmed");

    // Typed Bool & Error criteria never conflate with text
    // E1=TRUE, E2="TRUE", F1=#N/A, F2="#N/A"
    set_val(&mut wb, 0, 4, Value::Bool(true));
    set_val(&mut wb, 1, 4, Value::Text("TRUE".into()));
    set_val(&mut wb, 0, 5, Value::Error(ErrKind::Na));
    set_val(&mut wb, 1, 5, Value::Text("#N/A".into()));
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(E1:E2,"TRUE")"#), 1.0, "bool crit matches only Bool");
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(E1:E2,"<>TRUE")"#), 1.0, "<>TRUE excludes Bool only");
    assert_num(eval_formula(&wb, 0, r##"=COUNTIF(F1:F2,"#N/A")"##), 1.0, "error text crit matches only Error");
    assert_num(
        functions::call(
            "COUNTIF",
            &[
                Arg::Range {
                    values: std::sync::Arc::new(vec![
                        FValue::Error(ErrKind::Na),
                        FValue::Text("#N/A".into()),
                    ]),
                    rows: 2,
                    cols: 1,
                },
                Arg::Val(FValue::Error(ErrKind::Na)),
            ],
        ),
        1.0,
        "typed Error crit matches only Error",
    );

    // Blank criterion cell coerces to 0
    assert_num(
        functions::call(
            "COUNTIF",
            &[
                Arg::Range {
                    values: std::sync::Arc::new(vec![
                        FValue::Number(0.0),
                        FValue::Text("".into()),
                        FValue::Empty,
                    ]),
                    rows: 3,
                    cols: 1,
                },
                Arg::Val(FValue::Empty),
            ],
        ),
        1.0,
        "blank criterion coerces to 0",
    );

    // Array criteria lifting in general path
    assert_array(
        functions::call(
            "COUNTIF",
            &[
                Arg::Range {
                    values: std::sync::Arc::new(vec![
                        FValue::Text("a".into()),
                        FValue::Text("b".into()),
                        FValue::Text("a".into()),
                    ]),
                    rows: 3,
                    cols: 1,
                },
                Arg::Range {
                    values: std::sync::Arc::new(vec![
                        FValue::Text("a".into()),
                        FValue::Text("b".into()),
                    ]),
                    rows: 1,
                    cols: 2,
                },
            ],
        ),
        1,
        2,
        &[FValue::Number(2.0), FValue::Number(1.0)],
        "COUNTIF array criteria",
    );
}

#[test]
fn ca10_and_ca25_exact_float_and_tilde_wildcards() {
    let mut wb = Workbook::new_blank();
    set_val(&mut wb, 0, 0, Value::Number(1e-17));
    set_val(&mut wb, 1, 0, Value::Number(0.0));
    assert_num(eval_formula(&wb, 0, "=COUNTIF(A1:A1,0)"), 0.0, "1E-17 != 0");
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(A1:A1,"<>0")"#), 1.0, "1E-17 <> 0");
    assert_num(eval_formula(&wb, 0, "=COUNTIF(A1:A2,0)"), 1.0, "only exact 0 matches");

    // Excel 16 counts both values at 15-digit criteria precision.
    let eps_range = Arg::Range {
        values: std::sync::Arc::new(vec![
            FValue::Number(1.0),
            FValue::Number(1.0 + f64::EPSILON),
        ]),
        rows: 2,
        cols: 1,
    };
    assert_num(
        functions::call("COUNTIF", &[eps_range, Arg::Val(FValue::Number(1.0))]),
        2.0,
        "COUNTIF(1+EPS,1)",
    );

    // P1-15 (Excel 16): COUNTIF wildcard mode activates ONLY when `*` or `?` is present;
    // when active, `~` escapes ANY following char (so "a~b*" matches "ab", NOT "a~b").
    set_val(&mut wb, 0, 1, Value::Text("a~b".into()));
    set_val(&mut wb, 1, 1, Value::Text("ab".into()));
    set_val(&mut wb, 2, 1, Value::Text("a*b".into()));
    set_val(&mut wb, 3, 1, Value::Text("a?b".into()));
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(B1:B4,"a~b")"#), 1.0, "a~b literal");
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(B1:B1,"a~b*")"#), 0.0, "a~b* does not match a~b");
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(B2:B2,"a~b*")"#), 1.0, "a~b* escapes b -> matches ab");
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(B1:B4,"a~*b")"#), 1.0, "a~*b escapes star");
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(B1:B4,"a~?b")"#), 1.0, "a~?b escapes qmark");
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(B1:B4,"a~~b")"#), 0.0, "a~~b literal (no * or ?)");
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(B1:B4,"a~~b*")"#), 1.0, "a~~b* escapes tilde");
}

// =========================================================================
// 2. Math & Stat: CA-3, CA-4, CA-6, CA-8, CA-21, CA-24
// =========================================================================

#[test]
fn ca3_floor_ceiling_mround_precision_and_signs() {
    let wb = Workbook::new_blank();
    assert_num(eval_formula(&wb, 0, "=FLOOR(0.3,0.1)"), 0.3, "FLOOR(0.3,0.1)");
    assert_num(eval_formula(&wb, 0, "=FLOOR(-5,2)"), -6.0, "FLOOR(-5,2)");
    assert_num(eval_formula(&wb, 0, "=FLOOR(-5,-2)"), -4.0, "FLOOR(-5,-2)");
    assert_err(eval_formula(&wb, 0, "=FLOOR(5,-2)"), ErrKind::Num, "FLOOR(5,-2)");

    assert_num(eval_formula(&wb, 0, "=CEILING(0.1+0.2,0.1)"), 0.3, "CEILING(0.1+0.2,0.1)");
    assert_num(eval_formula(&wb, 0, "=CEILING(-5,2)"), -4.0, "CEILING(-5,2)");
    assert_num(eval_formula(&wb, 0, "=CEILING(-5,-2)"), -6.0, "CEILING(-5,-2)");
    assert_err(eval_formula(&wb, 0, "=CEILING(5,-2)"), ErrKind::Num, "CEILING(5,-2)");

    assert_num(eval_formula(&wb, 0, "=MROUND(0.15,0.1)"), 0.2, "MROUND(0.15,0.1)");
    assert_num(eval_formula(&wb, 0, "=MROUND(-10,-3)"), -9.0, "MROUND(-10,-3)");
    assert_err(eval_formula(&wb, 0, "=MROUND(10,-3)"), ErrKind::Num, "MROUND(10,-3)");
    assert_err(eval_formula(&wb, 0, "=MROUND(-10,3)"), ErrKind::Num, "MROUND(-10,3)");
}

#[test]
fn ca4_direct_scalar_coercion_vs_range_ignore() {
    let mut wb = Workbook::new_blank();
    set_val(&mut wb, 0, 0, Value::Text("5".into()));
    set_val(&mut wb, 1, 0, Value::Bool(true));
    set_val(&mut wb, 2, 0, Value::Number(10.0));

    assert_num(eval_formula(&wb, 0, r#"=AVERAGE("5",TRUE)"#), 3.0, "AVERAGE direct");
    assert_err(eval_formula(&wb, 0, r#"=AVERAGE(10,"abc")"#), ErrKind::Value, "AVERAGE bad text");
    assert_num(eval_formula(&wb, 0, "=MAX(-5,FALSE)"), 0.0, "MAX direct FALSE");
    assert_num(eval_formula(&wb, 0, "=MIN(5,TRUE)"), 1.0, "MIN direct TRUE");
    assert_num(eval_formula(&wb, 0, r#"=COUNT("5","3.14",TRUE)"#), 3.0, "COUNT direct");
    assert_num(eval_formula(&wb, 0, r#"=COUNT("abc",1)"#), 1.0, "COUNT ignores bad text");

    // Ranges still ignore text and bools
    assert_num(eval_formula(&wb, 0, "=AVERAGE(A1:A3)"), 10.0, "AVERAGE range ignores text/bool");
    assert_num(eval_formula(&wb, 0, "=COUNT(A1:A3)"), 1.0, "COUNT range ignores text/bool");
    assert_num(eval_formula(&wb, 0, "=MAX(-5,A1:A2)"), -5.0, "MAX range ignores text/bool");
    assert_num(eval_formula(&wb, 0, "=MIN(5,A1:A2)"), 5.0, "MIN range ignores text/bool");
}

#[test]
fn ca6_ca8_ca21_ca24_stats_and_math_edges() {
    let mut wb = Workbook::new_blank();
    // CA-6 paired numbers
    set_val(&mut wb, 0, 0, Value::Number(1.0));
    set_val(&mut wb, 1, 0, Value::Text("".into()));
    set_val(&mut wb, 2, 0, Value::Number(3.0));
    set_val(&mut wb, 3, 0, Value::Number(4.0));
    set_val(&mut wb, 0, 1, Value::Number(10.0));
    set_val(&mut wb, 1, 1, Value::Number(20.0));
    set_val(&mut wb, 2, 1, Value::Number(30.0));
    set_val(&mut wb, 3, 1, Value::Number(40.0));
    assert_num(eval_formula(&wb, 0, "=SLOPE(B1:B4,A1:A4)"), 10.0, "SLOPE skips unpaired");
    assert_num(eval_formula(&wb, 0, "=INTERCEPT(B1:B4,A1:A4)"), 0.0, "INTERCEPT skips unpaired");
    assert_num(eval_formula(&wb, 0, "=CORREL(A1:A4,B1:B4)"), 1.0, "CORREL skips unpaired");
    assert_err(eval_formula(&wb, 0, "=CORREL({1;2;3},{10;20;30;40})"), ErrKind::Na, "CORREL len mismatch");

    // CA-8 array lifting
    for i in 0..5u32 {
        set_val(&mut wb, i, 2, Value::Number((i + 1) as f64 * 10.0)); // C1:C5 = 10..50
    }
    assert_num(eval_formula(&wb, 0, "=SUM(LARGE(C1:C5,{1,2,3}))"), 120.0, "SUM(LARGE array)");
    assert_array(
        eval_formula(&wb, 0, "=SMALL(C1:C5,{1;2})"),
        2,
        1,
        &[FValue::Number(10.0), FValue::Number(20.0)],
        "SMALL array",
    );
    assert_array(
        eval_formula(&wb, 0, "=PERCENTILE.INC(C1:C5,{0.25,0.5,0.75})"),
        1,
        3,
        &[FValue::Number(20.0), FValue::Number(30.0), FValue::Number(40.0)],
        "PERCENTILE.INC array",
    );
    assert_array(
        eval_formula(&wb, 0, "=QUARTILE.INC(C1:C5,{0,2,4})"),
        1,
        3,
        &[FValue::Number(10.0), FValue::Number(30.0), FValue::Number(50.0)],
        "QUARTILE.INC array",
    );
    assert_array(
        eval_formula(&wb, 0, "=RANK.EQ(C1:C5,C1:C5)"),
        5,
        1,
        &[
            FValue::Number(5.0),
            FValue::Number(4.0),
            FValue::Number(3.0),
            FValue::Number(2.0),
            FValue::Number(1.0),
        ],
        "RANK.EQ array",
    );

    // CA-21 no 1e-12 tolerance in RANK / MODE
    set_val(&mut wb, 0, 3, Value::Number(0.0));
    set_val(&mut wb, 1, 3, Value::Number(1e-13));
    assert_num(eval_formula(&wb, 0, "=RANK(1E-13,D1:D2,1)"), 2.0, "RANK exact float");
    assert_err(eval_formula(&wb, 0, "=MODE(1E-13,2E-13)"), ErrKind::Na, "MODE exact float");

    // CA-24 ROUND/ROUNDUP extreme digits, HARMEAN/GCD/LCM #NUM!, COUNTA(1,,3)
    assert_num(eval_formula(&wb, 0, "=ROUND(1.23,310)"), 1.23, "ROUND(1.23,310)");
    assert_num(eval_formula(&wb, 0, "=ROUND(1E300,-310)"), 0.0, "ROUND(1E300,-310)");
    assert_num(eval_formula(&wb, 0, "=ROUND(1E300,100)"), 1e300, "ROUND(1E300,100)");
    assert_num(eval_formula(&wb, 0, "=ROUNDUP(1.23,310)"), 1.23, "ROUNDUP(1.23,310)");
    assert_err(eval_formula(&wb, 0, "=HARMEAN(-1,2)"), ErrKind::Num, "HARMEAN neg");
    assert_err(eval_formula(&wb, 0, "=GCD(-4,6)"), ErrKind::Num, "GCD neg");
    assert_err(eval_formula(&wb, 0, "=LCM(-4,6)"), ErrKind::Num, "LCM neg");
    assert_err(eval_formula(&wb, 0, "=GCD(1E20,2)"), ErrKind::Num, "GCD > 2^53");
    assert_num(eval_formula(&wb, 0, "=COUNTA(1,,3)"), 3.0, "COUNTA(1,,3)");
}

// =========================================================================
// 3. Lookup/Ref general paths: LR-1..4, LR-6..8, LR-13..15
// =========================================================================

#[test]
fn lr1_lr2_lr8_lr15_vlookup_hlookup_match_general_paths() {
    let mut wb = Workbook::new_blank();
    // E1:E2 = "a", "c"; F1 is blank
    set_val(&mut wb, 0, 4, Value::Text("a".into()));
    set_val(&mut wb, 1, 4, Value::Text("c".into()));

    // LR-1 array lifting on lookup_value and col/row_index_num
    assert_array(
        eval_formula(&wb, 0, r#"=VLOOKUP(E1:E2,{"a",10,100;"b",20,200;"c",30,300},2,FALSE)"#),
        2,
        1,
        &[FValue::Number(10.0), FValue::Number(30.0)],
        "VLOOKUP array key",
    );
    assert_array(
        eval_formula(&wb, 0, r#"=VLOOKUP("a",{"a",10,100;"b",20,200},{2,3},FALSE)"#),
        1,
        2,
        &[FValue::Number(10.0), FValue::Number(100.0)],
        "VLOOKUP array col_idx",
    );
    assert_array(
        eval_formula(&wb, 0, r#"=HLOOKUP({"a","c"},{"a","b","c";10,20,30},2,FALSE)"#),
        1,
        2,
        &[FValue::Number(10.0), FValue::Number(30.0)],
        "HLOOKUP array key",
    );
    assert_array(
        eval_formula(&wb, 0, r#"=MATCH(E1:E2,{"a";"b";"c"},0)"#),
        2,
        1,
        &[FValue::Number(1.0), FValue::Number(3.0)],
        "MATCH array key",
    );

    // LR-2 blank key coerces to 0, blank table cells never match
    set_val(&mut wb, 0, 0, Value::Number(0.0));
    set_val(&mut wb, 0, 1, Value::Text("zero".into()));
    set_val(&mut wb, 1, 0, Value::Number(1.0));
    set_val(&mut wb, 1, 1, Value::Text("one".into()));
    assert_text(
        eval_formula(&wb, 0, "=VLOOKUP(F1,OFFSET(A1,0,0,2,2),2,FALSE)"),
        "zero",
        "VLOOKUP blank key matches 0",
    );

    // C1:D3 = {1,"one"; (blank),"BLANK"; 2,"two"}
    set_val(&mut wb, 0, 2, Value::Number(1.0));
    set_val(&mut wb, 0, 3, Value::Text("one".into()));
    set_val(&mut wb, 1, 3, Value::Text("BLANK".into()));
    set_val(&mut wb, 2, 2, Value::Number(2.0));
    set_val(&mut wb, 2, 3, Value::Text("two".into()));
    assert_err(
        eval_formula(&wb, 0, "=VLOOKUP(F1,OFFSET(C1,0,0,3,2),2,FALSE)"),
        ErrKind::Na,
        "VLOOKUP blank key never matches blank cell",
    );
    assert_err(
        eval_formula(&wb, 0, r#"=MATCH("",OFFSET(C1,0,0,3,1),0)"#),
        ErrKind::Na,
        "MATCH empty str never matches blank cell",
    );
    assert_err(
        eval_formula(&wb, 0, "=MATCH(0,OFFSET(C1,0,0,3,1),0)"),
        ErrKind::Na,
        "MATCH 0 never matches blank cell",
    );

    // LR-8 MATCH rejects 2D lookup_array
    assert_err(eval_formula(&wb, 0, "=MATCH(2,{1,2;3,4},0)"), ErrKind::Na, "MATCH 2D #N/A");

    // LR-15 col_idx validation, range_lookup error prop, MATCH blank 3rd arg -> 0
    assert_err(eval_formula(&wb, 0, "=VLOOKUP(1,{1,10;2,20},0,FALSE)"), ErrKind::Value, "col_idx 0");
    assert_err(eval_formula(&wb, 0, r#"=VLOOKUP(1,{1,10;2,20},"bad",FALSE)"#), ErrKind::Value, "col_idx text");
    assert_err(eval_formula(&wb, 0, "=VLOOKUP(1,{1,10;2,20},5,FALSE)"), ErrKind::Ref, "col_idx > cols");
    assert_err(eval_formula(&wb, 0, r#"=VLOOKUP(1,{1,10;2,20},2,"bad")"#), ErrKind::Value, "bad range_lookup");
    assert_err(eval_formula(&wb, 0, "=VLOOKUP(1,{1,10;2,20},2,1/0)"), ErrKind::Div0, "err range_lookup");
    assert_num(eval_formula(&wb, 0, "=MATCH(2,{3;1;2},)"), 3.0, "MATCH blank 3rd arg exact");
    assert_num(eval_formula(&wb, 0, "=MATCH(2,{3;1;2},F1)"), 3.0, "MATCH blank cell 3rd arg exact");
}

#[test]
fn lr3_lr4_lr6_lr7_lr13_lr14_lookup_choose_rows_index() {
    let mut wb = Workbook::new_blank();
    // A1:B3 = {10,"Ten"; 20,"Twenty"; 30,"Thirty"}
    set_val(&mut wb, 0, 0, Value::Number(10.0));
    set_val(&mut wb, 0, 1, Value::Text("Ten".into()));
    set_val(&mut wb, 1, 0, Value::Number(20.0));
    set_val(&mut wb, 1, 1, Value::Text("Twenty".into()));
    set_val(&mut wb, 2, 0, Value::Number(30.0));
    set_val(&mut wb, 2, 1, Value::Text("Thirty".into()));

    // LR-3 LOOKUP array form, blanks, cross-type, error key, unsorted binary search, array key
    assert_text(eval_formula(&wb, 0, "=LOOKUP(25,A1:B3)"), "Twenty", "LOOKUP vertical array form");
    assert_text(
        eval_formula(&wb, 0, r#"=LOOKUP(25,{10,20,30;"Ten","Twenty","Thirty"})"#),
        "Twenty",
        "LOOKUP horizontal array form",
    );
    // Trailing blanks in A1:A5 / B1:B5
    set_val(&mut wb, 3, 1, Value::Text("d".into()));
    set_val(&mut wb, 4, 1, Value::Text("e".into()));
    assert_text(eval_formula(&wb, 0, "=LOOKUP(25,A1:A5,B1:B5)"), "Twenty", "LOOKUP ignores trailing blanks");
    assert_err(eval_formula(&wb, 0, r#"=LOOKUP("x",A1:A2,B1:B2)"#), ErrKind::Na, "LOOKUP cross-type");
    assert_err(eval_formula(&wb, 0, "=LOOKUP(1/0,A1:A2,B1:B2)"), ErrKind::Div0, "LOOKUP error key");
    assert_text(
        eval_formula(&wb, 0, r#"=LOOKUP(25,{10;50;20},{"a";"b";"c"})"#),
        "a",
        "LOOKUP binary search on unsorted",
    );
    assert_array(
        eval_formula(&wb, 0, "=LOOKUP({15;25},A1:B3)"),
        2,
        1,
        &[FValue::Text("Ten".into()), FValue::Text("Twenty".into())],
        "LOOKUP array key",
    );

    // LR-4 CHOOSE full range return, array index_num lifting, out-of-range #VALUE!
    // C1:C3 = {1;2;3}, D1:D3 = {10;20;30}
    set_val(&mut wb, 0, 2, Value::Number(1.0));
    set_val(&mut wb, 1, 2, Value::Number(2.0));
    set_val(&mut wb, 2, 2, Value::Number(3.0));
    set_val(&mut wb, 0, 3, Value::Number(10.0));
    set_val(&mut wb, 1, 3, Value::Number(20.0));
    set_val(&mut wb, 2, 3, Value::Number(30.0));
    assert_num(eval_formula(&wb, 0, "=SUM(CHOOSE(1,C1:C3,D1:D3))"), 6.0, "SUM(CHOOSE range)");
    assert_num(
        eval_formula(&wb, 0, "=VLOOKUP(20,CHOOSE({1,2},D1:D3,C1:C3),2,FALSE)"),
        2.0,
        "VLOOKUP(CHOOSE({1,2},...))",
    );
    assert_err(eval_formula(&wb, 0, r#"=CHOOSE(5,"a","b")"#), ErrKind::Value, "CHOOSE out of range");
    assert_err(eval_formula(&wb, 0, r#"=CHOOSE(0,"a","b")"#), ErrKind::Value, "CHOOSE 0");

    // LR-6 ROWS / COLUMNS error propagation
    assert_err(eval_formula(&wb, 0, "=ROWS(1/0)"), ErrKind::Div0, "ROWS(1/0)");
    assert_err(eval_formula(&wb, 0, "=COLUMNS(1/0)"), ErrKind::Div0, "COLUMNS(1/0)");

    // LR-7, LR-13, LR-14 INDEX general path
    assert_array(
        eval_formula(&wb, 0, "=INDEX({1,2,3;4,5,6;7,8,9;10,11,12},{1;3},{2,3})"),
        2,
        2,
        &[
            FValue::Number(2.0),
            FValue::Number(3.0),
            FValue::Number(8.0),
            FValue::Number(9.0),
        ],
        "INDEX array row/col lifting",
    );
    assert_err(eval_formula(&wb, 0, "=INDEX({1,2,3;4,5,6;7,8,9},2)"), ErrKind::Ref, "INDEX 2-arg 2D #REF!");
    assert_err(eval_formula(&wb, 0, "=INDEX({1,2,3;4,5,6;7,8,9},0)"), ErrKind::Ref, "INDEX 2-arg 2D row 0 #REF!");
    assert_err(eval_formula(&wb, 0, "=INDEX({10,20,30},3,)"), ErrKind::Ref, "INDEX(row,3,) #REF!");
    assert_err(eval_formula(&wb, 0, "=INDEX({1,2;3,4},1,1,2)"), ErrKind::Ref, "INDEX area_num > 1");
    assert_err(eval_formula(&wb, 0, "=INDEX({1,2;3,4},1,1,0)"), ErrKind::Value, "INDEX area_num 0");
    assert_err(eval_formula(&wb, 0, "=INDEX({1,2;3,4},1,1,)"), ErrKind::Value, "INDEX area_num empty");
}

// =========================================================================
// 4. Logic, Text, Date, Financial, Info: TDF-1..7, 10, 17, 18, 19, 21, 23, 28
// =========================================================================

#[test]
fn tdf1_tdf2_switch_and_or_xor() {
    let mut wb = Workbook::new_blank();
    set_val(&mut wb, 0, 0, Value::Bool(true));
    set_val(&mut wb, 1, 0, Value::Text("note".into()));
    set_val(&mut wb, 2, 0, Value::Bool(true));

    // TDF-1 SWITCH
    assert_err(eval_formula(&wb, 0, r#"=SWITCH(1/0,1,"a","fb")"#), ErrKind::Div0, "SWITCH arg0 err");
    assert_array(
        eval_formula(&wb, 0, r#"=SWITCH({1;2;3},1,"a",2,"b","c")"#),
        3,
        1,
        &[
            FValue::Text("a".into()),
            FValue::Text("b".into()),
            FValue::Text("c".into()),
        ],
        "SWITCH array lift",
    );

    // TDF-2 AND/OR/XOR
    assert_bool(eval_formula(&wb, 0, "=AND(A1:A3)"), true, "AND ignores text in range");
    assert_bool(eval_formula(&wb, 0, "=OR(A1:A3)"), true, "OR ignores text in range");
    assert_bool(eval_formula(&wb, 0, "=XOR(A1:A3)"), false, "XOR ignores text in range");
    assert_err(eval_formula(&wb, 0, "=AND(FALSE,1/0)"), ErrKind::Div0, "AND does not swallow later error");
    assert_err(eval_formula(&wb, 0, "=OR(TRUE,1/0)"), ErrKind::Div0, "OR does not swallow later error");
    assert_err(eval_formula(&wb, 0, "=XOR(B1:B3)"), ErrKind::Value, "XOR(blanks) #VALUE!");
    assert_bool(eval_formula(&wb, 0, "=AND(TRUE,)"), false, "AND(TRUE,) = FALSE");
    assert_bool(eval_formula(&wb, 0, r#"=AND(TRUE,"bad")"#), true, "AND(TRUE,bad) = TRUE");
    assert_err(eval_formula(&wb, 0, r#"=AND("bad")"#), ErrKind::Value, "AND(bad) = #VALUE!");
}

#[test]
fn tdf3_tdf17_tdf18_tdf19_text_and_info() {
    let mut wb = Workbook::new_blank();
    set_val(&mut wb, 0, 0, Value::Text("x".into()));
    set_val(&mut wb, 1, 0, Value::Text("y".into()));
    set_val(&mut wb, 0, 1, Value::Number(1.0));
    set_val(&mut wb, 1, 1, Value::Number(2.0));

    // TDF-3 & TDF-28 CONCAT / CONCATENATE / TEXTJOIN
    assert_err(eval_formula(&wb, 0, r#"=CONCAT("a",1/0)"#), ErrKind::Div0, "CONCAT error prop");
    assert_err(eval_formula(&wb, 0, r#"=TEXTJOIN(",",TRUE,"a",1/0,"b")"#), ErrKind::Div0, "TEXTJOIN error prop");
    assert_text(
        eval_formula(&wb, 0, r#"=TEXTJOIN({",",";"},TRUE,{"a","b","c"})"#),
        "a,b;c",
        "TEXTJOIN array delims",
    );
    assert_array(
        eval_formula(&wb, 0, r#"=CONCATENATE(A1:A2,"-",B1:B2)"#),
        2,
        1,
        &[FValue::Text("x-1".into()), FValue::Text("y-2".into())],
        "CONCATENATE element-wise broadcast",
    );
    assert_err(eval_formula(&wb, 0, r#"=CONCATENATE("a",1/0)"#), ErrKind::Div0, "CONCATENATE error prop");

    // TDF-17 LEFT/RIGHT/MID/REPLACE/SUBSTITUTE/FIND/SEARCH strict validation
    assert_err(eval_formula(&wb, 0, r#"=LEFT("abc",-1)"#), ErrKind::Value, "LEFT neg");
    assert_text(eval_formula(&wb, 0, r#"=LEFT("abc",)"#), "", "LEFT empty 2nd arg");
    assert_text(eval_formula(&wb, 0, r#"=LEFT("abc")"#), "a", "LEFT omitted 2nd arg");
    assert_err(eval_formula(&wb, 0, r#"=RIGHT("abc",-1)"#), ErrKind::Value, "RIGHT neg");
    assert_text(eval_formula(&wb, 0, r#"=RIGHT("abc",)"#), "", "RIGHT empty 2nd arg");
    assert_err(eval_formula(&wb, 0, r#"=MID("abc",0,1)"#), ErrKind::Value, "MID start 0");
    assert_err(eval_formula(&wb, 0, r#"=MID("abc",1,-1)"#), ErrKind::Value, "MID neg len");
    assert_err(eval_formula(&wb, 0, r#"=REPLACE("abc",0,1,"x")"#), ErrKind::Value, "REPLACE start 0");
    assert_err(eval_formula(&wb, 0, r#"=REPLACE("abc",1,-1,"x")"#), ErrKind::Value, "REPLACE neg len");
    assert_err(eval_formula(&wb, 0, r#"=SUBSTITUTE("aaa","a","b",0)"#), ErrKind::Value, "SUBSTITUTE inst 0");
    assert_err(eval_formula(&wb, 0, r#"=SUBSTITUTE("aaa","a","b",)"#), ErrKind::Value, "SUBSTITUTE empty inst");
    assert_err(eval_formula(&wb, 0, r#"=FIND("a","abc",)"#), ErrKind::Value, "FIND empty start");
    assert_err(eval_formula(&wb, 0, r#"=SEARCH("a","abc",)"#), ErrKind::Value, "SEARCH empty start");
    assert_err(eval_formula(&wb, 0, r#"=SEARCH("a~b","a~b")"#), ErrKind::Value, "SEARCH ~b escapes b (P1-15)");
    assert_num(eval_formula(&wb, 0, r#"=SEARCH("a~b","ab")"#), 1.0, "SEARCH ~b matches b (P1-15)");

    // TDF-18 TRIM preserves \n, \t, NBSP; strips ASCII 0x20 & U+3000
    assert_text(eval_formula(&wb, 0, r#"=TRIM("  hello   world  ")"#), "hello world", "TRIM ascii");
    assert_text(
        eval_formula(&wb, 0, r#"=TRIM("  a"&CHAR(10)&"b"&CHAR(9)&"c  ")"#),
        "a\nb\tc",
        "TRIM preserves newline/tab",
    );
    assert_text(
        eval_formula(&wb, 0, r#"=TRIM("  a"&UNICHAR(160)&"b  ")"#),
        "a\u{00A0}b",
        "TRIM preserves NBSP",
    );
    assert_text(eval_formula(&wb, 0, "=TRIM(\"\u{3000}中文\u{3000}\")"), "中文", "TRIM strips U+3000");

    // TDF-19 T / ISEVEN / ISODD
    assert_err(eval_formula(&wb, 0, "=T(1/0)"), ErrKind::Div0, "T(1/0)");
    assert_err(eval_formula(&wb, 0, "=ISEVEN(1/0)"), ErrKind::Div0, "ISEVEN(1/0)");
    assert_err(eval_formula(&wb, 0, r#"=ISEVEN("abc")"#), ErrKind::Value, "ISEVEN bad text");
    assert_err(eval_formula(&wb, 0, "=ISEVEN(TRUE)"), ErrKind::Value, "ISEVEN(TRUE)");
    assert_err(eval_formula(&wb, 0, "=ISODD(TRUE)"), ErrKind::Value, "ISODD(TRUE)");
    assert_bool(eval_formula(&wb, 0, "=ISEVEN(1E+20)"), true, "ISEVEN(1E+20)");
    assert_bool(eval_formula(&wb, 0, "=ISODD(1E+20)"), false, "ISODD(1E+20)");

    // TDF-10 TYPE & TDF-28 ERROR.TYPE(#FIELD!)
    assert_num(eval_formula(&wb, 0, "=TYPE({1,2,3})"), 64.0, "TYPE array const");
    assert_num(eval_formula(&wb, 0, "=TYPE(A1:A2)"), 64.0, "TYPE multi-cell range");
    assert_num(eval_formula(&wb, 0, "=TYPE(1)"), 1.0, "TYPE number");
    assert_num(eval_formula(&wb, 0, r#"=TYPE("a")"#), 2.0, "TYPE text");
    assert_num(eval_formula(&wb, 0, "=TYPE(TRUE)"), 4.0, "TYPE bool");
    assert_num(eval_formula(&wb, 0, "=TYPE(1/0)"), 16.0, "TYPE error");
    assert_num(
        functions::call("ERROR.TYPE", &[Arg::Val(FValue::Error(ErrKind::Field))]),
        13.0,
        "ERROR.TYPE(#FIELD!) = 13",
    );
}

#[test]
fn tdf4_tdf5_tdf6_tdf7_tdf21_tdf23_tdf28_dates_text_value_and_fin() {
    let mut wb = Workbook::new_blank();

    // TDF-4 date/time text coercion + TDF-28 VALUE edges
    assert_num(eval_formula(&wb, 0, r#"=YEAR("2024-03-15")"#), 2024.0, "YEAR date text");
    assert_num(eval_formula(&wb, 0, r#"=MONTH("2024/3/15")"#), 3.0, "MONTH date text");
    assert_num(eval_formula(&wb, 0, r#"=DAY("2024年3月15日")"#), 15.0, "DAY CJK date text");
    assert_num(
        eval_formula(&wb, 0, r#"=DATEDIF("2020-01-01","2024-01-01","Y")"#),
        4.0,
        "DATEDIF date text",
    );
    assert_num(eval_formula(&wb, 0, r#"=HOUR("14:30:00")"#), 14.0, "HOUR time text");
    assert_text(
        eval_formula(&wb, 0, r#"=TEXT("2024-01-15","yyyy年m月d日")"#),
        "2024年1月15日",
        "TEXT date string",
    );
    assert_num(eval_formula(&wb, 0, r#"=VALUE("2024-01-15")"#), 45306.0, "VALUE date text");
    assert_num(eval_formula(&wb, 0, r#"=VALUE("(123.45)")"#), -123.45, "VALUE parens");
    assert_num(eval_formula(&wb, 0, "=VALUE(Z9)"), 0.0, "VALUE(blank) = 0");
    let currency = eval_formula(&wb, 0, "=DOLLAR(0,0)").display();
    let expected = if currency.contains(['￥', '¥']) { FValue::Number(100.0) } else { FValue::Error(ErrKind::Value) };
    assert_eq!(eval_formula(&wb, 0, r#"=VALUE("￥100")"#), expected, "fullwidth yen in {currency}");
    assert_num(eval_formula(&wb, 0, "=VALUE(DOLLAR(100,0))"), 100.0, "VALUE of regional currency");
    assert_num(eval_formula(&wb, 0, r#"="2024-01-15"+1"#), 45307.0, "arithmetic date text coercion");

    // TDF-5 DATEDIF
    assert_num(
        eval_formula(&wb, 0, r#"=DATEDIF(DATE(2020,1,1),DATE(2021,1,2),"YD")"#),
        1.0,
        "DATEDIF YD leap span",
    );
    assert_num(
        eval_formula(&wb, 0, r#"=DATEDIF(DATE(2021,1,1),DATE(2022,1,1),"YD")"#),
        0.0,
        "DATEDIF YD exact year",
    );
    assert_err(
        eval_formula(&wb, 0, r#"=DATEDIF(DATE(2024,5,1),DATE(2024,1,1),"D")"#),
        ErrKind::Num,
        "DATEDIF start > end",
    );

    // TDF-6 HOUR/MINUTE/SECOND & TIME
    assert_num(eval_formula(&wb, 0, "=HOUR(DATE(2024,3,1)+TIME(1,0,0))"), 1.0, "HOUR rounding");
    assert_num(eval_formula(&wb, 0, "=MINUTE(DATE(2024,3,1)+TIME(1,0,0))"), 0.0, "MINUTE rounding");
    assert_num(eval_formula(&wb, 0, "=SECOND(DATE(2024,3,1)+TIME(1,0,0))"), 0.0, "SECOND rounding");
    assert_err(eval_formula(&wb, 0, "=HOUR(-1)"), ErrKind::Num, "HOUR(-1)");
    assert_num(eval_formula(&wb, 0, "=TIME(27,0,0)"), 0.125, "TIME(27,0,0)");
    assert_num(eval_formula(&wb, 0, "=TIME(1.9,0,0)"), 1.0 / 24.0, "TIME(1.9,0,0)");
    assert_err(eval_formula(&wb, 0, "=TIME(-1,0,0)"), ErrKind::Num, "TIME(-1,0,0)");

    // TDF-7 & TDF-28 TEXT() wired to format_for_text_fn
    assert_text(eval_formula(&wb, 0, r#"=TEXT(0,"0.00;-0.00;")"#), "", "TEXT empty zero section");
    assert_text(eval_formula(&wb, 0, r#"=TEXT(123,";;;")"#), "", "TEXT ;;;");
    assert_text(eval_formula(&wb, 0, r#"=TEXT(1234.5,"")"#), "", "TEXT empty fmt");
    assert_text(eval_formula(&wb, 0, r#"=TEXT("123","0.00;-0.00;0;@")"#), "123.00", "TEXT numeric text 4-sec");
    assert_err(eval_formula(&wb, 0, r#"=TEXT(-1,"yyyy-mm-dd")"#), ErrKind::Value, "TEXT neg date #VALUE!");

    // TDF-21 & TDF-28 serial 0, max serial, EDATE < 0, WEEKNUM(1900-01-01, 21)
    assert_num(eval_formula(&wb, 0, "=YEAR(0)"), 1900.0, "YEAR(0)");
    assert_num(eval_formula(&wb, 0, "=MONTH(0)"), 1.0, "MONTH(0)");
    assert_num(eval_formula(&wb, 0, "=DAY(0)"), 0.0, "DAY(0)");
    assert_text(eval_formula(&wb, 0, r#"=TEXT(0,"yyyy-mm-dd")"#), "1900-01-00", "TEXT(0,yyyy-mm-dd)");
    assert_err(eval_formula(&wb, 0, "=YEAR(3000000)"), ErrKind::Num, "YEAR(3000000)");
    assert_err(eval_formula(&wb, 0, "=EDATE(DATE(1900,1,15),-1)"), ErrKind::Num, "EDATE < 0");
    assert_num(eval_formula(&wb, 0, "=WEEKNUM(DATE(1900,1,1),21)"), 52.0, "WEEKNUM(1900-1-1,21)");

    // 1904 date system check for WEEKNUM(..., 21)
    wb.date_system = DateSystem::D1904;
    assert_num(eval_formula(&wb, 0, "=WEEKNUM(0,21)"), 53.0, "WEEKNUM(1904-1-1,21) = 53");
    wb.date_system = DateSystem::D1900;

    // TDF-23 PMT/FV/PV/NPER normalize type != 0 => 1, SYD per > life #NUM!
    let pmt1 = eval_formula(&wb, 0, "=PMT(0.05,10,-1000,0,1)");
    let pmt2 = eval_formula(&wb, 0, "=PMT(0.05,10,-1000,0,2)");
    assert_eq!(pmt1, pmt2, "PMT type=2 equals type=1");
    let fv1 = eval_formula(&wb, 0, "=FV(0.05,10,-100,0,1)");
    let fv5 = eval_formula(&wb, 0, "=FV(0.05,10,-100,0,5)");
    assert_eq!(fv1, fv5, "FV type=5 equals type=1");
    let pv1 = eval_formula(&wb, 0, "=PV(0.05,10,-100,0,1)");
    let pv_neg = eval_formula(&wb, 0, "=PV(0.05,10,-100,0,-3)");
    assert_eq!(pv1, pv_neg, "PV type=-3 equals type=1");
    let nper1 = eval_formula(&wb, 0, "=NPER(0.05,-100,500,0,1)");
    let nper2 = eval_formula(&wb, 0, "=NPER(0.05,-100,500,0,2)");
    assert_eq!(nper1, nper2, "NPER type=2 equals type=1");
    assert_err(eval_formula(&wb, 0, "=SYD(1000,100,5,6)"), ErrKind::Num, "SYD per > life");
    assert_err(eval_formula(&wb, 0, "=SYD(1000,100,5,0)"), ErrKind::Num, "SYD per <= 0");

    // Suppress unused helper warning if any
    set_formula(&mut wb, 9, 9, "=1");
}

// =========================================================================
// 5. Catalog & Newly Wired Functions: CA-19, TDF-25, PIU-17
// =========================================================================

#[test]
fn ca19_tdf25_piu17_catalog_and_dispatch() {
    let wb = Workbook::new_blank();
    let impls = functions::implemented();
    let cat = fncat::catalog();

    for name in [
        "STDEVPA", "VARPA", "MUNIT", "REPLACEB", "DBCS", "WIDECHAR", "JIS", "BAHTTEXT", "RMB",
        "TTEST", "FTEST", "CHITEST", "TDIST",
    ] {
        assert!(impls.contains(&name), "{name} missing from IMPLEMENTED");
        assert!(cat.contains(&name), "{name} missing from fncat::catalog()");
        assert!(fncat::signature_ref(name).is_some(), "{name} missing signature");
        assert_ne!(fncat::description(name), "函数", "{name} missing description");
        assert_ne!(fncat::category(name), "其他", "{name} missing category");
    }

    for removed in ["COVARIANCE", "IMADD", "IMMUL"] {
        assert!(!impls.contains(&removed), "{removed} must be removed from IMPLEMENTED");
        assert!(!cat.contains(&removed), "{removed} must not be in catalog()");
        assert!(fncat::signature_ref(removed).is_none(), "{removed} must be removed from DOCS");
    }

    // Smoke-evaluate the newly registered extra functions through eval_formula
    assert_num(eval_formula(&wb, 0, "=STDEVPA(1,2,3)"), (2.0_f64 / 3.0).sqrt(), "STDEVPA");
    assert_num(eval_formula(&wb, 0, "=VARPA(1,2,3)"), 2.0 / 3.0, "VARPA");
    assert_array(
        eval_formula(&wb, 0, "=MUNIT(2)"),
        2,
        2,
        &[
            FValue::Number(1.0),
            FValue::Number(0.0),
            FValue::Number(0.0),
            FValue::Number(1.0),
        ],
        "MUNIT(2)",
    );
    assert_text(eval_formula(&wb, 0, r#"=REPLACEB("中文abc",1,2,"X")"#), "X文abc", "REPLACEB");
    assert_text(eval_formula(&wb, 0, r#"=DBCS("ABC")"#), "ＡＢＣ", "DBCS");
    assert_text(eval_formula(&wb, 0, r#"=WIDECHAR("ABC")"#), "ＡＢＣ", "WIDECHAR");
    assert_text(eval_formula(&wb, 0, r#"=JIS("ABC")"#), "ＡＢＣ", "JIS");
    assert_text(eval_formula(&wb, 0, "=BAHTTEXT(0)"), "ศูนย์บาทถ้วน", "BAHTTEXT(0)");
}
