//! CELLAN 本地备份中心端到端行为与 UI 契约测试（全部严格通过 `TestEnv` 隔离目录运行）。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Rect, Vec2};
use sheetcore::backup::vault::{BackupTrigger, Vault, doc_id_for_path, doc_id_for_untitled};
use sheetcore::{Cell, Value, Workbook};

use super::types::{
    BackupCenterAction, BackupCenterTab, BackupCenterUiState, BackupCenterView,
    BackupDocFilter, BackupDocItem, BackupSettingsView, BackupSnapshotItem, CrashDraftItem,
    SnapshotTriggerKind, VaultUsageView,
};
use super::{
    ActiveDocContext, BackupCenterState, BackupHostEffect, RestoreVersion, TimedBackupCandidate,
    storage_root, ui,
};
use crate::recovery;
use crate::test_env::TestEnv;
use crate::theme;
use crate::ui_prefs::UiPrefs;

fn version(doc_uid: u64) -> RestoreVersion {
    RestoreVersion { doc_uid, wb_epoch: 1, doc_gen: 0 }
}

/// 每份测试历史都归属于被恢复的工作簿，包括仅用于验证拒写的快照。
fn capture_history(
    vault: &Vault,
    draft_id: u128,
    path: Option<&std::path::Path>,
    book: &Workbook,
) -> sheetcore::backup::vault::SnapshotMeta {
    vault.capture_workbook(
        book,
        sheetcore::backup::vault::CaptureWorkbookRequest {
            doc_key: super::doc_key_and_id(draft_id, path).0,
            title: "测试版本".into(),
            original_path: path.map(std::path::Path::to_path_buf),
            ext: Some("xlsx".into()),
            trigger: BackupTrigger::Manual,
            note: String::new(),
        },
    ).unwrap().meta().clone()
}

#[cfg(test)]
fn poll_until_idle(
    state: &mut BackupCenterState,
    ctx: &egui::Context,
    active_doc_id: Option<String>,
    active_path: Option<PathBuf>,
    prefs: &UiPrefs,
) -> Vec<BackupHostEffect> {
    let mut all = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let batch = state.poll_worker(Some(ctx), active_doc_id.clone(), active_path.clone(), prefs);
        for effect in batch {
            if let BackupHostEffect::CheckRestoreWrite { path, approve, .. } = effect {
                assert_eq!(Some(&path), active_path.as_ref());
                assert_eq!(Some(doc_id_for_path(&path)), active_doc_id);
                approve.send(()).unwrap();
            } else {
                all.push(effect);
            }
        }
        if !state.is_busy() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "backup center background worker did not become idle in time"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    all
}

#[cfg(test)]
fn make_sample_book(num: f64, note_text: &str) -> Workbook {
    let mut book = Workbook::new_blank();
    book.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text(note_text.into()),
            formula: None,
        },
    );
    book.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(num),
            formula: None,
        },
    );
    book
}

#[test]
fn backup_center_timed_incremental_and_idle_skip_for_saved_and_untitled() {
    let env = TestEnv::new("bc-timed-idle-skip");
    let ctx = egui::Context::default();
    let mut prefs = UiPrefs::default();
    prefs.backup_enabled = true;
    prefs.backup_interval_secs = 60;

    let saved_path = env.path("report.xlsx");
    let mut saved_book = make_sample_book(100.0, "一月报表");
    sheetcore::xlsx::save(&saved_path, &saved_book).unwrap();
    saved_book.path = Some(saved_path.clone());

    let mut untitled_book = make_sample_book(200.0, "临时草稿");
    let mut state = BackupCenterState::default();
    state.rewind_timed_tick_for_test(Duration::from_secs(120));

    let cands = vec![
        TimedBackupCandidate {
            doc_uid: 11,
            title: "report.xlsx".into(),
            wb: &saved_book,
            opening_or_saving: false,
        },
        TimedBackupCandidate {
            doc_uid: 12,
            title: "未命名工作簿".into(),
            wb: &untitled_book,
            opening_or_saving: false,
        },
    ];
    state.tick_timed_backups(&ctx, &prefs, true, false, false, &cands);
    assert!(state.is_busy(), "first timed tick must enqueue both workbooks");
    let _ = poll_until_idle(&mut state, &ctx, None, None, &prefs);

    let root = storage_root().expect("TestEnv must expose isolated backup root");
    let vault = Vault::open(root.clone()).unwrap();
    let saved_id = doc_id_for_path(&saved_path);
    let untitled_id = state.doc_key_and_id(12, None).1;
    assert_eq!(vault.list_snapshots(&saved_id).unwrap().len(), 1);
    assert_eq!(vault.list_snapshots(&untitled_id).unwrap().len(), 1);

    // Idle-skip: unchanged fingerprints must enqueue zero jobs even after interval elapses.
    state.rewind_timed_tick_for_test(Duration::from_secs(120));
    state.tick_timed_backups(&ctx, &prefs, true, false, false, &cands);
    assert!(
        !state.is_busy(),
        "unchanged workbooks must be idle-skipped without spawning backup work"
    );

    // Mutate only the untitled workbook -> second timed tick captures only the modified doc.
    untitled_book.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Number(350.0),
            formula: None,
        },
    );
    let cands2 = vec![
        TimedBackupCandidate {
            doc_uid: 11,
            title: "report.xlsx".into(),
            wb: &saved_book,
            opening_or_saving: false,
        },
        TimedBackupCandidate {
            doc_uid: 12,
            title: "未命名工作簿".into(),
            wb: &untitled_book,
            opening_or_saving: false,
        },
    ];
    state.rewind_timed_tick_for_test(Duration::from_secs(120));
    state.tick_timed_backups(&ctx, &prefs, true, false, false, &cands2);
    assert!(state.is_busy());
    let _ = poll_until_idle(&mut state, &ctx, None, None, &prefs);

    assert_eq!(vault.list_snapshots(&saved_id).unwrap().len(), 1);
    assert_eq!(vault.list_snapshots(&untitled_id).unwrap().len(), 2);
}

#[test]
fn backup_center_save_capture_and_untitled_rekey_lineage() {
    let env = TestEnv::new("bc-save-rekey");
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();

    let mut book = make_sample_book(88.0, "草稿版本一");
    let mut state = BackupCenterState::default();
    assert!(state.trigger_manual_backup(
        Some(&ctx),
        77,
        "未命名.xlsx".into(),
        &book,
        "首次手动备份".into(),
        &prefs,
    ));
    let _ = poll_until_idle(&mut state, &ctx, None, None, &prefs);

    // Now edit and save the untitled workbook to a concrete path for the first time.
    book.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(188.0),
            formula: None,
        },
    );
    let saved_path = env.path("ledger.xlsx");
    sheetcore::xlsx::save(&saved_path, &book).unwrap();

    state.on_doc_saved(Some(&ctx), 77, None, saved_path.clone(), &prefs);
    let _ = poll_until_idle(&mut state, &ctx, None, None, &prefs);

    let vault = Vault::open(storage_root().unwrap()).unwrap();
    let old_id = state.doc_key_and_id(77, None).1;
    let new_id = doc_id_for_path(&saved_path);
    assert!(
        vault.list_snapshots(&old_id).unwrap().is_empty(),
        "untitled lineage must migrate away from old untitled doc_id"
    );
    let snaps = vault.list_snapshots(&new_id).unwrap();
    assert_eq!(
        snaps.len(),
        2,
        "saved doc must inherit untitled manual snapshot plus PostSave snapshot"
    );
    assert!(snaps.iter().any(|s| s.trigger == BackupTrigger::Manual));
    assert!(snaps.iter().any(|s| s.trigger == BackupTrigger::PostSave));
}

#[test]
fn untitled_history_isolated_when_another_instance_reuses_the_uid() {
    let env = TestEnv::new("backup-untitled-same-uid");
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();
    let uid = 77;
    let mut first = BackupCenterState::default();
    let first_id = first.doc_key_and_id(uid, None).1;
    assert!(first.trigger_manual_backup(
        Some(&ctx), uid, "A".into(), &make_sample_book(88., "A"), "A".into(), &prefs,
    ));
    poll_until_idle(&mut first, &ctx, None, None, &prefs);
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    let old = vault.list_snapshots(&first_id).unwrap().pop().unwrap();
    let mut second = BackupCenterState::default();
    let second_id = second.doc_key_and_id(uid, None).1;
    assert_ne!(first_id, second_id);
    assert_ne!(second_id, doc_id_for_untitled("77"));
    assert!(!second.dispatch_restore_to_current(
        Some(&ctx), version(uid), "B".into(), &make_sample_book(188., "B"),
        first_id.clone(), old.snap_id.clone(), None,
    ));
    drop(first);
    let path = env.path("B.xlsx");
    sheetcore::xlsx::save(&path, &make_sample_book(188., "B")).unwrap();
    second.on_doc_saved(Some(&ctx), uid, None, path.clone(), &prefs);
    poll_until_idle(&mut second, &ctx, None, None, &prefs);
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    for (id, expected) in [(first_id, 88.), (doc_id_for_path(&path), 188.)] {
        let versions = vault.list_snapshots(&id).unwrap();
        assert_eq!(versions.len(), 1);
        let snapshot = vault.materialize_to_temp(&id, &versions[0].snap_id).unwrap();
        assert_eq!(sheetcore::xlsx::load(snapshot.path()).unwrap().sheet(0).value(0, 1),
            Value::Number(expected));
    }
}

#[test]
fn untitled_history_follows_the_recovered_draft_through_first_save() {
    let env = TestEnv::new("backup-untitled-crash");
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();
    let uid = 78;
    let mut first = BackupCenterState::default();
    let first_id = first.doc_key_and_id(uid, None).1;
    assert!(first.trigger_manual_backup(
        Some(&ctx), uid, "A".into(), &make_sample_book(88., "A"), "A".into(), &prefs,
    ));
    poll_until_idle(&mut first, &ctx, None, None, &prefs);
    let mut entry = recovery::build_entry(uid, "A", None, false);
    entry.pid = 0;
    entry.token = recovery::make_token(0, uid);
    entry.backup_draft_id = Some(first.draft_id(uid));
    recovery::write_recovery_snapshot(&entry, &make_sample_book(188., "A")).unwrap();
    drop(first);
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    app.app.recovery_orphans = recovery::scan_orphaned_entries();
    let source = app.app.recovery_orphans.iter().find(|e| e.token == entry.token).unwrap();
    assert_eq!(source.backup_draft_id, entry.backup_draft_id);
    app.app.recovery_open = Some(recovery::PendingRestore::start(source.clone(), None, ctx.clone()).unwrap());
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.app.recovery_open.is_some() {
        app.tick_recovery(&ctx);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(188.));
    assert_eq!(app.app.backup_center.doc_key_and_id(app.doc_uid, None).1, first_id);
    let path = env.path("recovered.xlsx");
    sheetcore::xlsx::save(&path, &app.wb).unwrap();
    app.app.backup_center.on_doc_saved(Some(&ctx), app.doc_uid, None, path.clone(), &prefs);
    poll_until_idle(&mut app.app.backup_center, &ctx, None, None, &prefs);
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    assert!(vault.list_snapshots(&first_id).unwrap().is_empty());
    let saved = vault.list_snapshots(&doc_id_for_path(&path)).unwrap();
    assert_eq!(saved.len(), 2);
    assert!(saved.iter().any(|s| s.trigger == BackupTrigger::Manual));
    assert!(saved.iter().any(|s| s.trigger == BackupTrigger::PostSave));
}

#[test]
fn backup_center_manual_backup_preview_formatted_display_and_export_roundtrip() {
    let env = TestEnv::new("bc-preview-export");
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();

    let mut book = Workbook::new_blank();
    let date_sid = book.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    let money_sid = book.styles.intern(sheetcore::style::CellStyle {
        format: "#,##0.00".into(),
        ..Default::default()
    });
    book.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(45658.0),
            formula: None,
        },
    );
    book.sheets[0].set_style(0, 0, date_sid);
    book.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(1234.5),
            formula: None,
        },
    );
    book.sheets[0].set_style(0, 1, money_sid);

    let path = env.path("finance.xlsx");
    sheetcore::xlsx::save(&path, &book).unwrap();
    book.path = Some(path.clone());

    let mut state = BackupCenterState::default();
    assert!(state.trigger_manual_backup(
        Some(&ctx),
        21,
        "finance.xlsx".into(),
        &book,
        "月结定稿".into(),
        &prefs,
    ));
    let _ = poll_until_idle(&mut state, &ctx, None, None, &prefs);

    let doc_id = doc_id_for_path(&path);
    state.open_window(Some(BackupCenterTab::CurrentDoc), true, 0);
    state.trigger_refresh(Some(&ctx), Some(doc_id.clone()), Some(path.clone()), &prefs);
    let _ = poll_until_idle(&mut state, &ctx, Some(doc_id.clone()), Some(path.clone()), &prefs);

    let vault = Vault::open(storage_root().unwrap()).unwrap();
    let snap = vault.list_snapshots(&doc_id).unwrap().pop().unwrap();
    assert_eq!(snap.note, "月结定稿");

    // Preview must use format_cell_display (never raw serial 45658).
    let preview = vault
        .preview_snapshot(&doc_id, &snap.snap_id, None, 6, 5)
        .unwrap();
    let first_row = &preview.sheets[0].rows[0];
    assert_eq!(first_row[0], "2025-01-01");
    assert_eq!(first_row[1], "1,234.50");

    // Export snapshot to a brand-new .xlsx file and verify exact roundtrip.
    let export_dest = env.path("finance-copy.xlsx");
    assert!(state.dispatch_export_snapshot(
        Some(&ctx),
        doc_id.clone(),
        snap.snap_id.clone(),
        false,
        export_dest.clone(),
    ));
    let _ = poll_until_idle(&mut state, &ctx, Some(doc_id), Some(path), &prefs);
    assert!(export_dest.is_file());
    let reopened = sheetcore::xlsx::load(&export_dest).unwrap();
    assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(45658.0));
    assert_eq!(reopened.sheets[0].value(0, 1), Value::Number(1234.5));
}

#[test]
fn backup_center_restore_creates_prerestore_safety_snapshot_before_replacing() {
    let env = TestEnv::new("bc-prerestore-safety");
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();

    let path = env.path("statement.xlsx");
    let mut v1 = make_sample_book(100.0, "第一版");
    sheetcore::xlsx::save(&path, &v1).unwrap();
    v1.path = Some(path.clone());

    let mut state = BackupCenterState::default();
    assert!(state.trigger_manual_backup(
        Some(&ctx),
        31,
        "statement.xlsx".into(),
        &v1,
        "V1 基线".into(),
        &prefs,
    ));
    let _ = poll_until_idle(&mut state, &ctx, None, None, &prefs);

    let doc_id = doc_id_for_path(&path);
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    let snap_v1 = vault.list_snapshots(&doc_id).unwrap()[0].snap_id.clone();

    // Advance file and live workbook to v2.
    let mut v2 = make_sample_book(999.0, "第二版改动");
    sheetcore::xlsx::save(&path, &v2).unwrap();
    v2.path = Some(path.clone());

    // Restore v1 onto current saved doc: must capture PreRestore of v2 first, then replace disk file with v1.
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(31),
        "statement.xlsx".into(),
        &v2,
        doc_id.clone(),
        snap_v1,
        None,
    ));
    let effects = poll_until_idle(&mut state, &ctx, Some(doc_id.clone()), Some(path.clone()), &prefs);
    let pre_snap_id = effects
        .into_iter()
        .find_map(|e| match e {
            BackupHostEffect::RestoreReloadOnDisk {
                version,
                path: reloaded,
                pre_restore_snap_id,
                password,
            } => {
                assert_eq!(version.doc_uid, 31);
                assert_eq!(reloaded, path);
                assert!(password.is_none());
                Some(pre_restore_snap_id)
            }
            _ => None,
        })
        .expect("saved document restore must emit RestoreReloadOnDisk");

    // Disk file is now restored to v1 (100.0).
    let restored_disk = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(restored_disk.sheets[0].value(0, 1), Value::Number(100.0));

    // PreRestore safety snapshot preserves v2 (999.0).
    let pre_meta = vault.get_snapshot_meta(&doc_id, &pre_snap_id).unwrap();
    assert_eq!(pre_meta.trigger, BackupTrigger::PreRestore);
    let pre_mat = vault.materialize_to_temp(&doc_id, &pre_snap_id).unwrap();
    let pre_loaded = sheetcore::xlsx::load(pre_mat.path()).unwrap();
    assert_eq!(pre_loaded.sheets[0].value(0, 1), Value::Number(999.0));
}

