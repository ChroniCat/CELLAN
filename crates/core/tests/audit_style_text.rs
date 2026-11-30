use sheetcore::formula::eval_formula;
use sheetcore::model::{DateSystem, Value, Workbook};
use sheetcore::style::{
    format_for_text_fn, format_value, format_value_in, format_value_literal_in, is_date_format,
};

fn ev_text(wb: &Workbook, formula: &str) -> String {
    eval_formula(wb, 0, formula).display()
}

#[test]
fn tdf7_empty_sections_and_empty_format_render_blank() {
    let wb = Workbook::new_blank();

    // Explicitly empty sections hide values in both TEXT() and cell formatting.
    assert_eq!(format_for_text_fn(&Value::Number(0.0), "0.00;-0.00;", false), Ok(String::new()));
    assert_eq!(format_for_text_fn(&Value::Number(5.0), "0.00;-0.00;", false), Ok("5.00".into()));
    assert_eq!(format_for_text_fn(&Value::Number(-5.0), "0.00;-0.00;", false), Ok("-5.00".into()));
    assert_eq!(format_for_text_fn(&Value::Number(123.0), ";;;", false), Ok(String::new()));
    assert_eq!(format_for_text_fn(&Value::Number(-123.0), ";;;", false), Ok(String::new()));
    assert_eq!(format_for_text_fn(&Value::Number(0.0), ";;;", false), Ok(String::new()));
    assert_eq!(format_for_text_fn(&Value::Text("abc".into()), ";;;", false), Ok(String::new()));
    assert_eq!(format_for_text_fn(&Value::Number(0.0), "0.00;-0.00;\"\"", false), Ok(String::new()));

    // Empty format string in TEXT() returns "" (NOT General), while cell-display keeps General.
    assert_eq!(format_for_text_fn(&Value::Number(1234.5), "", false), Ok(String::new()));
    assert_eq!(format_for_text_fn(&Value::Text("abc".into()), "", false), Ok(String::new()));
    assert_eq!(format_for_text_fn(&Value::Empty, "", false), Ok(String::new()));
    assert_eq!(format_for_text_fn(&Value::Bool(true), "", false), Ok("TRUE".into()));
    assert_eq!(format_value(&Value::Number(1234.5), ""), "1234.5");
    assert_eq!(format_value(&Value::Number(0.0), "0.00;-0.00;"), "");
    assert_eq!(format_value(&Value::Number(123.0), ";;;"), "");

    // End-to-end via TEXT() formula evaluation.
    assert_eq!(ev_text(&wb, r#"=TEXT(0,"0.00;-0.00;")"#), "");
    assert_eq!(ev_text(&wb, r#"=TEXT(123,";;;")"#), "");
    assert_eq!(ev_text(&wb, r#"=TEXT(1234.5,"")"#), "");
}

#[test]
fn tdf7_minutes_disambiguation_across_cjk_and_literal_separators() {
    let wb = Workbook::new_blank();
    let t_14_05_09 = (14.0 * 3600.0 + 5.0 * 60.0 + 9.0) / 86_400.0;
    let d_2024_03_15_time = 45_366.0 + t_14_05_09; // 2024-03-15 14:05:09

    // CJK and quoted literal separators between hour/minute/second must keep minute semantics.
    assert_eq!(
        format_for_text_fn(&Value::Number(t_14_05_09), "h时mm分ss秒", false),
        Ok("14时05分09秒".into())
    );
    assert_eq!(
        format_for_text_fn(&Value::Number(t_14_05_09), "h\"小时\"m\"分\"s\"秒\"", false),
        Ok("14小时5分9秒".into())
    );
    assert_eq!(
        format_for_text_fn(&Value::Number(1.5), "[h]小时mm分", false),
        Ok("36小时00分".into())
    );
    assert_eq!(
        format_for_text_fn(&Value::Number(t_14_05_09), "mm分ss秒", false),
        Ok("05分09秒".into())
    );
    assert_eq!(
        format_for_text_fn(&Value::Number(t_14_05_09), "h时mm分ss.0秒", false),
        Ok("14时05分09.0秒".into())
    );
    assert!(is_date_format("h时mm分ss秒"));
    assert!(is_date_format("h时mm分ss.0秒"));
    assert!(is_date_format("h时"));

    // Mixed date + time keeps first m/mm as month and time m/mm as minute in either order.
    assert_eq!(
        format_for_text_fn(&Value::Number(d_2024_03_15_time), "yyyy年m月d日 h时mm分ss秒", false),
        Ok("2024年3月15日 14时05分09秒".into())
    );
    assert_eq!(
        format_for_text_fn(&Value::Number(d_2024_03_15_time), "hh时mm分 yyyy-mm-dd", false),
        Ok("14时05分 2024-03-15".into())
    );

    // End-to-end via TEXT() formula evaluation.
    assert_eq!(ev_text(&wb, r#"=TEXT(TIME(14,5,9),"h时mm分ss秒")"#), "14时05分09秒");
    assert_eq!(ev_text(&wb, r#"=TEXT(1.5,"[h]小时mm分")"#), "36小时00分");
}

#[test]
fn tdf7_hash_only_masks_suppress_insignificant_zeros_without_spaces() {
    let wb = Workbook::new_blank();

    assert_eq!(format_for_text_fn(&Value::Number(0.0), "#,###", false), Ok(String::new()));
    assert_eq!(format_for_text_fn(&Value::Number(0.0), "#", false), Ok(String::new()));
    assert_eq!(format_for_text_fn(&Value::Number(0.001), "#,###", false), Ok(String::new()));
    assert_eq!(format_for_text_fn(&Value::Number(-0.001), "#,###", false), Ok(String::new()));
    assert_eq!(format_for_text_fn(&Value::Number(0.5), "#.##", false), Ok(".5".into()));
    assert_eq!(format_for_text_fn(&Value::Number(-0.5), "#.##", false), Ok("-.5".into()));
    assert_eq!(format_for_text_fn(&Value::Number(0.5), ".00", false), Ok(".50".into()));
    assert_eq!(format_for_text_fn(&Value::Number(0.0), "#.00", false), Ok(".00".into()));
    assert_eq!(format_for_text_fn(&Value::Number(1234.0), "#,###", false), Ok("1,234".into()));
    // Mandatory '0' and space-aligned '?' placeholders still keep their rules.
    assert_eq!(format_for_text_fn(&Value::Number(0.5), "0.##", false), Ok("0.5".into()));
    assert_eq!(format_for_text_fn(&Value::Number(0.0), "???", false), Ok("   ".into()));
    assert_eq!(format_for_text_fn(&Value::Number(2.5), "0", false), Ok("3".into()));

    assert_eq!(ev_text(&wb, r##"=TEXT(0,"#,###")"##), "");
    assert_eq!(ev_text(&wb, r##"=TEXT(0.5,"#.##")"##), ".5");
}

#[test]
fn tdf7_negative_date_serial_errors_for_text_fn_but_hashes_for_cell_display() {
    // Cell-display preserves "###".
    assert_eq!(format_value_in(DateSystem::D1900, &Value::Number(-1.0), "yyyy-mm-dd"), "###");
    assert_eq!(format_value_in(DateSystem::D1900, &Value::Number(-1.5), "[h]:mm:ss"), "###");

    // TEXT() helper returns Err(()) so Wave 2a TEXT() maps it to #VALUE!.
    assert_eq!(format_for_text_fn(&Value::Number(-1.0), "yyyy-mm-dd", false), Err(()));
    assert_eq!(format_for_text_fn(&Value::Number(-1.5), "[h]:mm:ss", false), Err(()));

    // When negative numbers select a non-date second section, formatting succeeds.
    assert_eq!(
        format_for_text_fn(&Value::Number(-1.0), "yyyy-mm-dd;0.00", false),
        Ok("1.00".into())
    );
}

#[test]
fn tdf28_five_m_month_initial_and_numeric_text_with_at_section() {
    let wb = Workbook::new_blank();

    // mmmmm renders 1-letter month initial (Jan -> "J", Feb -> "F", Dec -> "D").
    assert_eq!(format_for_text_fn(&Value::Number(45_306.0), "mmmmm", false), Ok("J".into())); // 2024-01-15
    assert_eq!(format_for_text_fn(&Value::Number(45_337.0), "mmmmm", false), Ok("F".into())); // 2024-02-15
    assert_eq!(format_for_text_fn(&Value::Number(45_641.0), "mmmmm", false), Ok("D".into())); // 2024-12-15
    assert_eq!(format_for_text_fn(&Value::Number(45_306.0), "mmmmmm", false), Ok("January".into()));
    assert_eq!(ev_text(&wb, r#"=TEXT(DATE(2024,1,15),"mmmmm")"#), "J");

    // Numeric string with 4-section format containing '@' parses as number -> "123.00".
    assert_eq!(
        format_for_text_fn(&Value::Text("123".into()), "0.00;-0.00;0;@", false),
        Ok("123.00".into())
    );
    assert_eq!(
        format_for_text_fn(&Value::Text("-4.5".into()), "0.00;-0.00;0;@", false),
        Ok("-4.50".into())
    );
    assert_eq!(
        format_for_text_fn(&Value::Text("abc".into()), "0.00;-0.00;0;@", false),
        Ok("abc".into())
    );
    // Excel 16 verified: TEXT() coerces numeric text even for single-section '@' formats,
    // rendering the number as General; non-numeric text uses '@', and cell display preserves text.
    assert_eq!(
        format_for_text_fn(&Value::Text("00123".into()), "@", false),
        Ok("123".into())
    );
    assert_eq!(
        format_for_text_fn(&Value::Text("00123".into()), "\"[\"@\"]\"", false),
        Ok("123".into())
    );
    assert_eq!(
        format_for_text_fn(&Value::Text("abc".into()), "\"[\"@\"]\"", false),
        Ok("[abc]".into())
    );
    assert_eq!(format_value(&Value::Text("00123".into()), "@"), "00123");
    assert_eq!(
        format_value(&Value::Text("00123".into()), "\"[\"@\"]\""),
        "[00123]"
    );
    assert_eq!(
        format_value_literal_in(DateSystem::D1900, &Value::Text("123".into()), "0.00;-0.00;0;@"),
        "123.00"
    );
    assert_eq!(ev_text(&wb, r#"=TEXT("123","0.00;-0.00;0;@")"#), "123.00");
}
