//! Comprehensive regression tests for OCR defects H35–H41, M28–M35, L4–L6
//! (`style.rs`, `input_parse.rs`, `currency.rs`).

use sheetcore::currency::{
    detect_currency_in_format, find_by_code, inspect_number_format, CurrencyDisplayMode,
};
use sheetcore::display;
use sheetcore::formula::{self, functions::date_to_serial_in, ErrKind, FValue};
use sheetcore::input_parse::{
    format_cell_for_edit, parse_cell_input, parse_cell_input_with_year, parse_external_text,
};
use sheetcore::model::{Cell, DateSystem, Value, Workbook};
use sheetcore::style::{
    format_accounting_split, format_color, format_for_text_fn, format_value, format_value_in,
    is_date_format, CellStyle,
};

fn eval(wb: &Workbook, expr: &str) -> FValue {
    formula::eval_formula(wb, 0, expr)
}

#[test]
fn h35_fraction_overflow_quoted_slash_negative_zero_and_displayed_precision() {
    // 1) Large improper fraction must not panic/overflow u32 (50_000_000 * 100 = 5e9 > u32::MAX).
    assert_eq!(
        format_value(&Value::Number(50_000_000.5), "?/100"),
        "5000000050/100"
    );
    assert_eq!(
        format_value(&Value::Number(-50_000_000.5), "?/100"),
        "-5000000050/100"
    );
    // Huge integer in mixed fraction must not saturate to i64::MAX.
    assert_eq!(
        format_value(&Value::Number(1e20), "# ?/?"),
        "100000000000000000000"
    );

    // 2) Quoted/bracketed/escaped `/` must not be mistaken for the fraction separator.
    assert_eq!(
        format_value(&Value::Number(2.5), "[$B/.-180A]# ?/?"),
        "B/.2 1/2"
    );
    assert_eq!(
        format_value(&Value::Number(2.5), "\"a/b\" # ?/?"),
        "a/b 2 1/2"
    );
    assert_eq!(
        format_value(&Value::Number(2.5), "a\\/b # ?/?"),
        "a/b 2 1/2"
    );
    // Quoted space + digits must not trick mixed-fraction detection.
    assert_eq!(
        format_value(&Value::Number(2.5), "\"100 bar\"?/?"),
        "100 bar5/2"
    );

    // 3) Negative small fraction rounding to 0 must NOT render "-0".
    assert_eq!(format_value(&Value::Number(-0.01), "# ?/?"), "0");
    assert_eq!(format_value(&Value::Number(-0.01), "?/?"), "0");
    assert_eq!(format_value(&Value::Number(-0.01), "0 ?/?"), "0");
    assert_eq!(format_value(&Value::Number(-0.01), "\"$\"# ?/?"), "$0");
    assert_eq!(
        format_for_text_fn(&Value::Number(-0.01), "# ?/?", false),
        Ok("0".into())
    );
    // Non-zero negative fraction keeps minus sign.
    assert_eq!(format_value(&Value::Number(-0.5), "# ?/?"), "-1/2");
    assert_eq!(format_value(&Value::Number(-2.5), "# ?/?"), "-2 1/2");

    // 4) Precision-as-displayed (`displayed_precision`) must skip quoted/bracketed `/`
    //    and round to the real fraction denominator.
    let mut wb = Workbook::new_blank();
    wb.precision_as_displayed = true;
    let sid = wb.styles.intern(CellStyle {
        format: "[$B/.-180A]# ?/4".into(),
        ..Default::default()
    });
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Number(2.3), formula: None });
        sh.set_style(0, 0, sid);
        sh.set(0, 1, Cell { value: Value::Empty, formula: Some("=A1".into()) });
    }
    formula::recalc_all(&mut wb);
    // 2.3 rounded to quarters is 2 1/4 = 2.25.
    assert_eq!(wb.sheet(0).value(0, 1), Value::Number(2.25));
}

