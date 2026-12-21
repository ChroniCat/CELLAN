use sheetcore::{Cell, Value, Workbook, crypto, xlsx};
use std::path::{Path, PathBuf};
fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/office-compat")
        .join(name)
}
fn check_cells(wb: &Workbook) {
    assert_eq!(wb.sheet(0).value(0, 0), Value::Number(17.));
    assert_eq!(wb.sheet(0).value(0, 1), Value::Number(34.));
    assert!(
        wb.sheet(0).get(0, 1).unwrap().formula.is_some(),
        "formula missing"
    );
}
fn check_format(wb: &Workbook, name: &str) {
    let sh = wb.sheet(0);
    let style = wb.styles.get(sh.style_of(0, 0));
    assert!(style.bold && style.italic, "{name}: {style:?}");
    assert_eq!(style.size, 14., "{name}");
    assert_eq!(style.format, "#,##0.00", "{name}");
    assert_eq!(style.color, [1, 2, 3], "{name}");
    assert_eq!(style.fill, Some([40, 50, 60]), "{name}");
    assert_eq!(style.halign, 2, "{name}");
    assert_ne!(style.border[3].style, 0, "{name}");
    assert_eq!(sh.merges.at(1, 4), Some((1, 3, 1, 4)), "{name}");
    assert!(sh.cols.size(0) > 130., "{name}");
}
#[test]
fn excel_and_wps_binary_workbooks_import_cells_and_keep_the_source() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["real.xlsb", "native.et", "native.ett"] {
        let path = dir.path().join(name);
        std::fs::copy(fixture(name), &path).unwrap();
        let before = std::fs::read(&path).unwrap();
        let (wb, _) = xlsx::load_diag(&path).unwrap();
        check_cells(&wb);
        check_format(&wb, name);
        if name != "real.xlsb" {
            assert!(xlsx::save_atomic(&path, &wb).is_err());
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let new = dir.path().join(format!("{name}.xlsx"));
        xlsx::save_atomic(&new, &wb).unwrap();
        let copy = xlsx::load(&new).unwrap();
        check_cells(&copy);
        check_format(&copy, name);
    }
}
#[test]
fn actual_excel_97_encryption_checks_password_and_retains_confidentiality_on_export() {
    let path = fixture("real.xls");
    assert!(crypto::needs_password(&path));
    assert!(xlsx::load(&path).is_err());
    assert!(crypto::verify_password(&path, "wrong").is_err());
    crypto::verify_password(&path, "test-pass").unwrap();
    assert!(xlsx::load_with_password(&path, "wrong").is_err());
    let wb = xlsx::load_with_password(&path, "test-pass").unwrap();
    check_cells(&wb);
    let dir = tempfile::tempdir().unwrap();
    let new = dir.path().join("copy.xlsx");
    xlsx::save_atomic(&new, &wb).unwrap();
    assert!(crypto::needs_password(&new));
    check_cells(&xlsx::load_with_password(&new, "test-pass").unwrap());
}
#[test]
fn excel_write_reservation_requires_modify_password_and_protects_copies() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.xlsx");
    std::fs::copy(fixture("writelock.xlsx"), &path).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    let guard = wb.file_sharing.as_mut().unwrap();
    assert!(guard.read_only_recommended && guard.requires_password());
    assert!(!guard.authorize("wrong"));
    wb.sheet_mut(0).set(
        1,
        0,
        Cell {
            value: Value::Number(88.),
            formula: None,
        },
    );
    assert!(xlsx::save_atomic(&path, &wb).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let copy = dir.path().join("copy.xlsx");
    xlsx::save_atomic(&copy, &wb).unwrap();
    assert!(
        xlsx::load(&copy)
            .unwrap()
            .file_sharing
            .unwrap()
            .requires_password()
    );
    assert!(wb.file_sharing.as_mut().unwrap().authorize("write-pass"));
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!(
        xlsx::load(&path).unwrap().sheet(0).value(1, 0),
        Value::Number(88.)
    );
}
#[test]
fn prefixed_workbook_and_sha256_range_protection_remain_enforced() {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    let b64 = base64::engine::general_purpose::STANDARD;
    let salt = b"test-salt";
    let mut data = salt.to_vec();
    data.extend("good".encode_utf16().flat_map(u16::to_le_bytes));
    let mut h = Sha256::digest(data);
    for i in 0..9u32 {
        h = Sha256::digest([&h[..], &i.to_le_bytes()].concat());
    }
    let wbxml = format!(
        r#"<x:workbook xmlns:x="urn:test"><x:workbookProtection lockStructure="1" workbookAlgorithmName="SHA-256" workbookSpinCount="9" workbookSaltValue="{}" workbookHashValue="{}"/><x:sheets/></x:workbook>"#,
        b64.encode(salt),
        b64.encode(h)
    );
    let p = sheetcore::protection::parse_workbook_tag(&wbxml).unwrap();
    assert!(p.lock_structure && p.verify("good") && !p.verify("bad"));
    let xml = sheetcore::patch::set_workbook_protection(&wbxml, Some(&p));
    assert_eq!(sheetcore::protection::parse_workbook_tag(&xml), Some(p));
    assert!(
        sheetcore::protection::parse_workbook_tag(&sheetcore::patch::set_workbook_protection(
            &xml, None
        ))
        .is_none()
    );
    let acl = sheetcore::protection::parse_protected_range_tag(
        r#"<protectedRange name="Group" sqref="B1" securityDescriptor="D:A"/>"#,
    )
    .unwrap();
    assert!(acl.has_password() && !acl.verify(""));
    assert!(acl.to_xml().contains("securityDescriptor"));
}

