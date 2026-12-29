//! Production session + loopback HTTP + actual SheetApp host. Never auto-answer
//! approvals in these tests. A prompt and a committed write are distinct outcomes.
use super::tests::{MockLlmServer as Llm, number, poll_until_done, runtime_app};
use super::*;
use crate::ai_runtime::WireApi;
use crate::test_env::TestEnv;
use std::time::{Duration, Instant};

#[cfg(test)]
mod fixtures {
    use super::*;

    pub(super) fn run_to(
        app: &mut SheetApp,
        ctx: &egui::Context,
        check: impl Fn(&SheetApp) -> bool,
    ) {
        let start = Instant::now();
        loop {
            app.poll_ai(ctx);
            if check(app) {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(12),
                "timeout {}",
                app.ai.status_hint
            );
            std::thread::sleep(Duration::from_millis(3));
        }
    }
    pub(super) fn edits(n: u32) -> JsonValue {
        JsonValue::Array(
            (1..=n)
                .map(|r| json!({"cell":format!("A{r}"),"value":77}))
                .collect(),
        )
    }
    pub(super) fn typed(app: &mut SheetApp, col: u32, val: &str) {
        app.sel = (0, col);
        app.sel_end = app.sel;
        app.begin_edit(Some(val.to_owned()));
        assert!(app.commit_edit(None));
    }
    pub(super) fn done(server: &Llm, app: &mut SheetApp, ctx: &egui::Context) {
        let (s, _) = server.accept(app, ctx);
        Llm::send_text(s, "完成");
        poll_until_done(app, ctx);
    }
    pub(super) fn start(
        server: &Llm,
        app: &mut SheetApp,
        ctx: &egui::Context,
        name: &str,
        args: JsonValue,
    ) {
        app.start_ai_prompt("修改表格".into());
        let (s, _) = server.accept(app, ctx);
        Llm::send_tool_call(s, "edit", name, &args);
    }
    pub(super) fn wait_for_approval(app: &mut SheetApp, ctx: &egui::Context, overwrites: usize) {
        run_to(app, ctx, |a| a.ai.pending_approval.is_some() || !a.ai.busy);
        let req = app.ai.pending_approval.as_ref().expect("missing approval");
        assert_eq!(
            req.preview.as_ref().unwrap().overwritten_non_blank_cells,
            overwrites
        );
    }
    // Hold exactly one queued production RPC between frames. No changes to the request or handler.
    pub(super) fn pause_at_commit(
        app: &mut SheetApp,
        ctx: &egui::Context,
    ) -> (CancelToken, mpsc::Receiver<HostRpcRequest>) {
        for _ in 0..20 {
            let orig = app.ai.runtime_rpc_rx.take().unwrap();
            let req = orig.recv_timeout(Duration::from_secs(5)).expect("RPC");
            let (tx, rx) = mpsc::channel();
            let token = if let HostRpcOp::CommitPatch { cancel, patch, .. } = &req.op {
                assert!(patch.expected_revision.is_some());
                Some(cancel.clone())
            } else if let HostRpcOp::CommitStagedSandboxPatch {
                cancel,
                expected_revision,
                ..
            } = &req.op
            {
                assert!(expected_revision.is_some());
                Some(cancel.clone())
            } else {
                None
            };
            tx.send(req).unwrap();
            app.ai.runtime_rpc_rx = Some(rx);
            if let Some(tok) = token {
                return (tok, orig);
            }
            app.drain_ai_host_rpc(ctx);
            app.ai.runtime_rpc_rx = Some(orig);
        }
        panic!("no commit")
    }
}

use fixtures::*;

#[test]
fn switch_then_write_binds_preview_commit_undo_and_overwrite_threshold() {
    let env = TestEnv::new("switch_then_write");
    for (n, explicit) in [(49, false), (50, false), (51, false), (50, true)] {
        let ctx = egui::Context::default();
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        app.add_sheet();
        app.sheet_idx = 0;
        let second = app.wb.sheet(1).name.clone();
        for r in 0..n {
            app.wb.sheet_mut(1).set(r, 0, number(16.));
        }
        let mut write = json!({"op":"set_cells","edits":edits(n)});
        if explicit {
            write["sheet"] = json!(second)
        }
        app.ai.cfg.execution_mode = AiExecutionMode::Auto;
        let checkpoint = app.undo.checkpoint();
        start(
            &server,
            &mut app,
            &ctx,
            "apply_workbook_patch",
            json!({"summary":"不含目标信息的摘要","ops":[{"op":"manage_sheet","action":"switch","name":second},write]}),
        );
        if n >= 50 {
            wait_for_approval(&mut app, &ctx, n as usize);
            let req = app.ai.pending_approval.as_ref().unwrap();
            assert!(req.summary.contains(&second));
            assert!(
                req.preview
                    .as_ref()
                    .unwrap()
                    .sheet_previews
                    .iter()
                    .any(|sh| sh.sheet_idx == 1
                        && sh.cells.iter().any(|cell| cell.row == 0 && cell.col == 0))
            );
            assert!(app.undo.ids_since(checkpoint).is_empty());
            assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(16.));
            app.answer_ai_confirmation(true, &ctx);
        }
        done(&server, &mut app, &ctx);
        assert!((0..n).all(|r| app.wb.sheet(0).value(r, 0) == Value::Empty
            && app.wb.sheet(1).value(r, 0) == Value::Number(77.)));
        let path = env.path(&format!("verified-{n}-{explicit}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let loaded = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(loaded.sheet(1).value(n - 1, 0), Value::Number(77.));
        app.undo_last_ai_change();
        assert!((0..n).all(|r| app.wb.sheet(1).value(r, 0) == Value::Number(16.)));
    }
}

#[test]
fn remembered_single_write_never_authorizes_bulk_overwrite() {
    let _env = TestEnv::new("remember_then_bulk");
    let ctx = egui::Context::default();
    let server = Llm::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
    for r in 0..50 {
        app.wb.sheet_mut(0).set(r, 0, number(16.));
    }
    start(
        &server,
        &mut app,
        &ctx,
        "set_cells",
        json!({"edits":edits(1)}),
    );
    wait_for_approval(&mut app, &ctx, 1);
    let rule = app
        .ai
        .pending_approval
        .as_ref()
        .unwrap()
        .suggested_session_rule
        .clone()
        .unwrap();
    app.resolve_ai_approval(ApprovalDecision::ApproveForSession { rule }, &ctx);
    done(&server, &mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(77.));
    app.set_ai_execution_mode_with_persist(AiExecutionMode::Auto, false, &ctx);
    start(
        &server,
        &mut app,
        &ctx,
        "set_cells",
        json!({"edits":edits(50)}),
    );
    wait_for_approval(&mut app, &ctx, 50);
    assert_eq!(app.wb.sheet(0).value(49, 0), Value::Number(16.));
    app.answer_ai_confirmation(false, &ctx);
    done(&server, &mut app, &ctx);
    assert!(app.ai.messages.last().unwrap().undo_ids.is_empty());
}

#[test]
fn tightening_mode_while_waiting_applies_to_current_turn() {
    let _env = TestEnv::new("manual_while_waiting");
    let ctx = egui::Context::default();
    let server = Llm::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    app.wb.sheet_mut(0).set(0, 0, number(16.));
    app.ai.cfg.execution_mode = AiExecutionMode::Auto;
    app.start_ai_prompt("填写 A1".into());
    let (s, _) = server.accept(&mut app, &ctx);
    app.set_ai_execution_mode(AiExecutionMode::Confirm, &ctx);
    Llm::send_tool_call(s, "edit", "set_cells", &json!({"edits":edits(1)}));
    wait_for_approval(&mut app, &ctx, 1);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(16.));
    app.answer_ai_confirmation(false, &ctx);
    done(&server, &mut app, &ctx);
    assert!(!app.undo.can_undo());
}

