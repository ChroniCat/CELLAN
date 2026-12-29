//! Regression tests for `.xls` app-layer open, autosave, cancellation, and UI smoothness.

use super::*;
use crate::test_env::TestEnv;
use sheetcore::model::{Cell, Value, Workbook};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

#[test]
fn xls_autosave_avoids_typing_storm_and_backs_off_smoothly() {
    let mut tasks = DocumentTasks::default();

    // 1. Small .xlsx keeps its exact responsive windows (400ms quiet / 2s max; 5s after slow save).
    let mut xlsx_wb = Workbook::new_blank();
    xlsx_wb.path = Some(PathBuf::from("budget.xlsx"));
    xlsx_wb.dirty = true;
    assert_eq!(tasks.autosave_windows(&xlsx_wb), (400, 2_000));
    tasks.last_save_ms = Some(1_000);
    assert_eq!(tasks.autosave_windows(&xlsx_wb), (5_000, 5_000));

    // 2. Native .xls avoids 400ms full-BIFF8 rewrites between keystrokes.
    tasks.last_save_ms = None;
    let mut xls_wb = Workbook::new_blank();
    xls_wb.path = Some(PathBuf::from("ledger.xls"));
    xls_wb.dirty = true;
    assert_eq!(tasks.autosave_windows(&xls_wb), (1_500, 10_000));

    // Active typing (last_edit=now, dirty for 2s) must NOT fire autosave on .xls.
    tasks.last_edit = Some(Instant::now());
    tasks.autosave_dirty_since = Some(Instant::now() - Duration::from_secs(2));
    assert!(!tasks.autosave_due(&xls_wb, None));

    // Going idle for 2s DOES fire autosave on a small fast native .xls.
    tasks.last_edit = Some(Instant::now() - Duration::from_secs(2));
    assert!(tasks.autosave_due(&xls_wb, None));

    // After a slow .xls save (e.g. 1.5s), adaptive backoff prevents 5-second rewrite loops.
    tasks.last_save_ms = Some(1_500);
    assert_eq!(tasks.autosave_windows(&xls_wb), (9_000, 18_000));
    tasks.last_edit = Some(Instant::now() - Duration::from_secs(5));
    tasks.autosave_dirty_since = Some(Instant::now() - Duration::from_secs(10));
    assert!(!tasks.autosave_due(&xls_wb, None));

    // 3. Binary/Office-backed workbooks (biff8_source / xlsb_source / office_source):
    //    - Initial idle threshold <= 5s (preserves 6s idle test in document_tests.rs:4940)
    //    - Active typing cap = 30s (never spawns COM every 2s-5s mid-typing)
    //    - Scales cleanly after slow COM/binary saves.
    //    - Realistic seamless BIFF8 `.xls` carries `load_incomplete = true` + `biff8_relocatable = true`.
    let mut biff_wb = Workbook::new_blank();
    biff_wb.path = Some(PathBuf::from("complex.xls"));
    biff_wb.biff8_source = Some([7u8; 32]);
    biff_wb.load_incomplete = true;
    biff_wb.dirty = true;
    let mut seamless_diag = sheetcore::xlsx::LoadDiag::default();
    seamless_diag.biff8_relocatable = true;
    let non_seamless_diag = sheetcore::xlsx::LoadDiag::default();
    tasks.last_save_ms = None;
    assert_eq!(tasks.autosave_windows(&biff_wb), (5_000, 30_000));
    // Continuous typing for 10s with recent edit must not fire.
    tasks.last_edit = Some(Instant::now());
    tasks.autosave_dirty_since = Some(Instant::now() - Duration::from_secs(10));
    assert!(!tasks.autosave_due_with_diag(&biff_wb, Some(&seamless_diag), None));
    // Idle for 6s fires promptly for seamless BIFF8 even with `load_incomplete = true`.
    tasks.last_edit = Some(Instant::now() - Duration::from_secs(6));
    assert!(tasks.autosave_due_with_diag(&biff_wb, Some(&seamless_diag), None));
    // Without seamless BIFF8 diagnostics, `load_incomplete = true` remains strictly blocked.
    assert!(!tasks.autosave_due_with_diag(&biff_wb, Some(&non_seamless_diag), None));
    assert!(!tasks.autosave_due(&biff_wb, None));
    // After a 2.5s save -> 15s idle / 30s continuous; after a 6s save -> 30s idle / 60s continuous.
    tasks.last_save_ms = Some(2_500);
    assert_eq!(tasks.autosave_windows(&biff_wb), (15_000, 30_000));
    tasks.last_save_ms = Some(6_000);
    assert_eq!(tasks.autosave_windows(&biff_wb), (30_000, 60_000));

    // 4. Explicit queued Ctrl+S always bypasses the backoff timer immediately.
    tasks.last_edit = Some(Instant::now());
    tasks.autosave_dirty_since = Some(Instant::now());
    tasks.manual_save_queued = true;
    biff_wb.load_incomplete = true;
    assert!(tasks.autosave_due(&biff_wb, None));
}

#[test]
fn can_save_original_caches_non_ooxml_extensions_and_invalidates_on_state_change() {
    let env = TestEnv::new("can-save-cache");
    let mut tasks = DocumentTasks::default();
    let mut wb = Workbook::new_blank();

    // Fast path for .xlsx / .xls.
    wb.path = Some(env.path("a.xls"));
    assert!(tasks.can_save_original(&wb));
    wb.path = Some(env.path("a.xlsx"));
    assert!(tasks.can_save_original(&wb));

    // Non-saveable .ods returns false and caches cleanly.
    let ods = env.path("import.ods");
    wb.path = Some(ods.clone());
    assert!(!tasks.can_save_original(&wb));
    assert!(!tasks.can_save_original(&wb));

    // Switching to an in-place .xlsb with xlsb_source invalidates the cache and returns true.
    let xlsb = env.path("book.xlsb");
    wb.path = Some(xlsb);
    assert!(!tasks.can_save_original(&wb));
    wb.xlsb_source = Some([1u8; 32]);
    assert!(tasks.can_save_original(&wb));
    assert!(tasks.can_save_original(&wb));

    // Clearing xlsb_source invalidates back to false.
    wb.xlsb_source = None;
    assert!(!tasks.can_save_original(&wb));
}

#[test]
fn dropping_document_tasks_or_closing_loading_tab_cancels_open_control() {
    // 1. Direct Drop of DocumentTasks cancels an armed OpenControl; clear_open_ctrl disarms it.
    let ctrl = Arc::new(sheetcore::xlsx::LoadControl::new());
    {
        let mut tasks = DocumentTasks::default();
        tasks.open_ctrl = Some(document_tasks::OpenControl::new(ctrl.clone()));
        assert!(!ctrl.is_cancelled());
    }
    assert!(ctrl.is_cancelled());

    let done_ctrl = Arc::new(sheetcore::xlsx::LoadControl::new());
    {
        let mut tasks = DocumentTasks::default();
        tasks.open_ctrl = Some(document_tasks::OpenControl::new(done_ctrl.clone()));
        tasks.clear_open_ctrl();
    }
    assert!(!done_ctrl.is_cancelled(), "disarmed OpenControl must not cancel on normal completion");

    // 2. Closing a parked loading tab cancels its LoadControl immediately.
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let parked_ctrl = Arc::new(sheetcore::xlsx::LoadControl::new());
    let (_tx, rx) = mpsc::channel();
    app.tasks.open_rx = Some(rx);
    app.tasks.busy = true;
    app.tasks.open_label = Some("slow.xls".into());
    app.tasks.open_ctrl = Some(document_tasks::OpenControl::new(parked_ctrl.clone()));
    app.open_in_new_tab(PathBuf::new());
    assert!(!parked_ctrl.is_cancelled(), "parking a tab must not cancel its open");
    app.force_close_tab(0);
    assert!(
        parked_ctrl.is_cancelled(),
        "closing a parked loading tab must immediately cancel LoadControl"
    );

    // 3. Pressing Escape on the loading overlay cancels open_ctrl and clears open/hash channels.
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let active_ctrl = Arc::new(sheetcore::xlsx::LoadControl::new());
    let (_tx2, rx2) = mpsc::channel();
    let (_htx, hrx) = mpsc::channel();
    app.tasks.open_rx = Some(rx2);
    app.tasks.base_hash_rx = Some(hrx);
    app.tasks.busy = true;
    app.tasks.open_label = Some(r"C:\very\long\folder\report.xls".into());
    app.tasks.open_started = Some(Instant::now());
    app.tasks.open_ctrl = Some(document_tasks::OpenControl::new(active_ctrl.clone()));
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        events: vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    let _ = ctx.run(input, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    assert!(active_ctrl.is_cancelled());
    assert!(!app.tasks.busy && app.tasks.open_rx.is_none() && app.tasks.base_hash_rx.is_none());
    assert_eq!(app.status, "已取消打开");
}

#[test]
fn loading_overlay_formats_basename_and_stage_cleanly() {
    let (t1, d1) = format_open_overlay(r"F:\work\2026\财务报表.xls", None, None, 2.34);
    assert_eq!(t1, "正在打开");
    assert_eq!(d1, "财务报表.xls（已等待 2.3s）");

    let (t2, d2) = format_open_overlay(
        r"F:\work\2026\财务报表.xls",
        Some("正在调用本机 Office 转换原生格式"),
        Some(0.45),
        4.1,
    );
    assert_eq!(t2, "正在调用本机 Office 转换原生格式");
    assert_eq!(d2, "财务报表.xls（45%，已等待 4.1s）");

    // 真实 .xlsx 读完后不再报 100%，改报阶段
    let env = TestEnv::new("open-finishing-stage");
    let path = env.path("stage.xlsx");
    sheetcore::xlsx::save(&path, &Workbook::new_blank()).unwrap();
    let ctrl = std::sync::Arc::new(sheetcore::xlsx::LoadControl::new());
    sheetcore::xlsx::load_diag_with_control(&path, Some(ctrl.clone())).unwrap();
    assert!(ctrl.total.load(std::sync::atomic::Ordering::Relaxed) > 0);
    let (t, d) = format_open_overlay("stage.xlsx", crate::open_load_stage_label(&ctrl), ctrl.progress(), 3.0);
    assert_eq!((t, d.as_str()), ("正在准备显示", "stage.xlsx（已等待 3.0s）"));

    let long = format!(r"C:\dir\{}.xls", "很长的文件名".repeat(10));
    let (_, d3) = format_open_overlay(&long, None, None, 0.5);
    assert!(d3.contains('…'), "overlong filename should truncate cleanly: {d3}");
    assert!(!d3.contains(r"C:\dir\"), "directory prefix should not overflow card: {d3}");
}

#[test]
fn xls_open_skips_audit_baseline_clone_and_dpapi_identity_io() {
    let env = TestEnv::new("xls-open-no-audit-io");
    let path = env.path("pure_data.xls");
    let mut seed = Workbook::new_blank();
    seed.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(42.5),
            formula: None,
        },
    );
    sheetcore::xls_write::write(&path, &seed).unwrap();

    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.open_path(path.clone());
    let deadline = Instant::now() + Duration::from_secs(15);
    while (app.tasks.open_rx.is_some() || app.tasks.open_aux_rx.is_some())
        && Instant::now() < deadline
    {
        app.poll_open();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.tasks.open_rx.is_none() && app.tasks.open_aux_rx.is_none());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(42.5));
    assert!(
        app.doc.audit.audit_state.baseline.is_none(),
        ".xls open must not hold an unused Workbook baseline clone"
    );
    assert!(app.doc.audit.audit_state.auto_enable_disabled);
    assert!(app.doc.audit.audit_state.verification.is_none());
    assert!(
        !env.profile().join("CELLAN").join("audit_identity.dpapi").exists(),
        ".xls open must not touch DPAPI/CNG device keypair on disk"
    );
}

#[test]
fn non_ooxml_xlsb_and_ods_keep_audit_disabled_after_open_aux_drains() {
    let env = TestEnv::new("non-ooxml-aux-audit-disabled");
    let xlsb_path = env.path("source.xlsb");
    std::fs::write(
        &xlsb_path,
        include_bytes!("../../core/tests/fixtures/office-compat/real.xlsb"),
    )
    .unwrap();
    let ods_path = env.path("budget.ods");
    std::fs::write(
        &ods_path,
        include_bytes!("../../core/tests/fixtures/import-budget.ods"),
    )
    .unwrap();

    // 1. Active tab opening .xlsb: open_aux_rx draining must NOT clear auto_enable_disabled.
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.open_path(xlsb_path.clone());
    let deadline = Instant::now() + Duration::from_secs(15);
    while (app.tasks.open_rx.is_some() || app.tasks.open_aux_rx.is_some())
        && Instant::now() < deadline
    {
        app.poll_open();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(app.tasks.open_rx.is_none() && app.tasks.open_aux_rx.is_none());
    assert!(app.doc.audit.audit_state.baseline.is_none());
    assert!(
        app.doc.audit.audit_state.auto_enable_disabled && !app.doc.audit.audit_state.tracking_active(&app.wb),
        ".xlsb must keep auto_enable_disabled=true after OpenAuxData drains"
    );
    assert!(app.doc.audit.audit_state.verification.is_none());

    // 2. Parked tab opening .ods: open_aux_rx draining while parked must also keep it disabled.
    app.open_path(ods_path.clone());
    app.open_in_new_tab(PathBuf::new());
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        app.poll_open();
        let TabSlot::Parked(doc) = &app.workspace.tabs[0] else {
            panic!("tab 0 should be parked");
        };
        if doc.core.tasks.open_rx.is_none() && doc.core.tasks.open_aux_rx.is_none() {
            assert!(doc.state.audit.audit_state.baseline.is_none());
            assert!(
                doc.state.audit.audit_state.auto_enable_disabled && !doc.state.audit.audit_state.tracking_active(&doc.core.wb),
                "parked .ods must keep auto_enable_disabled=true after OpenAuxData drains"
            );
            assert!(doc.state.audit.audit_state.verification.is_none());
            break;
        }
        assert!(Instant::now() < deadline, "parked .ods open timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !env.profile().join("CELLAN").join("audit_identity.dpapi").exists(),
        ".xlsb / .ods opens must not touch DPAPI/CNG device keypair on disk"
    );
}

#[test]
fn open_formula_cache_reuse_honors_declared_current_and_nonfatal_notices() {
    let make_wb = || {
        let mut wb = Workbook::new_blank();
        wb.path = Some(PathBuf::from("formulas.xls"));
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(10.0),
                formula: None,
            },
        );
        // Sentinel cached value 999 distinguishes cache reuse (DepsReady) from recalc_all (20).
        wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Number(999.0),
                formula: Some("=A1*2".into()),
            },
        );
        wb.sheets[0].set(
            0,
            2,
            Cell {
                value: Value::Number(777.0),
                formula: Some("=1+1".into()),
            },
        );
        wb
    };

    // 1. declared_current=true + non-fatal native private parts notice -> reuses caches (DepsReady).
    {
        let (tx, rx) = mpsc::channel();
        let mut diag = sheetcore::xlsx::LoadDiag::default();
        diag.open_formula_cache.declared_current = true;
        diag.push(
            None,
            "Workbook",
            "原生格式附属部件",
            "已保留专有部件".into(),
            false,
        );
        open_formulas::finish_open(&tx, make_wb(), diag, String::new());
        assert!(matches!(rx.recv().unwrap(), OpenMsg::Loaded(..)));
        assert!(
            matches!(rx.recv().unwrap(), OpenMsg::DepsReady(..)),
            "non-fatal native attachment notice must allow cached open reuse"
        );
    }

    // 2. declared_current=true + dirty_formulas=[(0,0,1)] -> recalculates ONLY B1, keeps C1 sentinel.
    {
        let (tx, rx) = mpsc::channel();
        let mut diag = sheetcore::xlsx::LoadDiag::default();
        diag.open_formula_cache.declared_current = true;
        diag.open_formula_cache.dirty_formulas.push((0, 0, 1));
        open_formulas::finish_open(&tx, make_wb(), diag, String::new());
        assert!(matches!(rx.recv().unwrap(), OpenMsg::Loaded(..)));
        let OpenMsg::Recalced(wb, _) = rx.recv().unwrap() else {
            panic!("dirty formula must trigger incremental Recalced");
        };
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(20.0));
        assert_eq!(
            wb.sheets[0].value(0, 2),
            Value::Number(777.0),
            "clean unrelated formula must keep cached value on incremental open recalc"
        );
    }

    // 3. declared_current=true + "兼容提示" or fatal problem -> full recalc (Recalced updates both).
    for (what, fatal) in [("兼容提示", false), ("全部公式", true)] {
        let (tx, rx) = mpsc::channel();
        let mut diag = sheetcore::xlsx::LoadDiag::default();
        diag.open_formula_cache.declared_current = true;
        diag.push(Some("Sheet1"), "Workbook", what, "detail".into(), fatal);
        open_formulas::finish_open(&tx, make_wb(), diag, String::new());
        assert!(matches!(rx.recv().unwrap(), OpenMsg::Loaded(..)));
        let OpenMsg::Recalced(wb, _) = rx.recv().unwrap() else {
            panic!("diagnostic ({what}, fatal={fatal}) must fall back to full recalc");
        };
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(20.0));
        assert_eq!(wb.sheets[0].value(0, 2), Value::Number(2.0));
    }

    // 4. declared_current=false -> full recalc.
    {
        let (tx, rx) = mpsc::channel();
        let diag = sheetcore::xlsx::LoadDiag::default();
        open_formulas::finish_open(&tx, make_wb(), diag, String::new());
        assert!(matches!(rx.recv().unwrap(), OpenMsg::Loaded(..)));
        let OpenMsg::Recalced(wb, _) = rx.recv().unwrap() else {
            panic!("unknown provenance must fall back to full recalc");
        };
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(20.0));
        assert_eq!(wb.sheets[0].value(0, 2), Value::Number(2.0));
    }
}