#[test]
fn backup_center_pin_protection_retention_cleanup_and_catalog_rebuild() {
    let env = TestEnv::new("bc-pin-retention");
    let ctx = egui::Context::default();
    let mut prefs = UiPrefs::default();
    prefs.backup_max_versions = 50;

    let path = env.path("journal.xlsx");
    let mut state = BackupCenterState::default();
    let doc_id = doc_id_for_path(&path);

    for i in 1..=5 {
        let mut book = make_sample_book(i as f64 * 10.0, &format!("版本 {i}"));
        sheetcore::xlsx::save(&path, &book).unwrap();
        book.path = Some(path.clone());
        assert!(state.trigger_manual_backup(
            Some(&ctx),
            41,
            "journal.xlsx".into(),
            &book,
            format!("批次 {i}"),
            &prefs,
        ));
        let _ = poll_until_idle(&mut state, &ctx, None, None, &prefs);
        std::thread::sleep(Duration::from_millis(5));
    }

    let vault = Vault::open(storage_root().unwrap()).unwrap();
    let snaps_before = vault.list_snapshots(&doc_id).unwrap();
    assert_eq!(snaps_before.len(), 5);
    let oldest_id = snaps_before.last().unwrap().snap_id.clone();

    // Pin the oldest snapshot and enforce retention down to 2 unpinned versions.
    vault.set_pinned(&doc_id, &oldest_id, true).unwrap();
    let pol = sheetcore::backup::vault::RetentionPolicy {
        max_versions_per_doc: 2,
        max_age_days: 30,
        max_total_bytes: 512 * 1024 * 1024,
    };
    let report = vault.enforce_retention(&pol).unwrap();
    assert!(report.deleted_snapshots >= 2);

    let snaps_after = vault.list_snapshots(&doc_id).unwrap();
    assert!(
        snaps_after.iter().any(|s| s.snap_id == oldest_id && s.pinned),
        "pinned snapshot must survive retention cleanup"
    );

    // Rebuild catalog and verify every remaining snapshot passes integrity check.
    let stats = vault.rebuild_catalog().unwrap();
    assert_eq!(stats.snapshot_count, snaps_after.len());
    for snap in &snaps_after {
        assert!(vault.verify_snapshot(&doc_id, &snap.snap_id).unwrap().ok);
    }
}

#[test]
fn backup_center_crash_recovery_orphan_detection_and_export() {
    let env = TestEnv::new("bc-crash-orphan");
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();

    let draft_book = make_sample_book(456.78, "断电前数据");
    let mut entry = recovery::build_entry(901, "未保存台账", None, false);
    entry.pid = 0;
    entry.token = recovery::make_token(0, 901);
    recovery::write_recovery_snapshot(&entry, &draft_book).unwrap();

    let orphans = recovery::scan_orphaned_entries();
    assert_eq!(orphans.len(), 1);
    assert_eq!(orphans[0].token, entry.token);

    let mut state = BackupCenterState::default();
    let export_dest = env.path("recovered-copy.xlsx");
    assert!(state.dispatch_export_crash_draft(Some(&ctx), &orphans[0], export_dest.clone()));
    let _ = poll_until_idle(&mut state, &ctx, None, None, &prefs);

    assert!(export_dest.is_file());
    let loaded = sheetcore::xlsx::load(&export_dest).unwrap();
    assert_eq!(loaded.sheets[0].value(0, 1), Value::Number(456.78));
    recovery::remove_entry(&entry);
}

#[test]
fn clear_all_rechecks_the_draft_list_between_pointer_down_and_release() {
    use crate::SheetApp;
    use egui::{Event, Pos2};
    let env = TestEnv::new("bc-clear-all-confirm");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    crate::install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.app.autosave = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;
    let draft = |uid| {
        let mut entry = recovery::build_entry(uid, "同名草稿", None, false);
        entry.pid = 0;
        entry.token = recovery::make_token(0, uid);
        assert!(entry.snapshot_path().starts_with(env.profile()));
        recovery::write_recovery_snapshot(&entry, &make_sample_book(uid as f64, "草稿")).unwrap();
        entry
    };
    let wait_scan = |app: &mut SheetApp| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while app.app.recovery_scan.is_pending() {
            app.tick_recovery(&ctx);
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    let draw = |app: &mut SheetApp, events| ctx.run(egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440., 900.))),
        events, ..Default::default()
    }, |ctx| app.draw_backup_center(ctx));
    let pointer = |app: &mut SheetApp, pos, pressed| {
        let _ = draw(app, vec![Event::PointerMoved(pos), Event::PointerButton {
            pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
        }]);
    };
    let press = |app: &mut SheetApp, text: &str| {
        for _ in 0..6 { let _ = draw(app, vec![]); }
        let out = draw(app, vec![]);
        let pos = out.platform_output.accesskit_update.unwrap().nodes.iter()
            .find_map(|(_, n)| (n.label() == Some(text)).then(|| n.bounds()).flatten())
            .map(|b| egui::pos2((b.x0 + b.x1) as f32 / 2., (b.y0 + b.y1) as f32 / 2.))
            .unwrap_or_else(|| panic!("找不到恢复草稿按钮 {text}"));
        let _ = draw(app, vec![Event::PointerMoved(pos)]);
        pointer(app, pos, true);
        pos
    };
    wait_scan(&mut app);
    for mode in ["swap", "plus", "cancel", "same"] {
        let first = draft(97101);
        app.open_backup_center(Some(BackupCenterTab::CrashRecovery));
        wait_scan(&mut app);
        assert_eq!(app.app.recovery_orphans.len(), 1);
        assert_eq!(app.app.recovery_orphans[0].token, first.token);
        app.app.backup_center.close_window();
        if mode == "swap" {
            recovery::remove_entry(&first);
        }
        let second = matches!(mode, "swap" | "plus").then(|| draft(97102));
        // 再次打开，暂缓采纳回执，直至确认按钮已按下。
        app.open_backup_center(Some(BackupCenterTab::CrashRecovery));
        let button = press(&mut app, "清空全部草稿");
        pointer(&mut app, button, false);
        let approved = app.app.backup_center.ui_state.confirm_clear_all_crash.requested().unwrap().clone();
        assert_eq!(approved.len(), 1);
        assert_eq!(approved[0].token, first.token);
        let button = press(&mut app, if mode == "cancel" { "取消" } else { "确认清空全部" });
        wait_scan(&mut app);
        let scanned = app.app.recovery_orphans.clone();
        if let Some(second) = &second {
            assert!(scanned.iter().any(|e| e.token == second.token));
            assert_eq!(scanned.len(), if mode == "swap" { 1 } else { 2 });
        }
        pointer(&mut app, button, false);
        assert!(app.app.backup_center.ui_state.confirm_clear_all_crash.requested().is_none());
        if mode == "same" {
            assert!(app.app.recovery_orphans.is_empty());
            assert!(!first.snapshot_path().exists());
        } else {
            if second.is_some() {
                app.apply_backup_host_effects(&ctx, vec![BackupHostEffect::ClearAllCrashDrafts(approved)]);
            }
            assert_eq!(app.app.recovery_orphans, scanned, "{mode}");
            assert!(scanned.iter().all(|e| e.snapshot_path().is_file()));
        }
        app.app.backup_center.close_window();
        for entry in scanned {
            recovery::remove_entry(&entry);
        }
    }
}

#[test]
fn backup_center_headless_ui_four_tabs_search_settings_and_collab_guard() {
    let _env = TestEnv::new("bc-ui-tabs");
    let orig_theme = theme::current_theme();

    fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
        for s in shapes {
            match s {
                egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                _ => {}
            }
        }
    }

    let snap = BackupSnapshotItem {
        doc_id: "doc-1".into(),
        snap_id: "snap-1".into(),
        title: "年度预算表.xlsx".into(),
        ext: "xlsx".into(),
        trigger: SnapshotTriggerKind::TimedIncremental,
        created_unix_ms: 1_735_689_600_000,
        time_label: "2025-01-01 08:00:00".into(),
        pinned: true,
        note: "定稿基线".into(),
        logical_bytes: 512 * 1024,
        added_bytes: 24 * 1024,
        sheet_count: 2,
        sheet_names: vec!["总表".into(), "明细".into()],
        ..Default::default()
    };
    let doc = BackupDocItem {
        doc_id: "doc-1".into(),
        title: "年度预算表.xlsx".into(),
        original_path: Some("D:\\docs\\年度预算表.xlsx".into()),
        path_exists: true,
        is_untitled: false,
        is_active: true,
        ext: "xlsx".into(),
        latest_time_label: "2025-01-01 08:00:00".into(),
        latest_unix_ms: 1_735_689_600_000,
        snapshot_count: 1,
        pinned_count: 1,
        latest_logical_bytes: 512 * 1024,
        total_added_bytes: 24 * 1024,
    };
    let crash = CrashDraftItem {
        token: "rec-0-1".into(),
        backup_draft_id: None,
        ext: "xlsx".into(),
        title: "未命名草稿".into(),
        original_path: None,
        saved_time_label: "2025-01-01 08:05:00".into(),
        saved_unix_secs: 1_735_689_900,
        size_bytes: 12 * 1024,
        is_encrypted: false,
    };
    let view = BackupCenterView {
        open: true,
        has_active_doc: true,
        active_doc_id: Some("doc-1".into()),
        active_doc_title: "年度预算表.xlsx".into(),
        active_doc_path_ext: Some("xlsx".into()),
        active_doc_is_collab: true,
        active_doc_busy: false,
        active_doc_is_signed: false,
        active_doc_requires_modify_password: false,
        active_doc_is_encrypted: false,
        active_doc_lacks_local_open_password: false,
        backup_in_progress: false,
        status_message: None,
        docs: vec![doc],
        current_doc_snapshots: vec![snap.clone()],
        selected_doc_snapshots: vec![snap],
        crash_drafts: vec![crash],
        preview: None,
        usage: VaultUsageView {
            doc_count: 1,
            snapshot_count: 1,
            pinned_count: 1,
            total_logical_bytes: 512 * 1024,
            total_stored_bytes: 24 * 1024,
            dedup_saved_bytes: 488 * 1024,
            quota_bytes: 1024 * 1024 * 1024,
            pinned_exceeds_quota: false,
            backup_dir_display: "C:\\Local\\CELLAN\\backups".into(),
        },
        settings: BackupSettingsView::default(),
    };

    let egui_ctx = egui::Context::default();
    let mut ui_state = BackupCenterUiState {
        selected_doc_id: Some("doc-1".into()),
        selected_snap_key: Some(("doc-1".into(), "snap-1".into())),
        doc_filter: BackupDocFilter::All,
        ..Default::default()
    };
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));

    let original_language = crate::i18n::current_lang();
    use crate::i18n::AppLang::{EnUs, ZhCn};
    for (th, lang) in [
        (theme::AppTheme::Light, ZhCn),
        (theme::AppTheme::Dark, ZhCn),
        (theme::AppTheme::HighContrast, ZhCn),
        (theme::AppTheme::Dark, EnUs),
    ] {
        crate::i18n::set_current_lang(lang);
        theme::set_current_theme(th);
        for tab in BackupCenterTab::ALL {
            ui_state.active_tab = tab;
            let mut emitted: Vec<BackupCenterAction> = Vec::new();
            let mut out = egui::FullOutput::default();
            for _ in 0..2 {
                out = egui_ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ctx| {
                        emitted = ui::show_backup_center(ctx, &view, &mut ui_state);
                    },
                );
            }
            let mut texts = Vec::new();
            for cs in &out.shapes {
                collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
            }
            let joined = texts.join("\n");
            if lang == EnUs {
                assert!(joined.contains("Local Backup Center"), "missing title on {tab:?}: {joined}");
                assert!(!joined.contains("本地备份中心"));
                assert!(joined.contains("Backup settings"));
                if tab == BackupCenterTab::CurrentDoc {
                    assert!(joined.contains("年度预算表.xlsx"), "keep the user's own file name");
                }
            } else {
                assert!(joined.contains("本地备份中心"), "missing title on {tab:?}: {joined}");
            }
            assert!(
                joined.contains(tab.title()),
                "missing tab heading on {tab:?}: {joined}"
            );
            assert!(
                !emitted
                    .iter()
                    .any(|a| matches!(a, BackupCenterAction::RestoreToCurrentDoc { .. })),
                "collab mode must never accidentally trigger direct restore"
            );
        }
    }

    crate::i18n::set_current_lang(original_language);

    // Verify ActiveDocContext + BackupCenterState::show_window smoke works cleanly.
    let prefs = UiPrefs::default();
    let mut state = BackupCenterState::default();
    state.open_window(Some(BackupCenterTab::Settings), false, 0);
    let active = ActiveDocContext {
        has_active_doc: false,
        version: version(1),
        title: String::new(),
        path: None,
        is_collab: false,
        is_busy: false,
        is_signed: false,
        requires_modify_password: false,
        is_encrypted: false,
        lacks_local_open_password: false,
        crash_orphans: &[],
        prefs: &prefs,
    };
    let _ = egui_ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ctx| {
            let _ = state.show_window(ctx, &active);
        },
    );
    theme::set_current_theme(orig_theme);
}

