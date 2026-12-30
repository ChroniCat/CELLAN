#![cfg(test)]

use super::*;
use crate::recovery;

fn qvbc_active<'a>(
    uid: u64,
    p: Option<PathBuf>,
    prefs: &'a UiPrefs,
    drafts: &'a [recovery::RecoveryEntry],
) -> ActiveDocContext<'a> {
    ActiveDocContext {
        has_active_doc: p.is_some(),
        version: version(uid),
        title: format!("Book-{uid}"),
        path: p,
        is_collab: false,
        is_busy: false,
        is_signed: false,
        requires_modify_password: false,
        is_encrypted: false,
        lacks_local_open_password: false,
        crash_orphans: drafts,
        prefs,
    }
}
fn qvbc_orphan(uid: u64) -> recovery::RecoveryEntry {
    let mut e = recovery::build_entry(uid, &format!("draft-{uid}"), None, false);
    e.pid = 0;
    e.token = recovery::make_token(0, uid);
    recovery::write_recovery_snapshot(&e, &make_sample_book(uid as f64, &e.title)).unwrap();
    e
}
#[test]
fn refresh_rescans_crash_drafts_without_reopening() {
    let _env = TestEnv::new("qvbc-list");
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    let wait = |app: &mut crate::SheetApp| {
        let start = Instant::now();
        while app.app.recovery_scan.is_pending() {
            app.tick_recovery(&ctx);
            std::thread::sleep(Duration::from_millis(3));
            assert!(start.elapsed().as_secs() < 15);
        }
    };
    let frame = |s: &mut BackupCenterState, drafts: &[recovery::RecoveryEntry]| {
        let _ = ctx.run(Default::default(), |ctx| {
            s.show_window(ctx, &qvbc_active(1, None, &prefs, drafts));
        });
        poll_until_idle(s, &ctx, None, None, &prefs);
    };
    wait(&mut app);
    let first = qvbc_orphan(510);
    app.open_backup_center(Some(BackupCenterTab::CrashRecovery));
    wait(&mut app);
    frame(&mut app.app.backup_center, &app.app.recovery_orphans);
    let n = app.app.recovery_orphans.len();
    let second = qvbc_orphan(511);
    let fresh = recovery::scan_orphaned_entries().len();
    let refresh = app.app.backup_center.handle_ui_actions(
        &ctx,
        &qvbc_active(1, None, &prefs, &app.app.recovery_orphans),
        None,
        vec![BackupCenterAction::Refresh],
    );

    app.apply_backup_host_effects(&ctx, refresh);
    wait(&mut app);
    app.tick_recovery(&ctx);
    assert_eq!((n, fresh), (1, 2));
    assert_eq!(app.app.recovery_orphans.len(), 2);
    assert!(first.snapshot_path().exists() && second.snapshot_path().exists());
}

#[test]
fn rename_reports_history_transfer_failures() {
    let env = TestEnv::new("qvbc-rename");
    let ctx = egui::Context::default();
    let mut prefs = UiPrefs::default();
    prefs.backup_on_save = true;
    let root = storage_root().unwrap();
    let v = Vault::open(root.clone()).unwrap();
    for test in ["fail", "normal", "empty"] {
        let a = env.path(&format!("a-{test}.xlsx"));
        let b = env.path(&format!("b-{test}.xlsx"));
        let aid = doc_id_for_path(&a);
        let bid = doc_id_for_path(&b);
        if test != "empty" {
            capture_history(&v, 1, Some(&a), &make_sample_book(10., "First"));
        }
        let mut after = make_sample_book(11., "Last");
        let receipt = sheetcore::xlsx::save_atomic_with_receipt(&a, &after).unwrap();
        receipt.adopt_document(&mut after, &a, true);
        let mut s = BackupCenterState::default();
        s.set_worker_paused_for_test(Some(&ctx), true);
        std::fs::rename(&a, &b).unwrap();
        if test == "fail" {
            let p = root.join("snapshots").join(&bid);
            assert!(!p.exists());
            std::fs::write(&p, b"").unwrap();
        }
        s.on_doc_renamed(Some(&ctx), a.clone(), b.clone());
        let queued = s.pending_job_count_for_test();
        s.set_worker_paused_for_test(Some(&ctx), false);
        let eff = poll_until_idle(&mut s, &ctx, Some(bid.clone()), Some(b.clone()), &prefs);

        assert!(queued > 0);
        if test == "fail" {
            assert_eq!(v.list_snapshots(&aid).unwrap().len(), 1);
            assert!(
                s.last_backup_error
                    .as_deref()
                    .is_some_and(|m| m.contains("备份历史未能完整迁移")
                        || m.contains("transferring the backup history")),
                "{:?}",
                s.last_backup_error
            );
        } else {
            assert!(s.last_backup_error.is_none());
            if test == "normal" {
                assert_eq!(v.list_snapshots(&bid).unwrap().len(), 1);
            }
        }
    }
}

