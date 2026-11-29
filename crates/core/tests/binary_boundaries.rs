use sheetcore::{Cell, Value, Workbook, xlsx};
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
fn add_opaque(path: &Path) {
    let mut cf = cfb::open_rw(path).unwrap();
    cf.create_storage("/VendorObjects").unwrap();
    cf.create_stream("/VendorObjects/attachment")
        .unwrap()
        .write_all(b"opaque attachment")
        .unwrap();
}
fn set(wb: &mut Workbook, row: u32, col: u32, value: Value) {
    wb.sheet_mut(0).set(
        row,
        col,
        Cell {
            value,
            formula: None,
        },
    );
}
fn streams(path: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut cf = cfb::open(path).unwrap();
    let list: Vec<_> = cf
        .walk()
        .filter(|e| e.is_stream())
        .map(|e| e.path().to_owned())
        .collect();
    list.into_iter()
        .map(|p| {
            let mut bytes = Vec::new();
            cf.open_stream(&p).unwrap().read_to_end(&mut bytes).unwrap();
            (p, bytes)
        })
        .collect()
}

#[test]
fn biff8_changes_only_existing_value_bytes_and_carries_source_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("department.xls");
    fs::copy(fixture("metadata.xls"), &path).unwrap();
    add_opaque(&path);
    let original_container = fs::read(&path).unwrap();
    let mut before = streams(&path);
    let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(
        wb.biff8_source.is_some() && xlsx::can_save_compat_diagnostics(&wb, &diag),
        "{diag:?}"
    );
    assert_eq!(wb.sheet(0).value(1, 0), Value::Number(2.));
    for n in [56., 89.] {
        set(&mut wb, 1, 0, Value::Number(n));
        let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
        receipt.adopt_document(&mut wb, &path, true);
        assert_eq!(
            xlsx::load(&path).unwrap().sheet(0).value(1, 0),
            Value::Number(n)
        );
    }
    let mut after = streams(&path);
    let a = before.remove(Path::new("/Workbook")).unwrap();
    let b = after.remove(Path::new("/Workbook")).unwrap();
    assert_eq!(a.len(), b.len());
    let changed = a.iter().zip(&b).filter(|(x, y)| x != y).count();
    assert!((1..=12).contains(&changed), "{changed}");
    let output_container = fs::read(&path).unwrap();
    assert_eq!(original_container.len(), output_container.len());
    assert_eq!(
        original_container
            .iter()
            .zip(&output_container)
            .filter(|(a, b)| a != b)
            .count(),
        changed,
        "compound file directory entries/sector chains changed"
    );
    assert_eq!(before, after);
    if let Some(output) = std::env::var_os("CELLAN_QA_BIFF_OUTPUT") {
        fs::copy(&path, output).unwrap();
    }
    // No unsupported value, formula, formatting or later edit is acknowledged.
    let good = fs::read(&path).unwrap();
    set(&mut wb, 99, 99, Value::Number(1.));
    assert!(xlsx::save_atomic(&path, &wb).is_err());
    assert_eq!(fs::read(&path).unwrap(), good);
    let mut stale = xlsx::load(&path).unwrap();
    cfb::open_rw(&path)
        .unwrap()
        .create_stream("/new_edit")
        .unwrap()
        .write_all(b"another saved revision")
        .unwrap();
    let newer = fs::read(&path).unwrap();
    set(&mut stale, 0, 0, Value::Number(5.));
    assert!(xlsx::save_atomic(&path, &stale).is_err());
    assert_eq!(fs::read(&path).unwrap(), newer);
}

