#![cfg(test)]
use super::*;

#[test]
fn m5p2d_188_rich_runs_keep_own_color_and_explicit_normal_weight() {
    use crate::richtext::resolved_run;
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("rich-source.xlsx");
    let mut book = crate::Workbook::new_blank();
    book.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::text("source"),
            formula: None,
        },
    );
    crate::xlsx::save(&source, &book).unwrap();
    let parts = crate::patch::sheet_targets(&source).unwrap();
    let mut sst =
        String::from(r#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#);
    let mut sheet = String::from(
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#,
    );
    for (i, prop) in [
        r#"<color indexed="10"/>"#,
        r#"<color theme="4"/>"#,
        r#"<color rgb="FF112233"/>"#,
        r#"<b val="0"/>"#,
    ]
    .into_iter()
    .enumerate()
    {
        let runs = format!(r#"<r><rPr>{prop}</rPr><t>甲</t></r><r><t>乙</t></r>"#);
        sst.push_str(&format!("<si>{runs}</si>"));
        let r = i + 1;
        sheet.push_str(&format!(r#"<row r="{r}"><c r="A{r}" t="s"><v>{i}</v></c><c r="B{r}" t="inlineStr"><is>{runs}</is></c></row>"#));
    }
    sst.push_str("</sst>");
    sheet.push_str("</sheetData></worksheet>");
    crate::fixups::write_parts(
        &source,
        &[
            ("xl/sharedStrings.xml".into(), sst.into_bytes()),
            (parts[&book.sheets[0].name].clone(), sheet.into_bytes()),
        ],
    )
    .unwrap();
    let loaded = crate::xlsx::load(&source).unwrap();
    let base = crate::style::CellStyle {
        bold: true,
        ..Default::default()
    };
    let check = |sheet: &Sheet| {
        for c in 0..=1 {
            for r in 0..=3 {
                let runs = &sheet.rich[&(r, c)];
                assert_eq!(runs.len(), 2);
                match r {
                    0 => assert_eq!(runs[0].color, Some([255, 0, 0])),
                    1 => assert!(runs[0].color.is_some()),
                    2 => assert_eq!(runs[0].color, Some([17, 34, 51])),
                    _ => assert!(!resolved_run(&runs[0], &base).bold),
                }
                assert!(resolved_run(&runs[1], &base).bold);
            }
        }
    };
    check(loaded.sheet(0));
    let mut fresh = crate::Workbook::new_blank();
    fresh.sheets[0] = loaded.sheet(0).clone();
    fresh.styles = loaded.styles.clone();
    let dst = tmp.path().join("rich-fresh.xlsx");
    crate::xlsx::save(&dst, &fresh).unwrap();
    let copy = crate::xlsx::load(&dst).unwrap();
    check(copy.sheet(0));
    let parts = crate::patch::sheet_targets(&dst).unwrap();
    let mut zip = zip::ZipArchive::new(std::fs::File::open(dst).unwrap()).unwrap();
    let xml = xml_part(&mut zip, &parts[&fresh.sheets[0].name]).unwrap();
    for attr in [r#"indexed="10""#, r#"theme="4""#, r#"b val="0""#] {
        assert!(xml.matches(attr).count() >= 2, "{attr}");
    }
}

#[test]
fn m5p2d_188_custom_rich_palette_survives_copy_and_edited_color_takes_priority() {
    let xml = r#"<is><r><rPr><color theme="4" tint="0.25"/></rPr><t>甲</t></r><r><rPr><color indexed="10"/></rPr><t>乙</t></r></is>"#;
    let mut reader = Reader::from_str(xml);
    reader.read_event().unwrap();
    let (text, runs) = string_item_with(&mut reader, None, None, false).unwrap();
    let mut palette = ParsedStylesBook::default();
    palette.theme_palette[crate::style_theme::scheme_index(4)] = [23, 45, 67];
    palette.indexed_palette[10] = [89, 101, 112];
    let mut book = crate::Workbook::new_blank();
    let sh = &mut book.sheets[0];
    sh.set(
        0,
        0,
        Cell {
            value: Value::Text(text),
            formula: None,
        },
    );
    sh.rich.insert((0, 0), runs);
    finish_rich_sources(sh, &book.styles, Some(&palette));
    let mut copied = sh.rich[&(0, 0)].clone();
    assert_eq!(
        copied[0].color,
        Some(crate::style_theme::tint_rgb([23, 45, 67], 0.25))
    );
    assert_eq!(copied[1].color, Some([89, 101, 112]));
    let cell = sh.get(0, 0).unwrap().into_owned();
    sh.set(2, 1, cell.clone());
    let saved = super::super::fresh::encode_rich_inline(&copied, "x:", &cell);
    assert!(saved.contains(r#"x:color theme="4" tint="0.25""#));
    assert!(saved.contains(r#"x:color indexed="10""#));
    copied[0].color = Some([17, 34, 51]);
    let saved =
        super::super::fresh::encode_rich_inline(&copied, "", sh.get(2, 1).unwrap().as_ref());
    assert!(!saved.contains(r#"theme="4""#));
    assert!(saved.contains(r#"rgb="FF112233""#));
}
