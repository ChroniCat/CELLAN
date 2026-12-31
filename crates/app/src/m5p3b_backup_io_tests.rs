#![cfg(test)]

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::path::Path;
use std::time::{Duration, Instant};

use eframe::egui::{self, Vec2};
use sheetcore::backup::timeline;
use sheetcore::backup::vault::{
    BackupTrigger, CaptureFileRequest, DocKey, Vault, saved_doc_id_for_path, saved_doc_path,
};
use sheetcore::dv::{DataValidation, DvKind};
use sheetcore::{Cell, Sheet, Value, Workbook};

use crate::SheetApp;
use crate::backup_center::{self, BackupCenterState};
use crate::doc_session::{SheetViewState, TabSlot};
use crate::open_positions::{self, WorkbookPosition};
use crate::test_env::TestEnv;
use crate::ui_prefs::UiPrefs;

fn poll_backup_idle(state: &mut BackupCenterState, ctx: &egui::Context, prefs: &UiPrefs) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while state.is_busy() {
        let _ = state.poll_worker(Some(ctx), None, None, prefs);
        assert!(
            Instant::now() < deadline,
            "backup center worker did not become idle in time"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_open(app: &mut SheetApp) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while (app.tasks.open_rx.is_some()
        || app.workspace.tabs.iter().any(|t| {
            matches!(t, TabSlot::Parked(doc) if doc.core.tasks.open_rx.is_some())
        }))
        && Instant::now() < deadline
    {
        app.poll_open();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.tasks.open_rx.is_none(), "active open did not finish");
    assert!(
        !app.workspace.tabs.iter().any(|t| {
            matches!(t, TabSlot::Parked(doc) if doc.core.tasks.open_rx.is_some())
        }),
        "parked open did not finish"
    );
}

fn wait_app_backup_idle(app: &mut SheetApp, ctx: &egui::Context) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.app.backup_center.is_busy() {
        app.tick_backup_center(ctx);
        assert!(
            Instant::now() < deadline,
            "app backup center did not become idle in time"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn write_positions_store_json(store_path: &Path, entries: &[WorkbookPosition]) {
    let payload = serde_json::json!({
        "version": 1u32,
        "entries": entries,
    });
    let bytes = serde_json::to_vec(&payload).unwrap();
    if let Some(parent) = store_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    sheetcore::atomic_file::write(store_path, &bytes).unwrap();
}

fn read_positions_store_keys(store_path: &Path) -> HashSet<String> {
    let raw = std::fs::read_to_string(store_path).unwrap();
    let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
    val["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .filter_map(|e| e["path_key"].as_str().map(str::to_owned))
        .collect()
}

// ============================================================================
// #741 — Raw-copy save-as for history/snapshots/zero-delta drafts rejects
//        mismatched extensions while preserving no-clobber on matching copies
// ============================================================================

#[test]
fn m5p3b_741_raw_copy_exports_reject_mismatched_extension_and_preserve_noclobber() {
    let env = TestEnv::new("m5p3b-741-raw-copy-ext");
    let src_xlsx = env.path("ledger.xlsx");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::text("orig-741"),
            formula: None,
        },
    );
    sheetcore::xlsx::save_atomic(&src_xlsx, &wb).unwrap();
    let orig_bytes = std::fs::read(&src_xlsx).unwrap();

    // 1. Timeline (`Version::export_new`) raw copy.
    let hist_root = crate::version_history::storage_root().expect("isolated history root");
    timeline::capture(&hist_root, &src_xlsx).unwrap();
    let versions = timeline::list(&hist_root, &src_xlsx).unwrap();
    assert_eq!(versions.len(), 1);

    let ok_hist = env.path("hist-copy.xlsx");
    versions[0].export_new(&ok_hist).unwrap();
    assert_eq!(std::fs::read(&ok_hist).unwrap(), orig_bytes);
    assert!(
        versions[0].export_new(&ok_hist).is_err(),
        "no-clobber must still refuse overwriting an existing .xlsx copy"
    );
    for bad_name in ["hist-copy.xls", "hist-copy.csv"] {
        let bad_dest = env.path(bad_name);
        assert!(
            versions[0].export_new(&bad_dest).is_err(),
            "timeline raw-copy export must reject mismatched extension {bad_name}"
        );
        assert!(
            !bad_dest.exists(),
            "rejected timeline export must not create {bad_name}"
        );
    }

    // 2. Backup Vault (`Vault::export_snapshot`) raw copy.
    let vault_root = backup_center::storage_root().expect("isolated backup root");
    let vault = Vault::open(vault_root).unwrap();
    let snap_meta = vault
        .capture_file(CaptureFileRequest {
            source_path: src_xlsx.clone(),
            doc_key: DocKey::Path(saved_doc_path(&src_xlsx)),
            title: "ledger.xlsx".into(),
            original_path: Some(src_xlsx.clone()),
            ext: Some("xlsx".into()),
            trigger: BackupTrigger::Manual,
            note: String::new(),
            is_unsigned_draft: false,
            load_incomplete: false,
            sheet_names: vec!["Sheet1".into()],
        })
        .unwrap()
        .meta()
        .clone();

    let ok_vault = env.path("vault-copy.xlsx");
    vault
        .export_snapshot(&snap_meta.doc_id, &snap_meta.snap_id, &ok_vault)
        .unwrap();
    assert_eq!(
        sheetcore::xlsx::load(&ok_vault).unwrap().sheet(0).value(0, 0),
        Value::text("orig-741")
    );
    assert!(
        vault
            .export_snapshot(&snap_meta.doc_id, &snap_meta.snap_id, &ok_vault)
            .is_err(),
        "no-clobber must still refuse overwriting an existing vault export"
    );
    for bad_name in ["vault-copy.xls", "vault-copy.csv"] {
        let bad_dest = env.path(bad_name);
        assert!(
            vault
                .export_snapshot(&snap_meta.doc_id, &snap_meta.snap_id, &bad_dest)
                .is_err(),
            "vault raw-copy export must reject mismatched extension {bad_name}"
        );
        assert!(
            !bad_dest.exists(),
            "rejected vault export must not create {bad_name}"
        );
    }

    // 3. Backup Center worker dispatch for both vault and legacy `.clv` snapshots.
    let ctx = egui::Context::default();
    let prefs = UiPrefs::default();
    let doc_id = saved_doc_id_for_path(&src_xlsx);
    let mut state = BackupCenterState::default();
    state.trigger_refresh(Some(&ctx), Some(doc_id.clone()), Some(src_xlsx.clone()), &prefs);
    poll_backup_idle(&mut state, &ctx, &prefs);

    let legacy_snap_id = format!("legacy:{doc_id}:{}", versions[0].id());
    for (snap_id, is_legacy, bad_name) in [
        (snap_meta.snap_id.clone(), false, "bc-vault.xls"),
        (legacy_snap_id, true, "bc-legacy.xls"),
    ] {
        let bad_dest = env.path(bad_name);
        let _ = state.dispatch_export_snapshot(
            Some(&ctx),
            doc_id.clone(),
            snap_id,
            is_legacy,
            bad_dest.clone(),
        );
        poll_backup_idle(&mut state, &ctx, &prefs);
        assert!(
            !bad_dest.exists(),
            "backup center export must not create mismatched file {bad_name}"
        );
        assert!(
            state.last_feedback_for_test().is_some_and(|(_, is_err)| is_err),
            "backup center must report error feedback for mismatched export {bad_name}"
        );
    }

    // 4. Backup Center zero-delta crash draft export.
    let mut entry = crate::recovery::build_entry(7410, "draft.xlsx", None, false);
    entry.pid = 0;
    entry.token = crate::recovery::make_token(0, 7410);
    crate::recovery::write_recovery_snapshot(&entry, &wb).unwrap();

    let ok_draft = env.path("draft-ok.xlsx");
    assert!(state.dispatch_export_crash_draft(Some(&ctx), &entry, ok_draft.clone()));
    poll_backup_idle(&mut state, &ctx, &prefs);
    assert_eq!(
        sheetcore::xlsx::load(&ok_draft).unwrap().sheet(0).value(0, 0),
        Value::text("orig-741")
    );
    for bad_name in ["draft-bad.xls", "draft-bad.csv"] {
        let bad_dest = env.path(bad_name);
        let _ = state.dispatch_export_crash_draft(Some(&ctx), &entry, bad_dest.clone());
        poll_backup_idle(&mut state, &ctx, &prefs);
        assert!(
            !bad_dest.exists(),
            "zero-delta crash draft export must not create mismatched file {bad_name}"
        );
        assert!(
            state.last_feedback_for_test().is_some_and(|(_, is_err)| is_err),
            "backup center must report error feedback for mismatched draft export {bad_name}"
        );
    }
}

// ============================================================================
// #776 — Returning an inactive sheet with non-A1 file view back to A1 / (0, 0)
//        keeps an explicit override entry so reopen does not snap back to B50
// ============================================================================

#[test]
fn m5p3b_776_inactive_sheet_reset_to_a1_overrides_file_view_on_reopen() {
    let env = TestEnv::new("m5p3b-776-a1-revert");

    // 1. Workbook whose Sheet 0 has embedded file view at B50 (49, 1) with non-zero scroll.
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Ledger".into();
    wb.sheets[0].open_active_cell = Some((49, 1));
    wb.sheets[0].open_top_left = Some((40, 0));
    wb.sheets.push(Sheet::new("Summary"));
    let path = env.path("b50_book.xlsx");
    wb.path = Some(path.clone());
    let id0 = wb.sheets[0].identity;

    // User moved Sheet 0 back to A1 / scroll(0, 0), then switched to Sheet 1 at (1, 2).
    let sheet_views = HashMap::from([(
        id0,
        SheetViewState {
            sel: (0, 0),
            sel_end: (0, 0),
            scroll: Vec2::ZERO,
            ..Default::default()
        },
    )]);
    let captured =
        open_positions::capture_from_doc(&wb, 1, (1, 2), Vec2::ZERO, &sheet_views, false)
            .expect("capture position for saved workbook");
    assert_eq!(
        captured.sheet_positions.len(),
        1,
        "inactive sheet reset to A1 must retain override entry when file view is non-A1"
    );
    assert_eq!(captured.sheet_positions[0].sel, (0, 0));
    assert!(captured.sheet_positions[0].scroll_x < 0.5 && captured.sheet_positions[0].scroll_y < 0.5);

    open_positions::save_position(captured);
    let local = open_positions::lookup(&path).expect("saved local position");
    let resolved = open_positions::resolve_open_view(&wb, 0, Some(&local));
    assert_eq!(resolved.sheet_idx, 1);
    assert_eq!(resolved.sel, (1, 2));
    let restored_s0 = resolved
        .sheet_views
        .get(&id0)
        .expect("resolved view must contain A1 override for Sheet 0");
    assert_eq!(
        restored_s0.sel,
        (0, 0),
        "reopen must preserve Sheet 0 at A1 instead of snapping back to file's B50"
    );
    assert!(
        restored_s0.scroll.x < 0.5 && restored_s0.scroll.y < 0.5,
        "reopen must keep Sheet 0 scroll at (0, 0), got {:?}",
        restored_s0.scroll
    );

    // 2. Active sheet returned to A1 / (0, 0) also must not leave stale B50 in sheet_views.
    let active_a1 =
        open_positions::capture_from_doc(&wb, 0, (0, 0), Vec2::ZERO, &HashMap::new(), false)
            .expect("capture active A1 position");
    let resolved_active = open_positions::resolve_open_view(&wb, 0, Some(&active_a1));
    assert_eq!(resolved_active.sheet_idx, 0);
    assert_eq!(resolved_active.sel, (0, 0));
    assert!(
        resolved_active
            .sheet_views
            .get(&id0)
            .is_none_or(|v| v.sel == (0, 0) && v.scroll.x < 0.5 && v.scroll.y < 0.5),
        "active sheet returned to A1 must not keep stale B50 entry in sheet_views"
    );

    // 3. Control: file whose Sheet 0 was already default A1 / (0, 0) omits redundant entry.
    let mut wb_default = Workbook::new_blank();
    wb_default.sheets[0].name = "DefaultA1".into();
    wb_default.sheets.push(Sheet::new("Other"));
    wb_default.path = Some(env.path("default_a1.xlsx"));
    let default_id0 = wb_default.sheets[0].identity;
    let default_views = HashMap::from([(
        default_id0,
        SheetViewState {
            sel: (0, 0),
            sel_end: (0, 0),
            scroll: Vec2::ZERO,
            ..Default::default()
        },
    )]);
    let captured_default = open_positions::capture_from_doc(
        &wb_default,
        1,
        (1, 2),
        Vec2::ZERO,
        &default_views,
        false,
    )
    .expect("capture default-A1 workbook");
    assert!(
        captured_default.sheet_positions.is_empty(),
        "sheet already at default A1 in file should not emit redundant override"
    );
}

// ============================================================================
// #777 — Cross-process concurrent saves and renames of workbook-positions.json
//        serialize on a lock file and merge entries instead of clobbering
// ============================================================================

#[test]
fn m5p3b_777_concurrent_cross_process_save_and_rename_preserve_all_entries() {
    let env = TestEnv::new("m5p3b-777-pos-concurrency");
    let app_dir = crate::update::app_dir_opt().expect("isolated app_dir");
    std::fs::create_dir_all(&app_dir).unwrap();
    let store_path = app_dir.join("workbook-positions.json");
    let lock_path = app_dir.join("workbook-positions.lock");

    let make_pos = |path: &Path, row: u32, ts: u64| WorkbookPosition {
        path_key: open_positions::position_key(path).unwrap(),
        active_sheet_name: "Sheet1".into(),
        sel: (row, 1),
        scroll_x: 0.0,
        scroll_y: (row as f32) * 20.0,
        sheet_positions: Vec::new(),
        updated_at: ts,
    };

    let path_a = env.path("file-A.xlsx");
    let path_b = env.path("file-B.xlsx");
    let path_c = env.path("file-C.xlsx");
    let path_a2 = env.path("file-A-renamed.xlsx");
    let pos_a = make_pos(&path_a, 10, 1_000);
    let pos_b = make_pos(&path_b, 20, 1_001);
    let pos_c = make_pos(&path_c, 30, 1_002);

    // 1. Peer holds `workbook-positions.lock` mid-transaction while saving file-A;
    //    our `save_position(pos_b)` must wait for the lock, reload file-A, and preserve both.
    let guard = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    guard.lock().unwrap();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let pos_b_worker = pos_b.clone();
    std::thread::scope(|scope| {
        let handle = env.spawn_scoped(scope, move || {
            let _ = started_tx.send(());
            open_positions::save_position(pos_b_worker);
        });
        started_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(80));
        write_positions_store_json(&store_path, &[pos_a.clone()]);
        drop(guard);
        handle.join().unwrap();
    });
    let keys_after_save = read_positions_store_keys(&store_path);
    assert!(
        keys_after_save.contains(&pos_a.path_key) && keys_after_save.contains(&pos_b.path_key),
        "concurrent save must preserve both file-A and file-B entries, got {keys_after_save:?}"
    );

    // 2. Peer holds `workbook-positions.lock` while adding file-C;
    //    concurrent `rename_path(file-A -> file-A-renamed)` must preserve file-C and migrate file-A.
    let guard2 = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    guard2.lock().unwrap();
    let (started2_tx, started2_rx) = std::sync::mpsc::channel();
    let old_a = path_a.clone();
    let new_a2 = path_a2.clone();
    std::thread::scope(|scope| {
        let handle = env.spawn_scoped(scope, move || {
            let _ = started2_tx.send(());
            open_positions::rename_path(&old_a, &new_a2);
        });
        started2_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(80));
        write_positions_store_json(&store_path, &[pos_a.clone(), pos_b.clone(), pos_c.clone()]);
        drop(guard2);
        handle.join().unwrap();
    });
    let key_a2 = open_positions::position_key(&path_a2).unwrap();
    let keys_after_rename = read_positions_store_keys(&store_path);
    assert!(
        !keys_after_rename.contains(&pos_a.path_key)
            && keys_after_rename.contains(&key_a2)
            && keys_after_rename.contains(&pos_b.path_key)
            && keys_after_rename.contains(&pos_c.path_key),
        "concurrent rename must migrate file-A -> file-A-renamed without losing file-C: {keys_after_rename:?}"
    );

    // 3. Same-length, same-mtime external update must still be reloaded under lock before merging.
    let path_x = env.path("file-X.xlsx");
    let key_x = open_positions::position_key(&path_x).unwrap();
    let prev_mtime = std::fs::metadata(&store_path).unwrap().modified().unwrap();
    let prev_text = std::fs::read_to_string(&store_path).unwrap();
    let old_json_key = serde_json::to_string(&pos_b.path_key).unwrap();
    let new_json_key = serde_json::to_string(&key_x).unwrap();
    let swapped = prev_text.replace(&old_json_key, &new_json_key);
    assert_ne!(swapped, prev_text);
    assert_eq!(swapped.len(), prev_text.len());
    std::fs::write(&store_path, swapped.as_bytes()).unwrap();
    OpenOptions::new()
        .write(true)
        .open(&store_path)
        .unwrap()
        .set_modified(prev_mtime)
        .unwrap();

    let path_d = env.path("file-D.xlsx");
    let pos_d = make_pos(&path_d, 40, 1_003);
    open_positions::save_position(pos_d.clone());
    let keys_after_same_stamp = read_positions_store_keys(&store_path);
    assert!(
        keys_after_same_stamp.contains(&key_x) && keys_after_same_stamp.contains(&pos_d.path_key),
        "same-size/same-mtime external entry must not be lost by stale FileStamp cache: {keys_after_same_stamp:?}"
    );
}