#[test]
fn backup_center_encrypted_snapshot_unlock_open_and_restore_roundtrip() {
    let env = TestEnv::new("bc-encrypted-unlock");
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();

    let path = env.path("secret.xlsx");
    let mut v1 = make_sample_book(123.0, "加密基线");
    v1.encryption = Some(sheetcore::crypto::EncryptionSettings {
        password: "vault-pass-2026".into(),
        spin: 1000,
    });
    sheetcore::xlsx::save(&path, &v1).unwrap();
    v1.path = Some(path.clone());

    let mut state = BackupCenterState::default();
    assert!(state.trigger_manual_backup(
        Some(&ctx),
        51,
        "secret.xlsx".into(),
        &v1,
        "加密版本1".into(),
        &prefs,
    ));
    let _ = poll_until_idle(&mut state, &ctx, None, None, &prefs);

    let doc_id = doc_id_for_path(&path);
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    let snap_id = vault.list_snapshots(&doc_id).unwrap()[0].snap_id.clone();

    let active = ActiveDocContext {
        has_active_doc: true,
        version: version(51),
        title: "secret.xlsx".into(),
        path: Some(path.clone()),
        is_collab: false,
        is_busy: false,
        is_signed: false,
        requires_modify_password: false,
        is_encrypted: true,
        lacks_local_open_password: false,
        crash_orphans: &[],
        prefs: &prefs,
    };

    // 1. Attempting OpenAsNewTab without unlocking opens the inline password prompt instead of dead-ending.
    let _ = state.handle_ui_actions(
        &ctx,
        &active,
        Some(doc_id.clone()),
        vec![BackupCenterAction::OpenAsNewTab {
            doc_id: doc_id.clone(),
            snap_id: snap_id.clone(),
            is_legacy_clv: false,
            legacy_path: None,
        }],
    );
    let _ = poll_until_idle(&mut state, &ctx, Some(doc_id.clone()), Some(path.clone()), &prefs);
    assert!(
        state.preview.as_ref().is_some_and(|p| p.needs_password),
        "encrypted OpenAsNewTab without password must trigger inline password prompt"
    );

    // 2. Unlocking preview with the right password caches it scoped to (doc_id, snap_id) even after UI clears preview_password.
    let _ = state.handle_ui_actions(
        &ctx,
        &active,
        Some(doc_id.clone()),
        vec![BackupCenterAction::RequestPreview {
            doc_id: doc_id.clone(),
            snap_id: snap_id.clone(),
            password: Some("vault-pass-2026".into()),
        }],
    );
    let _ = poll_until_idle(&mut state, &ctx, Some(doc_id.clone()), Some(path.clone()), &prefs);
    assert!(state.preview.as_ref().is_some_and(|p| !p.needs_password && p.error.is_none()));
    state.ui_state.preview_password.clear();
    assert_eq!(
        state.cached_password_for(&doc_id, &snap_id).as_deref(),
        Some("vault-pass-2026")
    );

    // 3. OpenAsNewTab reuses cached password cleanly even though ui_state.preview_password is empty.
    let _ = state.handle_ui_actions(
        &ctx,
        &active,
        Some(doc_id.clone()),
        vec![BackupCenterAction::OpenAsNewTab {
            doc_id: doc_id.clone(),
            snap_id: snap_id.clone(),
            is_legacy_clv: false,
            legacy_path: None,
        }],
    );
    let open_effects =
        poll_until_idle(&mut state, &ctx, Some(doc_id.clone()), Some(path.clone()), &prefs);
    assert!(
        open_effects.iter().any(|e| matches!(
            e,
            BackupHostEffect::OpenNewTab { book, .. } if book.sheets[0].value(0, 1) == Value::Number(123.0)
        )),
        "OpenAsNewTab must reuse cached unlocked password and decode workbook"
    );
    // Closing after OpenAsNewTab must clear cached password!
    assert!(state.cached_password_for(&doc_id, &snap_id).is_none());

    // 4. RestoreToCurrentDoc with verified password carries password in RestoreReloadOnDisk.
    let (mut v2, _) = sheetcore::xlsx::load_with_password_diag(&path, "vault-pass-2026").unwrap();
    v2.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Number(999.0),
            formula: None,
        },
    );
    v2.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("加密改动".into()),
            formula: None,
        },
    );
    sheetcore::xlsx::save(&path, &v2).unwrap();
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(51),
        "secret.xlsx".into(),
        &v2,
        doc_id.clone(),
        snap_id.clone(),
        Some("vault-pass-2026".into()),
    ));
    let restore_effects =
        poll_until_idle(&mut state, &ctx, Some(doc_id.clone()), Some(path.clone()), &prefs);
    assert!(
        restore_effects.iter().any(|e| matches!(
            e,
            BackupHostEffect::RestoreReloadOnDisk {
                password: Some(pw),
                ..
            } if pw == "vault-pass-2026"
        )),
        "encrypted disk restore must carry verified password for seamless passworded reload"
    );
}

#[test]
fn backup_center_refresh_catalog_no_per_frame_flood() {
    let _env = TestEnv::new("bc-no-refresh-flood");
    let egui_ctx = egui::Context::default();
    let prefs = UiPrefs::default();
    let mut state = BackupCenterState::default();
    state.open_window(Some(BackupCenterTab::CurrentDoc), true, 0);

    let active = ActiveDocContext {
        has_active_doc: true,
        version: version(88),
        title: "未命名.xlsx".into(),
        path: None,
        is_collab: false,
        is_busy: false,
        is_signed: false,
        requires_modify_password: false,
        is_encrypted: false,
        lacks_local_open_password: false,
        crash_orphans: &[],
        prefs: &prefs,
    };
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 720.0));
    // Run 5 consecutive UI frames without draining worker results: RefreshCatalog must dispatch ONCE, not 5x.
    for _ in 0..5 {
        let _ = egui_ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                let _ = state.show_window(ctx, &active);
            },
        );
    }
    assert_eq!(
        state.pending_job_count_for_test(),
        1,
        "show_window must dispatch RefreshCatalog once per doc switch, never every frame"
    );
    let _ = poll_until_idle(&mut state, &egui_ctx, None, None, &prefs);
}

fn build_test_vba_xls_in(dst: &std::path::Path) {
    use std::io::{Cursor, Read, Write};
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures/real_excel.xls");
    let macro_xlsm = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/data/real_macro.xlsm");
    std::fs::copy(base, dst).unwrap();
    let vba_bin = sheetcore::vba::read_vba(&macro_xlsm).unwrap();
    let mut src_cf = cfb::CompoundFile::open(Cursor::new(&vba_bin)).unwrap();
    let mut storages = Vec::new();
    let mut streams = Vec::new();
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
    let mut dst_cf = cfb::open_rw(dst).unwrap();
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

#[test]
fn backup_center_xls_manual_timed_and_restore_preserve_original_path_and_vba() {
    let env = TestEnv::new("bc-xls-vba-restore-path");
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();

    // 1. Open a genuine binary VBA `.xls`, edit v1, capture Manual Backup -> must store as `.xls`,
    //    and RestoreToCurrentDoc must return `RestoreReloadOnDisk` (keeping `wb.path` and VBA intact!).
    let vba_path = env.path("macro_book.xls");
    build_test_vba_xls_in(&vba_path);
    let (mut wb_v1, _) = sheetcore::xlsx::load_diag(&vba_path).unwrap();
    assert!(wb_v1.has_vba && wb_v1.biff8_source.is_some());
    wb_v1.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Number(111.5),
            formula: None,
        },
    );

    let mut state = BackupCenterState::default();
    assert!(state.trigger_manual_backup(
        Some(&ctx),
        301,
        "macro_book.xls".into(),
        &wb_v1,
        "含宏手动版本1".into(),
        &prefs,
    ));
    let _cap_effects = poll_until_idle(&mut state, &ctx, None, None, &prefs);
    assert!(
        state.last_backup_error.is_none(),
        "manual backup on VBA .xls failed: {:?}",
        state.last_backup_error
    );

    let doc_id = doc_id_for_path(&vba_path);
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    let snaps = vault.list_snapshots(&doc_id).unwrap();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].ext, "xls");
    let v1_snap_id = snaps[0].snap_id.clone();

    // OpenAsNewTab on the `.xls` snapshot must succeed (not fail on `load_incomplete`) and keep `has_vba`.
    let active = ActiveDocContext {
        has_active_doc: true,
        version: version(301),
        title: "macro_book.xls".into(),
        path: Some(vba_path.clone()),
        is_collab: false,
        is_busy: false,
        is_signed: false,
        requires_modify_password: false,
        is_encrypted: false,
        lacks_local_open_password: false,
        crash_orphans: &[],
        prefs: &prefs,
    };
    let _ = state.handle_ui_actions(
        &ctx,
        &active,
        Some(doc_id.clone()),
        vec![BackupCenterAction::OpenAsNewTab {
            doc_id: doc_id.clone(),
            snap_id: v1_snap_id.clone(),
            is_legacy_clv: false,
            legacy_path: None,
        }],
    );
    let open_tab_effects =
        poll_until_idle(&mut state, &ctx, Some(doc_id.clone()), Some(vba_path.clone()), &prefs);
    assert!(
        open_tab_effects.iter().any(|e| matches!(
            e,
            BackupHostEffect::OpenNewTab { book, .. }
                if book.has_vba
                    && book.path.is_none()
                    && book.base_package.is_some()
                    && book.sheets[0].value(1, 0) == Value::Number(111.5)
        )),
        "OpenAsNewTab on VBA .xls snapshot must succeed with base_package intact"
    );

    // Mutate current workbook to v2 and restore v1 onto `vba_path`:
    // PreRestore must succeed on VBA `.xls` AND RestoreToCurrentDoc must emit `RestoreReloadOnDisk`!
    let mut wb_v2 = wb_v1.clone();
    wb_v2.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Number(999.0),
            formula: None,
        },
    );
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(301),
        "macro_book.xls".into(),
        &wb_v2,
        doc_id.clone(),
        v1_snap_id.clone(),
        None,
    ));
    let restore_effects =
        poll_until_idle(&mut state, &ctx, Some(doc_id.clone()), Some(vba_path.clone()), &prefs);
    assert!(
        restore_effects.iter().any(|e| matches!(
            e,
            BackupHostEffect::RestoreReloadOnDisk { version, path, .. }
                if version.doc_uid == 301 && path == &vba_path
        )),
        "restoring .xls snapshot onto open .xls must emit RestoreReloadOnDisk (never detach wb.path), count={}",
        restore_effects.len()
    );
    let (reloaded_disk, _) = sheetcore::xlsx::load_diag(&vba_path).unwrap();
    assert!(reloaded_disk.has_vba && reloaded_disk.biff8_source.is_some());
    assert_eq!(reloaded_disk.sheets[0].value(1, 0), Value::Number(111.5));

    // 2. Cross-format legacy `.xlsx` snapshot restored onto an open `.xls`:
    //    - On a rich/VBA `.xls`, must NOT detach `wb.path` (`RestoreReplaceInMemory`), opening a protective copy tab instead.
    //    - On a simple plain `.xls`, converts losslessly back to `plain.xls` via `RestoreReloadOnDisk`.
    let legacy_xlsx_stage = env.path("legacy_snap_source.xlsx");
    let mut legacy_book = make_sample_book(321.0, "旧版XLSX快照");
    sheetcore::xlsx::save(&legacy_xlsx_stage, &legacy_book).unwrap();
    legacy_book.path = Some(legacy_xlsx_stage.clone());
    let xlsx_snap = vault
        .capture_workbook(
            &legacy_book,
            sheetcore::backup::vault::CaptureWorkbookRequest {
                doc_key: sheetcore::backup::vault::DocKey::Path(
                    sheetcore::backup::vault::normalize_doc_path(&vba_path),
                ),
                title: "macro_book.xls".into(),
                original_path: Some(vba_path.clone()),
                ext: Some("xlsx".into()),
                trigger: BackupTrigger::Manual,
                note: "历史跨格式XLSX快照".into(),
            },
        )
        .unwrap();
    assert_eq!(xlsx_snap.meta().ext, "xlsx");

    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(301),
        "macro_book.xls".into(),
        &reloaded_disk,
        doc_id.clone(),
        xlsx_snap.meta().snap_id.clone(),
        None,
    ));
    let protect_effects =
        poll_until_idle(&mut state, &ctx, Some(doc_id.clone()), Some(vba_path.clone()), &prefs);
    assert!(
        !protect_effects
            .iter()
            .any(|e| matches!(e, BackupHostEffect::RestoreReplaceInMemory { .. })),
        "restoring .xlsx snapshot onto VBA .xls must never emit RestoreReplaceInMemory (which wipes wb.path)"
    );
    assert!(
        protect_effects.iter().any(|e| matches!(
            e,
            BackupHostEffect::OpenNewTab { book, .. }
                if book.path.is_none() && book.sheets[0].value(0, 1) == Value::Number(321.0)
        )),
        "expected protective OpenNewTab for incompatible cross-format restore onto VBA .xls"
    );
    // Original `vba_path` on disk must still hold its VBA project and 111.5!
    let (still_vba, _) = sheetcore::xlsx::load_diag(&vba_path).unwrap();
    assert!(still_vba.has_vba && still_vba.sheets[0].value(1, 0) == Value::Number(111.5));

    // Simple plain `.xls` + legacy `.xlsx` snapshot -> losslessly converts back to `plain.xls` via `RestoreReloadOnDisk`!
    let plain_xls = env.path("plain_ledger.xls");
    let plain_seed = make_sample_book(10.0, "初始简单XLS");
    sheetcore::xls_write::write(&plain_xls, &plain_seed).unwrap();
    let (plain_wb, _) = sheetcore::xlsx::load_diag(&plain_xls).unwrap();
    assert!(!plain_wb.has_vba && !plain_wb.has_biff8_unmodeled_objects());
    let plain_doc_id = doc_id_for_path(&plain_xls);
    let plain_xlsx_snap = vault
        .capture_workbook(
            &legacy_book,
            sheetcore::backup::vault::CaptureWorkbookRequest {
                doc_key: sheetcore::backup::vault::DocKey::Path(
                    sheetcore::backup::vault::normalize_doc_path(&plain_xls),
                ),
                title: "plain_ledger.xls".into(),
                original_path: Some(plain_xls.clone()),
                ext: Some("xlsx".into()),
                trigger: BackupTrigger::Manual,
                note: "历史简单XLSX快照".into(),
            },
        )
        .unwrap();
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(302),
        "plain_ledger.xls".into(),
        &plain_wb,
        plain_doc_id.clone(),
        plain_xlsx_snap.meta().snap_id.clone(),
        None,
    ));
    let plain_restore_effects = poll_until_idle(
        &mut state,
        &ctx,
        Some(plain_doc_id),
        Some(plain_xls.clone()),
        &prefs,
    );
    assert!(
        plain_restore_effects.iter().any(|e| matches!(
            e,
            BackupHostEffect::RestoreReloadOnDisk { version, path, .. }
                if version.doc_uid == 302 && path == &plain_xls
        )),
        "simple .xls restoring clean .xlsx snapshot must convert in-place via RestoreReloadOnDisk"
    );
    let reloaded_plain = sheetcore::xlsx::load(&plain_xls).unwrap();
    assert_eq!(reloaded_plain.sheets[0].value(0, 1), Value::Number(321.0));
}

