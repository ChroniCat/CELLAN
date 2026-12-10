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

struct PythonRoom {
    app: SheetApp,
}

impl PythonRoom {
    fn new(mut app: SheetApp, ctx: &egui::Context) -> Self {
        let mut fixture = pending_app(ctx);
        std::mem::swap(&mut app.ai, &mut fixture.ai);
        app.ai.bound_doc_uid = Some(app.doc_uid);
        let view = app.ai_view_now();
        app.ai.active_round.as_mut().unwrap().view = view;
        app.refresh_ai_baseline();
        app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
        Self { app }
    }

    #[track_caller]
    fn start(&mut self, ctx: &egui::Context, id: &str, summary: &str, code: &str) -> u64 {
        use std::time::{Duration, Instant};
        let app = &mut self.app;
        let log_count = app.ai.messages.last().unwrap().tool_logs.len();
        app.finish_ai_round(
            String::new(),
            None,
            Ok(vec![call(
                id,
                "run_python",
                json!({"code":code,"summary":summary}),
            )]),
            ctx,
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while matches!(
            app.ai
                .active_round
                .as_ref()
                .and_then(|t| t.calculation.as_ref()),
            Some(PendingCalculation::Preflight { .. } | PendingCalculation::PythonSandbox { .. })
        ) {
            assert!(Instant::now() < deadline);
            app.poll_ai(ctx);
            std::thread::sleep(Duration::from_millis(2));
        }
        // Keep the host event loop paused while the assistant polls again.
        app.poll_ai(ctx);
        let turn = app.ai.active_round.as_ref().unwrap();
        let Some(PendingCalculation::Room { transaction, .. }) = turn.calculation.as_ref() else {
            panic!(
                "expected a pending room transaction: {:?}",
                app.ai.messages.last()
            );
        };
        assert!(!turn.messages.iter().any(|m| m["tool_call_id"] == id));
        let message = app.ai.messages.last().unwrap();
        assert_eq!(message.tool_logs.len(), log_count);
        assert!(message.undo_ids.is_empty());
        assert!(app.undo.room_tx_undo_id(*transaction).is_none());
        *transaction
    }
}

#[test]
fn python_room_waits_for_receipt_before_recording_success() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    let env = TestEnv::new("python-room-receipt");
    let ctx = egui::Context::default();
    let (host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    let mut client = PythonRoom::new(host, &ctx);
    let dir = env.path("photos");
    std::fs::create_dir_all(&dir).unwrap();
    image::RgbaImage::from_pixel(2, 2, image::Rgba([5, 10, 25, 255]))
        .save(dir.join("pic.png"))
        .unwrap();
    client.app.ai.add_sandbox_mount(client.app.doc_uid, dir);
    let code = "v=wb_read_range('A1:A1')['values'][0][0]\nwb_insert_image(1,2,'/input/pic.png',fit='embed')";
    client.start(&ctx, "img", "插入图片", code);
    let mut host = client.app;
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
fn python_room_sheet_tabs_wait_for_acceptance_and_bind_created_target() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    let env = TestEnv::new("python-room-tab-accept");
    let ctx = egui::Context::default();
    let (mut host, guest) = sort_apps_with_baseline(&env, |_| {});
    let index = guest.wb.sheets.len();
    let mut client = PythonRoom::new(guest, &ctx);
    let transaction = client.start(
        &ctx,
        "tabs",
        "新建并重命名工作表",
        "wb_manage_sheet('create','Draft')\nwb_manage_sheet('rename','Draft','Approved')",
    );
    let mut guest = client.app;
    assert_eq!(guest.wb.sheets.len(), index);
    assert_eq!(guest.python_target_sheet(), Some(0));
    assert!(!guest.undo.can_undo());

    until(&mut host, &mut guest, |h, g| {
        [h, g]
            .iter()
            .all(|a| a.wb.sheets.len() == index + 1 && a.wb.sheet(index).name == "Approved")
    });
    guest.poll_ai(&ctx);
    let result = observation(&guest, "tabs");
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["mutated_workbook"], true);
    assert_eq!(result["created_sheets"], json!(["Draft"]));
    assert_eq!(result["renamed_sheets"], json!([["Draft", "Approved"]]));
    assert_eq!(result["active_sheet"], "Approved");
    assert!(result.get("pending_room_tx").is_none());
    assert_eq!(guest.python_target_sheet(), Some(index));
    assert_eq!(guest.sheet_idx, index);
    let undo = guest.undo.room_tx_undo_id(transaction).unwrap();
    assert_eq!(guest.undo.top_undo_id(), Some(undo));
    assert_eq!(guest.ai.messages.last().unwrap().undo_ids, vec![undo]);
    guest.stop_ai_generation();
    guest.undo_last_ai_change();
    assert_eq!(
        guest.ai.messages.last().unwrap().undo_ids,
        vec![undo],
        "undo is still awaiting host confirmation"
    );
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheets.len() == index && g.wb.sheets.len() == index
    });
    assert!(guest.ai.messages.last().unwrap().undo_ids.is_empty());
    assert!(guest.undo.room_tx_undo_id(transaction).is_none());
}

