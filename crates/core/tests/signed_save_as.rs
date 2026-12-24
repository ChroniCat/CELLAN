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

#[cfg(windows)]
#[test]
fn h11_detach_as_base_package_strips_signatures_plain_and_encrypted() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/office-compat/signed-reservation.xlsx");

    // 1) Unencrypted signed workbook -> detach_as_base_package strips signatures & clears document_signature_source.
    {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("signed.xlsx");
        std::fs::copy(&fixture, &source).unwrap();
        let mut wb = xlsx::load(&source).unwrap();
        assert!(wb.document_signature_source.is_some());

        xlsx::detach_as_base_package(&mut wb, &source).unwrap();
        assert!(wb.document_signature_source.is_none());
        assert!(wb.path.is_none());
        let detached_base = wb.base_package.as_ref().expect("detached base_package").path.clone();
        assert!(
            !document_sign::is_signed(&detached_base).unwrap(),
            "detached base copy must be unsigned"
        );
        assert!(
            document_sign::is_signed(&source).unwrap(),
            "original signed source must remain untouched"
        );

        wb.sheet_mut(0).set(0, 0, Cell { value: Value::text("DetachedEdit"), formula: None });
        let out = dir.path().join("detached_saved.xlsx");
        xlsx::save_atomic(&out, &wb).unwrap();
        assert!(!document_sign::is_signed(&out).unwrap());
        let reopened = xlsx::load(&out).unwrap();
        assert!(reopened.document_signature_source.is_none());
        assert_eq!(reopened.sheet(0).value(0, 0), Value::text("DetachedEdit"));
    }

    // 2) Encrypted signed OOXML workbook -> decrypt -> strip -> re-encrypt + update decrypted cache.
    {
        let dir = tempfile::tempdir().unwrap();
        let enc_source = dir.path().join("signed_enc.xlsx");
        let plain_signed_bytes = std::fs::read(&fixture).unwrap();
        let settings = sheetcore::crypto::EncryptionSettings::new("open-secret");
        sheetcore::crypto::encrypt(&enc_source, &plain_signed_bytes, &settings).unwrap();

        let mut wb = xlsx::load_with_password(&enc_source, "open-secret").unwrap();
        assert!(wb.document_signature_source.is_some());
        assert!(wb.source_encryption.is_some());

        xlsx::detach_as_base_package(&mut wb, &enc_source).unwrap();
        assert!(wb.document_signature_source.is_none());
        assert!(wb.path.is_none());
        let detached_base = wb.base_package.as_ref().expect("detached base_package").path.clone();
        assert!(sheetcore::crypto::is_encrypted(&detached_base));
        // Decrypting the detached base directly must yield an unsigned ZIP.
        let decrypted_base = sheetcore::crypto::decrypt(&detached_base, "open-secret").unwrap();
        let check_plain = dir.path().join("check_plain.xlsx");
        std::fs::write(&check_plain, &decrypted_base).unwrap();
        assert!(!document_sign::is_signed(&check_plain).unwrap());

        wb.sheet_mut(0).set(1, 0, Cell { value: Value::text("EncDetachedEdit"), formula: None });
        let out_enc = dir.path().join("detached_saved_enc.xlsx");
        xlsx::save_atomic(&out_enc, &wb).unwrap();
        assert!(sheetcore::crypto::is_encrypted(&out_enc));
        let reopened_enc = xlsx::load_with_password(&out_enc, "open-secret").unwrap();
        assert!(reopened_enc.document_signature_source.is_none());
        assert_eq!(reopened_enc.sheet(0).value(1, 0), Value::text("EncDetachedEdit"));

        // Saving again as unencrypted also works cleanly using the detached encrypted base.
        wb.encryption = None;
        let out_plain = dir.path().join("detached_saved_plain.xlsx");
        xlsx::save_atomic(&out_plain, &wb).unwrap();
        assert!(!sheetcore::crypto::is_encrypted(&out_plain));
        assert!(!document_sign::is_signed(&out_plain).unwrap());
        let reopened_plain = xlsx::load(&out_plain).unwrap();
        assert_eq!(reopened_plain.sheet(0).value(1, 0), Value::text("EncDetachedEdit"));
    }
}

#[test]
fn h12_save_receipt_protection_dirty_checks_file_sharing_policy() {
    use sheetcore::file_sharing::FileSharing;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("h12_receipt.xlsx");

    let mut wb = Workbook::new_blank();
    wb.file_sharing = Some(FileSharing::with_sha512_password(false, "Alice".into(), "pw1"));
    wb.protection_dirty = true;
    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();

    // Case 1: Concurrent edit changed file_sharing policy during background save ->
    // adopting the earlier receipt must keep `protection_dirty == true` and `wb.dirty == true`!
    let mut live_modified = wb.clone();
    live_modified.file_sharing = Some(FileSharing::with_sha512_password(true, "Alice".into(), "pw2"));
    live_modified.protection_dirty = true;
    receipt.adopt_document(&mut live_modified, &path, true);
    assert!(
        live_modified.protection_dirty,
        "concurrent file_sharing change must not have protection_dirty cleared by stale receipt"
    );
    assert!(live_modified.dirty);

    // Case 2: Concurrent edit cleared file_sharing (Some -> None) -> must keep protection_dirty = true.
    let mut live_cleared = wb.clone();
    live_cleared.file_sharing = None;
    live_cleared.protection_dirty = true;
    receipt.adopt_document(&mut live_cleared, &path, true);
    assert!(live_cleared.protection_dirty);

    // Case 3: Only local session `authorized` changed (same persistent policy) ->
    // adopting receipt MUST clear `protection_dirty = false`!
    let mut wb_unauth = Workbook::new_blank();
    let mut fs_unauth = FileSharing::new(false, "Alice".into(), None);
    fs_unauth.set_password("pw1");
    // Simulate a loaded unauthorized clone (same persistent policy, authorized = false).
    let raw_json = serde_json::to_string(&fs_unauth).unwrap();
    let fs_deser: FileSharing = serde_json::from_str(&raw_json).unwrap();
    assert!(!fs_deser.is_authorized());
    assert!(fs_deser.same_policy(&fs_unauth));
    wb_unauth.file_sharing = Some(fs_deser);
    wb_unauth.protection_dirty = true;
    let receipt2 = xlsx::save_atomic_with_receipt(&path, &wb_unauth).unwrap();

    // User locally authorizes the exact same password while save is in flight.
    assert!(wb_unauth.file_sharing.as_mut().unwrap().authorize("pw1"));
    assert!(wb_unauth.file_sharing.as_ref().unwrap().is_authorized());
    receipt2.adopt_document(&mut wb_unauth, &path, true);
    assert!(
        !wb_unauth.protection_dirty,
        "same_policy must ignore local session `authorized` and clear protection_dirty"
    );
}