#[test]
fn h10_restore_to_current_guards_signed_file_sharing_and_encryption_downgrade() {
    let env = TestEnv::new("bc-h10-restore-guards");
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();
    let mut state = BackupCenterState::default();
    let vault = Vault::open(storage_root().unwrap()).unwrap();

    let status_msgs = |effects: &[BackupHostEffect]| -> Vec<String> {
        effects
            .iter()
            .filter_map(|e| match e {
                BackupHostEffect::StatusMessage(m) => Some(m.clone()),
                _ => None,
            })
            .collect()
    };

    // Case (a): Digitally signed workbook must NEVER be overwritten via same_ext_overwrite.
    let signed_path = env.path("signed.xlsx");
    let v1_plain = make_sample_book(100.0, "历史明文");
    sheetcore::xlsx::save_atomic(&signed_path, &v1_plain).unwrap();
    let signed_doc_id = doc_id_for_path(&signed_path);
    let signed_v1_snap = vault
        .capture_workbook(
            &v1_plain,
            sheetcore::backup::vault::CaptureWorkbookRequest {
                doc_key: sheetcore::backup::vault::DocKey::Path(
                    sheetcore::backup::vault::normalize_doc_path(&signed_path),
                ),
                title: "signed.xlsx".into(),
                original_path: Some(signed_path.clone()),
                ext: Some("xlsx".into()),
                trigger: BackupTrigger::Manual,
                note: "签名前历史快照".into(),
            },
        )
        .unwrap();
    let v2_signed_disk = make_sample_book(200.0, "已签名版本");
    sheetcore::xlsx::save_atomic(&signed_path, &v2_signed_disk).unwrap();
    let mut current_signed = sheetcore::xlsx::load(&signed_path).unwrap();
    current_signed.document_signature_source = Some([0x5A; 32]);
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(401),
        "signed.xlsx".into(),
        &current_signed,
        signed_doc_id.clone(),
        signed_v1_snap.meta().snap_id.clone(),
        None,
    ));
    let effects_a = poll_until_idle(
        &mut state,
        &ctx,
        Some(signed_doc_id),
        Some(signed_path.clone()),
        &prefs,
    );
    let msgs_a = status_msgs(&effects_a);
    assert!(
        !effects_a
            .iter()
            .any(|e| matches!(e, BackupHostEffect::RestoreReloadOnDisk { .. })),
        "signed workbook must refuse same_ext_overwrite: {msgs_a:?}"
    );
    assert!(
        msgs_a
            .iter()
            .any(|msg| msg.contains("数字签名") && msg.contains("在新标签打开")),
        "expected Chinese digital-signature refusal guidance, got {msgs_a:?}"
    );
    assert_eq!(
        sheetcore::xlsx::load(&signed_path).unwrap().sheets[0].value(0, 1),
        Value::Number(200.0),
        "signed file on disk must remain untouched"
    );

    // Case (b): Write-reserved (`file_sharing.requires_password()`) workbook refuses overwrite
    //           until authorized, and succeeds after authorization.
    let sharing_path = env.path("sharing.xlsx");
    let sharing_v1 = make_sample_book(111.0, "旧版");
    sheetcore::xlsx::save_atomic(&sharing_path, &sharing_v1).unwrap();
    let sharing_doc_id = doc_id_for_path(&sharing_path);
    let sharing_v1_snap = vault
        .capture_workbook(
            &sharing_v1,
            sheetcore::backup::vault::CaptureWorkbookRequest {
                doc_key: sheetcore::backup::vault::DocKey::Path(
                    sheetcore::backup::vault::normalize_doc_path(&sharing_path),
                ),
                title: "sharing.xlsx".into(),
                original_path: Some(sharing_path.clone()),
                ext: Some("xlsx".into()),
                trigger: BackupTrigger::Manual,
                note: "修改密码前快照".into(),
            },
        )
        .unwrap();
    let mut sharing_v2 = make_sample_book(222.0, "受修改密码保护");
    sharing_v2.file_sharing = Some(sheetcore::file_sharing::FileSharing::with_sha512_password(
        false,
        "Owner".into(),
        "mod-secret",
    ));
    sharing_v2.protection_dirty = true;
    sheetcore::xlsx::save_atomic(&sharing_path, &sharing_v2).unwrap();
    // Fresh load has `authorized == false` -> `requires_password() == true`.
    let mut current_sharing = sheetcore::xlsx::load(&sharing_path).unwrap();
    assert!(current_sharing
        .file_sharing
        .as_ref()
        .is_some_and(|f| f.requires_password()));
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(402),
        "sharing.xlsx".into(),
        &current_sharing,
        sharing_doc_id.clone(),
        sharing_v1_snap.meta().snap_id.clone(),
        None,
    ));
    let effects_b_blocked = poll_until_idle(
        &mut state,
        &ctx,
        Some(sharing_doc_id.clone()),
        Some(sharing_path.clone()),
        &prefs,
    );
    let msgs_b = status_msgs(&effects_b_blocked);
    assert!(
        !effects_b_blocked
            .iter()
            .any(|e| matches!(e, BackupHostEffect::RestoreReloadOnDisk { .. })),
        "unauthorized file_sharing workbook must refuse overwrite: {msgs_b:?}"
    );
    assert!(
        msgs_b
            .iter()
            .any(|msg| msg.contains("修改密码") && msg.contains("在新标签打开")),
        "expected Chinese fileSharing refusal guidance, got {msgs_b:?}"
    );
    assert_eq!(
        sheetcore::xlsx::load(&sharing_path).unwrap().sheets[0].value(0, 1),
        Value::Number(222.0),
        "write-reserved file on disk must remain untouched before authorization"
    );

    // Once authorized with the modify password, restore is permitted.
    assert!(current_sharing
        .file_sharing
        .as_mut()
        .unwrap()
        .authorize("mod-secret"));
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(402),
        "sharing.xlsx".into(),
        &current_sharing,
        sharing_doc_id.clone(),
        sharing_v1_snap.meta().snap_id.clone(),
        None,
    ));
    let effects_b_ok = poll_until_idle(
        &mut state,
        &ctx,
        Some(sharing_doc_id),
        Some(sharing_path.clone()),
        &prefs,
    );
    let msgs_b_ok = status_msgs(&effects_b_ok);
    assert!(
        effects_b_ok
            .iter()
            .any(|e| matches!(e, BackupHostEffect::RestoreReloadOnDisk { version, .. } if version.doc_uid == 402)),
        "authorized file_sharing workbook should allow restore: {msgs_b_ok:?}"
    );
    assert_eq!(
        sheetcore::xlsx::load(&sharing_path).unwrap().sheets[0].value(0, 1),
        Value::Number(111.0)
    );

    // Case (c): Encrypted current workbook must NEVER be silently replaced with a plaintext snapshot.
    let enc_path = env.path("secret_downgrade.xlsx");
    let plain_old = make_sample_book(333.0, "加密前明文");
    sheetcore::xlsx::save_atomic(&enc_path, &plain_old).unwrap();
    let enc_doc_id = doc_id_for_path(&enc_path);
    let plain_snap = vault
        .capture_workbook(
            &plain_old,
            sheetcore::backup::vault::CaptureWorkbookRequest {
                doc_key: sheetcore::backup::vault::DocKey::Path(
                    sheetcore::backup::vault::normalize_doc_path(&enc_path),
                ),
                title: "secret_downgrade.xlsx".into(),
                original_path: Some(enc_path.clone()),
                ext: Some("xlsx".into()),
                trigger: BackupTrigger::Manual,
                note: "加密前明文快照".into(),
            },
        )
        .unwrap();
    let mut enc_cur = make_sample_book(444.0, "已加密版本");
    enc_cur.encryption = Some(sheetcore::crypto::EncryptionSettings {
        password: "strong-password".into(),
        spin: 1000,
    });
    sheetcore::xlsx::save_atomic(&enc_path, &enc_cur).unwrap();
    let loaded_enc_cur =
        sheetcore::xlsx::load_with_password(&enc_path, "strong-password").unwrap();
    assert!(loaded_enc_cur.encryption.is_some() && loaded_enc_cur.source_encryption.is_some());
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(403),
        "secret_downgrade.xlsx".into(),
        &loaded_enc_cur,
        enc_doc_id.clone(),
        plain_snap.meta().snap_id.clone(),
        Some("strong-password".into()),
    ));
    let effects_c = poll_until_idle(
        &mut state,
        &ctx,
        Some(enc_doc_id),
        Some(enc_path.clone()),
        &prefs,
    );
    let msgs_c = status_msgs(&effects_c);
    assert!(
        !effects_c
            .iter()
            .any(|e| matches!(e, BackupHostEffect::RestoreReloadOnDisk { .. })),
        "encrypted workbook must refuse overwrite with plaintext snapshot: {msgs_c:?}"
    );
    assert!(
        msgs_c
            .iter()
            .any(|msg| msg.contains("明文") && msg.contains("在新标签打开")),
        "expected Chinese encryption-downgrade refusal guidance, got {msgs_c:?}"
    );
    assert!(
        sheetcore::crypto::needs_password(&enc_path),
        "encrypted file on disk must remain encrypted and untouched"
    );
    assert_eq!(
        sheetcore::xlsx::load_with_password(&enc_path, "strong-password")
            .unwrap()
            .sheets[0]
            .value(0, 1),
        Value::Number(444.0)
    );
}

