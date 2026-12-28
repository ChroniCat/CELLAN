//! App-layer E2E VLOOKUP, Bulk Paste/Fill & Close-Save Recalc Benchmark Suite.
//!
//! Run with:
//!   cargo test --profile bench --offline -p app --no-default-features --features glow --bin app perf_vlookup_e2e_tests -- --nocapture --test-threads=1

use super::*;
use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Dxf};
use sheetcore::formula::deps::Deps;
use sheetcore::formula::{self, FValue, set_formula};
use sheetcore::model::{Cell, Sheet, Value};
use std::time::{Duration, Instant};

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn r2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn emit(name: &str, metrics: serde_json::Value) {
    println!(
        "PERF_VLOOKUP_APP_JSON: {}",
        serde_json::json!({ "bench": name, "metrics": metrics })
    );
}

fn num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

fn txt(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn run_full_frame(app: &mut SheetApp, ctx: &egui::Context) -> f64 {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1440.0, 900.0),
        )),
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    let t0 = Instant::now();
    let _ = ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame));
    ms(t0.elapsed())
}

fn new_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.prefs.name_onboarded = true;
    app.app.autosave = false;
    app
}

fn populate_source_with_formula_keys(sh: &mut Sheet, rows: u32) {
    for r in 0..rows {
        sh.set(r, 1, txt(&format!("DEPT{:02}", r % 40)));
        sh.set(r, 2, txt(&format!("ID{:05}", r)));
        sh.set(r, 3, num((r * 2 + 10) as f64));
        set_formula(
            sh,
            r,
            0,
            &format!("=B{}&\"-\"&C{}", r + 1, r + 1),
            FValue::Empty,
        );
    }
}

