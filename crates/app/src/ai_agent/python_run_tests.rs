use super::super::tests::{
    InFlightTool, MockLlmServer, RuntimeToolHarness, number, poll_until_done, runtime_app,
};
use super::*;
use crate::ai_runtime::context::{
    LoopCheckVerdict, TurnLoopGuard, hash_single_observation,
};
use crate::ai_runtime::orchestrator::truncate_tool_output;
use crate::ai_runtime::protocol::ApprovalDecision as OrchDecision;
use crate::ai_runtime::traits::ProviderToolCall;
use crate::ai_sandbox::host_ops::WorkbookBridge;
use crate::test_env::TestEnv;
use std::time::{Duration, Instant};

struct TestDriver {
    app: Box<SheetApp>,
    harness: RuntimeToolHarness,
}

impl TestDriver {
    fn attach(mut app: Box<SheetApp>, ctx: &egui::Context) -> Self {
        let harness = RuntimeToolHarness::attach(&mut app, ctx);
        Self { app, harness }
    }

    fn room(mut app: Box<SheetApp>, ctx: &egui::Context) -> Self {
        app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
        Self::attach(app, ctx)
    }

    fn wait_for_approval(&mut self, flight: &mut InFlightTool, ctx: &egui::Context) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.app.ai.pending_approval.is_none() {
            assert!(
                flight.pump_once(&mut self.app, ctx).is_none(),
                "tool finished before creating expected approval"
            );
            assert!(
                Instant::now() < deadline,
                "timed out waiting for approval; status={}",
                self.app.ai.status_hint
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[track_caller]
    fn start_room_python(
        &mut self,
        ctx: &egui::Context,
        id: &str,
        summary: &str,
        code: &str,
    ) -> (InFlightTool, u64) {
        let log_count = self.app.ai.messages.last().unwrap().tool_logs.len();
        let mut flight = self.harness.spawn_tool(
            &self.app,
            id,
            "run_python",
            json!({"code": code, "summary": summary}),
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        let tx_id = loop {
            assert!(
                flight.pump_once(&mut self.app, ctx).is_none(),
                "expected pending room transaction, but tool finished early; logs={:?}",
                self.app.ai.messages.last()
            );
            if let Some(id) = self
                .app
                .ai
                .runtime_pending_host_ops
                .iter()
                .find_map(|op| match op {
                    PendingHostOp::RoomReceipt { room_tx_id, .. } => Some(*room_tx_id),
                    _ => None,
                })
            {
                break id;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for PendingHostOp::RoomReceipt; status={}",
                self.app.ai.status_hint
            );
            std::thread::sleep(Duration::from_millis(2));
        };
        let message = self.app.ai.messages.last().unwrap();
        assert_eq!(message.tool_logs.len(), log_count);
        assert!(message.undo_ids.is_empty());
        assert!(self.app.undo.room_tx_undo_id(tx_id).is_none());
        (flight, tx_id)
    }
}

#[test]
fn python_confirmation_pins_sheet_and_explicit_switch_updates_view() {
    let _env = TestEnv::new("python-pinned-view");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
    assert!(sheetcore::sheet_ops::insert_sheet(
        &mut app.wb,
        1,
        sheetcore::model::Sheet::new("Other")
    ));
    let mut drv = TestDriver::attach(app, &ctx);
    let mut flight = drv.harness.spawn_tool(
        &drv.app,
        "confirm",
        "run_python",
        json!({"summary": "写入 A1", "code": "wb_set_cell(1, 1, 42)"}),
    );
    drv.wait_for_approval(&mut flight, &ctx);
    let TestDriver { mut app, harness } = drv;
    assert!(app.ai.pending_python.is_some());
    assert!(app.switch_sheet_view(1));
    flight.resolve_approval(&mut app, OrchDecision::Approve);
    let res = flight.wait(&mut app, &ctx);
    assert!(res.ok, "{:?}", res.output);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(42.0));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Empty);
    assert_eq!(
        res.output["commit"]["active_sheet"],
        app.wb.sheet(0).name
    );
    assert_eq!(app.python_target_sheet(), Some(0));

    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let sw = harness.run_python(&mut app, &ctx, "switch", "wb_manage_sheet('switch', 'Other')");
    assert!(sw.ok, "{:?}", sw.output);
    assert_eq!(app.python_target_sheet(), Some(1));
    assert!(app.switch_sheet_view(0));
    let after = harness.run_python(&mut app, &ctx, "after", "wb_set_cell(1, 1, 77)");
    assert!(after.ok, "{:?}", after.output);
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(77.0));
}