fn copy_xls_fixture(env: &TestEnv, fixture_rel: &str, dest_rel: &str) -> PathBuf {
    let dest = env.path(dest_rel);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(fixture_rel);
    std::fs::copy(&src, &dest).unwrap_or_else(|e| {
        panic!("copy fixture {} -> {}: {e}", src.display(), dest.display())
    });
    dest
}

fn new_test_app(name: &str) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.app.my_name = name.into();
    app.app.autosave = true;
    app
}

fn open_path_until_ready(app: &mut SheetApp, path: PathBuf) {
    app.open_path(path);
    let deadline = Instant::now() + Duration::from_secs(20);
    while (app.tasks.open_rx.is_some() || app.tasks.open_aux_rx.is_some())
        && Instant::now() < deadline
    {
        app.poll_open();
        app.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        app.tasks.open_rx.is_none() && app.tasks.open_aux_rx.is_none(),
        "open_path timed out waiting for load/aux completion"
    );
    let _ = app
        .tasks
        .poll_base_hash(&app.wb, &mut app.doc.collab.wb_base_hash);
}

fn wait_for_saves_idle(app: &mut SheetApp) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.has_pending_save() && Instant::now() < deadline {
        app.poll_save();
        app.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!app.has_pending_save(), "timed out waiting for save completion");
}

fn edit_cell_text(app: &mut SheetApp, row: u32, col: u32, text: &str) {
    app.sel = (row, col);
    app.sel_end = (row, col);
    app.begin_edit(Some(text.into()));
    assert!(app.commit_edit(None), "commit_edit failed at ({row}, {col})");
}

fn structural_and_wait(app: &mut SheetApp, op: sheetcore::structural::Structural) {
    app.structural(op);
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.net.as_ref().is_some_and(|n| n.pending_structure()) && Instant::now() < deadline {
        app.poll_net();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        !app.net.as_ref().is_some_and(|n| n.pending_structure()),
        "structural room tx timed out: {}",
        app.status
    );
}

fn pump_pair_until(
    a: &mut SheetApp,
    b: &mut SheetApp,
    timeout_secs: u64,
    what: &str,
    pred: impl Fn(&SheetApp, &SheetApp) -> bool,
) {
    let ctx = egui::Context::default();
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    while !pred(a, b) && Instant::now() < deadline {
        a.poll_net();
        a.poll_save();
        a.tick_session_monitor(&ctx);
        b.poll_net();
        b.poll_save();
        b.tick_session_monitor(&ctx);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(pred(a, b), "timed out waiting for: {what}");
}

fn promote_peer_to_host(peer: &mut SheetApp) {
    let ctx = egui::Context::default();
    let deadline = Instant::now() + Duration::from_secs(15);
    while peer.net.as_ref().is_some_and(|n| !n.hosting) && !peer.doc.collab.room_lost {
        peer.poll_net();
        peer.tick_session_monitor(&ctx);
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    if !peer.net.as_ref().is_some_and(|n| n.hosting) {
        peer.promote_to_host();
    }
    let deadline2 = Instant::now() + Duration::from_secs(15);
    while !peer.net.as_ref().is_some_and(|n| n.hosting) && Instant::now() < deadline2 {
        peer.tick_session_monitor(&ctx);
        peer.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        peer.net.as_ref().is_some_and(|n| n.hosting),
        "peer failed to promote to host, status={}",
        peer.status
    );
}

#[test]
fn biff8_seamless_autosave_works_for_single_user_host_active_and_parked_tabs_and_blocks_unsafe_docs() {
    let env = TestEnv::new("biff8-seamless-autosave");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let xls = copy_xls_fixture(
        &env,
        "../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls",
        "single/wps_invoice_ledger.xls",
    );

    // 1. Single-user active tab: real seamless BIFF8 open carries load_incomplete=true,
    //    biff8_relocatable=true, and non-empty wb_base_hash, and autosaves cleanly.
    let mut app = new_test_app("单机用户");
    open_path_until_ready(&mut app, xls.clone());
    assert!(app.wb.load_incomplete, "fixture must exercise realistic load_incomplete=true");
    let d0 = app.wb.biff8_source.expect("fixture must bind biff8_source");
    let diag = app.doc.load.load_diag.as_ref().expect("fixture must retain load_diag");
    assert!(doc_io::open::is_biff8_seamless_open(&app.wb, diag));
    assert_eq!(app.doc.collab.wb_base_hash, hex::encode(d0));

    edit_cell_text(&mut app, 5, 0, "AUTOSAVE-ACTIVE-1");
    assert!(app.wb.dirty);
    let old = Instant::now() - Duration::from_secs(8);
    app.tasks.last_edit = Some(old);
    app.tasks.autosave_dirty_since = Some(old);
    app.tick_autosave(None);
    assert!(app.tasks.saving.is_some(), "active seamless BIFF8 tab must start autosave");
    wait_for_saves_idle(&mut app);
    assert!(!app.wb.dirty, "active seamless BIFF8 autosave must clear dirty");
    let d1 = app.wb.biff8_source.expect("biff8_source must stay bound");
    assert_ne!(d1, d0);
    assert_eq!(app.doc.collab.wb_base_hash, hex::encode(d1));
    assert_eq!(
        sheetcore::xlsx::load_diag(&xls).unwrap().0.sheets[0].value(5, 0),
        Value::Text("AUTOSAVE-ACTIVE-1".into())
    );

    // 2. Single-user parked tab: editing Tab 0 then switching to Tab 1 still autosaves Tab 0.
    edit_cell_text(&mut app, 6, 0, "AUTOSAVE-PARKED-2");
    app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(8));
    app.tasks.autosave_dirty_since = Some(Instant::now() - Duration::from_secs(8));
    app.open_in_new_tab(PathBuf::new());
    app.tick_autosave(None);
    let parked_saving = matches!(&app.workspace.tabs[0], TabSlot::Parked(doc) if doc.core.tasks.saving.is_some());
    assert!(parked_saving, "parked seamless BIFF8 tab must start autosave");
    wait_for_saves_idle(&mut app);
    let TabSlot::Parked(doc) = &app.workspace.tabs[0] else {
        panic!("tab 0 must remain parked");
    };
    assert!(!doc.core.wb.dirty, "parked seamless BIFF8 autosave must clear dirty");
    let d2 = doc.core.wb.biff8_source.expect("parked biff8_source must stay bound");
    assert_ne!(d2, d1);
    assert_eq!(doc.state.collab.wb_base_hash, hex::encode(d2));
    assert_eq!(
        sheetcore::xlsx::load_diag(&xls).unwrap().0.sheets[0].value(6, 0),
        Value::Text("AUTOSAVE-PARKED-2".into())
    );

    // 3. Host shared-drive autosave on seamless BIFF8 `.xls`.
    let shared_xls = copy_xls_fixture(
        &env,
        "../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls",
        "shared/host_autosave.xls",
    );
    session_lock::set_dir_marked_shared(&shared_xls, true).unwrap();
    let mut host = new_test_app("甲");
    open_path_until_ready(&mut host, shared_xls.clone());
    assert!(host.net.as_ref().is_some_and(|n| n.hosting), "shared dir must auto-host");
    let hd0 = host.wb.biff8_source.unwrap();
    edit_cell_text(&mut host, 5, 0, "HOST-AUTOSAVE-1");
    host.tasks.last_edit = Some(Instant::now() - Duration::from_secs(8));
    host.tasks.autosave_dirty_since = Some(Instant::now() - Duration::from_secs(8));
    host.tick_autosave(None);
    assert!(host.tasks.saving.is_some(), "shared host seamless BIFF8 must start autosave");
    wait_for_saves_idle(&mut host);
    assert!(!host.wb.dirty);
    assert_ne!(host.wb.biff8_source.unwrap(), hd0);
    assert_eq!(
        sheetcore::xlsx::load_diag(&shared_xls).unwrap().0.sheets[0].value(5, 0),
        Value::Text("HOST-AUTOSAVE-1".into())
    );
    host.leave_session();

    // 4. Strictly BLOCKED unsafe docs: damaged BIFF8, non-seamless BIFF8, pseudo-.xls,
    //    password-encrypted, and digitally signed workbooks must NEVER autosave.
    let mut tasks = DocumentTasks::default();
    let old = Instant::now() - Duration::from_secs(12);
    tasks.last_edit = Some(old);
    tasks.autosave_dirty_since = Some(old);

    let (mut base_wb, mut base_diag) = sheetcore::xlsx::load_diag(&xls).unwrap();
    base_wb.dirty = true;
    assert!(tasks.autosave_due_with_diag(&base_wb, Some(&base_diag), None));

    // 4a. Damaged BIFF8 (fatal unknown diagnostic alongside biff8_relocatable=true)
    let mut damaged_diag = base_diag.clone();
    damaged_diag.push(Some("Sheet1"), "BIFF8", "损坏流", "fatal corruption".into(), true);
    assert!(!tasks.autosave_due_with_diag(&base_wb, Some(&damaged_diag), None));

    // 4b. Non-seamless BIFF8 (`biff8_relocatable = false`, e.g. opaque vendor stream)
    base_diag.biff8_relocatable = false;
    assert!(!tasks.autosave_due_with_diag(&base_wb, Some(&base_diag), None));

    // 4c. Pseudo-.xls (GBK HTML with .xls extension)
    let pseudo_path = env.path("pseudo/erp_export.xls");
    std::fs::create_dir_all(pseudo_path.parent().unwrap()).unwrap();
    std::fs::write(
        &pseudo_path,
        b"<html><body><table><tr><td>A</td><td>1</td></tr></table></body></html>",
    )
    .unwrap();
    let (mut pseudo_wb, pseudo_diag) = sheetcore::xlsx::load_diag(&pseudo_path).unwrap();
    pseudo_wb.dirty = true;
    assert!(pseudo_wb.load_incomplete && pseudo_wb.biff8_source.is_none());
    assert!(!tasks.autosave_due_with_diag(&pseudo_wb, Some(&pseudo_diag), None));

    // 4d. Password-protected / write-reserved seamless BIFF8
    let mut enc_wb = base_wb.clone();
    let mut enc_diag = sheetcore::xlsx::LoadDiag::default();
    enc_diag.biff8_relocatable = true;
    enc_wb.file_sharing = Some(sheetcore::file_sharing::FileSharing::new(
        false,
        "Admin".into(),
        Some(0x1234),
    ));
    assert!(!tasks.autosave_due_with_diag(&enc_wb, Some(&enc_diag), None));

    // 4e. Digitally signed seamless BIFF8
    let mut signed_wb = base_wb.clone();
    signed_wb.document_signature_source = Some([9u8; 32]);
    assert!(!tasks.autosave_due_with_diag(&signed_wb, Some(&enc_diag), None));
}

#[test]
fn biff8_pivot_wizard_new_sheet_and_threaded_comment_save_reopen_and_save_again() {
    use crate::note_editor_dialog::{
        NoteDialogAction, NoteDialogTarget, apply_note_dialog_actions,
    };
    use sheetcore::model::CellRef;
    use sheetcore::pivot::Agg;
    use sheetcore::pivot_multi::{AxisField, ShowAs, ValueField};

    fn save_original(app: &mut SheetApp) {
        assert!(app.wb.dirty);
        let before = app.wb.biff8_source.unwrap();
        app.save(false);
        wait_for_saves_idle(app);
        assert!(
            !app.wb.dirty,
            "save failed: {:?} {}",
            app.doc.load.notice, app.status
        );
        assert!(app.tasks.autosave_paused_for_format.is_none());
        assert!(app.tasks.autosave_retry_at.is_none());
        assert!(
            app.doc
                .load
                .notice
                .as_ref()
                .is_none_or(|n| n.tag != Some("save_err"))
        );
        assert_ne!(app.wb.biff8_source.unwrap(), before);
    }

    fn check_reports(wb: &Workbook, expected: [f64; 2]) {
        assert_eq!(wb.pivots.len(), 2);
        for ((p, anchor), expected) in wb.pivots.iter().zip([(2, 0), (22, 0)]).zip(expected) {
            assert_eq!(p.source_sheet_id, Some(wb.sheet(0).identity));
            assert_eq!(p.spec.source, (100, 0, 103, 1));
            assert_eq!(p.target_sheet, 1);
            assert_eq!(p.anchor, anchor);
            assert_eq!(
                wb.sheet(1).value(p.rect.2, p.rect.3),
                Value::Number(expected)
            );
        }
    }

    let env = TestEnv::new("biff8-wizard-reports-and-replies");
    env.sc("SC_USER_NAME", "财务复核");
    let path = copy_xls_fixture(
        &env,
        "../core/tests/fixtures/office-compat/metadata.xls",
        "报表.xls",
    );
    let mut app = new_test_app("财务复核");
    open_path_until_ready(&mut app, path.clone());
    assert!(app.wb.load_incomplete && app.wb.biff8_source.is_some());
    assert!(
        app.doc
            .load
            .load_diag
            .as_ref()
            .is_some_and(|d| doc_io::open::is_biff8_seamless_open(&app.wb, d))
    );
    let original_count = app.wb.sheets.len();
    let original_notes = app.wb.sheet(0).notes.clone();
    assert!(!original_notes.is_empty());
    app.load_sheet_view(0);
    for (row, (region, amount)) in [
        (100, ("地区", "金额")),
        (101, ("东", "10")),
        (102, ("西", "20")),
        (103, ("东", "30")),
    ] {
        edit_cell_text(&mut app, row, 0, region);
        edit_cell_text(&mut app, row, 1, amount);
    }
    for new_sheet in [true, false] {
        app.load_sheet_view(0);
        app.sel = (100, 0);
        app.sel_end = (103, 1);
        app.open_pivot_create_wizard(None);
        let mut wizard = app
            .pivot_ui
            .create_wizard
            .take()
            .expect("open pivot wizard");
        wizard.source_text = "A101:B104".into();
        wizard.dest_new_sheet = new_sheet;
        if !new_sheet {
            wizard.dest_sheet_idx = 1;
            wizard.dest_cell_text = "A23".into();
        }
        app.try_create_pivot_from_plan(&wizard, None)
            .expect("create pivot");
        let model = app.wb.pivots.last_mut().unwrap();
        model.spec.rows = vec![AxisField::plain(0)];
        model.spec.values = vec![ValueField {
            col: 1,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }];
        model.ensure_ext_synced();
        let id = model.id;
        assert!(
            app.recompute_pivot_by_id_checked(id, "配置透视表字段", true),
            "{}",
            app.status
        );
    }
    assert_eq!(app.wb.sheets.len(), original_count + 1);
    check_reports(&app.wb, [60.0; 2]);

    // Commit a classic note, then reply from the same cell to create a discussion.
    assert_eq!(app.sheet_idx, 1);
    app.sel = (1, 6);
    app.sel_end = app.sel;
    let key = CellRef::new(1, 6);
    let target = NoteDialogTarget {
        sheet_idx: 1,
        row: 1,
        col: 6,
    };
    app.open_note_editor(None);
    assert!(app.dialogs.note.note_edit.take().is_some());
    apply_note_dialog_actions(
        &mut *app,
        None,
        target,
        vec![NoteDialogAction::CommitNote {
            text: "请核对合计".into(),
            apply: true,
            step_dir: None,
        }],
    );
    assert_eq!(app.wb.sheet(1).notes[&key].text, "请核对合计");
    app.open_note_editor(None);
    let (_, _, text) = app.dialogs.note.note_edit.take().unwrap();
    apply_note_dialog_actions(
        &mut *app,
        None,
        target,
        vec![NoteDialogAction::SendReply {
            text,
            reply_text: "已核对".into(),
        }],
    );
    assert!(app.dialogs.note.note_edit.take().is_some());
    apply_note_dialog_actions(&mut *app, None, target, vec![NoteDialogAction::Cancel]);
    let thread = app.wb.sheet(1).threads[&key].clone();
    assert_eq!(thread.entries.len(), 2);
    assert_eq!(thread.entries[1].text, "已核对");
    save_original(&mut app);
    assert!(!app.wb.sheet(1).threads_dirty && !app.wb.sheet(1).notes_dirty);
    drop(app);

    let mut reopened = new_test_app("财务复核");
    open_path_until_ready(&mut reopened, path.clone());
    check_reports(&reopened.wb, [60.0; 2]);
    assert_eq!(reopened.wb.sheet(1).threads[&key], thread);
    reopened.load_sheet_view(0);
    edit_cell_text(&mut reopened, 101, 1, "15");
    let ids: Vec<_> = reopened.wb.pivots.iter().map(|p| p.id).collect();
    for id in ids {
        assert!(
            reopened.recompute_pivot_by_id_checked(id, "刷新透视表", true),
            "{}",
            reopened.status
        );
    }
    check_reports(&reopened.wb, [65.0; 2]);
    save_original(&mut reopened);
    let saved = sheetcore::xlsx::load(&path).unwrap();
    check_reports(&saved, [65.0; 2]);
    assert_eq!(saved.sheet(1).threads[&key], thread);
    assert_eq!(saved.sheet(0).notes, original_notes);

    // Mixed workbook: a BIFF8 report plus a CELLAN-only calculation.
    let model = &mut reopened.wb.pivots[0];
    model.options.calc_items = vec![("差额".into(), "=东-西".into())];
    let id = model.id;
    assert!(reopened.recompute_pivot_by_id_checked(id, "添加计算项", true));
    save_original(&mut reopened);
    assert_eq!(reopened.doc.load.notice.as_ref().and_then(|n| n.tag), Some("biff8_report_compat"));
    let saved = sheetcore::xlsx::load(&path).unwrap();
    // The total of the first report includes the calculated item: 45 + 20 + (45 - 20).
    check_reports(&saved, [90.0, 65.0]);
    assert_eq!(saved.pivots[0].options.calc_items[0].0,"差额");
    assert_eq!(saved.sheet(1).threads[&key], thread);
}

#[test]
fn biff8_autosave_format_ceiling_pauses_without_spinning_preserves_dirty_and_resumes_on_edit() {
    let env = TestEnv::new("biff8-autosave-ceiling-pause");
    let xls = copy_xls_fixture(
        &env,
        "../core/tests/fixtures/office-compat/metadata.xls",
        "metadata.xls",
    );
    let orig_bytes = std::fs::read(&xls).unwrap();

    let mut app = new_test_app("甲");
    open_path_until_ready(&mut app, xls.clone());
    assert!(app.wb.biff8_source.is_some());
    assert!(
        app.doc
            .load
            .load_diag
            .as_ref()
            .is_some_and(|d| doc_io::open::is_biff8_seamless_open(&app.wb, d)),
        "metadata.xls must open as seamless BIFF8"
    );

    // Trigger deterministic BIFF8 format ceiling via DV mutation (unsupported for in-place .xls).
    app.wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(0, 0, 3, 0)],
        kind: sheetcore::dv::DvKind::Whole,
        op: sheetcore::dv::DvOp::Between,
        f1: "1".into(),
        f2: "100".into(),
        ..Default::default()
    });
    app.wb.sheets[0].dv_dirty = true;
    app.wb.dirty = true;
    app.doc_gen = app.doc_gen.wrapping_add(1);
    let old = Instant::now() - Duration::from_secs(8);
    app.tasks.last_edit = Some(old);
    app.tasks.autosave_dirty_since = Some(old);

    app.tick_autosave(None);
    assert!(app.tasks.saving.is_some(), "first autosave attempt should start");
    wait_for_saves_idle(&mut app);

    // Must preserve dirty state, keep disk untouched, show save_err notice, and pause autosave.
    assert!(app.wb.dirty, "failed autosave must NOT lose dirty state");
    assert_eq!(std::fs::read(&xls).unwrap(), orig_bytes, "failed save must keep disk bytes intact");
    assert!(
        app.tasks.autosave_paused_for_format.is_some(),
        "deterministic BIFF8 format ceiling must arm autosave_paused_for_format"
    );
    assert!(
        app.tasks.autosave_retry_at.is_none(),
        "deterministic BIFF8 pause must not arm periodic 12s retry timer"
    );
    assert!(
        app.doc
            .load
            .notice
            .as_ref()
            .is_some_and(|n| n.tag == Some("save_err") && n.detail.contains("数据验证")),
        "save_err notice should surface DV guidance: {:?}",
        app.doc.load.notice
    );

    assert!(matches!(
        app.doc.load.notice.as_ref().unwrap().actions.as_slice(),
        [(_, NoticeAction::SaveAs)]
    ), "a format limitation should offer Save As without a futile retry");
    // Subsequent autosave ticks (even far in the future) must NOT spin.
    for _ in 0..5 {
        app.tick_autosave(None);
        assert!(app.tasks.saving.is_none(), "paused BIFF8 autosave must not spin endlessly");
    }

    // Reverting the unsupported DV edit and making a supported cell edit must unpause and succeed.
    app.wb.sheets[0].dv.pop();
    app.wb.sheets[0].dv_dirty = false;
    edit_cell_text(&mut app, 0, 0, "RECOVERED-AFTER-PAUSE");
    let old2 = Instant::now() - Duration::from_secs(8);
    app.tasks.last_edit = Some(old2);
    app.tasks.autosave_dirty_since = Some(old2);
    app.tick_autosave(None);
    assert!(app.tasks.saving.is_some(), "new edit must clear format pause and resume autosave");
    wait_for_saves_idle(&mut app);
    assert!(!app.wb.dirty, "recovered autosave must succeed and clear dirty");
    assert!(app.tasks.autosave_paused_for_format.is_none());
    assert_eq!(
        sheetcore::xlsx::load_diag(&xls).unwrap().0.sheets[0].value(0, 0),
        Value::Text("RECOVERED-AFTER-PAUSE".into())
    );
}

