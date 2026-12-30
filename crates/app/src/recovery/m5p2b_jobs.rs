#![cfg(test)]
use super::*;
thread_local! { static SCANS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }
pub(super) fn record() {
    SCANS.set(SCANS.get() + 1);
}
#[test]
fn m5p2b_774_large_draft_clear_avoids_dispatch_thread_directory_work() {
    let _env = crate::test_env::TestEnv::new("m5p2b_clear_drafts");
    let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    let wb = Workbook::new_blank();
    let mut drafts = Vec::new();
    for uid in 1..=34 {
        let mut e = build_entry(uid, "draft", None, false);
        e.pid = 0;
        e.token = make_token(0, uid);
        write_recovery_snapshot(&e, &wb).unwrap();
        drafts.push(e);
    }
    let unapproved = drafts.pop().unwrap();
    app.app.recovery_orphans = drafts;
    SCANS.set(0);
    app.delete_orphan_drafts(None);
    assert_eq!(
        SCANS.get(),
        0,
        "bulk clearing still blocks the caller on directory I/O"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while app.app.recovery_scan.clearing.is_some() {
        assert!(std::time::Instant::now() < deadline);
        app.tick_recovery(&eframe::egui::Context::default());
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
    assert!(app.app.recovery_orphans.is_empty());
    assert_eq!(
        std::fs::read_dir(recovery_dir())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".meta"))
            .count(),
        1
    );
    assert!(unapproved.meta_path().is_file());
}
