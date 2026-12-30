#![cfg(test)]

use super::*;
#[test]
fn m5p2a_935_disabled_tools_are_absent_from_both_protocols() {
    let _env = crate::test_env::TestEnv::new("qv-serialization");
    let ep = ProviderEndpoint {
        https: true,
        host: "offline.invalid".into(),
        port: 443,
        request_path: "/v1/chat/completions".into(),
        compact_path: None,
        pin_private_dns: false,
        wire_api: WireApi::ChatCompletions,
    };
    let mut req = ProviderRequest {
        config: ModelProviderConfig::default(),
        wire_api: WireApi::Responses,
        system_prompt: "offline".into(),
        items: vec![AgentItem::UserMessage {
            id: 1,
            text: "check".into(),
            attachments: vec![],
            steered: false,
            images: vec![],
        }]
        .into(),
        tools: vec![ToolDefinition {
            name: "inspect_sheet".into(),
            description: "read".into(),
            parameters: json!({"type":"object"}),
            strict: false,
        }]
        .into(),
        parallel_tool_calls: true,
        previous_response_id: None,
        prompt_cache_key: None,
    };
    for enabled in [false, true] {
        req.config.native_tools = enabled;
        req.wire_api = WireApi::Responses;
        let rb = build_responses_request_body(&req);
        req.wire_api = WireApi::ChatCompletions;
        let cb = build_chat_completions_request_body(&ep, &req, false);
        for body in [rb, cb] {
            assert_eq!(body.get("tools").is_some(), enabled);
            if !enabled {
                assert!(body.get("parallel_tool_calls").is_none());
            }
        }
    }
}
#[test]
fn m5p2a_934_structured_context_survives_switch_to_chat() {
    let _env = crate::test_env::TestEnv::new("qv-serialization");
    let ep = ProviderEndpoint {
        https: true,
        host: "offline.invalid".into(),
        port: 443,
        request_path: "/v1/chat/completions".into(),
        compact_path: None,
        pin_private_dns: false,
        wire_api: WireApi::ChatCompletions,
    };
    let mut req = ProviderRequest {
        config: ModelProviderConfig::default(),
        wire_api: WireApi::Responses,
        system_prompt: "offline".into(),
        items: vec![AgentItem::UserMessage {
            id: 1,
            text: "check".into(),
            attachments: vec![],
            steered: false,
            images: vec![],
        }]
        .into(),
        tools: vec![ToolDefinition {
            name: "inspect_sheet".into(),
            description: "read".into(),
            parameters: json!({"type":"object"}),
            strict: false,
        }]
        .into(),
        parallel_tool_calls: true,
        previous_response_id: None,
        prompt_cache_key: None,
    };
    for has_summary in [false, true] {
        let mut sample = json!({"output":[{"type":"message","role":"user","content":[{"type":"input_text","text":"只改C列"}]}]});
        if has_summary {
            sample["summary"] = json!("只改C列");
        }
        let comp =
            parse_remote_compaction_response(&serde_json::to_vec(&sample).unwrap(), 3).unwrap();
        req.items = comp.replacement_items.unwrap().into();
        req.wire_api = WireApi::Responses;
        let rb = build_responses_request_body(&req);
        req.wire_api = WireApi::ChatCompletions;
        let cb = build_chat_completions_request_body(&ep, &req, false);
        for body in [rb, cb] {
            assert!(body.to_string().contains("只改C列"), "{body}");
        }
    }
}
#[test]
fn m5p2a_934_chat_preserves_the_latest_correction_as_a_separate_message() {
    let _env = crate::test_env::TestEnv::new("compaction-correction");
    let mut window = vec![
        json!({"type":"compaction","summary":format!("{}保留约束","清单".repeat(400))}),
        json!({"role":"user","content":"不要只改C列"}),
        json!({"role":"user","content":"只改C列"}),
    ];
    for large in [false, true] {
        if large {
            window.insert(0, json!({"role":"user","content":"重复".repeat(8000)}));
        }
        let text = chat_compaction_text("摘要缩略", Some(&window));
        assert!(text.ends_with("保留约束\n用户原文: 不要只改C列\n用户原文: 只改C列"));
        assert_eq!(text.contains("截断"), large);
    }
}
#[test]
fn m5p2a_937_bound_final_json_not_just_text() {
    for label in ["tiny", "lines", "plain", "translated"] {
        let payload = match label {
            "tiny" => json!({"ok":true,"data":"ready"}),
            "plain" => json!({"ok":true,"data":"A".repeat(110000)}),
            "lines" => json!({"ok":true,"rows":vec![json!({"cell":"A1","value":"120.00"});4200]}),
            _ => json!({"ok":true,"rows":vec![json!({"cell":"A1","value":"说明\n金额"});4200]}),
        };
        let before = serde_json::to_vec(&payload).unwrap().len();
        let (trimmed, cut) = crate::ai_runtime::orchestrator::truncate_tool_output(payload, 65536);
        assert_eq!(cut, before > 65536);
        assert!(
            serde_json::to_vec(&trimmed).unwrap().len() <= 65536,
            "{label}"
        );
        assert_eq!(trimmed["ok"], true);
    }
}
#[test]
fn m5p2a_895_empty_reasoning_only_round_is_not_a_valid_answer() {
    let _env = crate::test_env::TestEnv::new("qv-frames");
    for kind in ["empty", "note", "read", "write"] {
        let mut c = ChatStreamAssembler::new(false);
        let mut events = vec![];
        let delta = match kind {
            "note" => json!({"reasoning_content":"synthetic"}),
            "read" => {
                json!({"content":r#"<tool_call>{"name":"inspect_sheet","arguments":{"range":"A1"}}</tool_call>"#})
            }
            "write" => {
                json!({"content":r#"<tool_call>{"name":"set_cells","arguments":{"edits":[{"cell":"A1","value":99}]}}</tool_call>"#})
            }
            _ => json!({}),
        };
        c.handle_frame(
            String::new(),
            json!({"choices":[{"delta":delta,"finish_reason":"stop"}]}).to_string(),
            &mut |e| events.push(e),
        )
        .unwrap();
        c.handle_frame(String::new(), "[DONE]".into(), &mut |e| events.push(e))
            .unwrap();
        let ok = c.finish(&mut |e| events.push(e)).is_ok();
        assert_eq!(ok, matches!(kind, "read" | "write"), "{kind}");
    }
    for note in [false, true] {
        let mut r = ResponsesStreamAssembler::new();
        let mut events = vec![];
        if note {
            r.handle_frame(
                String::new(),
                json!({"type":"response.reasoning_summary_text.delta","delta":"synthetic"})
                    .to_string(),
                &mut |e| events.push(e),
            )
            .unwrap();
        }
        r.handle_frame(
            String::new(),
            json!({"type":"response.completed","response":{"output":[]}}).to_string(),
            &mut |e| events.push(e),
        )
        .unwrap();
        assert!(r.finish(&mut |e| events.push(e)).is_err());
    }
}
