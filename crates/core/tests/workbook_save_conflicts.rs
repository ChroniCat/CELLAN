use sheetcore::{Cell, Sheet, Value, Workbook, formula, table::Table, xlinks, xlsx};

fn number(value: f64) -> Cell {
    Cell {
        formula: None,
        value: Value::Number(value),
    }
}

#[test]
fn shared_save_restores_deleted_sheet_without_reusing_its_old_part() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.xlsx");
    let mut book = Workbook::new_blank();
    book.sheets[0].set(0, 0, number(17.0));
    book.sheets.push(Sheet::new("Survivor"));
    book.sheets[1].set(0, 0, number(29.0));
    xlsx::save_atomic(&path, &book).unwrap();
    let mut guest = xlsx::load(&path).unwrap();
    let mut host = xlsx::load(&path).unwrap();
    let previous = guest.package_digest_for_current_path().unwrap();
    let restored = guest.sheets.remove(0);
    host.sheets.remove(0);
    let receipt = xlsx::save_atomic_with_receipt(&path, &host).unwrap();
    receipt.adopt_document(&mut host, &path, true);
    let saved = host.package_digest_for_current_path().unwrap();
    assert!(guest.accept_shared_ooxml_revision(sheetcore::sync::OoxmlSaveRevision {
        previous, saved,
    }));
    guest.sheets.insert(0, restored);
    xlsx::save_atomic_with_receipt(&path, &guest).unwrap();
    let reopened = xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheets.len(), 2);
    assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(17.0));
    assert_eq!(reopened.sheets[1].name, "Survivor");
    assert_eq!(reopened.sheets[1].value(0, 0), Value::Number(29.0));
}

#[test]
fn delegated_large_sheet_keeps_saved_freeze_after_rename_and_new_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.xlsx");
    let mut book = Workbook::new_blank();
    for row in 0..33_000 {
        book.sheets[0].set(row, 0, number(row as f64));
    }
    xlsx::save_atomic(&path, &book).unwrap();
    let mut guest = xlsx::load(&path).unwrap();
    let mut host = xlsx::load(&path).unwrap();
    let previous = guest.package_digest_for_current_path().unwrap();
    for wb in [&mut host, &mut guest] {
        wb.sheets[0].freeze = Some((1, 0));
        wb.sheets[0].set(0, 0, number(7.0));
    }
    host.sheets[0].freeze_dirty = true;
    let receipt = xlsx::save_atomic_with_receipt(&path, &host).unwrap();
    receipt.adopt_document(&mut host, &path, true);
    let saved = host.package_digest_for_current_path().unwrap();
    assert!(guest.accept_shared_ooxml_revision(sheetcore::sync::OoxmlSaveRevision {
        previous, saved,
    }));
    guest.sheets[0].name = "Revised".into();
    guest.sheets[0].set(0, 0, number(0.0));
    guest.sheets[0].set(32_999, 0, number(123.0));
    for target in [dir.path().join("copy.xlsx"), path] {
        xlsx::save_atomic_with_receipt(&target, &guest).unwrap();
        let reopened = xlsx::load(&target).unwrap();
        assert_eq!(reopened.sheets[0].name, "Revised");
        assert_eq!(reopened.sheets[0].freeze, Some((1, 0)));
        assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(0.0));
        assert_eq!(reopened.sheets[0].value(32_999, 0), Value::Number(123.0));
    }
}