// ============================================================================
// #849 — PDF export refuses overwriting any currently open workbook path
// ============================================================================

#[test]
fn m5p3b_849_pdf_export_refuses_to_overwrite_open_workbook_path() {
    let env = TestEnv::new("m5p3b-849-pdf-open-wb");
    env.sc("SC_AUTO_SHARE", "0");

    let parked_path = env.path("parked_ledger.xlsx");
    let open_path = env.path("active_ledger.xlsx");
    for (p, n) in [(&parked_path, 456.0), (&open_path, 123.0)] {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(n),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(p, &wb).unwrap();
    }
    let parked_bytes = std::fs::read(&parked_path).unwrap();
    let open_bytes = std::fs::read(&open_path).unwrap();

    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.doc.collab.auto_share = false;

    app.open_path(parked_path.clone());
    wait_for_open(&mut app);
    app.open_in_new_tab(open_path.clone());
    wait_for_open(&mut app);
    assert_eq!(app.wb.path.as_deref(), Some(open_path.as_path()));

    // 1. Dialog target selection must reject an open workbook path before overwriting.
    assert!(
        crate::doc_io::export_import::selected_export_target(&mut *app, &open_path).is_none(),
        "selected_export_target must reject the active open workbook path"
    );
    assert!(
        crate::doc_io::export_import::selected_export_target(&mut *app, &parked_path).is_none(),
        "selected_export_target must reject a parked tab's open workbook path"
    );

    // 2. Direct / headless PDF export to active or parked open workbook must refuse.
    app.export_pdf_to(&open_path);
    assert_eq!(
        std::fs::read(&open_path).unwrap(),
        open_bytes,
        "PDF export must not overwrite the currently open workbook"
    );
    assert!(sheetcore::xlsx::load(&open_path).is_ok());

    app.export_pdf_to(&parked_path);
    assert_eq!(
        std::fs::read(&parked_path).unwrap(),
        parked_bytes,
        "PDF export must not overwrite a parked open workbook"
    );
    assert!(sheetcore::xlsx::load(&parked_path).is_ok());

    // 3. Background `OutputJobs::start_pdf` must also refuse overwriting `wb.path`.
    let target = sheetcore::xlsx::SaveTarget::capture_deferred(&open_path).unwrap();
    let pack = crate::print_studio::build_pdf_font_pack().unwrap();
    let started = app.app.outputs.start_pdf(
        app.doc_uid,
        app.wb.clone(),
        target,
        crate::output_jobs::PdfScope::Sheet(0, None),
        Some(pack),
    );
    if started.is_ok() {
        let res = app
            .app
            .outputs
            .take_pdf_receiver()
            .recv_timeout(Duration::from_secs(30))
            .unwrap();
        assert!(
            res.is_err(),
            "async PDF export worker must refuse overwriting wb.path"
        );
    }
    assert_eq!(
        std::fs::read(&open_path).unwrap(),
        open_bytes,
        "async PDF export must leave open workbook bytes untouched"
    );
    assert!(sheetcore::xlsx::load(&open_path).is_ok());

    // 4. Control: exporting to a separate `.pdf` path succeeds normally.
    let ok_pdf = env.path("report.pdf");
    app.export_pdf_to(&ok_pdf);
    assert!(
        std::fs::read(&ok_pdf)
            .map(|b| b.starts_with(b"%PDF"))
            .unwrap_or(false),
        "independent PDF export path must succeed: status={}",
        app.status
    );
}

