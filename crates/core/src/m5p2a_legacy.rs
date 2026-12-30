#![cfg(test)]
use crate::{Cell, Value, Workbook, formula::recalc_all_force, vba, xlsx};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(rel)
}

/// Inject every storage and stream from `real_macro.xlsm`'s `xl/vbaProject.bin` CFB into `dst`
/// under `/_VBA_PROJECT_CUR/*`, producing an isolated BIFF8 macro `.xls` without Office COM.
fn build_isolated_vba_xls(dst: &Path) {
    std::fs::copy(fixture("real_excel.xls"), dst).expect("copy real_excel.xls");
    let macro_xlsm = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/real_macro.xlsm");
    let vba_bin = vba::read_vba(&macro_xlsm).expect("read xl/vbaProject.bin from real_macro.xlsm");
    let mut src_cf = cfb::CompoundFile::open(Cursor::new(&vba_bin)).expect("open vbaProject.bin");

    let mut storages: Vec<String> = Vec::new();
    let mut streams: Vec<(String, Vec<u8>)> = Vec::new();
    for entry in src_cf.walk() {
        let rel = entry.path().to_string_lossy().replace('\\', "/");
        if rel == "/" {
            continue;
        }
        let target = format!("/_VBA_PROJECT_CUR{rel}");
        if entry.is_storage() {
            storages.push(target);
        } else if entry.is_stream() {
            streams.push((target, Vec::new()));
        }
    }
    storages.sort_by_key(|s| s.matches('/').count());
    for (target, buf) in &mut streams {
        let orig = target.strip_prefix("/_VBA_PROJECT_CUR").unwrap();
        src_cf.open_stream(orig).unwrap().read_to_end(buf).unwrap();
    }

    let mut dst_cf = cfb::open_rw(dst).expect("open dst xls CFB");
    dst_cf.create_storage("/_VBA_PROJECT_CUR").unwrap();
    for st in &storages {
        dst_cf.create_storage_all(st).unwrap();
    }
    for (st, data) in &streams {
        let mut s = dst_cf.create_stream(st).unwrap();
        s.write_all(data).unwrap();
        s.flush().unwrap();
    }
    dst_cf.flush().unwrap();
}

fn raw(p: &Path) -> Vec<u8> {
    let mut data = vec![];
    cfb::open(p)
        .unwrap()
        .open_stream("/Workbook")
        .unwrap()
        .read_to_end(&mut data)
        .unwrap();
    data
}
fn put(p: &Path, buf: &[u8]) {
    let mut cf = cfb::open_rw(p).unwrap();
    cf.create_stream("/Workbook")
        .unwrap()
        .write_all(buf)
        .unwrap();
    cf.flush().unwrap();
}
fn records(data: &[u8], kind: u16) -> Vec<usize> {
    let mut res = vec![];
    let mut i = 0;
    while i + 4 <= data.len() {
        let id = u16::from_le_bytes(data[i..i + 2].try_into().unwrap());
        if id == kind {
            res.push(i);
        }
        i += 4 + usize::from(u16::from_le_bytes(data[i + 2..i + 4].try_into().unwrap()));
    }
    res
}
fn num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}
fn formula(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}
fn start() -> Workbook {
    let mut w = Workbook::new_blank();
    w.sheet_mut(0).set(0, 0, num(10.));
    w
}

#[test]
fn m5p2a_214_ooxml_macro_envelope_is_not_a_binary_project() {
    let temp = tempfile::tempdir().unwrap();
    let p = temp.path().join("envelope.xlsm");
    let out = temp.path().join("copy.xlsm");
    let mut envelope = cfb::create(&p).unwrap();
    envelope
        .create_stream("/EncryptedPackage")
        .unwrap()
        .write_all(b"synthetic envelope marker")
        .unwrap();
    drop(envelope);
    let mut w = start();
    w.has_vba = true;
    w.path = Some(p.clone());
    let bytes = std::fs::read(&p).unwrap();
    assert!(!xlsx::has_biff8_only_vba(&w));
    let msg = xlsx::save_atomic(&out, &w).unwrap_err().to_string();
    assert!(!msg.contains("旧版 .xls"), "{msg}");
    assert!(!out.exists());
    assert_eq!(std::fs::read(&p).unwrap(), bytes);
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/real_macro.xlsm");
    let mut wb = xlsx::load(&base).unwrap();
    wb.path = Some(p.clone());
    wb.decrypted = Some(base.clone());
    assert!(!xlsx::has_biff8_only_vba(&wb));
}