#[test]
fn biff8_shared_drive_delta_sync_and_failover_after_single_and_double_host_save() {
    let env = TestEnv::new("biff8-delta-and-double-save-failover");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let xls = copy_xls_fixture(
        &env,
        "../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls",
        "shared/container_tracker.xls",
    );
    session_lock::set_dir_marked_shared(&xls, true).unwrap();

    // 1. Host A opens seamless BIFF8 `.xls` -> non-empty wb_base_hash == hex(biff8_source) + hosts.
    let mut host_a = new_test_app("甲");
    open_path_until_ready(&mut host_a, xls.clone());
    let d0 = host_a.wb.biff8_source.expect("host_a must have biff8_source");
    assert_eq!(host_a.doc.collab.wb_base_hash, hex::encode(d0));
    assert!(host_a.net.as_ref().is_some_and(|n| n.hosting));

    // 2. Peer B opens same `.xls` -> hits fast delta-sync (`snapshot_is_delta == true`).
    let mut peer_b = new_test_app("乙");
    open_path_until_ready(&mut peer_b, xls.clone());
    assert_eq!(peer_b.doc.collab.wb_base_hash, hex::encode(d0));
    pump_pair_until(&mut host_a, &mut peer_b, 10, "peer_b delta join", |_, b| {
        b.doc.collab.joined_doc
    });
    assert!(
        peer_b.doc.collab.snapshot_is_delta,
        "seamless BIFF8 peer opening same shared file must use fast delta-sync"
    );
    assert!(
        !peer_b.wb.dirty,
        "clean shared-drive BIFF8 delta join must NOT spuriously set wb.dirty"
    );
    assert_eq!(peer_b.wb.biff8_source, Some(d0));

    // 3. Host A edits and saves ONCE (D0 -> D1) -> Peer B receives updated biff8_source & wb_base_hash.
    edit_cell_text(&mut host_a, 5, 0, "HOST-SAVE-1");
    pump_pair_until(&mut host_a, &mut peer_b, 10, "edit 1 sync", |_, b| {
        b.wb.sheet(0).value(5, 0) == Value::Text("HOST-SAVE-1".into())
    });
    host_a.save(false);
    pump_pair_until(&mut host_a, &mut peer_b, 15, "save 1 receipt sync", |a, b| {
        !a.has_pending_save()
            && !a.wb.dirty
            && a.wb.biff8_source.is_some_and(|d| d != d0)
            && b.wb.biff8_source == a.wb.biff8_source
            && !b.wb.dirty
    });
    let d1 = host_a.wb.biff8_source.unwrap();
    assert_ne!(d1, d0);
    assert_eq!(peer_b.wb.biff8_source, Some(d1));
    assert_eq!(peer_b.doc.collab.wb_base_hash, hex::encode(d1));

    // 4. Host A inserts a row + edits and saves a SECOND time (D1 -> D2).
    //    Verifies `host_receipt_covers_workbook() == true` after remote `InsertRows`,
    //    AND `biff8_row_ops`, `pivot_shifts`, and `peer_b.wb.dirty` all clear cleanly on Save #2!
    structural_and_wait(&mut host_a, sheetcore::structural::Structural::InsertRows { at: 10, n: 1 });
    edit_cell_text(&mut host_a, 10, 0, "HOST-SAVE-2-ROW");
    pump_pair_until(&mut host_a, &mut peer_b, 10, "edit 2 + row op sync", |_, b| {
        b.wb.sheet(0).value(10, 0) == Value::Text("HOST-SAVE-2-ROW".into())
            && b.wb.biff8_row_ops.len() == 1
            && b.wb.pivot_shifts.len() == 1
    });
    assert!(
        peer_b.host_receipt_covers_workbook(),
        "remote InsertRows + edit must stay covered by host_receipt_covers_workbook()"
    );
    host_a.save(false);
    pump_pair_until(&mut host_a, &mut peer_b, 15, "save 2 receipt sync", |a, b| {
        !a.has_pending_save()
            && !a.wb.dirty
            && a.wb.biff8_source.is_some_and(|d| d != d1)
            && b.wb.biff8_source == a.wb.biff8_source
            && b.wb.biff8_row_ops.is_empty()
            && b.wb.pivot_shifts.is_empty()
            && !b.wb.dirty
    });
    let d2 = host_a.wb.biff8_source.unwrap();
    assert_ne!(d2, d1);
    assert_eq!(peer_b.wb.biff8_source, Some(d2));
    assert_eq!(peer_b.doc.collab.wb_base_hash, hex::encode(d2));
    assert!(peer_b.wb.biff8_row_ops.is_empty(), "Save #2 must drain committed biff8_row_ops on Peer B");
    assert!(peer_b.wb.pivot_shifts.is_empty(), "Save #2 must drain committed pivot_shifts on Peer B");

    // 5. Peer C joining AFTER Host A's two saves still hits fast delta-sync against D2!
    let mut peer_c = new_test_app("丙");
    open_path_until_ready(&mut peer_c, xls.clone());
    assert_eq!(peer_c.wb.biff8_source, Some(d2));
    assert_eq!(peer_c.doc.collab.wb_base_hash, hex::encode(d2));
    pump_pair_until(&mut host_a, &mut peer_c, 10, "peer_c post-save delta join", |_, c| {
        c.doc.collab.joined_doc
    });
    assert!(
        peer_c.doc.collab.snapshot_is_delta,
        "peer joining from updated D2 after Host saves must still use fast delta-sync"
    );
    assert!(
        !peer_c.wb.dirty
            && !peer_c.wb.sheets[0].layout_dirty
            && !peer_c.wb.sheets[0].styles_dirty
            && !peer_c.wb.sheets[0].cf_dirty
            && !peer_c.wb.sheets[0].dv_dirty,
        "clean late Peer C joining clean Host A on D2 after InsertRows save must stay clean (dirty={})",
        peer_c.wb.dirty
    );
    peer_c.leave_session();

    // 6. Host A closes -> Peer B promotes to Host -> Peer B edits & saves in-place (D2 -> D3).
    host_a.leave_session();
    promote_peer_to_host(&mut peer_b);
    assert_eq!(peer_b.wb.biff8_source, Some(d2));
    edit_cell_text(&mut peer_b, 7, 0, "FAILOVER-HOST-B");
    peer_b.save(false);
    wait_for_saves_idle(&mut peer_b);
    assert!(
        !peer_b.wb.dirty,
        "promoted Host B save must succeed without '来源已被其他进程修改': notice={:?}",
        peer_b.doc.load.notice
    );
    assert!(
        !peer_b
            .doc
            .load
            .notice
            .as_ref()
            .is_some_and(|n| n.tag == Some("save_err")),
        "promoted Host B must not emit save_err: {:?}",
        peer_b.doc.load.notice
    );
    let d3 = peer_b.wb.biff8_source.unwrap();
    assert_ne!(d3, d2);

    peer_b.leave_session();

    let (reopened, _) = sheetcore::xlsx::load_diag(&xls).unwrap();
    assert_eq!(reopened.sheets[0].value(5, 0), Value::Text("HOST-SAVE-1".into()));
    assert_eq!(reopened.sheets[0].value(10, 0), Value::Text("HOST-SAVE-2-ROW".into()));
    assert_eq!(reopened.sheets[0].value(7, 0), Value::Text("FAILOVER-HOST-B".into()));
    assert_eq!(
        reopened.sheets[0].get(43, 7).and_then(|c| c.formula.as_deref().map(str::to_owned)),
        Some("=SUM(H5:H43)".to_owned())
    );
}