// ============================================================================
// #969 — Manual "Backup Now" commits a valid active cell draft into the
//        snapshot, and refuses without losing draft on DV failure or IME
// ============================================================================

#[test]
fn m5p3b_969_manual_backup_now_commits_valid_draft_and_blocks_invalid_or_ime_draft() {
    let env = TestEnv::new("m5p3b-969-backup-draft");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();

    let new_app = || {
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(2.0),
                formula: None,
            },
        );
        a.sel = (0, 0);
        a.sel_end = (0, 0);
        a
    };

    // 1. Valid active cell draft ("7") must be committed and included in the manual snapshot.
    let mut valid_app = new_app();
    let valid_uid = valid_app.doc_uid;
    valid_app.begin_edit(Some("7".into()));
    assert!(valid_app.editing.is_some());
    assert_eq!(valid_app.wb.sheet(0).value(0, 0), Value::Number(2.0));

    valid_app.trigger_manual_backup_now(String::new());
    wait_app_backup_idle(&mut valid_app, &ctx);

    assert!(
        valid_app.editing.is_none(),
        "valid active cell draft should be committed before manual backup"
    );
    assert_eq!(valid_app.wb.sheet(0).value(0, 0), Value::Number(7.0));
    let vault = Vault::open(backup_center::storage_root().unwrap()).unwrap();
    let valid_doc_id = valid_app.app.backup_center.doc_key_and_id(valid_uid, None).1;
    let valid_snaps = vault.list_snapshots(&valid_doc_id).unwrap();
    assert_eq!(valid_snaps.len(), 1, "expected 1 manual snapshot");
    let mat = vault
        .materialize_to_temp(&valid_doc_id, &valid_snaps[0].snap_id)
        .unwrap();
    let backed_up = sheetcore::xlsx::load(mat.path()).unwrap();
    assert_eq!(
        backed_up.sheet(0).value(0, 0),
        Value::Number(7.0),
        "manual backup snapshot must include the committed draft amount 7, not stale 2"
    );

    // 2. Invalid draft rejected by Data Validation (Whole 1..=10, draft "99") must NOT
    //    silently snapshot stale 2 and must preserve the user's draft.
    let mut dv_app = new_app();
    let dv_uid = dv_app.doc_uid;
    dv_app.wb.sheets[0].dv.push(DataValidation {
        ranges: vec![(0, 0, 0, 0)],
        kind: DvKind::Whole,
        f1: "1".into(),
        f2: "10".into(),
        ..Default::default()
    });
    dv_app.begin_edit(Some("99".into()));
    dv_app.trigger_manual_backup_now(String::new());
    assert!(
        !dv_app.app.backup_center.is_busy(),
        "DV-rejected draft must abort manual backup instead of silently snapshotting stale cell"
    );
    assert_eq!(
        dv_app.editing.as_ref().map(|e| e.buf.as_str()),
        Some("99"),
        "DV-rejected draft text must be preserved"
    );
    assert_eq!(dv_app.wb.sheet(0).value(0, 0), Value::Number(2.0));
    let dv_doc_id = dv_app.app.backup_center.doc_key_and_id(dv_uid, None).1;
    assert!(
        vault.list_snapshots(&dv_doc_id).unwrap_or_default().is_empty(),
        "no stale snapshot should be created when DV rejects the active draft"
    );

    // 3. Active IME composition must NOT force-commit preedit text or silently snapshot stale cell.
    let mut ime_app = new_app();
    let ime_uid = ime_app.doc_uid;
    ime_app.begin_edit(Some("ni".into()));
    ime_app.editing.as_mut().unwrap().ime_composing = true;
    ime_app.trigger_manual_backup_now(String::new());
    assert!(
        !ime_app.app.backup_center.is_busy(),
        "active IME composition must defer/block manual backup"
    );
    assert_eq!(
        ime_app.editing.as_ref().map(|e| e.buf.as_str()),
        Some("ni"),
        "IME composition draft must not be force-committed or dropped"
    );
    assert_eq!(ime_app.wb.sheet(0).value(0, 0), Value::Number(2.0));
    let ime_doc_id = ime_app.app.backup_center.doc_key_and_id(ime_uid, None).1;
    assert!(
        vault.list_snapshots(&ime_doc_id).unwrap_or_default().is_empty(),
        "no stale snapshot should be created during active IME composition"
    );

    // 4. Idle IME composing on grid must also block manual backup cleanly.
    let mut idle_ime_app = new_app();
    let idle_ime_uid = idle_ime_app.doc_uid;
    idle_ime_app.editor.idle_ime_composing = true;
    idle_ime_app.trigger_manual_backup_now(String::new());
    assert!(
        !idle_ime_app.app.backup_center.is_busy(),
        "idle IME composing must block manual backup"
    );
    let idle_ime_doc_id = idle_ime_app
        .app
        .backup_center
        .doc_key_and_id(idle_ime_uid, None)
        .1;
    assert!(
        vault
            .list_snapshots(&idle_ime_doc_id)
            .unwrap_or_default()
            .is_empty(),
        "no snapshot should be created during idle IME composing"
    );
}

