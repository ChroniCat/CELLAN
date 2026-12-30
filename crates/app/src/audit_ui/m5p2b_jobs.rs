#![cfg(test)]
use super::*;
thread_local! { static CAPTURES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }
pub(super) fn record() {
    CAPTURES.set(CAPTURES.get() + 1);
}
#[test]
fn m5p2b_738_clean_copy_reads_existing_bytes_off_the_dispatch_thread() {
    let env = crate::test_env::TestEnv::new("m5p2b_bound_clean");
    let target = env.path("existing.xlsx");
    let contents = vec![73; 1024 * 1024];
    std::fs::write(&target, &contents).unwrap();
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    let (tx, _delivery) = std::sync::mpsc::channel();
    CAPTURES.set(0);
    COPY_TEST_DELIVERY.set(Some(tx));
    app.export_clean_copy_to_path(target.clone(), false);
    COPY_TEST_DELIVERY.set(None);
    assert!(app.app.outputs.is_busy());
    assert_eq!(CAPTURES.get(), 0, "read existing destination synchronously");
    assert_eq!(std::fs::read(&target).unwrap(), contents);
}

#[test]
fn m5p2b_738_same_size_change_and_stale_document_never_receive_the_copy() {
    let env = crate::test_env::TestEnv::new("m5p2b_stale_copy");
    let dest = env.path("selected.xlsx");
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    for stale in [false, true] {
        std::fs::write(&dest, b"before").unwrap();
        let (tx, _delivery) = std::sync::mpsc::channel();
        COPY_TEST_DELIVERY.set(Some(tx));
        app.export_clean_copy_to_path(dest.clone(), false);
        COPY_TEST_DELIVERY.set(None);
        assert!(app.app.outputs.is_busy());
        if stale {
            app.doc_gen = app.doc_gen.wrapping_add(1);
            while app.app.outputs.is_busy() {
                assert!(std::time::Instant::now() < deadline);
                app.poll_clean_targets();
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            assert!(app.status.contains("工作簿已切换或更改"), "{}", app.status);
            assert_eq!(std::fs::read(&dest).unwrap(), b"before");
        } else {
            let target = loop {
                assert!(std::time::Instant::now() < deadline);
                if let Some((uid, result)) = app.app.outputs.take_clean_target() {
                    assert_eq!(uid, app.doc_uid);
                    break result.unwrap().1;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            };
            assert!(!target.is_deferred() && target.expected_digest().is_some());
            std::fs::write(&dest, b"edited").unwrap();
            app.export_checked_copy(dest.clone(), false, Some(target));
            assert!(!app.dialogs.review.audit_archive_msg.as_ref().unwrap().0);
            assert_eq!(std::fs::read(&dest).unwrap(), b"edited");
        }
    }
}

#[test]
fn m5p2b_738_export_rejected_after_target_check_keeps_the_window_open() {
    let env = crate::test_env::TestEnv::new("m5p2b_pending_exit");
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    let dest = env.path("selected.xlsx");
    std::fs::write(&dest, b"original").unwrap();
    let (tx, _delivery) = std::sync::mpsc::channel();
    COPY_TEST_DELIVERY.set(Some(tx));
    app.export_clean_copy_to_path(dest.clone(), false);
    COPY_TEST_DELIVERY.set(None);
    assert!(app.app.outputs.is_busy());
    app.workspace.save_all_before_exit = true;
    app.tasks.open_path = Some(dest.clone());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while app.app.outputs.is_busy() {
        assert!(std::time::Instant::now() < deadline);
        app.poll_clean_targets();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(!app.dialogs.review.audit_archive_msg.as_ref().unwrap().0);
    assert!(
        !app.workspace.save_all_before_exit,
        "export rejection lost its terminal error"
    );
    assert_eq!(std::fs::read(&dest).unwrap(), b"original");
}
