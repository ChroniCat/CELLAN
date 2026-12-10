use super::super::tests::{call, finish_calculations, number, pending_app, run};
use super::*;
use crate::test_env::TestEnv;

fn observation(app: &SheetApp, id: &str) -> JsonValue {
    let turn = app.ai.active_round.as_ref().unwrap();
    let value = turn
        .messages
        .iter()
        .rev()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == id)
        .unwrap();
    serde_json::from_str(value["content"].as_str().unwrap()).unwrap()
}

#[test]
fn python_confirmation_pins_sheet_and_explicit_switch_updates_view() {
    let _env = TestEnv::new("python-pinned-view");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    assert!(sheetcore::sheet_ops::insert_sheet(
        &mut app.wb,
        1,
        sheetcore::model::Sheet::new("Other")
    ));
    app.refresh_ai_baseline();
    run(&mut app, &ctx, "confirm", "wb_set_cell(1, 1, 42)");
    assert!(app.ai.pending_python.is_some());
    assert!(app.switch_sheet_view(1));
    app.answer_ai_confirmation(true, &ctx);
    finish_calculations(&mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(42.0));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Empty);
    assert_eq!(
        observation(&app, "confirm")["active_sheet"],
        app.wb.sheet(0).name
    );
    assert_eq!(app.python_target_sheet(), Some(0));
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    run(
        &mut app,
        &ctx,
        "switch",
        "wb_manage_sheet('switch', 'Other')",
    );
    assert_eq!(app.python_target_sheet(), Some(1));
    assert!(app.switch_sheet_view(0));
    run(&mut app, &ctx, "after", "wb_set_cell(1, 1, 77)");
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(77.0));
    app.stop_ai_generation();
}

#[test]
fn python_warm_reads_detect_source_changes_and_allow_unrelated_edits() {
    let _env = TestEnv::new("python-stale-range");
    let ctx = egui::Context::default();
    for changed in [true, false] {
        let mut app = pending_app(&ctx);
        app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
        app.wb.sheet_mut(0).set(0, 0, number(10.0));
        run(
            &mut app,
            &ctx,
            "read",
            "v=wb_read_range('A1:A1')['values'][0][0]\nv",
        );
        assert_eq!(observation(&app, "read")["ok"], true);
        app.wb
            .sheet_mut(0)
            .set(if changed { 0 } else { 9 }, 0, number(20.0));
        app.doc_gen += 1;
        run(&mut app, &ctx, "write", "wb_set_cell(1, 2, v * 2)");
        if changed {
            assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
            assert!(
                app.ai
                    .messages
                    .last()
                    .unwrap()
                    .error
                    .as_ref()
                    .unwrap()
                    .contains("A1")
            );
            assert!(!app.undo.can_undo());
        } else {
            assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(20.0));
        }
        app.stop_ai_generation();
    }
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    run(
        &mut app,
        &ctx,
        "read",
        "data=wb_read_range(range='used')['values']",
    );
    app.wb.sheet_mut(0).set(8, 4, number(1.0));
    app.doc_gen += 1;
    assert!(
        app.ai_turn_still_valid().is_err(),
        "used must track the first non-empty cell"
    );
    app.stop_ai_generation();
}

#[test]
fn python_failed_retry_and_rejected_commit_restore_variables_and_exports() {
    let env = TestEnv::new("python-retry-exports");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let out = env.path("out");
    app.ai.sandbox_output_dir = Some(out.clone());
    run(&mut app, &ctx, "init", "total=0");
    run(
        &mut app,
        &ctx,
        "fail",
        "total+=100\nwb_set_cell(1,1,total)\nexport_new_xlsx('a.xlsx', {'S': [[1]]})\n1/0",
    );
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    let err = observation(&app, "fail");
    assert_eq!(err["ok"], false);
    assert_eq!(err["session_restored"], true);
    assert_eq!(err["exported_files"][0]["relative_path"], "a.xlsx");
    assert!(!err.to_string().contains(&out.display().to_string()));
    assert!(out.join("a.xlsx").is_file());
    assert_eq!(app.ai.messages.last().unwrap().exported_files.len(), 1);
    app.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection {
        sheet: true,
        ..Default::default()
    });
    run(
        &mut app,
        &ctx,
        "deny",
        "total+=100\nwb_set_cell(1,1,total)\nexport_new_xlsx('b.xlsx', {'S': [[2]]})",
    );
    let denied = observation(&app, "deny");
    assert_eq!(denied["ok"], false);
    assert_eq!(denied["session_restored"], true);
    assert_eq!(denied["exported_files"][0]["relative_path"], "b.xlsx");
    assert!(out.join("b.xlsx").is_file());
    assert_eq!(app.ai.messages.last().unwrap().exported_files.len(), 2);
    assert!(!app.undo.can_undo());
    app.wb.sheets[0].protection = None;
    run(
        &mut app,
        &ctx,
        "retry",
        "total+=100\nwb_set_cell(1,1,total)",
    );
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(100.0));
    app.stop_ai_generation();
    app.undo_last_ai_change();
    assert!(out.join("a.xlsx").is_file() && out.join("b.xlsx").is_file());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
}