#[test]
fn biff8_shared_drive_parked_tab_host_save_and_parked_peer_failover() {
    let env = TestEnv::new("biff8-parked-tab-save-and-failover");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let xls = copy_xls_fixture(
        &env,
        "../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls",
        "shared/parked_tracker.xls",
    );
    session_lock::set_dir_marked_shared(&xls, true).unwrap();

    let mut host_a = new_test_app("甲");
    open_path_until_ready(&mut host_a, xls.clone());
    let d0 = host_a.wb.biff8_source.unwrap();

    let mut peer_b = new_test_app("乙");
    open_path_until_ready(&mut peer_b, xls.clone());
    pump_pair_until(&mut host_a, &mut peer_b, 10, "parked test join", |_, b| {
        b.doc.collab.joined_doc
    });
    assert!(peer_b.doc.collab.snapshot_is_delta);

    // Host A edits Tab 0 then parks it behind Tab 1; Peer B also parks Tab 0 behind Tab 1.
    edit_cell_text(&mut host_a, 5, 0, "PARKED-HOST-AUTOSAVE");
    pump_pair_until(&mut host_a, &mut peer_b, 10, "sync before park", |_, b| {
        b.wb.sheet(0).value(5, 0) == Value::Text("PARKED-HOST-AUTOSAVE".into())
    });
    host_a.tasks.last_edit = Some(Instant::now() - Duration::from_secs(8));
    host_a.tasks.autosave_dirty_since = Some(Instant::now() - Duration::from_secs(8));
    host_a.open_in_new_tab(PathBuf::new());
    peer_b.open_in_new_tab(PathBuf::new());

    // Host A autosaves parked Tab 0; Peer B receives Msg::Saved while parked in Tab 0!
    host_a.tick_autosave(None);
    assert!(
        matches!(&host_a.workspace.tabs[0], TabSlot::Parked(doc) if doc.core.tasks.saving.is_some()),
        "parked shared host BIFF8 tab must start autosave"
    );
    pump_pair_until(&mut host_a, &mut peer_b, 15, "parked save & peer receipt", |a, b| {
        let host_d1 = match &a.workspace.tabs[0] {
            TabSlot::Parked(doc) => {
                if doc.core.tasks.saving.is_some() || doc.core.wb.dirty {
                    return false;
                }
                doc.core.wb.biff8_source
            }
            TabSlot::Active => return false,
        };
        let Some(hd1) = host_d1.filter(|d| *d != d0) else {
            return false;
        };
        match &b.workspace.tabs[0] {
            TabSlot::Parked(doc) => {
                doc.core.wb.biff8_source == Some(hd1)
                    && doc.state.collab.wb_base_hash == hex::encode(hd1)
                    && !doc.core.wb.dirty
            }
            TabSlot::Active => false,
        }
    });

    // Switch back to Tab 0, close Host A, promote Peer B, edit and save in-place.
    host_a.switch_tab(0);
    host_a.leave_session();
    peer_b.switch_tab(0);
    promote_peer_to_host(&mut peer_b);
    edit_cell_text(&mut peer_b, 6, 0, "PARKED-FAILOVER-SAVE");
    peer_b.save(false);
    wait_for_saves_idle(&mut peer_b);
    assert!(
        !peer_b.wb.dirty,
        "failover save after parked-tab receipt must succeed: {:?}",
        peer_b.doc.load.notice
    );
    peer_b.leave_session();

    let (reopened, _) = sheetcore::xlsx::load_diag(&xls).unwrap();
    assert_eq!(reopened.sheets[0].value(5, 0), Value::Text("PARKED-HOST-AUTOSAVE".into()));
    assert_eq!(reopened.sheets[0].value(6, 0), Value::Text("PARKED-FAILOVER-SAVE".into()));
}

#[test]
fn biff8_shared_drive_failover_after_prejoin_row_ops_over_delta_and_full_snapshot_and_undo() {
    let env = TestEnv::new("biff8-prejoin-row-ops-failover");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // --- 4C-Delta: Host A inserts row (unsaved) BEFORE Peer B joins via fast delta-sync ---
    {
        let xls = copy_xls_fixture(
            &env,
            "../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls",
            "case_delta/ledger.xls",
        );
        session_lock::set_dir_marked_shared(&xls, true).unwrap();

        let mut host_a = new_test_app("甲");
        open_path_until_ready(&mut host_a, xls.clone());
        assert_eq!(
            host_a.wb.sheet(0).get(42, 7).and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=SUM(H5:H42)".to_owned())
        );
        structural_and_wait(&mut host_a, sheetcore::structural::Structural::InsertRows { at: 10, n: 1 });
        edit_cell_text(&mut host_a, 10, 0, "PREJOIN-DELTA-ROW");
        assert_eq!(
            host_a.wb.biff8_row_ops,
            vec![sheetcore::model::BiffRowOp::InsertRows {
                sheet_idx: 0,
                at: 10,
                count: 1,
            }]
        );

        let mut peer_b = new_test_app("乙");
        open_path_until_ready(&mut peer_b, xls.clone());
        pump_pair_until(&mut host_a, &mut peer_b, 10, "4C-Delta join", |_, b| {
            b.doc.collab.joined_doc
        });
        assert_eq!(peer_b.wb.biff8_row_ops, host_a.wb.biff8_row_ops);
        assert_eq!(peer_b.wb.biff8_source, host_a.wb.biff8_source);

        host_a.leave_session();
        promote_peer_to_host(&mut peer_b);
        peer_b.save(false);
        wait_for_saves_idle(&mut peer_b);
        assert!(!peer_b.wb.dirty, "4C-Delta failover save failed: {:?}", peer_b.doc.load.notice);
        assert!(peer_b.wb.biff8_row_ops.is_empty());
        peer_b.leave_session();

        let (reopened, _) = sheetcore::xlsx::load_diag(&xls).unwrap();
        assert_eq!(reopened.sheets[0].value(10, 0), Value::Text("PREJOIN-DELTA-ROW".into()));
        assert_eq!(
            reopened.sheets[0].get(43, 7).and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=SUM(H5:H43)".to_owned())
        );
    }

    // --- 4C-FullSnapshot: Host A inserts & deletes rows (unsaved) BEFORE Peer B joins via full snapshot ---
    {
        let xls = copy_xls_fixture(
            &env,
            "../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls",
            "case_full/ledger.xls",
        );
        session_lock::set_dir_marked_shared(&xls, true).unwrap();

        let mut host_a = new_test_app("甲");
        open_path_until_ready(&mut host_a, xls.clone());
        structural_and_wait(&mut host_a, sheetcore::structural::Structural::InsertRows { at: 10, n: 2 });
        structural_and_wait(&mut host_a, sheetcore::structural::Structural::DeleteRows { at: 11, n: 1 });
        edit_cell_text(&mut host_a, 10, 0, "PREJOIN-FULL-ROW");
        assert_eq!(
            host_a.wb.biff8_row_ops,
            vec![
                sheetcore::model::BiffRowOp::InsertRows { sheet_idx: 0, at: 10, count: 2 },
                sheetcore::model::BiffRowOp::DeleteRows { sheet_idx: 0, at: 11, count: 1 },
            ]
        );

        // Open on Peer B without auto-join, clear wb_base_hash to force full snapshot, then join.
        let (peer_wb, peer_diag) = sheetcore::xlsx::load_diag(&xls).unwrap();
        let mut peer_b = new_test_app("乙");
        peer_b.wb = peer_wb;
        peer_b.doc.load.load_diag = Some(peer_diag);
        peer_b.doc.collab.wb_base_hash.clear();
        peer_b.try_auto_join();
        pump_pair_until(&mut host_a, &mut peer_b, 10, "4C-Full join", |_, b| {
            b.doc.collab.joined_doc
        });
        assert!(
            !peer_b.doc.collab.snapshot_is_delta,
            "4C-Full must exercise full-snapshot path"
        );
        assert_eq!(peer_b.wb.biff8_row_ops, host_a.wb.biff8_row_ops);
        assert_eq!(peer_b.wb.biff8_source, host_a.wb.biff8_source);

        host_a.leave_session();
        promote_peer_to_host(&mut peer_b);
        peer_b.save(false);
        wait_for_saves_idle(&mut peer_b);
        assert!(!peer_b.wb.dirty, "4C-Full failover save failed: {:?}", peer_b.doc.load.notice);
        assert!(peer_b.wb.biff8_row_ops.is_empty());
        peer_b.leave_session();

        let (reopened, _) = sheetcore::xlsx::load_diag(&xls).unwrap();
        assert_eq!(reopened.sheets[0].value(10, 0), Value::Text("PREJOIN-FULL-ROW".into()));
        assert_eq!(
            reopened.sheets[0].get(43, 7).and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=SUM(H5:H43)".to_owned())
        );
    }

    // --- 4C-Undo: Single-user InsertRows + Save + Undo -> Host -> Peer B joins -> Failover Save ---
    {
        let xls = copy_xls_fixture(
            &env,
            "../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls",
            "case_undo/ledger.xls",
        );

        let mut host_a = new_test_app("甲");
        open_path_until_ready(&mut host_a, xls.clone());
        host_a.structural(sheetcore::structural::Structural::InsertRows { at: 10, n: 1 });
        edit_cell_text(&mut host_a, 10, 0, "TO-BE-UNDONE");
        host_a.save(false);
        wait_for_saves_idle(&mut host_a);
        assert!(host_a.wb.biff8_row_ops.is_empty());
        // Undo edit cell, then Undo InsertRows -> leaves DeleteRows in biff8_row_ops!
        host_a.do_undo(false);
        host_a.do_undo(false);
        assert_eq!(
            host_a.wb.biff8_row_ops,
            vec![sheetcore::model::BiffRowOp::DeleteRows {
                sheet_idx: 0,
                at: 10,
                count: 1,
            }]
        );

        // Now share the directory and start hosting with the unsaved post-undo DeleteRows.
        session_lock::set_dir_marked_shared(&xls, true).unwrap();
        host_a.start_host();
        assert!(host_a.net.as_ref().is_some_and(|n| n.hosting));

        let mut peer_b = new_test_app("乙");
        open_path_until_ready(&mut peer_b, xls.clone());
        pump_pair_until(&mut host_a, &mut peer_b, 10, "4C-Undo join", |_, b| {
            b.doc.collab.joined_doc
        });
        assert_eq!(peer_b.wb.biff8_row_ops, host_a.wb.biff8_row_ops);
        assert_eq!(peer_b.wb.biff8_source, host_a.wb.biff8_source);

        host_a.leave_session();
        promote_peer_to_host(&mut peer_b);
        peer_b.save(false);
        wait_for_saves_idle(&mut peer_b);
        assert!(!peer_b.wb.dirty, "4C-Undo failover save failed: {:?}", peer_b.doc.load.notice);
        peer_b.leave_session();

        let (reopened, _) = sheetcore::xlsx::load_diag(&xls).unwrap();
        assert_ne!(reopened.sheets[0].value(10, 0), Value::Text("TO-BE-UNDONE".into()));
        assert_eq!(
            reopened.sheets[0].get(42, 7).and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=SUM(H5:H42)".to_owned())
        );
    }
}