#[test]
fn h36_magenta_color_tag_not_misclassified_as_date_format() {
    assert!(!is_date_format("[Magenta]General"));
    assert!(!is_date_format("[Magenta]0.00"));
    assert!(!is_date_format("0;[Magenta]\"Neg\""));

    // Genuine elapsed-time brackets remain date/time formats.
    for elapsed in ["[h]:mm:ss", "[hh]:mm", "[m]:ss", "[mm]", "[s]", "[ss]", "[H]:mm"] {
        assert!(is_date_format(elapsed), "{elapsed} must remain a date/time format");
    }

    let wb = Workbook::new_blank();
    assert_eq!(eval(&wb, r#"=TEXT(12345,"[Magenta]General")"#), FValue::Text("12345".into()));
    assert_eq!(
        format_value(&Value::Number(-5.0), "0;[Magenta]\"Neg\""),
        "Neg"
    );
    assert_eq!(
        format_for_text_fn(&Value::Number(-5.0), "0;[Magenta]\"Neg\"", false),
        Ok("Neg".into())
    );
    assert_eq!(
        format_color(&Value::Number(-5.0), "0;[Magenta]\"Neg\""),
        Some([255, 0, 255])
    );
    assert_eq!(
        format_cell_for_edit(DateSystem::D1900, &Value::Number(12345.0), "[Magenta]General", false),
        "12345"
    );
    assert_eq!(inspect_number_format("[Magenta]#,##0.00").category, 1);
}

#[test]
fn h37_out_of_range_positive_date_serial_and_carry_over_render_hashes_or_text_error() {
    // Out-of-range positive serials in cell-display mode -> "###" (never raw format letters).
    assert_eq!(
        format_value_in(DateSystem::D1900, &Value::Number(20_240_315.0), "yyyy-mm-dd"),
        "###"
    );
    assert_eq!(
        format_value_in(DateSystem::D1900, &Value::Number(20_240_315.0), "hh:mm:ss.000"),
        "###"
    );
    // Rounding carry-over past 9999-12-31 -> "###".
    assert_eq!(
        format_value_in(DateSystem::D1900, &Value::Number(2_958_465.999999), "yyyy-mm-dd hh:mm:ss"),
        "###"
    );
    assert_eq!(
        format_value_in(DateSystem::D1904, &Value::Number(2_957_003.999999), "yyyy-mm-dd hh:mm:ss"),
        "###"
    );
    assert_eq!(
        format_value_in(DateSystem::D1900, &Value::Number(2_958_466.0), "[h]:mm:ss"),
        "###"
    );

    // In TEXT() mode, out-of-range date serials return Err(()) -> #VALUE!.
    assert_eq!(
        format_for_text_fn(&Value::Number(20_240_315.0), "yyyy-mm-dd", false),
        Err(())
    );
    assert_eq!(
        format_for_text_fn(&Value::Number(20_240_315.0), "hh:mm:ss.000", false),
        Err(())
    );
    assert_eq!(
        format_for_text_fn(&Value::Number(2_958_465.999999), "yyyy-mm-dd hh:mm:ss", false),
        Err(())
    );
    assert_eq!(
        format_for_text_fn(&Value::Number(2_957_003.999999), "yyyy-mm-dd hh:mm:ss", true),
        Err(())
    );
    let wb = Workbook::new_blank();
    assert_eq!(eval(&wb, r#"=TEXT(20240315,"yyyy-mm-dd")"#), FValue::Error(ErrKind::Value));

    // Exact upper boundary 9999-12-31 remains valid.
    assert_eq!(
        format_value_in(DateSystem::D1900, &Value::Number(2_958_465.0), "yyyy-mm-dd"),
        "9999-12-31"
    );
    assert_eq!(
        format_value_in(DateSystem::D1904, &Value::Number(2_957_003.0), "yyyy-mm-dd"),
        "9999-12-31"
    );
}

#[test]
fn h38_quoted_backslash_and_bang_do_not_escape_closing_quote_in_section_splitters() {
    let wb = Workbook::new_blank();
    assert_eq!(
        eval(&wb, r#"=TEXT(1,"""Alert!"";""OK""")"#),
        FValue::Text("Alert!".into())
    );
    assert_eq!(
        eval(&wb, r#"=TEXT(-1,"""Alert!"";""OK""")"#),
        FValue::Text("OK".into())
    );

    // Trailing `!` or `\` immediately before closing `"` must not swallow `"`.
    assert_eq!(format_value(&Value::Number(5.0), "0\"!\";-0\"!\";0"), "5!");
    assert_eq!(format_value(&Value::Number(-5.0), "0\"!\";-0\"!\";0"), "-5!");
    assert_eq!(format_value(&Value::Number(0.0), "0\"!\";-0\"!\";0"), "0");
    assert_eq!(format_value(&Value::Number(1.0), "\"C:\\\";\"D:\\\""), "C:\\");
    assert_eq!(format_value(&Value::Number(-1.0), "\"C:\\\";\"D:\\\""), "D:\\");

    // currency.rs section splitters (`first_section`/`second_section`/`third_section`)
    // must likewise treat `\` and `!` literally inside `"..."`.
    let insp_bang = inspect_number_format("#,##0.00;[Red]\"!\"-#,##0.00;\"-\"");
    assert_eq!(insp_bang.category, 1);
    assert_eq!(insp_bang.neg_style, 1);
    assert_eq!(insp_bang.zero_mode, 1);

    let insp_bs = inspect_number_format("#,##0.00;[Red](\"\\\"#,##0.00);\"\"");
    assert_eq!(insp_bs.category, 1);
    assert_eq!(insp_bs.neg_style, 3);
    assert_eq!(insp_bs.zero_mode, 2);
}

#[test]
fn h39_conditional_section_fallback_sign_and_has_neg_marker_escapes() {
    // Unconditional fallback sections that already contain `(` or `-` must NOT prepend a second `-`.
    assert_eq!(
        format_value(&Value::Number(-1234.5), "[>=0]#,##0.00;(#,##0.00)"),
        "(1,234.50)"
    );
    assert_eq!(format_value(&Value::Number(-5.0), "[>=0]0;-0"), "-5");
    // Unconditional fallback without a negative marker still prepends `-`.
    assert_eq!(
        format_value(
            &Value::Number(-500.0),
            "[>=100000000]0!.00,,\"亿元\";[>=10000]0!.0,\"万元\";#,##0.00\"元\""
        ),
        "-500.00元"
    );

    // `E-`, `_-`, `*-`, and escaped `\-` must NOT count as negative-sign markers.
    assert_eq!(
        format_value(&Value::Number(-0.001), "[<0]0.00E-00;0"),
        "-1.00E-03"
    );
    assert_eq!(
        format_value(&Value::Number(-0.001), "[<0]-0.00E-00;0"),
        "-1.00E-03"
    );
    assert_eq!(format_value(&Value::Number(-5.0), "[<0]_-0;0"), "- 5");
    assert_eq!(format_value(&Value::Number(-5.0), "[<0]*-0;0"), "-5");
    assert_eq!(
        format_value(&Value::Number(-5.0), "[<0]000\\-0000;0"),
        "-000-0005"
    );
    // A quoted or escaped sign in front of the digits is the sign.
    assert_eq!(format_value(&Value::Number(-5.0), "[<0]\\-0.00;0.00"), "-5.00");
    assert_eq!(format_value(&Value::Number(-5.0), "[<0]\"-\"0.00;0.00"), "-5.00");
    assert_eq!(format_value(&Value::Number(-5.0), "[<0]\\(0.00\\);0.00"), "(5.00)");
    assert_eq!(format_value(&Value::Number(-5.0), "[<0]\"(净) \"0.00;0.00"), "-(净) 5.00");
}

#[test]
fn h40_1904_mode_rejects_pre_1904_dates_in_manual_and_external_parse() {
    for raw in [
        "1902-05-10",
        "1902-05-10 14:30",
        "1903/12/31",
        "1903年12月31日",
        "1903-12",
        "1900-01-01",
        "1900-02-29",
    ] {
        let manual = parse_cell_input(raw, "", DateSystem::D1904);
        assert_eq!(manual.value, Value::Text(raw.into()), "manual D1904 must reject {raw}");
        assert_eq!(manual.auto_format, None, "manual D1904 auto_format for {raw}");

        let ext = parse_external_text(raw, "", DateSystem::D1904);
        assert_eq!(ext.value, Value::Text(raw.into()), "external D1904 must reject {raw}");
        assert_eq!(ext.auto_format, None, "external D1904 auto_format for {raw}");
    }

    // Month-day shorthand with a pre-1904 default year must also stay Text in 1904 mode.
    let md_pre = parse_cell_input_with_year("05/10", "", DateSystem::D1904, 1902);
    assert_eq!(md_pre.value, Value::Text("05/10".into()));

    // 1904-01-01 (serial 0.0) and later dates are accepted in both paths.
    let d0 = parse_cell_input("1904-01-01", "", DateSystem::D1904);
    assert_eq!(d0.value, Value::Number(0.0));
    assert_eq!(d0.auto_format.as_deref(), Some("yyyy-mm-dd"));

    let d0_ext = parse_external_text("1904-01-01", "", DateSystem::D1904);
    assert_eq!(d0_ext.value, Value::Number(0.0));
    assert_eq!(d0_ext.auto_format.as_deref(), Some("yyyy-mm-dd"));

    let dt0 = parse_cell_input("1904-01-01 14:30", "", DateSystem::D1904);
    let Value::Number(v) = dt0.value else { panic!("expected number") };
    assert!((v - 14.5 / 24.0).abs() < 1e-12);
}

#[test]
fn h41_bracket_currency_symbol_and_iso_take_precedence_over_lcid_only_fallback() {
    let gbp = find_by_code("GBP").unwrap();
    let usd = find_by_code("USD").unwrap();
    let hkd = find_by_code("HKD").unwrap();
    let cny = find_by_code("CNY").unwrap();
    let jpy = find_by_code("JPY").unwrap();
    let aed = find_by_code("AED").unwrap();
    let eur = find_by_code("EUR").unwrap();
    let sek = find_by_code("SEK").unwrap();
    let nok = find_by_code("NOK").unwrap();
    let dkk = find_by_code("DKK").unwrap();

    // Cross-locale symbols / ISO codes must NOT be hijacked by LCID-only fallback.
    assert_eq!(
        detect_currency_in_format("[$£-409]#,##0.00"),
        Some((gbp, CurrencyDisplayMode::Symbol))
    );
    assert_eq!(
        detect_currency_in_format("[$$-804]#,##0.00"),
        Some((usd, CurrencyDisplayMode::Symbol))
    );
    assert_eq!(
        detect_currency_in_format("[$HK$-804]#,##0.00"),
        Some((hkd, CurrencyDisplayMode::Symbol))
    );
    assert_eq!(
        detect_currency_in_format("[$USD-804]#,##0.00"),
        Some((usd, CurrencyDisplayMode::IsoCode))
    );
    assert_eq!(
        detect_currency_in_format("[$JP¥-804]#,##0.00"),
        Some((jpy, CurrencyDisplayMode::Symbol))
    );

    // Exact (symbol, LCID) disambiguation still works for shared symbols (`¥`, `kr`).
    assert_eq!(
        detect_currency_in_format("[$¥-804]#,##0.00"),
        Some((cny, CurrencyDisplayMode::Symbol))
    );
    assert_eq!(
        detect_currency_in_format("[$¥-411]#,##0.00"),
        Some((jpy, CurrencyDisplayMode::Symbol))
    );
    assert_eq!(
        detect_currency_in_format("[$kr-41D]#,##0.00"),
        Some((sek, CurrencyDisplayMode::Symbol))
    );
    assert_eq!(
        detect_currency_in_format("[$kr-414]#,##0.00"),
        Some((nok, CurrencyDisplayMode::Symbol))
    );
    assert_eq!(
        detect_currency_in_format("[$kr-406]#,##0.00"),
        Some((dkk, CurrencyDisplayMode::Symbol))
    );

    // A bare `$` belongs to the country that its LCID names.
    for (format, code) in [
        ("[$$-C09]#,##0.00", "AUD"),
        ("[$$-1009]#,##0.00", "CAD"),
        ("[$$-C04]#,##0.00", "HKD"),
        ("[$$-409]#,##0.00", "USD"),
    ] {
        assert_eq!(
            detect_currency_in_format(format),
            Some((find_by_code(code).unwrap(), CurrencyDisplayMode::Symbol)),
            "{format}"
        );
    }

    // LCID-only fallback remains available for localized native glyphs like Arabic Dirham.
    assert_eq!(
        detect_currency_in_format("[$د.إ.-3801]#,##0.00"),
        Some((aed, CurrencyDisplayMode::Symbol))
    );
    assert_eq!(
        detect_currency_in_format("[$€-2]#,##0.00"),
        Some((eur, CurrencyDisplayMode::Symbol))
    );
}

#[test]
fn m28_scientific_subnormal_exponents_and_two_digit_integer_mantissa() {
    // Subnormal / <= -309 exponents must never produce "infE-...".
    assert_eq!(format_value(&Value::Number(1e-308), "##0.00E+0"), "10.00E-309");
    assert_eq!(
        format_value(&Value::Number(f64::MIN_POSITIVE), "##0.00E+0"),
        "22.25E-309"
    );
    assert_eq!(format_value(&Value::Number(5e-310), "0.00E+00"), "5.00E-310");
    assert_eq!(
        format_value(&Value::Number(f64::from_bits(1)), "0.00E+00"),
        "4.94E-324"
    );
    assert_eq!(format_value(&Value::Number(f64::MAX), "0.00E+00"), "1.80E+308");
    assert_eq!(format_value(&Value::Number(f64::MAX), "##0.00E+0"), "179.77E+306");

    // 2-digit and 3-digit fixed integer mantissa formats (`00.00E+00`, `000.00E+00`).
    assert_eq!(format_value(&Value::Number(12345.0), "00.00E+00"), "12.35E+03");
    assert_eq!(format_value(&Value::Number(1234.0), "00.00E+00"), "12.34E+02");
    assert_eq!(format_value(&Value::Number(0.001234), "00.00E+00"), "12.34E-04");
    assert_eq!(format_value(&Value::Number(99.995), "00.00E+00"), "10.00E+01");
    assert_eq!(format_value(&Value::Number(0.0), "00.00E+00"), "00.00E+00");
    assert_eq!(format_value(&Value::Number(12345.0), "000.00E+00"), "123.45E+02");
}

#[test]
fn m29_text_fn_general_multi_section_colored_and_at_avoid_raw_float_noise() {
    let wb = Workbook::new_blank();
    assert_eq!(eval(&wb, r#"=TEXT(0.1+0.2,"[Red]General")"#), FValue::Text("0.3".into()));
    assert_eq!(eval(&wb, r#"=TEXT(0.1+0.2,"@")"#), FValue::Text("0.3".into()));
    assert_eq!(
        eval(&wb, r#"=TEXT(0.1+0.2,"General;General;General;@")"#),
        FValue::Text("0.3".into())
    );
    assert_eq!(eval(&wb, r#"=TEXT(-(0.1+0.2),"[Red]General")"#), FValue::Text("-0.3".into()));
    assert_eq!(eval(&wb, r#"=TEXT(0.1+0.2,"[>10]0.00")"#), FValue::Text("0.3".into()));
    assert_eq!(eval(&wb, r#"=TEXT(1E-9,"General")"#), FValue::Text("0.000000001".into()));
    assert_eq!(eval(&wb, r#"=TEXT(1E-9,"[Red]General")"#), FValue::Text("0.000000001".into()));
    assert_eq!(eval(&wb, r#"=TEXT(1E-9,"@")"#), FValue::Text("0.000000001".into()));

    assert_eq!(
        format_for_text_fn(&Value::Number(0.1 + 0.2), "[Red]General", false),
        Ok("0.3".into())
    );
    assert_eq!(
        format_for_text_fn(&Value::Number(0.1 + 0.2), "@", false),
        Ok("0.3".into())
    );
}

#[test]
fn m30_accounting_split_matches_format_value_on_neg_zero_dates_and_quoted_at() {
    // 1) Negative value rounding to 0 must not emit "- ¥" on single-section accounting format.
    assert_eq!(
        format_accounting_split(DateSystem::D1900, &Value::Number(-0.001), "_ ¥* #,##0.00_ "),
        Some((" ¥".into(), ' ', "0.00 ".into()))
    );
    // Non-zero negative still emits "-".
    assert_eq!(
        format_accounting_split(DateSystem::D1900, &Value::Number(-12.34), "_ ¥* #,##0.00_ "),
        Some(("- ¥".into(), ' ', "12.34 ".into()))
    );

    // 2) Negative 1900 date or out-of-range positive date with `*` must return None (cell shows "###").
    assert_eq!(
        format_accounting_split(DateSystem::D1900, &Value::Number(-1.0), "yyyy* -mm-dd"),
        None
    );
    assert_eq!(
        format_accounting_split(DateSystem::D1900, &Value::Number(20_240_315.0), "yyyy* -mm-dd"),
        None
    );

    // 3) Quoted "@" must NOT trigger the text section in accounting split.
    assert_eq!(
        format_accounting_split(DateSystem::D1900, &Value::Text("abc".into()), "\"@\"* #,##0"),
        None
    );
    // Unquoted `@` continues to split text properly.
    assert_eq!(
        format_accounting_split(DateSystem::D1900, &Value::Text("abc".into()), "\"Tag:\"* @"),
        Some(("Tag:".into(), ' ', "abc".into()))
    );
}

#[test]
fn m31_dbnum2_rmb_negative_zero_and_two_section_negative() {
    // -0.001 rounds to 0 fen -> "零元整" (never "负零元整").
    assert_eq!(
        format_value(&Value::Number(-0.001), "[DBNum2][$¥-804]#,##0.00"),
        "零元整"
    );

    // Two-section RMB format with `-` in section 2 must keep "负".
    let two_sec = "[DBNum2][$¥-804]#,##0.00;[DBNum2][$¥-804]-#,##0.00";
    assert_eq!(format_value(&Value::Number(-100.0), two_sec), "负壹佰元整");
    assert_eq!(format_value(&Value::Number(-0.001), two_sec), "零元整");
    assert_eq!(format_value(&Value::Number(100.0), two_sec), "壹佰元整");

    let two_sec_red = "[DBNum2][$¥-804]#,##0.00;[Red][DBNum2][$¥-804]-#,##0.00";
    assert_eq!(format_value(&Value::Number(-100.0), two_sec_red), "负壹佰元整");
    assert_eq!(format_color(&Value::Number(-100.0), two_sec_red), Some([255, 0, 0]));

    // Red-without-minus section intentionally omits "负".
    let two_sec_no_sign = "[DBNum2][$¥-804]#,##0.00;[Red][DBNum2][$¥-804]#,##0.00";
    assert_eq!(format_value(&Value::Number(-100.0), two_sec_no_sign), "壹佰元整");
}

#[test]
fn m32_f2_enter_roundtrip_1904_zero_sci_percent_1900_feb29_and_subsecond() {
    // 1) 1904 serial 0.0 -> "1904-01-01" (not "00:00") and roundtrips to 0.0.
    let edit_1904_0 = format_cell_for_edit(DateSystem::D1904, &Value::Number(0.0), "yyyy-mm-dd", false);
    assert_eq!(edit_1904_0, "1904-01-01");
    assert_eq!(
        parse_cell_input(&edit_1904_0, "yyyy-mm-dd", DateSystem::D1904).value,
        Value::Number(0.0)
    );
    let edit_1904_half =
        format_cell_for_edit(DateSystem::D1904, &Value::Number(0.5), "yyyy-mm-dd hh:mm", false);
    assert_eq!(edit_1904_half, "1904-01-01 12:00");
    assert_eq!(
        parse_cell_input(&edit_1904_half, "yyyy-mm-dd hh:mm", DateSystem::D1904).value,
        Value::Number(0.5)
    );
    // Pure time format on 1904 serial 0.0 stays "00:00".
    assert_eq!(
        format_cell_for_edit(DateSystem::D1904, &Value::Number(0.0), "hh:mm", false),
        "00:00"
    );

    // 2) Scientific percentage roundtrip (`1e-13` -> `"1E-11%"` -> `1e-13`).
    let edit_sci_pct = format_cell_for_edit(DateSystem::D1900, &Value::Number(1e-13), "0%", false);
    assert_eq!(edit_sci_pct, "1E-11%");
    let Value::Number(parsed_sci_pct) = parse_cell_input(&edit_sci_pct, "0%", DateSystem::D1900).value else {
        panic!("scientific percentage must parse back as Number, got {edit_sci_pct:?}");
    };
    assert!((parsed_sci_pct - 1e-13).abs() < 1e-25);

    let edit_neg_sci_pct =
        format_cell_for_edit(DateSystem::D1900, &Value::Number(-2.5e-12), "0.00%", false);
    let Value::Number(parsed_neg_sci_pct) =
        parse_cell_input(&edit_neg_sci_pct, "0.00%", DateSystem::D1900).value
    else {
        panic!("negative scientific percentage must parse back as Number");
    };
    assert!((parsed_neg_sci_pct + 2.5e-12).abs() < 1e-24);

    // 3) 1900-02-29 (serial 60.0) roundtrip in 1900 mode.
    let edit_feb29 = format_cell_for_edit(DateSystem::D1900, &Value::Number(60.0), "yyyy-mm-dd", false);
    assert_eq!(edit_feb29, "1900-02-29");
    assert_eq!(
        parse_cell_input(&edit_feb29, "yyyy-mm-dd", DateSystem::D1900).value,
        Value::Number(60.0)
    );
    assert_eq!(
        parse_cell_input("1900/02/29", "", DateSystem::D1900).value,
        Value::Number(60.0)
    );
    assert_eq!(
        parse_cell_input("1900年2月29日", "", DateSystem::D1900).value,
        Value::Number(60.0)
    );

    // 4) Sub-second (millisecond) timestamps preserve fractional seconds on F2+Enter.
    let base_day = date_to_serial_in(DateSystem::D1900, 2024, 3, 15).unwrap();
    let ts_ms = base_day + (14.0 * 3600.0 + 30.0 * 60.0 + 9.256) / 86_400.0;
    let edit_ms = format_cell_for_edit(
        DateSystem::D1900,
        &Value::Number(ts_ms),
        "yyyy-mm-dd hh:mm:ss.000",
        false,
    );
    assert_eq!(edit_ms, "2024-03-15 14:30:09.256");
    let Value::Number(back_ms) =
        parse_cell_input(&edit_ms, "yyyy-mm-dd hh:mm:ss.000", DateSystem::D1900).value
    else {
        panic!("sub-second timestamp must parse back as Number");
    };
    assert!((back_ms - ts_ms).abs() < 1e-11);

    let pure_time_ms = (14.0 * 3600.0 + 30.0 * 60.0 + 9.5) / 86_400.0;
    let edit_t_ms =
        format_cell_for_edit(DateSystem::D1900, &Value::Number(pure_time_ms), "hh:mm:ss.0", false);
    assert_eq!(edit_t_ms, "14:30:09.5");
    let Value::Number(back_t_ms) = parse_cell_input(&edit_t_ms, "hh:mm:ss.0", DateSystem::D1900).value else {
        panic!("sub-second time must parse back as Number");
    };
    assert!((back_t_ms - pure_time_ms).abs() < 1e-11);

    let elapsed_ms = (25.0 * 3600.0 + 0.125) / 86_400.0;
    let edit_e_ms =
        format_cell_for_edit(DateSystem::D1900, &Value::Number(elapsed_ms), "[h]:mm:ss.000", false);
    assert_eq!(edit_e_ms, "25:00:00.125");
    let Value::Number(back_e_ms) = parse_cell_input(&edit_e_ms, "[h]:mm:ss.000", DateSystem::D1900).value else {
        panic!("sub-second elapsed time must parse back as Number");
    };
    assert!((back_e_ms - elapsed_ms).abs() < 1e-11);

    // Out-of-range serial falls back to raw number display in edit bar without overflow.
    assert_eq!(
        format_cell_for_edit(DateSystem::D1900, &Value::Number(20_240_315.0), "yyyy-mm-dd", false),
        "20240315"
    );
}

#[test]
fn m33_grouped_and_parenthesized_input_in_percent_cell_scales_by_100() {
    let g = parse_cell_input("1,200", "0%", DateSystem::D1900);
    assert_eq!(g.value, Value::Number(12.0));
    assert_eq!(g.auto_format, None);

    let gn = parse_cell_input("-1,234.5", "0.00%", DateSystem::D1900);
    let Value::Number(v_gn) = gn.value else { panic!("expected number") };
    assert!((v_gn + 12.345).abs() < 1e-12);
    assert_eq!(gn.auto_format, None);

    let p = parse_cell_input("(15)", "0%", DateSystem::D1900);
    assert_eq!(p.value, Value::Number(-0.15));
    assert_eq!(p.auto_format, None);

    let pg = parse_cell_input("(1,200.5)", "0.0%", DateSystem::D1900);
    let Value::Number(v_pg) = pg.value else { panic!("expected number") };
    assert!((v_pg + 12.005).abs() < 1e-12);
    assert_eq!(pg.auto_format, None);

    // Explicit `%` must NOT be divided twice; explicit currency must NOT be divided by 100.
    assert_eq!(parse_cell_input("15%", "0%", DateSystem::D1900).value, Value::Number(0.15));
    assert_eq!(parse_cell_input("(15%)", "0%", DateSystem::D1900).value, Value::Number(-0.15));
    assert_eq!(parse_cell_input("¥1,000", "0%", DateSystem::D1900).value, Value::Number(1000.0));
    assert_eq!(parse_cell_input("(¥500)", "0%", DateSystem::D1900).value, Value::Number(-500.0));

    // External text parsing preserves v218 invariant (no percent-cell division).
    assert_eq!(parse_external_text("1,200", "0%", DateSystem::D1900).value, Value::Number(1200.0));
}

#[test]
fn m34_custom_units_and_scaled_currency_not_misclassified_as_plain_currency() {
    // Plain custom unit literals must classify as Custom (11), never obscure currencies.
    for unit_fmt in [
        "0.00\" KM\"",
        "0.00\" L\"",
        "0.00\" G\"",
        "0.00\" MT\"",
        "0.00\" P\"",
        "0.00\" Q\"",
        "0.00\" R\"",
        "0.00\" Ft\"",
        "0.00\" Db\"",
        "0.00\" CUP\"",
        "0.00\" TOP\"",
        "0.00\" ALL\"",
    ] {
        let insp = inspect_number_format(unit_fmt);
        assert_eq!(insp.category, 11, "{unit_fmt} must be Custom (11), got {insp:?}");
    }

    // Scaled currencies and currencies with extra unit text must classify as Custom (11).
    for scaled_fmt in [
        "$#,##0.00,,\"M\"",
        "¥#,##0.00,\"千\"",
        "[$¥-804]#,##0.00,\"千\"",
        "_ $* #,##0.00,,\"M\"_ ",
        "$#,##0.00\"/kg\"",
        "[$¥-804]#,##0.00\"万元\"",
    ] {
        let insp = inspect_number_format(scaled_fmt);
        assert_eq!(insp.category, 11, "{scaled_fmt} must be Custom (11), got {insp:?}");
    }

    // Genuine bracket currencies for BAM/HNL/HTG/MZN still classify as Currency (2).
    assert_eq!(inspect_number_format("[$KM-141A] #,##0.00").category, 2);
    assert_eq!(inspect_number_format("[$L-480A] #,##0.00").category, 2);
    assert_eq!(inspect_number_format("[$G] #,##0.00").category, 2);
    assert_eq!(inspect_number_format("[$MT] #,##0.00").category, 2);
    // Clean bare/quoted currency symbols and safe ISO codes still classify as Currency (2).
    assert_eq!(inspect_number_format("$#,##0.00").category, 2);
    assert_eq!(inspect_number_format("¥#,##0.00").category, 2);
    assert_eq!(inspect_number_format("\"HK$\"#,##0.00").category, 2);
    assert_eq!(inspect_number_format("\"USD \"#,##0.00").category, 2);
}

#[test]
fn m35_has_unquoted_char_skips_underscore_and_star_escapes() {
    // `_-` is width spacing, NOT a minus sign -> neg_style 4 (red without minus), NOT 1.
    let insp_pad = inspect_number_format("#,##0.00_-;[Red]#,##0.00_-");
    assert_eq!(insp_pad.category, 1);
    assert_eq!(insp_pad.neg_style, 4);

    // `_*` is width spacing of `*`, NOT an accounting repeat star -> Number (1), NOT Accounting (3).
    let insp_star = inspect_number_format("_*#,##0.00");
    assert_eq!(insp_star.category, 1);

    // `*-` is repeat fill of `-`, NOT a minus sign -> neg_style 4.
    let insp_rep = inspect_number_format("#,##0.00;[Red]*-#,##0.00");
    assert_eq!(insp_rep.neg_style, 4);

    // True accounting format still classifies as Accounting (3).
    assert_eq!(inspect_number_format("_ ¥* #,##0.00_ ").category, 3);
}

#[test]
fn l4_multi_section_colored_format_does_not_color_text_bool_or_error() {
    let three_sec = "[Red]+#,##0.00;[Color10]-#,##0.00;0.00";
    assert_eq!(format_color(&Value::Number(10.0), three_sec), Some([255, 0, 0]));
    assert_eq!(format_color(&Value::Number(-10.0), three_sec), Some([0, 128, 0]));
    assert_eq!(format_color(&Value::Number(0.0), three_sec), None);
    assert_eq!(format_color(&Value::Text("合计".into()), three_sec), None);
    assert_eq!(format_color(&Value::Bool(true), three_sec), None);
    assert_eq!(format_color(&Value::Error(ErrKind::Div0), three_sec), None);
    assert_eq!(format_color(&Value::Empty, three_sec), None);

    // 4-section format colors Text using section 4, still leaves Bool/Error uncolored.
    let four_sec = "[Red]0.00;0.00;0.00;[Blue]@";
    assert_eq!(format_color(&Value::Text("合计".into()), four_sec), Some([0, 0, 255]));
    assert_eq!(format_color(&Value::Bool(true), four_sec), None);
    assert_eq!(format_color(&Value::Error(ErrKind::Na), four_sec), None);

    // 1-section `@` format colors Text, leaves Bool uncolored.
    assert_eq!(format_color(&Value::Text("abc".into()), "[Blue]@"), Some([0, 0, 255]));
    assert_eq!(format_color(&Value::Bool(false), "[Blue]@"), None);

    // End-to-end display::view_at check (exercises `format_display_parts`).
    let mut wb = Workbook::new_blank();
    let sid = wb.styles.intern(CellStyle {
        format: three_sec.into(),
        color: [10, 20, 30],
        ..Default::default()
    });
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("合计".into()), formula: None });
        sh.set_style(0, 0, sid);
        sh.set(0, 1, Cell { value: Value::Bool(true), formula: None });
        sh.set_style(0, 1, sid);
        sh.set(0, 2, Cell { value: Value::Error(ErrKind::Div0), formula: None });
        sh.set_style(0, 2, sid);
        sh.set(0, 3, Cell { value: Value::Number(5.0), formula: None });
        sh.set_style(0, 3, sid);
    }
    assert_eq!(display::view_at(&wb, wb.sheet(0), 0, 0, None).unwrap().color, [10, 20, 30]);
    assert_eq!(display::view_at(&wb, wb.sheet(0), 0, 1, None).unwrap().color, [10, 20, 30]);
    assert_eq!(display::view_at(&wb, wb.sheet(0), 0, 2, None).unwrap().color, [10, 20, 30]);
    assert_eq!(display::view_at(&wb, wb.sheet(0), 0, 3, None).unwrap().color, [255, 0, 0]);
}

#[test]
fn l5_double_signed_currency_rejected_in_manual_and_external_parse() {
    for bad in ["+¥-100", "+$+100", "+¥+100", "-¥-100", "-¥+100", "+€-50.5"] {
        assert_eq!(
            parse_cell_input(bad, "", DateSystem::D1900).value,
            Value::Text(bad.into()),
            "manual input must reject double-signed currency {bad:?}"
        );
        assert_eq!(
            parse_external_text(bad, "", DateSystem::D1900).value,
            Value::Text(bad.into()),
            "external text must reject double-signed currency {bad:?}"
        );
    }

    // Valid single-signed currency inputs still parse properly.
    assert_eq!(parse_cell_input("+¥100", "", DateSystem::D1900).value, Value::Number(100.0));
    assert_eq!(parse_cell_input("-¥100", "", DateSystem::D1900).value, Value::Number(-100.0));
    assert_eq!(parse_cell_input("¥-100", "", DateSystem::D1900).value, Value::Number(-100.0));
    assert_eq!(parse_cell_input("¥+100", "", DateSystem::D1900).value, Value::Number(100.0));
}

#[test]
fn l6_format_cell_for_edit_checks_active_numeric_section_only() {
    assert_eq!(
        format_cell_for_edit(DateSystem::D1900, &Value::Number(1234.5), "0.00;yyyy-mm-dd", false),
        "1234.5"
    );
    assert_eq!(
        format_cell_for_edit(DateSystem::D1900, &Value::Number(-5.0), "yyyy-mm-dd;0.00", false),
        "-5"
    );
    assert_eq!(
        format_cell_for_edit(DateSystem::D1900, &Value::Number(45_366.0), "yyyy-mm-dd;0.00", false),
        "2024-03-15"
    );
    assert_eq!(
        format_cell_for_edit(DateSystem::D1900, &Value::Number(0.15), "0.00;0%", false),
        "0.15"
    );
    assert_eq!(
        format_cell_for_edit(DateSystem::D1900, &Value::Number(-0.15), "0.00;0%", false),
        "-15%"
    );
    assert_eq!(
        format_cell_for_edit(DateSystem::D1900, &Value::Number(45_366.0), "yyyy-mm-dd;0000/00/00", false),
        "2024-03-15"
    );
}