#[test]
fn signed_biff_original_is_immutable_even_if_it_has_only_simple_cells() {
    let dir = tempfile::tempdir().unwrap();
    for part in ["/_xmlsignatures", "/_signatures"] {
        let path = dir.path().join("signed.xls");
        fs::copy(fixture("metadata.xls"), &path).unwrap();
        cfb::open_rw(&path).unwrap().create_storage(part).unwrap();
        let original = fs::read(&path).unwrap();
        let mut wb = xlsx::load(&path).unwrap();
        assert!(wb.biff8_source.is_none());
        set(&mut wb, 0, 0, Value::Number(26.));
        assert!(xlsx::save_atomic(&path, &wb).is_err());
        assert!(sheetcore::xls_write::write(&path, &wb).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
    }
}

#[test]
fn opc_checks_the_signature_origin_relationship_not_just_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("signed.xlsb");
    fs::copy(fixture("real.xlsb"), &path).unwrap();
    let rels=String::from_utf8(xlsx::read_part(&path,"_rels/.rels").unwrap()).unwrap().replace("</Relationships>",r#"<Relationship Id="rSig" Type="http://schemas.openxmlformats.org/package/2006/relationships/digital-signature/origin" Target="package/services/digital-signature/origin.psdsor"/></Relationships>"#);
    sheetcore::patch::append_entry(&path, "_rels/.rels", rels.as_bytes()).unwrap();
    assert!(sheetcore::office_compat::ensure_unsigned_package(&path).is_err());
    let original = fs::read(&path).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    set(&mut wb, 0, 0, Value::Number(35.));
    assert!(xlsx::save_atomic(&path, &wb).is_err());
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
#[ignore = "uses a separately supplied, genuinely signed Excel fixture"]
fn independently_signed_xlsb_is_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("signed.xlsb");
    fs::copy(
        std::env::var_os("CELLAN_QA_SIGNED_XLSB").expect("provide signed fixture"),
        &path,
    )
    .unwrap();
    let original = fs::read(&path).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    set(&mut wb, 0, 0, Value::Number(88.));
    assert!(xlsx::save_atomic(&path, &wb).is_err());
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn wps_biff_templates_preserve_private_streams() {
    let dir = tempfile::tempdir().unwrap();
    for ext in ["et", "ett"] {
        let name = format!("native.{ext}");
        let path = dir.path().join(&name);
        fs::copy(fixture(&name), &path).unwrap();
        add_opaque(&path);
        let mut before = streams(&path);
        let mut wb = xlsx::load(&path).unwrap();
        assert!(wb.biff8_source.is_some());
        set(&mut wb, 0, 0, Value::Number(81.));
        xlsx::save_atomic(&path, &wb).unwrap();
        assert_eq!(
            xlsx::load(&path).unwrap().sheet(0).value(0, 0),
            Value::Number(81.)
        );
        let mut after = streams(&path);
        assert!(before.remove(Path::new("/Workbook")).is_some());
        assert!(after.remove(Path::new("/Workbook")).is_some());
        assert_eq!(before, after);
        if let Some(out) = std::env::var_os("CELLAN_QA_WPS_DIR") {
            fs::copy(&path, Path::new(&out).join(name)).unwrap();
        }
    }
}

#[test]
fn guarded_biff8_edits_only_an_unshared_plain_string_in_a_known_container() {
    use std::io::{Seek, SeekFrom};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.xls");
    fs::copy(fixture("metadata.xls"), &path).unwrap();
    {
        let mut cf = cfb::open_rw(&path).unwrap();
        let mut book = cf.open_stream("/Workbook").unwrap();
        let mut data = Vec::new();
        book.read_to_end(&mut data).unwrap();
        let pos = data
            .windows(7)
            .position(|w| w == b"\x04\x00\x00Item")
            .unwrap();
        book.seek(SeekFrom::Start(pos as u64)).unwrap();
        book.write_all(&[2, 0, 1, 0x0a, 0x4e, 0x77, 0x6d]).unwrap();
    }
    let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(wb.biff8_source.is_some(), "{diag:?}");
    assert_eq!(wb.sheet(0).value(0, 0), Value::Text("上海".into()));
    set(&mut wb, 0, 0, Value::Text("北京".into()));
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!(
        xlsx::load(&path).unwrap().sheet(0).value(0, 0),
        Value::Text("北京".into())
    );
    add_opaque(&path);
    let mut wb = xlsx::load(&path).unwrap();
    let original = fs::read(&path).unwrap();
    set(&mut wb, 0, 0, Value::Text("深圳".into()));
    assert!(xlsx::save_atomic(&path, &wb).is_err());
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn original_workbook_protection_stays_effective_without_a_provider() {
    use std::io::{Seek, SeekFrom};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("protected.xls");
    fs::copy(fixture("metadata.xls"), &path).unwrap();
    add_opaque(&path);
    {
        let mut cf = cfb::open_rw(&path).unwrap();
        let mut book = cf.open_stream("/Workbook").unwrap();
        let mut data = Vec::new();
        book.read_to_end(&mut data).unwrap();
        let mut p = 0;
        while p + 4 < data.len() {
            let id = u16::from_le_bytes(data[p..p + 2].try_into().unwrap());
            let n = usize::from(u16::from_le_bytes(data[p + 2..p + 4].try_into().unwrap()));
            assert_ne!(id, 0xa, "expected workbook PROTECT");
            if id == 0x12 && n == 2 {
                book.seek(SeekFrom::Start((p + 4) as u64)).unwrap();
                book.write_all(&[1, 0]).unwrap();
                break;
            }
            p += 4 + n;
        }
    }
    let mut wb = xlsx::load(&path).unwrap();
    let bytes = fs::read(&path).unwrap();
    wb.protection = None;
    set(&mut wb, 1, 0, Value::Number(7.));
    assert!(xlsx::save_atomic(&path, &wb).is_err());
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn xlsb_new_unicode_note_in_a_fully_accounted_workbook() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.xlsb");
    fs::copy(fixture("real.xlsb"), &path).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    set(&mut wb, 1, 3, Value::Text("全新的中文备注".into()));
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!(
        xlsx::load(&path).unwrap().sheet(0).value(1, 3),
        Value::Text("全新的中文备注".into())
    );
}

#[test]
fn xlsb_original_file_and_sheet_protections_block_native_edits() {
    let dir = tempfile::tempdir().unwrap();
    for (part, id, body) in [
        ("xl/workbook.bin", 0x216u16, vec![1; 6]),
        ("xl/workbook.bin", 0x224, vec![1; 8]),
        ("xl/worksheets/sheet1.bin", 0x217, {
            let mut body = vec![0; 66];
            body[2] = 1;
            body
        }),
    ] {
        let path = dir.path().join(format!("{id}.xlsb"));
        fs::copy(fixture("real.xlsb"), &path).unwrap();
        let mut bytes = xlsx::read_part(&path, part).unwrap();
        let offset = 2 + usize::from(bytes[2]) + 1; // after BrtBeginBook / BrtBeginSheet
        let mut encoded = vec![(id as u8 & 127) | 128, (id >> 7) as u8, body.len() as u8];
        encoded.extend(body);
        bytes.splice(offset..offset, encoded);
        sheetcore::patch::append_entry(&path, part, &bytes).unwrap();
        let mut wb = xlsx::load(&path).unwrap();
        wb.protection = None;
        wb.file_sharing = None;
        wb.sheet_mut(0).protection = None;
        set(&mut wb, 0, 0, Value::Number(81.));
        let original = fs::read(&path).unwrap();
        let err = xlsx::save_atomic(&path, &wb).unwrap_err();
        assert!(format!("{err:#}").contains("保护"), "{err:#}");
        assert_eq!(fs::read(&path).unwrap(), original);
    }
}

#[test]
fn native_binary_save_rejects_metadata_changed_without_dirty_flags() {
    use sheetcore::Sheet;
    let dir = tempfile::tempdir().unwrap();
    let changes: &[(&str, fn(&mut Sheet))] = &[
        ("conditional formats", |s| {
            s.cf.dxfs.push(Default::default())
        }),
        ("scenario", |s| {
            s.scenarios
                .push(sheetcore::scenarios::Scenario::new("预算"))
        }),
        ("scenario settings", |s| {
            s.scenario_settings.sqref = Some("A1".into())
        }),
        ("ignored errors", |s| {
            s.ignored_errors.insert((73, 86));
        }),
        ("zoom", |s| s.zoom_scale = 77),
        ("gridlines", |s| s.show_gridlines = !s.show_gridlines),
        ("headings", |s| s.show_headings = !s.show_headings),
        ("chart deletion", |s| {
            s.deleted_charts.push(("drawing1".into(), "chart1".into()))
        }),
    ];
    for source in ["metadata.xls", "real.xlsb"] {
        let path = dir.path().join(source);
        fs::copy(fixture(source), &path).unwrap();
        if source.ends_with(".xls") {
            add_opaque(&path);
        }
        let original = fs::read(&path).unwrap();
        let base = xlsx::load(&path).unwrap();
        for (description, change) in changes {
            let mut wb = base.clone();
            set(
                &mut wb,
                u32::from(source.ends_with(".xls")),
                0,
                Value::Number(24.),
            );
            change(wb.sheet_mut(0));
            let err = xlsx::save_atomic(&path, &wb).expect_err(description);
            let message = format!("{err:#}");
            assert!(
                message.contains("原包写回只接受")
                    || message.contains("表名、格式、对象或版式有更改"),
                "{description}: {message}"
            );
            assert_eq!(fs::read(&path).unwrap(), original, "{source} {description}");
        }
    }
}

#[test]
fn native_xlsb_updates_excel_boolean_records_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("values.xlsb");
    fs::copy(fixture("boolean.xlsb"), &path).unwrap();
    let part = "xl/worksheets/sheet1.bin";
    let before = xlsx::read_part(&path, part).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    assert_eq!(wb.sheet(0).value(0, 0), Value::Bool(false));
    set(&mut wb, 0, 0, Value::Bool(true));
    xlsx::save_atomic(&path, &wb).unwrap();
    let after = xlsx::read_part(&path, part).unwrap();
    assert_eq!(before.len(), after.len());
    assert_eq!(before.iter().zip(&after).filter(|(a, b)| a != b).count(), 1);
    let mut wb = xlsx::load(&path).unwrap();
    assert_eq!(wb.sheet(0).value(0, 0), Value::Bool(true));
    if let Some(out) = std::env::var_os("CELLAN_QA_BOOL_XLSB") {
        fs::copy(&path, out).unwrap();
    }
    set(&mut wb, 0, 0, Value::Bool(false));
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!(xlsx::read_part(&path, part).unwrap(), before);
}
