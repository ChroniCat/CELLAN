use sheetcore::formula::{self, ErrKind, FValue};
use sheetcore::model::CellText;
use sheetcore::{Value, Workbook, xlsx};

#[test]
fn left_and_right_count_pairs_and_keep_lone_units_in_both_versions() {
    let mut wb = Workbook::new_blank();
    let raw = CellText::from_utf16(vec![0xd83e, 0xd83d, 0xde00, 0xde01]);
    wb.sheets[0].set(0, 0, sheetcore::model::Cell { formula: None, value: Value::Text(raw.clone()) });
    for version in [1, 2] {
        wb.compatibility_version = version;
        for (expr, units) in [
            ("=LEFT(A1)", vec![0xd83e]),
            ("=LEFT(A1,2)", vec![0xd83e, 0xd83d, 0xde00]),
            ("=RIGHT(A1)", vec![0xde01]),
            ("=RIGHT(A1,2)", vec![0xd83d, 0xde00, 0xde01]),
            ("=LEFT(A1,0)", vec![]),
            ("=RIGHT(A1,200)", vec![0xd83e, 0xd83d, 0xde00, 0xde01]),
        ] {
            assert_eq!(formula::eval_formula(&wb, 0, expr), FValue::Text(CellText::from_utf16(units)), "{expr}");
        }
        for expr in [r#"=LEFT("😀x")"#, r#"=RIGHT("x😀")"#] {
            assert_eq!(formula::eval_formula(&wb, 0, expr), FValue::text("😀"), "{expr}");
        }
    }
}

#[test]
fn search_does_not_split_case_mappings_into_extra_positions() {
    let mut wb = Workbook::new_blank();
    for version in [1, 2] {
        wb.compatibility_version = version;
        for (expr, expected) in [
            (r#"=SEARCH("i","İ")"#, FValue::Error(ErrKind::Value)),
            (r#"=SEARCH("İ","i̇")"#, FValue::Error(ErrKind::Value)),
            (r#"=SEARCH("i̇","İ")"#, FValue::Error(ErrKind::Value)),
            (r#"=SEARCH("~i","İi")"#, FValue::number(2.0)),
            (r#"=SEARCH("İ?","i̇x İ!")"#, FValue::number(5.0)),
            (r#"=SEARCH("?i","İI")"#, FValue::number(1.0)),
            (r#"=SEARCH("*i","İ")"#, FValue::Error(ErrKind::Value)),
            (r#"=SEARCH("i","İ")"#, FValue::number(1.0)),
            (r#"=SEARCH("̇","i̇")"#, FValue::number(2.0)),
        ] {
            assert_eq!(formula::eval_formula(&wb, 0, expr), expected, "{expr}");
        }
    }
}

#[cfg(windows)]
#[test]
fn search_uses_windows_case_equivalence_for_single_greek_positions() {
    let wb = Workbook::new_blank();
    for (expr, expected) in [
        (r#"=SEARCH("σ","ς")"#, FValue::number(1.0)),
        (r#"=SEARCH("~ς?","Σx")"#, FValue::number(1.0)),
        (r#"=SEARCH("µ","Μ")"#, FValue::Error(ErrKind::Value)),
        (r#"=SEARCH("ſ","S")"#, FValue::Error(ErrKind::Value)),
    ] {
        assert_eq!(formula::eval_formula(&wb, 0, expr), expected, "{expr}");
    }
}

#[test]
fn text_delimiters_preserve_and_distinguish_utf16_units_through_xlsx() {
    let mut wb = Workbook::new_blank();
    wb.compatibility_version = 1;
    let high = Value::Text(CellText::from_utf16(vec![0xd83d]));
    let low = Value::Text(CellText::from_utf16(vec![0xde00]));
    let cases = [
        (r#"=MID("😀",1,1)"#, high.clone()),
        (r#"=MID("😀",2,1)"#, low.clone()),
        (r#"=TEXTBEFORE(A1&"x","X",1,1)"#, high.clone()),
        (r#"=TEXTAFTER("x"&A2,"x",-1)"#, low.clone()),
        (r#"=TEXTBEFORE("😀",A2)"#, high.clone()),
        (r#"=TEXTAFTER("😀",A1,-1,1)"#, low.clone()),
        (r#"=TEXTBEFORE(A1,"�",1,1,0,"miss")"#, Value::text("miss")),
        (r#"=TEXTBEFORE("�",A2,1,0,0,"miss")"#, Value::text("miss")),
        (r#"=TEXTAFTER(A1,"")"#, high.clone()),
        (r#"=TEXTBEFORE(A2,"x",1,0,1)"#, low.clone()),
        (r#"=TEXTAFTER("x"&A1&"X"&A2,"x",-1,1)"#, low),
        (r#"=TEXTBEFORE(A1&"x"&A1,"X",-1,1)"#, high),
    ];
    for (row, (expr, _)) in cases.iter().enumerate() {
        formula::set_formula(&mut wb.sheets[0], row as u32, 0, expr, FValue::Empty);
    }
    formula::recalc_all_force(&mut wb);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("delimiters.xlsx");
    xlsx::save_atomic(&path, &wb).unwrap();
    for book in [&wb, &xlsx::load(&path).unwrap()] {
        for (row, (expr, expected)) in cases.iter().enumerate() {
            assert_eq!(&book.sheets[0].value(row as u32, 0), expected, "{expr}");
        }
    }
}
