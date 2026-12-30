#![cfg(test)]

use super::*;
#[test]
fn failed_first_backup_does_not_starve_another_dirty_tab() {
    use std::time::{Duration, Instant};
    let _env = crate::test_env::TestEnv::new("qv-recovery-stagger");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.app.prefs.autorecover = true;
    app.app.prefs.autorecover_secs = 10;
    app.workspace.has_open_workbook = true;
    let mut docs = Vec::new();
    for i in 0..2 {
        if i > 0 {
            app.open_in_new_tab(std::path::PathBuf::new());
        }
        app.wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(11. + i as f64),
                formula: None,
            },
        );
        app.wb.dirty = true;
        app.doc_gen += 1;
        app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(180 - i * 30));
        app.tasks.autosave_dirty_since = app.tasks.last_edit;
        docs.push(recovery::build_entry(app.doc_uid, "qv", None, false));
    }
    let fail = docs[0].meta_path().with_extension("meta.tmp");
    std::fs::create_dir_all(&fail).unwrap();
    for pass in 1..=6 {
        if pass >= 3 {
            app.doc_gen += 1;
            app.wb.dirty = true;
        }
        if pass == 5 {
            std::fs::remove_dir(&fail).unwrap();
        }
        app.app.recovery_last_tick = Instant::now() - Duration::from_secs(100);
        app.tick_recovery(&ctx);
        let chosen = docs
            .iter()
            .position(|e| app.app.recovery_inflight_gen.contains_key(&e.doc_uid));
        let end = Instant::now() + Duration::from_secs(30);
        while !app.app.recovery_inflight_gen.is_empty() {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(3));
            app.tick_recovery(&ctx);
        }
        let valid = docs
            .iter()
            .map(|e| e.meta_path().is_file() && e.snapshot_path().is_file())
            .collect::<Vec<_>>();

        if pass == 1 {
            assert_eq!(chosen, Some(0));
        }
        if (2..5).contains(&pass) {
            assert_eq!(valid, [false, true]);
            assert!(!app.app.recovery_saved_gen.contains_key(&docs[0].doc_uid));
        }
        if pass == 6 {
            assert_eq!(valid, [true, true]);
        }
    }
}
