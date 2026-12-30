#![cfg(test)]

use super::*;
fn qv_ncell(n: f64) -> sheetcore::Cell {
    sheetcore::Cell {
        value: Value::Number(n),
        formula: None,
    }
}
#[cfg(test)]
fn qv_turbo(ctx: &egui::Context) -> Box<SheetApp> {
    let mut a = SheetApp::new_with_context(ctx, None);
    a.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    a
}
#[test]
fn m5p2a_922_public_formula_prefix_is_exactly_one_equals() {
    let _env = crate::test_env::TestEnv::new("qv-native-inspect");
    let ctx = egui::Context::default();
    let mut a = qv_turbo(&ctx);
    let mut st = a.wb.styles.get(0).clone();
    st.format = "00000".into();
    let sid = a.wb.styles.intern(st);
    a.wb.sheets[0].set(0, 0, qv_ncell(7.));
    a.wb.sheets[0].set(1, 0, qv_ncell(4.));
    a.wb.sheets[0].set_style(0, 0, sid);
    a.sel = (0, 1);
    a.sel_end = a.sel;
    a.begin_edit(Some("=A1+A2".into()));
    let accepted = a.commit_edit(None);
    a.wb.sheets[0].set(
        1,
        1,
        sheetcore::Cell {
            value: Value::Number(11.),
            formula: Some("A1+A2".into()),
        },
    );
    assert!(accepted);
    let h = tests::RuntimeToolHarness::attach(&mut a, &ctx);
    for (name, args, key) in [
        ("inspect_sheet", json!({"range":"A1:B2"}), "cells"),
        ("search_cells", json!({"query":"A1+A2"}), "hits"),
    ] {
        let r = h.run_tool(&mut a, &ctx, name, name, args);
        assert!(r.ok);
        let formulas = r.output[key]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|cell| cell["formula"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(formulas, ["=A1+A2", "=A1+A2"], "{}", r.output);
    }
}
#[test]
fn m5p2a_931_inspect_truncation_only_when_an_extra_nonempty_cell_exists() {
    let _env = crate::test_env::TestEnv::new("qv-native-inspect");
    let ctx = egui::Context::default();
    for n in [160_u32, 161, 176] {
        let mut a = qv_turbo(&ctx);
        for i in 0..n {
            a.wb.sheets[0].set(i / 16, i % 16, qv_ncell(1.));
        }
        let h = tests::RuntimeToolHarness::attach(&mut a, &ctx);
        let r = h.run_tool(
            &mut a,
            &ctx,
            "scan",
            "inspect_sheet",
            json!({"range":"A1:P11"}),
        );
        assert!(r.ok);
        assert_eq!(r.output["cells"].as_array().unwrap().len(), 160);
        assert_eq!(r.output["truncated"].as_bool().unwrap_or(false), n > 160);
        if n > 160 {
            assert_eq!(r.output["next_cell"], "A11");
        }
    }
}

fn item(id: u64, label: &str) -> AgentItem {
    AgentItem::UserMessage {
        id,
        text: label.into(),
        attachments: vec![],
        steered: false,
        images: vec![],
    }
}
fn has(items: &[AgentItem], label: &str) -> bool {
    items
        .iter()
        .any(|it| matches!(it,AgentItem::UserMessage{text,..} if text==label))
}
#[test]
fn m5p2a_901_resume_preserves_each_existing_and_appended_line() {
    let env = crate::test_env::TestEnv::new("qv-roll-torn");
    for case in ["lines", "noNewline", "torn"] {
        let p = env.path(&format!("rollout-{case}.jsonl"));
        let mut w = RolloutRecorder::open(case, p.clone()).unwrap();
        w.record_item_entry(&item(1, "first")).unwrap();
        w.record_item_entry(&item(2, "last")).unwrap();
        w.close().unwrap();
        let mut raw = std::fs::read(&p).unwrap();
        if case == "noNewline" {
            assert_eq!(raw.pop(), Some(b'\n'));
        } else if case == "torn" {
            raw.extend_from_slice(b"{\"seq\":3,");
        }
        std::fs::write(&p, raw).unwrap();
        let before = RolloutRecorder::resume_session(&p).unwrap();
        let mut w = RolloutRecorder::open_with_next_seq(
            case,
            p.clone(),
            Default::default(),
            before.last_seq.saturating_add(1),
        )
        .unwrap();
        w.record_item_entry(&item(3, "next")).unwrap();
        w.record_item_entry(&item(4, "following")).unwrap();
        w.close().unwrap();
        let after = RolloutRecorder::resume_session(&p).unwrap();
        let current = after.transcript.items();
        assert_eq!(current.len(), 4, "{case}");
        for label in ["first", "last", "next", "following"] {
            assert!(has(current, label));
        }
        if case == "torn" {
            assert!(after.context_incomplete);
        }
    }
}
#[test]
fn m5p2a_864_new_draft_is_not_bound_to_legacy_process_index() {
    let _env = crate::test_env::TestEnv::new("draft-scope");
    let key = doc_key_for_workbook(None, Some(1));
    assert_ne!(key, "unsaved-0000000000000001");
    assert_eq!(key, doc_key_for_workbook(None, Some(1)));
    assert_ne!(key, doc_key_for_workbook(None, Some(2)));
}
#[test]
fn m5p2a_863_rollout_binding_follows_saved_path_only() {
    let env = crate::test_env::TestEnv::new("draft-save");
    let ctx = egui::Context::default();
    let mut a = SheetApp::new_with_context(&ctx, None);
    a.ai.cfg.enable_rollout = true;
    let blank = a.runtime_session_cfg_sig();
    let p1 = env.path("one.xlsx");
    let p2 = env.path("two.xlsx");
    sheetcore::xlsx::save_atomic(&p1, &a.wb).unwrap();
    a.wb = sheetcore::xlsx::load(&p1).unwrap();
    let bound = a.runtime_session_cfg_sig();
    assert_ne!(blank, bound);
    sheetcore::xlsx::save_atomic(&p2, &a.wb).unwrap();
    assert_eq!(bound, a.runtime_session_cfg_sig());
    a.wb = sheetcore::xlsx::load(&p2).unwrap();
    assert_ne!(bound, a.runtime_session_cfg_sig());
}
use crate::ai_runtime::protocol::{ApprovalPolicy, TokenUsage};
use crate::ai_runtime::traits::{
    ApprovalRequirement, CompactionRequest, CompactionResponse, ModelProvider, ProviderEvent,
    ProviderRequest, ProviderToolCall, ToolDefinition, ToolExecutionContext, ToolExecutionResult,
    ToolInvocation, ToolRuntime,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
struct Stub {
    case: &'static str,
    step: AtomicUsize,
    started: AtomicUsize,
}
struct AttachmentProbe {
    expect_mount: bool,
    observed: Arc<AtomicUsize>,
}
impl ToolRuntime for AttachmentProbe {
    fn name(&self) -> &str {
        "qv_choices"
    }
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name().into(),
            description: "Inspect synthetic selection".into(),
            parameters: json!({"type":"object"}),
            strict: false,
        }
    }
    fn is_read_only(&self) -> bool {
        true
    }
    fn assess_approval(
        &self,
        _: &ToolInvocation,
        _: &ToolExecutionContext<'_>,
    ) -> Result<ApprovalRequirement, String> {
        Ok(ApprovalRequirement::Approved)
    }
    fn execute(
        &self,
        _: &ToolInvocation,
        ctx: &ToolExecutionContext<'_>,
    ) -> Result<ToolExecutionResult, String> {
        let mounted = ctx.mounts.iter().any(|m| m.host_path.ends_with("before"));
        self.observed.store(
            if mounted == self.expect_mount { 1 } else { 2 },
            Ordering::SeqCst,
        );
        Ok(ToolExecutionResult::success("observed", json!({"ok":true})))
    }
}
impl ModelProvider for Stub {
    fn compact(&self, _: CompactionRequest, _: CancelToken) -> Result<CompactionResponse, String> {
        Err("unused".into())
    }
    fn stream_round(
        &self,
        req: ProviderRequest,
        cancel: CancelToken,
        emit: &mut dyn FnMut(ProviderEvent),
    ) -> Result<(), String> {
        let n = self.step.fetch_add(1, Ordering::SeqCst);
        let case = self.case;
        let mut messages = vec![];
        for it in req.items.iter() {
            if let AgentItem::UserMessage {
                text,
                steered,
                attachments,
                ..
            } = it
            {
                messages.push((text.clone(), *steered, attachments.len()));
            }
        }
        if matches!(case, "steer" | "normalSteer") && n == 1 {
            let correction = messages
                .iter()
                .any(|(t, steered, _)| t == "old correction" && *steered);
            self.started.store(
                if correction == (case == "normalSteer") {
                    3
                } else {
                    4
                },
                Ordering::SeqCst,
            );
        }
        let mut calls = vec![];
        let mut visible = "done";
        let mut reasoning = None;
        let invoke = |id: &str, name: &str, args: JsonValue| ProviderToolCall {
            call_id: id.into(),
            name: name.into(),
            arguments: args,
        };
        let read = |id: &str| invoke(id, "inspect_sheet", json!({"range":"A1"}));
        let write = |id: &str, first: usize, end: usize| {
            invoke(
                id,
                "set_cells",
                json!({"edits":(first..=end).map(|i|json!({"cell":format!("A{i}"),"value":99})).collect::<Vec<_>>()}),
            )
        };
        match (case, n) {
            ("mount" | "sameMount", 0) => {
                emit(ProviderEvent::Failed("synthetic stopped turn".into()));
                return Ok(());
            }
            ("steer" | "normalSteer", 1) => calls.push(invoke("record", "qv_choices", json!({}))),
            ("steer" | "normalSteer", 0) => {
                self.started.store(1, Ordering::SeqCst);
                let t = Instant::now();
                while !cancel.is_cancelled()
                    && self.started.load(Ordering::SeqCst) == 1
                    && t.elapsed() < Duration::from_secs(5)
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                if cancel.is_cancelled() {
                    return Err("cancelled".into());
                }
            }
            ("reasonAfter", 0) => {
                visible = "preparing";
                calls.push(read("read"));
            }
            ("reason", 0) | ("reasonAfter", 1) => {
                visible = "";
                reasoning = Some("synthetic note".to_owned());
            }
            ("sameId" | "diffId", 0) => calls.push(read("call_text_1")),
            ("sameId" | "diffId", 1) => calls.push(write(
                if case == "sameId" {
                    "call_text_1"
                } else {
                    "call_text_2"
                },
                1,
                1,
            )),
            _ => {}
        }
        let finish = if calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        };
        emit(ProviderEvent::Completed {
            response_id: Some(format!("r{n}")),
            visible_text: visible.into(),
            reasoning,
            encrypted_reasoning: None,
            tool_calls: calls,
            parse_errors: Vec::new(),
            finish_reason: Some(finish.into()),
            usage: TokenUsage::default(),
        });
        Ok(())
    }
}
fn qv_drive(a: &mut SheetApp, ctx: &egui::Context, case: &str) {
    let t = Instant::now();
    loop {
        a.drain_ai_host_rpc(ctx);
        a.poll_ai_runtime_events(ctx);
        if let Some(req) = a.ai.pending_approval.as_ref() {
            println!("case={case} approval={}", req.tool_name);
            a.resolve_ai_approval(
                ApprovalDecision::Deny {
                    reason: "declined".into(),
                },
                ctx,
            );
        }
        if !a.ai.busy {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(2));
    }
    let m = a.ai.messages.last().unwrap();
    let tools = m
        .timeline
        .iter()
        .filter_map(|e| {
            if let AiTimelineKind::ToolCall {
                tool_name,
                call_id,
                status,
                output_summary,
                ..
            } = &e.kind
            {
                Some((tool_name, call_id, status, output_summary))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    if matches!(case, "reason" | "reasonAfter") {
        assert!(
            m.error.is_some() && a.ai.runtime_can_retry,
            "{:?}",
            m.content
        );
    }
    if case == "sameId" || case == "diffId" {
        assert_eq!(a.wb.sheets[0].value(0, 0), sheetcore::Value::Number(99.));
        assert_eq!(tools.len(), 2, "{tools:?}");
        assert_ne!(tools[0].1, tools[1].1);
    }
}
#[test]
fn m5p2a_895_reasoning_alone_and_after_tool_are_retryable() {
    session("reason");
    session("reasonAfter");
}
#[test]
fn m5p2a_897_retry_disallowed_after_changing_mounts() {
    session("mount");
    session("sameMount");
}
#[test]
fn m5p2a_910_stop_drops_queued_corrections() {
    session("steer");
    session("normalSteer");
}
#[test]
fn m5p2a_942_consecutive_text_tools_keep_distinct_receipts() {
    session("diffId");
    session("sameId");
}
fn session(case: &'static str) {
    let env = crate::test_env::TestEnv::new("qv-session");
    let ctx = egui::Context::default();
    let before = env.path("before");
    let old = env.path("oldResult");
    let new = env.path("newResult");
    for path in [&before, &old, &new] {
        std::fs::create_dir_all(path).unwrap();
    }
    let mut a = qv_turbo(&ctx);
    a.ai.cfg.execution_mode = AiExecutionMode::Auto;
    for i in 0..50 {
        a.wb.sheets[0].set(i, 0, qv_ncell(7.));
    }
    let _h = tests::RuntimeToolHarness::attach(&mut a, &ctx);
    let (tx, rx) = mpsc::channel();
    a.ai.runtime_rpc_rx = Some(rx);
    let host = Arc::new(UiThreadWorkbookHostPort::new(
        tx,
        Arc::clone(&a.ai.runtime_wake_ctx),
        Arc::clone(&a.ai.runtime_stopping),
        Arc::clone(&a.ai.runtime_bootstrap_snapshot),
    ));
    let router = Arc::new(ToolRouter::new());
    let skills = Arc::new(SkillRegistry::with_builtins());
    register_builtin_tools(&router, skills.clone());
    let observed = Arc::new(AtomicUsize::new(0));
    router.register(Arc::new(AttachmentProbe {
        expect_mount: case == "normalSteer",
        observed: observed.clone(),
    }));
    let stub = Arc::new(Stub {
        case,
        step: AtomicUsize::new(0),
        started: AtomicUsize::new(0),
    });
    let deps = SessionDependencies {
        provider: stub.clone(),
        host,
        router,
        orchestrator: a.ai.runtime_orchestrator.as_ref().unwrap().clone(),
        code_backend: None,
        skills,
        rollout: None,
        system_prompt: "offline".into(),
    };
    a.ai.runtime_session = Some(AgentSession::spawn("qv".into(), deps));
    let mut cfg = TurnConfig {
        approval_policy: ApprovalPolicy::OnRequest,
        ..Default::default()
    };
    cfg.provider.native_tools = !matches!(case, "sameId" | "diffId");
    let uid = a.doc_uid;
    let mut input = UserInput {
        display_text: "first".into(),
        ..Default::default()
    };
    if matches!(case, "mount" | "sameMount") {
        a.ai.add_sandbox_mount_no_scan(uid, before.clone());
        a.ai.set_sandbox_output_dir(uid, Some(old.clone()));
        input.attachments = a.current_attachment_refs();
        input.output_dir = Some(old.clone());
    }
    a.ai.runtime_last_prompt = Some(("first".into(), None));
    a.ai.runtime_session
        .as_ref()
        .unwrap()
        .submit(Op::SubmitTurn {
            turn_id: Some(1),
            input,
            config: cfg.clone(),
        })
        .unwrap();
    if matches!(case, "steer" | "normalSteer") {
        let t = Instant::now();
        while stub.started.load(Ordering::SeqCst) == 0 {
            a.drain_ai_host_rpc(&ctx);
            a.poll_ai_runtime_events(&ctx);
            assert!(t.elapsed() < Duration::from_secs(8));
            std::thread::sleep(Duration::from_millis(2));
        }
        a.ai.add_sandbox_mount_no_scan(uid, before.clone());
        a.steer_ai_turn("old correction".into());
        if case == "normalSteer" {
            stub.started.store(2, Ordering::SeqCst);
        } else {
            a.stop_ai_runtime_turn();
            let handle = a.ai.runtime_session.as_ref().unwrap();
            let t = Instant::now();
            loop {
                if let Ok(e) = handle.recv_event_timeout(Duration::from_millis(100)) {
                    if let EventMsg::TurnCompleted { status, .. } = e.msg {
                        println!("steer firstEnded={status:?}");
                        break;
                    }
                }
                assert!(t.elapsed() < Duration::from_secs(6));
            }
            a.ai.clear_sandbox_mounts();
            a.ai.runtime_turn_view = Some(a.ai_view_now());
            a.ai.busy = true;
            a.ai.runtime_session
                .as_ref()
                .unwrap()
                .submit(Op::SubmitTurn {
                    turn_id: Some(2),
                    input: UserInput {
                        display_text: "independent".into(),
                        ..Default::default()
                    },
                    config: cfg.clone(),
                })
                .unwrap();
        }
    }
    qv_drive(&mut a, &ctx, case);
    if matches!(case, "steer" | "normalSteer") {
        assert_eq!(stub.started.load(Ordering::SeqCst), 3, "{case}");
        assert_eq!(observed.load(Ordering::SeqCst), 1, "{case}");
    }
    if matches!(case, "mount" | "sameMount") {
        if case == "mount" {
            a.ai.remove_sandbox_mount(0);
            a.ai.set_sandbox_output_dir(uid, Some(new.clone()));
        }
        let can = a.can_retry_ai_round();
        let refresh_reason = a.check_runtime_read_drift();
        assert_eq!(
            can,
            case == "sameMount",
            "{case} drift={}",
            refresh_reason.is_some()
        );
    }
    if let Some(h) = a.ai.runtime_session.take() {
        h.stop_and_join();
    }
}