#[test]
fn python_room_sheet_local_rejection_skips_dependent_write() {
    let env = TestEnv::new("python-room-local-rejection");
    let ctx = egui::Context::default();
    let (_host, guest) = crate::data_reorder::sort_apps_with_baseline(&env, |_| {});
    let mut guest = PythonRoom::new(guest, &ctx).app;
    let original = guest.wb.sheet(0).value(0, 0);
    guest.finish_ai_round(
        String::new(),
        None,
        Ok(vec![
            call(
                "mixed",
                "run_python",
                json!({
                    "summary":"新建并写入",
                    "code":"wb_manage_sheet('create','NewTab')\nwb_set_cell(1,1,15)"
                }),
            ),
            call(
                "later",
                "run_python",
                json!({"summary":"继续写入","code":"wb_set_cell(1,1,99)"}),
            ),
        ]),
        &ctx,
    );
    finish_calculations(&mut guest, &ctx);
    let rejected = observation(&guest, "mixed");
    assert_eq!(rejected["error_code"], "commit_rejected", "{rejected}");
    assert_eq!(observation(&guest, "later")["executed"], false);
    assert_eq!(guest.wb.sheets.len(), 1);
    assert_eq!(guest.wb.sheet(0).value(0, 0), original);
    assert!(!guest.net.as_ref().unwrap().pending_structure());
    assert!(!guest.undo.can_undo());
    guest.stop_ai_generation();
}

#[test]
fn python_room_sheet_tabs_rejection_restores_session_and_target() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    let env = TestEnv::new("python-room-tab-reject");
    let ctx = egui::Context::default();
    let (mut host, guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheets[0].name = "Original".into();
    });
    let mut client = PythonRoom::new(guest, &ctx);
    run(&mut client.app, &ctx, "init", "amount=7");
    assert_eq!(observation(&client.app, "init")["ok"], true);
    let transaction = client.start(
        &ctx,
        "rename",
        "重命名工作表",
        "amount=99\nwb_manage_sheet('rename','Original','Rejected')",
    );
    let mut guest = client.app;
    assert!(guest.net.as_ref().unwrap().pending_structure());
    // The guest passed preflight, but the host locks the structure before validation.
    host.wb.protection = Some(sheetcore::protection::WorkbookProtection {
        lock_structure: true,
        ..Default::default()
    });
    until(&mut host, &mut guest, |_, g| {
        !g.net.as_ref().unwrap().pending_structure()
    });
    guest.poll_ai(&ctx);
    let result = observation(&guest, "rename");
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["error_code"], "room_rejected");
    assert!(result.get("created_sheets").is_none());
    assert!(result.get("renamed_sheets").is_none());
    assert!(result.get("value").is_none());
    assert_eq!(result["mutated_workbook"], false);
    assert_eq!(result["session_restored"], true);
    assert_eq!(guest.wb.sheet(0).name, "Original");
    assert_eq!(host.wb.sheet(0).name, "Original");
    assert_eq!(guest.python_target_sheet(), Some(0));
    assert!(guest.ai.messages.last().unwrap().undo_ids.is_empty());
    assert!(guest.undo.room_tx_undo_id(transaction).is_none());
    assert!(!guest.undo.can_undo());
    if let Some(cancel) = guest.ai.cancel.take() {
        cancel.cancel();
    }
    guest.ai.rx = None;
    run(&mut guest, &ctx, "check", "amount");
    assert_eq!(observation(&guest, "check")["value"], 7);
    guest.stop_ai_generation();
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