#[test]
fn c2_restore_to_current_enforced_across_ui_host_and_worker_disk_signature() {
    let env = TestEnv::new("c2-restore-all-three-layers");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let prefs = UiPrefs::default();

    // --- Layer 1 (UI): `restore_block_reason` disables "恢复到当前文档" for signed, unauthorized
    //     modify-password, and encrypted->plaintext snapshots, while keeping "新标签打开副本" active.
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 720.0));
    let snap = BackupSnapshotItem {
        doc_id: "doc-c2".into(),
        snap_id: "snap-c2".into(),
        title: "contract.xlsx".into(),
        ext: "xlsx".into(),
        trigger: SnapshotTriggerKind::Manual,
        created_unix_ms: 1_700_000_000_000,
        time_label: "2026-12-24 10:00".into(),
        is_encrypted: false,
        sheet_count: 1,
        sheet_names: vec!["Sheet1".into()],
        ..Default::default()
    };
    let make_view = |signed: bool, mod_pw: bool, encrypted: bool| BackupCenterView {
        open: true,
        has_active_doc: true,
        active_doc_id: Some("doc-c2".into()),
        active_doc_title: "contract.xlsx".into(),
        active_doc_path_ext: Some("xlsx".into()),
        active_doc_is_signed: signed,
        active_doc_requires_modify_password: mod_pw,
        active_doc_is_encrypted: encrypted,
        current_doc_snapshots: vec![snap.clone()],
        ..Default::default()
    };
    let find_button_enabled = |view: &BackupCenterView, label: &str| -> bool {
        let mut ui_state = BackupCenterUiState {
            active_tab: BackupCenterTab::CurrentDoc,
            selected_snap_key: Some(("doc-c2".into(), "snap-c2".into())),
            ..Default::default()
        };
        let mut run_frame = || {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |egui_ctx| {
                    let _ = ui::show_backup_center(egui_ctx, view, &mut ui_state);
                },
            )
        };
        let _ = run_frame();
        let out = run_frame();
        let update = out.platform_output.accesskit_update.as_ref().unwrap();
        let node = update
            .nodes
            .iter()
            .find(|(_, n)| {
                n.role() == egui::accesskit::Role::Button && n.label() == Some(label)
            })
            .unwrap_or_else(|| panic!("button '{label}' not found in BackupCenter UI"));
        !node.1.is_disabled()
    };
    // Unlocked plain document allows restore.
    assert!(find_button_enabled(&make_view(false, false, false), "恢复到当前文档"));
    // Signed document disables restore in UI while keeping OpenAsNewTab enabled.
    let signed_view = make_view(true, false, false);
    assert!(!find_button_enabled(&signed_view, "恢复到当前文档"));
    assert!(find_button_enabled(&signed_view, "新标签打开副本"));
    // Unauthorized modify-password document disables restore in UI.
    let mod_pw_view = make_view(false, true, false);
    assert!(!find_button_enabled(&mod_pw_view, "恢复到当前文档"));
    assert!(find_button_enabled(&mod_pw_view, "新标签打开副本"));
    // Encrypted document with plaintext same-ext snapshot disables restore in UI.
    let downgrade_view = make_view(false, false, true);
    assert!(!find_button_enabled(&downgrade_view, "恢复到当前文档"));
    assert!(find_button_enabled(&downgrade_view, "新标签打开副本"));
    // Disconnected host-password-protected guest (untitled, lacks local password) disables restore in UI.
    let mut host_pw_guest_view = make_view(false, false, true);
    host_pw_guest_view.active_doc_path_ext = None;
    host_pw_guest_view.active_doc_lacks_local_open_password = true;
    assert!(!find_button_enabled(&host_pw_guest_view, "恢复到当前文档"));
    assert!(find_button_enabled(&host_pw_guest_view, "新标签打开副本"));

    // --- Layer 3 (Worker): disk file carries OOXML digital signature (`document_sign::is_signed`),
    //     even when `current_book.document_signature_source` is `None`. Worker MUST fail closed!
    let signed_disk = env.path("externally_signed.xlsx");
    let v1 = make_sample_book(100.0, "未签名快照");
    sheetcore::xlsx::save_atomic(&signed_disk, &v1).unwrap();
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    let doc_id = doc_id_for_path(&signed_disk);
    let snap_v1 = vault
        .capture_workbook(
            &v1,
            sheetcore::backup::vault::CaptureWorkbookRequest {
                doc_key: sheetcore::backup::vault::DocKey::Path(
                    sheetcore::backup::vault::normalize_doc_path(&signed_disk),
                ),
                title: "externally_signed.xlsx".into(),
                original_path: Some(signed_disk.clone()),
                ext: Some("xlsx".into()),
                trigger: BackupTrigger::Manual,
                note: "快照1".into(),
            },
        )
        .unwrap();

    // Inject an OOXML `_xmlsignatures/origin.sigs` entry onto disk so `document_sign::is_signed` is true.
    sheetcore::fixups::write_parts(
        &signed_disk,
        &[("_xmlsignatures/origin.sigs".into(), b"<SignatureOrigin/>".to_vec())],
    )
    .unwrap();
    assert!(sheetcore::document_sign::is_signed(&signed_disk).unwrap());
    let signed_bytes_before = std::fs::read(&signed_disk).unwrap();
    let snaps_before = vault.list_snapshots(&doc_id).unwrap().len();

    // Deliberately leave `document_signature_source = None` on `current_book` to prove Layer 3
    // checks `document_sign::is_signed(&dest)` directly on disk!
    let mut current_book = make_sample_book(200.0, "内存副本");
    current_book.path = Some(signed_disk.clone());
    current_book.document_signature_source = None;

    let mut state = BackupCenterState::default();
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(501),
        "externally_signed.xlsx".into(),
        &current_book,
        doc_id.clone(),
        snap_v1.meta().snap_id.clone(),
        None,
    ));
    let effects = poll_until_idle(
        &mut state,
        &ctx,
        Some(doc_id.clone()),
        Some(signed_disk.clone()),
        &prefs,
    );
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, BackupHostEffect::RestoreReloadOnDisk { .. })),
        "worker must refuse overwriting a disk-signed file even when document_signature_source is None"
    );
    let msgs: Vec<&str> = effects
        .iter()
        .filter_map(|e| match e {
            BackupHostEffect::StatusMessage(m) => Some(m.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        msgs.iter()
            .any(|m| m.contains("数字签名") && m.contains("在新标签打开")),
        "expected disk-signature refusal message: {msgs:?}"
    );
    assert_eq!(
        std::fs::read(&signed_disk).unwrap(),
        signed_bytes_before,
        "signed file on disk must remain byte-for-byte untouched"
    );
    assert_eq!(
        vault.list_snapshots(&doc_id).unwrap().len(),
        snaps_before,
        "refused restore must not waste a PreRestore snapshot"
    );

    // --- Layer 3 (Worker) cross-ext `.xlsx` snapshot -> disk-signed `.xls` overwrite guard:
    //     `can_losslessly_convert_to_xls` is true on a simple `.xls` whose disk CFB container has
    //     `/_signatures`, even with `document_signature_source == None`. Must fail closed BEFORE PreRestore!
    let signed_xls = env.path("externally_signed_legacy.xls");
    let xls_seed = make_sample_book(10.0, "旧版签名表");
    sheetcore::xlsx::save_atomic(&signed_xls, &xls_seed).unwrap();
    {
        use std::io::Write;
        let mut cf = cfb::open_rw(&signed_xls).unwrap();
        let mut sig = cf.create_stream("/_signatures").unwrap();
        sig.write_all(b"mock-biff8-signature").unwrap();
        sig.flush().unwrap();
        cf.flush().unwrap();
    }
    assert!(sheetcore::document_sign::is_signed(&signed_xls).unwrap());
    let signed_xls_bytes_before = std::fs::read(&signed_xls).unwrap();
    let xls_doc_id = doc_id_for_path(&signed_xls);
    let xlsx_snap_for_xls = vault
        .capture_workbook(
            &v1,
            sheetcore::backup::vault::CaptureWorkbookRequest {
                doc_key: sheetcore::backup::vault::DocKey::Path(
                    sheetcore::backup::vault::normalize_doc_path(&signed_xls),
                ),
                title: "externally_signed_legacy.xls".into(),
                original_path: Some(signed_xls.clone()),
                ext: Some("xlsx".into()),
                trigger: BackupTrigger::Manual,
                note: "跨格式xlsx快照".into(),
            },
        )
        .unwrap();
    assert_eq!(xlsx_snap_for_xls.meta().ext, "xlsx");
    let xls_snaps_before = vault.list_snapshots(&xls_doc_id).unwrap().len();

    let mut current_xls = make_sample_book(20.0, "内存xls");
    current_xls.path = Some(signed_xls.clone());
    current_xls.document_signature_source = None;
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(502),
        "externally_signed_legacy.xls".into(),
        &current_xls,
        xls_doc_id.clone(),
        xlsx_snap_for_xls.meta().snap_id.clone(),
        None,
    ));
    let effects_xls = poll_until_idle(
        &mut state,
        &ctx,
        Some(xls_doc_id.clone()),
        Some(signed_xls.clone()),
        &prefs,
    );
    let msgs_xls: Vec<&str> = effects_xls
        .iter()
        .filter_map(|e| match e {
            BackupHostEffect::StatusMessage(m) => Some(m.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        !effects_xls
            .iter()
            .any(|e| matches!(e, BackupHostEffect::RestoreReloadOnDisk { .. })),
        "cross-ext .xlsx -> disk-signed .xls must not overwrite disk file: {msgs_xls:?}"
    );
    assert!(
        msgs_xls
            .iter()
            .any(|m| m.contains("数字签名") && m.contains("在新标签打开")),
        "expected disk-signature refusal on cross-ext .xlsx -> .xls restore: {msgs_xls:?}"
    );
    assert_eq!(
        std::fs::read(&signed_xls).unwrap(),
        signed_xls_bytes_before,
        "disk-signed .xls must remain byte-for-byte untouched"
    );
    assert_eq!(
        vault.list_snapshots(&xls_doc_id).unwrap().len(),
        xls_snaps_before,
        "refused cross-ext .xlsx -> disk-signed .xls restore must not waste a PreRestore snapshot"
    );

    // --- Layer 3 (Worker) untitled/detached doc with unauthorized `file_sharing` MUST be refused
    //     unconditionally (matching Layers 1-2) with zero ReplaceInMemory and zero wasted PreRestore!
    let mut untitled_mod_pw = make_sample_book(30.0, "未命名修改密码");
    untitled_mod_pw.path = None;
    untitled_mod_pw.file_sharing = Some(sheetcore::file_sharing::FileSharing::new(
        false,
        "Owner".into(),
        Some(sheetcore::protection::legacy_hash("mod-secret")),
    ));
    assert!(
        untitled_mod_pw
            .file_sharing
            .as_ref()
            .unwrap()
            .requires_password()
    );
    let untitled_uid = 503u64;
    let untitled_doc_id = state.doc_key_and_id(untitled_uid, None).1;
    let untitled_v1 = capture_history(&vault, state.draft_id(untitled_uid), None, &v1);
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(untitled_uid),
        "未命名修改密码".into(),
        &untitled_mod_pw,
        untitled_v1.doc_id,
        untitled_v1.snap_id.clone(),
        None,
    ));
    let effects_untitled = poll_until_idle(
        &mut state,
        &ctx,
        Some(untitled_doc_id.clone()),
        None,
        &prefs,
    );
    let msgs_untitled: Vec<&str> = effects_untitled
        .iter()
        .filter_map(|e| match e {
            BackupHostEffect::StatusMessage(m) => Some(m.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        !effects_untitled
            .iter()
            .any(|e| matches!(e, BackupHostEffect::RestoreReplaceInMemory { .. })),
        "untitled doc with unauthorized file_sharing must not fall through to ReplaceInMemory: {msgs_untitled:?}"
    );
    assert!(
        msgs_untitled
            .iter()
            .any(|m| m.contains("修改密码") && m.contains("在新标签打开")),
        "expected modify-password refusal on untitled doc restore: {msgs_untitled:?}"
    );
    assert_eq!(
        vault.list_snapshots(&untitled_doc_id).unwrap().iter()
            .map(|s| &s.snap_id).collect::<Vec<_>>(),
        vec![&untitled_v1.snap_id],
        "refused untitled unauthorized file_sharing restore must not create a PreRestore snapshot"
    );

    // --- Layer 3 (Worker) disconnected `host_has_open_password` guest (lacks local open password)
    //     MUST also fail closed cleanly before PreRestore with guidance to Open in New Tab.
    let mut disconnected_guest = make_sample_book(40.0, "断线受邀表");
    disconnected_guest.path = None;
    disconnected_guest.host_has_open_password = true;
    disconnected_guest.encryption = None;
    let guest_uid = 504u64;
    let guest_v1 = capture_history(&vault, state.draft_id(guest_uid), None, &v1);
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(guest_uid),
        "断线受邀表".into(),
        &disconnected_guest,
        guest_v1.doc_id,
        guest_v1.snap_id,
        None,
    ));
    let effects_guest = poll_until_idle(&mut state, &ctx, None, None, &prefs);
    let msgs_guest: Vec<&str> = effects_guest
        .iter()
        .filter_map(|e| match e {
            BackupHostEffect::StatusMessage(m) => Some(m.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        !effects_guest
            .iter()
            .any(|e| matches!(e, BackupHostEffect::RestoreReplaceInMemory { .. })),
        "disconnected host_has_open_password guest must not fall through to ReplaceInMemory: {msgs_guest:?}"
    );
    assert!(
        msgs_guest
            .iter()
            .any(|m| m.contains("打开密码") && m.contains("在新标签打开")),
        "expected host_has_open_password refusal guidance: {msgs_guest:?}"
    );

    // --- Layer 3 (Worker) C2+H13 synergy: custom-password-encrypted signed `.xlsx` on disk
    //     returns `SignatureStatus::EncryptedUninspectable` (where plain `is_signed` returned `false`).
    //     Worker MUST inspect with known password (refusing signed targets) and fail closed when
    //     the disk file cannot be decrypted, while still allowing verified-unsigned encrypted targets!
    let enc_pw = "c2-h13-disk-secret";
    let enc_signed_disk = env.path("externally_signed_encrypted.xlsx");
    sheetcore::crypto::encrypt(
        &enc_signed_disk,
        &signed_bytes_before,
        &sheetcore::crypto::EncryptionSettings::new(enc_pw),
    )
    .unwrap();
    assert_eq!(
        sheetcore::document_sign::signature_status(&enc_signed_disk).unwrap(),
        sheetcore::document_sign::SignatureStatus::EncryptedUninspectable
    );
    assert!(sheetcore::document_sign::is_signed_with_password(&enc_signed_disk, enc_pw).unwrap());
    let enc_signed_bytes_before = std::fs::read(&enc_signed_disk).unwrap();

    // Capture an encrypted snapshot so the plaintext-downgrade guard does not mask the signature guard.
    let mut enc_snap_book = make_sample_book(111.0, "加密快照");
    enc_snap_book.encryption = Some(sheetcore::crypto::EncryptionSettings::new(enc_pw));
    let enc_doc_id = doc_id_for_path(&enc_signed_disk);
    let enc_snap = vault
        .capture_workbook(
            &enc_snap_book,
            sheetcore::backup::vault::CaptureWorkbookRequest {
                doc_key: sheetcore::backup::vault::DocKey::Path(
                    sheetcore::backup::vault::normalize_doc_path(&enc_signed_disk),
                ),
                title: "externally_signed_encrypted.xlsx".into(),
                original_path: Some(enc_signed_disk.clone()),
                ext: Some("xlsx".into()),
                trigger: BackupTrigger::Manual,
                note: "加密历史快照".into(),
            },
        )
        .unwrap();
    let enc_snaps_before = vault.list_snapshots(&enc_doc_id).unwrap().len();

    // (a) Matching open password -> `is_signed_with_password` detects inner signature -> refused!
    let mut enc_cur_match = make_sample_book(222.0, "内存加密副本");
    enc_cur_match.path = Some(enc_signed_disk.clone());
    enc_cur_match.encryption = Some(sheetcore::crypto::EncryptionSettings::new(enc_pw));
    enc_cur_match.source_encryption = Some(sheetcore::crypto::EncryptionSettings::new(enc_pw));
    enc_cur_match.document_signature_source = None;
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(505),
        "externally_signed_encrypted.xlsx".into(),
        &enc_cur_match,
        enc_doc_id.clone(),
        enc_snap.meta().snap_id.clone(),
        Some(enc_pw.to_owned()),
    ));
    let effects_enc_match = poll_until_idle(
        &mut state,
        &ctx,
        Some(enc_doc_id.clone()),
        Some(enc_signed_disk.clone()),
        &prefs,
    );
    let msgs_enc_match: Vec<&str> = effects_enc_match
        .iter()
        .filter_map(|e| match e {
            BackupHostEffect::StatusMessage(m) => Some(m.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        !effects_enc_match
            .iter()
            .any(|e| matches!(e, BackupHostEffect::RestoreReloadOnDisk { .. })),
        "encrypted signed disk target must never be overwritten: {msgs_enc_match:?}"
    );
    assert!(
        msgs_enc_match
            .iter()
            .any(|m| m.contains("数字签名") && m.contains("在新标签打开")),
        "expected inner signature refusal for custom-password encrypted signed disk file: {msgs_enc_match:?}"
    );
    assert_eq!(std::fs::read(&enc_signed_disk).unwrap(), enc_signed_bytes_before);
    assert_eq!(vault.list_snapshots(&enc_doc_id).unwrap().len(), enc_snaps_before);

    // (b) Disk file encrypted with an unknown/different password -> uninspectable -> fails closed!
    let enc_other_pw_disk = env.path("externally_reencrypted_signed.xlsx");
    sheetcore::crypto::encrypt(
        &enc_other_pw_disk,
        &signed_bytes_before,
        &sheetcore::crypto::EncryptionSettings::new("different-external-pw"),
    )
    .unwrap();
    let enc_other_bytes_before = std::fs::read(&enc_other_pw_disk).unwrap();
    let enc_other_doc_id = doc_id_for_path(&enc_other_pw_disk);
    let mut enc_cur_mismatch = make_sample_book(333.0, "密码不匹配副本");
    enc_cur_mismatch.path = Some(enc_other_pw_disk.clone());
    enc_cur_mismatch.encryption = Some(sheetcore::crypto::EncryptionSettings::new(enc_pw));
    enc_cur_mismatch.source_encryption = Some(sheetcore::crypto::EncryptionSettings::new(enc_pw));
    enc_cur_mismatch.document_signature_source = None;
    let enc_other_snap = capture_history(&vault, 506, Some(&enc_other_pw_disk), &enc_snap_book);
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(506),
        "externally_reencrypted_signed.xlsx".into(),
        &enc_cur_mismatch,
        enc_other_snap.doc_id,
        enc_other_snap.snap_id.clone(),
        Some(enc_pw.to_owned()),
    ));
    let effects_enc_uninsp = poll_until_idle(
        &mut state,
        &ctx,
        Some(enc_other_doc_id.clone()),
        Some(enc_other_pw_disk.clone()),
        &prefs,
    );
    let msgs_enc_uninsp: Vec<&str> = effects_enc_uninsp
        .iter()
        .filter_map(|e| match e {
            BackupHostEffect::StatusMessage(m) => Some(m.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        !effects_enc_uninsp
            .iter()
            .any(|e| matches!(e, BackupHostEffect::RestoreReloadOnDisk { .. })),
        "uninspectable encrypted disk target must fail closed: {msgs_enc_uninsp:?}"
    );
    assert!(
        msgs_enc_uninsp
            .iter()
            .any(|m| m.contains("已加密") && m.contains("数字签名") && m.contains("在新标签打开")),
        "expected uninspectable encrypted signature refusal: {msgs_enc_uninsp:?}"
    );
    assert_eq!(std::fs::read(&enc_other_pw_disk).unwrap(), enc_other_bytes_before);
    assert_eq!(
        vault.list_snapshots(&enc_other_doc_id).unwrap().iter()
            .map(|s| &s.snap_id).collect::<Vec<_>>(),
        vec![&enc_other_snap.snap_id],
        "fail-closed uninspectable restore must not create a PreRestore snapshot"
    );

    // (c) Unsigned custom-password-encrypted disk target with matching password STILL succeeds!
    let enc_unsigned_disk = env.path("unsigned_encrypted.xlsx");
    let mut enc_unsigned_book = make_sample_book(444.0, "未签名加密原表");
    enc_unsigned_book.encryption = Some(sheetcore::crypto::EncryptionSettings::new(enc_pw));
    sheetcore::xlsx::save_atomic(&enc_unsigned_disk, &enc_unsigned_book).unwrap();
    let (opened_enc_unsigned, _) =
        sheetcore::xlsx::load_with_password_diag(&enc_unsigned_disk, enc_pw).unwrap();
    assert!(opened_enc_unsigned.document_signature_source.is_none());
    assert!(opened_enc_unsigned.source_encryption.is_some());
    let enc_unsigned_snap = capture_history(&vault, 507, Some(&enc_unsigned_disk), &enc_snap_book);
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        version(507),
        "unsigned_encrypted.xlsx".into(),
        &opened_enc_unsigned,
        enc_unsigned_snap.doc_id,
        enc_unsigned_snap.snap_id,
        Some(enc_pw.to_owned()),
    ));
    let effects_enc_ok = poll_until_idle(
        &mut state,
        &ctx,
        Some(doc_id_for_path(&enc_unsigned_disk)),
        Some(enc_unsigned_disk.clone()),
        &prefs,
    );
    let msgs_enc_ok: Vec<&str> = effects_enc_ok
        .iter()
        .filter_map(|e| match e {
            BackupHostEffect::StatusMessage(m) => Some(m.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        effects_enc_ok
            .iter()
            .any(|e| matches!(e, BackupHostEffect::RestoreReloadOnDisk { .. })),
        "verified-unsigned custom-password encrypted disk target should still allow encrypted restore: {msgs_enc_ok:?}"
    );
}

#[test]
fn restore_rejects_stale_catalog_confirmation_and_foreign_snapshot() {
    let env = TestEnv::new("backup-restore-owner");
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    let a = env.path("A.xlsx");
    let b = env.path("B.xlsx");
    let old = capture_history(&vault, 31, Some(&a), &make_sample_book(100., "A"));
    sheetcore::xlsx::save_atomic(&b, &make_sample_book(999., "B")).unwrap();
    let original = std::fs::read(&b).unwrap();
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    app.wb = sheetcore::xlsx::load(&b).unwrap();
    let b_id = doc_id_for_path(&b);
    let active = ActiveDocContext {
        has_active_doc: true,
        version: app.backup_restore_version(),
        title: "B.xlsx".into(),
        path: Some(b.clone()),
        is_busy: false,
        is_collab: false,
        is_signed: false,
        requires_modify_password: false,
        is_encrypted: false,
        lacks_local_open_password: false,
        crash_orphans: &[],
        prefs: &prefs,
    };
    let state = &mut app.app.backup_center;
    state.open_window(None, true, 0);
    state.trigger_refresh(Some(&ctx), Some(old.doc_id.clone()), Some(a.clone()), &prefs);
    poll_until_idle(state, &ctx, Some(old.doc_id.clone()), Some(a.clone()), &prefs);
    assert_eq!(state.current_doc_snapshots[0].snap_id, old.snap_id);
    state.set_worker_paused_for_test(Some(&ctx), true);
    state.trigger_refresh(Some(&ctx), Some(old.doc_id.clone()), Some(a), &prefs);
    state.close_window();
    state.open_window(None, true, 0);
    let key = (old.doc_id.clone(), old.snap_id.clone());
    state.ui_state.selected_snap_key = Some(key.clone());
    state.ui_state.confirm_restore_snap = Some(key);
    state.ui_state.preview_password = "temp".into();
    state.trigger_refresh(Some(&ctx), Some(b_id.clone()), Some(b.clone()), &prefs);
    assert!(state.ui_state.selected_snap_key.is_none());
    assert!(state.ui_state.confirm_restore_snap.is_none());
    assert!(state.ui_state.preview_password.is_empty());
    let view = state.build_view(&active, Some(b_id.clone()));
    assert!(view.current_doc_snapshots.is_empty());
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        state.show_window(ctx, &active);
    });
    assert!(state.handle_ui_actions(&ctx, &active, Some(b_id.clone()), vec![
        BackupCenterAction::RestoreToCurrentDoc {
            doc_id: old.doc_id.clone(), snap_id: old.snap_id.clone(),
        },
    ]).is_empty());
    assert!(!state.dispatch_restore_to_current(
        Some(&ctx), active.version, "B".into(), &app.wb,
        old.doc_id.clone(), old.snap_id.clone(), None,
    ));
    let previous_lang = crate::i18n::current_lang();
    crate::i18n::set_current_lang(crate::i18n::AppLang::EnUs);
    assert!(state.handle_ui_actions(&ctx, &active, Some(b_id.clone()), vec![
        BackupCenterAction::RestoreToCurrentDoc {
            doc_id: old.doc_id.clone(), snap_id: old.snap_id.clone(),
        },
    ]).is_empty());
    let (msg, rejected) = state.last_feedback_for_test().unwrap();
    assert!(rejected && msg.contains("Restore canceled"), "{msg}");
    assert!(!state.dispatch_restore_to_current(
        Some(&ctx), active.version, "B".into(), &app.wb,
        old.doc_id.clone(), old.snap_id.clone(), None,
    ));
    let (msg, rejected) = state.last_feedback_for_test().unwrap();
    assert!(rejected && msg.contains("different workbook"), "{msg}");
    crate::i18n::set_current_lang(previous_lang);
    // Even a direct command with a valid B destination must never import A into B.
    assert!(state.dispatch(Some(&ctx), super::BackupWorkerCmd::RestoreToCurrentDoc {
        version: active.version,
        draft_id: state.draft_id(active.version.doc_uid),
        save_target: Some(Box::new(sheetcore::xlsx::SaveTarget::prepare_deferred(&app.wb, &b).unwrap())),
        current_title: "B".into(),
        current_book: Box::new(app.wb.clone()),
        target_doc_id: old.doc_id.clone(),
        target_snap_id: old.snap_id.clone(),
        password: None,
    }));
    state.set_worker_paused_for_test(Some(&ctx), false);
    let effects = poll_until_idle(state, &ctx, Some(b_id.clone()), Some(b.clone()), &prefs);
    assert!(effects.iter().any(|e| matches!(e, BackupHostEffect::StatusMessage(s) if s == super::restore_changed())));
    assert!(state.current_doc_snapshots.is_empty());
    assert_eq!(state.current_doc_id_cached, Some(b_id.clone()));
    assert!(vault.list_snapshots(&b_id).unwrap().is_empty());
    assert_eq!(std::fs::read(&b).unwrap(), original);
    app.begin_edit(Some("123".into()));
    app.apply_backup_host_effects(&ctx, vec![BackupHostEffect::RequestRestoreCurrent {
        doc_id: old.doc_id, snap_id: old.snap_id, password: None,
    }]);
    assert_eq!(app.editing.as_ref().unwrap().buf, "123");
    assert!(!app.app.backup_center.is_busy());
}

