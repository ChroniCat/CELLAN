#![cfg(test)]
use super::*;

#[test]
fn m5p2c_855_rebinding_a_failed_conversation_does_not_offer_a_stale_retry() {
    use super::tests::{MockLlmServer, poll_until_done, runtime_app};
    let env = crate::test_env::TestEnv::new("m5p2c_offline_retry");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let server = MockLlmServer::bind();
    let mut app = runtime_app(&ctx, &server.base_url);
    let uid = app.doc_uid;
    let id = app.wb.sheet(0).identity;
    app.start_ai_prompt("read a1".into());
    let (stream, _) = server.accept(&mut app, &ctx);
    MockLlmServer::send_sse(
        stream,
        serde_json::json!({"error":{"message":"temporary failure"}}),
    );
    poll_until_done(&mut app, &ctx);
    assert!(app.can_retry_ai_round_ui());
    let original = app.ai.messages.last().unwrap().error.clone().unwrap();
    app.open_in_new_tab(std::path::PathBuf::new());
    app.poll_ai(&ctx);
    assert_ne!(app.doc_uid, uid);
    app.switch_tab(0);
    app.poll_ai(&ctx);
    assert_eq!((app.doc_uid, app.wb.sheet(0).identity), (uid, id));
    assert!(!app.can_retry_ai_round_ui());
    app.retry_failed_ai_round();
    assert!(!app.ai.busy);
    assert_eq!(
        app.ai.messages.last().unwrap().error.as_ref(),
        Some(&original)
    );
    assert!(
        app.ai.status_hint.contains("重新发送"),
        "{}",
        app.ai.status_hint
    );
}

#[test]
fn m5p2c_899_report_failed_history_rotation_before_normal_completion() {
    use crate::ai_runtime::{
        rollout::RolloutRetentionPolicy,
        traits::{
            CompactionRequest, CompactionResponse, ModelProvider, ProviderEvent, ProviderRequest,
        },
    };
    use std::time::{Duration, Instant};
    struct Stub;
    impl ModelProvider for Stub {
        fn compact(
            &self,
            _: CompactionRequest,
            _: CancelToken,
        ) -> Result<CompactionResponse, String> {
            Err("unused".into())
        }
        fn stream_round(
            &self,
            _: ProviderRequest,
            _: CancelToken,
            emit: &mut dyn FnMut(ProviderEvent),
        ) -> Result<(), String> {
            emit(ProviderEvent::Completed {
                response_id: None,
                visible_text: "done".into(),
                reasoning: None,
                encrypted_reasoning: None,
                tool_calls: Vec::new(),
                parse_errors: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: Default::default(),
            });
            Ok(())
        }
    }
    let env = crate::test_env::TestEnv::new("m5p2c_history_receipt");
    let ctx = egui::Context::default();
    for broken in [false, true] {
        let mut a = SheetApp::new_with_context(&ctx, None);
        let folder = env.path(if broken { "blocked" } else { "control" });
        std::fs::create_dir_all(&folder).unwrap();
        let p = folder.join("rollout-one.jsonl");
        if broken {
            std::fs::create_dir(folder.join(".rollout-one.tmp-open")).unwrap();
        }
        let policy = RolloutRetentionPolicy {
            max_file_bytes: 180,
            ..Default::default()
        };
        let mut rec = RolloutRecorder::open_with_policy("ordinary", p.clone(), policy).unwrap();
        rec.record_item_entry(&AgentItem::UserMessage {
            id: 1,
            text: "seed".into(),
            attachments: vec![],
            steered: false,
            images: vec![],
        })
        .unwrap();
        rec.flush().unwrap();
        let _h = super::tests::RuntimeToolHarness::attach(&mut a, &ctx);
        let (tx, rx) = std::sync::mpsc::channel();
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
        let deps = SessionDependencies {
            provider: Arc::new(Stub),
            host,
            router,
            orchestrator: a.ai.runtime_orchestrator.as_ref().unwrap().clone(),
            code_backend: None,
            skills,
            rollout: Some(Arc::new(std::sync::Mutex::new(rec))),
            system_prompt: "offline".into(),
        };
        a.ai.runtime_session_doc_uid = Some(a.doc_uid);
        a.ai.runtime_session_cfg_sig = Some(a.runtime_session_cfg_sig());
        a.ai.runtime_session = Some(AgentSession::spawn("ordinary".to_owned(), deps));
        a.ai.busy = true;
        a.ai.runtime_session
            .as_ref()
            .unwrap()
            .submit(Op::SubmitTurn {
                turn_id: None,
                input: UserInput {
                    display_text: "ordinary".into(),
                    ..Default::default()
                },
                config: TurnConfig::default(),
            })
            .unwrap();
        let started = Instant::now();
        let mut warnings = 0;
        let notes = loop {
            a.drain_ai_host_rpc(&ctx);
            if let Ok(ev) = a.ai.runtime_session.as_ref().unwrap().try_recv_event() {
                match ev.msg {
                    EventMsg::Warning { code, .. }
                        if code.as_deref() == Some("rollout_write_error") =>
                    {
                        warnings += 1
                    }
                    EventMsg::TurnCompleted {
                        status,
                        completion_notes,
                        final_text,
                        ..
                    } => {
                        assert!(matches!(status, TurnEndStatus::Completed));
                        assert_eq!(final_text, "done");
                        break completion_notes;
                    }
                    _ => {}
                }
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(started.elapsed() < Duration::from_secs(10));
        };
        a.ai.runtime_session.take().unwrap().stop_and_join();
        let read = RolloutRecorder::resume_session(&p).unwrap();
        assert_eq!(
            read.transcript
                .items()
                .iter()
                .any(|it| matches!(it,AgentItem::UserMessage{text,..} if text=="ordinary")),
            !broken
        );
        assert_eq!(warnings, usize::from(broken));
        assert_eq!(notes.iter().any(|msg| msg.contains("会话历史")), broken);
        if broken {
            std::fs::remove_dir(folder.join(".rollout-one.tmp-open")).unwrap();
            let mut resumed =
                RolloutRecorder::open_with_policy("ordinary", p.clone(), policy).unwrap();
            resumed
                .record_item_entry(&AgentItem::UserMessage {
                    id: 3,
                    text: "recovered".into(),
                    attachments: vec![],
                    steered: false,
                    images: vec![],
                })
                .unwrap();
            resumed.flush().unwrap();
            resumed.close().unwrap();
            let after = RolloutRecorder::resume_session(&p).unwrap();
            for expected in ["seed", "recovered"] {
                assert!(after.transcript.items().iter().any(|it| matches!(it,
                    AgentItem::UserMessage{text,..} if text==expected)));
            }
        }
    }
}