#[test]
fn biff8_shared_drive_failover_save_then_unsaved_row_op_and_watermark_race() {
    let env = TestEnv::new("biff8-4e-and-watermark-race");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // --- Part A (Scenario 4E): Host A inserts op1 -> saves D0->D1 -> inserts unsaved op2 ->
    //     Peer B opens D1 & joins -> Host A closes -> Peer B promotes, inserts op3 & saves D1->D2 ---
    {
        let xls = copy_xls_fixture(
            &env,
            "../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls",
            "case_4e/ledger.xls",
        );
        session_lock::set_dir_marked_shared(&xls, true).unwrap();

        let mut host_a = new_test_app("甲");
        open_path_until_ready(&mut host_a, xls.clone());
        let d0 = host_a.wb.biff8_source.unwrap();
        structural_and_wait(&mut host_a, sheetcore::structural::Structural::InsertRows { at: 10, n: 1 });
        edit_cell_text(&mut host_a, 10, 0, "4E-OP1");
        host_a.save(false);
        wait_for_saves_idle(&mut host_a);
        let d1 = host_a.wb.biff8_source.unwrap();
        assert_ne!(d1, d0);
        assert!(host_a.wb.biff8_row_ops.is_empty());

        structural_and_wait(&mut host_a, sheetcore::structural::Structural::InsertRows { at: 15, n: 1 });
        edit_cell_text(&mut host_a, 15, 0, "4E-OP2");
        assert_eq!(
            host_a.wb.biff8_row_ops,
            vec![sheetcore::model::BiffRowOp::InsertRows {
                sheet_idx: 0,
                at: 15,
                count: 1,
            }]
        );

        let mut peer_b = new_test_app("乙");
        open_path_until_ready(&mut peer_b, xls.clone());
        assert_eq!(peer_b.wb.biff8_source, Some(d1));
        pump_pair_until(&mut host_a, &mut peer_b, 10, "4E join", |_, b| {
            b.doc.collab.joined_doc
        });
        assert_eq!(peer_b.wb.biff8_source, Some(d1));
        assert_eq!(peer_b.wb.biff8_row_ops, host_a.wb.biff8_row_ops);

        host_a.leave_session();
        promote_peer_to_host(&mut peer_b);
        structural_and_wait(&mut peer_b, sheetcore::structural::Structural::InsertRows { at: 20, n: 1 });
        edit_cell_text(&mut peer_b, 20, 0, "4E-OP3");
        peer_b.save(false);
        wait_for_saves_idle(&mut peer_b);
        assert!(!peer_b.wb.dirty, "4E failover save failed: {:?}", peer_b.doc.load.notice);
        assert!(peer_b.wb.biff8_row_ops.is_empty());
        peer_b.leave_session();

        let (reopened, _) = sheetcore::xlsx::load_diag(&xls).unwrap();
        assert_eq!(reopened.sheets[0].value(10, 0), Value::Text("4E-OP1".into()));
        assert_eq!(reopened.sheets[0].value(15, 0), Value::Text("4E-OP2".into()));
        assert_eq!(reopened.sheets[0].value(20, 0), Value::Text("4E-OP3".into()));
        assert_eq!(
            reopened.sheets[0].get(45, 7).and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=SUM(H5:H45)".to_owned())
        );
    }

    // --- Part B (Watermark / Concurrent Post-Save Race + Duplicate Saved Idempotency): ---
    // Host A starts saving D0+op1 while live concurrent op2 + cell edit is broadcast before
    // Host A's Saved(prev=D0, new=D1, committed=[op1]) arrives at Peer B!
    {
        let xls = copy_xls_fixture(
            &env,
            "../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls",
            "case_race/ledger.xls",
        );
        session_lock::set_dir_marked_shared(&xls, true).unwrap();

        let mut host_a = new_test_app("甲");
        open_path_until_ready(&mut host_a, xls.clone());
        let d0 = host_a.wb.biff8_source.unwrap();

        let mut peer_b = new_test_app("乙");
        open_path_until_ready(&mut peer_b, xls.clone());
        pump_pair_until(&mut host_a, &mut peer_b, 10, "race join", |_, b| {
            b.doc.collab.joined_doc
        });

        let op1 = sheetcore::model::BiffRowOp::InsertRows { sheet_idx: 0, at: 10, count: 1 };
        let op2 = sheetcore::model::BiffRowOp::InsertRows { sheet_idx: 0, at: 15, count: 1 };

        // Apply op1 on Host A and replicate to Peer B.
        structural_and_wait(&mut host_a, sheetcore::structural::Structural::InsertRows { at: 10, n: 1 });
        edit_cell_text(&mut host_a, 10, 0, "RACE-OP1");
        pump_pair_until(&mut host_a, &mut peer_b, 10, "op1 sync", |_, b| {
            b.wb.biff8_row_ops == vec![op1] && b.wb.sheet(0).value(10, 0) == Value::Text("RACE-OP1".into())
        });

        // Start async Save #1 on Host A (snapshots D0 + op1), then IMMEDIATELY apply op2 + edit
        // on live Host A BEFORE poll_save adopts Save #1!
        host_a.save(false);
        assert!(host_a.tasks.saving.is_some());
        structural_and_wait(&mut host_a, sheetcore::structural::Structural::InsertRows { at: 15, n: 1 });
        edit_cell_text(&mut host_a, 15, 0, "RACE-OP2");

        // Let Peer B receive op2 over TCP BEFORE Host A runs poll_save() to adopt Save #1
        // and broadcast Msg::Saved (guarantees deterministic watermark/post-save race!).
        let race_deadline = Instant::now() + Duration::from_secs(10);
        while !(peer_b.wb.biff8_row_ops == vec![op1, op2]
            && peer_b.wb.sheet(0).value(15, 0) == Value::Text("RACE-OP2".into()))
            && Instant::now() < race_deadline
        {
            host_a.poll_net();
            peer_b.poll_net();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(peer_b.wb.biff8_row_ops, vec![op1, op2]);
        assert_eq!(peer_b.wb.sheet(0).value(15, 0), Value::Text("RACE-OP2".into()));
        // Now pump both (including host_a.poll_save()) so Host A adopts Save #1 and broadcasts
        // Saved(prev=D0, new=D1, committed=[op1]) while Peer B already holds [op1, op2].
        pump_pair_until(&mut host_a, &mut peer_b, 15, "race Saved receipt rebase", |a, b| {
            !a.has_pending_save()
                && a.wb.biff8_source.is_some_and(|d| d != d0)
                && b.wb.biff8_source == a.wb.biff8_source
        });

        let d1 = host_a.wb.biff8_source.unwrap();
        assert_ne!(d1, d0);
        // Both Host A and Peer B MUST retain ONLY post-save op2 and stay dirty!
        assert_eq!(host_a.wb.biff8_row_ops, vec![op2]);
        assert!(host_a.wb.dirty);
        assert_eq!(peer_b.wb.biff8_source, Some(d1));
        assert_eq!(peer_b.doc.collab.wb_base_hash, hex::encode(d1));
        assert_eq!(peer_b.wb.biff8_row_ops, vec![op2]);
        assert!(peer_b.wb.dirty, "post-save concurrent op2 must keep Peer B dirty");

        // Duplicate / delayed Saved(prev=d0, new=d1, committed=[op1]) must be a strict no-op
        // and MUST NOT corrupt op2 or clear dirty even with clock=u64::MAX!
        doc_io::save::receive_host_save_with_biff8(
            &mut *peer_b,
            u64::MAX,
            None,
            Some(sheetcore::sync::Biff8SaveReceipt {
                prev_source: Some(d0),
                new_source: d1,
                committed_row_ops: vec![op1],
                committed_col_ops: Vec::new(),
            }),
        );
        assert_eq!(peer_b.wb.biff8_source, Some(d1));
        assert_eq!(peer_b.wb.biff8_row_ops, vec![op2]);
        assert!(peer_b.wb.dirty);

        // Host A closes WITHOUT saving op2 -> Peer B promotes and saves op2 onto D1 cleanly!
        host_a.leave_session();
        promote_peer_to_host(&mut peer_b);
        peer_b.save(false);
        wait_for_saves_idle(&mut peer_b);
        assert!(!peer_b.wb.dirty, "race failover save failed: {:?}", peer_b.doc.load.notice);
        assert!(peer_b.wb.biff8_row_ops.is_empty());
        peer_b.leave_session();

        let (reopened, _) = sheetcore::xlsx::load_diag(&xls).unwrap();
        assert_eq!(reopened.sheets[0].value(10, 0), Value::Text("RACE-OP1".into()));
        assert_eq!(reopened.sheets[0].value(15, 0), Value::Text("RACE-OP2".into()));
        assert_eq!(
            reopened.sheets[0].get(44, 7).and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=SUM(H5:H44)".to_owned())
        );
    }
}

fn write_seamless_rich_biff8_xls(path: &std::path::Path, wb: &Workbook) {
    use std::io::{Read, Write};
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    sheetcore::xls_write::write(path, wb).expect("xls_write rich fixture");
    // Ensure RECALCID (0x01C1) exists in Workbook Globals (required by biff8_native when formulas exist)
    // and attach an allowlisted sibling stream (`/\x01CompObj`) so load_diag binds `biff8_source`
    // with `biff8_relocatable = true` (identical to real Office/WPS `.xls` seamless open).
    let mut cf = cfb::open_rw(path).expect("open cfb rw");
    let mut stream = Vec::new();
    cf.open_stream("/Workbook")
        .expect("open /Workbook")
        .read_to_end(&mut stream)
        .unwrap();
    let mut boundsheets: Vec<(usize, usize)> = Vec::new();
    let mut p = 0usize;
    let mut has_recalc_id = false;
    let mut globals_eof = None;
    while p + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[p], stream[p + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[p + 2], stream[p + 3]]));
        if id == 0x0085 && len >= 8 {
            boundsheets.push((
                p + 4,
                u32::from_le_bytes([stream[p + 4], stream[p + 5], stream[p + 6], stream[p + 7]])
                    as usize,
            ));
        } else if id == 0x01C1 {
            has_recalc_id = true;
        } else if id == 0x000A {
            globals_eof = Some(p);
            break;
        }
        p += 4 + len;
    }
    if !has_recalc_id {
        let eof_pos = globals_eof.expect("Globals EOF");
        let mut rec = Vec::with_capacity(12);
        rec.extend_from_slice(&0x01C1u16.to_le_bytes());
        rec.extend_from_slice(&8u16.to_le_bytes());
        rec.extend_from_slice(&0x01C1u16.to_le_bytes());
        rec.extend_from_slice(&0u16.to_le_bytes());
        rec.extend_from_slice(&1u32.to_le_bytes());
        for &(off, old_pos) in &boundsheets {
            let new_pos = (old_pos + rec.len()) as u32;
            stream[off..off + 4].copy_from_slice(&new_pos.to_le_bytes());
        }
        stream.splice(eof_pos..eof_pos, rec);
        let mut wb_s = cf.open_stream("/Workbook").unwrap();
        wb_s.set_len(0).unwrap();
        wb_s.write_all(&stream).unwrap();
    }
    {
        let mut comp = cf.create_stream("/\u{1}CompObj").expect("create CompObj");
        comp.write_all(&[0u8; 32]).unwrap();
    }
    cf.flush().expect("flush cfb");
}