#[test]
fn shared_save_chain_rejects_stale_receipts_and_external_replacement() {
    use sheetcore::sync::OoxmlSaveRevision;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.xlsx");
    let mut book = Workbook::new_blank();
    book.sheets[0].set(0, 0, number(1.0));
    xlsx::save_atomic(&path, &book).unwrap();
    let mut guest = xlsx::load(&path).unwrap();
    let mut host = xlsx::load(&path).unwrap();
    let original = guest.package_digest_for_current_path().unwrap();
    let mut previous = original;
    for v in [2.0, 3.0] {
        host.sheets[0].freeze = Some((1, 0));
        host.sheets[0].freeze_dirty = true;
        guest.sheets[0].freeze = Some((1, 0));
        host.sheets[0].set(0, 0, number(v));
        guest.sheets[0].set(0, 0, number(v));
        let receipt = xlsx::save_atomic_with_receipt(&path, &host).unwrap();
        receipt.adopt_document(&mut host, &path, true);
        let saved = host.package_digest_for_current_path().unwrap();
        let revision = OoxmlSaveRevision { previous, saved };
        assert!(guest.accept_shared_ooxml_revision(revision));
        assert!(!guest.accept_shared_ooxml_revision(revision));
        assert_eq!(guest.package_digest_for_current_path(), Some(saved));
        previous = saved;
    }
    let mut external = xlsx::load(&path).unwrap();
    external.sheets[0].set(0, 1, number(99.0));
    xlsx::save_atomic(&path, &external).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let saved = xlsx::load(&path).unwrap().package_digest_for_current_path().unwrap();
    assert!(!guest.accept_shared_ooxml_revision(OoxmlSaveRevision { previous: original, saved }));
    guest.sheets[0].set(0, 2, number(42.0));
    let error = xlsx::save_atomic_with_receipt(&path, &guest).err().unwrap();
    assert!(error.to_string().contains("其他进程"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(guest.sheets[0].value(0, 2), Value::Number(42.0));
    let copy = dir.path().join("recovery.xlsx");
    xlsx::save_atomic_with_receipt(&copy, &guest).unwrap();
    let recovered = xlsx::load(&copy).unwrap();
    assert_eq!(recovered.sheets[0].freeze, Some((1, 0)));
    assert_eq!(recovered.sheets[0].value(0, 0), Value::Number(3.0));
    assert_eq!(recovered.sheets[0].value(0, 1), Value::Empty);
    assert_eq!(recovered.sheets[0].value(0, 2), Value::Number(42.0));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn stale_xlsx_save_retains_new_sheet_and_cells_and_allows_save_as() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, number(1.0));
    wb.sheets[0].set(0, 1, number(2.0));
    let mut totals = Sheet::new("Totals");
    totals.set(0, 0, number(70.0));
    wb.sheets.push(totals);
    xlsx::save_atomic(&path, &wb).unwrap();

    let mut first = xlsx::load(&path).unwrap();
    let mut second = xlsx::load(&path).unwrap();
    second.sheets[0].set(0, 1, number(22.0));
    second.sheets[1].set(0, 0, number(77.0));
    let mut receipts = Sheet::new("Receipts");
    receipts.set(0, 0, number(3000.0));
    second.sheets.push(receipts);
    xlsx::save_atomic(&path, &second).unwrap();

    let committed = std::fs::read(&path).unwrap();
    first.sheets[0].set(0, 0, number(11.0));
    for result in [xlsx::save_atomic(&path, &first), xlsx::save(&path, &first)] {
        assert!(result.unwrap_err().to_string().contains("其他进程"));
        assert_eq!(std::fs::read(&path).unwrap(), committed);
    }
    let copy = dir.path().join("my-edits.xlsx");
    let receipt = xlsx::save_atomic_with_receipt(&copy, &first).unwrap();
    receipt.adopt_document(&mut first, &copy, true);
    assert_eq!(
        xlsx::load(&copy).unwrap().sheets[0].value(0, 0),
        Value::Number(11.0)
    );
    let recovered = xlsx::load(&copy).unwrap();
    assert_eq!(recovered.sheets.len(), 2);
    assert_eq!(recovered.sheets[0].value(0, 1), Value::Number(2.0));
    assert_eq!(recovered.sheets[1].value(0, 0), Value::Number(70.0));
    first.sheets[0].set(0, 0, number(12.0));
    xlsx::save_atomic(&copy, &first).unwrap();
    first.sheets[0].set(0, 0, number(13.0));
    xlsx::save_atomic(&copy, &first).unwrap();
    assert_eq!(
        xlsx::load(&copy).unwrap().sheets[0].value(0, 0),
        Value::Number(13.0)
    );
    assert_eq!(std::fs::read(path).unwrap(), committed);
}

#[test]
fn breaking_book_freezes_its_named_operand_and_preserves_numeric_table_headers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("years.xlsx");
    let mut wb = Workbook::new_blank();
    for (index, target, amount) in [(1, "Sarah's.xlsx", 100.0), (2, "actual.xlsx", 900.0)] {
        let mut book = xlinks::ExternalBook {
            index,
            target: target.into(),
            sheets: vec!["Ledger".into()],
            part: format!("xl/externalLinks/externalLink{index}.xml"),
            refreshed: true,
            ..Default::default()
        };
        book.cache.insert((0, 0, 0), Value::Number(amount));
        wb.links.push(book);
    }
    let sh = &mut wb.sheets[0];
    for (col, header, value) in [(0, "2024", 100.0), (1, "2025", 900.0)] {
        sh.set(
            0,
            col,
            Cell {
                value: Value::text(header),
                formula: None,
            },
        );
        sh.set(1, col, number(value));
    }
    sh.tables.push(Table {
        name: "Sales".into(),
        display: "Sales".into(),
        range: (0, 0, 1, 1),
        columns: vec!["2024".into(), "2025".into()],
        column_ids: vec![1, 2],
        ..Default::default()
    });
    sh.set(
        4,
        0,
        Cell {
            formula: Some("=SUM(CurrentYear)".into()),
            value: Value::Number(900.0),
        },
    );
    sh.set(
        4,
        1,
        Cell {
            formula: Some("=SUM(Sales[2025])+[2]Ledger!A1".into()),
            value: Value::Number(1800.0),
        },
    );
    sh.set(
        4,
        2,
        Cell {
            value: Value::Number(100.0),
            formula: Some("=PlanAmount".into()),
        },
    );
    wb.names
        .push(("CurrentYear".into(), None, "Sales[2025]".into()));
    wb.names.push((
        "PlanAmount".into(),
        None,
        "'[Sarah''s.xlsx]Ledger'!$A$1".into(),
    ));
    wb.names_dirty = true;
    assert_eq!(
        xlinks::raw_formula(&wb, "='[Sarah''s.xlsx]Ledger'!A1"),
        "='[1]Ledger'!A1"
    );
    assert_eq!(
        xlinks::display_formula(&wb, "='[1]Ledger'!A1"),
        "='[Sarah''s.xlsx]Ledger'!A1"
    );
    xlinks::break_link(&mut wb, 0);
    assert_eq!(wb.names[0].2, "Sales[2025]");
    assert_eq!(wb.names[1].2, "100");
    assert_eq!(
        wb.sheets[0].formula_of(4, 1),
        Some("=SUM(Sales[2025])+[1]Ledger!A1")
    );
    formula::recalc_all_force(&mut wb);
    xlsx::save_atomic(&path, &wb).unwrap();
    let back = xlsx::load(&path).unwrap();
    assert_eq!(back.links[0].target, "actual.xlsx");
    assert_eq!(back.sheets[0].value(4, 2), Value::Number(100.0));
    assert_eq!(
        formula::eval_cell(&back, 0, 4, 2),
        formula::FValue::Number(100.0)
    );
    assert_eq!(back.sheets[0].value(4, 0), Value::Number(900.0));
    assert_eq!(back.sheets[0].value(4, 1), Value::Number(1800.0));
    assert_eq!(
        formula::eval_cell(&back, 0, 4, 0),
        formula::FValue::Number(900.0)
    );
}