#[test]
fn m5p2a_253_binary_macros_expose_same_read_only_modules_as_open_xml() {
    let temp = tempfile::tempdir().unwrap();
    let p = temp.path().join("macro.xls");
    build_isolated_vba_xls(&p);
    let orig = std::fs::read(&p).unwrap();
    let w = xlsx::load(&p).unwrap();
    assert!(w.has_vba && xlsx::has_biff8_only_vba(&w));
    let modules = |p: &Path| {
        let data = vba::read_vba(p).expect("read-only VBA project unavailable");
        let mut list: Vec<_> = crate::vba_src::read_modules(&data)
            .unwrap()
            .into_iter()
            .map(|m| (m.name, m.source))
            .collect();
        list.sort();
        list
    };
    let xml = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/real_macro.xlsm");
    let expected = modules(&xml);
    assert!(!expected.is_empty());
    assert_eq!(modules(&p), expected);
    assert!(vba::has_macros(&p));
    assert_eq!(std::fs::read(&p).unwrap(), orig);
    assert!(xlsx::save_atomic(&temp.path().join("copy.xlsm"), &w).is_err());
    let plain = fixture("real_excel.xls");
    assert!(!vba::has_macros(&plain) && vba::read_vba(&plain).is_none());
}

#[test]
fn m5p2a_249_incomplete_formula_record_cannot_turn_into_a_saved_constant() {
    let temp = tempfile::tempdir().unwrap();
    let p = temp.path().join("formula.xls");
    let mut w = start();
    w.sheet_mut(0).set(0, 1, formula("=A1*3"));
    recalc_all_force(&mut w);
    xlsx::save_atomic(&p, &w).unwrap();
    let bytes = raw(&p);
    let at = records(&bytes, 6)[0] + 4 + 20;
    for n in [None, Some(0u16), Some(30)] {
        let mut data = bytes.clone();
        if let Some(cce) = n {
            data[at..at + 2].copy_from_slice(&cce.to_le_bytes());
        }
        put(&p, &data);
        let loaded = xlsx::load_diag(&p);
        if n.is_some() {
            if let Ok((broken, diag)) = loaded {
                assert!(
                    broken.load_incomplete && diag.has_fatal(),
                    "formula length {n:?} accepted as {:?}",
                    broken.sheet(0).value(0, 1)
                );
                assert!(
                    diag.problems.iter().any(|p| p.fatal
                        && p.detail.contains("B1")
                        && p.detail.contains("FORMULA"))
                );
                assert!(!xlsx::can_save_compat_diagnostics(&broken, &diag));
                assert!(xlsx::save_atomic(&p, &broken).is_err());
            }
            assert_eq!(raw(&p), data);
        } else {
            let mut valid = loaded.unwrap().0;
            assert_eq!(valid.sheet(0).value(0, 1), Value::Number(30.));
            valid.sheet_mut(0).set(0, 0, num(5.));
            recalc_all_force(&mut valid);
            assert_eq!(valid.sheet(0).value(0, 1), Value::Number(15.));
        }
    }
}