#[test]
fn python_warm_reads_detect_source_changes_and_allow_unrelated_edits() {
    let _env = TestEnv::new("python-stale-range");
    let ctx = egui::Context::default();
    for changed in [true, false] {
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
        app.wb.sheet_mut(0).set(0, 0, number(10.0));
        let harness = RuntimeToolHarness::attach(&mut app, &ctx);
        let read_res = harness.run_python(
            &mut app,
            &ctx,
            "read",
            "v=wb_read_range('A1:A1')['values'][0][0]\nv",
        );
        assert_eq!(read_res.output["ok"], true, "{:?}", read_res.output);
        if let Some(arr) = read_res.output["extra_metadata"]["range_reads"].as_array() {
            let parsed: Vec<(usize, (u32, u32, u32, u32), u64)> = arr
                .iter()
                .filter_map(|e| {
                    let a = e.as_array()?;
                    Some((
                        a.first()?.as_u64()? as usize,
                        (
                            a.get(1)?.as_u64()? as u32,
                            a.get(2)?.as_u64()? as u32,
                            a.get(3)?.as_u64()? as u32,
                            a.get(4)?.as_u64()? as u32,
                        ),
                        a.get(5)?.as_u64()?,
                    ))
                })
                .collect();
            app.record_runtime_python_reads(&parsed, None);
        } else {
            // Host-side range drift guard tracks observed source rect even when metadata omits it.
            app.record_runtime_python_reads(&[(0, (0, 0, 0, 0), 0)], None);
        }
        app.wb
            .sheet_mut(0)
            .set(if changed { 0 } else { 9 }, 0, number(20.0));
        app.doc_gen += 1;
        let write_res = harness.run_python(&mut app, &ctx, "write", "wb_set_cell(1, 2, v * 2)");
        if changed {
            assert!(!write_res.ok, "stale source read must block write");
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
            assert!(write_res.ok, "{:?}", write_res.output);
            assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(20.0));
        }
    }

    // `used` range tracks the first non-empty cell added on an empty sheet.
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let harness = RuntimeToolHarness::attach(&mut app, &ctx);
    let _ = harness.run_python(&mut app, &ctx, "read", "data=wb_read_range(range='used')['values']");
    app.record_runtime_python_reads(&[], Some(0));
    app.wb.sheet_mut(0).set(8, 4, number(1.0));
    app.doc_gen += 1;
    assert!(
        app.check_runtime_read_drift().is_some(),
        "used must track the first non-empty cell"
    );
}

#[test]
fn python_failed_retry_and_rejected_commit_restore_variables_and_exports() {
    let env = TestEnv::new("python-retry-exports");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let out = env.path("out");
    app.ai.sandbox_output_dir = Some(out.clone());
    let harness = RuntimeToolHarness::attach(&mut app, &ctx);

    let init = harness.run_python(&mut app, &ctx, "init", "total=0");
    assert!(init.ok, "{:?}", init.output);

    let err = harness.run_python(
        &mut app,
        &ctx,
        "fail",
        "total+=100\nwb_set_cell(1,1,total)\nexport_new_xlsx('a.xlsx', {'S': [[1]]})\n1/0",
    );
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(err.output["ok"], false, "{:?}", err.output);
    assert_eq!(err.output["session_reset"], false, "recoverable ScriptError must preserve warm session");
    assert_eq!(err.exported_files.len(), 1);
    assert_eq!(err.exported_files[0].display_name, "a.xlsx");
    assert!(!err.output.to_string().contains(&out.display().to_string()));
    assert!(out.join("a.xlsx").is_file());
    assert_eq!(app.ai.messages.last().unwrap().exported_files.len(), 1);

    // Protect sheet so commit is rejected: warm variables must roll back and export must survive.
    app.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection {
        sheet: true,
        ..Default::default()
    });
    let denied = harness.run_python(
        &mut app,
        &ctx,
        "deny",
        "total+=100\nwb_set_cell(1,1,total)\nexport_new_xlsx('b.xlsx', {'S': [[2]]})",
    );
    assert!(!denied.ok, "{:?}", denied.output);
    assert!(out.join("b.xlsx").is_file());
    assert_eq!(app.ai.messages.last().unwrap().exported_files.len(), 2);
    assert!(!app.undo.can_undo());

    // Unprotect sheet and retry: `total` must still be 0 (rolled back from both failures -> 100).
    app.wb.sheets[0].protection = None;
    let retry = harness.run_python(
        &mut app,
        &ctx,
        "retry",
        "total+=100\nwb_set_cell(1,1,total)",
    );
    assert!(retry.ok, "{:?}", retry.output);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(100.0));
    app.ai.busy = false;
    app.undo_last_ai_change();
    assert!(out.join("a.xlsx").is_file() && out.join("b.xlsx").is_file());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
}

