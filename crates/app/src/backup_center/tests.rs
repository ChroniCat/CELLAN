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
    ActiveDocContext, BackupCenterState, BackupHostEffect, TimedBackupCandidate, storage_root, ui,
};
use crate::recovery;
use crate::test_env::TestEnv;
use crate::theme;
use crate::ui_prefs::UiPrefs;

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
        all.extend(batch);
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
    let untitled_id = doc_id_for_untitled("12");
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
    let old_id = doc_id_for_untitled("77");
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
        31,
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
                doc_uid,
                path: reloaded,
                pre_restore_snap_id,
                password,
            } => {
                assert_eq!(doc_uid, 31);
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
        active_doc_is_collab: true,
        active_doc_busy: false,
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

    for th in [theme::AppTheme::Light, theme::AppTheme::Dark, theme::AppTheme::HighContrast] {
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
            assert!(joined.contains("本地备份中心"), "missing title on {tab:?}: {joined}");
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

    // Verify ActiveDocContext + BackupCenterState::show_window smoke works cleanly.
    let prefs = UiPrefs::default();
    let mut state = BackupCenterState::default();
    state.open_window(Some(BackupCenterTab::Settings), false, 0);
    let active = ActiveDocContext {
        has_active_doc: false,
        doc_uid: 1,
        title: String::new(),
        path: None,
        is_collab: false,
        is_busy: false,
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
        doc_uid: 51,
        title: "secret.xlsx".into(),
        path: Some(path.clone()),
        is_collab: false,
        is_busy: false,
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
    let mut v2 = make_sample_book(999.0, "加密改动");
    v2.encryption = v1.encryption.clone();
    sheetcore::xlsx::save(&path, &v2).unwrap();
    v2.path = Some(path.clone());
    assert!(state.dispatch_restore_to_current(
        Some(&ctx),
        51,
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
        doc_uid: 88,
        title: "未命名.xlsx".into(),
        path: None,
        is_collab: false,
        is_busy: false,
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