#[test]
fn m5p2a_250_binary_default_hidden_rows_keep_visible_exceptions() {
    let temp = tempfile::tempdir().unwrap();
    let p = temp.path().join("hidden.xls");
    let mut w = start();
    let sh = w.sheet_mut(0);
    sh.rows.set_default(21.);
    sh.rows.set(0, 24.);
    sh.rows.set(99, 24.);
    sh.set(99, 0, num(1.));
    xlsx::save_atomic(&p, &w).unwrap();
    let mut bytes = raw(&p);
    let at = records(&bytes, 0x225)[0] + 4;
    bytes[at] |= 2;
    put(&p, &bytes);
    let native = temp.path().join("hidden-orig.xls");
    std::fs::copy(&p, &native).unwrap();
    for i in 0..3 {
        let mut w = xlsx::load(&p).unwrap();
        for r in [0, 1, 19, 98, 99, 100, 65535] {
            assert_eq!(
                w.sheet(0).hidden_rows_user.contains(&r),
                r != 0 && r != 99,
                "step {i} row {r}"
            );
        }
        w.sheet_mut(0).set(0, 0, num(127. + i as f64));
        w.dirty = true;
        xlsx::save_atomic(&p, &w).unwrap();
        assert!(records(&raw(&p), 0x208).len() < 10);
    }
    mark_original(&native);
    let mut original = xlsx::load(&native).unwrap();
    assert!(original.biff8_source.is_some());
    let sh = original.sheet_mut(0);
    sh.rows.set(19, 37.);
    sh.layout_dirty = true;
    original.dirty = true;
    xlsx::save_atomic(&native, &original).unwrap();
    let reopened = xlsx::load(&native).unwrap();
    let sh = reopened.sheet(0);
    assert!(sh.hidden_rows_user.contains(&19));
    assert!(!sh.hidden_rows_user.contains(&0) && !sh.hidden_rows_user.contains(&99));
    assert!((sh.rows.size(19) - 37.).abs() < 0.5);
}

fn rec(out: &mut Vec<u8>, kind: u16, data: &[u8]) {
    out.extend(kind.to_le_bytes());
    out.extend((data.len() as u16).to_le_bytes());
    out.extend(data);
}
#[test]
fn m5p2a_335_binary_custom_view_cannot_override_main_print_settings() {
    let temp = tempfile::tempdir().unwrap();
    let p = temp.path().join("views.xls");
    let mut w = start();
    let sh = w.sheet_mut(0);
    sh.set(1, 0, num(20.));
    sh.page.header = "Primary".into();
    sh.page.margins[0] = 64. / 72.;
    xlsx::save_atomic(&p, &w).unwrap();
    let mut bytes = raw(&p);
    let at = *records(&bytes, 10).last().unwrap();
    let mut view = vec![];
    rec(&mut view, 0x1aa, &[1; 64]);
    rec(&mut view, 0x14, b"\x09\x00\x00SavedView");
    rec(&mut view, 0x26, &(96f64 / 72.).to_le_bytes());
    rec(&mut view, 0x1ab, &[0; 2]);
    bytes.splice(at..at, view.clone());
    put(&p, &bytes);
    for step in 0..3 {
        let mut w = xlsx::load(&p).unwrap();
        let s = w.sheet_mut(0);
        assert_eq!(s.page.header, if step < 2 { "Primary" } else { "Revised" });
        let expected = if step < 2 { 64. } else { 80. };
        assert!((s.page.margins[0] * 72. - expected).abs() < 0.01);
        if step == 0 {
            s.set(1, 0, num(127.));
        } else {
            assert_eq!(s.value(1, 0), Value::Number(127.));
            if step == 2 {
                break;
            }
            s.page.header = "Revised".into();
            s.page.margins[0] = 80. / 72.;
            s.page_dirty = true;
        }
        w.dirty = true;
        xlsx::save_atomic(&p, &w).unwrap();
        assert!(raw(&p).windows(view.len()).any(|v| v == view));
    }
}