#[test]
fn save_as_uses_the_approved_destination_version() {
    let dir = tempfile::tempdir().unwrap();
    let mut draft = Workbook::new_blank();
    draft.sheets[0].set(0, 0, number(11.0));
    let mut external = Workbook::new_blank();
    external.sheets[0].name = "Receipts".into();
    external.sheets[0].set(999, 0, number(1000.0));

    for extension in ["xlsx", "xls"] {
        let path = dir.path().join(format!("selected.{extension}"));
        let missing = xlsx::SaveTarget::for_workbook(&draft, &path).unwrap();
        xlsx::save_atomic(&path, &external).unwrap();
        let external_bytes = std::fs::read(&path).unwrap();
        assert!(xlsx::save_snapshot_to_target(&missing, draft.clone()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), external_bytes);
        assert_eq!(xlsx::load(&path).unwrap().sheets[0].value(999, 0), Value::Number(1000.0));

        let earlier = xlsx::SaveTarget::capture(&path).unwrap();
        external.sheets[0].set(0, 1, number(22.0));
        xlsx::save_atomic(&path, &external).unwrap();
        let updated = std::fs::read(&path).unwrap();
        assert_ne!(external_bytes, updated);
        assert!(xlsx::save_snapshot_to_target(&earlier, draft.clone()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), updated);

        let approved = xlsx::SaveTarget::capture(&path).unwrap();
        xlsx::save_snapshot_to_target(&approved, draft.clone()).unwrap();
        let reopened = xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(11.0));
        assert_eq!(reopened.sheets[0].value(999, 0), Value::Empty);
        external.sheets[0].set(0, 1, number(0.0));
    }
}

#[test]
fn text_and_generic_exports_preserve_a_newer_destination() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("statement.csv");
    let draft = Workbook::new_blank();
    let selected = xlsx::SaveTarget::capture(&dest).unwrap();
    std::fs::write(&dest, b"External receipt,22\n").unwrap();
    assert!(sheetcore::csv::export_sheet_csv_to_target(
        &draft.sheets[0], &draft.styles, draft.date_system, &selected, ',',
        sheetcore::csv::Encoding::Utf8, true).is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), b"External receipt,22\n");

    let approved = xlsx::SaveTarget::capture(&dest).unwrap();
    let result = approved.write_export(|staged| {
        std::fs::write(staged, b"Finished export")?;
        std::fs::write(&dest, b"Newer external version")?;
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), b"Newer external version");
}

#[test]
fn folder_export_preserves_a_concurrent_directory_and_cleans_failed_staging() {
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("reports");
    let out = sheetcore::xlsx::export_folder(root.path(), "reports", 2, |stage| {
        std::fs::write(stage.join("ours.txt"), "new")?;
        std::fs::create_dir(&first)?;
        std::fs::write(first.join("other.txt"), "retain")?;
        Ok(())
    }).unwrap();
    assert_eq!(out, root.path().join("reports (2)"));
    assert_eq!(std::fs::read_to_string(first.join("other.txt")).unwrap(), "retain");
    assert_eq!(std::fs::read_to_string(out.join("ours.txt")).unwrap(), "new");
    let failed = sheetcore::xlsx::export_folder(root.path(), "failed", 2, |stage| {
        std::fs::write(stage.join("partial"), "interrupted")?;
        anyhow::bail!("render failed")
    });
    assert!(failed.is_err());
    assert_eq!(root.path().read_dir().unwrap().count(), 2);
}


