#![cfg(test)]

use std::time::{Duration, Instant};

use eframe::egui::{self, Pos2, RawInput, Rect, Vec2};
use sheetcore::model::{Cell, Value};
use sheetcore::protection::SheetProtection;
use sheetcore::style::CellStyle;

use crate::app_state::CanvasFocus;
use crate::frame_pipeline;
use crate::headless_probes;
use crate::test_env::TestEnv;
use crate::{A11yStep, SheetApp, install_fonts};

fn new_probe_app(ctx: &egui::Context) -> Box<SheetApp> {
    install_fonts(ctx);
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;
    app.doc.collab.auto_share = false;
    app
}

fn step_eframe_frame(
    app: &mut SheetApp,
    ctx: &egui::Context,
    frame: &mut eframe::Frame,
    screen: Rect,
    time_secs: f64,
) -> egui::FullOutput {
    let mut raw = RawInput {
        screen_rect: Some(screen),
        time: Some(time_secs),
        ..Default::default()
    };
    eframe::App::raw_input_hook(app, ctx, &mut raw);
    ctx.run(raw, |c| eframe::App::update(app, c, frame))
}

fn cell_center_rounded(app: &SheetApp, r: u32, c: u32) -> Pos2 {
    let hit = app
        .interaction
        .last_grid_hit
        .as_ref()
        .expect("grid must have rendered at least one frame before computing cell center");
    let (cols, rows) = app.view_axes();
    let x = hit.body.x + (cols.pos(c) + cols.size(c) * 0.5) * hit.zoom - hit.scroll.x;
    let y = hit.body.y + (rows.pos(r) + rows.size(r) * 0.5) * hit.zoom - hit.scroll.y;
    egui::pos2(x.round(), y.round())
}

// ============================================================================
// #3 (R01-harness-outline-probe-boundary) — SC_OPEN_DIALOG=level / SC_LEVEL
// ============================================================================

#[test]
fn m5p3d2_3_outline_level_probe_parses_ascii_prefixes_and_rejects_malformed_inputs() {
    assert_eq!(headless_probes::parse_outline_level_spec("r2"), Ok((true, 2)));
    assert_eq!(headless_probes::parse_outline_level_spec("c1"), Ok((false, 1)));
    assert!(
        headless_probes::parse_outline_level_spec("行2").is_err(),
        "multi-byte UTF-8 prefix must return Err without panicking"
    );
    assert!(
        headless_probes::parse_outline_level_spec("").is_err(),
        "empty string must return Err without panicking"
    );
    assert!(
        headless_probes::parse_outline_level_spec("x9").is_err(),
        "unknown ASCII prefix must return Err"
    );
    assert!(
        headless_probes::parse_outline_level_spec("r0").is_err(),
        "level 0 must be rejected"
    );
    assert!(
        headless_probes::parse_outline_level_spec("c").is_err(),
        "missing numeric level must be rejected"
    );

    let env = TestEnv::new("m5p3d2-3-outline-level-probe");
    let ctx = egui::Context::default();
    let mut app = new_probe_app(&ctx);
    app.wb.sheets[0].row_levels = [(1, 1), (2, 2), (3, 2)].into();
    app.wb.sheets[0].col_levels = [(1, 1), (2, 2)].into();
    app.wb.dirty = false;

    // 1) Empty, multi-byte UTF-8 ("行2"), and invalid prefix ("x9") must not panic and must have zero side effects.
    env.sc("SC_OPEN_DIALOG", "level");
    for bad in ["行2", "", "x9"] {
        env.sc("SC_LEVEL", bad);
        app.status.clear();
        headless_probes::run_post_load_probes(&mut *app);
        assert!(
            app.status.contains("SC_LEVEL"),
            "malformed SC_LEVEL={bad:?} must report a clear error status, got {:?}",
            app.status
        );
        assert!(
            app.wb.sheets[0].hidden_rows_user.is_empty(),
            "malformed SC_LEVEL={bad:?} must not hide any rows"
        );
        assert!(
            app.wb.sheets[0].hidden_cols.is_empty(),
            "malformed SC_LEVEL={bad:?} must not hide any cols"
        );
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
    }

    // 2) Valid row level "r2": hides rows with outline level >= 2 while keeping level 1 visible.
    env.sc("SC_LEVEL", "r2");
    headless_probes::run_post_load_probes(&mut *app);
    assert!(!app.wb.sheets[0].hidden_rows_user.contains(&1));
    assert!(app.wb.sheets[0].hidden_rows_user.contains(&2));
    assert!(app.wb.sheets[0].hidden_rows_user.contains(&3));
    assert!(app.wb.sheets[0].hidden_cols.is_empty());

    // 3) Valid col level "c1": hides columns with outline level >= 1.
    env.sc("SC_LEVEL", "c1");
    headless_probes::run_post_load_probes(&mut *app);
    assert!(app.wb.sheets[0].hidden_cols.contains(&1));
    assert!(app.wb.sheets[0].hidden_cols.contains(&2));
}