/// E2E-1: Edit source cell -> VLOOKUP viewport visibility & full settle latency (single + 5-edit burst)
#[test]
fn e2e_01_edit_source_vlookup_glass_and_burst() {
    let _env = crate::test_env::TestEnv::new("e2e-vlookup-glass-burst");
    crate::clear_test_clipboard();
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);

    let src_rows = 15_000u32;
    let q_rows = 10_000u32;
    app.wb.sheets[0].name = "Report".into();
    let mut src = Sheet::new("Source");
    populate_source_with_formula_keys(&mut src, src_rows);
    app.wb.sheets.push(src);

    // Report!E1 = live adjustment param; Report!B1:B10000 = VLOOKUP(...) + $E$1
    app.wb.sheets[0].set(0, 4, num(0.0));
    for r in 0..q_rows {
        let idx = r % src_rows;
        app.wb.sheets[0].set(r, 0, txt(&format!("DEPT{:02}-ID{:05}", idx % 40, idx)));
        set_formula(
            &mut app.wb.sheets[0],
            r,
            1,
            &format!(
                "=VLOOKUP(A{},Source!$A$1:$D${src_rows},4,FALSE)+$E$1",
                r + 1
            ),
            FValue::Empty,
        );
    }
    // Add CF rule on Report!B1:B10000 to capture post-recalc CF invalidation cost
    app.wb.sheets[0].cf.dxfs.push(Dxf {
        fill: Some([230, 245, 230]),
        ..Default::default()
    });
    app.wb.sheets[0].cf.blocks.push(CfBlock {
        ranges: vec![(0, 1, q_rows - 1, 1)],
        rules: vec![CfRule {
            priority: 1,
            stop: false,
            kind: CfKind::CellIs {
                op: CfOp::Greater,
                a: "100".into(),
                b: String::new(),
                dxf: 0,
            },
        }],
        pivot: false,
    });

    formula::recalc_all_force(&mut app.wb);
    app.set_deps(Deps::build_after_recalc(&app.wb).into());
    app.doc.calc.deps_built = true;
    app.wb.dirty = false;

    // Warm viewport on Report (rows 0..35 visible)
    app.switch_sheet_view(0);
    for _ in 0..3 {
        run_full_frame(&mut app, &ctx);
    }
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(10.0));

    // 1a. Single isolated edit to Report!E1 (0 -> 100) while viewing Report!B1:B35
    app.sel = (0, 4);
    app.sel_end = (0, 4);
    let t0 = Instant::now();
    app.begin_edit(Some("100".into()));
    assert!(app.commit_edit(None));
    let commit_ms = ms(t0.elapsed());
    let visible_immediate = app.wb.sheet(0).value(0, 1) == Value::Number(110.0);
    let mut visible_ms = if visible_immediate { commit_ms } else { -1.0 };

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut frames = 0usize;
    while (app.tasks.recalc_pending() || app.doc.calc.bg_recalc_rx.is_some())
        && Instant::now() < deadline
    {
        run_full_frame(&mut app, &ctx);
        frames += 1;
        if visible_ms < 0.0 && app.wb.sheet(0).value(0, 1) == Value::Number(110.0) {
            visible_ms = ms(t0.elapsed());
        }
        if app.tasks.recalc_pending() || app.doc.calc.bg_recalc_rx.is_some() {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let full_settle_ms = ms(t0.elapsed());
    if visible_ms < 0.0 && app.wb.sheet(0).value(0, 1) == Value::Number(110.0) {
        visible_ms = full_settle_ms;
    }
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(110.0));
    assert_eq!(
        app.wb.sheet(0).value(q_rows - 1, 1),
        Value::Number(((q_rows - 1) * 2 + 10 + 100) as f64)
    );

    // 1b. Burst of 5 edits spaced 80ms apart (< 250ms burst debounce)
    let mut last_edit_t = Instant::now();
    for step in 1..=5u32 {
        app.sel = (0, 4);
        app.sel_end = (0, 4);
        app.begin_edit(Some(format!("{}", 100 + step * 10)));
        assert!(app.commit_edit(None));
        last_edit_t = Instant::now();
        run_full_frame(&mut app, &ctx);
        if step < 5 {
            std::thread::sleep(Duration::from_millis(80));
        }
    }
    let want_final = Value::Number(160.0);
    let mut burst_visible_ms = if app.wb.sheet(0).value(0, 1) == want_final {
        ms(last_edit_t.elapsed())
    } else {
        -1.0
    };
    let dl2 = Instant::now() + Duration::from_secs(30);
    while (app.tasks.recalc_pending() || app.doc.calc.bg_recalc_rx.is_some())
        && Instant::now() < dl2
    {
        run_full_frame(&mut app, &ctx);
        if burst_visible_ms < 0.0 && app.wb.sheet(0).value(0, 1) == want_final {
            burst_visible_ms = ms(last_edit_t.elapsed());
        }
        if app.tasks.recalc_pending() || app.doc.calc.bg_recalc_rx.is_some() {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let burst_settle_ms = ms(last_edit_t.elapsed());
    assert_eq!(app.wb.sheet(0).value(0, 1), want_final);

    emit(
        "e2e_01_edit_source_vlookup_glass_and_burst",
        serde_json::json!({
            "src_rows": src_rows,
            "queries": q_rows,
            "single_commit_ms": r2(commit_ms),
            "single_visible_immediate": visible_immediate,
            "single_visible_ms": r2(visible_ms),
            "single_full_settle_ms": r2(full_settle_ms),
            "single_wait_frames": frames,
            "burst5_last_edit_visible_ms": r2(burst_visible_ms),
            "burst5_last_edit_settle_ms": r2(burst_settle_ms),
        }),
    );
}

/// E2E-2: Paste 2,001 VLOOKUP formulas onto a workbook with 25,000 existing formulas (P0-7 >=512 Deps destruction cliff)
#[test]
fn e2e_02_paste_2001_vlookup_formulas() {
    let _env = crate::test_env::TestEnv::new("e2e-paste-2001-vlookup");
    crate::clear_test_clipboard();
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);

    let src_rows = 10_000u32;
    let heavy_rows = 25_000u32;
    let paste_rows = 2_001u32;

    app.wb.sheets[0].name = "Report".into();
    let mut src = Sheet::new("Source");
    for r in 0..src_rows {
        src.set(r, 0, txt(&format!("SKU-{r:05}")));
        src.set(r, 1, num((r * 5 + 1) as f64));
    }
    app.wb.sheets.push(src);

    let mut heavy = Sheet::new("HeavyLedger");
    for r in 0..heavy_rows {
        let idx = r % src_rows;
        heavy.set(r, 0, txt(&format!("SKU-{idx:05}")));
        set_formula(
            &mut heavy,
            r,
            1,
            &format!("=VLOOKUP(A{},Source!$A$1:$B${src_rows},2,FALSE)", r + 1),
            FValue::Empty,
        );
    }
    app.wb.sheets.push(heavy);

    // Report: A1:A2002 keys, B1 template VLOOKUP
    for r in 0..=paste_rows {
        let idx = r % src_rows;
        app.wb.sheets[0].set(r, 0, txt(&format!("SKU-{idx:05}")));
    }
    set_formula(
        &mut app.wb.sheets[0],
        0,
        1,
        &format!("=VLOOKUP(A1,Source!$A$1:$B${src_rows},2,FALSE)"),
        FValue::Empty,
    );

    formula::recalc_all_force(&mut app.wb);
    app.set_deps(Deps::build_after_recalc(&app.wb).into());
    app.doc.calc.deps_built = true;
    app.switch_sheet_view(0);
    run_full_frame(&mut app, &ctx);

    // Copy B1 and paste into B2:B2002 (2,001 formula cells!)
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.clip_copy(false, &ctx);

    app.sel = (1, 1);
    app.sel_end = (paste_rows, 1);
    let t0 = Instant::now();
    app.clip_paste(false, None);
    let paste_ui_ms = ms(t0.elapsed());
    let deps_destroyed = !app.doc.calc.deps_built;
    let needs_full = app.tasks.needs_full;

    let dl = Instant::now() + Duration::from_secs(60);
    while (app.tasks.recalc_pending()
        || app.doc.calc.bg_recalc_rx.is_some()
        || !app.doc.calc.deps_built)
        && Instant::now() < dl
    {
        run_full_frame(&mut app, &ctx);
        std::thread::sleep(Duration::from_millis(2));
    }
    let settle_total_ms = ms(t0.elapsed());
    assert_eq!(
        app.wb.sheet(0).value(paste_rows, 1),
        Value::Number(((paste_rows % src_rows) * 5 + 1) as f64)
    );

    emit(
        "e2e_02_paste_2001_vlookup_formulas",
        serde_json::json!({
            "paste_rows": paste_rows,
            "existing_formulas": heavy_rows + 1,
            "paste_ui_ms": r2(paste_ui_ms),
            "deps_destroyed_immediately": deps_destroyed,
            "needs_full_immediately": needs_full,
            "settle_total_ms": r2(settle_total_ms),
        }),
    );
}

/// E2E-3: Concurrent small edit while bg recalc is running on a workbook with 1 tiny `=SEQUENCE(2)` (P0-9 NeedsFullRecalc trap)
#[test]
fn e2e_03_concurrent_edit_with_sequence2_spill() {
    let _env = crate::test_env::TestEnv::new("e2e-concurrent-seq2-spill");
    crate::clear_test_clipboard();
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);

    let src_rows = 15_000u32;
    let q_rows = 15_000u32;
    app.wb.sheets[0].name = "Report".into();
    let mut src = Sheet::new("Source");
    populate_source_with_formula_keys(&mut src, src_rows);
    app.wb.sheets.push(src);

    for r in 0..q_rows {
        let idx = r % src_rows;
        app.wb.sheets[0].set(r, 0, txt(&format!("DEPT{:02}-ID{:05}", idx % 40, idx)));
        set_formula(
            &mut app.wb.sheets[0],
            r,
            1,
            &format!("=VLOOKUP(A{},Source!$A$1:$D${src_rows},4,FALSE)", r + 1),
            FValue::Empty,
        );
    }
    // Single tiny dynamic array on Report!Z1 (completely unrelated to Source!)
    set_formula(&mut app.wb.sheets[0], 0, 25, "=SEQUENCE(2)", FValue::Empty);

    formula::recalc_all_force(&mut app.wb);
    app.set_deps(Deps::build_after_recalc(&app.wb).into());
    app.doc.calc.deps_built = true;
    app.switch_sheet_view(1);
    run_full_frame(&mut app, &ctx);

    // 1) Edit Source!D1 to kick off background recalc of 15,000 VLOOKUPs
    app.sel = (0, 3);
    app.sel_end = (0, 3);
    let t0 = Instant::now();
    app.begin_edit(Some("99999".into()));
    assert!(app.commit_edit(None));
    // Dispatch background worker on next frame
    run_full_frame(&mut app, &ctx);
    let bg_running = app.doc.calc.bg_recalc_rx.is_some();

    // 2) While bg recalc is running, make a 1-cell unrelated edit on Report!AA1
    app.switch_sheet_view(0);
    app.sel = (0, 26);
    app.sel_end = (0, 26);
    app.begin_edit(Some("42".into()));
    assert!(app.commit_edit(None));

    let mut saw_needs_full = app.tasks.needs_full;
    let dl = Instant::now() + Duration::from_secs(60);
    while (app.tasks.recalc_pending() || app.doc.calc.bg_recalc_rx.is_some())
        && Instant::now() < dl
    {
        run_full_frame(&mut app, &ctx);
        saw_needs_full |= app.tasks.needs_full;
        if app.tasks.recalc_pending() || app.doc.calc.bg_recalc_rx.is_some() {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let total_settle_ms = ms(t0.elapsed());
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(99_999.0));
    assert_eq!(app.wb.sheet(0).value(0, 26), Value::Number(42.0));

    emit(
        "e2e_03_concurrent_edit_with_sequence2_spill",
        serde_json::json!({
            "src_rows": src_rows,
            "queries": q_rows,
            "bg_was_running_on_concurrent_edit": bg_running,
            "degraded_to_needs_full": saw_needs_full,
            "total_settle_ms": r2(total_settle_ms),
        }),
    );
}

/// E2E-4: Close-and-Save triggering 「正在重算公式」 (User pain point #3!)
#[test]
fn e2e_04_close_save_recalc_stall() {
    let env = crate::test_env::TestEnv::new("e2e-close-save-recalc");
    crate::clear_test_clipboard();
    let ctx = egui::Context::default();

    let build_saved_app = |tag: &str| -> (Box<SheetApp>, std::path::PathBuf) {
        let mut app = new_app(&ctx);
        let src_rows = 15_000u32;
        let q_rows = 20_000u32;
        app.wb.sheets[0].name = "Report".into();
        let mut src = Sheet::new("Source");
        populate_source_with_formula_keys(&mut src, src_rows);
        app.wb.sheets.push(src);
        for r in 0..q_rows {
            let idx = r % src_rows;
            app.wb.sheets[0].set(r, 0, txt(&format!("DEPT{:02}-ID{:05}", idx % 40, idx)));
            set_formula(
                &mut app.wb.sheets[0],
                r,
                1,
                &format!("=VLOOKUP(A{},Source!$A$1:$D${src_rows},4,FALSE)", r + 1),
                FValue::Empty,
            );
        }

        if tag == "close_save_paste2001" {
            assert_eq!(app.wb.sheet_mut(0).clear_cells_rect(1, 1, 2_001, 1), 2_001);
        }
        formula::recalc_all_force(&mut app.wb);
        let path = env.path(&format!("{tag}.xlsx"));
        sheetcore::xlsx::save_atomic_with_receipt(&path, &app.wb)
            .unwrap()
            .apply_to(&mut app.wb);
        app.wb.path = Some(path.clone());
        app.wb.dirty = false;
        app.set_deps(Deps::build_after_recalc(&app.wb).into());
        app.doc.calc.deps_built = true;
        run_full_frame(&mut app, &ctx);
        (app, path)
    };

    // Case 4A: Edit 1 source cell -> immediately Close-and-Save while bg recalc is pending/running
    {
        let (mut app, path) = build_saved_app("close_save_edit1");
        app.switch_sheet_view(1);
        app.sel = (0, 3);
        app.sel_end = (0, 3);
        app.begin_edit(Some("88888".into()));
        assert!(app.commit_edit(None));
        // Dispatch bg recalc
        run_full_frame(&mut app, &ctx);
        let bg_active_before_close = app.doc.calc.bg_recalc_rx.is_some();

        let t_close = Instant::now();
        app.workspace.save_all_before_exit = true;
        let t_ui = Instant::now();
        app.advance_save_and_exit(&ctx);
        let close_dispatch_ui_ms = ms(t_ui.elapsed());
        let save_recalc_flag = app.tasks.save_recalculating;
        let mut saw_save_recalc_ever = save_recalc_flag;

        let dl = Instant::now() + Duration::from_secs(60);
        while (app.workspace.save_all_before_exit || app.has_pending_save())
            && Instant::now() < dl
        {
            run_full_frame(&mut app, &ctx);
            saw_save_recalc_ever |= app.tasks.save_recalculating;
            if app.workspace.save_all_before_exit || app.has_pending_save() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let close_save_wall_ms = ms(t_close.elapsed());
        assert!(!app.workspace.save_all_before_exit && !app.has_pending_save(), "close timed out");
        assert!(app.workspace.close_save_error.is_none(), "{}", app.status);
        assert!(!app.tasks.manual_save_queued && !app.tasks.save_after_recalc);
        assert!(!app.wb.dirty, "close must commit changes");
        let reloaded = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(reloaded.sheets[0].value(0, 1), Value::Number(88_888.0));

        emit(
            "e2e_04a_close_save_during_bg_recalc",
            serde_json::json!({
                "bg_active_before_close": bg_active_before_close,
                "save_recalculating_flag": save_recalc_flag,
                "saw_save_recalculating_ever": saw_save_recalc_ever,
                "close_dispatch_ui_ms": r2(close_dispatch_ui_ms),
                "close_save_wall_ms": r2(close_save_wall_ms),
            }),
        );
    }

    // Case 4B: Paste 2,001 VLOOKUP formulas -> immediately Close-and-Save (Deps destroyed -> full recalc during save!)
    {
        let (mut app, path) = build_saved_app("close_save_paste2001");
        let has_expected_block = |wb: &sheetcore::Workbook| {
            (1..=2_001u32).all(|r| {
                let formula = format!("=VLOOKUP(A{},Source!$A$1:$D$15000,4,FALSE)", r+1);
                wb.sheet(0).formula_of(r, 1) == Some(formula.as_str())
                    && wb.sheet(0).value(r, 1) == Value::Number((r * 2 + 10) as f64)
            })
        };
        let before = sheetcore::xlsx::load(&path).unwrap();
        assert!(!has_expected_block(&before));
        assert!((1..=2_001).all(|r| before.sheet(0).get(r, 1).is_none()));
        assert!(!app.wb.dirty);
        drop(before);
        app.switch_sheet_view(0);
        app.sel = (0, 1);
        app.sel_end = (0, 1);
        app.clip_copy(false, &ctx);
        app.sel = (1, 1);
        app.sel_end = (2_001, 1);
        app.clip_paste(false, None);
        assert!(app.wb.dirty, "pasting over the intentionally empty range must change the workbook");
        assert!(app.wb.sheet(0).formula_of(2_001, 1).is_some());
        let deps_built_at_close = app.doc.calc.deps_built;
        let needs_full_at_close = app.tasks.needs_full;

        let t_close = Instant::now();
        app.workspace.save_all_before_exit = true;
        let t_ui = Instant::now();
        app.advance_save_and_exit(&ctx);
        let close_dispatch_ui_ms = ms(t_ui.elapsed());
        let save_recalc_flag = app.tasks.save_recalculating;
        let mut saw_save_recalc_ever = save_recalc_flag;

        let dl = Instant::now() + Duration::from_secs(60);
        while (app.workspace.save_all_before_exit || app.has_pending_save())
            && Instant::now() < dl
        {
            run_full_frame(&mut app, &ctx);
            saw_save_recalc_ever |= app.tasks.save_recalculating;
            if app.workspace.save_all_before_exit || app.has_pending_save() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let close_save_wall_ms = ms(t_close.elapsed());
        assert!(!app.workspace.save_all_before_exit && !app.has_pending_save(), "close timed out");
        assert!(app.workspace.close_save_error.is_none(), "{}", app.status);
        assert!(!app.tasks.manual_save_queued && !app.tasks.save_after_recalc);
        assert!(!app.wb.dirty, "close must commit changes");
        let reloaded = sheetcore::xlsx::load(&path).unwrap();
        assert!(has_expected_block(&reloaded), "all 2,001 formula locations and saved values");
        assert_eq!(reloaded.sheets[0].value(2_001, 1), Value::Number((2001 * 2 + 10) as f64));

        emit(
            "e2e_04b_close_save_after_paste_2001",
            serde_json::json!({
                "deps_built_at_close": deps_built_at_close,
                "needs_full_at_close": needs_full_at_close,
                "save_recalculating_flag": save_recalc_flag,
                "saw_save_recalculating_ever": saw_save_recalc_ever,
                "close_dispatch_ui_ms": r2(close_dispatch_ui_ms),
                "close_save_wall_ms": r2(close_save_wall_ms),
            }),
        );
    }
}
