//! Regression tests for Phase 2 Bucket 1 (`style.rs`, `dbnum.rs`, `extra.rs`) fixes
//! verified against live Microsoft Excel 16.0 COM (`常用函数.docx` deep audit).

use sheetcore::formula::{self, ErrKind, FValue};
use sheetcore::model::{Value, Workbook};
use sheetcore::style::{format_for_text_fn, format_value};

fn eval(wb: &Workbook, expr: &str) -> FValue {
    formula::eval_formula(wb, 0, expr)
}

fn assert_text(wb: &Workbook, expr: &str, expected: &str) {
    assert_eq!(eval(wb, expr), FValue::Text(expected.into()), "{expr}");
}

fn assert_num_near(wb: &Workbook, expr: &str, expected: f64, tol: f64) {
    let actual = eval(wb, expr);
    let FValue::Number(n) = actual else {
        panic!("{expr}: expected Number({expected}), got {actual:?}");
    };
    assert!(
        (n - expected).abs() <= tol,
        "{expr}: expected {expected} (±{tol}), got {n}"
    );
}

fn assert_err(wb: &Workbook, expr: &str, expected: ErrKind) {
    assert_eq!(eval(wb, expr), FValue::Error(expected), "{expr}");
}

#[test]
fn p0_1_text_coerces_strict_excel_formatted_numeric_strings() {
    let wb = Workbook::new_blank();

    // Valid formatted numeric strings coerce to numbers before formatting.
    assert_text(&wb, r#"=TEXT("1,234.56","0.00")"#, "1234.56");
    assert_text(&wb, r#"=TEXT("12.5%","0.00")"#, "0.13");
    assert_text(&wb, r#"=TEXT("(123.45)","0.00")"#, "-123.45");
    assert_text(&wb, r#"=TEXT("$1,234.56","0.00")"#, "1234.56");
    assert_text(&wb, r#"=TEXT("¥1,234.56","0.00")"#, "1234.56");
    assert_text(&wb, r#"=TEXT("￥1,234.56","0.00")"#, "1234.56");
    assert_text(&wb, r#"=TEXT("($1,234.56)","0.00")"#, "-1234.56");
    assert_text(&wb, r#"=TEXT("-$1,234.56","0.00")"#, "-1234.56");
    assert_text(&wb, r#"=TEXT("$-1,234.56","0.00")"#, "-1234.56");
    assert_text(&wb, r#"=TEXT("1,234.56","General")"#, "1234.56");
    assert_text(&wb, r#"=TEXT("12.5%","General")"#, "0.125");
    assert_text(&wb, r#"=TEXT("(123.45)","General")"#, "-123.45");
    assert_text(&wb, r##"=TEXT("1.5E3","#,##0")"##, "1,500");

    // Malformed grouping, duplicate/misplaced currency, or signed parens stay text.
    assert_text(&wb, r#"=TEXT("1,23,456","0.00")"#, "1,23,456");
    assert_text(&wb, r#"=TEXT("12,34","0.00")"#, "12,34");
    assert_text(&wb, r#"=TEXT(",123","0.00")"#, ",123");
    assert_text(&wb, r#"=TEXT("1.23,45","0.00")"#, "1.23,45");
    assert_text(&wb, r#"=TEXT("$$100","0.00")"#, "$$100");
    assert_text(&wb, r#"=TEXT("1$2","0.00")"#, "1$2");
    assert_text(&wb, r#"=TEXT("(-123)","0.00")"#, "(-123)");
    assert_text(&wb, r#"=TEXT("$10%","0.00")"#, "$10%");
}

#[test]
fn p0_8_dbnum_general_digit_mapping_and_wps_rmb_preset() {
    let wb = Workbook::new_blank();

    // General / G/通用格式 / bare [DBNumN]: place-value numerals with ASCII '-' and '.'.
    assert_text(&wb, r#"=TEXT(1234,"[DBNum2]General")"#, "壹仟贰佰叁拾肆");
    assert_text(&wb, r#"=TEXT(1234,"[DBNum1]General")"#, "一千二百三十四");
    assert_text(&wb, r#"=TEXT(-1234,"[DBNum2]General")"#, "-壹仟贰佰叁拾肆");
    assert_text(&wb, r#"=TEXT(-1234,"[DBNum1]General")"#, "-一千二百三十四");
    assert_text(&wb, r#"=TEXT(1234.56,"[DBNum2]General")"#, "壹仟贰佰叁拾肆.伍陆");
    assert_text(&wb, r#"=TEXT(1234.56,"[DBNum1]General")"#, "一千二百三十四.五六");
    assert_text(&wb, r#"=TEXT(1234,"[DBNum2]G/通用格式")"#, "壹仟贰佰叁拾肆");
    assert_text(&wb, r#"=TEXT(-1234,"[DBNum2]G/通用格式")"#, "-壹仟贰佰叁拾肆");
    assert_text(&wb, r#"=TEXT(1234,"[DBNum2]")"#, "壹仟贰佰叁拾肆");
    // Excel 16 COM verified `[DBNum3]General` / bare `[DBNum3]` place-value fullwidth numerals.
    assert_text(&wb, r#"=TEXT(0,"[DBNum3]General")"#, "０");
    assert_text(&wb, r#"=TEXT(10,"[DBNum3]General")"#, "１十");
    assert_text(&wb, r#"=TEXT(12,"[DBNum3]General")"#, "１十２");
    assert_text(&wb, r#"=TEXT(1005,"[DBNum3]General")"#, "１千０５");
    assert_text(&wb, r#"=TEXT(1234,"[DBNum3]General")"#, "１千２百３十４");
    assert_text(&wb, r#"=TEXT(1234.56,"[DBNum3]General")"#, "１千２百３十４.５６");
    assert_text(&wb, r#"=TEXT(-1234.56,"[DBNum3]General")"#, "-１千２百３十４.５６");
    assert_text(&wb, r#"=TEXT(12345,"[DBNum3]General")"#, "１万２千３百４十５");
    assert_text(&wb, r#"=TEXT(100000,"[DBNum3]General")"#, "１十万");
    assert_text(&wb, r#"=TEXT(1234.56,"[DBNum3]")"#, "１千２百３十４.５６");

    // Explicit numeric patterns: Excel digit-by-digit mapping (NOT place-value / RMB).
    assert_text(&wb, r#"=TEXT(1234.50,"[DBNum2]0.00")"#, "壹贰叁肆.伍零");
    assert_text(&wb, r#"=TEXT(-1234.50,"[DBNum2]0.00")"#, "-壹贰叁肆.伍零");
    assert_text(&wb, r#"=TEXT(1234.56,"[DBNum2]0元")"#, "壹贰叁伍元");
    assert_text(&wb, r#"=TEXT(1234,"[DBNum2]000000")"#, "零零壹贰叁肆");
    assert_text(&wb, r#"=TEXT(1234.50,"[DBNum1]0.00")"#, "一二三四.五〇");
    assert_text(&wb, r#"=TEXT(1234.56,"[DBNum3]0.00")"#, "１２３４.５６");
    assert_text(&wb, r#"=TEXT(1234,"[DBNum3]000000")"#, "００１２３４");

    // Date [DBNum1] still maps dates properly.
    assert_text(
        &wb,
        r#"=TEXT(DATE(2024,1,15),"[DBNum1]yyyy年m月d日")"#,
        "二〇二四年一月十五日",
    );

    // WPS RMB cell-format presets MUST be preserved.
    assert_eq!(
        format_value(&Value::Number(12345.67), "[DBNum2][$¥-804]#,##0.00"),
        "壹万贰仟叁佰肆拾伍元陆角柒分"
    );
    assert_eq!(
        format_value(&Value::Number(12345.67), "[DBNum2][$￥-804]#,##0.00"),
        "壹万贰仟叁佰肆拾伍元陆角柒分"
    );
    assert_eq!(
        format_value(&Value::Number(-88.08), "[DBNum2][$¥-804]#,##0.00"),
        "负捌拾捌元零捌分"
    );
}

#[test]
fn p1_14_numbervalue_parens_and_default_dot_group_sep() {
    let wb = Workbook::new_blank();

    // Accounting parentheses.
    assert_num_near(&wb, r#"=NUMBERVALUE("(123.45)")"#, -123.45, 1e-12);
    assert_num_near(&wb, r#"=NUMBERVALUE(" ( 1,234.56 ) ")"#, -1234.56, 1e-12);
    assert_num_near(&wb, r#"=NUMBERVALUE("(1.234,56)", ",", ".")"#, -1234.56, 1e-12);
    assert_num_near(&wb, r#"=NUMBERVALUE("(12.5%)")"#, -0.125, 1e-12);
    assert_num_near(&wb, r#"=NUMBERVALUE("(12.5)%")"#, -0.125, 1e-12);
    assert_num_near(&wb, r#"=NUMBERVALUE("(0)")"#, 0.0, 1e-12);
    assert_err(&wb, r#"=NUMBERVALUE("(-123)")"#, ErrKind::Value);
    assert_err(&wb, r#"=NUMBERVALUE("(+123)")"#, ErrKind::Value);
    assert_err(&wb, r#"=NUMBERVALUE("()")"#, ErrKind::Value);

    // Default group_separator is '.' when decimal_separator == ',' and group_separator is omitted.
    assert_num_near(&wb, r#"=NUMBERVALUE("1.234,56", ",")"#, 1234.56, 1e-12);
    assert_num_near(&wb, r#"=NUMBERVALUE("12.34", ",")"#, 1234.0, 1e-12);
    assert_num_near(&wb, r#"=NUMBERVALUE("123,45", ",")"#, 123.45, 1e-12);
    assert_err(&wb, r#"=NUMBERVALUE("1,2.3", ",")"#, ErrKind::Value);

    // Excel 16 verified explicit group_separator & numeric arg behavior preserved.
    assert_num_near(&wb, r#"=NUMBERVALUE("12.34", ",", " ")"#, 12.34, 1e-12);
    assert_num_near(&wb, r#"=NUMBERVALUE(1234.56, ",", ".")"#, 123456.0, 1e-12);
}

#[test]
fn p2_2_date_year_tokens_and_at_only_numeric_general_rendering() {
    let wb = Workbook::new_blank();

    // Year token run lengths: y/yy -> 2 digits, yyy/yyyy/yyyyy -> 4 digits.
    assert_text(&wb, r#"=TEXT(DATE(2024,1,15),"y")"#, "24");
    assert_text(&wb, r#"=TEXT(DATE(2024,1,15),"yy")"#, "24");
    assert_text(&wb, r#"=TEXT(DATE(2024,1,15),"yyy")"#, "2024");
    assert_text(&wb, r#"=TEXT(DATE(2024,1,15),"yyyy")"#, "2024");
    assert_text(&wb, r#"=TEXT(DATE(2024,1,15),"yyyyy")"#, "2024");

    // Numeric / numeric-coerced text with '@'-only format renders General number.
    assert_text(&wb, r#"=TEXT("123","值: @")"#, "123");
    assert_text(&wb, r#"=TEXT("123","@")"#, "123");
    assert_text(&wb, r#"=TEXT("00123","@")"#, "123");
    assert_text(&wb, r#"=TEXT(45306,"日期: @")"#, "45306");
    assert_text(&wb, r#"=TEXT(45306,"@")"#, "45306");
    assert_text(&wb, r#"=TEXT(-45.5,"值: @")"#, "-45.5");
    assert_text(&wb, r#"=TEXT("2024-01-15","日期: @")"#, "45306");
    assert_eq!(
        format_for_text_fn(&Value::Number(45306.0), "@", false),
        Ok("45306".into())
    );
    assert_eq!(
        format_for_text_fn(&Value::Number(45306.0), "日期: @", false),
        Ok("45306".into())
    );

    // Non-numeric text still substitutes into '@'; cell display of text preserves raw text.
    assert_text(&wb, r#"=TEXT("abc","值: @")"#, "值: abc");
    assert_text(&wb, r#"=TEXT("abc","@")"#, "abc");
    assert_eq!(format_value(&Value::Text("00123".into()), "@"), "00123");
    assert_eq!(format_value(&Value::Number(45306.0), "@"), "45306");
}

#[test]
fn p2_3_textbefore_textafter_textsplit_empty_and_blank_fallback() {
    let wb = Workbook::new_blank(); // A1 is blank

    // Empty text with |instance_num| > 1 returns #VALUE! (not #N/A).
    assert_err(&wb, r#"=TEXTBEFORE("", "-", 2)"#, ErrKind::Value);
    assert_err(&wb, r#"=TEXTAFTER("", "-", -2)"#, ErrKind::Value);
    assert_err(&wb, r#"=TEXTBEFORE("", "-", 0)"#, ErrKind::Value);
    // WPS rejects occurrences on explicit empty text before considering a fallback.
    assert_err(&wb, r#"=TEXTBEFORE("", "-")"#, ErrKind::Na);
    assert_err(&wb, r#"=TEXTBEFORE("", "-", 1, 0, 0, "miss")"#, ErrKind::Value);
    assert_err(&wb, r#"=TEXTAFTER("", "-", -1, 0, 1, "miss")"#, ErrKind::Value);
    assert_text(&wb, r#"=TEXTBEFORE("a", "", -2)"#, "a");
    assert_text(&wb, r#"=TEXTAFTER("a", "", 2)"#, "a");
    assert_text(&wb, r#"=TEXTBEFORE("", "", 2)"#, "");
    assert_err(&wb, r#"=TEXTAFTER("", "", 0)"#, ErrKind::Value);

    assert_text(&wb, r#"=TEXTBEFORE("abc","abcd",,0,1,"miss")"#, "miss");
    assert_err(&wb, r#"=TEXTBEFORE("abc","abcd",1,0,1,"miss")"#, ErrKind::Value);
    assert_text(&wb, r#"=TEXTBEFORE("abcbc",{"bc","c"},-2)"#, "abc");
    assert_text(&wb, r#"=TEXTBEFORE("xabcabc",{"bc","c"},-3)"#, "xab");
    assert_text(&wb, r#"=TEXTAFTER("a-b-c","-",-1.2)"#, "b-c");
    assert_err(&wb, r#"=TEXTBEFORE("abc","x",A1)"#, ErrKind::Value);
    assert_err(&wb, r#"=TEXTBEFORE("abc","x",1,0,0,)"#, ErrKind::Na);
    // A blank fallback cell supplies empty text to the two extraction functions.
    assert_eq!(
        eval(&wb, r#"=TEXTBEFORE("abc", "-", 1, 0, 0, A1)"#),
        FValue::Text("".into())
    );
    assert_eq!(
        eval(&wb, r#"=TEXTAFTER("abc", "-", 1, 0, 0, A1)"#),
        FValue::Text("".into())
    );
    assert_err(&wb, r#"=TEXTBEFORE("abc", "-", 1, 0, 0)"#, ErrKind::Na);
    assert_text(&wb, r#"=TEXTBEFORE("abc", "-", 1, 0, 0, "")"#, "");

    let FValue::Array(ts_blank) = eval(&wb, r#"=TEXTSPLIT("a,b;c", ",", ";", FALSE, 0, A1)"#)
    else {
        panic!("expected array from TEXTSPLIT with blank pad_with");
    };
    assert_eq!((ts_blank.rows, ts_blank.cols), (2, 2));
    assert_eq!(ts_blank.get(0, 0), FValue::Text("a".into()));
    assert_eq!(ts_blank.get(0, 1), FValue::Text("b".into()));
    assert_eq!(ts_blank.get(1, 0), FValue::Text("c".into()));
    assert_eq!(ts_blank.get(1, 1), FValue::Number(0.0));

    let FValue::Array(ts_omitted) = eval(&wb, r#"=TEXTSPLIT("a,b;c", ",", ";", FALSE, 0)"#)
    else {
        panic!("expected array from TEXTSPLIT with omitted pad_with");
    };
    assert_eq!(ts_omitted.get(1, 1), FValue::Error(ErrKind::Na));

    let FValue::Array(ts_empty_str) = eval(&wb, r#"=TEXTSPLIT("a,b;c", ",", ";", FALSE, 0, "")"#)
    else {
        panic!("expected array from TEXTSPLIT with empty-string pad_with");
    };
    assert_eq!(ts_empty_str.get(1, 1), FValue::Text("".into()));
}