// ============================================================================
// #5 (R01-harness-textbox-probe-rejection) — SC_TEXTBOX / SC_TB_TEXT
// ============================================================================

#[test]
fn m5p3d2_5_textbox_probe_allowed_insert_and_clean_rejections_without_panic_or_clobber() {
    // 1) Allowed insert on unprotected empty sheet with SC_TB_TEXT.
    {
        let env = TestEnv::new("m5p3d2-5-tb-allowed");
        let ctx = egui::Context::default();
        let mut app = new_probe_app(&ctx);
        env.sc("SC_TEXTBOX", "20,30,120,48");
        env.sc("SC_TB_TEXT", "Budget Note");
        headless_probes::run_post_load_probes(&mut *app);
        assert_eq!(app.wb.sheets[0].textboxes.len(), 1);
        assert_eq!(app.wb.sheets[0].textboxes[0].text, "Budget Note");
    }

    // 2) Rejected insert on empty protected sheet WITHOUT SC_TB_TEXT -> no OOB panic.
    {
        let env = TestEnv::new("m5p3d2-5-tb-reject-empty-notext");
        let ctx = egui::Context::default();
        let mut app = new_probe_app(&ctx);
        app.wb.sheets[0].protection = Some(SheetProtection::default());
        env.sc("SC_TEXTBOX", "20,30,120,48");
        headless_probes::run_post_load_probes(&mut *app);
        assert!(app.wb.sheets[0].textboxes.is_empty());
        assert!(!app.status.is_empty(), "rejection should populate status reason");
    }

    // 3) Rejected insert on empty protected sheet WITH SC_TB_TEXT -> no OOB panic.
    {
        let env = TestEnv::new("m5p3d2-5-tb-reject-empty-withtext");
        let ctx = egui::Context::default();
        let mut app = new_probe_app(&ctx);
        app.wb.sheets[0].protection = Some(SheetProtection::default());
        env.sc("SC_TEXTBOX", "20,30,120,48");
        env.sc("SC_TB_TEXT", "ShouldNotPanic");
        headless_probes::run_post_load_probes(&mut *app);
        assert!(app.wb.sheets[0].textboxes.is_empty());
    }

    // 4) Rejected insert on protected sheet with an existing selected textbox -> must NOT clobber it!
    {
        let env = TestEnv::new("m5p3d2-5-tb-reject-existing");
        let ctx = egui::Context::default();
        let mut app = new_probe_app(&ctx);
        app.tb_create(10.0, 10.0, 100.0, 40.0);
        assert_eq!(app.wb.sheets[0].textboxes.len(), 1);
        let mut seed = app.wb.sheets[0].textboxes[0].clone();
        let orig_id = seed.id;
        seed.text = "Keep Me Intact".into();
        app.tb_commit(0, seed);
        app.set_canvas_focus(CanvasFocus::shape_single(0));
        let depth_before = app.undo.depth();

        app.wb.sheets[0].protection = Some(SheetProtection::default());
        env.sc("SC_TEXTBOX", "50,60,120,48");
        env.sc("SC_TB_TEXT", "Clobbered Text");
        headless_probes::run_post_load_probes(&mut *app);

        assert_eq!(app.wb.sheets[0].textboxes.len(), 1);
        assert_eq!(app.wb.sheets[0].textboxes[0].id, orig_id);
        assert_eq!(
            app.wb.sheets[0].textboxes[0].text, "Keep Me Intact",
            "rejected SC_TEXTBOX must not overwrite pre-existing textbox text"
        );
        assert_eq!(
            app.undo.depth(),
            depth_before,
            "rejected SC_TEXTBOX must not push spurious undo entries"
        );
    }
}