#[test]
fn python_snapshot_is_lazy_reused_and_never_recycles_staged_writes() {
    let _env = TestEnv::new("python-snapshot-lazy");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    run(&mut app, &ctx, "pure", "sum([1,2,3])");
    assert!(
        app.ai
            .active_round
            .as_ref()
            .unwrap()
            .python_snapshot
            .is_none()
    );
    run(&mut app, &ctx, "first", "wb_read_range('A1:A1')");
    let ptr = app
        .ai
        .active_round
        .as_ref()
        .unwrap()
        .python_snapshot
        .as_ref()
        .unwrap()
        .wb
        .sheets
        .as_ptr();
    run(&mut app, &ctx, "second", "wb_read_range('A1:A1')");
    assert_eq!(
        ptr,
        app.ai
            .active_round
            .as_ref()
            .unwrap()
            .python_snapshot
            .as_ref()
            .unwrap()
            .wb
            .sheets
            .as_ptr()
    );
    app.wb.sheet_mut(0).set(0, 1, number(99.0));
    app.doc_gen += 1;
    run(
        &mut app,
        &ctx,
        "third",
        "wb_read_range('B1:B1')['values'][0][0]",
    );
    assert_eq!(observation(&app, "third")["value"].as_f64(), Some(99.0));
    run(&mut app, &ctx, "fail", "wb_set_cell(1,2,123)\n1/0");
    assert!(
        app.ai
            .active_round
            .as_ref()
            .unwrap()
            .python_snapshot
            .is_none()
    );
    run(
        &mut app,
        &ctx,
        "check",
        "wb_read_range('B1:B1')['values'][0][0]",
    );
    assert_eq!(observation(&app, "check")["value"].as_f64(), Some(99.0));
    run(&mut app, &ctx, "overwrite", "wb_set_cell(1,2,456)");
    assert_eq!(observation(&app, "overwrite")["session_reset"], true);
    assert!(
        app.ai
            .active_round
            .as_ref()
            .unwrap()
            .sandbox_session
            .is_none()
    );
    app.stop_ai_generation();
}

#[test]
fn python_loop_guard_ignores_timing_but_hashes_nested_business_values() {
    let _env = TestEnv::new("python-loop-fingerprint");
    let ctx = egui::Context::default();
    for same in [true, false] {
        let mut app = pending_app(&ctx);
        let calls = [call("run", "run_python", json!({"code":"v"}))];
        for n in 1..=4 {
            app.ai
                .active_round
                .as_mut()
                .unwrap()
                .guard
                .begin_batch(&calls, 0);
            app.record_ai_observation(
                "run".into(),
                "计时".into(),
                json!({"ok":true, "elapsed_ms":n, "value":{"elapsed_ms":if same {1} else {n}}}),
            );
            assert_eq!(observation(&app, "run")["elapsed_ms"], n);
            let verdict = app.ai.active_round.as_mut().unwrap().guard.finish_batch(0);
            assert_eq!(matches!(verdict, LoopVerdict::Nudge(_)), same && n == 4);
        }
        app.stop_ai_generation();
    }
}

