#![cfg(windows)]

use sheetcore::{
    Workbook,
    formula::{self, FValue},
};

#[test]
fn windows_casing_and_raw_utf16_formula_results() {
    use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;
    let mut locale = [0u16; 85];
    let n = unsafe { GetUserDefaultLocaleName(locale.as_mut_ptr(), 85) };
    let locale = String::from_utf16_lossy(&locale[..(n - 1).max(0) as usize]);
    // Turkish and Azeri have their own dotted/dotless-I rules.
    let mut wb = Workbook::new_blank();
    wb.compatibility_version = 1;
    if !locale.starts_with("tr") && !locale.starts_with("az") {
        for (formula, expected) in [
            (r#"=UPPER("straße")"#, "STRAßE"),
            (r#"=LOWER("İstanbul")"#, "istanbul"),
            (r#"=PROPER("İstanbul")"#, "Istanbul"),
            (r#"=PROPER("σςΣ")"#, "Σςς"),
            (r#"=LOWER("Σ!Σ")"#, "ς!ς"),
            (r#"=LOWER("AΣ1B")"#, "aσ1b"),
        ] {
            assert_eq!(
                formula::eval_formula(&wb, 0, formula),
                FValue::text(expected),
                "{formula}"
            );
        }
    }
    for name in ["LOWER", "UPPER", "PROPER"] {
        let f = format!(r#"={name}(MID("😀",1,1))"#);
        let FValue::Text(result) = formula::eval_formula(&wb, 0, &f) else {
            panic!("{f}")
        };
        assert_eq!(result.unpaired_units(), Some(&[0xd83d][..]), "{f}");
    }
}

#[test]
fn b_functions_use_separate_encoded_lengths_and_slice_positions() {
    use windows_sys::Win32::Globalization::{GetACP, GetLocaleInfoEx, LOCALE_IDEFAULTANSICODEPAGE};
    let mut codepage = [0u16; 16];
    let n = unsafe {
        GetLocaleInfoEx(
            std::ptr::null(),
            LOCALE_IDEFAULTANSICODEPAGE,
            codepage.as_mut_ptr(),
            16,
        )
    };
    if n <= 1 || String::from_utf16_lossy(&codepage[..n as usize - 1]) != "936" {
        return;
    }
    let mut wb = Workbook::new_blank();
    wb.compatibility_version = 1;
    for (f, value) in [
        (r#"=LEFTB("A中B",2)"#, FValue::text("A ")),
        (r#"=RIGHTB("A中B",2)"#, FValue::text(" B")),
        (r#"=LEFTB("A😀B",2)"#, FValue::text("A😀")),
        (r#"=RIGHTB("A中😀B",3)"#, FValue::text("中😀B")),
        (r#"=MIDB("A中B",3,0)"#, FValue::text(" ")),
        (r#"=REPLACEB("A中B",3,0,"x")"#, FValue::text("A x")),
        (r#"=FINDB("","A中B",99)"#, FValue::number(5.0)),
        (r#"=SEARCHB("??","中")"#, FValue::number(1.0)),
        (r#"=ISERROR(SEARCHB("?","中"))"#, FValue::Bool(true)),
        (r#"=SEARCHB("*B","A😀B",3)"#, FValue::number(3.0)),
    ] {
        assert_eq!(formula::eval_formula(&wb, 0, f), value, "{f}");
    }
    let FValue::Text(half) = formula::eval_formula(&wb, 0, r#"=MIDB("😀",2,1)"#) else {
        panic!()
    };
    assert_eq!(half.unpaired_units(), Some(&[0xde00][..]));
    if unsafe { GetACP() } == 65001 {
        assert_eq!(
            formula::eval_formula(&wb, 0, r#"=LENB("A中😀")"#),
            FValue::number(8.0)
        );
        assert_eq!(
            formula::eval_formula(&wb, 0, r#"=LENB(MIDB("😀",2,1))"#),
            FValue::number(3.0)
        );
    }
}