#[test]
fn python_batches_resume_after_failure_and_do_not_replay_committed_steps() {
    let _env = TestEnv::new("python-batch-journal");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let batch = |id: &str, index: usize, code: &str| {
        call(
            id,
            "run_python",
            json!({"summary":"处理明细","code":code,"batch_id":"photos","batch_index":index,"batch_count":2}),
        )
    };
    for (id, n, code) in [
        ("gap", 2, "wb_set_cell(1,1,999)"),
        ("first", 1, "v=10\nwb_set_cell(1,1,v)"),
        ("duplicate", 1, "v+=500\nwb_set_cell(1,1,v)"),
        ("failed", 2, "v+=30\nwb_set_cell(2,1,v)\n1/0"),
        ("finished", 2, "v+=10\nwb_set_cell(2,1,v)"),
    ] {
        app.finish_ai_round(String::new(), None, Ok(vec![batch(id, n, code)]), &ctx);
        finish_calculations(&mut app, &ctx);
        if let Some(cancel) = app.ai.cancel.take() {
            cancel.cancel();
        }
        app.ai.rx = None;
        let result = observation(&app, id);
        match id {
            "gap" | "duplicate" => {
                assert_eq!(result["error_code"], "batch_order");
                assert_eq!(result["executed"], false);
                assert_eq!(result["recovery"]["action"], "resume_next_batch");
            }
            "first" => assert_eq!(result["batch"]["next_batch"], 2),
            "failed" => {
                assert_eq!(result["error_code"], "script_error");
                assert_eq!(result["session_restored"], true);
                assert_eq!(result["batch"]["completed"], 1);
                assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty);
            }
            _ => {
                assert!(result["batch"]["next_batch"].is_null());
                assert_eq!(result["batch"]["completed"], 2);
                for key in ["model_wait", "python", "host", "commit", "recalc"] {
                    assert!(result["timing_ms"][key].is_number(), "{key}: {result}");
                }
            }
        }
    }
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(20.0));
    assert_eq!(app.undo.depth(), (2, 0));
    app.finish_ai_round("完成".into(), None, Ok(Vec::new()), &ctx);
    assert_eq!(app.ai.messages[0].content, "完成");
    assert!(
        app.ai.messages[0]
            .tool_logs
            .last()
            .unwrap()
            .contains("模型等待")
    );
}