#[test]
fn native_xls_keeps_its_opened_generation_across_repeated_saves() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.xls");
    let mut initial = Workbook::new_blank();
    initial.sheets[0].set(0, 0, number(1.0));
    xlsx::save_atomic(&path, &initial).unwrap();
    let mut stale = xlsx::load(&path).unwrap();
    let mut writer = xlsx::load(&path).unwrap();
    for n in [21.0, 22.0] {
        writer.sheets[0].set(0, 1, number(n));
        let receipt = xlsx::save_atomic_with_receipt(&path, &writer).unwrap();
        receipt.adopt_document(&mut writer, &path, true);
    }
    stale.sheets[0].set(0, 0, number(11.0));
    let protected = std::fs::read(&path).unwrap();
    assert!(xlsx::save_atomic(&path, &stale).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), protected);
    assert_eq!(xlsx::load(&path).unwrap().sheets[0].value(0, 1), Value::Number(22.0));
    let copy = dir.path().join("local.xlsx");
    xlsx::save_atomic(&copy, &stale).unwrap();
    let local = xlsx::load(&copy).unwrap();
    assert_eq!(local.sheets[0].value(0, 0), Value::Number(11.0));
    assert_eq!(local.sheets[0].value(0, 1), Value::Empty);
}

#[test]
fn stale_office_lock_file_does_not_misreport_digest_conflict_as_app_occupancy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bank_ledger.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, number(10.0));
    xlsx::save_atomic(&path, &wb).unwrap();

    let mut writer = xlsx::load(&path).unwrap();
    let mut stale = xlsx::load(&path).unwrap();

    // Plant an orphaned Office/WPS `~$` lock file with NO live handle holding `path`.
    let orphan_lock = dir.path().join("~$bank_ledger.xlsx");
    std::fs::write(&orphan_lock, b"\x04User").unwrap();

    // Another writer legitimately advances the file on disk (D0 -> D1).
    writer.sheets[0].set(0, 0, number(20.0));
    let receipt = xlsx::save_atomic_with_receipt(&path, &writer).unwrap();
    receipt.adopt_document(&mut writer, &path, true);

    // Stale client tries to save against D1: MUST report digest modification, and MUST NOT
    // falsely blame Excel/WPS occupancy merely because the orphaned `~$` file exists.
    stale.sheets[0].set(0, 1, number(99.0));
    let conflict_err = xlsx::save_atomic(&path, &stale).unwrap_err().to_string();
    assert!(conflict_err.contains("其他进程"), "expected digest conflict, got: {conflict_err}");
    assert!(
        !conflict_err.contains("Excel / WPS") && !conflict_err.contains("打开占用"),
        "orphaned ~$ file must never misreport digest mismatch as Excel/WPS occupancy: {conflict_err}"
    );

    // Conversely, when a real process holds an active write-excluding handle on `path`
    // (as Excel/WPS does on Windows), saving MUST report Excel/WPS occupancy!
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _office_handle = std::fs::File::options()
            .read(true)
            .write(true)
            .share_mode(1) // FILE_SHARE_READ (excludes competing writes/renames)
            .open(&path)
            .unwrap();
        writer.sheets[0].set(0, 2, number(30.0));
        let lock_err = xlsx::save_atomic(&path, &writer).unwrap_err().to_string();
        assert!(
            lock_err.contains("Excel / WPS") && lock_err.contains("打开占用"),
            "active sharing violation must report Excel/WPS occupancy: {lock_err}"
        );
    }
}

