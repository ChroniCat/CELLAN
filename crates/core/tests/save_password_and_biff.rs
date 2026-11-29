use sheetcore::crypto::{self, EncryptionSettings};
use sheetcore::{backup, xls_write, xlsx, Cell, Value, Workbook};

fn put(wb: &mut Workbook, row: u32, col: u32, value: f64) {
    wb.sheets[0].set(row, col, Cell { value: Value::Number(value), formula: None });
}

fn test_password(password: &str) -> EncryptionSettings {
    EncryptionSettings { password: password.into(), spin: 5 }
}

#[test]
fn password_transitions_preserve_the_package_and_acknowledge_the_written_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("budget.xlsx");
    let mut wb = Workbook::new_blank();
    put(&mut wb, 0, 0, 11.0);
    xlsx::save_atomic(&path, &wb).unwrap();
    let marker = b"<record version=\"1\"/>";
    let custom_part = "customXml/record.xml";
    sheetcore::fixups::write_parts(&path, &[(custom_part.into(), marker.to_vec())]).unwrap();
    let _original = std::fs::read(&path).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    wb.encryption = Some(test_password("first"));
    put(&mut wb, 0, 0, 22.0);
    xlsx::save_atomic_with_receipt(&path, &wb).unwrap().apply_to(&mut wb);
    assert!(wb.sheets[0].source_part.is_some());
    assert_eq!(wb.source_encryption.as_ref().unwrap().password, "first");
    assert!(backup::list(&path).is_empty(), "正常保存不再自动留存完整历史备份");
    assert!(!dir.path().join(".~sheetflow-history").exists());
    let protected = xlsx::load_with_password(&path, "first").unwrap();
    assert_eq!(protected.sheets[0].value(0, 0), Value::Number(22.0));

    wb.encryption = Some(test_password("second"));
    let renamed = dir.path().join("renamed.xlsx");
    xlsx::save_atomic_with_receipt(&renamed, &wb).unwrap().apply_to(&mut wb);
    wb.path = Some(renamed.clone());
    assert!(crypto::decrypt(&renamed, "first").is_err());
    let reopened = xlsx::load_with_password(&renamed, "second").unwrap();
    assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(22.0));
    assert_eq!(reopened.sheets[0].source_part, wb.sheets[0].source_part);

    wb.encryption = None;
    xlsx::save_atomic_with_receipt(&renamed, &wb).unwrap().apply_to(&mut wb);
    assert!(wb.source_encryption.is_none());
    assert!(!crypto::needs_password(&renamed));
    assert_eq!(xlsx::load(&renamed).unwrap().sheets[0].value(0, 0), Value::Number(22.0));
    let restored = sheetcore::fixups::read_part_file(&renamed, custom_part).unwrap();
    assert_eq!(restored.as_slice(), marker.as_slice());
}

#[test]
fn encrypted_saves_can_overlap_in_the_same_destination_directory() {
    let dir = tempfile::tempdir().unwrap();
    let barrier = std::sync::Barrier::new(2);
    let mut books = Vec::new();
    for (name, value) in [("forecast", 17.0), ("ledger", 36.0)] {
        let target = dir.path().join(format!("{name}.xlsx"));
        let mut wb = Workbook::new_blank();
        wb.encryption = Some(test_password(name));
        put(&mut wb, 0, 0, value);
        xlsx::save_atomic_with_receipt(&target, &wb).unwrap().apply_to(&mut wb);
        wb.path = Some(target.clone());
        put(&mut wb, 1, 0, value + 1.0);
        books.push((target, wb, name, value));
    }
    std::thread::scope(|scope| {
        for (target, wb, name, value) in books {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                xlsx::save_atomic_with_receipt(&target, &wb).unwrap();
                let back = xlsx::load_with_password(&target, name).unwrap();
                assert_eq!(back.sheets[0].value(0, 0), Value::Number(value));
                assert_eq!(back.sheets[0].value(1, 0), Value::Number(value + 1.0));
            });
        }
    });
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn biff_keeps_open_password_and_rejects_out_of_grid_coordinates_without_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("budget.xls");
    std::fs::write(&path, b"original").unwrap();
    let mut wb = Workbook::new_blank();
    wb.encryption = Some(test_password("secret"));
    xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    assert!(sheetcore::crypto::needs_password(&path));
    assert!(xlsx::load_with_password(&path,"wrong").is_err());
    assert!(xlsx::load_with_password(&path,"secret").is_ok());
    let original=std::fs::read(&path).unwrap();

    for (r, c) in [(65_536, 0), (0, 256)] {
        let mut wb = Workbook::new_blank();
        put(&mut wb, 0, 0, 1.0);
        put(&mut wb, r, c, 2.0);
        let err = xls_write::write(&path, &wb).unwrap_err();
        assert!(err.to_string().contains("超出"));
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }
    let mut wb = Workbook::new_blank();
    put(&mut wb, 65_535, 255, 7.0);
    xls_write::write(&path, &wb).unwrap();
    let back = sheetcore::xls_read::load(&path).unwrap();
    assert_eq!(back.sheets[0].value(65_535, 255), Value::Number(7.0));
}

#[test]
fn xls_with_colinfo_default_marker_can_be_edited_and_saved_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.xls");
    let mut bytes = include_bytes!("fixtures/real_excel.xls").to_vec();
    // The Excel fixture has one COLINFO for column A, 2976/256 characters wide.
    // Extend this layout record through the default-column marker (Col256U).
    let colinfo = [0x7d, 0, 12, 0, 0, 0, 0, 0, 0xa0, 0x0b, 15, 0, 6, 0, 0, 0];
    let mut matches = bytes.windows(colinfo.len()).enumerate().filter(|(_, rec)| *rec == colinfo);
    let (offset, _) = matches.next().unwrap();
    assert!(matches.next().is_none());
    bytes[offset + 6..offset + 8].copy_from_slice(&256u16.to_le_bytes());
    std::fs::write(&path, bytes).unwrap();

    let mut wb = xlsx::load(&path).unwrap();
    let sheet = wb.sheets.iter_mut().find(|s| s.name == "第二").unwrap();
    let expected_width = sheetcore::layout::col_width_to_px(2976.0 / 256.0);
    assert_eq!(sheet.cols.size(255), expected_width);
    sheet.set(0, 0, Cell { value: Value::Number(23.0), formula: None });
    xlsx::save_atomic(&path, &wb).unwrap();

    let saved = xlsx::load(&path).unwrap();
    let sheet = saved.sheets.iter().find(|s| s.name == "第二").unwrap();
    assert_eq!(sheet.value(0, 0), Value::Number(23.0));
    assert_eq!(sheet.cols.size(0), expected_width);
    assert_eq!(sheet.cols.size(255), expected_width);
}