// ============================================================================
// #6 (R01-harness-undo-probe-empty) — SC_UNDO_TEST on empty & pre-filled B2
// ============================================================================

#[test]
fn m5p3d2_6_undo_probe_handles_empty_b2_and_real_clear_history() {
    let env = TestEnv::new("m5p3d2-6-undo-probe-empty");
    let ctx = egui::Context::default();
    let mut app = new_probe_app(&ctx);

    let report = headless_probes::run_undo_probe_steps(&mut *app);
    assert!(report.ok, "undo probe report must pass on empty B2: {report:#?}");

    assert_eq!(report.initial.value, Value::Empty);
    assert_eq!(report.initial.authored_input, None);
    assert!(!report.initial.style.bold);
    assert!(!report.initial.style.italic);

    let expected_999 = Some(Cell {
        value: Value::Number(999.0),
        formula: None,
    });
    assert_eq!(report.after_edit.value, Value::Number(999.0));
    assert_eq!(report.after_edit.authored_input, expected_999);
    assert_eq!(report.after_edit.style, report.initial.style);

    assert_eq!(report.after_edit_undo, report.initial);
    assert_eq!(report.after_edit_redo, report.after_edit);

    assert!(report.after_style.style.bold);
    assert_eq!(report.after_style.value, Value::Number(999.0));
    assert_eq!(report.after_style.authored_input, expected_999);
    assert_eq!(report.after_style_undo, report.after_edit);

    assert_eq!(report.after_clear.value, Value::Empty);
    assert_eq!(report.after_clear.authored_input, None);
    assert_eq!(report.after_clear.style, report.initial.style);

    assert_eq!(
        report.after_clear_undo, report.after_edit,
        "undoing real clear must restore edited 999 (not hardcoded 7)"
    );
    assert_eq!(report.after_clear_redo, report.after_clear);
    assert_eq!(report.undo_depth, (2, 0));

    // Also run the env-gated `undo_probe` entry point end-to-end on a fresh empty sheet.
    env.sc("SC_UNDO_TEST", "1");
    let mut app2 = new_probe_app(&ctx);
    headless_probes::undo_probe(&mut *app2);
    assert!(app2.probes.probe_done);
    assert_eq!(app2.wb.sheets[0].value(1, 1), Value::Empty);
    assert_eq!(app2.wb.sheets[0].authored_input(1, 1), None);
    // Undoing clear restores 999; undoing edit restores empty B2.
    app2.do_undo(false);
    assert_eq!(app2.wb.sheets[0].value(1, 1), Value::Number(999.0));
    app2.do_undo(false);
    assert_eq!(app2.wb.sheets[0].value(1, 1), Value::Empty);
    assert_eq!(app2.wb.sheets[0].authored_input(1, 1), None);
}