#[test]
fn rebase_shared_ooxml_disk_base_full_rewrite_preserves_newer_edits_and_rejects_external_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rebase_shared.xlsx");
    let mut initial = Workbook::new_blank();
    initial.sheets[0].set(0, 0, number(1.0));
    initial.sheets[0].freeze = Some((1, 0));
    xlsx::save_atomic(&path, &initial).unwrap();

    let mut host = xlsx::load(&path).unwrap();
    let mut guest = xlsx::load(&path).unwrap();
    let d0 = guest.package_digest_for_current_path().unwrap();

    // Host advances D0 -> D1.
    host.sheets[0].set(0, 0, number(17.0));
    let receipt = xlsx::save_atomic_with_receipt(&path, &host).unwrap();
    receipt.adopt_document(&mut host, &path, true);
    let d1 = host.package_digest_for_current_path().unwrap();
    assert_ne!(d0, d1);

    // Guest has both A1=17 AND a newer un-covered edit B1=23 plus an extra sheet.
    guest.sheets[0].set(0, 0, number(17.0));
    guest.sheets[0].set(0, 1, number(23.0));
    let mut extra = Sheet::new("Extra");
    extra.set(0, 0, number(500.0));
    guest.sheets.push(extra);

    // Wrong expected_previous must be rejected.
    assert!(!guest.rebase_shared_ooxml_disk_base(d1, Some([0xFF; 32])));
    // Contiguous expected_previous D0 -> D1 succeeds; repeating D1 is a no-op returning false.
    assert!(guest.rebase_shared_ooxml_disk_base(d1, Some(d0)));
    assert!(!guest.rebase_shared_ooxml_disk_base(d1, Some(d1)));
    assert_eq!(guest.package_digest_for_current_path(), Some(d1));

    // In-place save D1 -> D2 verifies disk == D1 and writes all live sheets/cells cleanly.
    let receipt2 = xlsx::save_atomic_with_receipt(&path, &guest).unwrap();
    receipt2.adopt_document(&mut guest, &path, true);
    let d2 = guest.package_digest_for_current_path().unwrap();
    assert_ne!(d1, d2);
    let reopened = xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheets.len(), 2);
    assert_eq!(reopened.sheets[0].freeze, Some((1, 0)));
    assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(17.0));
    assert_eq!(reopened.sheets[0].value(0, 1), Value::Number(23.0));
    assert_eq!(reopened.sheets[1].name, "Extra");
    assert_eq!(reopened.sheets[1].value(0, 0), Value::Number(500.0));

    // External modification after D2 must still be rejected without overwriting external bytes.
    let mut external = xlsx::load(&path).unwrap();
    external.sheets[0].set(2, 0, number(999.0));
    xlsx::save_atomic(&path, &external).unwrap();
    let ext_bytes = std::fs::read(&path).unwrap();
    guest.sheets[0].set(0, 2, number(44.0));
    let err = xlsx::save_atomic_with_receipt(&path, &guest).unwrap_err();
    assert!(err.to_string().contains("其他进程"), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), ext_bytes);
}

#[test]
fn encrypted_xlsx_shared_revision_accept_and_rebase_roundtrip_and_reject_external() {
    use sheetcore::sync::OoxmlSaveRevision;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("encrypted_shared.xlsx");
    let pw = "secret-open-pw";
    let mut initial = Workbook::new_blank();
    initial.sheets[0].set(0, 0, number(10.0));
    initial.encryption = Some(sheetcore::crypto::EncryptionSettings::new(pw));
    xlsx::save_atomic(&path, &initial).unwrap();

    let mut host = xlsx::load_with_password(&path, pw).unwrap();
    let mut guest = xlsx::load_with_password(&path, pw).unwrap();
    let d0 = guest.package_digest_for_current_path().unwrap();

    // 1) Host saves encrypted D0 -> D1; guest accepts shared OOXML revision cleanly.
    host.sheets[0].set(0, 0, number(100.0));
    guest.sheets[0].set(0, 0, number(100.0));
    let r1 = xlsx::save_atomic_with_receipt(&path, &host).unwrap();
    r1.adopt_document(&mut host, &path, true);
    let d1 = host.package_digest_for_current_path().unwrap();
    assert_ne!(d0, d1);
    assert!(guest.accept_shared_ooxml_revision(OoxmlSaveRevision { previous: d0, saved: d1 }));
    assert_eq!(guest.package_digest_for_current_path(), Some(d1));

    // Guest edits B1=200 and saves encrypted D1 -> D2.
    guest.sheets[0].set(0, 1, number(200.0));
    let r2 = xlsx::save_atomic_with_receipt(&path, &guest).unwrap();
    r2.adopt_document(&mut guest, &path, true);
    let d2 = guest.package_digest_for_current_path().unwrap();
    assert_ne!(d1, d2);
    let reopened = xlsx::load_with_password(&path, pw).unwrap();
    assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(100.0));
    assert_eq!(reopened.sheets[0].value(0, 1), Value::Number(200.0));

    // 2) Host rebases D1 -> D2 via full_rewrite and saves D2 -> D3.
    host.sheets[0].set(0, 1, number(200.0));
    host.sheets[0].set(0, 2, number(300.0));
    assert!(host.rebase_shared_ooxml_disk_base(d2, Some(d1)));
    let r3 = xlsx::save_atomic_with_receipt(&path, &host).unwrap();
    r3.adopt_document(&mut host, &path, true);
    let d3 = host.package_digest_for_current_path().unwrap();
    assert_ne!(d2, d3);
    let reopened2 = xlsx::load_with_password(&path, pw).unwrap();
    assert_eq!(reopened2.sheets[0].value(0, 2), Value::Number(300.0));

    // 3) External overwrite is still rejected on encrypted delegated base.
    let mut external = xlsx::load_with_password(&path, pw).unwrap();
    external.sheets[0].set(1, 0, number(777.0));
    xlsx::save_atomic(&path, &external).unwrap();
    let ext_bytes = std::fs::read(&path).unwrap();
    assert!(guest.rebase_shared_ooxml_disk_base(d3, Some(d2)));
    guest.sheets[0].set(1, 1, number(888.0));
    let err = xlsx::save_atomic_with_receipt(&path, &guest).unwrap_err();
    assert!(err.to_string().contains("其他进程"), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), ext_bytes);
}

