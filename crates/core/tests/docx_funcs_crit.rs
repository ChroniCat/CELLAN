//! Phase 2 Bucket 2 + `value.rs` regression tests (`常用函数.docx` Excel 16 parity):
//! - P0-1 & P1-13: Strict Excel formatted-number parser in `--`/arithmetic (`FValue::to_number`) & `VALUE()`
//! - P0-2 & P1-5a: Date/formatted-number/trimmed-operator criteria in `COUNTIF`/`SUMIF`/`SUMIFS`/`COUNTIFS`
//!   (both `<256` and `>=256` rows, including cell-side formatted numeric/date equality)
//! - P1-15: Exact Excel 16 wildcard `~` rules in `VLOOKUP`, `MATCH`, `SEARCH`, `XLOOKUP(...,2)`, and `COUNTIF`/`SUMIF`
//! - P2-1: `CHAR(128..=159)` Windows-1252 glyphs & `CHAR(160)` NBSP
//! - P2-2: `TEXT()` date-string coercion before `format_for_text_fn` (including `"@"` & `"日期: @"`)
//! - P2-5a/b: Exact `TRUE`/`FALSE` without `.trim()` in `FValue::to_bool()` (`IF`/`NOT`) & `AND`/`OR`/`XOR`
//! - P2-6b: Reject `(1,1)` scalar broadcast in `SUMPRODUCT` fallback
//! - P2-7c-fn: `lift_unary` strict `args.len() == 1` arity check

use sheetcore::formula::{self, Arg, ErrKind, FValue, eval_formula, functions};
use sheetcore::model::{Cell, DateSystem, Value, Workbook};

fn set_val(wb: &mut Workbook, r: u32, c: u32, v: Value) {
    wb.sheets[0].set(r, c, Cell { value: v, formula: None });
}

fn set_formula(wb: &mut Workbook, r: u32, c: u32, f: &str) {
    wb.sheets[0].set(
        r,
        c,
        Cell {
            value: Value::Empty,
            formula: Some(f.into()),
        },
    );
}

fn assert_num(got: FValue, want: f64, ctx: &str) {
    match got {
        FValue::Number(n) => {
            assert!(
                (n - want).abs() <= 1e-9,
                "{ctx}: got {n}, want {want}"
            );
        }
        other => panic!("{ctx}: expected Number({want}), got {other:?}"),
    }
}

fn assert_err(got: FValue, want: ErrKind, ctx: &str) {
    assert_eq!(got, FValue::Error(want), "{ctx}");
}

fn assert_bool(got: FValue, want: bool, ctx: &str) {
    assert_eq!(got, FValue::Bool(want), "{ctx}");
}

fn assert_text(got: FValue, want: &str, ctx: &str) {
    assert_eq!(got, FValue::Text(want.into()), "{ctx}");
}