#[test]
fn prefixed_external_parts_use_unique_ids_and_preserve_foreign_nodes() {
    use sheetcore::{
        patch,
        xlinks::{self, ExternalBook},
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("links.xlsx");
    xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
    let main = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    let relationships = "http://schemas.openxmlformats.org/package/2006/relationships";
    let types = "http://schemas.openxmlformats.org/package/2006/content-types";
    let wb = format!(
        r#"<x:workbook xmlns:x="{main}" xmlns:foreign="urn:foreign"><x:sheets/><x:definedNames/><foreign:externalReferences/></x:workbook>"#
    );
    let rel = format!(
        r#"<p:Relationships xmlns:p="{relationships}"><p:Relationship Id = 'rId1' Type='sheet' Target='worksheets/sheet1.xml'/></p:Relationships>"#
    );
    let ct = format!(
        r#"<c:Types xmlns:c="{types}"><c:Override PartName='/xl/externalLinks/externalLink1.xml' ContentType='application/vnd.openxmlformats-officedocument.spreadsheetml.externalLink+xml'/></c:Types>"#
    );
    patch::append_entry(&path, "xl/workbook.xml", wb.as_bytes()).unwrap();
    patch::append_entry(&path, "xl/_rels/workbook.xml.rels", rel.as_bytes()).unwrap();
    patch::append_entry(&path, "[Content_Types].xml", ct.as_bytes()).unwrap();
    let mut link = ExternalBook {
        index: 1,
        target: "Q&A.xlsx".into(),
        sheets: vec!["Budget".into()],
        ..Default::default()
    };
    link.cache.insert((0, 0, 1), Value::Number(19.));
    xlinks::ensure_parts(&path, &[link]).unwrap();
    let get =
        |part: &str| String::from_utf8(sheetcore::fixups::read_part(&path, part).unwrap()).unwrap();
    let w = get("xl/workbook.xml");
    let d = roxmltree::Document::parse(&w).unwrap();
    let refs = d
        .root_element()
        .children()
        .find(|n| n.has_tag_name((main, "externalReferences")))
        .unwrap();
    assert!(
        refs.next_sibling_element()
            .unwrap()
            .has_tag_name((main, "definedNames"))
    );
    assert_eq!(
        refs.first_element_child().unwrap().attribute((
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships",
            "id"
        )),
        Some("rId2")
    );
    let rel = get("xl/_rels/workbook.xml.rels");
    let d = roxmltree::Document::parse(&rel).unwrap();
    assert_eq!(
        d.descendants()
            .filter(|n| n.has_tag_name((relationships, "Relationship")))
            .count(),
        2
    );
    let ct = get("[Content_Types].xml");
    assert_eq!(ct.matches("PartName=").count(), 1);
    let links = xlinks::read(&path);
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].target, "Q&A.xlsx");
    assert_eq!(links[0].cache.get(&(0, 0, 1)), Some(&Value::Number(19.)));
    xlinks::ensure_parts(&path, &[]).unwrap();
    let final_xml = get("xl/workbook.xml");
    let d = roxmltree::Document::parse(&final_xml).unwrap();
    assert!(
        d.descendants()
            .any(|n| n.has_tag_name(("urn:foreign", "externalReferences")))
    );
    assert!(
        !d.descendants()
            .any(|n| n.has_tag_name((main, "externalReferences")))
    );
    assert!(!get("xl/_rels/workbook.xml.rels").contains("rId2"));
    assert!(!get("[Content_Types].xml").contains("externalLink"));
}