#[test]
fn plain_xls_shared_revision_accept_rebase_and_external_conflict_roundtrip() {
    use sheetcore::cell_shift_patch::CellShiftOverlay;
    use sheetcore::sync::OoxmlSaveRevision;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plain_shared.xls");
    let mut initial = Workbook::new_blank();
    initial.sheets[0].set(0, 0, number(10.0));
    xlsx::save_atomic(&path, &initial).unwrap();

    let mut host = xlsx::load(&path).unwrap();
    let mut guest = xlsx::load(&path).unwrap();
    assert!(host.biff8_source.is_none());
    let d0 = guest.shared_disk_digest_for_current_path().unwrap();
    assert_eq!(guest.try_shared_disk_digest_for_current_path(), Some(d0));

    let ov0 = CellShiftOverlay::capture(&host);
    assert!(ov0.wire_valid());
    assert_eq!(ov0.ooxml_source(), Some(d0));

    // Host advances D0 -> D1.
    host.sheets[0].set(0, 0, number(100.0));
    guest.sheets[0].set(0, 0, number(100.0));
    let r1 = xlsx::save_atomic_with_receipt(&path, &host).unwrap();
    r1.adopt_document(&mut host, &path, true);
    let d1 = host.shared_disk_digest_for_current_path().unwrap();
    assert_ne!(d0, d1);

    // Guest accepts D0 -> D1 (wrong prev and duplicate must be rejected).
    assert!(!guest.accept_shared_ooxml_revision(OoxmlSaveRevision {
        previous: [0xEE; 32],
        saved: d1,
    }));
    assert!(guest.accept_shared_ooxml_revision(OoxmlSaveRevision {
        previous: d0,
        saved: d1,
    }));
    assert!(!guest.accept_shared_ooxml_revision(OoxmlSaveRevision {
        previous: d0,
        saved: d1,
    }));
    assert_eq!(guest.shared_disk_digest_for_current_path(), Some(d1));

    // Promoted guest edits B1=200 and saves D1 -> D2 in-place (skips ZIP-only bind_shared_package).
    guest.sheets[0].set(0, 1, number(200.0));
    let r2 = xlsx::save_atomic_with_receipt(&path, &guest).unwrap();
    r2.adopt_document(&mut guest, &path, true);
    let d2 = guest.shared_disk_digest_for_current_path().unwrap();
    assert_ne!(d1, d2);
    let reopened = xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(100.0));
    assert_eq!(reopened.sheets[0].value(0, 1), Value::Number(200.0));

    // Host rebases D1 -> D2 via full_rewrite and saves D2 -> D3.
    assert!(!host.rebase_shared_ooxml_disk_base(d2, Some([0xDD; 32])));
    assert!(host.rebase_shared_ooxml_disk_base(d2, Some(d1)));
    assert!(!host.rebase_shared_ooxml_disk_base(d2, Some(d2)));
    host.sheets[0].set(0, 1, number(200.0));
    host.sheets[0].set(0, 2, number(300.0));
    let r3 = xlsx::save_atomic_with_receipt(&path, &host).unwrap();
    r3.adopt_document(&mut host, &path, true);
    let d3 = host.shared_disk_digest_for_current_path().unwrap();
    assert_ne!(d2, d3);
    assert_eq!(
        xlsx::load(&path).unwrap().sheets[0].value(0, 2),
        Value::Number(300.0)
    );

    // External modification must still be rejected without overwriting external bytes.
    let mut external = xlsx::load(&path).unwrap();
    external.sheets[0].set(1, 0, number(777.0));
    xlsx::save_atomic(&path, &external).unwrap();
    let ext_bytes = std::fs::read(&path).unwrap();
    assert!(guest.rebase_shared_ooxml_disk_base(d3, Some(d2)));
    guest.sheets[0].set(1, 1, number(888.0));
    let err = xlsx::save_atomic_with_receipt(&path, &guest).unwrap_err();
    assert!(err.to_string().contains("其他进程"), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), ext_bytes);

    // Save As recovery copy still succeeds cleanly.
    let copy = dir.path().join("recovery.xls");
    xlsx::save_atomic_with_receipt(&copy, &guest).unwrap();
    assert_eq!(
        xlsx::load(&copy).unwrap().sheets[0].value(1, 1),
        Value::Number(888.0)
    );
}