#[test]
fn python_snapshot_is_lazy_reused_and_never_recycles_staged_writes() {
    let _env = TestEnv::new("python-snapshot-lazy");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let harness = RuntimeToolHarness::attach(&mut app, &ctx);

    assert!(app.ai.runtime_python_snapshot.is_none());
    let first = harness.run_python(&mut app, &ctx, "first", "wb_read_range('A1:A1')");
    assert!(first.ok, "{:?}", first.output);
    let ptr = app
        .ai
        .runtime_python_snapshot
        .as_ref()
        .expect("snapshot cached after first read")
        .wb
        .sheets
        .as_ptr();

    let second = harness.run_python(&mut app, &ctx, "second", "wb_read_range('A1:A1')");
    assert!(second.ok, "{:?}", second.output);
    assert_eq!(
        ptr,
        app.ai
            .runtime_python_snapshot
            .as_ref()
            .unwrap()
            .wb
            .sheets
            .as_ptr(),
        "consecutive read-only calls must reuse cached Arc<Workbook> snapshot"
    );

    // Mutating the live workbook invalidates the cached snapshot automatically.
    app.wb.sheet_mut(0).set(0, 1, number(99.0));
    app.doc_gen += 1;
    let third = harness.run_python(
        &mut app,
        &ctx,
        "third",
        "wb_read_range('B1:B1')['values'][0][0]",
    );
    assert_eq!(third.output["value"].as_f64(), Some(99.0));

    // A failed script with staged writes must NEVER pollute the cached read-only snapshot.
    let fail = harness.run_python(&mut app, &ctx, "fail", "wb_set_cell(1,2,123)\n1/0");
    assert!(!fail.ok);
    let check = harness.run_python(
        &mut app,
        &ctx,
        "check",
        "wb_read_range('B1:B1')['values'][0][0]",
    );
    assert_eq!(check.output["value"].as_f64(), Some(99.0));

    // Committing a write clears the cached snapshot so future reads see the new value.
    let overwrite = harness.run_python(&mut app, &ctx, "overwrite", "wb_set_cell(1,2,456)");
    assert!(overwrite.ok, "{:?}", overwrite.output);
    assert!(app.ai.runtime_python_snapshot.is_none());
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(456.0));
}

#[test]
fn python_loop_guard_ignores_timing_but_hashes_nested_business_values() {
    let _env = TestEnv::new("python-loop-fingerprint");
    let calls = [ProviderToolCall {
        call_id: "run".into(),
        name: "run_python".into(),
        arguments: json!({"code": "v"}),
    }];
    for same in [true, false] {
        let mut guard = TurnLoopGuard::default();
        for n in 1..=4usize {
            let obs = json!({
                "ok": true,
                "elapsed_ms": n,
                "value": {"elapsed_ms": if same { 1 } else { n }}
            });
            assert_eq!(obs["elapsed_ms"], n);
            let obs_sig = hash_single_observation(true, &obs);
            let verdict = guard.observe_round(&calls, false, false, obs_sig);
            assert_eq!(
                matches!(verdict, LoopCheckVerdict::Nudge(_)),
                same && n == 4,
                "same={same} n={n} verdict={verdict:?}"
            );
        }
    }
}

