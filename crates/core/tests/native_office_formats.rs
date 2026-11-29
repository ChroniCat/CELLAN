#![cfg(windows)]
use sheetcore::{Cell, Value, Workbook, office_compat, xlsx};
use std::path::{Path, PathBuf};
fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/office-compat")
        .join(name)
}
fn verify_objects(wb: &Workbook) {
    let sh = wb.sheet(0);
    assert_eq!(sh.freeze, Some((2, 0)));
    assert!(sh.hidden_cols.contains(&4) && sh.hidden_rows_user.contains(&5));
    assert!(sh.notes.contains_key(&sheetcore::model::CellRef::new(1, 0)));
    assert_eq!(
        sh.hyperlinks.get(&(0, 2)).unwrap().target,
        "https://example.com/"
    );
    assert!(
        sh.filter.is_some()
            && !sh.cf.blocks.is_empty()
            && !sh.dv.is_empty()
            && !sh.charts.is_empty()
    );
}
#[test]
#[ignore = "requires private Excel and WPS automation providers"]
fn genuine_excel_wps_roundtrip_general_edit_and_source_conflict() {
    office_compat::enable();
    let temp = tempfile::tempdir().unwrap();
    for name in ["metadata.xls", "real.xlsb", "native.et", "native.ett"] {
        let path = temp.path().join(name);
        std::fs::copy(fixture(name), &path).unwrap();
        let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
        assert!(wb.office_source.is_some(), "{name}: {}", diag.summary());
        if name == "metadata.xls" {
            verify_objects(&wb);
        }
        wb.sheet_mut(0).set(
            8,
            7,
            Cell {
                value: Value::Number(6.),
                formula: Some("=2*3".into()),
            },
        );
        wb.sheet_mut(0).set(
            9,
            7,
            Cell {
                value: Value::Text("复核".into()),
                formula: None,
            },
        );
        let mut emphasis = wb.styles.get(wb.sheet(0).style_of(9, 7)).clone();
        emphasis.bold = true;
        emphasis.underline = true;
        let emphasis = wb.styles.intern(emphasis);
        wb.sheet_mut(0).set_style(9, 7, emphasis);
        let receipt =
            xlsx::save_atomic_with_receipt(&path, &wb).unwrap_or_else(|e| panic!("{name} {e:#}"));
        receipt.apply_to(&mut wb);
        let (actual, diag) = xlsx::load_diag(&path).unwrap();
        assert!(actual.office_source.is_some(), "{name}: {}", diag.summary());
        assert_eq!(actual.sheet(0).value(9, 7), Value::Text("复核".into()));
        assert!(actual.sheet(0).get(8, 7).unwrap().formula.is_some());
        let emphasis = actual.styles.get(actual.sheet(0).style_of(9, 7));
        assert!(emphasis.bold && emphasis.underline, "{name}");
        if name == "metadata.xls" {
            verify_objects(&actual);
        }
        let bytes = std::fs::read(&path).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, b"concurrent"))
            .unwrap();
        assert!(
            xlsx::save_atomic_with_receipt(&path, &wb).is_err(),
            "{name}"
        );
        let mut expected = bytes;
        expected.extend(b"concurrent");
        assert_eq!(std::fs::read(&path).unwrap(), expected);
    }
}
#[test]
#[ignore = "requires private Excel and WPS automation providers"]
fn creates_all_native_targets_from_new_workbook() {
    office_compat::enable();
    let temp = tempfile::tempdir().unwrap();
    for name in ["new.xlsb", "new.et", "new.ett"] {
        let path = temp.path().join(name);
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("开账".into()),
                formula: None,
            },
        );
        xlsx::save_atomic(&path, &wb).unwrap_or_else(|e| panic!("{name} {e:#}"));
        let result = xlsx::load(&path).unwrap();
        assert_eq!(result.sheet(0).value(0, 0), Value::Text("开账".into()));
    }
}

#[test]
#[ignore = "requires private Excel automation provider"]
fn legacy_xor_keeps_password_when_upgrading_a_rich_xls_in_place() {
    use sheetcore::model::CellRef;
    use std::io::Read;
    office_compat::enable();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.xls");
    let password = "123456789012345";
    std::fs::copy(fixture("xor.xls"), &path).unwrap();
    let original = std::fs::read(&path).unwrap();
    let (mut wb, diag) = xlsx::load_with_password_diag(&path, password).unwrap();
    assert!(wb.office_source.is_some(), "{}", diag.summary());
    assert_eq!(wb.sheet(0).value(0, 0), Value::Number(77.));
    let key = CellRef::new(0, 0);
    wb.sheet_mut(0).notes.insert(
        key,
        sheetcore::notes::Note {
            r: 0,
            c: 0,
            text: "已复核".into(),
            author: "Test".into(),
        },
    );
    wb.sheet_mut(0).notes_dirty = true;
    assert!(
        sheetcore::xls_write::compatibility_warnings(&wb)
            .iter()
            .any(|w| w.contains("128"))
    );
    let credentials = wb.encryption.take();
    assert!(xlsx::save_atomic(&path, &wb).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    wb.encryption = credentials;
    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    receipt.apply_to(&mut wb);
    assert!(xlsx::load_with_password(&path, "wrong").is_err());
    let actual = xlsx::load_with_password(&path, password).unwrap();
    assert_eq!(actual.sheet(0).notes[&key].text, "已复核");
    assert_eq!(actual.sheet(0).value(0, 0), Value::Number(77.));
    let mut cf = cfb::open(&path).unwrap();
    let mut bytes = Vec::new();
    cf.open_stream("Workbook")
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    let mut at = 0;
    while bytes[at..at + 2] != [0x2f, 0] {
        at += 4 + usize::from(u16::from_le_bytes([bytes[at + 2], bytes[at + 3]]));
    }
    let header = &bytes[at + 4..];
    assert_eq!(&header[..6], &[1, 0, 4, 0, 2, 0]);
    assert_eq!(u32::from_le_bytes(header[30..34].try_into().unwrap()), 128);
    assert!(
        !sheetcore::xls_write::compatibility_warnings(&wb)
            .iter()
            .any(|w| w.contains("升级"))
    );
}