fn wait_for_restore(app: &mut crate::SheetApp, ctx: &egui::Context) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.app.backup_center.is_busy() {
        app.tick_backup_center(ctx);
        assert!(Instant::now() < deadline, "restore worker did not drain");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn restore_preserves_new_edits_drafts_and_recovery_on_late_result() {
    let env = TestEnv::new("backup-restore-edit");
    let ctx = egui::Context::default();
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    for (disk, draft) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.doc.collab.auto_share = false;
        app.app.autosave = false;
        app.app.prefs.backup_enabled = false;
        let uid = app.doc_uid;
        let path = disk.then(|| env.path(&format!("saved-{draft}.xlsx")));
        let snap = capture_history(&vault, app.app.backup_center.draft_id(uid), path.as_deref(), &make_sample_book(10., "旧"));
        app.wb = make_sample_book(15., "当前");
        if let Some(p) = &path {
            sheetcore::xlsx::save_atomic(p, &app.wb).unwrap();
            app.wb = sheetcore::xlsx::load(p).unwrap();
        }
        app.sel = (0, 1);
        app.sel_end = app.sel;
        app.begin_edit(Some("20".into()));
        assert!(app.commit_edit(None));
        let before = app.doc_gen;
        let request = || BackupHostEffect::RequestRestoreCurrent {
            doc_id: snap.doc_id.clone(),
            snap_id: snap.snap_id.clone(),
            password: None,
        };
        app.app.backup_center.open_window(None, true, 0);
        app.app.backup_center.set_worker_paused_for_test(Some(&ctx), true);
        app.apply_backup_host_effects(&ctx, vec![request()]);
        assert!(app.app.backup_center.restoring);
        app.app.backup_center.close_window();
        app.sel = (0, 1);
        app.sel_end = app.sel;
        app.begin_edit(Some("30".into()));
        if !draft {
            assert!(app.commit_edit(None));
            assert_ne!(app.doc_gen, before);
        }
        let edited_gen = app.doc_gen;
        app.app.recovery_saved_gen.insert(uid, before);
        app.app.recovery_inflight_gen.insert(uid, edited_gen);
        app.app.backup_center.set_worker_paused_for_test(Some(&ctx), false);
        wait_for_restore(&mut app, &ctx);
        assert_eq!(app.doc_uid, uid);
        assert_eq!(app.doc_gen, edited_gen);
        assert!(app.wb.dirty);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(if draft { 20. } else { 30. }));
        assert_eq!(app.editing.as_ref().map(|ed| ed.buf.as_str()), draft.then_some("30"));
        assert_eq!(app.app.recovery_saved_gen.get(&uid), Some(&before));
        assert_eq!(app.app.recovery_inflight_gen.get(&uid), Some(&edited_gen));
        assert!(!app.app.backup_center.restoring);
        assert!(app.status.contains("已取消恢复"), "{}", app.status);
        if let Some(p) = &path {
            assert_eq!(sheetcore::xlsx::load(p).unwrap().sheet(0).value(0, 1), Value::Number(15.));
            assert!(app.tasks.open_rx.is_none());
        } else if !draft {
            // A fresh confirmation, with no intervening edit, must still restore normally.
            app.apply_backup_host_effects(&ctx, vec![request()]);
            wait_for_restore(&mut app, &ctx);
            assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(10.));
            assert!(!app.app.recovery_saved_gen.contains_key(&uid));
            assert!(!app.app.recovery_inflight_gen.contains_key(&uid));
        }
    }
}

#[test]
fn restore_rechecks_document_after_disk_commit() {
    let env = TestEnv::new("backup-restore-late-receipt");
    let ctx = egui::Context::default();
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    app.doc.collab.auto_share = false;
    app.app.autosave = false;
    let uid = app.doc_uid;
    let path = env.path("current.xlsx");
    let snap = capture_history(&vault, app.app.backup_center.draft_id(uid), Some(&path), &make_sample_book(10., "旧"));
    sheetcore::xlsx::save_atomic(&path, &make_sample_book(20., "当前")).unwrap();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    app.apply_backup_host_effects(&ctx, vec![BackupHostEffect::RequestRestoreCurrent {
        doc_id: snap.doc_id.clone(), snap_id: snap.snap_id, password: None,
    }]);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut receipt = None;
    while app.app.backup_center.is_busy() {
        let effects = app.app.backup_center.poll_worker(
            Some(&ctx), Some(snap.doc_id.clone()), Some(path.clone()), &app.app.prefs,
        );
        for effect in effects {
            if matches!(effect, BackupHostEffect::RestoreReloadOnDisk { .. }) {
                receipt = Some(effect);
            } else {
                app.apply_backup_host_effects(&ctx, vec![effect]);
            }
        }
        assert!(Instant::now() < deadline, "disk restore did not drain");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 1), Value::Number(10.));
    app.sel = (0, 1);
    app.sel_end = app.sel;
    app.begin_edit(Some("42".into()));
    assert!(app.commit_edit(None));
    let generation = app.doc_gen;
    app.app.recovery_saved_gen.insert(uid, generation);
    app.apply_backup_host_effects(&ctx, vec![receipt.expect("missing disk restore receipt")]);
    assert!(app.tasks.open_rx.is_none());
    assert!(app.wb.dirty);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(42.));
    assert_eq!(app.app.recovery_saved_gen.get(&uid), Some(&generation));
    assert!(app.status.contains("已保留当前编辑"), "{}", app.status);
}

#[test]
fn restore_rechecks_election_after_foreground_approval() {
    let env = TestEnv::new("backup-restore-late-election");
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    let path = env.path("election.xlsx");
    let snap = capture_history(&vault, 502, Some(&path), &make_sample_book(10., "原版"));
    sheetcore::xlsx::save_atomic(&path, &make_sample_book(20., "当前")).unwrap();
    let original = std::fs::read(&path).unwrap();
    let current = sheetcore::xlsx::load(&path).unwrap();
    let mut state = BackupCenterState::default();
    assert!(state.dispatch_restore_to_current(
        Some(&ctx), version(502), "election.xlsx".into(), &current,
        snap.doc_id.clone(), snap.snap_id, None,
    ));
    let deadline = Instant::now() + Duration::from_secs(20);
    let approve = loop {
        let effects = state.poll_worker(
            Some(&ctx), Some(snap.doc_id.clone()), Some(path.clone()), &prefs,
        );
        if let Some(BackupHostEffect::CheckRestoreWrite { approve, .. }) = effects.into_iter().next() {
            break approve;
        }
        assert!(state.is_busy() && Instant::now() < deadline, "missing foreground check");
        std::thread::sleep(Duration::from_millis(5));
    };
    let session = "backup-restore-election-during-approval";
    assert!(crate::session_lock::claim_election_for(&path, session));
    approve.send(()).unwrap();
    let effects = poll_until_idle(
        &mut state, &ctx, Some(snap.doc_id.clone()), Some(path.clone()), &prefs,
    );
    crate::session_lock::release_election_for(&path, session);
    assert!(effects.iter().any(|e| matches!(e,
        BackupHostEffect::StatusMessage(s) if s.contains("已阻止") && s.contains("已保留恢复前保护快照")
    )));
    assert!(!effects.iter().any(|e| matches!(e, BackupHostEffect::RestoreReloadOnDisk { .. })));
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(vault.list_snapshots(&snap.doc_id).unwrap().iter()
        .any(|s| s.trigger == BackupTrigger::PreRestore));
}

#[test]
fn restore_only_closes_center_and_reports_copy_for_accepted_result() {
    let env = TestEnv::new("backup-restore-copy-feedback");
    let ctx = egui::Context::default();
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    for switch in [true, false] {
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.doc.collab.auto_share = false;
        app.app.autosave = false;
        app.app.prefs.backup_enabled = false;
        // A historical .xlsx for a current .xlsm must open a detached copy.
        let path = env.path(&format!("original-{switch}.xlsm"));
        let snap = capture_history(&vault, app.app.backup_center.draft_id(app.doc_uid), Some(&path), &make_sample_book(10., "旧"));
        sheetcore::xlsx::save_atomic(&path, &make_sample_book(20., "当前")).unwrap();
        app.wb = sheetcore::xlsx::load(&path).unwrap();
        app.app.backup_center.open_window(None, true, 0);
        app.app.backup_center.set_worker_paused_for_test(Some(&ctx), true);
        app.apply_backup_host_effects(&ctx, vec![BackupHostEffect::RequestRestoreCurrent {
            doc_id: snap.doc_id, snap_id: snap.snap_id, password: None,
        }]);
        assert!(app.app.backup_center.restoring);
        if switch {
            app.app.backup_center.close_window();
            app.open_in_new_tab(PathBuf::new());
            app.app.backup_center.open_window(None, true, 0);
        }
        let uid = app.doc_uid;
        let count = app.workspace.tabs.len();
        app.app.backup_center.set_worker_paused_for_test(Some(&ctx), false);
        wait_for_restore(&mut app, &ctx);
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 1), Value::Number(20.));
        if switch {
            assert!(app.app.backup_center.open);
            assert_eq!(app.doc_uid, uid);
            assert_eq!(app.workspace.tabs.len(), count);
            assert_eq!(app.status, super::restore_changed());
        } else {
            assert!(!app.app.backup_center.open);
            assert_eq!(app.workspace.tabs.len(), count + 1);
            assert!(app.wb.path.is_none());
            assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(10.));
            assert!(app.status.contains("已在新标签打开历史备份副本"), "{}", app.status);
        }
    }
}