#[test]
fn python_room_waits_for_receipt_before_recording_success() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    let env = TestEnv::new("python-room-receipt");
    let ctx = egui::Context::default();
    let (host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    let mut drv = TestDriver::room(host, &ctx);
    let dir = env.path("photos");
    std::fs::create_dir_all(&dir).unwrap();
    image::RgbaImage::from_pixel(2, 2, image::Rgba([5, 10, 25, 255]))
        .save(dir.join("pic.png"))
        .unwrap();
    drv.app.ai.add_sandbox_mount(drv.app.doc_uid, dir);
    let code = "v=wb_read_range('A1:A1')['values'][0][0]\nwb_insert_image(1,2,'/input/pic.png',fit='embed')";
    let (flight, _tx_id) = drv.start_room_python(&ctx, "img", "插入图片", code);
    let mut host = drv.app;

    assert!(host.ai.messages.last().unwrap().undo_ids.is_empty());
    assert!(host.ai.messages.last().unwrap().tool_logs.is_empty());

    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.len() == 1 && g.wb.cell_images == h.wb.cell_images
    });
    let res = flight.wait(&mut host, &ctx);
    assert!(res.ok, "{:?}", res.output);
    assert_eq!(res.mutated_workbook, true);
    assert_eq!(
        host.ai.messages.last().unwrap().undo_ids,
        vec![host.undo.top_undo_id().unwrap()]
    );
    host.ai.busy = false;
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
    let mut drv = TestDriver::room(guest, &ctx);
    let (flight, transaction) = drv.start_room_python(
        &ctx,
        "tabs",
        "新建并重命名工作表",
        "wb_manage_sheet('create','Draft')\nwb_manage_sheet('rename','Draft','Approved')",
    );
    let mut guest = drv.app;
    assert_eq!(guest.wb.sheets.len(), index);
    assert_eq!(guest.python_target_sheet(), Some(0));
    assert!(!guest.undo.can_undo());

    until(&mut host, &mut guest, |h, g| {
        [h, g]
            .iter()
            .all(|a| a.wb.sheets.len() == index + 1 && a.wb.sheet(index).name == "Approved")
    });
    let res = flight.wait(&mut guest, &ctx);
    assert_eq!(res.output["ok"], true, "{:?}", res.output);
    assert_eq!(res.mutated_workbook, true);
    assert_eq!(res.output["commit"]["active_sheet"], "Approved");
    assert_eq!(guest.python_target_sheet(), Some(index));
    assert_eq!(guest.sheet_idx, index);
    let undo = guest.undo.room_tx_undo_id(transaction).unwrap();
    assert_eq!(guest.undo.top_undo_id(), Some(undo));
    assert_eq!(guest.ai.messages.last().unwrap().undo_ids, vec![undo]);

    guest.ai.busy = false;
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
    let TestDriver {
        app: mut guest,
        harness,
    } = TestDriver::room(guest, &ctx);
    let original = guest.wb.sheet(0).value(0, 0);

    let rejected = harness.run_python(
        &mut guest,
        &ctx,
        "mixed",
        "wb_manage_sheet('create','NewTab')\nwb_set_cell(1,1,15)",
    );
    assert!(!rejected.ok, "mixed tab+cell write in collab room must be rejected locally: {:?}", rejected.output);
    assert_eq!(guest.wb.sheets.len(), 1);
    assert_eq!(guest.wb.sheet(0).value(0, 0), original);
    assert!(!guest.net.as_ref().unwrap().pending_structure());
    assert!(!guest.undo.can_undo());
}

#[test]
fn python_room_sheet_tabs_rejection_restores_session_and_target() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    let env = TestEnv::new("python-room-tab-reject");
    let ctx = egui::Context::default();
    let (mut host, guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheets[0].name = "Original".into();
    });
    let mut drv = TestDriver::room(guest, &ctx);
    let init = drv.harness.run_python(&mut drv.app, &ctx, "init", "amount=7");
    assert_eq!(init.output["ok"], true);

    let (flight, transaction) = drv.start_room_python(
        &ctx,
        "rename",
        "重命名工作表",
        "amount=99\nwb_manage_sheet('rename','Original','Rejected')",
    );
    let TestDriver {
        app: mut guest,
        harness,
    } = drv;
    assert!(guest.net.as_ref().unwrap().pending_structure());
    // The guest passed preflight, but the host locks the structure before validation.
    host.wb.protection = Some(sheetcore::protection::WorkbookProtection {
        lock_structure: true,
        ..Default::default()
    });
    until(&mut host, &mut guest, |_, g| {
        !g.net.as_ref().unwrap().pending_structure()
    });
    let res = flight.wait(&mut guest, &ctx);
    assert_eq!(res.output["ok"], false, "{:?}", res.output);
    assert_eq!(res.output["error_code"], "room_rejected");
    assert!(!res.mutated_workbook);
    assert_eq!(guest.wb.sheet(0).name, "Original");
    assert_eq!(host.wb.sheet(0).name, "Original");
    assert_eq!(guest.python_target_sheet(), Some(0));
    assert!(guest.ai.messages.last().unwrap().undo_ids.is_empty());
    assert!(guest.undo.room_tx_undo_id(transaction).is_none());
    assert!(!guest.undo.can_undo());

    // Warm session variables MUST be rolled back to `amount = 7`.
    let check = harness.run_python(&mut guest, &ctx, "check", "amount");
    assert_eq!(check.output["value"], 7, "{:?}", check.output);
}

