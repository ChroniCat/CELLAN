use sheetcore::{Cell, Value, Workbook, crypto, dv, excel_multiselect_file, patch, xlsx};

fn rule_book() -> Workbook {
    let mut wb = Workbook::new_blank();
    let sheet = wb.sheet_mut(0);
    sheet.dv.push(dv::DataValidation {
        kind: dv::DvKind::List,
        f1: r#""甲,乙""#.into(),
        ranges: vec![(2, 0, 2, 0)],
        multi_select: true,
        show_dropdown: true,
        allow_blank: true,
        ..Default::default()
    });
    sheet.dv_dirty = true;
    wb
}

#[test]
fn portable_export_preserves_the_source_package_and_uses_current_edits() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("原件.xlsx");
    let destination = dir.path().join("多选.xlsx");
    xlsx::save_atomic(&source, &rule_book()).unwrap();
    patch::append_entries(
        &source,
        &[("customXml/vendor-data.xml".into(), b"<vendor/>".to_vec())],
    )
    .unwrap();
    let original = std::fs::read(&source).unwrap();
    let mut wb = xlsx::load(&source).unwrap();
    wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(42.),
            formula: None,
        },
    );
    assert_eq!(
        excel_multiselect_file::export(&wb, &destination).unwrap(),
        1
    );
    assert_eq!(std::fs::read(&source).unwrap(), original);
    let saved = xlsx::load(&destination).unwrap();
    assert_eq!(saved.sheet(0).value(0, 0), Value::Number(42.));
    assert_eq!(
        xlsx::read_part(&destination, "customXml/vendor-data.xml").unwrap(),
        b"<vendor/>"
    );
    assert_eq!(wb.sheets.len(), 1);
    assert!(wb.sheet(0).dv[0].multi_select);
    assert!(excel_multiselect_file::export(&wb, &source).is_err());
    let previous = std::fs::read(&destination).unwrap();
    assert!(excel_multiselect_file::export(&wb, &destination).is_err());
    assert_eq!(std::fs::read(&destination).unwrap(), previous);
}

#[test]
fn portable_export_retains_the_open_password_and_refuses_a_signed_source() {
    let dir = tempfile::tempdir().unwrap();
    let encrypted = dir.path().join("加密.xlsx");
    let dest = dir.path().join("副本.xlsx");
    let mut wb = rule_book();
    wb.encryption = Some(crypto::EncryptionSettings {
        password: "fixture".into(),
        spin: 5,
    });
    xlsx::save_atomic(&encrypted, &wb).unwrap();
    let wb = xlsx::load_with_password(&encrypted, "fixture").unwrap();
    assert_eq!(excel_multiselect_file::export(&wb, &dest).unwrap(), 1);
    assert!(crypto::needs_password(&dest));
    assert!(xlsx::load_with_password(&dest, "wrong").is_err());
    assert!(xlsx::load_with_password(&dest, "fixture").is_ok());

    let signed = dir.path().join("已签署.xlsx");
    xlsx::save_atomic(&signed, &rule_book()).unwrap();
    let root = String::from_utf8(xlsx::read_part(&signed, "_rels/.rels").unwrap()).unwrap();
    let updated = root.replace("</Relationships>", r#"<Relationship Id="signed" Type="http://schemas.openxmlformats.org/package/2006/relationships/digital-signature/origin" Target="custom/origin.psdsor"/></Relationships>"#);
    patch::append_entries(&signed, &[("_rels/.rels".into(), updated.into_bytes())]).unwrap();
    let out = dir.path().join("签名副本.xlsx");
    let wb = xlsx::load(&signed).unwrap();
    let err = excel_multiselect_file::export(&wb, &out).unwrap_err();
    assert!(format!("{err:#}").contains("签名"));
    assert!(!out.exists());
}

#[test]
fn a_macro_enabled_source_keeps_its_original_project_in_an_xlsm_copy() {
    let source =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/real_macro.xlsm");
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("portable.xlsm");
    let mut wb = xlsx::load(&source).unwrap();
    assert!(wb.has_vba);
    wb.sheet_mut(0).dv.push(rule_book().sheet(0).dv[0].clone());
    wb.sheet_mut(0).dv_dirty = true;
    assert!(excel_multiselect_file::export(&wb, &dest.with_extension("xlsx")).is_err());
    assert_eq!(excel_multiselect_file::export(&wb, &dest).unwrap(), 1);
    assert_eq!(
        xlsx::read_part(&dest, "xl/vbaProject.bin").unwrap(),
        xlsx::read_part(&source, "xl/vbaProject.bin").unwrap()
    );
    for (part, element) in [
        ("xl/workbook.xml", "workbookPr"),
        ("xl/worksheets/sheet1.xml", "sheetPr"),
    ] {
        let code_name = |file: &std::path::Path| {
            let xml = String::from_utf8(xlsx::read_part(file, part).unwrap()).unwrap();
            roxmltree::Document::parse(&xml)
                .unwrap()
                .descendants()
                .find(|n| n.has_tag_name(element))
                .and_then(|n| n.attribute("codeName"))
                .map(str::to_owned)
        };
        assert!(code_name(&source).is_some());
        assert_eq!(code_name(&source), code_name(&dest), "{part}");
    }
}