#[test]
fn current_document_backup_never_submits_another_documents_unsent_note() {
    use egui::{Event, Modifiers, PointerButton, Pos2, Shape};
    let env = TestEnv::new("input-park-backup-note");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut prefs = UiPrefs::default();
    prefs.backup_on_save = false;
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    fn button_center(shape: &Shape) -> Option<Pos2> {
        match shape {
            Shape::Text(t) if matches!(t.galley.text(), "立即备份" | "Back up now") =>
                Some(t.galley.rect.translate(t.pos.to_vec2()).center()),
            Shape::Vec(v) => v.iter().find_map(button_center),
            _ => None,
        }
    }
    let mut now = 1.;
    let mut draw = |s: &mut BackupCenterState, uid, path: &PathBuf, events| {
        now += 0.05;
        let doc = ActiveDocContext {
            has_active_doc: true, version: version(uid), title: format!("Book-{uid}"),
            path: Some(path.clone()), is_collab: false, is_busy: false, is_signed: false,
            requires_modify_password: false, is_encrypted: false, lacks_local_open_password: false,
            crash_orphans: &[], prefs: &prefs,
        };
        let mut effects = Vec::new();
        let out = ctx.run(egui::RawInput {
            events, time: Some(now),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440., 960.))),
            ..Default::default()
        }, |ctx| effects.extend(s.show_window(ctx, &doc)));
        effects.extend(poll_until_idle(s, &ctx, Some(doc_id_for_path(path)), Some(path.clone()), &prefs));
        let hit = out.shapes.iter().find_map(|shape| button_center(&shape.shape));
        let notes: Vec<String> = effects.into_iter().filter_map(|effect| match effect {
            BackupHostEffect::RequestManualBackup { note } => Some(note),
            _ => None,
        }).collect();
        (hit, notes)
    };
    for (uid, submitted) in [(2, ""), (3, "OnlyForB")] {
        let mut s = BackupCenterState::default();
        let a = env.path(&format!("A-{uid}.xlsx"));
        let b = env.path(&format!("B-{uid}.xlsx"));
        let book_a = make_sample_book(1., "Alpha");
        let mut book_b = make_sample_book(3., "Beta");
        sheetcore::xlsx::save_atomic(&a, &book_a).unwrap();
        sheetcore::xlsx::save_atomic(&b, &book_b).unwrap();
        book_b.path = Some(b.clone());
        s.open_window(Some(BackupCenterTab::CurrentDoc), true, 0);
        for _ in 0..6 { assert!(draw(&mut s, 1, &a, vec![]).1.is_empty()); }
        assert!(draw(&mut s, 1, &a, vec![]).0.is_some());
        s.ui_state.manual_note = "OnlyForA".into();
        assert!(draw(&mut s, 1, &a, vec![]).1.is_empty());
        assert_eq!(s.ui_state.manual_note, "OnlyForA");
        s.close_window();
        s.open_window(Some(BackupCenterTab::CurrentDoc), true, 0);
        for _ in 0..6 { assert!(draw(&mut s, 1, &a, vec![]).1.is_empty()); }
        assert_eq!(s.ui_state.manual_note, "OnlyForA");
        s.close_window();
        s.open_window(Some(BackupCenterTab::CurrentDoc), true, 0);
        for _ in 0..6 { assert!(draw(&mut s, uid, &b, vec![]).1.is_empty()); }
        let inherited = s.ui_state.manual_note.clone();
        if !submitted.is_empty() { s.ui_state.manual_note = submitted.into(); }
        let pos = draw(&mut s, uid, &b, vec![]).0.expect("manual backup button");
        assert!(draw(&mut s, uid, &b, vec![Event::PointerMoved(pos)]).1.is_empty());
        let mut notes = Vec::new();
        for pressed in [true, false] {
            notes.extend(draw(&mut s, uid, &b, vec![Event::PointerButton {
                pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE,
            }]).1);
        }
        assert_eq!(notes.len(), 1);
        let note = notes.pop().unwrap();
        assert!(s.trigger_manual_backup(Some(&ctx), uid, "Beta".into(), &book_b, note.clone(), &prefs));
        let bid = doc_id_for_path(&b);
        let _ = poll_until_idle(&mut s, &ctx, Some(bid.clone()), Some(b), &prefs);
        let snapshots = vault.list_snapshots(&bid).unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].note, submitted);
        assert_eq!(note, submitted);
        assert!(inherited.is_empty() && s.ui_state.manual_note.is_empty());
        assert!(vault.list_snapshots(&doc_id_for_path(&a)).unwrap().is_empty());
    }
}

