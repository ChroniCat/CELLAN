#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1373_explicit_off_beats_stale_fit_dimensions() {
    let w = crate::Workbook::new_blank();
    for (on, fit, expected) in [
        ("0", true, false),
        ("false", true, false),
        ("", true, true),
        ("1", true, true),
        ("true", true, true),
        ("0", false, false),
    ] {
        let pr = if on == "" {
            String::new()
        } else {
            format!(r#"<sheetPr><pageSetUpPr fitToPage="{on}"/></sheetPr>"#)
        };
        let dims = if fit {
            r#"fitToWidth="1" fitToHeight="0""#
        } else {
            ""
        };
        let xml = format!(
            r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">{pr}<sheetData><row r="1"><c r="A1"><v>42</v></c></row></sheetData><pageSetup scale="70" {dims}/></worksheet>"#
        );
        let setup = parse_page_setup(&xml);
        assert_eq!(setup.fit_to_page, expected, "{on}");
        if !expected {
            assert_eq!(setup.scale, 70);
            assert!((setup.scale_factor(w.sheet(0)) - 0.7).abs() < 1e-6);
        }
    }
}
