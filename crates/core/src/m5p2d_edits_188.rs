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

#[test]
fn m5p2d_188_identical_labels_keep_distinct_run_sources_after_dictionary_compression() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("colors.xlsx");
    let mut seed = crate::Workbook::new_blank();
    seed.sheets[0].set(0, 0, Cell { value: Value::text("seed"), formula: None });
    crate::xlsx::save(&path, &seed).unwrap();
    let parts = crate::patch::sheet_targets(&path).unwrap();
    let mut sheet = String::from(
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#,
    );
    // Fill an entire page. Both inline and shared strings must survive switching
    // out of sparse storage. The displayed text is deliberately identical.
    let mut sst = String::from(r#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#);
    let runs = [10, 12].map(|index| {
        format!(r#"<r><rPr><color indexed="{index}"/></rPr><t>甲</t></r><r><t>乙</t></r>"#)
    });
    for run in &runs {
        sst.push_str(&format!("<si>{run}</si>"));
    }
    sst.push_str("</sst>");
    for row in 1..=256 {
        let i = (row - 1) % 2;
        sheet.push_str(&format!(
            r#"<row r="{row}"><c r="A{row}" t="s"><v>{i}</v></c><c r="B{row}" t="inlineStr"><is>{}</is></c></row>"#,
            runs[i]
        ));
    }
    sheet.push_str("</sheetData></worksheet>");
    crate::fixups::write_parts(&path, &[
        ("xl/sharedStrings.xml".into(), sst.into_bytes()),
        (parts[&seed.sheets[0].name].clone(), sheet.into_bytes()),
    ]).unwrap();
    let loaded = crate::xlsx::load(&path).unwrap();
    let check = |sh: &Sheet| {
        for col in 0..2 {
            for row in 0..256 {
                let cell = sh.get_view(row, col).unwrap();
                let text = cell.literal_text().unwrap();
                let index = (row % 2) as usize;
                assert_eq!(text, &crate::model::CellText::from("甲乙"));
                assert_eq!(text.run_sources()[0].indexed, Some([10, 12][index]), "row {row}, col {col}");
                assert_eq!(sh.rich[&(row, col)][0].color, Some([[255, 0, 0], [0, 0, 255]][index]));
            }
        }
    };
    check(loaded.sheet(0));
    let mut fresh = crate::Workbook::new_blank();
    fresh.sheets[0] = loaded.sheet(0).clone();
    fresh.styles = loaded.styles.clone();
    let out = tmp.path().join("rebuilt.xlsx");
    crate::xlsx::save(&out, &fresh).unwrap();
    check(crate::xlsx::load(&out).unwrap().sheet(0));
}

#[test]
fn m5p2d_188_text_dictionary_bound_counts_sources_without_changing_formula_equality() {
    use crate::model::CellText;
    use crate::richtext::RunSource;
    use crate::store::{DICT_TEXT_MAX_UNIQUE, ValueSlab};
    let rich = |text: CellText| text.with_run_sources(vec![RunSource {
        text: "same".into(),
        bold_off: true,
        ..Default::default()
    }]);
    let plain = CellText::from("same");
    let styled = rich(plain.clone());
    assert_eq!(plain, styled);
    assert!(!plain.same_stored_value(&styled));
    assert!(styled.same_stored_value(&rich(plain.clone())));
    let units = vec![0xd800, 65];
    let raw = CellText::from_utf16(units.clone());
    let rich_raw = rich(raw.clone());
    assert_eq!(rich_raw.unpaired_units(), Some(units.as_slice()));
    assert_eq!(raw, rich_raw);
    assert!(!raw.same_stored_value(&rich_raw));

    let cap = DICT_TEXT_MAX_UNIQUE;
    for unique in [cap - 1, cap, cap + 1, 256] {
        let vals: Vec<_> = (0..256)
            .map(|i| Value::text(format!("SKU-{}", i % unique)))
            .collect();
        let slab = ValueSlab::from_vec(vals.clone());
        assert_eq!(slab.is_dict_text(), unique <= cap);
        assert_eq!(&*slab, vals.as_slice());
    }
    let mut vals: Vec<_> = (0..cap - 1)
        .map(|i| Value::text(format!("SKU-{i}")))
        .collect();
    vals.push(Value::Text(plain));
    vals.resize(256, Value::Text(styled.clone()));
    let slab = ValueSlab::from_vec(vals);
    assert!(!slab.is_dict_text());
    assert!(slab[cap].same_stored_value(&Value::Text(styled)));
}