#[test]
fn excel_biff8_original_with_unmodeled_objects_is_never_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("finance.xls");
    std::fs::copy(fixture("metadata.xls"), &path).unwrap();
    let original = std::fs::read(&path).unwrap();
    let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
    let details = diag
        .problems
        .iter()
        .map(|p| p.detail.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    for lost in ["批注", "数据验证", "图表"] {
        assert!(details.contains(lost), "{details}");
    }
    assert!(wb.load_incomplete);
    let sh = wb.sheet(0);
    assert!(sh.filter.is_some(), "M2 should decode metadata.xls AutoFilter into Sheet.filter");
    assert!(!sh.cf.blocks.is_empty(), "M2 should decode metadata.xls CF into Sheet.cf");
    assert_eq!(sh.freeze, Some((2, 0)));
    assert!(sh.hidden_cols.contains(&4) && sh.hidden_rows_user.contains(&5));
    assert!(sh.notes.contains_key(&sheetcore::model::CellRef::new(1, 0)));
    assert_eq!(
        sh.hyperlinks.get(&(0, 2)).unwrap().target,
        "https://example.com/"
    );
    // M1b lossless row-block rewrite supports constant type-switching (`LABELSST` -> `RK`)
    // without falling back to the lossy writer, preserving every unmodeled object verbatim.
    wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(66.),
            formula: None,
        },
    );
    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    receipt.apply_to(&mut wb);
    let (reloaded, reloaded_diag) = xlsx::load_diag(&path).unwrap();
    assert_eq!(reloaded.sheet(0).value(0, 0), Value::Number(66.));
    let reloaded_details = reloaded_diag
        .problems
        .iter()
        .map(|p| p.detail.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    for kept in ["批注", "数据验证", "图表"] {
        assert!(
            reloaded_details.contains(kept),
            "unmodeled object {kept} lost after M1b save: {reloaded_details}"
        );
    }
    let rsh = reloaded.sheet(0);
    assert!(rsh.filter.is_some(), "decoded AutoFilter must survive M1b save");
    assert!(!rsh.cf.blocks.is_empty(), "decoded CF must survive M1b save");
    assert_eq!(rsh.freeze, Some((2, 0)));
    assert!(rsh.hidden_cols.contains(&4) && rsh.hidden_rows_user.contains(&5));
    assert!(rsh.notes.contains_key(&sheetcore::model::CellRef::new(1, 0)));
    assert_eq!(
        rsh.hyperlinks.get(&(0, 2)).unwrap().target,
        "https://example.com/"
    );

    // Unsupported edits (e.g. modern-only LAMBDA dynamic-array formula or sheet rename) MUST still
    // reject and NEVER fall back to lossy full-file overwrite.
    let saved_after_m1b = std::fs::read(&path).unwrap();
    assert_ne!(saved_after_m1b, original);
    let mut wb_formula = wb.clone();
    wb_formula.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(6.),
            formula: Some("=LAMBDA(x,x+1)(5)".into()),
        },
    );
    assert!(xlsx::save_atomic(&path, &wb_formula).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), saved_after_m1b);

    // Unmodeled sheet metadata edits (such as tab_color on a biff8_source workbook) MUST still
    // reject and NEVER fall back to lossy full-file overwrite, whereas native worksheet renaming
    // (implemented in biff8_sheet_order) saves cleanly in place while preserving opaque objects.
    let mut wb_unmodeled = wb.clone();
    wb_unmodeled.sheet_mut(0).tab_color = Some([0x12, 0x34, 0x56]);
    wb_unmodeled.sheet_mut(0).tab_color_dirty = true;
    assert!(xlsx::save_atomic(&path, &wb_unmodeled).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), saved_after_m1b);

    wb.sheet_mut(0).name = "RenamedSheet".into();
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!(xlsx::load(&path).unwrap().sheet(0).name, "RenamedSheet");
}
#[test]
fn native_xlsb_updates_existing_inputs_and_preserves_unknown_parts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.xlsb");
    std::fs::copy(fixture("real.xlsb"), &path).unwrap();
    sheetcore::patch::append_entry(&path, "vendor/opaque.dat", b"opaque").unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(21.25),
            formula: None,
        },
    );
    sheetcore::formula::recalc_all(&mut wb);
    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    receipt.apply_to(&mut wb);
    assert_eq!(
        sheetcore::fixups::read_part(&path, "vendor/opaque.dat").unwrap(),
        b"opaque"
    );
    let reloaded = xlsx::load(&path).unwrap();
    assert_eq!(reloaded.sheet(0).value(0, 1), Value::Number(42.5));
    assert_eq!(
        reloaded.sheet(0).value(1, 3),
        Value::Text("merged".into())
    );
    check_format(&reloaded, "native XLSB");
    let before = std::fs::read(&path).unwrap();
    wb.sheet_mut(0).set(1,3,Cell{value:Value::Text("全新备注".into()),formula:None});
    let result=xlsx::save_atomic(&path,&wb).unwrap_err();
    assert!(format!("{result:#}").contains("没有可安全追加的共享字符串项"),"{result:#}");
    assert_eq!(std::fs::read(&path).unwrap(),before);
    wb.sheet_mut(0).set(1,3,Cell{value:Value::Text("merged".into()),formula:None});
    wb.sheet_mut(0).set(
        9,
        9,
        Cell {
            value: Value::Number(3.),
            formula: None,
        },
    );
    assert!(xlsx::save_atomic(&path, &wb).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn real_excel_protection_survives_an_xlsx_copy() {
    let source = fixture("protected.xlsx");
    let wb = xlsx::load(&source).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("copy.xlsx");
    xlsx::save_atomic(&copy, &wb).unwrap();
    for path in [source, copy] {
        let loaded = xlsx::load(&path).unwrap();
        let structure = loaded.protection.as_ref().unwrap();
        assert!(
            structure.lock_structure && structure.verify("struct-pass") && !structure.verify("")
        );
        assert_eq!(loaded.sheets[0].name, "HiddenInput");
        assert!(loaded.sheets[0].very_hidden);
        let visible = &loaded.sheets[1];
        assert_eq!(visible.name, "Visible");
        assert!(visible.protection.as_ref().unwrap().verify("sheet-pass"));
        let range = &visible.protected_ranges[0];
        assert!(range.contains(1, 1) && range.contains(3, 1) && !range.contains(4, 1));
        assert!(range.verify("range-pass") && !range.verify("sheet-pass"));
    }
}
