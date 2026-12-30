#![cfg(test)]

use super::*;
#[test]
fn adding_an_old_workbook_keeps_the_original_and_the_new_template() {
    let env = crate::test_env::TestEnv::new("old-template");
    let src = env.path("ledger.xlsx");
    let dst = env.path("personal");
    sheetcore::xlsx::save_atomic(&src, &crate::document_tests::book(27.)).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86400);
    std::fs::File::options()
        .write(true)
        .open(&src)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let bytes = std::fs::read(&src).unwrap();
    assert_eq!(add_file(&dst, &src).unwrap(), "ledger");
    assert_eq!(list(&dst).len(), 1);
    assert_eq!(std::fs::read(dst.join("ledger.xlsx")).unwrap(), bytes);
    assert_eq!(std::fs::read(&src).unwrap(), bytes);
    assert!(src.metadata().unwrap().modified().unwrap() <= old);
}