#[test]
fn xlsb_shared_revision_accept_rebase_clears_baseline_and_rejects_external() {
    use sheetcore::cell_shift_patch::CellShiftOverlay;
    use sheetcore::sync::OoxmlSaveRevision;

    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/office-compat/real.xlsb");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared_collab.xlsb");
    std::fs::copy(&fixture, &path).unwrap();

    let (mut host, _) = xlsx::load_diag(&path).unwrap();
    let (mut guest, _) = xlsx::load_diag(&path).unwrap();
    assert!(host.xlsb_source.is_some());
    assert!(host.load_incomplete);
    let d0 = host.shared_disk_digest_for_current_path().unwrap();
    assert_eq!(host.try_shared_disk_digest_for_current_path(), Some(d0));
    assert_eq!(host.xlsb_source, Some(d0));

    let ov0 = CellShiftOverlay::capture(&host);
    assert!(ov0.wire_valid());
    assert_eq!(ov0.ooxml_source(), Some(d0));

    let (si, nr, nc) = host
        .sheets
        .iter()
        .enumerate()
        .find_map(|(si, sh)| {
            sh.iter().find_map(|(p, c)| {
                (c.formula.is_none() && matches!(c.value, Value::Number(_)))
                    .then_some((si, p.row, p.col))
            })
        })
        .expect("editable numeric cell in real.xlsb");

    // Host saves D0 -> D1.
    host.sheets[si].set(nr, nc, number(42.5));
    guest.sheets[si].set(nr, nc, number(42.5));
    let r1 = xlsx::save_atomic_with_receipt(&path, &host).unwrap();
    r1.adopt_document(&mut host, &path, true);
    let d1 = host.shared_disk_digest_for_current_path().unwrap();
    assert_ne!(d0, d1);

    // Guest accepts D0 -> D1 (clears stale D0 xlsb_baseline).
    assert!(!guest.accept_shared_ooxml_revision(OoxmlSaveRevision {
        previous: [0xAB; 32],
        saved: d1,
    }));
    assert!(guest.accept_shared_ooxml_revision(OoxmlSaveRevision {
        previous: d0,
        saved: d1,
    }));
    assert!(!guest.accept_shared_ooxml_revision(OoxmlSaveRevision {
        previous: d0,
        saved: d1,
    }));
    assert_eq!(guest.shared_disk_digest_for_current_path(), Some(d1));

    // Promoted guest saves D1 -> D2 cleanly without stale baseline conflict.
    guest.sheets[si].set(nr, nc, number(88.25));
    let r2 = xlsx::save_atomic_with_receipt(&path, &guest).unwrap();
    r2.adopt_document(&mut guest, &path, true);
    let d2 = guest.shared_disk_digest_for_current_path().unwrap();
    assert_ne!(d1, d2);
    let (reopened, _) = xlsx::load_diag(&path).unwrap();
    assert_eq!(reopened.sheets[si].value(nr, nc), Value::Number(88.25));

    // Host rebases D1 -> D2 and saves D2 -> D3.
    assert!(!host.rebase_shared_ooxml_disk_base(d2, Some([0xCD; 32])));
    assert!(host.rebase_shared_ooxml_disk_base(d2, Some(d1)));
    assert!(!host.rebase_shared_ooxml_disk_base(d2, Some(d2)));
    host.sheets[si].set(nr, nc, number(123.5));
    let r3 = xlsx::save_atomic_with_receipt(&path, &host).unwrap();
    r3.adopt_document(&mut host, &path, true);
    let d3 = host.shared_disk_digest_for_current_path().unwrap();
    assert_ne!(d2, d3);
    let (reopened2, _) = xlsx::load_diag(&path).unwrap();
    assert_eq!(reopened2.sheets[si].value(nr, nc), Value::Number(123.5));

    // External modification must still be rejected.
    sheetcore::patch::append_entry(&path, "vendor/ext.txt", b"external-edit").unwrap();
    let ext_bytes = std::fs::read(&path).unwrap();
    assert!(guest.rebase_shared_ooxml_disk_base(d3, Some(d2)));
    guest.sheets[si].set(nr, nc, number(256.0));
    let err = xlsx::save_atomic_with_receipt(&path, &guest).unwrap_err();
    assert!(
        format!("{err:#}").contains("其他进程"),
        "expected external conflict, got: {err:#}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), ext_bytes);
}