// ============================================================================
// #1616 — Set-as-default-app tracks per-extension outcomes via injectable seam
//         and reports partial/total/phase-1 failures accurately (zero real reg)
// ============================================================================

#[test]
fn m5p3b_1616_set_default_reports_all_succeeded_partial_failure_all_failed_and_phase1_error() {
    let env = TestEnv::new("m5p3b-1616-default-assoc");
    let _zh = env.chinese_controls();
    let fake_exe = env.path("CELLAN.exe");

    // 1. All 4 extensions succeed.
    let mut shell_refreshed = 0usize;
    let report_all = crate::single_instance::set_default_with(
        &fake_exe,
        &mut |_args| Ok(()),
        || shell_refreshed += 1,
    )
    .expect("all 4 succeeded");
    assert!(report_all.all_succeeded());
    assert_eq!(report_all.registered, vec!["xlsx", "xlsm", "xls", "csv"]);
    assert!(report_all.failed.is_empty());
    assert_eq!(shell_refreshed, 1);
    let msg_all = report_all.format_status_message();
    assert!(
        msg_all.contains(".xlsx/.xlsm/.xls/.csv") && msg_all.contains("Windows"),
        "unexpected all-ok status: {msg_all}"
    );

    // 2. Single extension (`.csv`) fails in Phase 2 while the other 3 succeed.
    let mut shell_partial = 0usize;
    let report_partial = crate::single_instance::set_default_with(
        &fake_exe,
        &mut |args| {
            if args.get(1) == Some(&"HKCU\\Software\\Classes\\.csv") {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "access denied for .csv",
                ))
            } else {
                Ok(())
            }
        },
        || shell_partial += 1,
    )
    .expect("partial failure still returns structured report");
    assert!(!report_partial.all_succeeded());
    assert_eq!(report_partial.registered, vec!["xlsx", "xlsm", "xls"]);
    assert_eq!(report_partial.failed.len(), 1);
    assert_eq!(report_partial.failed[0].0, "csv");
    assert!(report_partial.failed[0].1.contains("access denied for .csv"));
    assert_eq!(shell_partial, 1);
    let msg_partial = report_partial.format_status_message();
    assert!(
        msg_partial.contains(".xlsx/.xlsm/.xls")
            && msg_partial.contains(".csv")
            && msg_partial.contains("失败")
            && !msg_partial.contains(".xlsx/.xlsm/.xls/.csv"),
        "partial status must distinguish succeeded vs failed extensions: {msg_partial}"
    );

    // 3. All 4 Phase-2 default writes fail after Phase 1 OpenWith succeeds.
    let mut shell_none = 0usize;
    let report_none = crate::single_instance::set_default_with(
        &fake_exe,
        &mut |args| {
            let key = args.get(1).copied().unwrap_or("");
            if matches!(
                key,
                "HKCU\\Software\\Classes\\.xlsx"
                    | "HKCU\\Software\\Classes\\.xlsm"
                    | "HKCU\\Software\\Classes\\.xls"
                    | "HKCU\\Software\\Classes\\.csv"
            ) {
                Err(std::io::Error::other("policy blocked"))
            } else {
                Ok(())
            }
        },
        || shell_none += 1,
    )
    .expect("all-default-failed still returns structured report");
    assert!(!report_none.all_succeeded());
    assert!(report_none.registered.is_empty());
    assert_eq!(report_none.failed.len(), 4);
    assert_eq!(shell_none, 0, "shell refresh should be skipped when zero defaults changed");
    let msg_none = report_none.format_status_message();
    assert!(
        msg_none.contains("失败") && msg_none.contains(".xlsx") && msg_none.contains(".csv"),
        "all-failed status must report failures: {msg_none}"
    );

    // 4. Phase 1 (`OpenWith`) failure short-circuits immediately without Phase 2 writes.
    let mut phase2_attempted = false;
    let phase1_err = crate::single_instance::set_default_with(
        &fake_exe,
        &mut |args| {
            let key = args.get(1).copied().unwrap_or("");
            if key == "HKCU\\Software\\Classes\\.xlsx" {
                phase2_attempted = true;
            }
            if key.ends_with("\\OpenWithProgids") {
                Err(std::io::Error::other("phase1 denied"))
            } else {
                Ok(())
            }
        },
        || panic!("shell refresh must not run on phase 1 failure"),
    )
    .expect_err("phase 1 failure must propagate");
    assert!(!phase2_attempted);
    assert!(phase1_err.to_string().contains("phase1 denied"));

    // 5. End-to-end `doc_io::tabs` background registration + poll propagates partial failure.
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let exe_bg = fake_exe.clone();
    crate::doc_io::tabs::register_default_in_background(&mut *app, move || {
        crate::single_instance::set_default_with(
            &exe_bg,
            &mut |args| {
                if args.get(1) == Some(&"HKCU\\Software\\Classes\\.xls") {
                    Err(std::io::Error::other("xls locked"))
                } else {
                    Ok(())
                }
            },
            || {},
        )
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    while app.workspace.association_rx.is_some() {
        assert!(Instant::now() < deadline, "file association task timed out");
        crate::doc_io::tabs::poll_file_association(&mut *app, &ctx);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        app.status.contains(".xls")
            && app.status.contains("xls locked")
            && app.status.contains(".xlsx/.xlsm/.csv")
            && !app.status.contains(".xlsx/.xlsm/.xls/.csv"),
        "UI status must accurately report partial default-app failure: {}",
        app.status
    );
}