#[test]
fn m5p3d2_6_undo_probe_preserves_prefilled_italic_42_across_edit_style_and_clear() {
    let _env = TestEnv::new("m5p3d2-6-undo-probe-prefilled-italic");
    let ctx = egui::Context::default();
    let mut app = new_probe_app(&ctx);

    let mut italic = CellStyle::default();
    italic.italic = true;
    let st_id = app.wb.styles.intern(italic.clone());
    app.wb.sheets[0].set(
        1,
        1,
        Cell {
            value: Value::Number(42.0),
            formula: None,
        },
    );
    app.wb.sheets[0].set_style(1, 1, st_id);

    let report = headless_probes::run_undo_probe_steps(&mut *app);
    assert!(
        report.ok,
        "undo probe report must pass on pre-filled italic 42 in B2: {report:#?}"
    );

    let expected_42 = Some(Cell {
        value: Value::Number(42.0),
        formula: None,
    });
    let expected_999 = Some(Cell {
        value: Value::Number(999.0),
        formula: None,
    });

    assert_eq!(report.initial.value, Value::Number(42.0));
    assert_eq!(report.initial.authored_input, expected_42);
    assert!(report.initial.style.italic);
    assert!(!report.initial.style.bold);

    assert_eq!(report.after_edit.value, Value::Number(999.0));
    assert_eq!(report.after_edit.authored_input, expected_999);
    assert!(report.after_edit.style.italic);
    assert!(!report.after_edit.style.bold);

    assert_eq!(report.after_edit_undo, report.initial);
    assert_eq!(report.after_edit_redo, report.after_edit);

    assert!(report.after_style.style.bold);
    assert!(report.after_style.style.italic);
    assert_eq!(report.after_style_undo, report.after_edit);

    // Real clear_selection clears content while preserving the italic style.
    assert_eq!(report.after_clear.value, Value::Empty);
    assert_eq!(report.after_clear.authored_input, None);
    assert!(report.after_clear.style.italic);
    assert!(!report.after_clear.style.bold);

    assert_eq!(report.after_clear_undo, report.after_edit);
    assert_eq!(report.after_clear_redo, report.after_clear);

    // Stepping undo back to initial state restores 999 (italic) then 42 (italic).
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].value(1, 1), Value::Number(999.0));
    assert!(app.wb.styles.get(app.wb.sheets[0].style_of(1, 1)).italic);
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].value(1, 1), Value::Number(42.0));
    assert_eq!(
        app.wb.sheets[0]
            .authored_input(1, 1)
            .map(|c| c.into_owned()),
        expected_42
    );
    assert!(app.wb.styles.get(app.wb.sheets[0].style_of(1, 1)).italic);
}

// ============================================================================
// #1201 (R08-root-pointer-inject) — SC_DRAG_SEL, SC_PTR, SC_DBLCLICK
// ============================================================================

#[test]
fn m5p3d2_1201_sc_drag_sel_drives_real_grid_range_selection() {
    let env = TestEnv::new("m5p3d2-1201-sc-drag-sel");
    let ctx = egui::Context::default();
    let mut app = new_probe_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));

    // Warm up 1 frame so the grid renders and records `last_grid_hit`.
    let _ = step_eframe_frame(&mut *app, &ctx, &mut frame, screen, 0.0);
    let b3 = cell_center_rounded(&app, 2, 1);
    let e5 = cell_center_rounded(&app, 4, 4);
    assert_eq!((app.sel, app.sel_end), ((0, 0), (0, 0)));

    env.sc(
        "SC_DRAG_SEL",
        &format!("{:.0},{:.0},{:.0},{:.0}", b3.x, b3.y, e5.x, e5.y),
    );
    for i in 1..=9 {
        let _ = step_eframe_frame(&mut *app, &ctx, &mut frame, screen, i as f64 / 60.0);
        if i == 5 {
            // After drag move step (n=3) and frame 4 log, range must already be B3:E5 while held.
            assert_eq!(
                (app.sel, app.sel_end),
                ((2, 1), (4, 4)),
                "SC_DRAG_SEL must select B3:E5 during drag"
            );
        }
    }
    assert_eq!(
        (app.sel, app.sel_end),
        ((2, 1), (4, 4)),
        "SC_DRAG_SEL must keep B3:E5 selected after pointer release"
    );
}

#[test]
fn m5p3d2_1201_sc_ptr_sets_egui_pointer_hover_and_pressed_state() {
    let env = TestEnv::new("m5p3d2-1201-sc-ptr");
    let ctx = egui::Context::default();
    let mut app = new_probe_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));

    let _ = step_eframe_frame(&mut *app, &ctx, &mut frame, screen, 0.0);
    let c4 = cell_center_rounded(&app, 3, 2);

    // 1) Hover-only SC_PTR sets egui hover_pos without pressing primary button.
    env.sc("SC_PTR", &format!("{:.0},{:.0}", c4.x, c4.y));
    let _ = step_eframe_frame(&mut *app, &ctx, &mut frame, screen, 1.0 / 60.0);
    assert_eq!(ctx.input(|i| i.pointer.hover_pos()), Some(c4));
    assert!(!ctx.input(|i| i.pointer.primary_down()));
    assert_eq!(app.sel, (0, 0));

    // 2) Pressed SC_PTR sets hover_pos + primary_down AND drives grid cell selection.
    env.sc("SC_PTR", &format!("{:.0},{:.0},1", c4.x, c4.y));
    let _ = step_eframe_frame(&mut *app, &ctx, &mut frame, screen, 2.0 / 60.0);
    assert_eq!(ctx.input(|i| i.pointer.hover_pos()), Some(c4));
    assert!(ctx.input(|i| i.pointer.primary_down()));
    assert_eq!(
        app.sel,
        (3, 2),
        "pressed SC_PTR over C4 must drive grid press selection"
    );
}