#[test]
fn python_room_waits_for_receipt_before_recording_success() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use std::time::{Duration, Instant};
    let env = TestEnv::new("python-room-receipt");
    let ctx = egui::Context::default();
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    let mut fixture = pending_app(&ctx);
    std::mem::swap(&mut host.ai, &mut fixture.ai);
    host.ai.bound_doc_uid = Some(host.doc_uid);
    let view = host.ai_view_now();
    host.ai.active_round.as_mut().unwrap().view = view;
    host.refresh_ai_baseline();
    host.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let dir = env.path("photos");
    std::fs::create_dir_all(&dir).unwrap();
    image::RgbaImage::from_pixel(2, 2, image::Rgba([5, 10, 25, 255]))
        .save(dir.join("pic.png"))
        .unwrap();
    host.ai.add_sandbox_mount(host.doc_uid, dir);
    let code = "v=wb_read_range('A1:A1')['values'][0][0]\nwb_insert_image(1,2,'/input/pic.png',fit='embed')";
    host.finish_ai_round(
        String::new(),
        None,
        Ok(vec![call(
            "img",
            "run_python",
            json!({"code":code,"summary":"插入图片"}),
        )]),
        &ctx,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while matches!(
        host.ai
            .active_round
            .as_ref()
            .and_then(|t| t.calculation.as_ref()),
        Some(PendingCalculation::PythonSandbox { .. })
    ) {
        assert!(Instant::now() < deadline);
        host.poll_ai(&ctx);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        matches!(
            host.ai
                .active_round
                .as_ref()
                .and_then(|t| t.calculation.as_ref()),
            Some(PendingCalculation::PythonRoom { .. })
        ),
        "{:?}",
        host.ai.messages.last()
    );
    assert!(host.ai.messages.last().unwrap().undo_ids.is_empty());
    assert!(host.ai.messages.last().unwrap().tool_logs.is_empty());
    assert!(
        host.ai
            .active_round
            .as_ref()
            .unwrap()
            .python_reads
            .is_empty()
    );
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.len() == 1 && g.wb.cell_images == h.wb.cell_images
    });
    host.poll_ai(&ctx);
    assert_eq!(observation(&host, "img")["mutated_workbook"], true);
    assert_eq!(
        host.ai.messages.last().unwrap().undo_ids,
        vec![host.undo.top_undo_id().unwrap()]
    );
    assert_eq!(host.ai.active_round.as_ref().unwrap().python_reads.len(), 1);
    host.stop_ai_generation();
    host.undo_last_ai_change();
    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.is_empty() && g.wb.cell_images.is_empty()
    });
    assert!(host.ai.messages.last().unwrap().undo_ids.is_empty());
}

#[test]
fn python_late_exports_and_large_results_keep_original_receipt() {
    let env = TestEnv::new("python-late-exports");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    let (tx, rx) = mpsc::channel();
    app.ai
        .pending_python_exports
        .push(PythonExports { index: 0, rx });
    let entries = vec!["目录/大文件".repeat(20); 5000];
    app.record_ai_observation(
        "large".into(),
        "列表".into(),
        json!({
            "ok":true,"warnings":["目录截断"],"exported_files":[{"relative_path":"a.xlsx"}],
            "value":{"entries":entries,"next_offset":5000,"truncated":true}
        }),
    );
    let obs = observation(&app, "large");
    assert_eq!(obs["warnings"][0], "目录截断");
    assert_eq!(obs["files_exported"], 1);
    assert_eq!(obs["value"]["next_offset"], 5000);
    assert!(obs.to_string().len() <= OBSERVATION_BYTES);
    app.stop_ai_generation();
    app.ai.messages.push(app.ai.messages[0].clone());
    tx.send((
        env.path("out"),
        CreatedOutputFile {
            relative_path: "folder/a.xlsx".into(),
            virtual_path: "/output/folder/a.xlsx".into(),
            bytes_written: 100,
        },
    ))
    .unwrap();
    drop(tx);
    app.poll_ai(&ctx);
    assert_eq!(app.ai.messages[0].exported_files[0].display_name, "a.xlsx");
    assert!(app.ai.messages[1].exported_files.is_empty());
    assert!(app.ai.pending_python_exports.is_empty());
}

#[test]
fn python_snapshot_tracks_live_layout_and_same_script_source_changes() {
    let _env = TestEnv::new("python-freeze-and-read");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    app.wb.sheet_mut(0).set(0, 0, number(10.0));
    run(&mut app, &ctx, "read", "wb_read_range('A1:A1')");
    app.wb.sheet_mut(0).freeze = Some((1, 0));
    let revised = app.take_python_snapshot();
    assert_eq!(revised.sheet(0).freeze, Some((1, 0)));
    let calculated = sheetcore::sync::calc_snapshot_workbook(&app.wb);
    let combined = WorkbookBridge::capture_workbook(&calculated, &app.wb);
    assert_eq!(combined.sheet(0).freeze, Some((1, 0)));
    app.stop_ai_generation();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    app.wb.sheet_mut(0).set(0, 0, number(10.0));
    run(
        &mut app,
        &ctx,
        "both",
        "v=wb_read_range('A1:A1')['values'][0][0]\nwb_set_cell(1,1,v+1)",
    );
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(11.0));
    assert_eq!(observation(&app, "both")["session_reset"], true);
    assert!(
        app.ai
            .active_round
            .as_ref()
            .unwrap()
            .sandbox_session
            .is_none()
    );
    app.stop_ai_generation();
}