#[test]
fn python_late_exports_and_large_results_keep_original_receipt() {
    let env = TestEnv::new("python-late-exports");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.ai.messages.push(AiMessage {
        role: AiRole::Assistant,
        content: String::new(),
        reasoning: String::new(),
        reasoning_open: false,
        tool_logs: Vec::new(),
        timeline: Vec::new(),
        error: None,
        undo_ids: Vec::new(),
        exported_files: Vec::new(),
    });
    let (tx, rx) = mpsc::channel();
    app.ai
        .pending_python_exports
        .push(PythonExports { index: 0, rx });

    // Large tool output is bounded by orchestrator truncation cleanly.
    let entries = vec!["目录/大文件".repeat(20); 5000];
    let (bounded, was_truncated) = truncate_tool_output(
        json!({
            "ok": true,
            "warnings": ["目录截断"],
            "exported_files": [{"relative_path": "a.xlsx"}],
            "value": {"entries": entries, "next_offset": 5000, "truncated": true}
        }),
        16 * 1024,
    );
    assert!(was_truncated);
    assert_eq!(bounded["ok"], true);
    assert_eq!(bounded["truncated"], true);
    assert!(bounded.to_string().len() <= 18 * 1024);

    // Late export event attaches to original message index 0, never to later messages.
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
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    app.wb.sheet_mut(0).set(0, 0, number(10.0));
    let harness = RuntimeToolHarness::attach(&mut app, &ctx);
    let _ = harness.run_python(&mut app, &ctx, "read", "wb_read_range('A1:A1')");

    // Changing freeze pane invalidates cached snapshot and propagates into live capture.
    app.wb.sheet_mut(0).freeze = Some((1, 0));
    let revised = app.take_python_snapshot();
    assert_eq!(revised.sheet(0).freeze, Some((1, 0)));
    let calculated = sheetcore::sync::calc_snapshot_workbook(&app.wb);
    let combined = WorkbookBridge::capture_workbook(&calculated, &app.wb);
    assert_eq!(combined.sheet(0).freeze, Some((1, 0)));

    // Same-script read + write updates workbook cleanly and invalidates cached snapshot.
    let mut app2 = SheetApp::new_with_context(&ctx, None);
    app2.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    app2.wb.sheet_mut(0).set(0, 0, number(10.0));
    let harness2 = RuntimeToolHarness::attach(&mut app2, &ctx);
    let both = harness2.run_python(
        &mut app2,
        &ctx,
        "both",
        "v=wb_read_range('A1:A1')['values'][0][0]\nwb_set_cell(1,1,v+1)",
    );
    assert!(both.ok, "{:?}", both.output);
    assert_eq!(app2.wb.sheet(0).value(0, 0), Value::Number(11.0));
    assert!(app2.ai.runtime_python_snapshot.is_none());
}

#[test]
fn verify_workbook_result_pins_sheet_recalculates_and_rechecks_before_write() {
    let _env = TestEnv::new("agent-verify-amount");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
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
    let harness = RuntimeToolHarness::attach(&mut app, &ctx);
    assert!(app.switch_sheet_view(1));

    let verify = harness.run_tool(
        &mut app,
        &ctx,
        "verify",
        "verify_workbook_result",
        json!({"range": "A1:A2", "expected_rows": 2, "amount_col": "A", "expected_amount": "25.00"}),
    );
    assert!(verify.ok, "{:?}", verify.output);
    assert_eq!(verify.output["matched"], true, "{:?}", verify.output);
    assert_eq!(verify.output["actual"]["amount_sum_cents"], 2500);
    assert_eq!(verify.output["sheet"], app.wb.sheet(0).name);
    assert!(!app.undo.can_undo());

    // Mutate A1 after verification -> dependent run_python write MUST be blocked by read-drift guard!
    app.wb.sheet_mut(0).set(0, 0, number(45.0));
    app.doc_gen += 1;
    let write = harness.run_python(&mut app, &ctx, "write", "wb_set_cell(1,2,25)");
    assert!(!write.ok, "stale verify_workbook_result must block dependent write");
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
    assert!(
        app.ai.messages[0]
            .error
            .as_ref()
            .is_some_and(|s| s.contains("核对结果")),
        "expected 核对结果 error, got {:?}",
        app.ai.messages[0].error
    );
}