#[test]
fn m5p3d2_1201_sc_dblclick_enters_inline_cell_editing() {
    let env = TestEnv::new("m5p3d2-1201-sc-dblclick");
    let ctx = egui::Context::default();
    let mut app = new_probe_app(&ctx);
    app.wb.sheets[0].set(
        3,
        2,
        Cell {
            value: Value::text("Quarterly"),
            formula: None,
        },
    );
    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));

    let _ = step_eframe_frame(&mut *app, &ctx, &mut frame, screen, 0.0);
    let c4 = cell_center_rounded(&app, 3, 2);
    assert!(app.editing.is_none());

    env.sc("SC_DBLCLICK", &format!("{:.0},{:.0}", c4.x, c4.y));
    for i in 1..=9 {
        let _ = step_eframe_frame(&mut *app, &ctx, &mut frame, screen, i as f64 / 60.0);
    }

    assert_eq!(app.sel, (3, 2), "SC_DBLCLICK must select target cell C4");
    let ed = app
        .editing
        .as_ref()
        .expect("SC_DBLCLICK must enter inline cell editing on target cell C4");
    assert_eq!(ed.buf, "Quarterly");
}

// ============================================================================
// #1204 (R08-root-sel-step) — SC_SEL_STEP first step, repaint & Done state
// ============================================================================

#[test]
fn m5p3d2_1204_sc_sel_step_applies_non_a1_first_step_schedules_repaint_and_stops_at_done() {
    let env = TestEnv::new("m5p3d2-1204-sel-step-multi");
    env.sc("SC_SEL_STEP", "120:10,8;2,3");
    let ctx = egui::Context::default();
    let mut app = new_probe_app(&ctx);
    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));

    // 1) Frame 1 immediately applies non-A1 step 0 = (10, 8) and schedules repaint for step 1 deadline.
    let out1 = step_eframe_frame(&mut *app, &ctx, &mut frame, screen, 0.0);
    assert_eq!(app.sel, (10, 8), "first non-A1 coordinate must apply immediately");
    assert_eq!(app.sel_end, (10, 8));
    assert!(
        matches!(app.probes.a11y_step, Some(A11yStep::Running { idx: 0, .. })),
        "expected Running at idx=0, got {:?}",
        app.probes.a11y_step
    );
    let delay1 = out1.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
    assert!(
        delay1 <= Duration::from_millis(120),
        "first frame must schedule repaint_after <= 120ms for step 1, got {delay1:?}"
    );

    // 2) Before deadline (50ms elapsed): selection stays on (10, 8) and schedules remaining ~70ms.
    if let Some(A11yStep::Running { t0, .. }) = app.probes.a11y_step.as_mut() {
        *t0 = Instant::now() - Duration::from_millis(50);
    }
    let out2 = step_eframe_frame(&mut *app, &ctx, &mut frame, screen, 0.05);
    assert_eq!(app.sel, (10, 8));
    let delay2 = out2.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
    assert!(
        delay2 <= Duration::from_millis(75),
        "mid-step frame must schedule remaining delay <= 75ms, got {delay2:?}"
    );

    // 3) Past deadline (130ms elapsed): advances to final coordinate (2, 3) and transitions to Done.
    if let Some(A11yStep::Running { t0, .. }) = app.probes.a11y_step.as_mut() {
        *t0 = Instant::now() - Duration::from_millis(130);
    }
    let _ = step_eframe_frame(&mut *app, &ctx, &mut frame, screen, 0.13);
    assert_eq!(app.sel, (2, 3));
    assert_eq!(app.sel_end, (2, 3));
    assert!(
        matches!(app.probes.a11y_step, Some(A11yStep::Done)),
        "after final step, a11y_step must persist in Done state instead of resetting to None"
    );

    // 4) Subsequent idle frames while SC_SEL_STEP is still set must NOT restart from (10, 8).
    app.sel = (5, 5);
    app.sel_end = (5, 5);
    for i in 1..=3 {
        let _ = step_eframe_frame(&mut *app, &ctx, &mut frame, screen, 0.2 + i as f64 * 0.1);
        assert_eq!(
            (app.sel, app.sel_end),
            ((5, 5), (5, 5)),
            "completed SC_SEL_STEP must not restart on frame {i} after Done"
        );
        assert!(matches!(app.probes.a11y_step, Some(A11yStep::Done)));
    }
}

