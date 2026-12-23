use sheetcore::{Cell, Value, Workbook, document_sign, patch, xlsx};

#[test]
fn neither_an_open_signed_document_nor_an_unrelated_workbook_can_replace_a_signed_target() {
    let dir = tempfile::tempdir().unwrap();
    let signed = dir.path().join("protected.xlsx");
    xlsx::save_atomic(&signed, &Workbook::new_blank()).unwrap();
    patch::append_entry(&signed, "_xmlsignatures/origin.sigs", b"").unwrap();
    let original = std::fs::read(&signed).unwrap();
    let wb = xlsx::load(&signed).unwrap();
    assert!(wb.document_signature_source.is_some());
    assert!(xlsx::save_atomic(&signed, &wb).is_err());
    assert!(xlsx::save(&signed, &Workbook::new_blank()).is_err());
    assert!(xlsx::save_atomic(&signed, &Workbook::new_blank()).is_err());
    let alias = dir.path().join("alias.xlsx");
    std::fs::hard_link(&signed, &alias).unwrap();
    assert!(xlsx::save_atomic(&alias, &wb).is_err());
    assert_eq!(std::fs::read(&signed).unwrap(), original);
}

#[cfg(windows)]
#[test]
fn a_separately_named_copy_keeps_edits_and_only_the_original_keeps_its_signature() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.xlsx");
    std::fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/office-compat/signed-reservation.xlsx"),
        &source,
    )
    .unwrap();
    let original = std::fs::read(&source).unwrap();
    let mut wb = xlsx::load(&source).unwrap();
    assert!(wb.document_signature_source.is_some());
    assert!(
        wb.file_sharing
            .as_ref()
            .is_some_and(|p| p.requires_password())
    );
    let value = Value::Text("已核对".into());
    wb.sheet_mut(0).set(
        8,
        6,
        Cell {
            value: value.clone(),
            formula: None,
        },
    );
    let copy = dir.path().join("edited.xlsx");
    let receipt = xlsx::save_atomic_with_receipt(&copy, &wb).unwrap();
    assert_eq!(std::fs::read(&source).unwrap(), original);
    assert!(document_sign::is_signed(&source).unwrap());
    assert!(!document_sign::is_signed(&copy).unwrap());
    let reopened = xlsx::load(&copy).unwrap();
    assert_eq!(reopened.sheet(0).value(8, 6), value);
    assert!(reopened.document_signature_source.is_none());
    assert_eq!(reopened.file_sharing, wb.file_sharing);
    assert!(reopened.file_sharing.as_ref().unwrap().requires_password());
    assert!(xlsx::save_atomic(&copy, &wb).is_err());
    receipt.adopt_document(&mut wb, &copy, true);
    assert!(wb.document_signature_source.is_none());
    wb.file_sharing = None;
    let mut changed = std::fs::read(&copy).unwrap();
    changed.extend_from_slice(b"external version");
    // Other programs replace the file as well, and a scanner may still have the old one mapped.
    let staged = dir.path().join("staged.xlsx");
    std::fs::write(&staged, &changed).unwrap();
    std::fs::rename(&staged, &copy).unwrap();
    assert!(xlsx::save_atomic(&copy, &wb).unwrap_err().to_string().contains("其他进程"));
    assert_eq!(std::fs::read(&copy).unwrap(), changed);
}