#[test]
fn m5p2a_334_binary_long_results_never_commit_a_stale_short_cache() {
    let temp = tempfile::tempdir().unwrap();
    let p = temp.path().join("long.xls");
    let mut w = start();
    let s = w.sheet_mut(0);
    s.set(0, 0, num(2.));
    s.set(0, 1, formula("=REPT(\"甲\",A1)"));
    s.set(0, 2, formula("=REPT(\"乙\",A1)"));
    s.set(1, 2, formula("=\"v\"&A1"));
    s.set(2, 2, formula("=3+A1"));
    for i in 0..3 {
        s.rows.set(i, 23.);
        s.set(i, 9, num(i as f64));
    }
    s.filter = Some(crate::sort_filter::Filter::new(0, 9, 2, 9));
    recalc_all_force(&mut w);
    xlsx::save_atomic(&p, &w).unwrap();
    // A single row block. Offsets point at the first data cell in each successive row.
    let mut bytes = raw(&p);
    let row = records(&bytes, 0x208)[0];
    let a = row + 3 * 20;
    let f = records(&bytes, 6);
    assert_eq!(f.len(), 4);
    let at = *records(&bytes, 10).last().unwrap();
    let mut db = ((at - row) as u32).to_le_bytes().to_vec();
    for dist in [a - row - 20, f[2] - a, f[3] - f[2]] {
        db.extend((dist as u16).to_le_bytes());
    }
    let mut tail = vec![];
    rec(&mut tail, 0xd7, &db);
    bytes.splice(at..at, tail);
    put(&p, &bytes);
    mark_original(&p);
    for n in [30usize, 31, 19500] {
        let mut w = xlsx::load(&p).unwrap();
        assert!(w.biff8_source.is_some());
        w.sheet_mut(0).set(0, 0, num(n as f64));
        w.dirty = true;
        recalc_all_force(&mut w);
        let expected = Value::text(format!("v{n}"));
        assert_eq!(w.sheet(0).value(1, 2), expected);
        assert_eq!(w.sheet(0).value(0, 1), Value::text("甲".repeat(n)));
        let before = raw(&p);
        let original = std::fs::read(&p).unwrap();
        let count = || std::fs::read_dir(temp.path()).unwrap().count();
        let files = count();
        if n == 19500 {
            let err = xlsx::save_atomic(&p, &w)
                .expect_err("DBCELL overflow must not commit stale caches");
            assert!(format!("{err:#}").contains("DBCELL"), "{err:#}");
            assert_eq!(raw(&p), before);
            assert_eq!(std::fs::read(&p).unwrap(), original);
            assert_eq!(count(), files);
            continue;
        }
        xlsx::save_atomic(&p, &w).unwrap();
        let w = xlsx::load(&p).unwrap();
        assert_eq!(w.sheet(0).value(1, 2), expected);
        assert_eq!(w.sheet(0).value(2, 2), Value::Number(n as f64 + 3.));
        assert_eq!(w.sheet(0).value(0, 1), Value::text("甲".repeat(n)));
        assert_eq!(w.sheet(0).value(0, 2), Value::text("乙".repeat(n)));
    }
}

fn mark_original(p: &Path) {
    // Use an isolated, non-executable storage to require lossless original-package editing.
    {
        let mut cf = cfb::open_rw(p).unwrap();
        cf.create_storage("/_VBA_PROJECT_CUR").unwrap();
        cf.create_stream("/_VBA_PROJECT_CUR/PROJECT")
            .unwrap()
            .write_all(b"marker")
            .unwrap();
        cf.flush().unwrap();
    }
}

#[test]
fn m5p2a_214_recovery_classifies_the_loaded_package_after_source_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("draft.xls");
    crate::xls_write::write(&path, &start()).unwrap();
    let mut legacy = xlsx::load(&path).unwrap();
    legacy.has_vba = true;
    // A document can still be open when another editor replaces the file.
    let xml = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/real_macro.xlsm");
    std::fs::rename(&path, dir.path().join("original.xls")).unwrap();
    std::fs::copy(&xml, &path).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert!(xlsx::has_biff8_only_vba(&legacy));
    let (backup, ext, _) = crate::backup::vault::prepare_biff8_emergency_ooxml_fallback(legacy);
    assert_eq!(ext, "xlsx");
    assert!(!backup.has_vba);
    assert_eq!(backup.sheet(0).value(0, 0), Value::Number(10.));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);

    let modern = dir.path().join("draft.xlsm");
    std::fs::copy(&xml, &modern).unwrap();
    let current = xlsx::load(&modern).unwrap();
    assert!(current.has_vba);
    std::fs::rename(&modern, dir.path().join("original.xlsm")).unwrap();
    build_isolated_vba_xls(&modern);
    assert!(!xlsx::has_biff8_only_vba(&current));
    let (backup, ext, _) = crate::backup::vault::prepare_biff8_emergency_ooxml_fallback(current);
    assert_eq!(ext, "xlsm");
    assert!(backup.has_vba);
}
