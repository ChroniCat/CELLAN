#![cfg(test)]

use super::*;
#[test]
fn m5p2a_925_environment_mentions_visibility_even_past_sheet_cap() {
    use crate::ai_runtime::traits::SheetMetaSnapshot;
    let _env = crate::test_env::TestEnv::new("qv-delta");
    let mgr = ContextManager::default();
    for idx in [1_usize, 24] {
        let env = WorkbookEnvSnapshot {
            revision: WorkbookRevision::new(7, 1, 1),
            active_sheet_idx: 0,
            active_sheet_name: "S01".into(),
            active_sheet_identity: 10,
            selection_rect: (0, 0, 0, 0),
            selection_a1: "A1".into(),
            sheet_metas: (0..25)
                .map(|i| SheetMetaSnapshot {
                    index: i,
                    identity: 10 + i as u64,
                    name: format!("S{:02}", i + 1),
                    hidden: false,
                    protected: false,
                    used_bounds: None,
                    cell_rev: 1,
                    coord_rev: 1,
                })
                .collect(),
            ..Default::default()
        };
        let mut changed = env.clone();
        changed.sheet_metas[idx].hidden = true;
        let delta = |prev: &WorkbookEnvSnapshot, now: &WorkbookEnvSnapshot| match mgr
            .build_environment_delta_item(1, 1, Some(prev), now, &[])
        {
            Some(AgentItem::EnvironmentContext { content, .. }) => content,
            _ => String::new(),
        };
        let hide = delta(&env, &changed);
        let show = delta(&changed, &env);
        assert_ne!(hide, show);
        for t in [hide, show] {
            assert!(t.contains(&changed.sheet_metas[idx].name), "{t}");
        }
        assert!(delta(&changed, &changed).is_empty());
    }
}
#[test]
fn m5p2a_920_current_turn_image_survives_tool_and_compaction() {
    for case in ["imageRecent", "image", "overBudget"] {
        compact(case);
    }
}
#[test]
fn m5p2a_921_summary_reaches_corrections_and_exports() {
    for case in ["small", "long"] {
        compact(case);
    }
}
fn compact(case: &str) {
    use crate::ai_runtime::protocol::{ToolSource, WireApi};
    use serde_json::json;
    let _env = crate::test_env::TestEnv::new("qv-compaction");
    struct Stub;
    impl ModelProvider for Stub {
        fn compact(
            &self,
            _: CompactionRequest,
            _: CancelToken,
        ) -> Result<CompactionResponse, String> {
            Err("mock remote unavailable".into())
        }
        fn stream_round(
            &self,
            req: ProviderRequest,
            _: CancelToken,
            emit: &mut dyn FnMut(ProviderEvent),
        ) -> Result<(), String> {
            let text = match &req.items[0] {
                AgentItem::UserMessage { text, .. } => text,
                _ => panic!(),
            };
            let correction = text.contains("纠偏标记");
            let exported = text.contains("final-ledger.xlsx");
            let answer = format!(
                "summarized{}{}",
                if correction { "纠偏标记" } else { "" },
                if exported { "final-ledger.xlsx" } else { "" }
            );
            emit(ProviderEvent::Completed {
                response_id: None,
                visible_text: answer,
                reasoning: None,
                encrypted_reasoning: None,
                tool_calls: vec![],
                parse_errors: vec![],
                finish_reason: Some("stop".into()),
                usage: Default::default(),
            });
            Ok(())
        }
    }
    let user = |id, text: &str, image: bool, steered| AgentItem::UserMessage {
        id,
        text: text.into(),
        attachments: vec![],
        steered,
        images: if image {
            vec![ImageAttachment{mime_type:"image/png".into(),base64_data:"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYGD4DwABBAEAX+XDSwAAAABJRU5ErkJggg==".into(),label:"current".into()}]
        } else {
            vec![]
        },
    };
    let pair = |tr: &mut SessionTranscript, i: u64, large: bool, export: bool| {
        let key = format!("c{i}");
        let name = if export {
            "run_python"
        } else {
            "inspect_sheet"
        };
        tr.append(AgentItem::ToolCall {
            id: i,
            call_id: key.clone(),
            name: name.into(),
            arguments: json!({}),
            source: ToolSource::Native,
        });
        tr.append(AgentItem::ToolOutput {
            id: i + 1,
            call_id: key,
            tool_name: name.into(),
            ok: true,
            output: json!({"text":if large{"基本记录".repeat(90)}else{"ok".into()}}),
            summary: "done".into(),
            is_denied: false,
            duration_ms: 0,
            undo_ids: vec![],
            exported_files: if export {
                vec![ExportedFileRecord {
                    host_path: Default::default(),
                    virtual_path: "/output/final-ledger.xlsx".into(),
                    display_name: "final-ledger.xlsx".into(),
                    bytes_written: 5,
                }]
            } else {
                vec![]
            },
        });
    };
    let mut tr = SessionTranscript::new();
    let mut mgr = ContextManager::new(1024);
    mgr.keep_recent_items = 6;
    if matches!(case, "small" | "long") {
        tr.append(user(1, "初始标记", false, false));
        for i in 0..if case == "long" { 30 } else { 2 } {
            pair(&mut tr, 2 + i * 2, true, false);
        }
        tr.append(user(80, "纠偏标记 改按含税口径", false, true));
        pair(&mut tr, 81, false, true);
        for i in 0..3 {
            pair(&mut tr, 90 + i * 2, false, false);
        }
    } else {
        tr.append(AgentItem::EnvironmentContext {
            id: 1,
            turn_id: 1,
            content: "current".into(),
            revision: None,
        });
        tr.append(user(2, "当轮目标", true, false));
        if case == "image" {
            pair(&mut tr, 3, false, false);
        } else if case == "overBudget" {
            for i in 0..9 {
                pair(&mut tr, 3 + i * 2, true, false);
            }
        }
    }
    let cfg = ModelProviderConfig {
        wire_api: WireApi::Responses,
        ..Default::default()
    };
    let count = |items: &[AgentItem]| {
        items
            .iter()
            .filter(|i| matches!(i,AgentItem::UserMessage{images,..} if !images.is_empty()))
            .count()
    };
    let b = count(tr.items());
    let _res = mgr
        .maybe_compact(
            &mut tr,
            &Stub,
            CompactionOptions {
                config: &cfg,
                system_prompt: "offline",
                tool_tokens: 0,
                previous_response_id: None,
                custom_instructions: None,
                force: case != "overBudget",
                keep_recent_override: Some(6),
                deterministic_only: false,
            },
            &CancelToken::new(),
        )
        .unwrap();
    let txt = serde_json::to_string(tr.items()).unwrap();
    assert_eq!(count(tr.items()), b, "{case}");
    if matches!(case, "small" | "long") {
        assert!(
            txt.contains("纠偏标记") && txt.contains("final-ledger.xlsx"),
            "{case}"
        );
    }
}
