#![cfg(test)]

use super::*;
#[test]
fn distinct_existing_unicode_names_keep_separate_identity() {
    let env = crate::test_env::TestEnv::new("distinct-unicode");
    let a = env.path("Caf\u{00e9}.xlsx");
    let b = env.path("Cafe\u{0301}.xlsx");
    for (p, v) in [(&a, 101.), (&b, 202.)] {
        sheetcore::xlsx::save_atomic(p, &crate::document_tests::book(v)).unwrap();
    }
    assert_ne!(
        std::fs::canonicalize(&a).unwrap(),
        std::fs::canonicalize(&b).unwrap()
    );
    for (p, q) in [(&a, &b), (&b, &a)] {
        let mut app = crate::document_tests::app();
        app.doc.collab.auto_share = false;
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.wb = sheetcore::xlsx::load(p).unwrap();
        assert!(!crate::doc_io::open::focus_existing_tab_by_path(
            &mut *app, q
        ));
        let lock = Mutex::new(InstanceState {
            open_files: vec![p.clone()],
            accept_new_tab: false,
            wake_ctx: None,
        });
        assert!(accept_forward(&lock, p).0);
        assert!(!accept_forward(&lock, q).0);
        assert!(!same_file_path(p, q));
    }
}