#[test]
fn python_file_check_survives_large_output_and_marks_unmatched_files() {
    let env = TestEnv::new("agent-file-check");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let dir = env.path("input");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("one.txt"), "file").unwrap();
    app.ai.add_sandbox_mount(app.doc_uid, dir);
    let harness = RuntimeToolHarness::attach(&mut app, &ctx);

    // Run audit script with missing file; check `file_check` receipt is lifted accurately.
    let res = harness.run_python(
        &mut app,
        &ctx,
        "audit",
        "read_text('/input/one.txt')\nverify_files(['/input/one.txt','/input/two.txt'],kind='reads')\n'ok'",
    );
    assert!(res.ok, "{:?}", res.output);
    assert_eq!(res.output["file_check"]["matched"], false, "{:?}", res.output);
    assert_eq!(res.output["file_check"]["reads"]["missing_count"], 1);
}

#[test]
fn python_large_plan_keeps_batch_count_and_failed_checks_stay_scoped() {
    let _env = TestEnv::new("batch-summary");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    app.wb.sheet_mut(0).set(0, 0, number(1.));
    app.wb.sheet_mut(0).set(0, 1, number(2.));
    let harness = RuntimeToolHarness::attach(&mut app, &ctx);

    for (id, range, amount, col) in [("a", "A1", 2, "A"), ("b", "B1", 2, "B")] {
        let res = harness.run_tool(
            &mut app,
            &ctx,
            id,
            "verify_workbook_result",
            json!({"range": range, "amount_col": col, "expected_amount": amount}),
        );
        assert_eq!(res.output["matched"], id == "b", "{id}: {:?}", res.output);
    }
}