#[test]
fn conflicting_coordinates_reject_entire_patch_without_approval() {
    let _env = TestEnv::new("ambiguous_coord");
    let ctx = egui::Context::default();
    let server = Llm::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
    app.ai.cfg.confirm_blank_writes = true;
    let rev = app.ai_calc_revision();
    start(
        &server,
        &mut app,
        &ctx,
        "set_cells",
        json!({"edits":[{"cell":"C1","value":1},{"cell":"A1","coord":[1,1],"value":77}]}),
    );
    let (s, req) = server.accept(&mut app, &ctx);
    let tool = req["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap();
    let output: JsonValue = serde_json::from_str(tool["content"].as_str().unwrap()).unwrap();
    assert_eq!(output["ok"], false);
    Llm::send_text(s, "已拒绝");
    poll_until_done(&mut app, &ctx);
    assert_eq!(app.ai_calc_revision(), rev);
    assert!(!app.undo.can_undo());
    assert!(app.wb.sheet(0).used_bounds().is_none());
}

#[test]
fn retry_keeps_original_sheet_and_requires_fresh_source_after_change() {
    let _env = TestEnv::new("retry_changed_source");
    for (changed, reread) in [(true, false), (true, true), (false, false)] {
        let ctx = egui::Context::default();
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        app.add_sheet();
        app.sheet_idx = 0;
        app.ai.cfg.execution_mode = AiExecutionMode::Auto;
        app.wb.sheet_mut(0).set(0, 0, number(100.));
        start(
            &server,
            &mut app,
            &ctx,
            "inspect_sheet",
            json!({"range":"A1"}),
        );
        let (s, req) = server.accept(&mut app, &ctx);
        assert!(!app.ai.runtime_turn_reads.is_empty());
        Llm::send_sse(s, json!({"error":{"message":"failure in follow-up"}}));
        poll_until_done(&mut app, &ctx);
        assert!(app.can_retry_ai_round());
        typed(&mut app, if changed { 0 } else { 2 }, "120");
        app.switch_sheet_view(1);
        let checkpoint = app.undo.checkpoint();
        app.retry_failed_ai_round();
        let (s, retry) = server.accept(&mut app, &ctx);
        assert_eq!(retry["messages"] != req["messages"], changed);
        let s = if reread {
            Llm::send_tool_call(s, "refresh", "inspect_sheet", &json!({"range":"A1"}));
            let (s, req) = server.accept(&mut app, &ctx);
            assert!(
                req["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m["role"] == "tool" && m["content"].to_string().contains("120"))
            );
            s
        } else {
            s
        };
        let n = if reread { 120 } else { 100 };
        Llm::send_tool_call(
            s,
            "write",
            "set_cells",
            &json!({"edits":[{"cell":"B1","value":n}]}),
        );
        if changed && !reread {
            poll_until_done(&mut app, &ctx);
            assert!(app.undo.ids_since(checkpoint).is_empty());
            assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        } else {
            done(&server, &mut app, &ctx);
            assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(f64::from(n)));
        }
        assert_eq!(app.wb.sheet(1).value(0, 1), Value::Empty);
    }
}

#[test]
fn stop_or_policy_revocation_blocks_queued_patch_and_sandbox_commit() {
    let _env = TestEnv::new("stop_queue");
    for (python, stop) in [(false, true), (true, true), (false, false)] {
        let ctx = egui::Context::default();
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        app.ai.cfg.execution_mode = AiExecutionMode::Auto;
        app.start_ai_prompt("hello".into());
        done(&server, &mut app, &ctx);
        let rev = app.ai_calc_revision();
        if python {
            start(
                &server,
                &mut app,
                &ctx,
                "run_python",
                json!({"summary":"写入","code":"wb_set_cells([{'row':1,'col':1,'value':77}])"}),
            );
        } else {
            start(
                &server,
                &mut app,
                &ctx,
                "set_cells",
                json!({"edits":edits(1)}),
            );
        }
        let (token, queue) = pause_at_commit(&mut app, &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        if stop {
            app.stop_ai_generation();
            assert!(!app.ai.busy);
        } else {
            app.set_ai_execution_mode(AiExecutionMode::Confirm, &ctx);
            app.set_ai_execution_mode(AiExecutionMode::Auto, &ctx);
        }
        assert!(token.is_cancelled());
        app.poll_ai(&ctx);
        app.ai.runtime_rpc_rx = Some(queue);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert!(!app.undo.can_undo());
        assert_eq!(app.ai_calc_revision(), rev);
        if stop {
            app.start_ai_prompt("continue".into());
            done(&server, &mut app, &ctx);
            assert_eq!(app.ai.messages.last().unwrap().content, "完成");
        } else {
            app.stop_ai_generation();
        }
    }
}

#[test]
fn disk_reload_rejects_queued_ai_commits_before_workbook_replacement() {
    let env = TestEnv::new("reload_ai_commit");
    env.sc("SC_AUTO_SHARE", "0");
    for (tool, args) in [
        ("set_cells", json!({"edits":edits(1)})),
        (
            "run_python",
            json!({"summary":"写入","code":"wb_set_cells([{'row':1,'col':1,'value':77}])"}),
        ),
    ] {
        let ctx = egui::Context::default();
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        app.ai.cfg.execution_mode = AiExecutionMode::Auto;
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        let path = env.path(&format!("{tool}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        app.wb = sheetcore::xlsx::load(&path).unwrap();
        start(&server, &mut app, &ctx, tool, args);
        let (_, queue) = pause_at_commit(&mut app, &ctx);
        let rev = app.ai_calc_revision();
        let uid = app.doc_uid;
        assert!(app.reload_doc_tab_from_disk(uid), "{}", app.status);
        assert!(app.tasks.busy && app.tasks.open_rx.is_some());
        assert_eq!(app.ai_calc_revision(), rev);
        // The worker can finish, but only poll_open can install its workbook.
        app.drain_ai_host_rpc(&ctx);
        app.ai.runtime_rpc_rx = Some(queue);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty, "{tool}");
        assert!(!app.wb.dirty && !app.undo.can_undo());
        assert_eq!(app.ai_calc_revision(), rev);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.tasks.open_rx.is_some() {
            assert!(Instant::now() < deadline);
            app.poll_open();
            std::thread::sleep(Duration::from_millis(3));
        }
        app.poll_ai(&ctx);
        assert_ne!(app.doc_uid, uid);
        assert!(!app.ai.busy && !app.undo.can_undo());
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    }
}

#[test]
fn disk_reload_keeps_the_cell_just_committed_by_the_editor() {
    let env = TestEnv::new("reload_editor");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let server = Llm::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    app.ai.cfg.execution_mode = AiExecutionMode::Auto;
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    let path = env.path("editing.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    start(&server, &mut app, &ctx, "set_cells", json!({"edits":edits(1)}));
    let (_, queue) = pause_at_commit(&mut app, &ctx);
    app.begin_edit(Some("120".to_owned()));
    assert!(!app.wb.dirty);
    assert!(!app.reload_doc_tab_from_disk(app.doc_uid));
    assert!(app.tasks.open_rx.is_none());
    let edit = app.undo.next_undo_id().expect("manual edit committed");
    app.drain_ai_host_rpc(&ctx);
    app.ai.runtime_rpc_rx = Some(queue);
    done(&server, &mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(120.));
    assert!(app.wb.dirty && app.undo.can_undo());
    assert_eq!(app.undo.next_undo_id(), Some(edit));
    assert!(app.ai.messages.last().unwrap().undo_ids.is_empty());
}

#[test]
fn manual_edit_after_preflight_wins_at_actual_commit() {
    let _env = TestEnv::new("approval_past_check");
    for mode in [AiExecutionMode::Confirm, AiExecutionMode::Auto] {
        let ctx = egui::Context::default();
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        app.ai.cfg.execution_mode = mode;
        app.wb.sheet_mut(0).set(0, 0, number(16.));
        start(
            &server,
            &mut app,
            &ctx,
            "set_cells",
            json!({"edits":edits(1)}),
        );
        if mode == AiExecutionMode::Confirm {
            wait_for_approval(&mut app, &ctx, 1);
            app.answer_ai_confirmation(true, &ctx);
        }
        let (token, queue) = pause_at_commit(&mut app, &ctx);
        typed(&mut app, 0, "120");
        let rev = app.ai_calc_revision();
        let id = app.undo.next_undo_id();
        assert!(!token.is_cancelled());
        app.drain_ai_host_rpc(&ctx);
        app.ai.runtime_rpc_rx = Some(queue);
        done(&server, &mut app, &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(120.));
        assert_eq!(app.undo.next_undo_id(), id);
        assert_eq!(rev, app.ai_calc_revision());
        assert!(app.ai.messages.last().unwrap().undo_ids.is_empty());
    }
}
#[test]
fn restored_rollout_cannot_undo_manual_edit_with_reused_number() {
    let env = TestEnv::new("restart_undo");
    if let Ok(mode) = std::env::var("CELLAN_TEST_UNDO_MODE") {
        let ctx = egui::Context::default();
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        let base = std::path::PathBuf::from(std::env::var_os("CELLAN_TEST_UNDO_BASE").unwrap());
        assert!(base.starts_with(crate::test_env::run_root()));
        let log = base.join("history.jsonl");
        let book = base.join("book.xlsx");
        app.wb.path = Some(book.clone());
        app.ai.cfg.enable_rollout = true;
        app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
        app.ai.cfg.confirm_blank_writes = true;
        if mode == "write" {
            start(
                &server,
                &mut app,
                &ctx,
                "set_cells",
                json!({"edits":edits(1)}),
            );
            wait_for_approval(&mut app, &ctx, 0);
            let rule = app
                .ai
                .pending_approval
                .as_ref()
                .unwrap()
                .suggested_session_rule
                .clone()
                .unwrap();
            app.resolve_ai_approval(ApprovalDecision::ApproveForSession { rule }, &ctx);
            done(&server, &mut app, &ctx);
            let last = app.ai.messages.last().unwrap();
            assert_eq!(last.undo_ids.len(), 1);
            std::fs::write(base.join("id"), last.undo_ids[0].to_string()).unwrap();
            sheetcore::xlsx::save_atomic(&book, &app.wb).unwrap();
            std::fs::copy(&app.list_ai_rollouts()[0], log).unwrap();
        } else {
            app.wb = sheetcore::xlsx::load(&book).unwrap();
            typed(&mut app, 1, "200");
            let id = app.undo.next_undo_id().unwrap();
            assert_eq!(
                id.to_string(),
                std::fs::read_to_string(base.join("id")).unwrap()
            );
            let path = env.path("resume.jsonl");
            std::fs::copy(&log, &path).unwrap();
            app.resume_ai_rollout(&path).unwrap();
            assert_eq!(app.ai.session_approval_count, 0);
            assert!(app.ai.messages.iter().all(|m| m.undo_ids.is_empty()));
            app.undo_last_ai_change();
            assert_eq!(app.undo.next_undo_id(), Some(id));
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(77.));
            assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(200.));
        }
        return;
    }
    for phase in ["write", "read"] {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                concat!(
                    module_path!(),
                    "::restored_rollout_cannot_undo_manual_edit_with_reused_number"
                )
                .split_once("::")
                .unwrap()
                .1,
                "--test-threads=1",
            ])
            .env("CELLAN_TEST_UNDO_MODE", phase)
            .env("CELLAN_TEST_UNDO_BASE", env.root())
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && out.contains("1 passed"),
            "{out} {}",
            String::from_utf8_lossy(&child.stderr)
        );
    }
}
#[test]
fn responses_followup_preserves_final_answer_phase() {
    let _env = TestEnv::new("response_phase");
    let ctx = egui::Context::default();
    let server = Llm::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    app.ai.cfg.wire_api = WireApi::Responses;
    app.start_ai_prompt("hello".into());
    let (s, _) = server.accept(&mut app, &ctx);
    let response = json!({"type":"response.completed","response":{"id":"resp_review","output":[{"id":"msg_review","type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"OK"}]}]}});
    Llm::send_sse(s, response.clone());
    poll_until_done(&mut app, &ctx);
    app.start_ai_prompt("continue".into());
    let (s, req) = server.accept(&mut app, &ctx);
    let msg = req["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["role"] == "assistant")
        .unwrap();

    Llm::send_sse(s, response);
    poll_until_done(&mut app, &ctx);
    assert_eq!(msg["phase"], "final_answer");
}
#[test]
fn markdown_example_in_native_mode_is_never_a_call() {
    let _env = TestEnv::new("markdown_example");
    let ctx = egui::Context::default();
    let server = Llm::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    app.ai.cfg.wire_api = WireApi::ChatCompletions;
    app.ai.cfg.native_tools = true;
    app.ai.cfg.execution_mode = AiExecutionMode::Auto;
    app.start_ai_prompt("Example only".into());
    let (s, req) = server.accept(&mut app, &ctx);
    assert!(req["tools"].is_array());
    let example = "示例如下，不执行。\n~~~xml\n<tool_call>{\"name\":\"set_cells\",\"arguments\":{\"edits\":[{\"cell\":\"A1\",\"value\":77}]}}</tool_call>\n~~~";
    Llm::send_sse(
        s,
        json!({"choices":[{"delta":{"content":example},"finish_reason":"stop"}]}),
    );

    poll_until_done(&mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert!(!app.undo.can_undo());
    assert!(
        app.ai
            .messages
            .last()
            .unwrap()
            .content
            .contains("<tool_call>")
    );
}
#[test]
fn remote_compaction_survives_rollout_resume() {
    use std::io::Write;
    let _env = TestEnv::new("remote_compaction");
    let ctx = egui::Context::default();
    let server = Llm::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    app.ai.cfg.wire_api = WireApi::Responses;
    app.ai.cfg.enable_rollout = true;
    let response = json!({"type":"response.completed","response":{"id":"resp_review","output":[{"id":"msg_review","type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"OK"}]}]}});
    for i in 0..3 {
        app.start_ai_prompt(format!("first {i}"));
        let (s, _) = server.accept(&mut app, &ctx);
        Llm::send_sse(s, response.clone());
        poll_until_done(&mut app, &ctx);
    }
    app.compact_ai_session();
    let (mut s, req) = server.accept(&mut app, &ctx);
    assert!(req["input"].is_array());
    let payload=json!({"object":"response.compaction","output":[{"type":"message","role":"user","content":[{"type":"input_text","text":"RETAINED_NOTE_314"}]},{"type":"compaction","encrypted_content":"opaque_compaction_abc"}]}).to_string();
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    s.write_all(reply.as_bytes()).unwrap();
    s.flush().unwrap();
    drop(s);
    run_to(&mut app, &ctx, |a| a.ai.last_compaction_notice.is_some());
    app.start_ai_prompt("before reopen".to_owned());
    let (s, before) = server.accept(&mut app, &ctx);
    Llm::send_sse(s, response.clone());
    poll_until_done(&mut app, &ctx);
    let rollouts = app.list_ai_rollouts();
    app.new_ai_chat();
    app.resume_ai_rollout(&rollouts[0]).unwrap();
    app.start_ai_prompt("after reopen".to_owned());
    let (s, after) = server.accept(&mut app, &ctx);
    Llm::send_sse(s, response.clone());
    poll_until_done(&mut app, &ctx);
    for marker in ["opaque_compaction_abc", "RETAINED_NOTE_314"] {
        let found_before = before["input"].to_string().contains(marker);
        let found_after = after["input"].to_string().contains(marker);

        assert!(found_before && found_after);
    }
}

#[test]
fn cross_sheet_approval_pages_show_actual_ranges_and_apply_together() {
    let _env = TestEnv::new("approval_pages");
    let ctx = egui::Context::default();
    let server = Llm::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    app.add_sheet();
    app.sheet_idx = 0;
    app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
    let names = [app.wb.sheet(0).name.clone(), app.wb.sheet(1).name.clone()];
    typed(&mut app, 0, "100");
    start(
        &server,
        &mut app,
        &ctx,
        "apply_workbook_patch",
        json!({
            "summary":"模型的摘要遗漏全部坐标",
            "ops":[{"op":"set_cells","sheet":names[0],"edits":edits(1)},
                   {"op":"set_cells","sheet":names[1],"edits":[{"cell":"B2","value":88}]}]
        }),
    );
    wait_for_approval(&mut app, &ctx, 1);
    let label = app.ai.confirmation_label.as_ref().unwrap();
    assert!(label.contains(&format!("{}!A1", names[0])), "{label}");
    assert!(label.contains(&format!("{}!B2", names[1])), "{label}");
    for (page, at) in [(0, 0), (1, 1), (0, 0)] {
        app.ai.select_approval_preview(page);
        let view = app.ai.pending_preview.as_ref().unwrap();
        assert_eq!(view.sheet_idx, page);
        assert_eq!(view.rects, vec![(at, at, at, at)]);
        assert_eq!(view.cells[0].3, if page == 0 { "77" } else { "88" });
    }
    app.answer_ai_confirmation(true, &ctx);
    done(&server, &mut app, &ctx);
    assert_eq!(app.wb.sheet(1).value(1, 1), Value::Number(88.));
    app.undo_last_ai_change();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(100.));
    assert_eq!(app.wb.sheet(1).value(1, 1), Value::Empty);
}

#[test]
fn evicting_an_already_stale_source_never_advances_its_revision() {
    let _env = TestEnv::new("oldest_read");
    let ctx = egui::Context::default();
    let mut app = runtime_app(&ctx, &Llm::bind().base_url);
    typed(&mut app, 0, "10");
    let id = app.wb.sheet(0).identity;
    let read = |app: &mut SheetApp, r: u32| {
        let (_, receipt) = WorkbookToolView { wb: &app.wb, sheet_idx: 0 }
            .tool_inspect_sheet(&json!({"range": cell_name(r, 0)}));
        assert_eq!(receipt["ok"], true);
        app.record_runtime_read_obs(
            Some(PendingReadObsSpec::Range(
                RuntimeReadKind::InspectSheet,
                id,
                (r, 0, r, 0),
            )),
            &receipt,
        );
    };
    for r in 0..64 {
        read(&mut app, r);
    }
    assert!(app.check_runtime_read_drift().is_none());
    typed(&mut app, 0, "11");
    for r in 64..130 {
        read(&mut app, r);
        assert_eq!(app.ai.runtime_turn_reads.len(), 64);
        assert!(app.check_runtime_read_drift().is_some());
    }
}

#[test]
fn python_and_search_results_remain_dependencies_across_retry() {
    let _env = TestEnv::new("python_read_sources");
    for python in [true, false] {
        let ctx = egui::Context::default();
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        app.ai.cfg.execution_mode = AiExecutionMode::Auto;
        typed(&mut app, 0, "100");
        if python {
            let code = format!("wb_read_range('{}', 'A1:A1')", app.wb.sheet(0).name);
            start(
                &server,
                &mut app,
                &ctx,
                "run_python",
                json!({
                    "summary":"读取 A1", "allow_workbook_writes":false, "code":code
                }),
            );
        } else {
            start(
                &server,
                &mut app,
                &ctx,
                "search_cells",
                json!({"query":"100"}),
            );
        }
        let (s, _) = server.accept(&mut app, &ctx);
        assert!(!app.ai.runtime_turn_reads.is_empty(), "python={python}");
        Llm::send_sse(s, json!({"error":{"message":"transient failure"}}));
        poll_until_done(&mut app, &ctx);
        typed(&mut app, 0, "120");
        assert!(app.check_runtime_read_drift().is_some());
        let checkpoint = app.undo.checkpoint();
        app.retry_failed_ai_round();
        let (s, _) = server.accept(&mut app, &ctx);
        Llm::send_tool_call(
            s,
            "stale",
            "set_cells",
            &json!({"edits":[{"cell":"B1","value":100}]}),
        );
        poll_until_done(&mut app, &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        assert!(app.undo.ids_since(checkpoint).is_empty());
    }
}

#[test]
fn stopping_after_the_ui_commit_keeps_exactly_its_undo_ids() {
    let _env = TestEnv::new("stop_after_commit");
    let ctx = egui::Context::default();
    let server = Llm::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    app.ai.cfg.execution_mode = AiExecutionMode::Auto;
    typed(&mut app, 1, "23");
    let checkpoint = app.undo.checkpoint();
    start(
        &server,
        &mut app,
        &ctx,
        "set_cells",
        json!({"edits":edits(1)}),
    );
    let (_, queue) = pause_at_commit(&mut app, &ctx);
    app.drain_ai_host_rpc(&ctx);
    app.ai.runtime_rpc_rx = Some(queue);
    let ids = app.undo.ids_since(checkpoint);
    assert!(!ids.is_empty());
    app.stop_ai_generation();
    assert_eq!(app.ai.messages.last().unwrap().undo_ids, ids);
    app.undo_last_ai_change();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(23.));
}

#[test]
fn sandbox_bulk_overwrite_requires_approval_before_cells_change() {
    let _env = TestEnv::new("sandbox_threshold");
    for n in [49, 50, 51] {
        let ctx = egui::Context::default();
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        app.ai.cfg.execution_mode = AiExecutionMode::Auto;
        for r in 0..n {
            app.wb.sheet_mut(0).set(r, 0, number(1.0));
        }
        let code =
            format!("wb_set_cells([{{'row': i+1, 'col': 1, 'value': 77}} for i in range({n})])");
        start(
            &server,
            &mut app,
            &ctx,
            "run_python",
            json!({"summary":"批量写入","code":code}),
        );
        if n >= 50 {
            run_to(&mut app, &ctx, |a| {
                a.ai.pending_approval.is_some() || !a.ai.busy
            });
            let req = app.ai.pending_approval.as_ref().unwrap();
            assert!(req.suggested_session_rule.is_none());
            assert!(req.risk >= crate::ai_runtime::protocol::RiskLevel::BulkOrStructural);
            assert!(!app.undo.can_undo());
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.));
            app.answer_ai_confirmation(n == 50, &ctx);
        }
        done(&server, &mut app, &ctx);
        let expected = if n == 51 { 1. } else { 77. };
        assert!((0..n).all(|r| app.wb.sheet(0).value(r, 0) == Value::Number(expected)));
        assert_eq!(app.undo.can_undo(), n != 51);
    }
}

#[test]
fn embedded_image_overwrites_are_counted_once_in_host_preview() {
    let _env = TestEnv::new("embedded_image_approval");
    let ctx = egui::Context::default();
    let server = Llm::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    app.ai.cfg.execution_mode = AiExecutionMode::Auto;
    let mut items = Vec::new();
    for r in 1..=51 {
        app.wb.sheet_mut(0).set(r - 1, 0, number(2.0));
        items.push(json!({"cell":format!("A{r}"),"fit":if r == 51 {"contain"} else {"embed"},"virtual_path":"/input/image.png"}));
    }
    items.push(items[0].clone());
    start(
        &server,
        &mut app,
        &ctx,
        "apply_workbook_patch",
        json!({"ops":[{"op":"insert_images","items":items}]}),
    );
    wait_for_approval(&mut app, &ctx, 50);
    assert_eq!(app.ai.pending_preview.as_ref().unwrap().cells.len(), 50);
    app.answer_ai_confirmation(false, &ctx);
    done(&server, &mut app, &ctx);
    assert!(!app.undo.can_undo());
}

#[test]
fn whole_sheet_observation_tracks_appended_rows_and_own_formula_commits() {
    let _env = TestEnv::new("sheet_growth");
    let ctx = egui::Context::default();
    let server = Llm::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    app.ai.cfg.execution_mode = AiExecutionMode::Auto;
    typed(&mut app, 0, "100");
    start(&server, &mut app, &ctx, "inspect_sheet", json!({}));
    let (s, _) = server.accept(&mut app, &ctx);
    assert!(app.check_runtime_read_drift().is_none());
    app.sel = (1, 0);
    app.sel_end = app.sel;
    app.begin_edit(Some("120".to_owned()));
    assert!(app.commit_edit(None));
    assert!(app.check_runtime_read_drift().is_some());
    Llm::send_tool_call(s, "reread", "inspect_sheet", &json!({}));
    let (s, _) = server.accept(&mut app, &ctx);
    assert!(app.check_runtime_read_drift().is_none());
    Llm::send_tool_call(s, "overview", "inspect_workbook", &json!({}));
    let (s, _) = server.accept(&mut app, &ctx);
    Llm::send_tool_call(
        s,
        "formula",
        "fill_formula_range",
        &json!({
            "range":"B1:B2","top_left_formula":"=A1*2"
        }),
    );
    let (s, _) = server.accept(&mut app, &ctx);
    assert!(app.check_runtime_read_drift().is_none());
    assert!(
        app.wb
            .sheet(0)
            .get(1, 1)
            .is_some_and(|c| c.formula.is_some())
    );
    Llm::send_tool_call(
        s,
        "write",
        "set_cells",
        &json!({"edits":[{"cell":"C1","value":220}]}),
    );
    done(&server, &mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(220.));
}

#[test]
fn retry_cannot_consume_a_fresh_read_in_the_same_model_response() {
    let _env = TestEnv::new("retry_mixed_response");
    let ctx = egui::Context::default();
    let server = Llm::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    app.ai.cfg.execution_mode = AiExecutionMode::Auto;
    typed(&mut app, 0, "100");
    start(
        &server,
        &mut app,
        &ctx,
        "inspect_sheet",
        json!({"range":"A1"}),
    );
    let (s, _) = server.accept(&mut app, &ctx);
    Llm::send_sse(s, json!({"error":{"message":"transient failure"}}));
    poll_until_done(&mut app, &ctx);
    typed(&mut app, 0, "120");
    let checkpoint = app.undo.checkpoint();
    app.retry_failed_ai_round();
    let (s, _) = server.accept(&mut app, &ctx);
    Llm::send_sse(
        s,
        json!({"choices":[{"delta":{"tool_calls":[
        {"index":0,"id":"refresh","type":"function","function":{
            "name":"inspect_sheet","arguments":json!({"range":"A1"}).to_string()}},
        {"index":1,"id":"stale","type":"function","function":{
            "name":"set_cells","arguments":json!({"edits":[{"cell":"B1","value":100}]}).to_string()}}
    ]},"finish_reason":"tool_calls"}]}),
    );
    let (s, req) = server.accept(&mut app, &ctx);
    assert!(app.undo.ids_since(checkpoint).is_empty());
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
    let msgs = req["messages"].as_array().unwrap();
    assert!(msgs[msgs.len() - 2]["content"].to_string().contains("120"));
    assert!(
        msgs.last().unwrap()["content"]
            .to_string()
            .contains("source_refreshed")
    );
    Llm::send_tool_call(
        s,
        "updated",
        "set_cells",
        &json!({"edits":[{"cell":"B1","value":120}]}),
    );
    done(&server, &mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(120.));
}

#[test]
fn overview_search_and_comments_ignore_unrelated_rev_bumps_but_catch_real_drift() {
    let _env = TestEnv::new("read_obs_content_drift");
    let ctx = egui::Context::default();

    // 1) `inspect_workbook` taken while `calc_pending` only emits the header; once silent
    //    background recalc completes (`doc_gen` +1), follow-up reads & writes must succeed.
    {
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        app.ai.cfg.execution_mode = AiExecutionMode::Auto;
        app.wb.sheet_mut(0).set(0, 0, number(10.));
        app.wb.sheet_mut(0).set(
            0,
            1,
            sheetcore::Cell {
                value: Value::Empty,
                formula: Some("A1*2".into()),
            },
        );
        app.wb.calc_pending = true;
        app.tasks.needs_full = true;
        let gen_before = app.doc_gen;

        start(&server, &mut app, &ctx, "inspect_workbook", json!({}));
        let (s, _) = server.accept(&mut app, &ctx);
        Llm::send_tool_call(s, "read", "inspect_sheet", &json!({"range": "A1:B1"}));
        let (s, _) = server.accept(&mut app, &ctx);
        assert!(app.doc_gen > gen_before, "recalc must have advanced doc_gen");
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(20.));
        assert!(
            app.check_runtime_read_drift().is_none(),
            "post-recalc overview header is unchanged: {:?}",
            app.check_runtime_read_drift()
        );
        Llm::send_tool_call(
            s,
            "write",
            "set_cells",
            &json!({"edits":[{"cell":"C1","value":30}]}),
        );
        done(&server, &mut app, &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(30.));
        assert!(app.ai.messages.last().unwrap().error.is_none());
    }

    // 2) Full overview + search + comments tolerate unrelated `doc_gen`/`wb_epoch` bumps and
    //    unrelated cell edits, while catching real changes to each observed query.
    {
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        app.add_sheet();
        app.sheet_idx = 0;
        app.ai.cfg.execution_mode = AiExecutionMode::Auto;
        app.wb.sheet_mut(0).set(0, 0, number(100.));
        app.wb.sheet_mut(0).set(
            19,
            0,
            sheetcore::Cell {
                value: Value::Text("tail".into()),
                formula: None,
            },
        );
        app.wb.sheet_mut(0).notes.insert(
            sheetcore::CellRef::new(0, 0),
            sheetcore::notes::Note {
                r: 0,
                c: 0,
                author: "Tester".into(),
                text: "核对说明".into(),
            },
        );
        app.wb.sheet_mut(1).set(
            0,
            0,
            sheetcore::Cell {
                value: Value::Text("other".into()),
                formula: None,
            },
        );

        start(&server, &mut app, &ctx, "inspect_workbook", json!({}));
        let (s, _) = server.accept(&mut app, &ctx);
        Llm::send_tool_call(s, "find", "search_cells", &json!({"query": "100"}));
        let (s, _) = server.accept(&mut app, &ctx);
        Llm::send_tool_call(s, "notes", "inspect_comments", &json!({}));
        let (s, _) = server.accept(&mut app, &ctx);

        // Unrelated rev bumps (e.g. theme sync / save recalc adoption) + edits outside the
        // 6x12 overview preview, outside search matches, and without comment edits.
        app.wb.sheet_mut(0).set(
            14,
            0,
            sheetcore::Cell {
                value: Value::Text("noise".into()),
                formula: None,
            },
        );
        app.wb.sheet_mut(1).set(
            0,
            0,
            sheetcore::Cell {
                value: Value::Text("other2".into()),
                formula: None,
            },
        );
        app.doc_gen = app.doc_gen.wrapping_add(1);
        app.workspace.wb_epoch = app.workspace.wb_epoch.wrapping_add(1);
        assert!(
            app.check_runtime_read_drift().is_none(),
            "unrelated edits/bumps must not trip drift: {:?}",
            app.check_runtime_read_drift()
        );

        Llm::send_tool_call(
            s,
            "write",
            "set_cells",
            &json!({"edits":[{"cell":"B1","value":55}]}),
        );
        done(&server, &mut app, &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(55.));
        assert!(app.ai.messages.last().unwrap().error.is_none());

        // Real overview drift: modifying A1 (in previewed 6x12 sample).
        start(&server, &mut app, &ctx, "inspect_workbook", json!({}));
        let (s, _) = server.accept(&mut app, &ctx);
        typed(&mut app, 0, "999");
        let ov_err = app.check_runtime_read_drift().expect("overview change must drift");
        assert!(ov_err.contains("概览"), "{ov_err}");
        Llm::send_text(s, "ok");
        poll_until_done(&mut app, &ctx);

        // Real comment drift: adding a note after inspect_comments.
        start(&server, &mut app, &ctx, "inspect_comments", json!({}));
        let (s, _) = server.accept(&mut app, &ctx);
        app.wb.sheet_mut(0).notes.insert(
            sheetcore::CellRef::new(1, 0),
            sheetcore::notes::Note {
                r: 1,
                c: 0,
                author: "Tester".into(),
                text: "新增批注".into(),
            },
        );
        app.doc_gen = app.doc_gen.wrapping_add(1);
        let cm_err = app.check_runtime_read_drift().expect("comment change must drift");
        assert!(cm_err.contains("批注"), "{cm_err}");
        Llm::send_text(s, "ok");
        poll_until_done(&mut app, &ctx);
    }

    // 3) Truncated search (`has_more == true`, >30 hits across bands 0 and 1): deleting a hit
    //    in band 0 exposes band 1 and MUST drift across repeated drift checks (`cached_hash`).
    {
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        app.ai.cfg.execution_mode = AiExecutionMode::Auto;
        for r in 0..30 {
            app.wb.sheet_mut(0).set(
                r,
                0,
                sheetcore::Cell {
                    value: Value::Text(format!("MATCH-{r}").into()),
                    formula: None,
                },
            );
        }
        for r in 256..261 {
            app.wb.sheet_mut(0).set(
                r,
                0,
                sheetcore::Cell {
                    value: Value::Text(format!("MATCH-{r}").into()),
                    formula: None,
                },
            );
        }
        start(&server, &mut app, &ctx, "search_cells", json!({"query": "MATCH"}));
        let (s, _) = server.accept(&mut app, &ctx);

        // Pure rev bump hits O(sheets) fast path with zero drift.
        app.doc_gen = app.doc_gen.wrapping_add(1);
        assert!(app.check_runtime_read_drift().is_none());

        // Removing the first hit shifts results to include band 1; drift must persist on 2nd check.
        app.wb.sheet_mut(0).set(0, 0, sheetcore::Cell::default());
        app.doc_gen = app.doc_gen.wrapping_add(1);
        let err1 = app.check_runtime_read_drift().expect("first check must detect search drift");
        let err2 = app.check_runtime_read_drift().expect("second check must preserve search drift");
        assert!(err1.contains("MATCH") && err2.contains("MATCH"), "{err1} / {err2}");
        Llm::send_text(s, "ok");
        poll_until_done(&mut app, &ctx);
    }
}

#[test]
fn ai_write_background_recalc_advances_baselines_without_masking_user_edits() {
    let _env = TestEnv::new("ai_write_bg_recalc_baselines");
    let ctx = egui::Context::default();

    let drive_bg_recalc = |app: &mut SheetApp, ctx: &egui::Context| {
        let start = Instant::now();
        app.start_silent_recalc(ctx);
        loop {
            app.poll_silent_recalc();
            app.start_silent_recalc(ctx);
            if !app.wb.calc_pending && !app.tasks.recalc_pending() {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "bg recalc timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    // 1) AI's own formula write triggers background recalc; completing it advances baselines
    //    so Step 2 succeeds cleanly.
    {
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        app.ai.cfg.execution_mode = AiExecutionMode::Auto;
        typed(&mut app, 0, "10");

        start(&server, &mut app, &ctx, "inspect_workbook", json!({}));
        let (s, _) = server.accept(&mut app, &ctx);
        Llm::send_tool_call(s, "find", "search_cells", &json!({"query": "10"}));
        let (s, _) = server.accept(&mut app, &ctx);
        Llm::send_tool_call(
            s,
            "step1",
            "fill_formula_range",
            &json!({"range": "B1:B1", "top_left_formula": "=A1*3"}),
        );
        let (s, _) = server.accept(&mut app, &ctx);

        // Simulate deferred background recalc from AI's Step 1 write.
        app.wb.sheet_mut(0).set(
            0,
            1,
            sheetcore::Cell {
                value: Value::Empty,
                formula: Some("A1*3".into()),
            },
        );
        app.wb.calc_pending = true;
        app.tasks.needs_full = true;
        app.refresh_runtime_read_baselines();
        let gen_before = app.doc_gen;
        drive_bg_recalc(&mut app, &ctx);
        assert!(app.doc_gen > gen_before);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(30.));
        assert!(
            app.check_runtime_read_drift().is_none(),
            "AI's own bg recalc must advance baselines: {:?}",
            app.check_runtime_read_drift()
        );

        Llm::send_tool_call(
            s,
            "step2",
            "set_cells",
            &json!({"edits":[{"cell":"C1","value":99}]}),
        );
        done(&server, &mut app, &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(99.));
        assert!(app.ai.messages.last().unwrap().error.is_none());
    }

    // 2) Negative guard: if the user edits A1 before AI's bg recalc finishes, `ai_recalculated`
    //    must NOT advance baselines over the user's edit and Step 2 must be blocked.
    {
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        app.ai.cfg.execution_mode = AiExecutionMode::Auto;
        typed(&mut app, 0, "10");

        start(&server, &mut app, &ctx, "inspect_sheet", json!({"range": "A1"}));
        let (s, _) = server.accept(&mut app, &ctx);
        Llm::send_tool_call(s, "ov", "inspect_workbook", &json!({}));
        let (s, _) = server.accept(&mut app, &ctx);
        Llm::send_tool_call(
            s,
            "step1",
            "fill_formula_range",
            &json!({"range": "B1:B1", "top_left_formula": "=A1*3"}),
        );
        let (s, _) = server.accept(&mut app, &ctx);

        app.wb.calc_pending = true;
        app.tasks.needs_full = true;
        app.refresh_runtime_read_baselines();
        // User edits A1 before bg recalc finishes.
        typed(&mut app, 0, "25");
        drive_bg_recalc(&mut app, &ctx);
        assert!(
            app.check_runtime_read_drift().is_some(),
            "user edit before bg recalc must not be masked"
        );

        let checkpoint = app.undo.checkpoint();
        Llm::send_tool_call(
            s,
            "step2",
            "set_cells",
            &json!({"edits":[{"cell":"C1","value":99}]}),
        );
        poll_until_done(&mut app, &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Empty);
        assert!(app.undo.ids_since(checkpoint).is_empty());
        assert!(app.ai.messages.last().unwrap().error.is_some());
    }
}

#[test]
fn compound_patch_rollback_and_collab_room_receipt_preserve_read_baselines() {
    use crate::data_reorder::sort_apps_with_baseline;
    let env = TestEnv::new("rollback_and_room_receipt_baselines");
    let ctx = egui::Context::default();

    // 1) Compound patch fails mid-way and rolls back via undo (`doc_gen` bumped): subsequent
    //    corrected write in the same turn must succeed without false drift.
    {
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        app.ai.cfg.execution_mode = AiExecutionMode::Auto;
        typed(&mut app, 0, "100");

        start(&server, &mut app, &ctx, "inspect_workbook", json!({}));
        let (s, _) = server.accept(&mut app, &ctx);
        Llm::send_tool_call(s, "find", "search_cells", &json!({"query": "100"}));
        let (s, _) = server.accept(&mut app, &ctx);
        Llm::send_tool_call(
            s,
            "bad_compound",
            "apply_workbook_patch",
            &json!({
                "summary": "写值并重命名不存在的工作表",
                "ops": [
                    {"op": "set_cells", "edits": [{"cell": "B1", "value": 77}]},
                    {"op": "manage_sheet", "action": "rename", "name": "NoSuchSheet", "new_name": "X"}
                ]
            }),
        );
        let (s, _) = server.accept(&mut app, &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        assert!(
            app.check_runtime_read_drift().is_none(),
            "atomic rollback must preserve read baselines: {:?}",
            app.check_runtime_read_drift()
        );

        Llm::send_tool_call(
            s,
            "fixed",
            "set_cells",
            &json!({"edits":[{"cell":"B1","value":88}]}),
        );
        done(&server, &mut app, &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(88.));
        assert!(app.ai.messages.last().unwrap().error.is_none());
    }

    // 2) Collaboration room receipt (`PendingHostOp::RoomReceipt`): after host confirms
    //    guest AI's `manage_sheet(create)`, baselines refresh so Step 2 write succeeds.
    {
        let server = Llm::bind();
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            wb.sheet_mut(0).set(0, 0, number(100.));
        });
        guest.ai.cfg.base_url = server.base_url.clone();
        guest.ai.cfg.api_key = "test-key".into();
        guest.ai.cfg.model = "test-model".into();
        guest.ai.cfg.wire_api = WireApi::ChatCompletions;
        guest.ai.cfg.native_tools = true;
        guest.ai.cfg.execution_mode = AiExecutionMode::Auto;
        let initial_sheets = guest.wb.sheets.len();

        let accept_with_room = |host: &mut SheetApp, guest: &mut SheetApp| -> std::net::TcpStream {
            let (stream, _) = server.accept_while(|| {
                host.poll_net();
                guest.poll_net();
                guest.poll_ai(&ctx);
            });
            stream
        };

        guest.start_ai_prompt("创建汇总表并写入结果".into());
        let s = accept_with_room(&mut host, &mut guest);
        Llm::send_tool_call(s, "ov", "inspect_workbook", &json!({}));
        let s = accept_with_room(&mut host, &mut guest);
        Llm::send_tool_call(s, "find", "search_cells", &json!({"query": "100"}));
        let s = accept_with_room(&mut host, &mut guest);
        Llm::send_tool_call(
            s,
            "create",
            "manage_sheet",
            &json!({"action": "create", "name": "汇总表"}),
        );
        let s = accept_with_room(&mut host, &mut guest);
        assert_eq!(guest.wb.sheets.len(), initial_sheets + 1);
        assert!(
            guest.check_runtime_read_drift().is_none(),
            "RoomReceipt confirmation must refresh baselines: {:?}",
            guest.check_runtime_read_drift()
        );

        Llm::send_tool_call(
            s,
            "write_new",
            "set_cells",
            &json!({"sheet": "汇总表", "edits": [{"cell": "A1", "value": 42}]}),
        );
        let s = accept_with_room(&mut host, &mut guest);
        Llm::send_text(s, "已完成");
        let start = Instant::now();
        loop {
            host.poll_net();
            guest.poll_net();
            guest.poll_ai(&ctx);
            if !guest.ai.busy
                && host.wb.sheets.len() == initial_sheets + 1
                && host.wb.sheet(initial_sheets).value(0, 0) == Value::Number(42.)
                && guest.wb.sheet(initial_sheets).value(0, 0) == Value::Number(42.)
            {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(12),
                "collab completion timed out: busy={} err={:?}",
                guest.ai.busy,
                guest.ai.messages.last().and_then(|m| m.error.as_ref())
            );
            std::thread::sleep(Duration::from_millis(3));
        }
        assert!(
            guest.ai.messages.last().unwrap().error.is_none(),
            "guest AI turn must complete cleanly: {:?}",
            guest.ai.messages.last().unwrap().error
        );
    }
}

/// F45: finished tool calls drop their argument copies; nothing outlives the turn.
#[test]
fn runtime_turn_calls_only_keep_in_flight_arguments() {
    let _env = TestEnv::new("turn_calls_bounded");
    let ctx = egui::Context::default();
    let server = Llm::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    app.ai.cfg.execution_mode = AiExecutionMode::Auto;
    start(&server, &mut app, &ctx, "inspect_workbook", json!({}));
    run_to(&mut app, &ctx, |a| {
        a.ai.messages.last().is_some_and(|m| !m.tool_logs.is_empty()) || !a.ai.busy
    });
    assert!(app.ai.busy);
    assert!(
        app.ai.runtime_turn_calls.is_empty(),
        "completed call must not stay resident: {:?}",
        app.ai.runtime_turn_calls.keys().collect::<Vec<_>>()
    );
    let (s, _) = server.accept(&mut app, &ctx);
    Llm::send_tool_call(s, "second", "inspect_workbook", &json!({}));
    done(&server, &mut app, &ctx);
    assert!(app.ai.runtime_turn_calls.is_empty());
    assert_eq!(app.ai.messages.last().unwrap().tool_logs.len(), 2);
}

fn set_cells_patch(ops: usize, edits_per_op: u32) -> WorkbookPatch {
    use crate::ai_runtime::patch::{CellInputValue, CellPatch};
    let op = PatchOp::SetCells {
        sheet: None,
        edits: (0..edits_per_op)
            .map(|r| CellPatch {
                cell: format!("A{}", r + 1),
                value: Some(CellInputValue::Number(1.0)),
                ..CellPatch::default()
            })
            .collect(),
    };
    WorkbookPatch::new("limit", vec![op; ops])
}

/// F11: oversized patches are refused by both host entry points before any
/// per-op work runs on the UI thread, and nothing is written.
#[test]
fn host_preview_and_commit_reject_oversized_patches() {
    use crate::ai_runtime::patch::{MAX_PATCH_OPS, MAX_PATCH_SET_CELLS};
    let _env = TestEnv::new("patch_size_limits");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let too_many_ops = set_cells_patch(MAX_PATCH_OPS + 1, 1);
    let too_many_cells = set_cells_patch(MAX_PATCH_SET_CELLS / 2000 + 1, 2000);
    assert!(set_cells_patch(MAX_PATCH_SET_CELLS / 2000, 2000).check_size_limits().is_ok());
    for (patch, needle) in [(too_many_ops, "项操作"), (too_many_cells, "个单元格")] {
        let (tx, rx) = mpsc::sync_channel(1);
        app.execute_host_preview_patch_checked(patch.clone(), CancelToken::new(), tx, &ctx);
        let err = rx.try_recv().expect("preview replies synchronously").unwrap_err();
        assert!(err.contains(needle), "{err}");

        let mut patch = patch;
        patch.expected_revision = Some(WorkbookRevision::from_triple(app.ai_calc_revision()));
        let (tx, rx) = mpsc::sync_channel(1);
        app.execute_host_commit_patch_checked(patch, CancelToken::new(), tx, &ctx);
        let err = rx.try_recv().expect("commit replies synchronously").unwrap_err();
        assert!(err.contains(needle), "{err}");
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert!(!app.undo.can_undo() && !app.wb.dirty);
    }
}

/// F11: one frame answers queued host RPCs only within its budget; the rest
/// stay queued in order for the next frame.
#[test]
fn host_rpc_drain_respects_frame_budget_and_fifo() {
    let _env = TestEnv::new("rpc_frame_budget");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let (tx, rx) = mpsc::channel();
    app.ai.runtime_rpc_rx = Some(rx);
    let replies: Vec<_> = (0..3)
        .map(|_| {
            let (reply, reply_rx) = mpsc::sync_channel(1);
            tx.send(HostRpcRequest { op: HostRpcOp::CurrentRevision { reply } }).unwrap();
            reply_rx
        })
        .collect();
    // Budget already spent: exactly the guaranteed minimum is served.
    assert_eq!(app.drain_ai_host_rpc_until(&ctx, Instant::now(), 1), 1);
    assert!(replies[0].try_recv().is_ok());
    assert!(replies[1].try_recv().is_err() && replies[2].try_recv().is_err());
    // The second drain of a frame has no guaranteed minimum.
    assert_eq!(app.drain_ai_host_rpc_until(&ctx, Instant::now(), 0), 0);
    assert_eq!(app.drain_ai_host_rpc_until(&ctx, Instant::now() + Duration::from_secs(5), 1), 2);
    assert!(replies[1].try_recv().is_ok() && replies[2].try_recv().is_ok());
}

/// F11: the baseline refresh shares one search budget. Once it is spent, a
/// search that needs a rescan drops its cache and keeps its old hash (so drift
/// is rejected later), while an unchanged search still re-verifies.
#[test]
fn search_baseline_refresh_shares_one_budget() {
    use super::sheet_results::{PreparedSearchQuery, SearchCacheState};
    let _env = TestEnv::new("search_refresh_budget");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, number(42.));
    let sheet_id = app.wb.sheet(0).identity;
    let date_system = app.wb.date_system;
    let styles = app.wb.styles.clone();
    let obs = |hash: u64| RuntimeReadObs::Search {
        query: "42".into(),
        target_sheet_id: Some(sheet_id),
        prepared: PreparedSearchQuery::new("42"),
        cache: std::cell::RefCell::new(Some(SearchCacheState {
            date_system,
            styles: styles.clone(),
            entries: Vec::new(),
            stopped_early: false,
            cached_hash: hash,
        })),
        result_hash: hash,
        read_rev: (0, 0),
    };
    app.ai.runtime_turn_reads = vec![obs(7), obs(9)];
    app.refresh_runtime_read_baselines_until(Instant::now());
    for (obs, old) in app.ai.runtime_turn_reads.iter().zip([7, 9]) {
        let RuntimeReadObs::Search { cache, result_hash, .. } = obs else { panic!() };
        assert!(cache.borrow().is_none(), "skipped search must drop its cache");
        assert_eq!(*result_hash, old, "unverified hash must not advance");
    }

    app.ai.runtime_turn_reads = vec![obs(7)];
    app.refresh_runtime_read_baselines();
    let RuntimeReadObs::Search { cache, result_hash, .. } = &app.ai.runtime_turn_reads[0] else {
        panic!()
    };
    let verified = cache.borrow().as_ref().map(|s| s.cached_hash).expect("verified within budget");
    assert_eq!(*result_hash, verified);
    // Unchanged sheet: O(1) re-verify succeeds even with no budget left.
    app.refresh_runtime_read_baselines_until(Instant::now());
    let RuntimeReadObs::Search { cache, result_hash: h2, .. } = &app.ai.runtime_turn_reads[0] else {
        panic!()
    };
    assert!(cache.borrow().is_some());
    assert_eq!(*h2, verified);
}
