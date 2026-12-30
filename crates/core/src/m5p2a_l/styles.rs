#![cfg(test)]

use super::*;
fn fixture(name: &str, color: &str, override_fmt: bool) -> Workbook {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("styles.xlsx");
    let mut w = Workbook::new_blank();
    put(&mut w, 0, 0, Value::Number(1234.5));
    xlsx::save_atomic(&p, &w).unwrap();
    let mut xfs = String::new();
    let mut rows = String::new();
    for (i, id) in [0, 5, 6, 7, 8, 4, 9].into_iter().enumerate() {
        xfs.push_str(&format!(r#"<xf numFmtId="{id}" fontId="0" borderId="1" fillId="0" xfId="0" applyBorder="1" applyNumberFormat="1"/>"#));
        if i > 0 {
            rows.push_str(&format!(r#"<row r="{i}"><c r="A{i}" s="{i}"><v>1234.5</v></c><c r="B{i}" s="{i}"><v>-1234.5</v></c></row>"#));
        }
    }
    let borders = ["left", "right", "top", "bottom", "diagonal"]
        .map(|edge| format!(r#"<{edge} style="thin"><color {color}/></{edge}>"#))
        .join("");
    let fmt = if override_fmt {
        r#"<numFmts count="1"><numFmt numFmtId="7" formatCode="0.000"/></numFmts>"#
    } else {
        ""
    };
    let rgb = format!(
        r#"{}<rgbColor rgb="FF123456"/>"#,
        r#"<rgbColor rgb="FF000000"/>"#.repeat(10)
    );
    let styles = format!(
        r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">{fmt}<fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="2"><border/><border diagonalUp="1">{borders}</border></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="7">{xfs}</cellXfs><cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles><colors><indexedColors>{rgb}</indexedColors></colors></styleSheet>"#
    );
    let sheet = format!(
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>{rows}</sheetData></worksheet>"#
    );
    crate::patch::append_entry(&p, "xl/styles.xml", styles.as_bytes()).unwrap();
    crate::patch::append_entry(&p, "xl/worksheets/sheet1.xml", sheet.as_bytes()).unwrap();
    sample(name, &p);
    xlsx::load(&p).unwrap()
}
#[test]
fn m5p2a_l_198_builtin_currency_ids_honor_decimals_and_custom_overrides() {
    let mut w = fixture("198-currency", r#"rgb="FF123456""#, false);
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("roundtrip.xlsx");
    for _ in 0..2 {
        for r in 0..4 {
            let expected = if r < 2 { "¥1,235" } else { "¥1,234.50" };
            let got = w.display_cell(0, r, 0).to_string();
            assert_eq!(got.trim(), expected, "row={r}");
            assert!(w.display_cell(0, r, 1).contains(expected));
        }
        assert_eq!(
            crate::formula::eval_formula(&w, 0, "=SUM(A1:A4)").display(),
            "4938"
        );
        for (row, want) in [(1, "C0"), (2, "C0-"), (3, "C2"), (4, "C2-")] {
            let formula = format!("=CELL(\"format\",A{row})");
            assert_eq!(
                crate::formula::eval_formula(&w, 0, &formula).display(),
                want
            );
        }
        xlsx::save_atomic(&p, &w).unwrap();
        w = xlsx::load(&p).unwrap();
    }
    let w = fixture("198-override", r#"rgb="FF123456""#, true);
    assert_eq!(w.display_cell(0, 2, 0).to_string(), "1234.500");
}
fn copied(w: &Workbook) -> Workbook {
    let mut dest = Workbook::new_blank();
    dest.sheets = vec![Sheet::new("Target")];
    let patch =
        crate::room_tx::SheetTabPatch::prepare_insert_sheet(&dest, w, w.sheet(0), 1).unwrap();
    assert!(patch.apply(&mut dest, true));
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("copy.xlsx");
    xlsx::save_atomic(&p, &dest).unwrap();
    xlsx::load(&p).unwrap()
}
#[test]
fn m5p2a_l_165_ordinary_borders_use_the_workbook_palette() {
    for (name, color) in [
        ("165-palette", r#"indexed="10""#),
        ("165-direct", r#"rgb="FF123456""#),
    ] {
        let w = fixture(name, color, false);
        for sheet in [0, 1] {
            let book = if sheet == 0 { &w } else { &copied(&w) };
            let style = book.styles.get(book.sheet(sheet).style_of(0, 0));
            for edge in &style.border {
                assert_eq!(edge.color, [18, 52, 86], "{name}");
            }
        }
    }
}
#[test]
fn m5p2a_l_13_diagonal_borders_use_the_same_palette_and_theme_as_other_edges() {
    for (name, color) in [
        ("13-palette", r#"indexed="10""#),
        ("13-direct", r#"rgb="FF123456""#),
        ("13-theme", r#"theme="4" tint="0.25""#),
    ] {
        let w = fixture(name, color, false);
        for sheet in [0, 1] {
            let book = if sheet == 0 { &w } else { &copied(&w) };
            let style = book.styles.get(book.sheet(sheet).style_of(0, 0));
            let diagonal = style.diagonal.as_ref().unwrap();
            assert!(diagonal.up);
            assert_ne!(diagonal.color, [0, 0, 0], "{name}");
            if name == "13-theme" {
                assert_eq!(diagonal.color, style.border[0].color);
            } else {
                assert_eq!(diagonal.color, [18, 52, 86]);
            }
        }
    }
}