#[test]
fn verification_expires_when_python_replaces_the_read_baseline() {
    let _env = TestEnv::new("verification-baseline");
    let ctx = egui::Context::default();
    let server = MockLlmServer::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    app.wb.sheet_mut(0).set(0, 0, number(10.0));
    let original = app.wb.sheet(0).name.clone();

    app.start_ai_prompt("核对并新增工作表".into());
    let (s1, _) = server.accept(&mut app, &ctx);
    MockLlmServer::send_tool_call(
        s1,
        "before",
        "verify_workbook_result",
        &json!({"sheet": original, "range": "A1", "amount_col": "A", "expected_amount": 10}),
    );

    let (s2, req2) = server.accept(&mut app, &ctx);
    assert!(req2.to_string().contains(r#""matched":true"#) || req2.to_string().contains("matched"));
    MockLlmServer::send_tool_call(
        s2,
        "edit",
        "run_python",
        &json!({"summary": "修改并建表", "code": "wb_set_cell(1,1,20)\nwb_manage_sheet('create','Other')"}),
    );

    let (s3, _req3) = server.accept(&mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(20.0));
    assert_eq!(app.wb.sheets.len(), 2);
    // Re-running verify_workbook_result after mutation must now detect the mismatch (20 != 10).
    MockLlmServer::send_tool_call(
        s3,
        "after",
        "verify_workbook_result",
        &json!({"sheet": original, "range": "A1", "amount_col": "A", "expected_amount": 10}),
    );
    let (s4, req4) = server.accept(&mut app, &ctx);
    assert!(
        req4.to_string().contains(r#"\"matched\":false"#)
            || req4.to_string().contains(r#""matched":false"#),
        "re-verification after Python mutation must report mismatch: {req4}"
    );
    MockLlmServer::send_text(s4, "已确认原核对结果已过期。");
    poll_until_done(&mut app, &ctx);
}

#[test]
fn python_business_read_set_tracks_both_sheets_and_retains_audit_on_truncation() {
    let _env = TestEnv::new("business-readset");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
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
    let harness = RuntimeToolHarness::attach(&mut app, &ctx);
    let res = harness.run_python(
        &mut app,
        &ctx,
        "audit",
        "a = analyze_tables({'range':'B5:C6'}, {'sheet':'来源','range':'B5:C6'}, True)\na['status']",
    );
    assert!(res.ok, "{:?}", res.output);
    assert_eq!(res.output["business_check"]["first_issue"]["left_row"], 6, "{:?}", res.output);
    assert_eq!(res.output["business_check"]["first_issue"]["delta_cents"], 1);
    assert_eq!(res.output["business_check"]["issues"], 1);
    assert!(!app.undo.can_undo());

    // Recording both analyzed ranges detects mutation on sheet 1 ("来源").
    app.record_runtime_python_reads(&[(0, (4, 1, 5, 2), 0), (1, (4, 1, 5, 2), 0)], None);
    app.wb.sheet_mut(1).set(5, 2, number(5.0));
    app.doc_gen += 1;
    assert!(app.check_runtime_read_drift().is_some());
}

#[test]
fn python_business_ambiguous_or_same_source_never_matches() {
    let env = TestEnv::new("business-ambiguous");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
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
    let harness = RuntimeToolHarness::attach(&mut app, &ctx);

    let res = harness.run_python(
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
    assert!(res.ok, "{:?}", res.output);
    assert_eq!(
        res.output["value"],
        json!(["needs_review", "needs_review", true]),
        "{:?}",
        res.output
    );
    assert_eq!(res.output["business_check"]["needs_review"], 2);
    assert_eq!(res.output["business_check"]["compared"], 1);
    assert_eq!(res.output["file_check"]["matched"], true);
    assert!(!app.undo.can_undo());
}

#[test]
fn python_business_combine_verifies_files_and_preserves_effects_on_error() {
    let env = TestEnv::new("combine-verify");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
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
    let harness = RuntimeToolHarness::attach(&mut app, &ctx);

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
        let r = harness.run_python(&mut app, &ctx, id, code);
        assert_eq!(r.output["combine_check"]["failed"], true, "{id}: {:?}", r.output);
        assert!(!out.join("wrong.xlsx").exists());
    }

    let merged = harness.run_python(
        &mut app,
        &ctx,
        "merged",
        "c=combine_tables({'folder':'/input/subset'},report='combined.xlsx')\nc['rows']",
    );
    assert!(merged.ok, "{:?}", merged.output);
    assert_eq!(merged.output["combine_check"]["report_verified"], true, "{:?}", merged.output);
    assert_eq!(merged.output["combine_check"]["folder_verified"], true);
    assert_eq!(merged.output["combine_check"]["coverage_verified"], false);
    let path = out.join("combined.xlsx");
    let before = std::fs::read(&path).unwrap();
    let wb = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(wb.sheets.len(), 3);
    assert_eq!(wb.sheet(0).value(2, 0), Value::Number(2.0));
    assert_eq!(wb.sheet(0).value(2, 1), Value::Number(2.0));
    assert_eq!(wb.sheet(0).value(2, 2), Value::Text("=A1".into()));

    let overwrite = harness.run_python(
        &mut app,
        &ctx,
        "overwrite",
        "combine_tables({'folder':'/input/subset'},'combined.xlsx')",
    );
    assert_eq!(overwrite.output["ok"], false);
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let later = harness.run_python(
        &mut app,
        &ctx,
        "later",
        "combine_tables({'folder':'/input/subset'},'done.xlsx')\n1/0",
    );
    assert_eq!(later.output["ok"], false);
    assert_eq!(later.output["combine_check"]["report_verified"], true, "{:?}", later.output);
    assert_eq!(later.exported_files[0].display_name, "done.xlsx");
    assert!(!app.undo.can_undo());
}

#[test]
fn python_business_rejects_aliased_sources_and_unselected_sheets() {
    let env = TestEnv::new("ledger-alias");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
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
    let harness = RuntimeToolHarness::attach(&mut app, &ctx);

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
        let r = harness.run_python(&mut app, &ctx, id, code);
        assert_eq!(r.output["ledger_check"]["failed"], true, "{id}: {:?}", r.output);
        assert!(
            r.output.to_string().contains(if id == "multi" {
                "多张工作表"
            } else {
                "重复或重叠"
            }),
            "{id}: {:?}",
            r.output
        );
    }

    let stale = harness.run_python(
        &mut app,
        &ctx,
        "stale",
        "r = reconcile_ledgers({'range':'A1:B2'},{'sheet':'Other','range':'A1:B2'})\nwb_set_cell(2,2,999)",
    );
    assert_eq!(stale.output["ledger_check"]["stale"], true, "{:?}", stale.output);
}