#[test]
fn python_retry_reports_warm_or_reset_without_replaying_history() {
    let env = TestEnv::new("python-retry-state");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let turn = app.ai.active_round.as_mut().unwrap();
    turn.cfg = app.ai.cfg.clone();
    turn.messages = vec![
        json!({"role":"system","content":"测试"}),
        json!({"role":"user","content":"运行"}),
    ];
    turn.turn_start_idx = 2;
    run(
        &mut app,
        &ctx,
        "init",
        "subtotal=123\nwb_set_cell(1,1,subtotal)",
    );
    for warm in [true, false] {
        app.fail_ai_round("网络中断".into(), true);
        if !warm {
            let dir = env.path("new_input");
            std::fs::create_dir_all(&dir).unwrap();
            app.ai.add_sandbox_mount(app.doc_uid, dir);
        }
        app.retry_failed_ai_round();
        assert!(app.ai.busy, "{}", app.ai.status_hint);
        if let Some(cancel) = app.ai.cancel.take() {
            cancel.cancel();
        }
        app.ai.rx = None;
        let turn = app.ai.active_round.as_ref().unwrap();
        assert_eq!(turn.sandbox_session.is_some(), warm);
        let snapshot = turn.completion_messages(warm);
        let state = snapshot[0]["content"].as_str().unwrap();
        assert!(state.contains(if warm {
            r#""python_session":"warm""#
        } else {
            r#""python_session":"reset""#
        }));
        assert!(state.contains(r#""tool":"run_python""#));
        if !warm {
            assert!(state.contains("附件已变化"));
            assert!(state.contains("/input"));
            assert!(!state.contains("new_input"));
        }
        assert_eq!(turn.messages[0]["content"], "测试");
        assert_eq!(app.undo.depth(), (1, 0));
        if warm {
            run(&mut app, &ctx, "check", "subtotal");
            assert_eq!(observation(&app, "check")["value"], 123);
        }
    }
    app.stop_ai_generation();
}

#[test]
fn python_unfinished_batches_survive_compaction_and_prompt_only_once() {
    let _env = TestEnv::new("python-pending-steps");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    app.finish_ai_round(String::new(), None, Ok(vec![call("first","run_python",
        json!({"code":"total=1","summary":"第一批","batch_id":"demo","batch_index":1,"batch_count":3}))]),&ctx);
    finish_calculations(&mut app, &ctx);
    if let Some(cancel) = app.ai.cancel.take() {
        cancel.cancel();
    }
    app.ai.rx = None;
    let turn = app.ai.active_round.as_mut().unwrap();
    turn.messages = vec![
        json!({"role":"system","content":"测试"}),
        json!({"role":"user","content":"开始"}),
    ];
    turn.turn_start_idx = 2;
    assert!(
        turn.completion_messages(true)[0]["content"]
            .as_str()
            .unwrap()
            .contains(r#""next_batch":2"#)
    );
    app.finish_ai_round("完成".into(), None, Ok(vec![]), &ctx);
    assert!(app.ai.active_round.is_some());
    if let Some(cancel) = app.ai.cancel.take() {
        cancel.cancel();
    }
    app.ai.rx = None;
    app.finish_ai_round("无法继续".into(), None, Ok(vec![]), &ctx);
    assert!(app.ai.active_round.is_none());
    assert!(app.ai.messages[0].content.contains("尚未全部完成"));
    assert!(app.ai.status_hint.contains("待核对"));
}

#[test]
fn verify_workbook_result_pins_sheet_recalculates_and_rechecks_before_write() {
    let _env = TestEnv::new("agent-verify-amount");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    app.wb.sheet_mut(0).set(0, 0, number(12.0));
    app.wb.sheet_mut(0).set(
        1,
        0,
        Cell {
            formula: Some("=A1+1".into()),
            value: Value::Number(999.),
        },
    );
    app.wb.calc_manual = true;
    app.wb.calc_pending = true;
    assert!(sheetcore::sheet_ops::insert_sheet(
        &mut app.wb,
        1,
        sheetcore::model::Sheet::new("Other")
    ));
    app.refresh_ai_baseline();
    assert!(app.switch_sheet_view(1));
    let args =
        json!({"range":"A1:A2","expected_rows":2,"amount_col":"A","expected_amount":"25.00"});
    app.finish_ai_round(
        String::new(),
        None,
        Ok(vec![call("verify", "verify_workbook_result", args)]),
        &ctx,
    );
    finish_calculations(&mut app, &ctx);
    let report = observation(&app, "verify");
    assert_eq!(report["matched"], true, "{report}");
    assert_eq!(report["actual"]["amount_sum_cents"], 2500);
    assert_eq!(report["sheet"], app.wb.sheet(0).name);
    assert!(!app.undo.can_undo());
    if let Some(cancel) = app.ai.cancel.take() {
        cancel.cancel();
    }
    app.ai.rx = None;
    app.wb.sheet_mut(0).set(0, 0, number(45.0));
    app.doc_gen += 1;
    app.finish_ai_round(
        String::new(),
        None,
        Ok(vec![call(
            "write",
            "run_python",
            json!({"code":"wb_set_cell(1,2,25)","summary":"写入合计"}),
        )]),
        &ctx,
    );
    finish_calculations(&mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
    assert!(
        app.ai.messages[0]
            .error
            .as_ref()
            .is_some_and(|s| s.contains("核对结果"))
    );
}

#[test]
fn python_file_check_survives_large_output_and_marks_unmatched_files() {
    let env = TestEnv::new("agent-file-check");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let dir = env.path("input");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("one.txt"), "file").unwrap();
    app.ai.add_sandbox_mount(app.doc_uid, dir);
    run(
        &mut app,
        &ctx,
        "audit",
        "read_text('/input/one.txt')\nverify_files(['/input/one.txt','/input/two.txt'],kind='reads')\n'x'*30000",
    );
    let report = observation(&app, "audit");
    assert_eq!(report["truncated"], true, "{report}");
    assert_eq!(report["file_check"]["matched"], false);
    assert_eq!(report["file_check"]["reads"]["missing_count"], 1);
    app.finish_ai_round("完成".into(), None, Ok(vec![]), &ctx);
    assert!(app.ai.messages[0].content.contains("文件核对"));
}

#[test]
fn python_batch_ledger_distinguishes_empty_retry_partial_success_and_changed_inputs() {
    let env = TestEnv::new("batch-file-check");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    assert!(sheetcore::sheet_ops::insert_sheet(
        &mut app.wb,
        1,
        sheetcore::model::Sheet::new("Other")
    ));
    app.refresh_ai_baseline();
    let src = env.path("one");
    std::fs::create_dir_all(&src).unwrap();
    app.ai.add_sandbox_mount(app.doc_uid, src);
    for (id, index, code) in [
        (
            "empty",
            1,
            "pending=123\nwb_manage_sheet('switch','Other')\nverify_files(['/input/a.png'])",
        ),
        (
            "partial",
            1,
            "wb_set_cell(1,1,10)\nverify_files(['/input/a.png'])",
        ),
        ("replay", 1, "wb_set_cell(1,1,20)"),
        ("changed", 2, "wb_set_cell(2,1,30)"),
        ("blocked", 2, "wb_set_cell(2,1,40)"),
    ] {
        if id == "changed" {
            let other = env.path("two");
            std::fs::create_dir_all(&other).unwrap();
            app.ai.add_sandbox_mount(app.doc_uid, other);
        }
        let args = json!({"summary":"插图","code":code,"batch_id":"photos","batch_index":index,"batch_count":2});
        app.finish_ai_round(
            String::new(),
            None,
            Ok(vec![call(id, "run_python", args)]),
            &ctx,
        );
        finish_calculations(&mut app, &ctx);
        if let Some(cancel) = app.ai.cancel.take() {
            cancel.cancel();
        }
        app.ai.rx = None;
        let obs = observation(&app, id);
        match id {
            "empty" => {
                assert_eq!(app.sheet_idx, 0);
                assert_eq!(obs["error_code"], "file_mismatch", "{obs}");
                assert_eq!(obs["session_restored"], true);
                assert_eq!(obs["batch"]["next_batch"], 1);
            }
            "partial" => {
                assert_eq!(obs["batch"]["next_batch"], 2);
                assert_eq!(obs["recovery"]["replay_entire_batch"], false);
                assert!(classify_tool_log(app.ai.messages[0].tool_logs.last().unwrap()).1);
            }
            "replay" => assert_eq!(obs["error_code"], "batch_order"),
            _ => {
                assert_eq!(obs["error_code"], "source_changed");
                assert_eq!(obs["recovery"]["action"], "recheck_inputs_before_resuming");
            }
        }
    }
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty);
    assert_eq!(app.undo.depth(), (1, 0));
    app.finish_ai_round("核对附件".into(), None, Ok(vec![]), &ctx);
    assert!(app.ai.active_round.is_none());
    assert!(app.ai.messages[0].content.contains("原批组已暂停"));
}

#[test]
fn python_large_plan_keeps_batch_count_and_failed_checks_stay_scoped() {
    let _env = TestEnv::new("batch-summary");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.record_ai_observation(
        "plan".into(),
        "计划".into(),
        json!({"ok":true,"value":{
            "batches":vec![json!({"start":1,"end":99});1500],"batch_count":1500,"estimated":true
        }}),
    );
    assert_eq!(observation(&app, "plan")["value"]["batch_count"], 1500);
    app.wb.sheet_mut(0).set(0, 0, number(1.));
    app.wb.sheet_mut(0).set(0, 1, number(2.));
    for (id, range, amount, col) in [("a", "A1", 2, "A"), ("b", "B1", 2, "B")] {
        let args = json!({"range":range,"amount_col":col,"expected_amount":amount});
        app.finish_ai_round(
            String::new(),
            None,
            Ok(vec![call(id, "verify_workbook_result", args)]),
            &ctx,
        );
        finish_calculations(&mut app, &ctx);
        if let Some(cancel) = app.ai.cancel.take() {
            cancel.cancel();
        }
        app.ai.rx = None;
        assert_eq!(observation(&app, id)["matched"], id == "b");
    }
    app.finish_ai_round("已核对".into(), None, Ok(vec![]), &ctx);
    assert!(app.ai.messages[0].content.contains("未解决的差异"));
}

#[test]
fn verification_expires_when_python_replaces_the_read_baseline() {
    let _env = TestEnv::new("verification-baseline");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    app.wb.sheet_mut(0).set(0, 0, number(10.0));
    let original = app.wb.sheet(0).name.clone();
    let args = json!({"sheet":original,"range":"A1","amount_col":"A","expected_amount":10});
    app.finish_ai_round(
        String::new(),
        None,
        Ok(vec![call("before", "verify_workbook_result", args)]),
        &ctx,
    );
    finish_calculations(&mut app, &ctx);
    if let Some(cancel) = app.ai.cancel.take() {
        cancel.cancel();
    }
    app.ai.rx = None;
    assert_eq!(observation(&app, "before")["matched"], true);
    run(
        &mut app,
        &ctx,
        "edit",
        "wb_set_cell(1,1,20)\nwb_manage_sheet('create','Other')",
    );
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(20.0));
    assert_eq!(app.wb.sheets.len(), 2);
    app.finish_ai_round("汇总完成".into(), None, Ok(vec![]), &ctx);
    assert!(app.ai.messages[0].content.contains("结果需复核"));
}

#[test]
fn python_business_read_set_tracks_both_sheets_and_retains_audit_on_truncation() {
    let _env = TestEnv::new("business-readset");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    assert!(sheetcore::sheet_ops::insert_sheet(
        &mut app.wb,
        1,
        sheetcore::model::Sheet::new("来源")
    ));
    for si in 0..2 {
        for (r, c, s) in [
            (4, 1, "编号"),
            (4, 2, "金额"),
            (5, 1, "01"),
            (5, 2, if si == 0 { "100.01" } else { "100" }),
        ] {
            app.wb.sheet_mut(si).set(
                r,
                c,
                sheetcore::model::Cell {
                    value: sheetcore::Value::Text(s.into()),
                    formula: None,
                },
            );
        }
    }
    app.refresh_ai_baseline();
    run(
        &mut app,
        &ctx,
        "audit",
        "a = analyze_tables({'range':'B5:C6'}, {'sheet':'来源','range':'B5:C6'}, True)\n'x' * 30000",
    );
    let result = observation(&app, "audit");
    assert_eq!(result["truncated"], true, "{result}");
    assert_eq!(result["business_check"]["first_issue"]["left_row"], 6);
    assert_eq!(result["business_check"]["first_issue"]["delta_cents"], 1);
    assert_eq!(result["business_check"]["issues"], 1);
    assert!(app.ai.active_round.as_ref().unwrap().python_reads.len() >= 2);
    assert!(!app.undo.can_undo());
    app.wb.sheet_mut(1).set(5, 2, number(5.0));
    app.doc_gen += 1;
    assert!(
        app.ai_turn_conflict(app.ai.active_round.as_ref().unwrap())
            .is_some()
    );
}

#[test]
fn python_business_ambiguous_or_same_source_never_matches() {
    let env = TestEnv::new("business-ambiguous");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let root = env.path("source");
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("a.csv");
    std::fs::write(&path, "\u{feff}编号,金额\n01,12.01\n").unwrap();
    std::fs::write(
        root.join("b.csv"),
        "\u{feff}编号,金额,金额\n01,12.01,15.00\n",
    )
    .unwrap();
    app.ai.add_sandbox_mount(app.doc_uid, root);
    app.ai.add_sandbox_mount(app.doc_uid, path);
    run(
        &mut app,
        &ctx,
        "compare",
        r#"
a = {'path':'/input/a.csv'}
b = {'path':'/input/b.csv'}
alias = analyze_tables(a, {'path':'/files/a.csv'}, True)
ambiguous = analyze_tables(a, b, True)
a['key_col'], a['amount_col'] = 1, 2
b['key_col'], b['amount_col'], b['header_row'] = 'A', 'B', 1
explicit = analyze_tables(a,b,True)
verify_files(['/input/a.csv','/input/b.csv','/files/a.csv'], kind='reads')
[alias['status'], ambiguous['status'], explicit['matched']]
"#,
    );
    let result = observation(&app, "compare");
    assert_eq!(
        result["value"],
        json!(["needs_review", "needs_review", true]),
        "{result}"
    );
    assert_eq!(result["business_check"]["needs_review"], 2);
    assert_eq!(result["business_check"]["compared"], 1);
    assert_eq!(result["file_check"]["matched"], true);
    assert!(!app.undo.can_undo());
}

#[test]
fn python_business_combine_verifies_files_and_preserves_effects_on_error() {
    let env = TestEnv::new("combine-verify");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let root = env.path("records");
    let out = env.path("reports");
    std::fs::create_dir_all(root.join("subset")).unwrap();
    for (name, data) in [
        ("subset/a.csv", "订单编号,金额\n001,1.25\n"),
        ("subset/b.csv", "金额,订单号\n1.50,=A1\n"),
        ("excluded.csv", "编号,交付日\n003,明天\n"),
    ] {
        std::fs::write(root.join(name), format!("\u{feff}{data}")).unwrap();
    }
    app.ai.add_sandbox_mount(app.doc_uid, root);
    app.ai.sandbox_output_dir = Some(out.clone());
    for (id, code) in [
        (
            "miss",
            "combine_tables({'folder':'/input/subset'},'wrong.xlsx',verify_all=True)",
        ),
        ("wrong", "combine_tables({'folder':'/input'},'wrong.xlsx')"),
        (
            "repeat",
            "combine_tables([{'folder':'/input/subset'},{'path':'/input/subset/a.csv'}],'wrong.xlsx')",
        ),
    ] {
        run(&mut app, &ctx, id, code);
        let r = observation(&app, id);
        assert_eq!(r["combine_check"]["failed"], true, "{r}");
        assert!(!out.join("wrong.xlsx").exists());
    }
    run(
        &mut app,
        &ctx,
        "merged",
        "c=combine_tables({'folder':'/input/subset'},report='combined.xlsx')\n'x' * 30000",
    );
    let r = observation(&app, "merged");
    assert_eq!(r["truncated"], true, "{r}");
    assert_eq!(r["combine_check"]["report_verified"], true, "{r}");
    assert_eq!(r["combine_check"]["folder_verified"], true);
    assert_eq!(r["combine_check"]["coverage_verified"], false);
    let path = out.join("combined.xlsx");
    let before = std::fs::read(&path).unwrap();
    let wb = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(wb.sheets.len(), 3);
    assert_eq!(wb.sheet(0).value(2, 0), Value::Number(2.0));
    assert_eq!(wb.sheet(0).value(2, 1), Value::Number(2.0));
    assert_eq!(wb.sheet(0).value(2, 2), Value::Text("=A1".into()));
    run(
        &mut app,
        &ctx,
        "overwrite",
        "combine_tables({'folder':'/input/subset'},'combined.xlsx')",
    );
    assert_eq!(observation(&app, "overwrite")["ok"], false);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    run(
        &mut app,
        &ctx,
        "later",
        "combine_tables({'folder':'/input/subset'},'done.xlsx')\n1/0",
    );
    let r = observation(&app, "later");
    assert_eq!(r["ok"], false);
    assert_eq!(r["combine_check"]["report_verified"], true, "{r}");
    assert_eq!(r["exported_files"][0]["relative_path"], "done.xlsx");
    assert!(!app.undo.can_undo());
}

#[test]
fn python_business_rejects_aliased_sources_and_unselected_sheets() {
    let env = TestEnv::new("ledger-alias");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let root = env.path("records");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.csv"), "\u{feff}订单号,金额\n001,10\n").unwrap();
    std::fs::hard_link(root.join("a.csv"), root.join("alias.csv")).unwrap();
    assert!(sheetcore::sheet_ops::insert_sheet(
        &mut app.wb,
        1,
        sheetcore::model::Sheet::new("Other")
    ));
    for si in 0..2 {
        for (r, c, v) in [
            (0, 0, "订单号"),
            (0, 1, "金额"),
            (1, 0, "001"),
            (1, 1, "10"),
        ] {
            app.wb.sheet_mut(si).set(
                r,
                c,
                sheetcore::model::Cell {
                    value: Value::Text(v.into()),
                    formula: None,
                },
            );
        }
    }
    let file = root.join("current.xlsx");
    sheetcore::xlsx::save_atomic(&file, &app.wb).unwrap();
    app.wb.path = Some(file);
    app.ai.add_sandbox_mount(app.doc_uid, root);
    app.refresh_ai_baseline();
    for (id, code) in [
        (
            "alias",
            "reconcile_ledgers({'path':'/input/a.csv'},{'path':'/input/alias.csv'})",
        ),
        (
            "multi",
            "reconcile_ledgers({'path':'/input/current.xlsx'},{'path':'/input/a.csv'})",
        ),
        (
            "self",
            "reconcile_ledgers({'sheet':'Other','range':'A1:B2'},{'path':'/input/current.xlsx','sheet':'Other'})",
        ),
    ] {
        run(&mut app, &ctx, id, code);
        let r = observation(&app, id);
        assert_eq!(r["ledger_check"]["failed"], true, "{id}: {r}");
        assert!(
            r.to_string().contains(if id == "multi" {
                "多张工作表"
            } else {
                "重复或重叠"
            }),
            "{r}"
        );
    }
    run(
        &mut app,
        &ctx,
        "stale",
        "r = reconcile_ledgers({'range':'A1:B2'},{'sheet':'Other','range':'A1:B2'})\nwb_set_cell(2,2,999)",
    );
    let r = observation(&app, "stale");
    assert_eq!(r["ledger_check"]["stale"], true, "{r}");
}

#[test]
fn python_business_failed_delivery_is_not_replayed_with_rewritten_arguments() {
    let env = TestEnv::new("replay-biz");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let dir = env.path("files");
    let out = env.path("out");
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["a", "b"] {
        std::fs::write(
            dir.join(format!("{name}.csv")),
            format!("\u{feff}订单号,金额\n{name},10\n"),
        )
        .unwrap();
    }
    app.ai.add_sandbox_mount(app.doc_uid, dir);
    app.ai.sandbox_output_dir = Some(out.clone());
    run(
        &mut app,
        &ctx,
        "post",
        "combine_tables({'folder':'/input'},report='done.xlsx')\n1/0",
    );
    let r = observation(&app, "post");
    assert_eq!(r["ok"], false);
    assert_eq!(
        r["recovery"]["action"], "inspect_and_repair_missing_only",
        "{r}"
    );
    run(
        &mut app,
        &ctx,
        "retry",
        "combine_tables([{'path':'/input/a.csv'},{'path':'/input/b.csv'}],report='second.xlsx')",
    );
    let r = observation(&app, "retry");
    assert_eq!(r["ok"], false, "{r}");
    assert_eq!(r["combine_check"]["repair"], "keep_delivery");
    assert!(out.join("done.xlsx").exists() && !out.join("second.xlsx").exists());
    run(
        &mut app,
        &ctx,
        "read",
        "combine_tables({'folder':'/input'})",
    );
    assert_eq!(observation(&app, "read")["ok"], true);

    // A second, independent report succeeds. A later preflight fails without
    // a PythonReport, and must still protect this delivery against renaming.
    let exec = &mut app.ai.active_round.as_mut().unwrap().execution;
    exec.business_plan = business::plan::Plan::from_prompt("合并文件夹并导出");
    run(
        &mut app,
        &ctx,
        "one",
        "combine_tables([{'path':'/input/b.csv'},{'path':'/input/a.csv'}],report='one.xlsx')",
    );
    assert_eq!(observation(&app, "one")["ok"], true);
    run(&mut app, &ctx, "invalid", "if :");
    assert_eq!(observation(&app, "invalid")["ok"], false);
    run(
        &mut app,
        &ctx,
        "again",
        "combine_tables([{'path':'/input/b.csv'},{'path':'/input/a.csv'}],report='again.xlsx')",
    );
    assert_eq!(
        observation(&app, "again")["combine_check"]["repair"],
        "keep_delivery"
    );
    assert!(out.join("one.xlsx").exists() && !out.join("again.xlsx").exists());
}