fn build_bottom_pinned_rich_workbook() -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "货柜跟踪表".into();
    let row_sid = wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        ..Default::default()
    });
    wb.names.push((
        "ALL_CONTAINERS".into(),
        None,
        "货柜跟踪表!$A$1:$A$65536".into(),
    ));
    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, Cell { value: Value::Text("柜号".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("重复检查".into()), formula: None });
        for r in 1..=25u32 {
            sh.set(r, 0, Cell { value: Value::Text(format!("MSKU-{r:04}").into()), formula: None });
            sh.set(r, 2, Cell { value: Value::Number(f64::from(r) * 10.0), formula: None });
        }
        // Cell formula with bottom-pinned BIFF8 range ($A$20:$A$65536), matching 货柜跟踪表.xls!
        sh.set(
            1,
            1,
            Cell {
                value: Value::Number(0.0),
                formula: Some("=COUNTIF($A$20:$A$65536,A2)".into()),
            },
        );
        // Bottom-pinned BIFF8 CF Expr formula (`$A$20:$A$65536`), exact pattern from 货柜跟踪表.xls!
        sh.cf.dxfs.push(sheetcore::cf::Dxf {
            fill: Some([255, 199, 206]),
            color: Some([156, 0, 6]),
            ..Default::default()
        });
        sh.cf.blocks.push(sheetcore::cf::CfBlock {
            ranges: vec![(0, 0, 65_535, 0)],
            rules: vec![sheetcore::cf::CfRule {
                kind: sheetcore::cf::CfKind::Expr {
                    formula: "AND(COUNTIF($A$1:$A$11,A1)+COUNTIF($A$20:$A$65536,A1)>1,NOT(ISBLANK(A1)))".into(),
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        // Rich metadata shifted by InsertRows: note, AutoFilter, freeze panes, row height, row style!
        sh.notes.insert(
            sheetcore::CellRef::new(15, 0),
            sheetcore::notes::Note {
                r: 15,
                c: 0,
                author: "财务".into(),
                text: "已核对提单".into(),
            },
        );
        sh.filter = Some(sheetcore::sort_filter::Filter {
            range: (0, 0, 25, 1),
            ..Default::default()
        });
        sh.freeze = Some((12, 0));
        sh.rows.set(14, 28.0);
        sh.row_styles.insert(14, row_sid);
    }
    sheetcore::formula::recalc_all_force(&mut wb);
    wb.dirty = false;
    wb
}

#[test]
fn biff8_bottom_pinned_cf_formula_multisave_and_rich_structural_host_receipt_coverage() {
    let env = TestEnv::new("biff8-bottom-pinned-and-rich-receipt");
    env.sc("SC_HOST_ADDR", "127.0.0.1");

    // --- Part A: Bottom-pinned CF/cell/name formulas survive Save #1 -> Save #2 -> Save #3 -> Undo -> Save #4 ---
    {
        let xls = env.path("single_pinned/container.xls");
        let seed = build_bottom_pinned_rich_workbook();
        write_seamless_rich_biff8_xls(&xls, &seed);

        let mut app = new_test_app("甲");
        open_path_until_ready(&mut app, xls.clone());
        assert!(app.wb.biff8_source.is_some(), "fixture must bind biff8_source");
        assert!(
            app.doc
                .load
                .load_diag
                .as_ref()
                .is_some_and(|d| doc_io::open::is_biff8_seamless_open(&app.wb, d)),
            "fixture must open as seamless BIFF8"
        );
        assert!(!app.wb.dirty);

        // Save #1 after InsertRows. Cell ranges ending on the last BIFF8 row must stay pinned.
        app.structural(sheetcore::structural::Structural::InsertRows { at: 5, n: 1 });
        edit_cell_text(&mut app, 5, 0, "PINNED-SAVE-1");
        app.save(false);
        wait_for_saves_idle(&mut app);
        assert!(!app.wb.dirty, "Save #1 failed: {:?}", app.doc.load.notice);

        // Save #2 must match the pinned reference on disk after a pure cell edit.
        edit_cell_text(&mut app, 6, 2, "250");
        app.save(false);
        wait_for_saves_idle(&mut app);
        assert!(
            !app.wb.dirty,
            "Save #2 after bottom-pinned InsertRows must NOT fail: {:?}",
            app.doc.load.notice
        );

        // Save #3 (second InsertRows: both sides shifted >= 65536!)
        app.structural(sheetcore::structural::Structural::InsertRows { at: 8, n: 1 });
        edit_cell_text(&mut app, 8, 0, "PINNED-SAVE-3");
        app.save(false);
        wait_for_saves_idle(&mut app);
        assert!(
            !app.wb.dirty,
            "Save #3 (double-shifted bottom-pinned) must NOT fail: {:?}",
            app.doc.load.notice
        );

        // Undo edit + Undo InsertRows -> Save #4 (T12 single-user undo path)
        app.do_undo(false);
        app.do_undo(false);
        app.save(false);
        wait_for_saves_idle(&mut app);
        assert!(
            !app.wb.dirty,
            "Save #4 after Undo of bottom-pinned InsertRows must NOT fail: {:?}",
            app.doc.load.notice
        );

        // Save #5 + Undo + InsertRows(9, 2) -> Save #6 (T12 mixed [DeleteRows, InsertRows] batch!)
        app.structural(sheetcore::structural::Structural::InsertRows { at: 7, n: 1 });
        app.save(false);
        wait_for_saves_idle(&mut app);
        assert!(!app.wb.dirty, "Save #5 failed: {:?}", app.doc.load.notice);
        app.do_undo(false);
        app.structural(sheetcore::structural::Structural::InsertRows { at: 9, n: 2 });
        edit_cell_text(&mut app, 9, 0, "T12-UNDO-PLUS-INS");
        app.save(false);
        wait_for_saves_idle(&mut app);
        assert!(
            !app.wb.dirty,
            "Save #6 (T12 Undo + InsertRows mixed batch on bottom-pinned BIFF8) must NOT fail: {:?}",
            app.doc.load.notice
        );

        let (reopened, _) = sheetcore::xlsx::load_diag(&xls).unwrap();
        assert_eq!(reopened.sheets[0].value(5, 0), Value::Text("PINNED-SAVE-1".into()));
        assert_eq!(reopened.sheets[0].value(6, 2), Value::Number(250.0));
        assert_eq!(reopened.sheets[0].value(9, 0), Value::Text("T12-UNDO-PLUS-INS".into()));
        // Bottom-pinned CF range must still reach row 65536 (0-based 65535) with ZERO row loss!
        assert_eq!(reopened.sheets[0].cf.blocks[0].ranges[0], (0, 0, 65_535, 0));

        // Direct DeleteRows on freshly opened bottom-pinned + whole-column `.xls` (pin_bottom_on_delete = false)
        let xls_del = env.path("single_pinned/direct_delete.xls");
        write_seamless_rich_biff8_xls(&xls_del, &seed);
        let mut del_app = new_test_app("甲");
        open_path_until_ready(&mut del_app, xls_del.clone());
        del_app.structural(sheetcore::structural::Structural::DeleteRows { at: 5, n: 1 });
        del_app.save(false);
        wait_for_saves_idle(&mut del_app);
        assert!(
            !del_app.wb.dirty,
            "Direct DeleteRows on bottom-pinned + whole-column BIFF8 must succeed: {:?}",
            del_app.doc.load.notice
        );
    }

    // --- Part B: Shared-drive clean delta join + rich remote InsertRows host_receipt_covers_workbook +
    //     delegated Guest Ctrl+S + 4E bottom-pinned failover save + local-only edit protection ---
    {
        let xls = env.path("shared_pinned/container_shared.xls");
        let seed = build_bottom_pinned_rich_workbook();
        write_seamless_rich_biff8_xls(&xls, &seed);
        session_lock::set_dir_marked_shared(&xls, true).unwrap();

        let mut host_a = new_test_app("甲");
        open_path_until_ready(&mut host_a, xls.clone());
        let d0 = host_a.wb.biff8_source.unwrap();
        assert!(host_a.net.as_ref().is_some_and(|n| n.hosting));

        let mut peer_b = new_test_app("乙");
        open_path_until_ready(&mut peer_b, xls.clone());
        pump_pair_until(&mut host_a, &mut peer_b, 10, "rich clean delta join", |_, b| {
            b.doc.collab.joined_doc
        });
        // Bug #3: Clean shared-drive delta join MUST NOT dirty Peer B!
        assert!(peer_b.doc.collab.snapshot_is_delta);
        assert!(
            !peer_b.wb.dirty,
            "clean rich BIFF8 delta join must keep peer_b.wb.dirty == false"
        );

        // Bug #2: Host A inserts a row on a rich sheet (CF + Note + AutoFilter + Freeze + Row Styles + Row Heights + Defined Name).
        structural_and_wait(&mut host_a, sheetcore::structural::Structural::InsertRows { at: 5, n: 1 });
        edit_cell_text(&mut host_a, 5, 0, "RICH-INS-1");
        pump_pair_until(&mut host_a, &mut peer_b, 10, "rich remote InsertRows sync", |_, b| {
            b.wb.sheet(0).value(5, 0) == Value::Text("RICH-INS-1".into())
                && b.wb.biff8_row_ops.len() == 1
        });
        // Every shifted dirty flag stays true on Peer B before save (protecting pre-save failover),
        // yet host_receipt_covers_workbook() MUST be true!
        {
            let sh = peer_b.wb.sheet(0);
            assert!(sh.cf_dirty && sh.notes_dirty && sh.filter_dirty && sh.layout_dirty);
            assert!(sh.row_styles_dirty && sh.freeze_dirty && peer_b.wb.names_dirty);
        }
        assert!(
            peer_b.host_receipt_covers_workbook(),
            "remote InsertRows on rich sheet must stay covered by host_receipt_covers_workbook()"
        );

        // Delegated Guest Ctrl+S MUST delegate to Host A (NOT error with "主持人无法确认"),
        // and Host A's Save #1 MUST clear peer_b.wb.dirty AND all covered dirty flags!
        peer_b.save(false);
        assert!(
            peer_b.doc.collab.delegated_save_pending.is_some(),
            "delegated Guest Ctrl+S after remote InsertRows must queue host save, status={}",
            peer_b.status
        );
        pump_pair_until(&mut host_a, &mut peer_b, 15, "delegated rich save receipt", |a, b| {
            !a.has_pending_save()
                && !a.wb.dirty
                && a.wb.biff8_source.is_some_and(|d| d != d0)
                && b.wb.biff8_source == a.wb.biff8_source
                && !b.wb.dirty
        });
        let d1 = host_a.wb.biff8_source.unwrap();
        assert_ne!(d1, d0);
        {
            let sh = peer_b.wb.sheet(0);
            assert!(
                !sh.cf_dirty
                    && !sh.notes_dirty
                    && !sh.filter_dirty
                    && !sh.layout_dirty
                    && !sh.row_styles_dirty
                    && !sh.freeze_dirty
                    && !peer_b.wb.names_dirty,
                "delegated host save receipt must clear all covered structural dirty flags"
            );
        }

        // A late peer opening D1 must stay clean after joining the host with pinned ranges.
        let mut peer_c = new_test_app("丙");
        open_path_until_ready(&mut peer_c, xls.clone());
        assert_eq!(peer_c.wb.biff8_source, Some(d1));
        pump_pair_until(&mut host_a, &mut peer_c, 10, "late clean Peer C join on D1", |_, c| {
            c.doc.collab.joined_doc
        });
        assert!(peer_c.doc.collab.snapshot_is_delta);
        assert!(
            !peer_c.wb.dirty
                && !peer_c.wb.sheets[0].cf_dirty
                && !peer_c.wb.sheets[0].layout_dirty
                && !peer_c.wb.sheets[0].styles_dirty
                && !peer_c.wb.sheets[0].dv_dirty,
            "clean late Peer C joining clean Host A on bottom-pinned D1 must stay clean"
        );
        peer_c.leave_session();

        // Local-only edit protection: a subsequent local page.header edit MUST still fail coverage!
        peer_b.wb.sheets[0].page.header = "本地页眉".into();
        peer_b.wb.sheets[0].page_dirty = true;
        peer_b.wb.dirty = true;
        assert!(
            !peer_b.host_receipt_covers_workbook(),
            "local-only page_dirty must still block host_receipt_covers_workbook()"
        );
        peer_b.wb.sheets[0].page.header.clear();
        peer_b.wb.sheets[0].page_dirty = false;
        peer_b.wb.dirty = false;

        // 4E failover on bottom-pinned rich `.xls`: Host A inserts unsaved row -> Host A closes ->
        // Peer B promotes, inserts another row, and saves in-place cleanly!
        structural_and_wait(&mut host_a, sheetcore::structural::Structural::InsertRows { at: 8, n: 1 });
        edit_cell_text(&mut host_a, 8, 0, "RICH-INS-2-UNSAVED");
        pump_pair_until(&mut host_a, &mut peer_b, 10, "4E unsaved op sync", |_, b| {
            b.wb.sheet(0).value(8, 0) == Value::Text("RICH-INS-2-UNSAVED".into())
                && b.wb.biff8_row_ops.len() == 1
        });
        host_a.leave_session();
        promote_peer_to_host(&mut peer_b);
        structural_and_wait(&mut peer_b, sheetcore::structural::Structural::InsertRows { at: 12, n: 1 });
        edit_cell_text(&mut peer_b, 12, 0, "RICH-FAILOVER-B");
        peer_b.save(false);
        wait_for_saves_idle(&mut peer_b);
        assert!(
            !peer_b.wb.dirty,
            "4E failover save on bottom-pinned rich BIFF8 must succeed: {:?}",
            peer_b.doc.load.notice
        );
        peer_b.leave_session();

        let (reopened, _) = sheetcore::xlsx::load_diag(&xls).unwrap();
        assert_eq!(reopened.sheets[0].value(5, 0), Value::Text("RICH-INS-1".into()));
        assert_eq!(reopened.sheets[0].value(8, 0), Value::Text("RICH-INS-2-UNSAVED".into()));
        assert_eq!(reopened.sheets[0].value(12, 0), Value::Text("RICH-FAILOVER-B".into()));
    }

    // --- Part C (Bug #4): BIFF8-projected custom cell style (#FFEB9C -> #FFFF99) Save #1 ->
    //     InsertRows Save #2 -> DeleteRows Save #3 must route via ComposedPhase2 without style drift ---
    {
        let xls = copy_xls_fixture(
            &env,
            "../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls",
            "projected_style/ledger.xls",
        );
        let mut app = new_test_app("甲");
        open_path_until_ready(&mut app, xls.clone());
        assert!(app.wb.biff8_source.is_some());

        // Apply Excel's standard yellow fill #FFEB9C (quantized to BIFF8 palette #FFFF99 on Save #1!)
        app.sel = (4, 2);
        app.sel_end = (4, 2);
        app.apply_style(|st| {
            st.bold = true;
            st.fill = Some([0xFF, 0xEB, 0x9C]);
        });
        app.save(false);
        wait_for_saves_idle(&mut app);
        assert!(
            !app.wb.dirty,
            "Bug #4 Save #1 (BIFF8 projected #FFEB9C style) failed: {:?}",
            app.doc.load.notice
        );

        // Save #2: InsertRows after projected-style Save #1 (in-memory still holds #FFEB9C vs disk #FFFF99!)
        app.structural(sheetcore::structural::Structural::InsertRows { at: 15, n: 1 });
        edit_cell_text(&mut app, 15, 0, "STYLE-PROJ-INS");
        app.save(false);
        wait_for_saves_idle(&mut app);
        assert!(
            !app.wb.dirty,
            "Bug #4 Save #2 (InsertRows after #FFEB9C Save #1) must NOT fail with style drift: {:?}",
            app.doc.load.notice
        );

        // Save #3: DeleteRows after Save #2
        app.structural(sheetcore::structural::Structural::DeleteRows { at: 15, n: 1 });
        app.save(false);
        wait_for_saves_idle(&mut app);
        assert!(
            !app.wb.dirty,
            "Bug #4 Save #3 (DeleteRows after Save #2) must NOT fail with style drift: {:?}",
            app.doc.load.notice
        );

        let (reopened, _) = sheetcore::xlsx::load_diag(&xls).unwrap();
        let st = reopened.styles.get(reopened.sheets[0].style_of(4, 2));
        assert!(st.bold, "projected cell style bold must persist across Save #1/#2/#3");
        assert_eq!(
            st.fill,
            Some([0xFF, 0xEB, 0x9C]),
            "BIFF8 XFExt true-color fill #FFEB9C must persist cleanly across Save #1/#2/#3"
        );
    }
}

#[test]
fn biff8_page_setup_edit_autosave_succeeds_and_unsupported_watermark_pauses_cleanly() {
    let env = TestEnv::new("biff8-pagesetup-autosave");
    let xls = copy_xls_fixture(
        &env,
        "../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls",
        "pagesetup_autosave.xls",
    );

    let mut app = new_test_app("甲");
    app.app.autosave = true;
    open_path_until_ready(&mut app, xls.clone());
    assert!(app.wb.biff8_source.is_some());

    // 1. Supported worksheet PageSetup edit via real UI entry (`open_page_setup` + `apply_page_setup_draft`).
    app.open_page_setup();
    let orig_land = app.dialogs.page_setup.page_setup_draft.landscape;
    app.dialogs.page_setup.page_setup_draft.landscape = !orig_land;
    app.dialogs.page_setup.page_setup_draft.paper = 8; // A3
    app.dialogs.page_setup.page_setup_draft.scale = 80;
    app.dialogs.page_setup.page_setup_draft.fit_to_page = true;
    app.dialogs.page_setup.page_setup_draft.fit_width = 1;
    app.dialogs.page_setup.page_setup_draft.fit_height = 0;
    app.dialogs.page_setup.page_setup_draft.margins[0] = 0.4;
    app.dialogs.page_setup.page_setup_draft.gridlines = true;
    app.dialogs.page_setup.page_setup_draft.center_h = true;
    app.dialogs.page_setup.page_setup_draft.header = "&L会计部&C打印设置自动保存测试".into();
    app.dialogs.page_setup.page_setup_draft.footer = "&R第 &P 页".into();
    assert_eq!(app.apply_page_setup_draft(), Ok(true));
    app.dialogs.page_setup.page_setup_open = false;
    assert!(app.wb.dirty && app.wb.sheet(0).page_dirty);

    let old = Instant::now() - Duration::from_secs(8);
    app.tasks.last_edit = Some(old);
    app.tasks.autosave_dirty_since = Some(old);
    app.tick_autosave(None);
    assert!(app.tasks.saving.is_some(), "PageSetup edit should trigger autosave");
    wait_for_saves_idle(&mut app);

    assert!(
        !app.wb.dirty && !app.wb.sheet(0).page_dirty,
        "BIFF8 PageSetup autosave must succeed cleanly: {:?}",
        app.doc.load.notice
    );
    assert!(app.tasks.autosave_paused_for_format.is_none());
    assert!(
        app.doc.load.notice.as_ref().is_none_or(|n| n.tag != Some("save_err")),
        "unexpected save_err notice: {:?}",
        app.doc.load.notice
    );

    let (reopened, _) = sheetcore::xlsx::load_diag(&xls).unwrap();
    assert_eq!(reopened.sheets[0].page, app.wb.sheet(0).page);

    // 2. Unsupported BIFF8 watermark edit must fail closed, preserve disk bytes, and pause autosave.
    let saved_bytes = std::fs::read(&xls).unwrap();
    app.open_page_setup();
    app.dialogs.page_setup.page_setup_draft.watermark.text = "机密水印".into();
    assert_eq!(app.apply_page_setup_draft(), Ok(true));
    app.dialogs.page_setup.page_setup_open = false;

    let old2 = Instant::now() - Duration::from_secs(8);
    app.tasks.last_edit = Some(old2);
    app.tasks.autosave_dirty_since = Some(old2);
    app.tick_autosave(None);
    assert!(app.tasks.saving.is_some());
    wait_for_saves_idle(&mut app);

    assert!(app.wb.dirty, "failed watermark autosave must keep dirty");
    assert_eq!(std::fs::read(&xls).unwrap(), saved_bytes, "failed watermark save must not alter disk");
    assert!(
        app.tasks.autosave_paused_for_format.is_some(),
        "unsupported BIFF8 watermark must pause autosave without spinning"
    );
    assert!(
        app.doc
            .load
            .notice
            .as_ref()
            .is_some_and(|n| n.tag == Some("save_err") && n.detail.contains("水印")),
        "save_err notice should explain watermark limitation: {:?}",
        app.doc.load.notice
    );

    // 3. Undo watermark + follow-up supported PageSetup tweak resumes autosave and saves cleanly.
    app.do_undo(false);
    assert!(app.wb.sheet(0).page.watermark.text.is_empty());
    app.open_page_setup();
    app.dialogs.page_setup.page_setup_draft.center_v = true;
    assert_eq!(app.apply_page_setup_draft(), Ok(true));
    app.dialogs.page_setup.page_setup_open = false;

    let old3 = Instant::now() - Duration::from_secs(8);
    app.tasks.last_edit = Some(old3);
    app.tasks.autosave_dirty_since = Some(old3);
    app.tick_autosave(None);
    assert!(app.tasks.saving.is_some());
    wait_for_saves_idle(&mut app);
    assert!(!app.wb.dirty && app.tasks.autosave_paused_for_format.is_none());
    let (reopened2, _) = sheetcore::xlsx::load_diag(&xls).unwrap();
    assert!(reopened2.sheets[0].page.center_v);
}

#[test]
fn xls_vba_crash_recovery_wal_and_unmodeled_save_as_notice_roundtrip() {
    use std::io::{Cursor, Read, Write};
    let env = TestEnv::new("xls-vba-recovery-and-unmodeled-saveas");

    // --- Part 1: VBA Macro `.xls` Crash Recovery base snapshot + `.wal` delta replay + modern fallback ---
    let vba_xls = env.path("crash_macro.xls");
    {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/real_excel.xls");
        let macro_xlsm = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/data/real_macro.xlsm");
        std::fs::copy(base, &vba_xls).unwrap();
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
        let mut dst_cf = cfb::open_rw(&vba_xls).unwrap();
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

    let (mut wb_vba, _) = sheetcore::xlsx::load_diag(&vba_xls).unwrap();
    assert!(wb_vba.has_vba && wb_vba.biff8_source.is_some());
    wb_vba.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Number(501.25),
            formula: None,
        },
    );

    let entry = recovery::build_entry(88_001, "crash_macro.xls", Some(&vba_xls), wb_vba.has_vba);
    assert_eq!(entry.ext, "xls");

    let worker = recovery::RecoveryWorker::new(None);
    assert!(worker.enqueue_save(entry.clone(), wb_vba.clone(), 1));
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut got_gen1 = false;
    while Instant::now() < deadline && !got_gen1 {
        for r in worker.poll_results() {
            assert!(r.err.is_none(), "VBA .xls checkpoint #1 failed: {:?}", r.err);
            if r.doc_gen == 1 {
                got_gen1 = true;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(got_gen1 && entry.snapshot_path().is_file());

    // Checkpoint #2: pure cell edit appends incremental `.wal` frame on top of `<token>.xls`!
    wb_vba.sheets[0].set(
        2,
        0,
        Cell {
            value: Value::Text("崩溃前WAL增量文本".into()),
            formula: None,
        },
    );
    assert!(worker.enqueue_save(entry.clone(), wb_vba.clone(), 2));
    let mut got_gen2 = false;
    while Instant::now() < deadline && !got_gen2 {
        for r in worker.poll_results() {
            assert!(r.err.is_none(), "VBA .xls WAL checkpoint #2 failed: {:?}", r.err);
            if r.doc_gen == 2 {
                got_gen2 = true;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(got_gen2 && entry.wal_path().is_file());

    let mut recovered = match recovery::load_recovery_workbook(&entry, None).unwrap() {
        recovery::LoadRecoveryOutcome::Ready(w) => w,
        recovery::LoadRecoveryOutcome::Password(r) => panic!("unexpected pw prompt: {r}"),
    };
    assert!(recovered.has_vba && recovered.biff8_source.is_some());
    assert_eq!(recovered.sheets[0].value(1, 0), Value::Number(501.25));
    assert_eq!(
        recovered.sheets[0].value(2, 0),
        Value::Text("崩溃前WAL增量文本".into())
    );
    sheetcore::xlsx::detach_as_base_package(&mut recovered, &entry.snapshot_path()).unwrap();
    let rescued_xls = env.path("rescued_after_crash.xls");
    sheetcore::xlsx::save_atomic(&rescued_xls, &recovered).unwrap();
    let (rescued_reloaded, _) = sheetcore::xlsx::load_diag(&rescued_xls).unwrap();
    assert!(rescued_reloaded.has_vba);
    assert_eq!(
        rescued_reloaded.sheets[0].value(2, 0),
        Value::Text("崩溃前WAL增量文本".into())
    );

    // Checkpoint #3: unpatchable DV edit on VBA `.xls` falls back cleanly to `<token>.xlsx` without losing edits!
    wb_vba.sheets[0].dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(0, 0, 3, 0)],
        kind: sheetcore::dv::DvKind::Whole,
        op: sheetcore::dv::DvOp::Greater,
        f1: "0".into(),
        f2: String::new(),
        allow_blank: true,
        show_dropdown: false,
        multi_select: false,
        error_style: sheetcore::dv::DvStyle::Stop,
        show_error: true,
        show_prompt: false,
        error_title: String::new(),
        error_msg: String::new(),
        prompt_title: String::new(),
        prompt_msg: String::new(),
        pill_style: false,
        option_colors: Vec::new(),
        cascade_clear: false,
    });
    wb_vba.sheets[0].dv_dirty = true;
    wb_vba.sheets[0].set(
        3,
        0,
        Cell {
            value: Value::Number(909.0),
            formula: None,
        },
    );
    assert!(worker.enqueue_save(entry.clone(), wb_vba, 3));
    let mut got_gen3 = false;
    while Instant::now() < deadline && !got_gen3 {
        for r in worker.poll_results() {
            assert!(r.err.is_none(), "VBA .xls fallback checkpoint #3 failed: {:?}", r.err);
            if r.doc_gen == 3 {
                got_gen3 = true;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(got_gen3);
    let mut fb_entry = entry.clone();
    fb_entry.ext = "xlsx".into();
    assert!(fb_entry.snapshot_path().is_file());
    let fb_recovered = match recovery::load_recovery_workbook(&fb_entry, None).unwrap() {
        recovery::LoadRecoveryOutcome::Ready(w) => w,
        recovery::LoadRecoveryOutcome::Password(r) => panic!("unexpected pw prompt: {r}"),
    };
    assert_eq!(fb_recovered.sheets[0].value(3, 0), Value::Number(909.0));
    recovery::remove_entry(&entry);

    // --- Part 2: Unmodeled BIFF8 Drawing Object Save As `.xls` (preserved) vs `.xlsx` (explicit warning + notice) ---
    let draw_xls = env.path("drawing_source.xls");
    {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/real_excel.xls");
        std::fs::copy(base, &draw_xls).unwrap();
        let mut wb_stream = Vec::new();
        {
            let mut cf = cfb::open(&draw_xls).unwrap();
            cf.open_stream("/Workbook")
                .unwrap()
                .read_to_end(&mut wb_stream)
                .unwrap();
        }
        let mut pos = 0usize;
        let mut last_eof = None;
        while pos + 4 <= wb_stream.len() {
            let id = u16::from_le_bytes([wb_stream[pos], wb_stream[pos + 1]]);
            let len = usize::from(u16::from_le_bytes([wb_stream[pos + 2], wb_stream[pos + 3]]));
            if id == 0 && len == 0 {
                break;
            }
            if id == 0x000A && len == 0 {
                last_eof = Some(pos);
            }
            if pos + 4 + len > wb_stream.len() {
                break;
            }
            pos += 4 + len;
        }
        let eof_pos = last_eof.unwrap();
        let mut obj_rec: Vec<u8> = Vec::new();
        let mut obj_body: Vec<u8> = Vec::new();
        obj_body.extend_from_slice(&0x0015u16.to_le_bytes());
        obj_body.extend_from_slice(&18u16.to_le_bytes());
        obj_body.extend_from_slice(&0x0002u16.to_le_bytes());
        obj_body.extend_from_slice(&1u16.to_le_bytes());
        obj_body.extend_from_slice(&0x6011u16.to_le_bytes());
        obj_body.extend_from_slice(&[0u8; 12]);
        obj_body.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        obj_rec.extend_from_slice(&0x005Du16.to_le_bytes());
        obj_rec.extend_from_slice(&(obj_body.len() as u16).to_le_bytes());
        obj_rec.extend_from_slice(&obj_body);
        wb_stream.splice(eof_pos..eof_pos, obj_rec);
        if wb_stream.len() < 4096 {
            wb_stream.resize(4096, 0);
        }
        let mut cf = cfb::open_rw(&draw_xls).unwrap();
        {
            let mut s = cf.create_stream("/Workbook").unwrap();
            s.write_all(&wb_stream).unwrap();
            s.flush().unwrap();
        }
        cf.flush().unwrap();
    }

    let mut app = new_test_app("甲");
    open_path_until_ready(&mut app, draw_xls.clone());
    assert!(app.doc.load.notice.is_none(), "seamless BIFF8 open must not show warning banner");
    assert!(
        app.wb
            .biff8_unmodeled_objects
            .iter()
            .any(|s| s == "图形、图表或嵌入对象")
    );

    let copy_xls = env.path("drawing_copy.xls");
    let copy_xlsx = env.path("drawing_copy.xlsx");
    assert!(
        doc_io::save::biff8_unmodeled_loss_prompt(&app.wb, &copy_xls).is_none(),
        "container-preserving Save As .xls must not warn about object loss"
    );
    let xlsx_prompt = doc_io::save::biff8_unmodeled_loss_prompt(&app.wb, &copy_xlsx)
        .expect("Save As .xlsx on drawing .xls must build explicit loss confirmation prompt");
    assert!(xlsx_prompt.contains("图形、图表或嵌入对象"));

    // Save As `copy_xls` via SC_SAVE_AS -> preserves container & shows zero object-loss banner.
    edit_cell_text(&mut app, 1, 0, "888");
    env.sc("SC_SAVE_AS", copy_xls.to_str().unwrap());
    app.save(true);
    wait_for_saves_idle(&mut app);
    assert_eq!(app.wb.path.as_deref(), Some(copy_xls.as_path()));
    assert!(app.wb.biff8_source.is_some());
    assert!(app.wb.has_biff8_unmodeled_objects());
    assert!(
        app.doc
            .load
            .notice
            .as_ref()
            .is_none_or(|n| n.tag != Some("biff8_unmodeled_dropped"))
    );

    // Save As `copy_xlsx` via SC_SAVE_AS -> emits explicit status hint + NoticeBanner (`biff8_unmodeled_dropped`).
    env.sc("SC_SAVE_AS", copy_xlsx.to_str().unwrap());
    app.save(true);
    assert!(
        app.status.contains("图形、图表或嵌入对象"),
        "expected unmodeled object compatibility hint in save status, got: {}",
        app.status
    );
    wait_for_saves_idle(&mut app);
    assert_eq!(app.wb.path.as_deref(), Some(copy_xlsx.as_path()));
    assert!(app.wb.biff8_source.is_none());
    assert!(!app.wb.has_biff8_unmodeled_objects());
    let dropped_notice = app
        .doc
        .load
        .notice
        .as_ref()
        .expect("Save As .xlsx dropping unmodeled BIFF8 objects must post warning notice");
    assert_eq!(dropped_notice.tag, Some("biff8_unmodeled_dropped"));
    assert!(dropped_notice.detail.contains("图形、图表或嵌入对象"));
}

#[test]
fn xls_p1_realtime_grid_bounds_guard_blocks_overflow_and_unlocks_after_save_as_xlsx() {
    use sheetcore::structural::Structural;
    use sheetcore::tx::{
        CellBatchIntent, CellWrite, PasteCellWrite, PasteRichWrite, SheetPasteIntent, TxError,
    };

    let env = TestEnv::new("xls-p1-bounds-guard");
    let xls_path = env.path("bounds_guard.xls");
    let mut seed = Workbook::new_blank();
    seed.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(1.0),
            formula: None,
        },
    );
    seed.mark_recalc_synced();
    sheetcore::xls_write::write(&xls_path, &seed).unwrap();

    let mut app = new_test_app("甲");
    open_path_until_ready(&mut app, xls_path.clone());

    // 1) Typing at IW1 (col 256) or A65537 (row 65536) is blocked immediately on begin_edit.
    app.sel = (0, 256);
    app.sel_end = (0, 256);
    app.begin_edit(Some("overflow-col".into()));
    assert!(app.editing.is_none(), "begin_edit past col IV on .xls must be blocked");
    assert!(!app.wb.dirty);
    assert_eq!(
        app.doc.load.notice.as_ref().and_then(|n| n.tag),
        Some("xls_bounds_limit")
    );
    assert!(app.status.contains("IW1") && app.status.contains("另存为"));

    app.doc.load.notice = None;
    app.sel = (65_536, 0);
    app.sel_end = (65_536, 0);
    app.begin_edit(Some("overflow-row".into()));
    assert!(app.editing.is_none(), "begin_edit past row 65536 on .xls must be blocked");
    assert_eq!(
        app.doc.load.notice.as_ref().and_then(|n| n.tag),
        Some("xls_bounds_limit")
    );

    // 2) Batch write & compound paste crossing IV65536 fail atomically with zero partial write.
    let bad_batch = CellBatchIntent::new(
        0,
        vec![
            CellWrite::cell(
                1,
                0,
                Cell {
                    value: Value::Number(2.0),
                    formula: None,
                },
            ),
            CellWrite::cell(
                65_536,
                0,
                Cell {
                    value: Value::Number(3.0),
                    formula: None,
                },
            ),
        ],
    );
    assert_eq!(
        app.execute_cell_batch_edit(bad_batch, "粘贴", (0, 1, 0)).unwrap_err(),
        TxError::WriteBlocked
    );
    assert_eq!(
        app.wb.sheet(0).value(1, 0),
        Value::Empty,
        "atomic preflight must prevent partial writes before overflow row"
    );

    let mut bad_paste = SheetPasteIntent::new(0);
    bad_paste.writes.push(PasteCellWrite {
        row: 0,
        col: 256,
        cell: Some(Cell {
            value: Value::Text("wide".into()),
            formula: None,
        }),
        dynamic: None,
        style: None,
        rich: PasteRichWrite::Clear,
    });
    let paste_req = crate::tx_exec::AccessRequirements::for_sheet(0);
    assert_eq!(
        app.execute_sheet_paste_edit(bad_paste, &paste_req, "粘贴", (0, 0, 256))
            .unwrap_err(),
        TxError::WriteBlocked
    );

    // 3) Benign blank clear at out-of-range coord (e.g. Ctrl+A clear) is permitted, and writing
    //    at exact boundary IV65536 (65535, 255) succeeds; then InsertRows / InsertCols that would
    //    push IV65536 past ceiling is blocked before mutating!
    let clear_noop = CellBatchIntent::new(0, vec![CellWrite::cell(70_000, 300, Cell::default())]);
    assert!(app.execute_cell_batch_edit(clear_noop, "清除内容", (0, 0, 0)).is_ok());

    edit_cell_text(&mut app, 65_535, 255, "boundary_ok");
    assert_eq!(
        app.wb.sheet(0).value(65_535, 255),
        Value::Text("boundary_ok".into())
    );

    app.structural(Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(
        app.wb.sheet(0).value(65_535, 255),
        Value::Text("boundary_ok".into()),
        "InsertRows pushing row 65536 past .xls limit must be blocked"
    );
    app.structural(Structural::InsertCols { at: 0, n: 1 });
    assert_eq!(
        app.wb.sheet(0).value(65_535, 255),
        Value::Text("boundary_ok".into()),
        "InsertCols pushing col IV past .xls limit must be blocked"
    );

    // 4) Once saved as .xlsx, the .xls ceiling banner clears and cells beyond IV65536 unlock!
    let xlsx_path = env.path("bounds_unlocked.xlsx");
    env.sc("SC_SAVE_AS", xlsx_path.to_str().unwrap());
    app.save(true);
    wait_for_saves_idle(&mut app);
    assert_eq!(app.wb.path.as_deref(), Some(xlsx_path.as_path()));
    assert!(
        app.doc
            .load
            .notice
            .as_ref()
            .is_none_or(|n| n.tag != Some("xls_bounds_limit"))
    );

    edit_cell_text(&mut app, 65_536, 256, "xlsx_extended");
    assert_eq!(
        app.wb.sheet(0).value(65_536, 256),
        Value::Text("xlsx_extended".into())
    );
}

/// Listed by name in `xls-p1-inplace-and-guards.txt`. Inserted columns are saved in place
/// now; moved columns still pause autosave.
#[test]
fn xls_p1_biff8_insert_cols_pauses_autosave_immediately_and_itemizes_save_errors() {
    use sheetcore::model::SheetVisibility;
    use sheetcore::refs::Axis;
    use sheetcore::structural::Structural;
    use sheetcore::transform::CoordTransform;
    use sheetcore::tx::{InsertCopiedAxisIntent, SheetTabIntent, StyledCellWrite, TxIntent};
    use std::io::Write;

    let env = TestEnv::new("xls-p1-struct-notice");
    let xls_path = env.path("vendor_biff8.xls");
    let mut seed = Workbook::new_blank();
    seed.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(10.0),
            formula: None,
        },
    );
    seed.sheets.push(sheetcore::model::Sheet::new("HiddenCandidate"));
    seed.mark_recalc_synced();
    sheetcore::xls_write::write(&xls_path, &seed).unwrap();
    {
        let mut cf = cfb::open_rw(&xls_path).unwrap();
        cf.create_storage("/MsoDataStore").unwrap();
        cf.create_stream("/MsoDataStore/Item1")
            .unwrap()
            .write_all(b"VENDOR_OPAQUE")
            .unwrap();
        cf.flush().unwrap();
    }

    let mut app = new_test_app("甲");
    open_path_until_ready(&mut app, xls_path.clone());
    assert!(app.wb.biff8_source.is_some());

    // 1) Hiding a worksheet on `biff8_source` `.xls` now saves cleanly in place!
    app.execute_local_tx(
        TxIntent::from_sheet_tab(SheetTabIntent::Visibility {
            index: 1,
            visibility: SheetVisibility::Hidden,
        }),
        Some("隐藏工作表".into()),
        (0, 0, 0),
    )
    .unwrap();
    app.save(false);
    wait_for_saves_idle(&mut app);
    assert!(!app.wb.dirty, "sheet visibility must save cleanly in place on biff8_source");
    assert!(app.tasks.autosave_paused_for_format.is_none());
    assert_eq!(
        sheetcore::xlsx::load(&xls_path).unwrap().sheets[1].visibility(),
        SheetVisibility::Hidden
    );

    // 2) Every way to insert or delete whole columns now saves in place without a warning.
    let number = |n: f64| Cell { value: Value::Number(n), formula: None };
    let copied = TxIntent::InsertCopiedAxis(Box::new(InsertCopiedAxisIntent {
        sheet: 0,
        is_col: true,
        target: 0,
        count: 1,
        cells: vec![StyledCellWrite { row: 0, col: 0, cell: Some(number(7.0)), style: None }],
        style_runs: Vec::new(),
        merges: Vec::new(),
        axis_sizes: vec![(0, 90.0)],
        axis_styles: Vec::new(),
        inputs: Default::default(),
        source_styles: Default::default(),
        clear_source: None,
    }));
    let with_cells = TxIntent::StructuralWithCells {
        sheet: 0,
        op: Structural::InsertCols { at: 1, n: 1 },
        writes: vec![StyledCellWrite { row: 0, col: 1, cell: Some(number(8.0)), style: None }],
    };
    let saves_in_place = |app: &mut SheetApp, what: &str, row: &[Option<f64>]| {
        assert!(app.tasks.autosave_paused_for_format.is_none(), "{what}: autosave is paused");
        assert!(!app.status.contains("暂停自动保存"), "{what}: {}", app.status);
        assert!(app.doc.load.notice.as_ref().is_none_or(|n| n.tag != Some("biff8_struct_ceiling")), "{what}");
        app.save(false);
        wait_for_saves_idle(app);
        assert!(!app.wb.dirty, "{what}: {}", app.status);
        let saved = sheetcore::xlsx::load(&xls_path).unwrap();
        for (col, expected) in row.iter().enumerate() {
            let expected = expected.map_or(Value::Empty, Value::Number);
            assert_eq!(saved.sheets[0].value(0, col as u32), expected, "{what}: column {col}");
        }
        let mut container = cfb::open(&xls_path).unwrap();
        let mut kept = Vec::new();
        std::io::Read::read_to_end(
            &mut container.open_stream("/MsoDataStore/Item1").unwrap(),
            &mut kept,
        )
        .unwrap();
        assert_eq!(kept, b"VENDOR_OPAQUE", "{what}");
    };
    app.structural(Structural::InsertCols { at: 0, n: 2 });
    saves_in_place(&mut app, "insert", &[None, None, Some(10.0)]);
    app.structural(Structural::DeleteCols { at: 1, n: 1 });
    saves_in_place(&mut app, "delete", &[None, Some(10.0), None]);
    app.execute_local_tx(copied, None, (0, 0, 0)).unwrap();
    saves_in_place(&mut app, "copied column", &[Some(7.0), None, Some(10.0)]);
    app.execute_local_tx(with_cells, None, (0, 0, 0)).unwrap();
    saves_in_place(&mut app, "insert with cells", &[Some(7.0), Some(8.0), None, Some(10.0)]);
    app.execute_local_tx(TxIntent::from_multi_insert(0, Axis::Col, vec![1, 3]), None, (0, 0, 0))
        .unwrap();
    saves_in_place(
        &mut app,
        "several inserts",
        &[Some(7.0), None, Some(8.0), None, None, Some(10.0)],
    );
    app.execute_local_tx(
        TxIntent::from_delete_col_intervals(0, vec![(0, 1), (3, 4)]),
        None,
        (0, 0, 0),
    )
    .unwrap();
    saves_in_place(&mut app, "several deletions", &[Some(8.0), Some(10.0), None]);

    // 3) Moving a column succeeds in memory, immediately arms `autosave_paused_for_format`,
    //    and posts the actionable `biff8_struct_ceiling` banner.
    app.execute_local_tx(
        TxIntent::Transform(CoordTransform::from_axis_permute(0, Axis::Col, 1, 1, 0).unwrap()),
        None,
        (0, 0, 0),
    )
    .unwrap();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0));
    assert!(
        app.tasks.autosave_paused_for_format.is_some(),
        "moving a column on biff8_source .xls must arm autosave_paused_for_format immediately"
    );
    assert!(
        app.status.contains("移动列") && app.status.contains("暂停自动保存"),
        "unexpected status: {}",
        app.status
    );
    let banner = app
        .doc
        .load
        .notice
        .as_ref()
        .expect("moving a column on biff8_source .xls must post immediate structural ceiling notice");
    assert_eq!(banner.tag, Some("biff8_struct_ceiling"));
    assert!(banner.detail.contains("另存为 .xlsx"));

    // 4) Verify itemized `format_save_error_detail` fallback attribution for filter/CF/hyperlinks/names.
    let mut probe_wb = app.wb.clone();
    probe_wb.sheets[0].filter_dirty = true;
    probe_wb.sheets[0].hyperlinks_dirty = true;
    probe_wb.names_dirty = true;
    let formatted = doc_io::save::format_save_error_detail(
        &probe_wb,
        "原包写回只接受常量、公式与样式更改".into(),
    );
    assert!(
        formatted.contains("自动筛选")
            && formatted.contains("超链接")
            && formatted.contains("定义名称"),
        "got: {formatted}"
    );
}

#[test]
fn xls_biff8_autofilter_and_hyperlink_save_reopen_and_load_incomplete_bounds_guard() {
    use sheetcore::hyperlinks::Hyperlink;
    use sheetcore::sort_filter::Filter;
    use sheetcore::structural::Structural;
    use sheetcore::tx::{
        CellBatchIntent, CellWrite, PasteCellWrite, PasteRichWrite, SheetPasteIntent, TxError,
    };
    use std::collections::HashSet;
    use std::io::Write;

    let env = TestEnv::new("xls-biff8-af-hlink-e2e");
    let xls_path = env.path("vba_af_hlink.xls");
    let real_xls = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures/real_excel.xls");
    std::fs::copy(&real_xls, &xls_path).unwrap();
    {
        let mut cf = cfb::open_rw(&xls_path).unwrap();
        cf.create_storage("/_VBA_PROJECT_CUR").unwrap();
        cf.create_storage("/_VBA_PROJECT_CUR/VBA").unwrap();
        cf.create_stream("/_VBA_PROJECT_CUR/VBA/dir")
            .unwrap()
            .write_all(b"VBA_E2E_STREAM")
            .unwrap();
        cf.flush().unwrap();
    }

    // Part A: `load_incomplete` + `biff8_source` must STILL enforce .xls grid bounds and post
    // the `xls_bounds_limit` banner on structural rejection; VBA .xls must not show a contradictory
    // Yes/No "rebuild without macros" dialog when saving to `.xls`.
    let mut app_guard = new_test_app("甲");
    open_path_until_ready(&mut app_guard, xls_path.clone());
    assert!(app_guard.wb.biff8_source.is_some());
    assert!(app_guard.wb.has_vba);
    // real_excel.xls records WINDOW1.itabCur = 1 ("第二"); switch explicitly to sheet 0 for this test.
    assert!(crate::structural_ops::switch_sheet_view(&mut *app_guard, 0));
    app_guard.wb.load_incomplete = true;
    assert!(
        doc_io::xls_bounds_guard::enforces_xls_grid_bounds(&app_guard.wb),
        "biff8_source .xls must still enforce 65536x256 bounds even when load_incomplete is set"
    );

    let oob = CellBatchIntent::new(
        0,
        vec![CellWrite::cell(
            65_536,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: None,
            },
        )],
    );
    assert_eq!(
        app_guard
            .execute_cell_batch_edit(oob, "越界写入", (0, 65_536, 0))
            .unwrap_err(),
        TxError::WriteBlocked
    );

    edit_cell_text(&mut app_guard, 65_535, 255, "boundary_vba");
    app_guard.doc.load.notice = None;
    app_guard.structural(Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(
        app_guard.wb.sheet(0).value(65_535, 255),
        Value::Text("boundary_vba".into())
    );
    let notice = app_guard
        .doc
        .load
        .notice
        .as_ref()
        .expect("structural bounds rejection must set xls_bounds_limit banner");
    assert_eq!(notice.tag, Some("xls_bounds_limit"));

    let mut vba_probe = app_guard.wb.clone();
    vba_probe.names_dirty = true;
    assert!(
        doc_io::save::biff8_unmodeled_loss_prompt(&vba_probe, &env.path("copy.xls")).is_none(),
        "VBA .xls cannot rebuild as macro-free .xls, so no contradictory Yes/No prompt may appear"
    );
    assert!(
        doc_io::save::biff8_unmodeled_loss_prompt(&vba_probe, &env.path("copy.xlsx")).is_some(),
        "exporting VBA .xls to .xlsx must still warn about unmodeled objects"
    );

    // Part B: App E2E in-place save & reopen of AutoFilter + Hyperlink (with Chinese tooltip) on
    // a VBA `biff8_source` `.xls`.
    let mut app = new_test_app("甲");
    open_path_until_ready(&mut app, xls_path.clone());
    assert!(app.wb.biff8_source.is_some());
    assert!(app.wb.has_vba);
    assert!(crate::structural_ops::switch_sheet_view(&mut *app, 0));

    for (r, (dept, label)) in [
        ("Dept", "Link"),
        ("Finance", "Budget"),
        ("HR", "People"),
        ("Finance", "Audit"),
    ]
    .into_iter()
    .enumerate()
    {
        edit_cell_text(&mut app, r as u32, 0, dept);
        edit_cell_text(&mut app, r as u32, 1, label);
    }

    let mut filter = Filter::new(0, 0, 3, 1);
    let mut allow_dept = HashSet::new();
    allow_dept.insert("Finance".to_string());
    filter.allows.insert(0, allow_dept);
    {
        let sh = app.wb.sheet_mut(0);
        sh.filter = Some(filter);
        sh.filter_dirty = true;
    }
    app.recalc_filter_hidden_on(0);
    assert!(app.wb.sheet(0).hidden_rows.contains(&2));
    assert!(!app.wb.sheet(0).hidden_rows.contains(&1));
    assert!(!app.wb.sheet(0).hidden_rows.contains(&3));

    let mut paste = SheetPasteIntent::new(0);
    paste.writes.push(PasteCellWrite {
        row: 1,
        col: 1,
        cell: Some(Cell {
            value: Value::Text("Budget 2026".into()),
            formula: None,
        }),
        dynamic: None,
        style: None,
        rich: PasteRichWrite::Clear,
    });
    paste.hyperlinks.push((
        (1, 1),
        Some(Hyperlink {
            target: "https://cellan.local/finance/budget".into(),
            external: true,
            tooltip: "查看财务预算表".into(),
            ..Default::default()
        }),
    ));
    let paste_req = crate::tx_exec::AccessRequirements::for_sheet(0);
    app.execute_sheet_paste_edit(paste, &paste_req, "设置超链接", (0, 1, 1))
        .unwrap();
    assert!(app.wb.sheet(0).hyperlinks_dirty);

    app.save(false);
    wait_for_saves_idle(&mut app);
    assert!(
        !app.wb.dirty,
        "in-place BIFF8 save with AutoFilter + Hyperlink must succeed; status={}",
        app.status
    );
    assert!(!app.wb.sheets[0].filter_dirty);
    assert!(!app.wb.sheets[0].hyperlinks_dirty);
    assert!(app.tasks.autosave_paused_for_format.is_none());

    let reopened = sheetcore::xlsx::load(&xls_path).unwrap();
    assert!(reopened.has_vba, "VBA storage must survive in-place save");
    let rsh = &reopened.sheets[0];
    assert_eq!(rsh.value(1, 1), Value::Text("Budget 2026".into()));
    let rf = rsh.filter.as_ref().expect("reopened AutoFilter");
    assert_eq!(rf.range, (0, 0, 3, 1));
    assert!(
        rf.allows.get(&0).is_some_and(|s| s.contains("Finance"))
            || rf.criteria.get(&0).is_some(),
        "expected Finance criterion after roundtrip, got: {rf:?}"
    );
    assert!(rsh.hidden_rows.contains(&2), "row 2 (HR) must remain hidden");
    assert!(!rsh.hidden_rows.contains(&1));
    assert!(!rsh.hidden_rows.contains(&3));

    let rh = rsh
        .hyperlinks
        .get(&(1, 1))
        .expect("reopened hyperlink at B2");
    assert_eq!(rh.target, "https://cellan.local/finance/budget");
    assert!(rh.external);
    assert_eq!(rh.tooltip, "查看财务预算表");

    let mut cf = cfb::open(&xls_path).unwrap();
    let mut vba_bytes = Vec::new();
    std::io::Read::read_to_end(
        &mut cf.open_stream("/_VBA_PROJECT_CUR/VBA/dir").unwrap(),
        &mut vba_bytes,
    )
    .unwrap();
    assert_eq!(vba_bytes, b"VBA_E2E_STREAM");
}

#[test]
fn next_xls_host_can_save_a_tab_change_after_an_uncovered_save() {
    let env = TestEnv::new("biff8-takeover-tab-change");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let xls = copy_xls_fixture(
        &env,
        "../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls",
        "takeover/ledger.xls",
    );
    session_lock::set_dir_marked_shared(&xls, true).unwrap();
    let mut host = new_test_app("甲");
    open_path_until_ready(&mut host, xls.clone());
    let d0 = host.wb.biff8_source.unwrap();
    let mut guest = new_test_app("乙");
    open_path_until_ready(&mut guest, xls.clone());
    pump_pair_until(&mut host, &mut guest, 10, "join", |_, b| b.doc.collab.joined_doc);
    edit_cell_text(&mut host, 10, 0, "FIRST");
    host.save(false);
    assert!(host.tasks.saving.is_some());
    // This edit is not part of the save that is running.
    edit_cell_text(&mut host, 11, 0, "SECOND");
    let deadline = Instant::now() + Duration::from_secs(10);
    while guest.wb.sheet(0).value(11, 0) != Value::Text("SECOND".into()) && Instant::now() < deadline {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(5));
    }
    host.app.autosave = false;
    pump_pair_until(&mut host, &mut guest, 15, "receipt", |a, b| {
        a.wb.biff8_source.is_some_and(|d| d != d0) && b.wb.biff8_source == a.wb.biff8_source
    });
    assert!(guest.wb.dirty);
    host.leave_session();
    promote_peer_to_host(&mut guest);
    guest.add_sheet();
    let mut seen = Vec::new();
    for _ in 0..4 {
        guest.save(false);
        wait_for_saves_idle(&mut guest);
        guest.poll_net();
        seen.push(guest.status.clone());
        if !guest.wb.dirty { break; }
    }
    assert!(!guest.wb.dirty, "status={seen:#?} notice={:?}", guest.doc.load.notice);
    guest.leave_session();
}
