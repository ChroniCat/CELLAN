#![cfg(test)]

use super::*;
use crate::test_env::TestEnv;
use sheetcore::{Cell, Value};
fn source(file: &Path, value: f64) {
    let mut w = crate::document_tests::book(value);
    w.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(value * 2.),
            formula: Some("=A1*2".into()),
        },
    );
    sheetcore::xls_write::write(file, &w).unwrap();
}
fn check_copy(path: &Path, value: f64) {
    assert!(std::fs::read(path).unwrap().starts_with(b"PK"));
    let w = sheetcore::xlsx::load(path).unwrap();
    assert_eq!(w.sheets[0].value(0, 0), Value::Number(value));
    assert!(w.sheets[0].get(0, 1).unwrap().formula.is_some());
    assert_eq!(w.sheets[0].value(0, 1), Value::Number(value * 2.));
}
#[test]
fn xls_copy_never_replaces_the_source_or_a_neighbor() {
    let env = TestEnv::new("convert-recent");
    let path = env.path("报表.2026.XLS");
    source(&path, 12.);
    let old = std::fs::read(&path).unwrap();
    let other = path.with_extension("xlsx");
    std::fs::write(&other, b"neighbor").unwrap();
    let copy = convert_xls(&path, None).unwrap();
    assert_eq!(copy, env.path("报表.2026 (2).xlsx"));
    check_copy(&copy, 12.);
    env.retain_xlsx("o-convert-recent", &copy);
    assert_eq!(std::fs::read(&path).unwrap(), old);
    assert_eq!(std::fs::read(&other).unwrap(), b"neighbor");
    assert!(convert_xls(&copy, None).is_err());
}
#[test]
fn converted_template_is_listed_separately_and_replaced_sources_are_refused() {
    let env = TestEnv::new("convert-template");
    let dir = env.path("personal");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("账单.xls");
    source(&path, 3.);
    let old = list(&dir).pop().unwrap().version.unwrap();
    std::fs::rename(&path, env.path("removed.xls")).unwrap();
    source(&path, 4.);
    assert!(convert_xls(&path, Some(&old)).is_err());
    assert_eq!(list(&dir).len(), 1);
    let original = std::fs::read(&path).unwrap();
    let fresh = list(&dir).pop().unwrap().version.unwrap();
    let copy = convert_xls(&path, Some(&fresh)).unwrap();
    check_copy(&copy, 4.);
    env.retain_xlsx("o-convert-template", &copy);
    let rows = list(&dir);
    assert_eq!(rows.len(), 2);
    assert!(!same_name(&rows[0].name, &rows[1].name));
    assert!(
        rows.iter()
            .any(|v| v.file.ends_with(".xlsx") && v.preview.is_some())
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
}
#[test]
fn unreadable_or_macro_sources_cannot_silently_create_xlsx() {
    let env = TestEnv::new("convert-refused");
    let path = env.path("bad.xls");
    std::fs::write(&path, b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1").unwrap();
    assert!(convert_xls(&path, None).is_err());
    assert!(!path.with_extension("xlsx").exists());
    use std::io::Write;
    let legacy = env.path("macro.xls");
    source(&legacy, 17.);
    {
        let mut cf = cfb::open_rw(&legacy).unwrap();
        cf.create_storage_all("/_VBA_PROJECT_CUR/VBA").unwrap();
        cf.create_stream("/_VBA_PROJECT_CUR/VBA/dir")
            .unwrap()
            .write_all(b"placeholder")
            .unwrap();
        cf.flush().unwrap();
    }
    let bytes = std::fs::read(&legacy).unwrap();
    assert!(sheetcore::xlsx::load_diag(&legacy).unwrap().0.has_vba);
    assert!(convert_xls(&legacy, None).is_err());
    assert_eq!(std::fs::read(&legacy).unwrap(), bytes);
    assert!(!legacy.with_extension("xlsx").exists());
}
