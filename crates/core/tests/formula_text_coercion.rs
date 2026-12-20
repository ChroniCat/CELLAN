use sheetcore::formula::{ErrKind, FValue, eval_formula};
use sheetcore::{Cell, Value, Workbook};

#[test]
fn excel_text_controls_unicode_errors_and_overlapping_substitutions() {
    let wb = Workbook::new_blank();
    for (expr, result) in [
        (r#"=SUBSTITUTE("abababa","aba","X",2)"#, "abXba"),
        (r#"=SUBSTITUTE("abababa","aba","X")"#, "XbX"),
        (r#"=SUBSTITUTE("🍎🍎🍎","🍎🍎","X",2)"#, "🍎X"),
        (r#"=CLEAN(UNICHAR(127)&UNICHAR(128)&UNICHAR(159)&UNICHAR(160))"#, "\u{7f}\u{a0}"),
        ("=UNICHAR(128512)", "😀"),
    ] {
        assert_eq!(eval_formula(&wb, 0, expr), FValue::Text(result.into()), "{expr}");
    }
    for (expr, error) in [
        ("=UNICHAR(55296)", ErrKind::Na),
        ("=UNICHAR(64976)", ErrKind::Na),
        ("=UNICHAR(131071)", ErrKind::Na),
        ("=UNICHAR(2147483647)", ErrKind::Na),
        ("=UNICHAR(2147483648)", ErrKind::Value),
        ("=UNICHAR(1114112)", ErrKind::Value),
        (r#"=VALUE("12/00")"#, ErrKind::Value),
        (r#"=DATEVALUE("1/0")"#, ErrKind::Value),
    ] {
        assert_eq!(eval_formula(&wb, 0, expr), FValue::Error(error), "{expr}");
    }
}

#[test]
fn numeric_text_uses_excel_input_precision_and_common_finance_formats() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("１２３，４５６．７８".into()),
            formula: None,
        },
    );
    for expr in ["=VALUE(A1)", "=--A1", "=NUMBERVALUE(A1)"] {
        assert_eq!(
            eval_formula(&wb, 0, expr),
            FValue::Number(123456.78),
            "{expr}"
        );
    }
    for (expr, expected) in [
        (r#"=VALUE("1 1/2")"#, 1.5),
        (r#"=--"-1 3/2""#, -2.5),
        (r#"=VALUE("１２．５％")"#, 0.125),
        (r#"=NUMBERVALUE("１．２３４，５６","，","．")"#, 1234.56),
        (
            r#"=NUMBERVALUE("123456789012345678")-VALUE("123456789012345000")"#,
            0.0,
        ),
        (
            r#"=VALUE("123456789012345678")-VALUE("123456789012345000")"#,
            0.0,
        ),
        (
            r#"=--"1.23456789012345678E-4" - --"1.23456789012345E-4""#,
            0.0,
        ),
    ] {
        assert_eq!(
            eval_formula(&wb, 0, expr),
            FValue::Number(expected),
            "{expr}"
        );
    }
    for (expr, expected) in [
        (r##"=TEXT(A1,"#,##0.00")"##, "123,456.78"),
        (
            r#"=TEXT(VALUE("123456789012345678"),"0")"#,
            "123456789012345000",
        ),
    ] {
        assert_eq!(
            eval_formula(&wb, 0, expr),
            FValue::Text(expected.into()),
            "{expr}"
        );
    }
    for expr in [
        r#"=VALUE("1 1/0")"#,
        r#"=VALUE("1  1/2")"#,
        r#"=VALUE("1 1/32768")"#,
        r#"=NUMBERVALUE("１．２３４，５６",",",".")"#,
        r#"=VALUE("１２，３４")"#,
    ] {
        assert_eq!(
            eval_formula(&wb, 0, expr),
            FValue::Error(ErrKind::Value),
            "{expr}"
        );
    }
}

#[test]
fn period_labels_and_dates_without_year_share_workbook_date_system() {
    let mut wb = Workbook::new_blank();
    for sys in [
        sheetcore::model::DateSystem::D1900,
        sheetcore::model::DateSystem::D1904,
    ] {
        wb.date_system = sys;
        let expected = eval_formula(&wb, 0, "=DATE(2024,2,1)");
        for expr in [
            r#"=VALUE("2024年2月")"#,
            r#"=DATEVALUE("Feb-2024")"#,
            r#"=--"02/2024""#,
        ] {
            assert_eq!(eval_formula(&wb, 0, expr), expected, "{expr}");
        }
        let feb15 = eval_formula(&wb, 0, "=DATE(YEAR(TODAY()),2,15)");
        for expr in [r#"=DATEVALUE("15-Feb")"#, r#"=VALUE("2月15日")"#] {
            assert_eq!(eval_formula(&wb, 0, expr), feb15, "{expr}");
        }
        assert_eq!(
            eval_formula(&wb, 0, r#"=TEXT("2024年2月","yyyymm")"#),
            FValue::Text("202402".into())
        );
        let serial = wb.date_to_serial(2024, 2, 1).unwrap();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(serial),
                formula: None,
            },
        );
        assert_eq!(
            eval_formula(&wb, 0, r#"=COUNTIF(A1:A1,"2024年2月")"#),
            FValue::Number(1.0)
        );
    }
}

#[test]
fn text_formats_suppress_rounded_negative_zero_and_follow_general() {
    let wb = Workbook::new_blank();
    for (expr, expected) in [
        (r#"=TEXT(0.1+0.2,"General")"#, "0.3"),
        (r#"=TEXT(-1/3,"General")"#, "-0.333333333"),
        (r#"=TEXT(123456789012,"General")"#, "1.23457E+11"),
        (r#"=TEXT(1E-9,"General")"#, "0.000000001"),
        (r##"=TEXT(-0.004,"#,##0.00")"##, "0.00"),
        (r##"=TEXT(-0.005,"#,##0.00")"##, "-0.01"),
        (r#"=TEXT(-0.0001,"0.0%")"#, "0.0%"),
        (r#"=TEXT(-0.004,"0.00;(0.00)")"#, "(0.00)"),
    ] {
        assert_eq!(
            eval_formula(&wb, 0, expr),
            FValue::Text(expected.into()),
            "{expr}"
        );
    }
}

#[test]
fn search_requires_a_starting_character_and_join_checks_utf16_length() {
    let wb = Workbook::new_blank();
    for expr in [r#"=SEARCH("*","")"#, r#"=SEARCH("","abc",4)"#] {
        assert_eq!(
            eval_formula(&wb, 0, expr),
            FValue::Error(ErrKind::Value),
            "{expr}"
        );
    }
    for (expr, expected) in [
        (r#"=FIND("","abc",4)"#, 4.0),
        (r#"=SEARCH("","abc",3)"#, 3.0),
    ] {
        assert_eq!(
            eval_formula(&wb, 0, expr),
            FValue::Number(expected),
            "{expr}"
        );
    }
    for expr in [
        r#"=CONCAT(REPT("甲",32767),"乙")"#,
        r#"=TEXTJOIN("-",TRUE,REPT("a",32766),"b")"#,
        r#"=TEXTJOIN("",FALSE,REPT("😀",16000),REPT("😀",500))"#,
    ] {
        assert_eq!(
            eval_formula(&wb, 0, expr),
            FValue::Error(ErrKind::Value),
            "{expr}"
        );
    }
    assert_eq!(
        eval_formula(&wb, 0, r#"=LEN(TEXTJOIN("-",TRUE,REPT("a",32765),"b"))"#),
        FValue::Number(32767.0)
    );
}