#[test]
fn m5p3d2_1204_sc_sel_step_single_step_and_synthetic_clock_boundaries() {
    // 1) Single-step sequence via full SheetApp frame: applies immediately and enters Done.
    {
        let env = TestEnv::new("m5p3d2-1204-sel-step-single");
        env.sc("SC_SEL_STEP", "120:10,8");
        let ctx = egui::Context::default();
        let mut app = new_probe_app(&ctx);
        let mut frame = eframe::Frame::_new_kittest();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));

        let _ = step_eframe_frame(&mut *app, &ctx, &mut frame, screen, 0.0);
        assert_eq!(app.sel, (10, 8));
        assert_eq!(app.sel_end, (10, 8));
        assert!(matches!(app.probes.a11y_step, Some(A11yStep::Done)));

        app.sel = (1, 2);
        app.sel_end = (1, 2);
        let _ = step_eframe_frame(&mut *app, &ctx, &mut frame, screen, 0.2);
        assert_eq!((app.sel, app.sel_end), ((1, 2), (1, 2)));
        assert!(matches!(app.probes.a11y_step, Some(A11yStep::Done)));
    }

    // 2) Pure synthetic-clock state machine verification of `advance_a11y_step`.
    let base = Instant::now();
    let mut slot = None;
    let mut sel = (0, 0);
    let mut sel_end = (0, 0);
    let mut nav_rect = Some((0, 0, 2, 2));

    let d0 = frame_pipeline::advance_a11y_step(
        &mut slot,
        &mut sel,
        &mut sel_end,
        &mut nav_rect,
        Some("120:10,8;2,3;6,1"),
        base,
    );
    assert_eq!((sel, sel_end, nav_rect), ((10, 8), (10, 8), None));
    assert_eq!(d0, Some(Duration::from_millis(120)));

    // At +40ms: still step 0, requests remaining 80ms.
    let d1 = frame_pipeline::advance_a11y_step(
        &mut slot,
        &mut sel,
        &mut sel_end,
        &mut nav_rect,
        None,
        base + Duration::from_millis(40),
    );
    assert_eq!(sel, (10, 8));
    assert_eq!(d1, Some(Duration::from_millis(80)));

    // At +120ms: advances to step 1 = (2, 3), requests remaining 120ms to step 2.
    let d2 = frame_pipeline::advance_a11y_step(
        &mut slot,
        &mut sel,
        &mut sel_end,
        &mut nav_rect,
        None,
        base + Duration::from_millis(120),
    );
    assert_eq!((sel, sel_end), ((2, 3), (2, 3)));
    assert_eq!(d2, Some(Duration::from_millis(120)));

    // Late jump at +500ms: still lands on final coordinate (6, 1), transitions to Done, returns None.
    let d3 = frame_pipeline::advance_a11y_step(
        &mut slot,
        &mut sel,
        &mut sel_end,
        &mut nav_rect,
        None,
        base + Duration::from_millis(500),
    );
    assert_eq!((sel, sel_end), ((6, 1), (6, 1)));
    assert!(matches!(slot, Some(A11yStep::Done)));
    assert_eq!(d3, None);

    // Idle call after Done with spec still provided: returns None and leaves manual selection untouched.
    sel = (9, 9);
    sel_end = (9, 9);
    let d4 = frame_pipeline::advance_a11y_step(
        &mut slot,
        &mut sel,
        &mut sel_end,
        &mut nav_rect,
        Some("120:10,8;2,3;6,1"),
        base + Duration::from_millis(900),
    );
    assert_eq!((sel, sel_end), ((9, 9), (9, 9)));
    assert!(matches!(slot, Some(A11yStep::Done)));
    assert_eq!(d4, None);
}