#[test]
fn p0_1_and_p1_13_double_unary_arithmetic_and_value_formatted_numbers() {
    let mut wb = Workbook::new_blank();

    // Valid formatted numbers in `--`, arithmetic, and `VALUE`
    assert_num(eval_formula(&wb, 0, r#"=--"1,234.56""#), 1234.56, "-- comma");
    assert_num(eval_formula(&wb, 0, r#"=--"12.5%""#), 0.125, "-- percent");
    assert_num(eval_formula(&wb, 0, r#"=--"(123.45)""#), -123.45, "-- parens");
    assert_num(eval_formula(&wb, 0, r#"=--"(1,234.56)""#), -1234.56, "-- parens comma");
    assert_num(eval_formula(&wb, 0, r#"=--"(12.5%)""#), -0.125, "-- parens percent");
    assert_num(eval_formula(&wb, 0, r#"=--"$1,234.56""#), 1234.56, "-- dollar");
    assert_num(eval_formula(&wb, 0, r#"=--"-$1,234.56""#), -1234.56, "-- neg dollar");
    assert_num(eval_formula(&wb, 0, r#"=--"$-1,234.56""#), -1234.56, "-- dollar neg");
    assert_num(eval_formula(&wb, 0, r#"=--"($1,234.56)""#), -1234.56, "-- parens dollar");
    assert_num(eval_formula(&wb, 0, r#"=--"¥1,234.56""#), 1234.56, "-- halfwidth yen");
    assert_num(eval_formula(&wb, 0, r#"=--"￥1,234.56""#), 1234.56, "-- fullwidth yen");
    assert_num(eval_formula(&wb, 0, r#"=--"1.5E3""#), 1500.0, "-- sci");
    assert_num(eval_formula(&wb, 0, r#"="1,234.56"+0"#), 1234.56, "add comma");
    assert_num(eval_formula(&wb, 0, r#"="12.5%"*100"#), 12.5, "mul percent");
    assert_num(eval_formula(&wb, 0, r#"=--"2024-01-15""#), 45306.0, "-- iso date");
    assert_num(eval_formula(&wb, 0, r#"=--"2024年1月15日""#), 45306.0, "-- cjk date");
    assert_num(eval_formula(&wb, 0, "=--TRUE"), 1.0, "-- TRUE");
    assert_num(eval_formula(&wb, 0, "=--FALSE"), 0.0, "-- FALSE");
    assert_err(eval_formula(&wb, 0, r#"=--"""#), ErrKind::Value, "-- empty string");

    // SUMPRODUCT with `--` over formatted text cells
    set_val(&mut wb, 0, 0, Value::Text("1,234.56".into()));
    set_val(&mut wb, 1, 0, Value::Text("12.5%".into()));
    set_val(&mut wb, 0, 1, Value::Number(1.0));
    set_val(&mut wb, 1, 1, Value::Number(100.0));
    assert_num(
        eval_formula(&wb, 0, "=SUMPRODUCT(--A1:A2,B1:B2)"),
        1247.06,
        "SUMPRODUCT(--formatted)",
    );

    // VALUE() valid & strict rejections (P1-13)
    assert_num(eval_formula(&wb, 0, r#"=VALUE("1,234.56")"#), 1234.56, "VALUE comma");
    assert_num(eval_formula(&wb, 0, r#"=VALUE("12.5%")"#), 0.125, "VALUE pct");
    assert_num(eval_formula(&wb, 0, r#"=VALUE("(123.45)")"#), -123.45, "VALUE parens");
    assert_num(eval_formula(&wb, 0, r#"=VALUE("$1,234.56")"#), 1234.56, "VALUE dollar");
    assert_num(eval_formula(&wb, 0, r#"=VALUE("¥1,234.56")"#), 1234.56, "VALUE yen");
    assert_num(eval_formula(&wb, 0, r#"=VALUE("￥1,234.56")"#), 1234.56, "VALUE fullwidth yen");
    assert_num(eval_formula(&wb, 0, r#"=VALUE("2024-01-15")"#), 45306.0, "VALUE date");
    assert_num(eval_formula(&wb, 0, "=VALUE(Z9)"), 0.0, "VALUE blank");
    assert_err(eval_formula(&wb, 0, "=VALUE(TRUE)"), ErrKind::Value, "VALUE(TRUE)");
    assert_err(eval_formula(&wb, 0, r#"=VALUE("")"#), ErrKind::Value, "VALUE empty str");

    // Strict grouping / currency / sign rejections in BOTH VALUE and `--`
    for bad in [
        "1,23,456",
        "12,34",
        ",123",
        "1000,000",
        "1,234,",
        "1,,234",
        "1.23,45",
        "1$2",
        "$$100",
        "$¥100",
        "100$",
        "$12%",
        "12%%",
        "(-100)",
        "(+100)",
        "($-100)",
        "INF",
        "NaN",
        "1e309",
    ] {
        assert_err(
            eval_formula(&wb, 0, &format!(r#"=VALUE("{bad}")"#)),
            ErrKind::Value,
            &format!("VALUE rejects {bad}"),
        );
        assert_err(
            eval_formula(&wb, 0, &format!(r#"=--"{bad}""#)),
            ErrKind::Value,
            &format!("-- rejects {bad}"),
        );
    }
}

#[test]
fn p0_2_and_p1_5a_criteria_dates_formatted_nums_and_whitespace_small_and_large() {
    let mut wb = Workbook::new_blank();

    // Small (<256 rows): Dates in N1:N3 (col 13), amounts in O1:O3 (col 14)
    set_formula(&mut wb, 0, 13, "=DATE(2024,1,1)");
    set_formula(&mut wb, 1, 13, "=DATE(2024,1,15)");
    set_formula(&mut wb, 2, 13, "=DATE(2024,2,1)");
    set_val(&mut wb, 0, 14, Value::Number(100.0));
    set_val(&mut wb, 1, 14, Value::Number(200.0));
    set_val(&mut wb, 2, 14, Value::Number(300.0));
    // Formatted numeric criteria tests in P1:P2 (col 15) & Q1:Q3 (col 16)
    set_val(&mut wb, 0, 15, Value::Number(500.0));
    set_val(&mut wb, 1, 15, Value::Number(1500.0));
    set_val(&mut wb, 0, 16, Value::Number(0.125));
    set_val(&mut wb, 1, 16, Value::Number(-100.0));
    set_val(&mut wb, 2, 16, Value::Number(1000.0));
    // Cell-side formatted numeric/date text in R1:R3 (col 17)
    set_val(&mut wb, 0, 17, Value::Text("1,000".into()));
    set_val(&mut wb, 1, 17, Value::Text("12.5%".into()));
    set_val(&mut wb, 2, 17, Value::Text("2024-01-15".into()));
    formula::recalc_all(&mut wb);

    assert_num(
        eval_formula(&wb, 0, r#"=SUMIFS(O1:O3,N1:N3,">=2024-01-01",N1:N3,"<=2024-01-31")"#),
        300.0,
        "SUMIFS date range small",
    );
    assert_num(
        eval_formula(&wb, 0, r#"=SUMIF(N1:N3,">2024/1/1",O1:O3)"#),
        500.0,
        "SUMIF slash date small",
    );
    assert_num(
        eval_formula(&wb, 0, r#"=COUNTIF(N1:N3,"2024-01-15")"#),
        1.0,
        "COUNTIF iso date small",
    );
    assert_num(
        eval_formula(&wb, 0, r#"=COUNTIF(N1:N3,">=2024年1月15日")"#),
        2.0,
        "COUNTIF cjk date small",
    );
    assert_num(
        eval_formula(&wb, 0, r#"=SUMIF(P1:P2,">1,000")"#),
        1500.0,
        "SUMIF >1,000 small",
    );
    assert_num(
        eval_formula(&wb, 0, r#"=COUNTIF(Q1:Q3,"12.5%")"#),
        1.0,
        "COUNTIF 12.5%",
    );
    assert_num(
        eval_formula(&wb, 0, r#"=COUNTIF(Q1:Q3,"(100)")"#),
        1.0,
        "COUNTIF (100)",
    );
    assert_num(
        eval_formula(&wb, 0, r#"=COUNTIF(Q1:Q3,"$1,000")"#),
        1.0,
        "COUNTIF $1,000",
    );
    assert_num(
        eval_formula(&wb, 0, r#"=COUNTIF(Q1:Q3,"￥1,000")"#),
        1.0,
        "COUNTIF ￥1,000",
    );

    // Cell-side formatted numeric/date text: ONLY `=` coerces numeric text; `<>`, `>`, `<` treat
    // all text cells as non-numeric (Excel 16 COM verified: `<>num` matches numeric text cells).
    assert_num(eval_formula(&wb, 0, "=COUNTIF(R1:R3,1000)"), 1.0, "cell '1,000' == 1000");
    assert_num(eval_formula(&wb, 0, "=COUNTIF(R1:R3,0.125)"), 1.0, "cell '12.5%' == 0.125");
    assert_num(
        eval_formula(&wb, 0, "=COUNTIF(R1:R3,DATE(2024,1,15))"),
        1.0,
        "cell '2024-01-15' == DATE(2024,1,15)",
    );
    assert_num(
        eval_formula(&wb, 0, r#"=COUNTIF(R1:R3,">500")"#),
        0.0,
        "cell '1,000' does NOT match >500",
    );
    assert_num(
        eval_formula(&wb, 0, r#"=COUNTIF(R1:R3,"<>1000")"#),
        3.0,
        "cell '1,000' is text so <>1000 matches all 3 text cells (Excel 16)",
    );

    // Large (>=256 rows) covering CondCrit, OrderedCriteria, MatchIndexes, GroupedCriteria!
    let mut wb_big = Workbook::new_blank();
    set_val(&mut wb_big, 0, 0, Value::Number(10.0));
    set_val(&mut wb_big, 1, 0, Value::Number(1.0));
    set_val(&mut wb_big, 2, 0, Value::Text(" 1 ".into()));
    set_val(&mut wb_big, 3, 0, Value::Number(45292.0)); // 2024-01-01
    set_val(&mut wb_big, 4, 0, Value::Number(45306.0)); // 2024-01-15
    set_val(&mut wb_big, 5, 0, Value::Number(45323.0)); // 2024-02-01
    set_val(&mut wb_big, 6, 0, Value::Text("1,000".into()));
    set_val(&mut wb_big, 7, 0, Value::Text("2024-03-01".into()));
    for r in 8..270u32 {
        set_val(&mut wb_big, r, 0, Value::Number(0.0));
    }
    for r in 0..270u32 {
        set_val(&mut wb_big, r, 1, Value::Number(100.0));
        set_val(&mut wb_big, r, 2, Value::Text("g1".into()));
    }

    // P1-5a whitespace after operator works identically on >=256 rows; leading space before op is literal
    assert_num(
        eval_formula(&wb_big, 0, r#"=SUMIF(A1:A270,"> 5",B1:B270)"#),
        400.0, // 10, 45292, 45306, 45323
        "SUMIF >=256 '> 5'",
    );
    assert_num(
        eval_formula(&wb_big, 0, r#"=SUMIFS(B1:B270,A1:A270,"> 5",C1:C270,"g1")"#),
        400.0,
        "SUMIFS >=256 '> 5'",
    );
    assert_num(
        eval_formula(&wb_big, 0, r#"=SUMIF(A1:A270,"= 1",B1:B270)"#),
        200.0, // A2=1 and A3=" 1 "
        "SUMIF >=256 '= 1'",
    );
    assert_num(
        eval_formula(&wb_big, 0, r#"=SUMIF(A1:A270," 1 ",B1:B270)"#),
        200.0,
        "SUMIF >=256 ' 1 '",
    );
    assert_num(
        eval_formula(&wb_big, 0, r#"=SUMIFS(B1:B270,A1:A270," 1 ",C1:C270,"g1")"#),
        200.0,
        "SUMIFS >=256 ' 1 '",
    );
    assert_num(
        eval_formula(&wb_big, 0, r#"=SUMIF(A1:A270," >5",B1:B270)"#),
        0.0,
        "SUMIF >=256 leading space before op is literal text",
    );
    assert_num(
        eval_formula(&wb_big, 0, r#"=SUMIF(A1:A270," =1",B1:B270)"#),
        0.0,
        "SUMIF >=256 leading space before = is literal text",
    );

    // Date range & formatted numbers on >=256 rows
    assert_num(
        eval_formula(
            &wb_big,
            0,
            r#"=SUMIFS(B1:B270,A1:A270,">=2024-01-01",A1:A270,"<=2024-01-31")"#,
        ),
        200.0, // A4 (Jan 1) + A5 (Jan 15)
        "SUMIFS >=256 date range",
    );
    assert_num(
        eval_formula(&wb_big, 0, r#"=COUNTIFS(A1:A270,"1,000",C1:C270,"g1")"#),
        1.0, // A7="1,000"
        "COUNTIFS >=256 cell-side '1,000'",
    );
    assert_num(
        eval_formula(&wb_big, 0, r#"=SUMIFS(B1:B270,A1:A270,"2024-03-01",C1:C270,"g1")"#),
        100.0, // A8="2024-03-01"
        "SUMIFS >=256 cell-side date text",
    );
    // Excel 16 `<>num` treats numeric text cells (" 1 ", "1,000", "2024-03-01") as non-numeric -> matched!
    assert_num(
        eval_formula(&wb_big, 0, r#"=COUNTIF(A1:A3,"<> 1")"#),
        2.0, // A1=10 and A3=" 1 " (only numeric A2=1 excluded)
        "COUNTIF <256 '<> 1' matches text ' 1 '",
    );
    assert_num(
        eval_formula(&wb_big, 0, r#"=COUNTIF(A1:A270,"<> 1")"#),
        269.0, // only numeric A2=1 excluded; text A3=" 1 " included
        "COUNTIF >=256 '<> 1' matches text ' 1 '",
    );
    assert_num(
        eval_formula(&wb_big, 0, r#"=SUMIF(A1:A270,"<> 1",B1:B270)"#),
        26900.0,
        "SUMIF >=256 '<> 1' includes text ' 1 '",
    );
    assert_num(
        eval_formula(&wb_big, 0, r#"=COUNTIFS(A1:A270,"<> 1",C1:C270,"g1")"#),
        269.0,
        "COUNTIFS >=256 '<> 1' includes text ' 1 '",
    );
    assert_num(
        eval_formula(&wb_big, 0, r#"=SUMIFS(B1:B270,A1:A270,"<> 1",C1:C270,"g1")"#),
        26900.0,
        "SUMIFS >=256 '<> 1' includes text ' 1 '",
    );
    assert_num(
        eval_formula(&wb_big, 0, r#"=COUNTIFS(A1:A270,"<>1000",C1:C270,"g1")"#),
        270.0, // A7="1,000" is text so <>1000 matches all 270 rows
        "COUNTIFS >=256 <>1000 includes text cell '1,000'",
    );
    assert_num(
        eval_formula(&wb_big, 0, r#"=COUNTIFS(A1:A270,">500",C1:C270,"g1")"#),
        3.0, // Only numeric dates A4..A6; NOT text A7="1,000" or A8="2024-03-01"
        "COUNTIFS >=256 >500 excludes text '1,000'",
    );

    // 1904 date system criteria parsing
    let mut wb1904 = Workbook::new_blank();
    wb1904.date_system = DateSystem::D1904;
    set_formula(&mut wb1904, 0, 0, "=DATE(2024,1,15)");
    formula::recalc_all(&mut wb1904);
    assert_num(
        eval_formula(&wb1904, 0, r#"=COUNTIF(A1:A1,"2024-01-15")"#),
        1.0,
        "COUNTIF date criteria in D1904",
    );
}

#[test]
fn p1_15_excel16_wildcard_tilde_rules() {
    let mut wb = Workbook::new_blank();
    set_val(&mut wb, 0, 0, Value::Text("AB".into()));
    set_val(&mut wb, 0, 1, Value::Number(10.0));
    set_val(&mut wb, 1, 0, Value::Text("A~B".into()));
    set_val(&mut wb, 1, 1, Value::Number(20.0));
    set_val(&mut wb, 2, 0, Value::Text("A".into()));
    set_val(&mut wb, 2, 1, Value::Number(30.0));
    set_val(&mut wb, 3, 0, Value::Text("A~".into()));
    set_val(&mut wb, 3, 1, Value::Number(40.0));
    set_val(&mut wb, 4, 0, Value::Text("A*B".into()));
    set_val(&mut wb, 4, 1, Value::Number(50.0));
    set_val(&mut wb, 5, 0, Value::Text("ABxyz".into()));
    set_val(&mut wb, 5, 1, Value::Number(60.0));

    // VLOOKUP
    assert_num(eval_formula(&wb, 0, r#"=VLOOKUP("A~B",A1:B6,2,0)"#), 10.0, "VLOOKUP A~B -> AB");
    assert_err(eval_formula(&wb, 0, r#"=VLOOKUP("A~B",A2:B6,2,0)"#), ErrKind::Na, "VLOOKUP A~B != A~B");
    assert_num(eval_formula(&wb, 0, r#"=VLOOKUP("A~~B",A1:B6,2,0)"#), 20.0, "VLOOKUP A~~B -> A~B");
    assert_num(eval_formula(&wb, 0, r#"=VLOOKUP("A~",A1:B6,2,0)"#), 30.0, "VLOOKUP A~ -> A");
    assert_err(eval_formula(&wb, 0, r#"=VLOOKUP("A~",A4:B6,2,0)"#), ErrKind::Na, "VLOOKUP A~ != A~");
    assert_num(eval_formula(&wb, 0, r#"=VLOOKUP("A~~",A1:B6,2,0)"#), 40.0, "VLOOKUP A~~ -> A~");
    assert_num(eval_formula(&wb, 0, r#"=VLOOKUP("A~*B",A1:B6,2,0)"#), 50.0, "VLOOKUP A~*B -> A*B");

    // MATCH
    assert_num(eval_formula(&wb, 0, r#"=MATCH("A~B",A1:A6,0)"#), 1.0, "MATCH A~B -> 1");
    assert_err(eval_formula(&wb, 0, r#"=MATCH("A~B",A2:A6,0)"#), ErrKind::Na, "MATCH A~B != A~B");
    assert_num(eval_formula(&wb, 0, r#"=MATCH("A~",A1:A6,0)"#), 3.0, "MATCH A~ -> 3");

    // XLOOKUP wildcard mode (2)
    assert_num(eval_formula(&wb, 0, r#"=XLOOKUP("A~B",A1:A6,B1:B6,,2)"#), 10.0, "XLOOKUP(2) A~B -> AB");
    assert_err(eval_formula(&wb, 0, r#"=XLOOKUP("A~B",A2:A6,B2:B6,,2)"#), ErrKind::Na, "XLOOKUP(2) A~B != A~B");
    assert_num(eval_formula(&wb, 0, r#"=XLOOKUP("A~",A1:A6,B1:B6,,2)"#), 30.0, "XLOOKUP(2) A~ -> A");
    assert_num(eval_formula(&wb, 0, r#"=XLOOKUP("A~B",A1:A6,B1:B6,,0)"#), 20.0, "XLOOKUP(0) exact A~B -> A~B");

    // SEARCH
    assert_num(eval_formula(&wb, 0, r#"=SEARCH("A~B","AB")"#), 1.0, "SEARCH A~B in AB");
    assert_err(eval_formula(&wb, 0, r#"=SEARCH("A~B","A~B")"#), ErrKind::Value, "SEARCH A~B in A~B");
    assert_num(eval_formula(&wb, 0, r#"=SEARCH("A~~B","A~B")"#), 1.0, "SEARCH A~~B in A~B");
    assert_num(eval_formula(&wb, 0, r#"=SEARCH("A~","A")"#), 1.0, "SEARCH A~ in A");
    assert_num(eval_formula(&wb, 0, r#"=SEARCH("A~*B","xxA*B")"#), 3.0, "SEARCH A~*B");

    // COUNTIF / SUMIF: wildcard mode ONLY activates when `*` or `?` is present
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(A1:A6,"A~B")"#), 1.0, "COUNTIF literal A~B");
    assert_num(eval_formula(&wb, 0, r#"=SUMIF(A1:A6,"A~B",B1:B6)"#), 20.0, "SUMIF literal A~B -> 20");
    assert_num(eval_formula(&wb, 0, r#"=SUMIF(A1:A6,"A~B*",B1:B6)"#), 70.0, "SUMIF A~B* -> AB(10)+ABxyz(60)");
    assert_num(eval_formula(&wb, 0, r#"=COUNTIF(A1:A6,"A~")"#), 1.0, "COUNTIF literal A~");
    assert_num(eval_formula(&wb, 0, r#"=SUMIF(A1:A6,"A~",B1:B6)"#), 40.0, "SUMIF literal A~ -> 40");
    assert_num(eval_formula(&wb, 0, r#"=SUMIF(A1:A6,"A~*B",B1:B6)"#), 50.0, "SUMIF A~*B -> 50");
    assert_num(eval_formula(&wb, 0, r#"=SUMIF(A1:A6,"A~~B*",B1:B6)"#), 20.0, "SUMIF A~~B* -> A~B(20)");
}

#[test]
fn p2_1_p2_2_p2_5_p2_6b_p2_7c_misc_fixes() {
    let wb = Workbook::new_blank();

    // P2-1: CHAR(128..=159) Windows-1252 printable glyphs & CHAR(160) NBSP
    assert_text(eval_formula(&wb, 0, "=CHAR(128)"), "€", "CHAR(128)");
    assert_text(eval_formula(&wb, 0, "=CHAR(133)"), "…", "CHAR(133)");
    assert_text(eval_formula(&wb, 0, "=CHAR(147)"), "“", "CHAR(147)");
    assert_text(eval_formula(&wb, 0, "=CHAR(148)"), "”", "CHAR(148)");
    assert_text(eval_formula(&wb, 0, "=CHAR(151)"), "—", "CHAR(151)");
    assert_text(eval_formula(&wb, 0, "=CHAR(153)"), "™", "CHAR(153)");
    assert_text(eval_formula(&wb, 0, "=CHAR(160)"), "\u{00A0}", "CHAR(160) NBSP");

    // P2-2: TEXT() parses date strings to numeric serial even for "@" / "日期: @" formats
    assert_eq!(
        eval_formula(&wb, 0, r#"=TEXT("2024-01-15","@")"#),
        eval_formula(&wb, 0, r#"=TEXT(45306,"@")"#),
        "TEXT date string with @ matches numeric serial",
    );
    assert_eq!(
        eval_formula(&wb, 0, r#"=TEXT("2024-01-15","日期: @")"#),
        eval_formula(&wb, 0, r#"=TEXT(45306,"日期: @")"#),
        "TEXT date string with prefix @ matches numeric serial",
    );

    // P2-5a/b: No `.trim()` in to_bool / AND / OR / XOR
    assert_err(eval_formula(&wb, 0, r#"=IF(" TRUE ",1,2)"#), ErrKind::Value, "IF padded TRUE");
    assert_err(eval_formula(&wb, 0, r#"=NOT(" TRUE ")"#), ErrKind::Value, "NOT padded TRUE");
    assert_err(eval_formula(&wb, 0, r#"=AND(" TRUE ")"#), ErrKind::Value, "AND padded TRUE");
    assert_err(eval_formula(&wb, 0, r#"=OR(" FALSE ")"#), ErrKind::Value, "OR padded FALSE");
    assert_num(eval_formula(&wb, 0, r#"=IF("TRUE",1,2)"#), 1.0, "IF exact TRUE");
    assert_bool(eval_formula(&wb, 0, r#"=NOT("FALSE")"#), true, "NOT exact FALSE");
    assert_bool(eval_formula(&wb, 0, r#"=AND("TRUE")"#), true, "AND exact TRUE");
    assert_bool(eval_formula(&wb, 0, r#"=AND(TRUE,"hello")"#), true, "AND ignores non-bool text");

    // P2-6b: SUMPRODUCT fallback rejects (1,1) scalar broadcast and propagates scalar error
    let range5 = Arg::Range {
        values: std::sync::Arc::new(vec![
            FValue::Number(1.0),
            FValue::Number(2.0),
            FValue::Number(3.0),
            FValue::Number(4.0),
            FValue::Number(5.0),
        ]),
        rows: 5,
        cols: 1,
    };
    assert_err(
        functions::call("SUMPRODUCT", &[Arg::Val(FValue::Number(5.0)), range5.clone()]),
        ErrKind::Value,
        "SUMPRODUCT rejects (1,1) broadcast",
    );
    assert_err(
        functions::call(
            "SUMPRODUCT",
            &[Arg::Val(FValue::Error(ErrKind::Div0)), range5],
        ),
        ErrKind::Div0,
        "SUMPRODUCT propagates scalar error",
    );

    // P2-7c-fn: lift_unary enforces args.len() == 1
    assert_err(eval_formula(&wb, 0, "=ISNUMBER()"), ErrKind::Value, "ISNUMBER()");
    assert_err(eval_formula(&wb, 0, "=ISNUMBER(1,2)"), ErrKind::Value, "ISNUMBER(1,2)");
    assert_bool(eval_formula(&wb, 0, "=ISNUMBER(1)"), true, "ISNUMBER(1)");
    assert_err(eval_formula(&wb, 0, "=NOT()"), ErrKind::Value, "NOT()");
    assert_err(eval_formula(&wb, 0, "=NOT(TRUE,FALSE)"), ErrKind::Value, "NOT(TRUE,FALSE)");
    assert_err(eval_formula(&wb, 0, "=LEN()"), ErrKind::Value, "LEN()");
    assert_err(eval_formula(&wb, 0, r#"=LEN("a","b")"#), ErrKind::Value, "LEN 2 args");
}
