#![cfg(windows)]
use sheetcore::{
    Cell, Value, office_compat,
    structural::{Structural, apply_structural_wb},
    xlsx,
};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/office-compat")
        .join(name)
}
fn change(path: &Path, password: Option<&str>) {
    let (mut wb, diag) = match password {
        Some(pw) => xlsx::load_with_password_diag(path, pw),
        None => xlsx::load_diag(path),
    }
    .unwrap();
    assert!(wb.office_source.is_some(), "{}: {diag:?}", path.display());
    let origin = wb.sheet(0).value(0, 0);
    for op in [
        Structural::InsertRows { at: 0, n: 2 },
        Structural::DeleteRows { at: 0, n: 1 },
        Structural::InsertCols { at: 0, n: 2 },
        Structural::DeleteCols { at: 0, n: 1 },
    ] {
        apply_structural_wb(&mut wb, 0, &op);
    }
    assert_eq!(wb.sheet(0).value(1, 1), origin);
    wb.sheet_mut(0).set(
        10,
        6,
        Cell {
            value: Value::Number(42.),
            formula: Some("=7*6".into()),
        },
    );
    wb.sheet_mut(0).set(
        11,
        6,
        Cell {
            value: Value::Text("全新中文备注 · 批次2026".into()),
            formula: None,
        },
    );
    sheetcore::formula::recalc_all(&mut wb);
    let receipt = xlsx::save_atomic_with_receipt(path, &wb)
        .unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
    receipt.adopt_document(&mut wb, path, true);
    let actual = match password {
        Some(pw) => {
            assert!(xlsx::load_with_password(path, "incorrect-test-password").is_err());
            xlsx::load_with_password(path, pw)
        }
        None => xlsx::load(path),
    }
    .unwrap();
    assert_eq!(actual.sheet(0).value(1, 1), origin);
    assert_eq!(actual.sheet(0).value(10, 6), Value::Number(42.));
    assert!(actual.sheet(0).formula_of(10, 6).is_some());
    assert_eq!(
        actual.sheet(0).value(11, 6),
        Value::Text("全新中文备注 · 批次2026".into())
    );
}
#[test]
#[ignore = "requires installed Excel and WPS"]
fn native_private_attachments_survive_axis_edits_formulas_and_new_unicode() {
    office_compat::enable();
    let dir = tempfile::tempdir().unwrap();
    for name in ["metadata.xls", "real.xlsb", "native.et", "native.ett"] {
        let path = dir.path().join(name);
        fs::copy(fixture(name), &path).unwrap();
        if name.ends_with("xlsb") {
            sheetcore::patch::append_entry(&path, "vendor/note.dat", b"exact vendor payload")
                .unwrap();
        } else {
            let mut cf = cfb::open_rw(&path).unwrap();
            cf.create_storage("/VendorObjects").unwrap();
            cf.create_stream("/VendorObjects/attachment")
                .unwrap()
                .write_all(b"exact vendor payload")
                .unwrap();
        }
        change(&path, None);
        let bytes = if name.ends_with("xlsb") {
            xlsx::read_part(&path, "vendor/note.dat").unwrap()
        } else {
            let mut buf = vec![];
            cfb::open(&path)
                .unwrap()
                .open_stream("/VendorObjects/attachment")
                .unwrap()
                .read_to_end(&mut buf)
                .unwrap();
            buf
        };
        assert_eq!(bytes, b"exact vendor payload", "{name}");
    }
}
#[test]
#[ignore = "requires installed Excel"]
fn native_binary_conversion_keeps_inherited_visible_columns() {
    office_compat::enable();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("styled.xlsx");
    let mut wb = sheetcore::Workbook::new_blank();
    wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(1.0),
            formula: None,
        },
    );
    xlsx::save(&source, &wb).unwrap();
    let part = "xl/worksheets/sheet1.xml";
    let sheet = String::from_utf8(xlsx::read_part(&source, part).unwrap()).unwrap();
    let sheet = sheet.replacen(
        "<sheetData",
        r#"<cols><col min="5" max="5" style="0"/></cols><sheetData"#,
        1,
    );
    sheetcore::patch::append_entry(&source, part, sheet.as_bytes()).unwrap();
    let loaded = xlsx::load(&source).unwrap();
    assert!(!loaded.sheet(0).hidden_cols.contains(&4));
    let binary = dir.path().join("styled.xlsb");
    xlsx::save_atomic(&binary, &loaded).unwrap();
    let reopened = xlsx::load(&binary).unwrap();
    assert!(!reopened.sheet(0).hidden_cols.contains(&4));
}

#[test]
#[ignore = "requires separately generated real Office fixtures"]
fn independently_created_native_file() {
    office_compat::enable();
    let path = PathBuf::from(
        std::env::var_os("CELLAN_QA_NATIVE_ORIGINAL").expect("provide disposable fixture"),
    );
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join(path.file_name().unwrap());
    fs::copy(&path, &out).unwrap();
    let password = std::env::var("CELLAN_QA_NATIVE_PASSWORD").ok();
    if std::env::var_os("CELLAN_QA_WRAP_XLSB").is_some() {
        let plain = fs::read(&out).unwrap();
        let key = sheetcore::crypto::EncryptionSettings::new(password.as_deref().unwrap());
        sheetcore::crypto::encrypt(&out, &plain, &key).unwrap();
    }
    change(&out, password.as_deref());
    if let Some(copy) = std::env::var_os("CELLAN_QA_NATIVE_RESULT") {
        fs::copy(out, copy).unwrap();
    }
}

#[test]
fn undocumented_records_inside_a_worksheet_keep_the_original_on_structural_save() {
    use std::io::{Seek, SeekFrom};
    office_compat::enable();
    let dir = tempfile::tempdir().unwrap();
    for name in ["metadata.xls", "real.xlsb", "native.et"] {
        let path = dir.path().join(name);
        fs::copy(fixture(name), &path).unwrap();
        if name.ends_with("xlsb") {
            let part = "xl/worksheets/sheet1.bin";
            let mut bytes = xlsx::read_part(&path, part).unwrap();
            // Undocumented 0x3773, payload "D2" (a vendor coordinate).
            bytes.extend_from_slice(&[0xf3, 0x6e, 2, b'D', b'2']);
            sheetcore::patch::append_entry(&path, part, &bytes).unwrap();
        } else {
            let mut cf = cfb::open_rw(&path).unwrap();
            let part = if name.ends_with(".et") {
                "ETExtData"
            } else {
                "Workbook"
            };
            let mut f = cf.open_stream(part).unwrap();
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes).unwrap();
            let mut p = 0usize;
            let mut eof = None;
            while let Some(h) = bytes.get(p..p + 4) {
                let tag = u16::from_le_bytes([h[0], h[1]]);
                if tag == 10 {
                    eof = Some(p)
                }
                p += 4 + usize::from(u16::from_le_bytes([h[2], h[3]]));
            }
            let at = eof.unwrap();
            bytes.splice(at..at, [0xa3, 0x77, 2, 0, b'D', b'2']);
            f.seek(SeekFrom::Start(0)).unwrap();
            f.write_all(&bytes).unwrap();
        }
        let initial = fs::read(&path).unwrap();
        let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
        assert!(wb.office_source.is_none(), "{name} {diag:?}");
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 1 });
        assert!(xlsx::save_atomic(&path, &wb).is_err());
        assert_eq!(fs::read(path).unwrap(), initial);
    }
}