#[test]
fn legacy_preview_export_and_open_are_scoped_to_the_selected_book() {
    use sheetcore::backup::timeline;
    let env = TestEnv::new("qv-legacy");
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();
    let a = env.path("A.xlsx");
    let b = env.path("B.xlsx");
    let c = env.path("C.xlsx");
    let vault = Vault::open(storage_root().unwrap()).unwrap();
    for (idx, path, label) in [(1, &a, "Alpha"), (2, &b, "Beta"), (3, &c, "Gamma")] {
        let mut w = make_sample_book(idx as f64, label);
        sheetcore::xlsx::save_atomic(path, &w).unwrap();
        w.path = Some(path.clone());
        capture_history(&vault, idx, Some(path), &w);
    }
    drop(vault);
    let history = crate::version_history::storage_root().unwrap();
    let clock = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
    };
    let align = || {
        let ms = clock().subsec_millis();
        std::thread::sleep(Duration::from_millis((1010 - ms) as u64));
    };
    align();
    timeline::capture(&history, &a).unwrap();
    timeline::capture(&history, &b).unwrap();
    align();
    timeline::capture(&history, &c).unwrap();
    let version_of = |p: &std::path::Path| {
        timeline::list(&history, p)
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
    };
    let va = version_of(&a);
    let vb = version_of(&b);
    let vc = version_of(&c);
    assert_eq!(va.stamp, vb.stamp);
    assert_ne!(va.stamp, vc.stamp);
    let active = ActiveDocContext {
        has_active_doc: true,
        version: version(1),
        title: "A.xlsx".into(),
        path: Some(a.clone()),
        is_collab: false,
        is_busy: false,
        is_signed: false,
        requires_modify_password: false,
        is_encrypted: false,
        lacks_local_open_password: false,
        crash_orphans: &[],
        prefs: &prefs,
    };
    let aid = doc_id_for_path(&a);
    let poll = |s: &mut BackupCenterState| {
        poll_until_idle(s, &ctx, Some(aid.clone()), Some(a.clone()), &prefs)
    };
    let refresh = |s: &mut BackupCenterState| {
        s.trigger_refresh(Some(&ctx), Some(aid.clone()), Some(a.clone()), &prefs)
    };
    let act = |s: &mut BackupCenterState, ac: BackupCenterAction| {
        s.handle_ui_actions(&ctx, &active, Some(aid.clone()), vec![ac])
    };
    let select = |s: &mut BackupCenterState, id: &str| {
        s.ui_state.selected_doc_id = Some(id.to_owned());
        s.ui_state.selected_snap_key = None;
        act(s, BackupCenterAction::SelectDoc(id.to_owned()));
    };
    let mut s = BackupCenterState::default();
    s.open_window(Some(BackupCenterTab::AllBackups), true, 0);
    refresh(&mut s);
    poll(&mut s);
    assert_eq!(s.docs.len(), 3);
    select(&mut s, &aid);
    poll(&mut s);

    for (p, label) in [(&b, "Beta"), (&c, "Gamma")] {
        s.open_window(Some(BackupCenterTab::AllBackups), true, 0);
        refresh(&mut s);
        poll(&mut s);
        let id = doc_id_for_path(p);
        select(&mut s, &id);
        poll(&mut s);
        let item = s
            .selected_doc_snapshots
            .iter()
            .find(|i| i.doc_id == id && i.is_legacy_clv)
            .unwrap()
            .clone();
        let snap = item.snap_id.clone();
        assert_eq!(item.legacy_path.as_ref(), Some(p));
        let other_snap = s.current_doc_snapshots.iter()
            .find(|i| i.doc_id == aid && i.is_legacy_clv).unwrap().snap_id.clone();
        assert_ne!(snap, other_snap);
        let wrong = env.path("crossed.xlsx");
        assert!(!s.dispatch_export_snapshot(Some(&ctx), id.clone(), other_snap, true, wrong.clone()));
        assert!(!wrong.exists());
        s.ui_state.selected_snap_key = Some((id.clone(), snap.clone()));
        act(
            &mut s,
            BackupCenterAction::RequestPreview {
                doc_id: id.clone(),
                snap_id: snap.clone(),
                password: None,
            },
        );
        poll(&mut s);
        let prev = s.preview.as_ref().unwrap();
        assert_eq!(prev.doc_id, id);
        assert!(prev.error.is_none());
        assert_eq!(prev.rows[0][0], label);
        let dest = env.path(&format!("copy-{label}.xlsx"));
        assert!(s.dispatch_export_snapshot(
            Some(&ctx),
            id.clone(),
            snap.clone(),
            true,
            dest.clone()
        ));
        poll(&mut s);
        let copy = sheetcore::xlsx::load(&dest).unwrap();
        let direct = env.path(&format!("verify-{label}.xlsx"));
        version_of(p).export_new(&direct).unwrap();
        let expected = sheetcore::xlsx::load(&direct).unwrap();
        assert_eq!(expected.sheet(0).value(0, 0), Value::Text(label.into()));
        assert_eq!(copy.sheet(0).value(0, 0), expected.sheet(0).value(0, 0));
        let missing = env.path("missing.xlsx");
        assert!(!s.dispatch_export_snapshot(
            Some(&ctx),
            id.clone(),
            "absent-legacy-version".into(),
            true,
            missing.clone()
        ));
        assert!(!missing.exists());
        act(
            &mut s,
            BackupCenterAction::OpenAsNewTab {
                doc_id: id,
                snap_id: snap,
                is_legacy_clv: true,
                legacy_path: item.legacy_path.clone(),
            },
        );
        let tab = poll(&mut s)
            .into_iter()
            .find_map(|e| {
                if let BackupHostEffect::OpenNewTab { book, title, .. } = e {
                    Some((book, title))
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(tab.1, item.title);
        assert_eq!(tab.0.sheet(0).value(0, 0), expected.sheet(0).value(0, 0));
    }
}

#[test]
fn o09_timed_backup_760_detects_immediate_and_inflight_rotations_without_idle_repeats() {
    use crate::test_env::FixtureSheets;
    let env = TestEnv::new("o09-timed-angle");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    let mut prefs = UiPrefs::default();
    prefs.backup_enabled = true;
    prefs.backup_interval_secs = 60;
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    app.app.autosave = false;
    app.app.prefs = prefs.clone();
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(17, 12, image::Rgb([18u8, 56, 78]))
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    let bytes = out.into_inner();
    let sh = app.wb.fixture_sheet_mut(0);
    sh.pictures.push(sheetcore::pic::Picture {
        rect: (1, 4, 2, 5),
        part: sheetcore::pic_write::memory_part(&bytes, "png"),
        data: Some(std::sync::Arc::new(bytes)),
        ext: "png".into(),
        name: "o09".into(),
        ..Default::default()
    });
    sh.pictures_dirty = true;

    let uid = app.doc_uid;
    let (_, id) = app.app.backup_center.doc_key_and_id(uid, None);
    let pending = |app: &mut crate::SheetApp| {
        app.app.backup_center.set_worker_paused_for_test(Some(&ctx), true);
        app.app
            .backup_center
            .rewind_timed_tick_for_test(Duration::from_secs(300));
        app.tick_backup_center(&ctx);
        app.app.backup_center.is_busy()
    };
    let inspect = |app: &mut crate::SheetApp| {
        app.app
            .backup_center
            .set_worker_paused_for_test(Some(&ctx), false);
        let _ = poll_until_idle(&mut app.app.backup_center, &ctx, None, None, &prefs);
        let v = Vault::open(storage_root().unwrap()).unwrap();
        let snaps = v.list_snapshots(&id).unwrap();
        let f = v.materialize_to_temp(&id, &snaps[0].snap_id).unwrap();
        let wb = sheetcore::xlsx::load(f.path()).unwrap();
        (
            snaps.len(),
            wb.sheet(0).pictures[0].rot_deg,
            wb.sheet(0).value(0, 0),
        )
    };
    let mut seen = Vec::new();
    app.pic_rotate_90(0);
    assert!(app.wb.dirty);
    let before_rotation = app.doc_gen;
    assert!(pending(&mut app));
    assert_eq!(inspect(&mut app), (1, 90., Value::Empty));
    app.pic_rotate_90(0);
    assert_ne!(app.doc_gen, before_rotation);
    let queued = pending(&mut app);
    // Another rotation after dispatch must not be acknowledged by the older worker.
    app.pic_rotate_90(0);
    seen.push((queued, inspect(&mut app)));
    for _ in 0..2 {
        let queued = pending(&mut app);
        seen.push((queued, inspect(&mut app)));
    }
    crate::audit_history_tests::type_in(&mut app, 0, 0, "42");
    let queued = pending(&mut app);
    seen.push((queued, inspect(&mut app)));
    app.pic_rotate_90(0);
    app.open_in_new_tab(PathBuf::new());
    assert_ne!(app.doc_uid, uid);
    let queued = pending(&mut app);
    seen.push((queued, inspect(&mut app)));
    assert_eq!(
        seen,
        [
            (true, (2, 180., Value::Empty)),
            (true, (3, 270., Value::Empty)),
            (false, (3, 270., Value::Empty)),
            (true, (4, 270., Value::Number(42.))),
            (true, (5, 0., Value::Number(42.))),
        ]
    );
}

#[test]
fn o15_rekey_after_queued_post_save_moves_first_and_last_exactly_once() {
    let env = TestEnv::new("o15-queue-key");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut prefs = UiPrefs::default();
    prefs.backup_enabled = true;
    prefs.backup_on_save = true;
    let store = Vault::open(storage_root().unwrap()).unwrap();
    for (auto, chain) in [(false, false), (true, false), (true, true)] {
        let a = env.path(&format!("a-{auto}-{chain}.xlsx"));
        let b = env.path(&format!("b-{auto}-{chain}.xlsx"));
        let first = doc_id_for_path(&a);
        let last = doc_id_for_path(&b);
        capture_history(&store, 1, Some(&a), &make_sample_book(10., "First"));
        let mut current = make_sample_book(11., "Last");
        let receipt = sheetcore::xlsx::save_atomic_with_receipt(&a, &current).unwrap();
        receipt.adopt_document(&mut current, &a, true);
        let source = sheetcore::backup::vault::local_package_source_for_path(&current, &a).unwrap();
        let mut state = BackupCenterState::default();
        state.set_worker_paused_for_test(Some(&ctx), true);
        state.on_doc_saved_with_options(
            Some(&ctx),
            1,
            Some(a.clone()),
            a.clone(),
            &prefs,
            auto,
            Some(source),
            Some(sheetcore::backup::vault::workbook_fingerprint(&current)),
        );
        assert_eq!(state.pending_job_count_for_test(), 1);
        std::fs::rename(&a, &b).unwrap();
        state.on_doc_renamed(Some(&ctx), a.clone(), b.clone());
        assert_eq!(state.pending_job_count_for_test(), 2);
        let c = if chain {
            let c = env.path(&format!("c-{auto}.xlsx"));
            std::fs::rename(&b, &c).unwrap();
            state.on_doc_renamed(Some(&ctx), b.clone(), c.clone());
            c
        } else {
            b.clone()
        };
        // An unrelated newly created file must not be archived as a predecessor.
        sheetcore::xlsx::save_atomic(&a, &make_sample_book(99., "Other")).unwrap();
        let final_id = doc_id_for_path(&c);
        state.set_worker_paused_for_test(Some(&ctx), false);
        let _ = poll_until_idle(&mut state, &ctx, Some(final_id.clone()), Some(c.clone()), &prefs);
        let vals = |id: &str| {
            store
                .list_snapshots(id)
                .unwrap()
                .into_iter()
                .map(|s| {
                    let tmp = store.materialize_to_temp(id, &s.snap_id).unwrap();
                    let w = sheetcore::xlsx::load(tmp.path()).unwrap();
                    (w.sheet(0).value(0, 0), w.sheet(0).value(0, 1))
                })
                .collect::<Vec<_>>()
        };
        if chain {
            assert!(vals(&last).is_empty());
        }
        let pair = (vals(&first), vals(&final_id));
        assert!(store.list_snapshots(&final_id).unwrap().iter().all(|s| {
            s.original_path
                .as_deref()
                .is_some_and(|p| std::path::Path::new(p) == c)
        }));
        assert_eq!(
            sheetcore::xlsx::load(&a).unwrap().sheet(0).value(0, 1),
            Value::Number(99.)
        );
        assert_eq!(
            pair,
            (
                vec![],
                vec![
                    (Value::text("Last"), Value::Number(11.)),
                    (Value::text("First"), Value::Number(10.)),
                ]
            ),
            "auto={auto}"
        );
        assert_eq!(state.pending_job_count_for_test(), 0);
    }
}

#[test]
fn o15_rekey_838_never_captures_a_reused_path_as_the_unverified_prior_version() {
    let env = TestEnv::new("o15-reused");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut prefs = UiPrefs::default();
    prefs.backup_enabled = true;
    prefs.backup_on_save = true;
    let store = Vault::open(storage_root().unwrap()).unwrap();
    let mut seen = Vec::new();
    for auto in [false, true] {
        let a = env.path(&format!("a-{auto}.xlsx"));
        let b = env.path(&format!("b-{auto}.xlsx"));
        let mut state = BackupCenterState::default();
        let first = doc_id_for_path(&a);
        let next = doc_id_for_path(&b);
        capture_history(&store, 1, Some(&a), &make_sample_book(10., "First"));
        sheetcore::xlsx::save_atomic(&a, &make_sample_book(11., "Last")).unwrap();
        state.set_worker_paused_for_test(Some(&ctx), true);
        state.on_doc_saved_with_options(
            Some(&ctx),
            1,
            Some(a.clone()),
            a.clone(),
            &prefs,
            auto,
            None,
            None,
        );
        std::fs::rename(&a, &b).unwrap();
        state.on_doc_renamed(Some(&ctx), a.clone(), b.clone());
        sheetcore::xlsx::save_atomic(&a, &make_sample_book(99., "Not the source")).unwrap();
        state.set_worker_paused_for_test(Some(&ctx), false);
        let _ = poll_until_idle(&mut state, &ctx, Some(next.clone()), Some(b.clone()), &prefs);
        let past = store.list_snapshots(&next).unwrap();
        let count = store.list_snapshots(&first).unwrap().len();
        let mut values = Vec::new();
        for info in past {
            let copy = store.materialize_to_temp(&next, &info.snap_id).unwrap();
            values.push(sheetcore::xlsx::load(copy.path()).unwrap().sheet(0).value(0, 1));
        }
        assert_eq!(state.pending_job_count_for_test(), 0);
        seen.push((
            count,
            values,
            state.last_feedback_for_test().is_some_and(|(_, error)| error),
        ));
    }
    assert_eq!(seen, vec![(0, vec![Value::Number(10.)], true); 2]);
}

#[cfg(windows)]
#[test]
fn o15_rekey_838_held_manifest_refuses_the_group_and_can_retry_exactly_once() {
    let env = TestEnv::new("o15-held");
    let a = env.path("before.xlsx");
    let b = env.path("after.xlsx");
    let store = Vault::open(storage_root().unwrap()).unwrap();
    let first = capture_history(&store, 1, Some(&a), &make_sample_book(10., "First"));
    let _last = capture_history(&store, 1, Some(&a), &make_sample_book(11., "Last"));
    let pin = store.hold_verified_snapshot(&first).unwrap();
    let dest = doc_id_for_path(&b);
    let result = store.rekey_path(&a, &b, "after.xlsx");
    let old_count = store.list_snapshots(&first.doc_id).unwrap().len();
    let new_count = store.list_snapshots(&dest).unwrap().len();
    let still_readable = store.materialize_to_temp(&first.doc_id, &first.snap_id).is_ok();
    drop(pin);
    assert!(result.is_err() && still_readable);
    assert_eq!((old_count, new_count), (2, 0));
    assert_eq!(
        store.rekey_path(&a, &b, "after.xlsx").unwrap(),
        Some(dest.clone())
    );
    assert!(store.rekey_path(&a, &b, "after.xlsx").unwrap().is_none());
    assert!(store.list_snapshots(&first.doc_id).unwrap().is_empty());
    assert_eq!(store.list_snapshots(&dest).unwrap().len(), 2);
}

#[cfg(windows)]
#[test]
fn o13_held_orphan_remains_readable_and_retryable_after_single_or_bulk_delete() {
    use std::os::windows::fs::OpenOptionsExt;
    let env = TestEnv::new("o13-held-orphan");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    app.app.autosave = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;
    for (i, all) in [false, true].into_iter().enumerate() {
        let uid = 33291 + i as u64;
        let mut entry = recovery::build_entry(uid, "only", None, false);
        entry.pid = 0;
        entry.token = recovery::make_token(0, uid);
        assert!(entry.snapshot_path().starts_with(env.profile()));
        recovery::write_recovery_snapshot(&entry, &make_sample_book(42., "only")).unwrap();
        app.app.recovery_orphans = vec![entry.clone()];
        let action = || {
            if all {
                BackupHostEffect::ClearAllCrashDrafts(vec![CrashDraftItem {
                    token: entry.token.clone(),
                    title: entry.title.clone(),
                    original_path: entry.original_path.clone(),
                    ext: entry.ext.clone(),
                    saved_unix_secs: entry.saved_unix_secs,
                    backup_draft_id: entry.backup_draft_id,
                    ..Default::default()
                }])
            } else {
                BackupHostEffect::DeleteCrashDraft {
                    token: entry.token.clone(),
                }
            }
        };
        let pin = std::fs::File::options()
            .read(true)
            .share_mode(3)
            .open(entry.snapshot_path())
            .unwrap();
        app.apply_backup_host_effects(&ctx, vec![action()]);
        drop(pin);
        assert!(
            entry.snapshot_path().is_file() && entry.meta_path().is_file(),
            "all={all}"
        );
        assert!(
            app.app
                .backup_center
                .last_feedback_for_test()
                .is_some_and(|(_, err)| err)
        );
        assert!(app.app.recovery_orphans.iter().any(|e| e.token == entry.token));
        assert!(
            recovery::scan_orphaned_entries()
                .iter()
                .any(|e| e.token == entry.token)
        );
        let recovery::LoadRecoveryOutcome::Ready(wb) = recovery::load_recovery_workbook(&entry, None).unwrap()
        else {
            panic!("load draft")
        };
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(42.));
        drop(wb);
        app.apply_backup_host_effects(&ctx, vec![action()]);
        assert!(
            app.app
                .backup_center
                .last_feedback_for_test()
                .is_some_and(|(_, err)| !err)
        );
        assert!(app.app.recovery_orphans.is_empty());
        for p in [entry.snapshot_path(), entry.wal_path(), entry.meta_path()] {
            assert!(!p.try_exists().unwrap(), "{}", p.display());
        }
    }
}

mod o05_shapes {
    use super::*;
    use egui::{Event, Key, Modifiers, PointerButton, ViewportCommand, ViewportId};
    use crate::SheetApp;

    fn frame(a:&mut SheetApp,c:&egui::Context,events:Vec<Event>,close:bool)->egui::FullOutput {
        let mut input=egui::RawInput {
            screen_rect:Some(Rect::from_min_size(egui::Pos2::ZERO,Vec2::new(1440.,900.))),
            events,..Default::default()
        };
        if close {
            input.viewports.get_mut(&ViewportId::ROOT).unwrap().events.push(egui::ViewportEvent::Close);
        }
        let mut f=eframe::Frame::_new_kittest();
        c.run(input,|ctx| eframe::App::update(a,ctx,&mut f))
    }

    fn key(k:Key,p:bool)->Event {
        Event::Key { key:k,pressed:p,repeat:false,physical_key:None,modifiers:Modifiers::NONE }
    }

    fn setup(c:&egui::Context,file:Option<&std::path::Path>)->Box<SheetApp> {
        crate::install_fonts(c);
        let mut a=SheetApp::new_with_context(c,None);
        a.workspace.has_open_workbook=true;
        a.workspace.show_start=false;
        a.app.autosave=false;
        a.app.prefs.backup_enabled=false;
        a.doc.collab.auto_share=false;
        a.app.prefs.name_onboarded=true;
        a.app.prefs.user_name="示例".into();
        a.app.my_name="示例".into();
        a.wb=make_sample_book(15.,"当前");
        let mut tb=SheetApp::tb_build_default_shape(sheetcore::textbox::ShapeKind::Rect,3,1);
        tb.from=(2,0,4,0);
        tb.to=(6,0,12,0);
        tb.text="原文".into();
        a.wb.sheets[0].textboxes.push(tb);
        a.wb.sheets[0].textboxes_dirty=true;
        if let Some(path)=file {
            sheetcore::xlsx::save_atomic(path,&a.wb).unwrap();
            a.wb=sheetcore::xlsx::load(path).unwrap();
            assert!(!a.wb.dirty);
        }
        for _ in 0..3 { let _=frame(&mut a,c,vec![],false); }
        assert_eq!(a.wb.sheet(0).textboxes[0].text,"原文");
        a
    }

    fn click(a:&mut SheetApp,c:&egui::Context,pos:egui::Pos2) {
        let event=|pressed|Event::PointerButton {
            pos,button:PointerButton::Primary,pressed,modifiers:Modifiers::NONE
        };
        let _=frame(a,c,vec![Event::PointerMoved(pos)],false);
        for p in [true,false] { let _=frame(a,c,vec![event(p)],false); }
        let _=frame(a,c,vec![],false);
    }

    fn commit_outside(a:&mut SheetApp,c:&egui::Context) {
        let g=a.interaction.last_grid_hit.as_ref().unwrap();
        let outside=g.rect.min+g.header+egui::vec2(10.,12.);
        click(a,c,outside);
        assert!(a.interaction.tb_inline_edit.is_none());
        assert_eq!(a.wb.sheet(0).textboxes[0].text,"原文新文字");
    }

    fn type_draft(a:&mut SheetApp,c:&egui::Context) {
        let _=frame(a,c,vec![],false);
        let g=a.interaction.last_grid_hit.as_ref().unwrap();
        let pos=g.rect.min+g.header+egui::vec2(a.wb.sheet(0).cols.pos(4)+12.,a.wb.sheet(0).rows.pos(7)+10.);
        click(a,c,pos);
        assert_eq!(a.tb_selected_indices(),vec![0]);
        for p in [true,false] { let _=frame(a,c,vec![key(Key::F2,p)],false); }
        let _=frame(a,c,vec![],false);
        assert!(a.interaction.tb_inline_edit.is_some());
        let generation=a.doc_gen;
        let _=frame(a,c,vec![Event::Text("新文字".into())],false);
        let _=frame(a,c,vec![],false);
        assert_eq!(a.doc_gen,generation);
        assert_eq!(a.wb.sheet(0).textboxes[0].text,"原文");
        assert_eq!(a.interaction.tb_inline_edit.as_ref().unwrap().1,"原文新文字");
    }

    #[test]
    fn o05_f2_text_on_clean_book_must_block_close_or_commit_and_prompt() {
        let env=TestEnv::new("o05-shape-window-close");
        env.sc("SC_AUTO_SHARE","0");
        for state in ["escape","committed","draft"] {
            let c=egui::Context::default();
            let path=env.path(&format!("shape-{state}.xlsx"));
            let mut a=setup(&c,Some(&path));
            let doc=a.doc_uid;
            let depth=a.undo.depth().0;
            type_draft(&mut a,&c);
            if state=="escape" {
                for p in [true,false] { let _=frame(&mut a,&c,vec![key(Key::Enter,p)],false); }
                assert!(a.interaction.tb_inline_edit.as_ref().unwrap().1.contains('\n'));
                assert_eq!(a.wb.sheet(0).textboxes[0].text,"原文");
                assert_eq!(a.undo.depth().0,depth);
                for p in [true,false] { let _=frame(&mut a,&c,vec![key(Key::Escape,p)],false); }
                assert!(a.interaction.tb_inline_edit.is_none());
                assert!(!a.wb.dirty);
            } else if state=="committed" {
                commit_outside(&mut a,&c);
                assert!(a.wb.dirty);
            }
            let out=frame(&mut a,&c,vec![],true);
            let commands=&out.viewport_output[&ViewportId::ROOT].commands;
            assert_eq!(a.doc_uid,doc);
            if state=="escape" {
                assert!(!commands.iter().any(|x|matches!(x,ViewportCommand::CancelClose)));
                assert_eq!(a.undo.depth().0,depth);
            } else {
                assert!(commands.iter().any(|x|matches!(x,ViewportCommand::CancelClose)));
                assert!(!commands.iter().any(|x|matches!(x,ViewportCommand::Close)));
                if let Some((_,text,_))=&a.interaction.tb_inline_edit {
                    assert_eq!(state,"draft");
                    assert_eq!(text,"原文新文字");
                    assert_eq!(a.undo.depth().0,depth);
                    assert!(!a.workspace.save_all_before_exit);
                } else {
                    assert!(a.wb.dirty);
                    assert_eq!(a.workspace.tab_close_confirm,Some(doc));
                    assert_eq!(a.wb.sheet(0).textboxes[0].text,"原文新文字");
                    assert_eq!(a.undo.depth().0,depth+1);
                }
            }
            assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).textboxes[0].text,"原文");
        }
    }

    #[test]
    fn o05_restore_does_not_drop_a_late_shape_draft_or_retire_recovery() {
        let env=TestEnv::new("o05-shape-restore");
        env.sc("SC_AUTO_SHARE","0");
        let v=Vault::open(storage_root().unwrap()).unwrap();
        for (disk,committed) in [(false,true),(true,true),(false,false),(true,false)] {
            let c=egui::Context::default();
            let file=disk.then(||env.path(&format!("current-{committed}.xlsx")));
            let mut a=setup(&c,file.as_deref());
            let doc=a.doc_uid;
            let snap=capture_history(&v,a.app.backup_center.draft_id(doc),file.as_deref(),&make_sample_book(10.,"旧"));
            a.sel=(0,1);
            a.sel_end=a.sel;
            a.begin_edit(Some("20".into()));
            assert!(a.commit_edit(None));
            let before=a.doc_gen;
            a.app.backup_center.open_window(None,true,0);
            a.app.backup_center.set_worker_paused_for_test(Some(&c),true);
            a.apply_backup_host_effects(&c,vec![BackupHostEffect::RequestRestoreCurrent {
                doc_id:snap.doc_id,snap_id:snap.snap_id,password:None,
            }]);
            assert!(a.app.backup_center.restoring);
            a.app.backup_center.close_window();
            type_draft(&mut a,&c);
            if committed { commit_outside(&mut a,&c); }
            let gen_after=a.doc_gen;
            let depth=a.undo.depth();
            assert_eq!(gen_after!=before,committed);
            a.app.recovery_saved_gen.insert(doc,before);
            a.app.recovery_inflight_gen.insert(doc,gen_after);
            a.app.backup_center.set_worker_paused_for_test(Some(&c),false);
            wait_for_restore(&mut a,&c);
            assert_eq!(a.doc_uid,doc);
            assert_eq!(a.doc_gen,gen_after);
            assert!(a.wb.dirty);
            assert!(!a.app.backup_center.restoring);
            assert_eq!(a.undo.depth(),depth);
            assert_eq!(a.wb.sheet(0).value(0,1),Value::Number(20.));
            assert_eq!(a.wb.sheet(0).textboxes[0].text,if committed {"原文新文字"} else {"原文"});
            assert_eq!(a.interaction.tb_inline_edit.as_ref().map(|x|x.1.as_str()),
                       (!committed).then_some("原文新文字"));
            assert_eq!(a.app.recovery_saved_gen.get(&doc),Some(&before));
            assert_eq!(a.app.recovery_inflight_gen.get(&doc),Some(&gen_after));
            if let Some(path)=file {
                assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0,1),Value::Number(15.));
                assert!(a.tasks.open_rx.is_none());
            }
        }
    }
}

#[cfg(test)]
mod m5p2c_o_backup;