#[test]
fn missing_parent_dir_propagates_io_error_instead_of_external_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("mapped_share");
    std::fs::create_dir_all(&sub).unwrap();
    let path = sub.join("shared.xlsx");

    let make_seed = || {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, number(1.0));
        wb
    };
    xlsx::save_atomic(&path, &make_seed()).unwrap();

    // 1) File removed inside an existing parent directory -> external removal conflict.
    let mut wb_removed = xlsx::load(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    wb_removed.sheets[0].set(0, 0, number(2.0));
    let removed_err = xlsx::save_atomic(&path, &wb_removed).unwrap_err();
    assert!(
        removed_err.to_string().contains("原文件已被其他进程修改或移走"),
        "missing file in existing dir must report external removal: {removed_err:#}"
    );

    // 2) Entire parent directory missing (simulating disconnected mapped drive Z:\...) ->
    //    must propagate underlying io::Error (os error 3 on Windows), NOT external conflict,
    //    and must NOT recreate the missing directory.
    xlsx::save_atomic(&path, &make_seed()).unwrap();
    let mut wb_disconnected = xlsx::load(&path).unwrap();
    std::fs::remove_dir_all(&sub).unwrap();
    wb_disconnected.sheets[0].set(0, 0, number(3.0));
    let disconnected_err = xlsx::save_atomic(&path, &wb_disconnected).unwrap_err();
    let text = format!("{disconnected_err:#}");
    assert!(
        !text.contains("原文件已被其他进程修改或移走"),
        "missing parent dir must NOT misreport external removal conflict: {text}"
    );
    let io_cause = disconnected_err
        .chain()
        .find_map(|c| c.downcast_ref::<std::io::Error>())
        .expect("missing parent dir must preserve std::io::Error in chain");
    #[cfg(windows)]
    assert_eq!(
        io_cause.raw_os_error(),
        Some(3),
        "expected ERROR_PATH_NOT_FOUND (3), got: {io_cause:?}"
    );
    assert!(
        !sub.exists(),
        "failed metadata check must abort before create_dir_all recreates missing parent"
    );

    // 3) Target path replaced by a directory -> non-file error (not external conflict).
    std::fs::create_dir_all(&sub).unwrap();
    xlsx::save_atomic(&path, &make_seed()).unwrap();
    let mut wb_dir = xlsx::load(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    wb_dir.sheets[0].set(0, 0, number(4.0));
    let dir_err = xlsx::save_atomic(&path, &wb_dir).unwrap_err();
    assert!(
        dir_err.to_string().contains("不是普通文件"),
        "directory target must report non-file error: {dir_err:#}"
    );
}

#[cfg(windows)]
#[test]
fn active_lock_with_office_owner_returns_structured_save_occupied_error() {
    use std::os::windows::fs::OpenOptionsExt;

    let make_owner_file = |name: &str| -> Vec<u8> {
        let mut out = vec![0x20u8; 165];
        out[0] = 0;
        let units: Vec<u16> = name.encode_utf16().collect();
        out[55..57].copy_from_slice(&(units.len() as u16).to_le_bytes());
        for (i, unit) in units.iter().enumerate() {
            out[57 + 2 * i..59 + 2 * i].copy_from_slice(&unit.to_le_bytes());
        }
        out
    };

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("owner_lock.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, number(10.0));
    xlsx::save_atomic(&path, &wb).unwrap();

    let mut writer = xlsx::load(&path).unwrap();
    let mut stale = xlsx::load(&path).unwrap();
    let lock_file = dir.path().join("~$owner_lock.xlsx");
    std::fs::write(&lock_file, make_owner_file("张三")).unwrap();

    // 1) Active OS lock + `~$` owner -> structured SaveOccupiedError preserving owner "张三".
    {
        let _office_handle = std::fs::File::options()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        writer.sheets[0].set(0, 0, number(20.0));
        let err = xlsx::save_atomic(&path, &writer).unwrap_err();
        let occ = err
            .chain()
            .find_map(|c| c.downcast_ref::<xlsx::SaveOccupiedError>())
            .unwrap_or_else(|| panic!("expected SaveOccupiedError, got: {err:#}"));
        assert_eq!(occ.owner.as_deref(), Some("张三"));
        assert!(occ.detail.contains("占用者：张三"), "{}", occ.detail);
        assert!(occ.detail.contains("打开占用"), "{}", occ.detail);
    }

    // 2) After lock is released and file advances, stale client with orphaned `~$` file
    //    must get digest conflict, NEVER SaveOccupiedError.
    writer.sheets[0].set(0, 0, number(30.0));
    xlsx::save_atomic(&path, &writer).unwrap();
    stale.sheets[0].set(0, 1, number(99.0));
    let conflict = xlsx::save_atomic(&path, &stale).unwrap_err();
    assert!(
        conflict
            .chain()
            .find_map(|c| c.downcast_ref::<xlsx::SaveOccupiedError>())
            .is_none(),
        "digest mismatch with stale ~$ file must NOT return SaveOccupiedError: {conflict:#}"
    );
    assert!(conflict.to_string().contains("其他进程"), "{conflict}");
    assert!(!conflict.to_string().contains("打开占用"), "{conflict}");
}
