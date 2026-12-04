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
    let mut biff_wb = Workbook::new_blank();
    biff_wb.path = Some(PathBuf::from("complex.xls"));
    biff_wb.biff8_source = Some([7u8; 32]);
    biff_wb.dirty = true;
    tasks.last_save_ms = None;
    assert_eq!(tasks.autosave_windows(&biff_wb), (5_000, 30_000));
    // Continuous typing for 10s with recent edit must not fire.
    tasks.last_edit = Some(Instant::now());
    tasks.autosave_dirty_since = Some(Instant::now() - Duration::from_secs(10));
    assert!(!tasks.autosave_due(&biff_wb, None));
    // Idle for 6s fires promptly.
    tasks.last_edit = Some(Instant::now() - Duration::from_secs(6));
    assert!(tasks.autosave_due(&biff_wb, None));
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
    let _ = ctx.run(input, |ctx| eframe::App::update(&mut app, ctx, &mut frame));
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