#[test]
fn latest_timeline_entry_precedes_an_older_manual_snapshot() {
    let env = TestEnv::new("qvbc-hist");
    let ctx = egui::Context::default();
    let mut prefs = UiPrefs::default();
    prefs.backup_on_save = false;
    let root = storage_root().unwrap();
    let v = Vault::open(root.clone()).unwrap();
    let a = env.path("A.xlsx");
    let aid = doc_id_for_path(&a);
    let first = make_sample_book(10., "First");
    let second = make_sample_book(20., "Second");
    sheetcore::xlsx::save_atomic(&a, &first).unwrap();
    let m = capture_history(&v, 1, Some(&a), &first);
    std::thread::sleep(Duration::from_millis(1120));
    sheetcore::xlsx::save_atomic(&a, &second).unwrap();
    sheetcore::backup::timeline::capture(&crate::version_history::storage_root().unwrap(), &a)
        .unwrap();
    let mut s = BackupCenterState::default();
    let poll = |s: &mut BackupCenterState| {
        poll_until_idle(s, &ctx, Some(aid.clone()), Some(a.clone()), &prefs)
    };
    s.on_doc_saved_with_options(
        Some(&ctx),
        1,
        Some(a.clone()),
        a.clone(),
        &prefs,
        false,
        None,
        None,
    );
    poll(&mut s);
    s.open_window(Some(BackupCenterTab::CurrentDoc), true, 0);
    let frame = |s: &mut BackupCenterState, uid: u64, path: &PathBuf| {
        let _ = ctx.run(Default::default(), |ctx| {
            s.show_window(ctx, &qvbc_active(uid, Some(path.clone()), &prefs, &[]));
        });
        poll_until_idle(
            s,
            &ctx,
            Some(doc_id_for_path(path)),
            Some(path.clone()),
            &prefs,
        );
    };
    for _ in 0..3 {
        frame(&mut s, 1, &a);
    }

    assert_eq!(s.current_doc_snapshots.len(), 2);
    let latest = &s.current_doc_snapshots[0];
    assert!(latest.is_legacy_clv && latest.created_unix_ms > m.created_unix_ms);
    assert_eq!(
        s.ui_state.selected_snap_key.as_ref(),
        Some(&(aid.clone(), latest.snap_id.clone()))
    );
    let preview = s
        .preview
        .as_ref()
        .and_then(|p| p.rows.first())
        .unwrap();
    assert_eq!(preview[0], "Second");
    assert_eq!(preview[1], "20");
}

#[test]
fn verification_marks_only_snapshots_missing_data_blocks() {
    use sheetcore::backup::vault::{SnapshotManifest, SnapshotPayload};
    let env = TestEnv::new("qvbc-damage");
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();
    let root = storage_root().unwrap();
    let v = Vault::open(root.clone()).unwrap();
    let a = env.path("A.xlsx");
    let aid = doc_id_for_path(&a);
    let good = capture_history(&v, 1, Some(&a), &make_sample_book(10., "one"));
    let broken = capture_history(&v, 1, Some(&a), &make_sample_book(20., "two"));
    let man: SnapshotManifest = serde_json::from_slice(
        &std::fs::read(
            root.join("snapshots")
                .join(&aid)
                .join(format!("{}.snap", broken.snap_id)),
        )
        .unwrap(),
    )
    .unwrap();
    let SnapshotPayload::OoxmlParts { entries } = man.payload else {
        panic!("fixture")
    };
    let chunk = &entries
        .iter()
        .find(|e| e.name == "xl/worksheets/sheet1.xml")
        .unwrap()
        .chunks[0];
    let object = root
        .join("objects")
        .join(&chunk[..2])
        .join(format!("{chunk}.chk"));
    assert!(
        object.is_file()
            && object
                .canonicalize()
                .unwrap()
                .starts_with(root.canonicalize().unwrap())
    );
    std::fs::rename(object, env.path("absent-block")).unwrap();
    let mut s = BackupCenterState::default();
    let active = qvbc_active(1, Some(a.clone()), &prefs, &[]);
    let poll = |s: &mut BackupCenterState| {
        poll_until_idle(s, &ctx, Some(aid.clone()), Some(a.clone()), &prefs)
    };
    let act = |s: &mut BackupCenterState, action| {
        s.handle_ui_actions(&ctx, &active, Some(aid.clone()), vec![action])
    };
    s.open_window(Some(BackupCenterTab::CurrentDoc), true, 0);

    act(&mut s, BackupCenterAction::VerifyAndRebuildCatalog);
    poll(&mut s);
    for _ in 0..2 {
        assert_eq!(s.current_doc_snapshots.len(), 2);
        for (m, bad) in [(&good, false), (&broken, true)] {
            let item = s
                .current_doc_snapshots
                .iter()
                .find(|i| i.snap_id == m.snap_id)
                .unwrap();
            assert_eq!(item.corrupted, bad);
            assert_eq!(v.materialize_to_temp(&aid, &m.snap_id).is_err(), bad);
        }
        act(&mut s, BackupCenterAction::Refresh);
        poll(&mut s);
    }
}
