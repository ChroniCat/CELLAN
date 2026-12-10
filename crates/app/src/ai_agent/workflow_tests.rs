use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

struct Conversation {
    ctx: egui::Context,
    app: SheetApp,
    listener: TcpListener,
    _env: crate::test_env::TestEnv,
}

impl Conversation {
    fn new() -> Self {
        let env = crate::test_env::TestEnv::new("ai_conversation");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        app.ai.cfg.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        app.ai.cfg.api_key = "local-test".into();
        Self {
            ctx,
            app,
            listener,
            _env: env,
        }
    }

    fn poll_until(&mut self, done: impl Fn(&SheetApp) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(&self.app) {
            self.app.poll_ai(&self.ctx);
            assert!(Instant::now() < deadline, "{}", self.app.ai.status_hint);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn request(&mut self) -> (TcpStream, JsonValue) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match self.listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("{error}"),
            }
            self.app.poll_ai(&self.ctx);
            if self.app.ai.confirmation_label.is_some() {
                self.app.answer_ai_confirmation(true, &self.ctx);
            }
            assert!(Instant::now() < deadline, "{}", self.app.ai.status_hint);
            std::thread::sleep(Duration::from_millis(5));
        };
        stream.set_nonblocking(false).unwrap();
        // Reading the first request can include WinHTTP connection setup. The
        // subsequent workflow assertions keep their independent short deadlines.
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut size = None;
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if !self.app.ai.cfg.has_api_key() {
                assert!(!line.to_ascii_lowercase().starts_with("authorization:"),
                    "免密钥服务不应收到 Authorization 请求头");
            }
            if let Some((key, value)) = line.split_once(':')
                && key.eq_ignore_ascii_case("content-length")
            {
                size = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; size.unwrap()];
        reader.read_exact(&mut body).unwrap();
        let body = serde_json::from_slice(&body).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        (stream, body)
    }
}

fn respond(mut stream: TcpStream, event: JsonValue) {
    let body = format!("data: {event}\n\ndata: [DONE]\n\n");
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
}

fn tool_event(name: &str, args: JsonValue) -> JsonValue {
    json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_unit","type":"function",
        "function":{"name":name,"arguments":args.to_string()}}]},"finish_reason":"tool_calls"}]})
}

fn pending_sheet_request(
    change: JsonValue,
    next: &str,
    args: JsonValue,
) -> (Conversation, SheetApp) {
    let mut chat = Conversation::new();
    let (host, mut guest) = crate::data_reorder::sort_apps_with_baseline(&chat._env, |wb| {
        wb.sheets[0].name = "原表".into();
    });
    guest.ai.cfg = chat.app.ai.cfg.clone();
    guest.ai.cfg.execution_mode = AiExecutionMode::Confirm;
    chat.app = guest;
    chat.app
        .start_ai_prompt("先调整工作表，再继续下一步".into());
    let (first, _) = chat.request();
    let mut event = tool_event("manage_sheet", change);
    event["choices"][0]["delta"]["content"] = json!("工作表已操作成功");
    event["choices"][0]["delta"]["tool_calls"]
        .as_array_mut()
        .unwrap()
        .push(json!({"index":1,"id":"after_sheet","type":"function",
            "function":{"name":next,"arguments":args.to_string()}}));
    respond(first, event);
    chat.poll_until(|app| app.ai.confirmation_label.is_some());
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    chat.poll_until(|app| app.net.as_ref().unwrap().pending_structure());

    // Do not pump either peer's network queue. Local consent is not the
    // authoritative receipt even if the AI gets several frames to continue.
    for _ in 0..3 {
        chat.app.poll_ai(&chat.ctx);
        assert!(chat.app.ai.busy);
        assert!(chat.app.ai.confirmation_label.is_none());
        let message = chat.app.ai.messages.last().unwrap();
        assert!(message.tool_logs.is_empty(), "{message:?}");
        assert!(!message.content.contains("已操作成功"));
        assert!(message.undo_ids.is_empty());
        assert!(
            matches!(chat.listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
        );
    }
    assert_eq!(chat.app.wb.sheets.len(), 1);
    assert_eq!(chat.app.wb.sheet(0).name, "原表");
    assert!(!chat.app.undo.can_undo());
    (chat, host)
}

fn sheet_observation(body: &JsonValue, id: &str) -> JsonValue {
    let mut observations = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool" && m["tool_call_id"] == id);
    let message = observations.next().expect("missing sheet tool result");
    assert!(
        observations.next().is_none(),
        "duplicate tool result for {id}"
    );
    let result: JsonValue = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
    assert!(result.get("pending_room_tx").is_none());
    result
}

#[test]
fn ai_sheet_create_waits_for_host_before_followup_and_undo() {
    use crate::data_reorder::until;
    let (mut chat, mut host) = pending_sheet_request(
        json!({"op":"create","name":"审核表"}),
        "inspect_workbook",
        json!({}),
    );
    until(&mut host, &mut chat.app, |h, g| {
        h.wb.sheets.len() == 2 && g.wb.sheets.len() == 2
    });
    let (second, body) = chat.request();
    let created = sheet_observation(&body, "call_unit");
    assert_eq!(created["ok"], true, "{created}");
    assert_eq!(created["sheet"], "审核表");
    let overview = sheet_observation(&body, "after_sheet");
    assert!(overview["overview"].as_str().unwrap().contains("审核表"));
    assert_eq!(chat.app.wb.sheet(chat.app.sheet_idx).name, "审核表");
    assert_eq!(host.wb.sheet(1).name, "审核表");
    respond(
        second,
        json!({"choices":[{"delta":{"content":"已确认新建审核表"}}]}),
    );
    chat.poll_until(|app| !app.ai.busy);
    assert_eq!(
        chat.app.ai.messages.last().unwrap().undo_ids,
        vec![chat.app.undo.top_undo_id().unwrap()]
    );
    chat.app.undo_last_ai_change();
    until(&mut host, &mut chat.app, |h, g| {
        h.wb.sheets.len() == 1 && g.wb.sheets.len() == 1
    });
    assert_eq!(chat.app.wb.sheet(0).name, "原表");
    assert!(chat.app.ai.messages.last().unwrap().undo_ids.is_empty());
}

#[test]
fn ai_sheet_stop_waits_for_receipt_without_running_followup() {
    let (mut chat, mut host) = pending_sheet_request(
        json!({"op":"create","name":"已提交"}),
        "set_cells",
        json!({"edits":[{"cell":"B3","value":99}]}),
    );
    chat.app.stop_ai_generation();
    chat.app.poll_ai(&chat.ctx);
    assert!(chat.app.ai.busy);
    assert!(chat.app.ai.messages.last().unwrap().undo_ids.is_empty());
    crate::data_reorder::until(&mut host, &mut chat.app, |h, g| {
        h.wb.sheets.len() == 2 && g.wb.sheets.len() == 2
    });
    chat.poll_until(|app| !app.ai.busy);
    assert_eq!(
        chat.app.ai.messages.last().unwrap().undo_ids,
        vec![chat.app.undo.top_undo_id().unwrap()]
    );
    assert!(chat.app.ai.confirmation_label.is_none());
    assert_eq!(chat.app.wb.sheet(1).value(2, 1), Value::Empty);
    assert!(matches!(chat.listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
}

#[test]
fn ai_sheet_rename_rejection_never_reports_success() {
    let (mut chat, mut host) = pending_sheet_request(
        json!({"op":"rename","name":"原表","new_name":"审核表"}),
        "set_cells",
        json!({"edits":[{"cell":"B3","value":99}]}),
    );
    // The host changed its structure policy after the guest's local approval.
    host.wb.protection = Some(sheetcore::protection::WorkbookProtection {
        lock_structure: true,
        ..Default::default()
    });
    crate::data_reorder::until(&mut host, &mut chat.app, |_, g| {
        !g.net.as_ref().unwrap().pending_structure()
    });
    let (second, body) = chat.request();
    let rejected = sheet_observation(&body, "call_unit");
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert_eq!(rejected["error_code"], "room_rejected");
    assert!(!rejected["error"].as_str().unwrap().is_empty());
    let skipped = sheet_observation(&body, "after_sheet");
    assert_eq!(skipped["ok"], false, "{skipped}");
    assert_eq!(skipped["executed"], false);
    respond(
        second,
        json!({"choices":[{"delta":{"content":"重命名未生效"}}]}),
    );
    chat.poll_until(|app| !app.ai.busy);
    for app in [&host, &chat.app] {
        assert_eq!(app.wb.sheet(0).name, "原表");
        assert_eq!(app.wb.sheet(0).value(2, 1), Value::Empty);
        assert!(!app.undo.can_undo());
    }
    assert!(chat.app.ai.messages.last().unwrap().undo_ids.is_empty());
}

#[test]
fn ai_keyless_local_model_profiles_all_rows_after_sample() {
    let mut chat = Conversation::new();
    chat.app.ai.cfg.api_key.clear();
    let sh = chat.app.wb.sheet_mut(0);
    for (row, number) in [(1, 10.), (2, -1.), (4_001, 90.)] {
        sh.set(
            row,
            0,
            Cell {
                value: Value::Number(number),
                formula: None,
            },
        );
    }
    sh.set(
        0,
        0,
        Cell {
            value: Value::Text("金额".into()),
            formula: None,
        },
    );
    chat.app.start_ai_prompt("对金额做列统计".into());
    let (first, body) = chat.request();
    assert!(
        body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "profile_columns")
    );
    respond(
        first,
        tool_event(
            "profile_columns",
            json!({"range":"A1:A4002","header":true,"mode":"sample"}),
        ),
    );
    let (second, sampled) = chat.request();
    let observation = |body: &JsonValue| {
        serde_json::from_str::<JsonValue>(
            body["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap(),
        )
        .unwrap()
    };
    let sample = observation(&sampled);
    assert_eq!(sample["truncated"], true);
    assert_eq!(sample["scanned_rows"], 4_000);
    assert_eq!(sample["columns"][0]["sum"], 9.0);
    respond(
        second,
        tool_event(
            "profile_columns",
            json!({"range":"A1:A4002","header":true,"mode":"exact"}),
        ),
    );
    let (third, exact) = chat.request();
    let stats = observation(&exact);
    assert_eq!(stats["truncated"], false);
    assert_eq!(stats["columns"][0]["sum"], 99.0);
    assert_eq!(stats["columns"][0]["mean"], 33.0);
    assert_eq!(stats["columns"][0]["blank"], 3998);
    respond(third, json!({"choices":[{"delta":{"content":"99"}}]}));
    chat.poll_until(|app| !app.ai.busy);
}

#[test]
fn ai_workbook_tools_run_through_approved_model_calls_and_undo() {
    let mut chat = Conversation::new();
    let sh = chat.app.wb.sheet_mut(0);
    for (row, name, amount) in [
        (0, "部门", Value::Text("金额".into())),
        (1, "甲", Value::Number(18.)),
        (2, "乙", Value::Number(24.)),
    ] {
        sh.set(
            row,
            0,
            Cell {
                value: Value::Text(name.into()),
                formula: None,
            },
        );
        sh.set(
            row,
            1,
            Cell {
                value: amount,
                formula: None,
            },
        );
    }
    for (tool, args) in [
        (
            "manage_chart",
            json!({"range":"A1:B3","operation":"create","kind":"column","title":"按部门"}),
        ),
        (
            "manage_pivot",
            json!({"range":"A1:B3","operation":"create","group_column":1,"value_column":2,"destination":"F1"}),
        ),
        (
            "set_filter",
            json!({"range":"A1:B3","operation":"values","column":"A","values":["甲"]}),
        ),
        (
            "set_conditional_format",
            json!({"range":"B2:B3","operation":"data_bar","high_color":"#88AB00"}),
        ),
        (
            "set_validation",
            json!({"range":"D2:D3","kind":"list","items":["甲","乙"]}),
        ),
        (
            "edit_structure",
            json!({"range":"B2","operation":"insert_rows"}),
        ),
    ] {
        chat.app.start_ai_prompt(format!("执行 {tool}"));
        let (first, body) = chat.request();
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["function"]["name"] == tool)
        );
        respond(first, tool_event(tool, args));
        chat.poll_until(|app| app.ai.confirmation_label.is_some());
        let diff = chat.app.ai.pending_preview.as_ref().unwrap();
        assert!(!diff.rects.is_empty() && !diff.cells.is_empty(), "{tool}");
        chat.app.answer_ai_confirmation(true, &chat.ctx);
        let (second, body) = chat.request();
        let msg = body["messages"].as_array().unwrap().last().unwrap();
        let result: JsonValue = serde_json::from_str(msg["content"].as_str().unwrap()).unwrap();
        assert_eq!(result["ok"], true, "{tool} failed: {result}");
        respond(second, json!({"choices":[{"delta":{"content":"已执行"}}]}));
        chat.poll_until(|app| !app.ai.busy);
        assert!(
            !chat.app.ai.messages.last().unwrap().undo_ids.is_empty(),
            "{tool}"
        );
        chat.app.undo_last_ai_change();
        assert_eq!(chat.app.wb.sheet(0).value(1, 0), Value::Text("甲".into()));
    }
}

#[test]
fn ai_profile_source_changes_block_dependent_writes() {
    let mut chat = Conversation::new();
    chat.app.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(1.),
            formula: None,
        },
    );
    chat.app.start_ai_prompt("先读取 A 列".into());
    let (first, _) = chat.request();
    respond(
        first,
        tool_event(
            "profile_columns",
            json!({"range":"A1:A4002","mode":"exact"}),
        ),
    );
    let (second, _) = chat.request();
    chat.app.wb.sheet_mut(0).set(
        2,
        0,
        Cell {
            value: Value::Number(7.),
            formula: None,
        },
    );
    chat.app.doc_gen += 1;
    respond(
        second,
        tool_event("set_cells", json!({"edits":[{"cell":"B1","value":5}]})),
    );
    chat.poll_until(|app| !app.ai.busy);
    assert_eq!(chat.app.wb.sheet(0).value(0, 1), Value::Empty);
    assert!(
        chat.app
            .ai
            .messages
            .last()
            .unwrap()
            .error
            .as_deref()
            .unwrap()
            .contains("列统计来源")
    );
}

#[test]
fn ai_prepared_pivot_rechecks_distant_source_and_live_protection() {
    for lock_after_preview in [false, true] {
        let mut chat = Conversation::new();
        let sh = chat.app.wb.sheet_mut(0);
        for (r, dimension, amount) in [
            (0, "部门", Value::Text("金额".into())),
            (1, "采购", Value::Number(11.0)),
            (5000, "采购", Value::Number(24.0)),
        ] {
            sh.set(
                r,
                0,
                Cell {
                    value: Value::Text(dimension.into()),
                    formula: None,
                },
            );
            sh.set(
                r,
                1,
                Cell {
                    value: amount,
                    formula: None,
                },
            );
        }
        chat.app.start_ai_prompt("按部门汇总".into());
        let (first, _) = chat.request();
        respond(
            first,
            tool_event(
                "manage_pivot",
                json!({
                    "range":"A1:B5001","operation":"create","value_column":2,"group_column":1,"destination":"F1"
                }),
            ),
        );
        chat.poll_until(|app| app.ai.confirmation_label.is_some());
        assert!(chat.app.wb.pivots.is_empty());
        if lock_after_preview {
            chat.app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection {
                sheet: true,
                ..Default::default()
            });
        } else {
            chat.app.wb.sheet_mut(0).set(
                5000,
                1,
                Cell {
                    value: Value::Number(71.0),
                    formula: None,
                },
            );
            chat.app.doc_gen += 1;
        }
        chat.app.answer_ai_confirmation(true, &chat.ctx);
        if lock_after_preview {
            let (second, body) = chat.request();
            let tool_message = body["messages"].as_array().unwrap().last().unwrap();
            let result: JsonValue =
                serde_json::from_str(tool_message["content"].as_str().unwrap()).unwrap();
            assert_eq!(result["ok"], false);
            respond(second, json!({"choices":[{"delta":{"content":"未修改"}}]}));
        }
        chat.poll_until(|app| !app.ai.busy);
        assert!(chat.app.wb.pivots.is_empty());
        assert!(chat.app.ai.messages.last().unwrap().undo_ids.is_empty());
    }
}

#[test]
fn ai_manual_refresh_uses_existing_pivot_and_calculated_source_values() {
    let mut chat = Conversation::new();
    let sh = chat.app.wb.sheet_mut(0);
    for (r, category, number) in [
        (0, "部门", Value::Text("金额".into())),
        (1, "采购", Value::Number(11.0)),
    ] {
        sh.set(
            r,
            0,
            Cell {
                value: Value::Text(category.into()),
                formula: None,
            },
        );
        sh.set(
            r,
            1,
            Cell {
                value: number,
                formula: None,
            },
        );
    }
    let sheet = chat.app.wb.sheet(0).name.clone();
    let args = json!({"sheet":sheet,"range":"A1:B2","operation":"create","group_column":1,"value_column":2,"destination":"F1"});
    let (_, initial) = chat.app.ai_workbook_command("manage_pivot", &args);
    assert_eq!(initial["ok"], true);
    let (_, chart) = chat.app.ai_workbook_command(
        "manage_chart",
        &json!({
            "sheet":sheet,"range":"A1:B2","operation":"create","kind":"line","title":"采购金额"
        }),
    );
    assert_eq!(chart["ok"], true);
    chat.app.doc.calc.manual_calc = true;
    chat.app.wb.calc_manual = true;
    chat.app.wb.calc_pending = true;
    chat.app.wb.sheet_mut(0).set(
        1,
        1,
        Cell {
            value: Value::Number(0.),
            formula: Some("18+19".into()),
        },
    );
    chat.app.doc_gen += 1;
    chat.app.start_ai_prompt("刷新已有透视表".into());
    let (first, _) = chat.request();
    respond(
        first,
        tool_event(
            "manage_pivot",
            json!({"sheet":sheet,"operation":"refresh","range":"F1"}),
        ),
    );
    chat.poll_until(|app| app.ai.confirmation_label.is_some());
    assert!(
        chat.app
            .ai
            .pending_preview
            .as_ref()
            .unwrap()
            .cells
            .iter()
            .any(|(_, _, _, v)| v.contains("37"))
    );
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    let (second, body) = chat.request();
    let result: JsonValue = serde_json::from_str(
        body["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(result["ok"], true, "{result}");
    respond(second, json!({"choices":[{"delta":{"content":"已刷新"}}]}));
    chat.poll_until(|app| !app.ai.busy);
    let rect = chat.app.wb.pivots[0].rect;
    assert!(
        chat.app
            .wb
            .sheet(0)
            .iter_rect(rect)
            .any(|(_, c)| c.value == Value::Number(37.0))
    );
    chat.app.wb.calc_pending = true;
    chat.app.start_ai_prompt("重命名已有图表".into());
    let (first, _) = chat.request();
    respond(
        first,
        tool_event(
            "manage_chart",
            json!({
                "sheet":sheet,"operation":"update","range":"A1","target":"采购金额","title":"本期采购"
            }),
        ),
    );
    chat.poll_until(|app| app.ai.confirmation_label.is_some());
    assert_eq!(chat.app.wb.sheet(0).charts[0].title, "采购金额");
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    let (second, _) = chat.request();
    assert_eq!(chat.app.wb.sheet(0).charts[0].title, "本期采购");
    respond(
        second,
        json!({"choices":[{"delta":{"content":"已重命名"}}]}),
    );
    chat.poll_until(|app| !app.ai.busy);
}

#[test]
fn ai_private_endpoint_requires_exact_opt_in_and_legacy_keys_migrate() {
    let env = crate::test_env::TestEnv::new("ai_private_endpoint");
    let path = env.path("ai.ini");
    std::fs::write(&path, "api_key=local-legacy-secret\nmodel=test\n").unwrap();
    let mut cfg = AiConfig::load_from(&path);
    assert_eq!(cfg.api_key, "local-legacy-secret");
    let disk = std::fs::read_to_string(path).unwrap();
    assert!(!disk.contains("local-legacy-secret"));
    assert!(disk.contains("api_key=dpapi:"));
    cfg.api_key.clear();
    cfg.base_url = "http://192.168.1.16:8000/v1".into();
    assert!(cfg.endpoint().is_err());
    cfg.trusted_lan_endpoint = cfg.base_url.clone();
    assert!(cfg.endpoint().is_ok());
    cfg.api_key = "remote-credential".into();
    assert!(cfg.endpoint().is_err());
    cfg.api_key.clear();
    cfg.base_url = "http://192.168.1.17:8000/v1".into();
    assert!(cfg.endpoint().is_err());
    cfg.base_url = "http://203.0.113.1/v1".into();
    cfg.trusted_lan_endpoint = cfg.base_url.clone();
    assert!(cfg.endpoint().is_err());
    cfg.base_url = "http://[::1]:11434/v1".into();
    assert!(cfg.endpoint().is_ok());
}

#[test]
fn ai_diff_matches_sort_key_and_relative_fill_results() {
    let mut chat = Conversation::new();
    let sh = chat.app.wb.sheet_mut(0);
    for (r, c, v) in [(0, 0, 1.), (1, 0, 2.), (0, 1, 11.), (1, 1, 6.)] {
        sh.set(
            r,
            c,
            Cell {
                value: Value::Number(v),
                formula: None,
            },
        );
    }
    let mut sort = ToolCallSpec {
        name: "data_operation".into(),
        arguments: json!({"range":"A1:B2","key_column":"B","op":"sort_asc"}),
    };
    chat.app.stage_ai_confirmation(&mut sort).unwrap().unwrap();
    let diff = chat.app.build_ai_pending_preview(&sort).unwrap();
    assert!(diff.cells.contains(&(0, 0, "1".into(), "2".into())));
    assert!(diff.cells.contains(&(0, 1, "11".into(), "6".into())));
    let _ = chat.app.execute_ai_tool(&sort, &chat.ctx);
    for (r, c, _, new) in diff.cells {
        assert_eq!(chat.app.wb.sheet(0).value(r, c).display(), new);
    }
    sort.arguments["key_column"] = json!("C");
    assert!(chat.app.stage_ai_confirmation(&mut sort).is_err());
    let fill = ToolCallSpec {
        name: "fill_formula_range".into(),
        arguments: json!({"range":"A1:A3","top_left_formula":"=$B1+1"}),
    };
    let diff = chat.app.build_ai_pending_preview(&fill).unwrap();
    assert!(diff.cells.contains(&(2, 0, String::new(), "=$B3+1".into())));
    let _ = chat.app.execute_ai_tool(&fill, &chat.ctx);
    for (r, c, _, new) in diff.cells {
        assert_eq!(
            format!("={}", chat.app.wb.sheet(0).formula_of(r, c).unwrap()),
            new
        );
    }
}

#[test]
fn ai_preview_pins_the_blank_target_and_shows_typed_value_and_final_style() {
    let mut chat = Conversation::new();
    chat.app.add_sheet();
    chat.app.sheet_idx = 0;
    let sheet = chat.app.wb.sheet(0).name.clone();
    let mut blank = ToolCallSpec {
        name: "set_cells".into(),
        arguments: json!({"edits":[{"cell":"B2","value":"1","font_hex":"#ABCDEF"},{"cell":"B2","font_hex":null}]}),
    };
    chat.app.stage_ai_confirmation(&mut blank).unwrap().unwrap();
    assert_eq!(blank.arguments["sheet"], sheet);
    chat.app.sheet_idx = 1;
    let preview = chat.app.build_ai_pending_preview(&blank).unwrap();
    assert_eq!(preview.sheet_idx, 0);
    assert!(preview.cells[0].3.starts_with("'1"));
    assert!(preview.cells[0].3.contains("#ABCDEF"));
    let _ = chat.app.execute_ai_tool(&blank, &chat.ctx);
    let first = chat.app.wb.sheet(0);
    assert_eq!(first.value(1, 1), Value::Text("1".into()));
    assert_eq!(
        chat.app.wb.styles.get(first.style_of(1, 1)).color,
        [171, 205, 239]
    );
    assert_eq!(chat.app.wb.sheet(1).value(1, 1), Value::Empty);
    let mut numeric = ToolCallSpec {
        name: "set_cells".into(),
        arguments: json!({"sheet":sheet,"edits":[{"cell":"B2","value":1,"font_hex":"#abcdef"}]}),
    };
    chat.app
        .stage_ai_confirmation(&mut numeric)
        .unwrap()
        .unwrap();
    assert_eq!(
        chat.app.build_ai_pending_preview(&numeric).unwrap().cells,
        vec![(1, 1, "'1".into(), "1".into())]
    );
}

#[test]
fn ai_stop_then_send_excludes_abandoned_prompt() {
    let mut chat = Conversation::new();
    chat.app.start_ai_prompt("first abandoned question".into());
    let (_stalled, _) = chat.request();
    chat.app.stop_ai_generation();
    chat.app.start_ai_prompt("second live question".into());
    let (second, body) = chat.request();
    assert!(!body.to_string().contains("first abandoned question"));
    assert!(body.to_string().contains("second live question"));
    respond(
        second,
        json!({"choices":[{"delta":{"content":"第二条已送达"}}]}),
    );
    chat.poll_until(|app| !app.ai.busy);
    assert_eq!(chat.app.ai.messages.last().unwrap().content, "第二条已送达");
}

#[test]
fn ai_retry_retains_tool_results_and_undo_ids() {
    let mut chat = Conversation::new();
    chat.app.start_ai_prompt("填写 A1".into());
    let (first, _) = chat.request();
    respond(
        first,
        tool_event("set_cells", json!({"edits":[{"cell":"A1","value":17}]})),
    );
    chat.poll_until(|app|app.ai.confirmation_label.is_some());
    assert_eq!(chat.app.wb.sheet(0).value(0,0),Value::Empty);
    assert!(chat.app.ai.pending_preview.as_ref().unwrap().cells.contains(&(0,0,String::new(),"17".into())));
    chat.app.answer_ai_confirmation(true,&chat.ctx);
    let (second, before_retry) = chat.request();
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Number(17.0));
    let ids = chat.app.ai.messages.last().unwrap().undo_ids.clone();
    assert_eq!(ids.len(), 1);
    respond(second, json!({"error":{"message":"本次推理暂时失败"}}));
    chat.poll_until(|app| !app.ai.busy);
    assert!(chat.app.ai.messages.last().unwrap().error.is_some());
    assert!(chat.app.can_retry_ai_round());
    chat.app.retry_failed_ai_round();
    let (third, after_retry) = chat.request();
    assert_eq!(after_retry["messages"], before_retry["messages"]);
    respond(
        third,
        json!({"choices":[{"delta":{"content":"A1 已填写"}}]}),
    );
    chat.poll_until(|app| !app.ai.busy);
    assert_eq!(chat.app.ai.messages.last().unwrap().undo_ids, ids);
    assert_eq!(chat.app.ai.messages.len(), 2);
    chat.app.undo_last_ai_change();
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Empty);
}

#[test]
fn ai_first_manual_inspection_recalculates_if_precedent_changes() {
    let mut chat = Conversation::new();
    chat.app.doc.calc.manual_calc = true;
    chat.app.wb.calc_manual = true;
    let input = |n| Cell { value: Value::Number(n), formula: None };
    chat.app.wb.sheet_mut(0).set(0, 0, input(1.0));
    chat.app.wb.sheet_mut(0).set(0, 1, Cell {
        value: Value::Empty,
        formula: Some("A1*2".into()),
    });
    chat.app.fast_recalc_cells(&[(0, 0, 0), (0, 0, 1)]);
    chat.app.start_ai_prompt("读取 B1".into());
    let (first, _) = chat.request();
    respond(first, tool_event("inspect_sheet", json!({"range":"B1"})));
    chat.poll_until(|app| app.ai.status_hint.starts_with("正在核对表格计算结果"));

    chat.app.wb.sheet_mut(0).set(0, 0, input(3.0));
    chat.app.fast_recalc_cells(&[(0, 0, 0)]);
    chat.app.doc_gen += 1;
    let (second, request) = chat.request();
    let observation = request["messages"].as_array().unwrap().last().unwrap();
    let result: JsonValue = serde_json::from_str(observation["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["cells"][0]["value"], "6");
    assert_eq!(chat.app.wb.sheet(0).value(0, 1), Value::Empty);
    respond(second, json!({"choices":[{"delta":{"content":"B1 是 6"}}]}));
    chat.poll_until(|app| !app.ai.busy);
}

#[test]
fn ai_write_samples_follow_the_written_sheet_after_reordering() {
    let mut chat = Conversation::new();
    let target = chat.app.wb.sheet(0).name.clone();
    chat.app.add_sheet();
    let number = |n| Cell { value: Value::Number(n), formula: None };
    chat.app.wb.sheet_mut(1).set(0, 0, number(80.0));
    for row in 0..1300 {
        chat.app.wb.sheet_mut(0).set(row, 4, number(10.0));
    }
    chat.app.start_ai_prompt("填入序列并核对".into());
    let (first, _) = chat.request();
    respond(first, tool_event("fill_formula_range", json!({
        "sheet": target, "range":"A1", "top_left_formula":"=SEQUENCE(2)"
    })));
    chat.poll_until(|app| app.ai.confirmation_label.is_some());
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    chat.poll_until(|app| app.ai.status_hint.starts_with("正在核对表格计算结果"));

    chat.app.move_sheet(0, 1);
    assert_eq!(chat.app.wb.sheet(1).name, target);
    let (second, request) = chat.request();
    let observation = request["messages"].as_array().unwrap().last().unwrap();
    let result: JsonValue = serde_json::from_str(observation["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["samples"][0]["value"], "1");
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Number(80.0));
    respond(second, json!({"choices":[{"delta":{"content":"已核对"}}]}));
    chat.poll_until(|app| !app.ai.busy);
}

#[test]
fn ai_workbook_data_is_returned_only_after_a_real_tool_call() {
    let mut chat = Conversation::new();
    chat.app.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Text("sample-only-from-workbook".into()),
            formula: None,
        },
    );
    chat.app.start_ai_prompt("查看表格".into());
    let (first, opening) = chat.request();
    assert!(!opening.to_string().contains("sample-only-from-workbook"));
    assert!(
        opening["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["tool_calls"].is_null() && m["role"] != "tool")
    );
    respond(first, tool_event("inspect_workbook", json!({})));
    let (second, followup) = chat.request();
    let messages = followup["messages"].as_array().unwrap();
    let observation = messages.last().unwrap();
    assert_eq!(observation["role"], "tool");
    assert_eq!(observation["tool_call_id"], "call_unit");
    assert!(
        observation["content"]
            .as_str()
            .unwrap()
            .contains("sample-only-from-workbook")
    );
    respond(second, json!({"choices":[{"delta":{"content":"已读取"}}]}));
    chat.poll_until(|app| !app.ai.busy);

    chat.app.start_ai_prompt("谢谢".into());
    let (third, next_turn) = chat.request();
    assert!(!next_turn.to_string().contains("sample-only-from-workbook"));
    respond(third, json!({"choices":[{"delta":{"content":"不客气"}}]}));
    chat.poll_until(|app| !app.ai.busy);
}

#[test]
fn ai_clear_waits_for_approval_and_uses_displayed_selection() {
    let mut chat = Conversation::new();
    for col in [0, 1] {
        chat.app.wb.sheet_mut(0).set(
            0,
            col,
            Cell {
                value: Value::Number(8.0),
                formula: None,
            },
        );
    }
    chat.app.start_ai_prompt("清空当前单元格".into());
    let (first, _) = chat.request();
    respond(
        first,
        tool_event("data_operation", json!({"op":"clear_contents"})),
    );
    chat.poll_until(|app| app.ai.confirmation_label.is_some());
    assert!(
        chat.app
            .ai
            .confirmation_label
            .as_deref()
            .unwrap()
            .contains("A1:A1")
    );
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Number(8.0));
    chat.app.sel = (0, 1);
    chat.app.sel_end = (0, 1);
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    let (second, _) = chat.request();
    respond(second, json!({"choices":[{"delta":{"content":"已清空"}}]}));
    chat.poll_until(|app| !app.ai.busy);
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(chat.app.wb.sheet(0).value(0, 1), Value::Number(8.0));
}

#[test]
fn ai_rejected_or_stale_approval_preserves_cells() {
    let number = |n| Cell {
        value: Value::Number(n),
        formula: None,
    };
    // (edit made while the card is open, approved, expected A1 afterwards)
    for (edit, approved, expected) in [
        (None, false, Value::Number(8.0)),
        (Some((0, 0, 9.0)), true, Value::Number(9.0)),
        (Some((4, 2, 1.0)), true, Value::Empty),
    ] {
        let mut chat = Conversation::new();
        chat.app.wb.sheet_mut(0).set(0, 0, number(8.0));
        chat.app.start_ai_prompt("清空 A1".into());
        let (first, _) = chat.request();
        respond(
            first,
            tool_event(
                "data_operation",
                json!({"op":"clear_contents","range":"A1"}),
            ),
        );
        chat.poll_until(|app| app.ai.confirmation_label.is_some());
        if let Some((row, col, n)) = edit {
            // A collaborator or the user edits a cell before the card is answered.
            chat.app.wb.sheet_mut(0).set(row, col, number(n));
            chat.app.doc_gen += 1;
        }
        chat.app.answer_ai_confirmation(approved, &chat.ctx);
        if expected == Value::Empty {
            // Only the approved target matters: an unrelated edit does not cancel it.
            let (next, _) = chat.request();
            respond(next, json!({"choices":[{"delta":{"content":"已清空"}}]}));
            chat.poll_until(|app| !app.ai.busy);
            assert_eq!(chat.app.wb.sheet(0).value(4, 2), Value::Number(1.0));
        } else {
            assert!(!chat.app.ai.busy);
        }
        assert_eq!(chat.app.wb.sheet(0).value(0, 0), expected);
        if approved && expected != Value::Empty {
            let error = chat.app.ai.messages.last().unwrap().error.clone().unwrap();
            assert!(error.contains("变化"), "{error}");
        }
    }
}

#[test]
fn ai_reports_invalid_call_to_model_and_breaks_no_progress_loop() {
    let mut chat = Conversation::new();
    chat.app.start_ai_prompt("读取 A1".into());
    let (first, _) = chat.request();
    let mut invalid = tool_event("inspect_sheet", json!({"range":"A1"}));
    invalid["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"] = json!("{");
    respond(first, invalid);

    // Rounds 2..=5 repeat identical inspect_sheet("A1") 4 times -> nudge injected before round 6.
    // Rounds 6..=7 ignore the nudge and repeat again -> loop circuit breaker trips cleanly.
    let mut saw_nudge = false;
    for round in 2..=7usize {
        let (stream, request) = chat.request();
        let messages = request["messages"].as_array().unwrap();
        if round == 2 {
            let repair = messages.last().unwrap();
            assert!(repair["content"].as_str().unwrap().contains("解析失败"));
            // Some chat templates reject a system message anywhere but first.
            assert_eq!(repair["role"], "user");
            assert!(messages.iter().skip(1).all(|m| m["role"] != "system"));
        } else if round == 6 {
            let nudge = messages.last().unwrap();
            assert_eq!(nudge["role"], "user");
            assert!(nudge["content"].as_str().unwrap().contains("重复"));
            assert!(messages.iter().skip(1).all(|m| m["role"] != "system"));
            saw_nudge = true;
        } else {
            assert_eq!(messages.last().unwrap()["role"], "tool");
        }
        respond(stream, tool_event("inspect_sheet", json!({"range":"A1"})));
    }
    chat.poll_until(|app| !app.ai.busy);
    assert!(saw_nudge, "loop detector should nudge before breaking");
    let err = chat.app.ai.messages.last().unwrap().error.as_deref().unwrap();
    assert!(err.contains("死循环") || err.contains("重复"), "{err}");
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Empty);
    assert!(!chat.app.can_retry_ai_round());
}

#[test]
fn ai_text_only_gateway_can_resume_an_existing_tool_round() {
    let mut chat = Conversation::new();
    chat.app.start_ai_prompt("写入 A1 后核对".into());
    let (first, _) = chat.request();
    respond(
        first,
        tool_event(
            "set_cells",
            json!({"edits":[{"cell":"A1","value":"text-mode-observation"}]}),
        ),
    );
    let (mut rejected, _) = chat.request();
    let error = r#"{"error":{"message":"model does not support tools"}}"#;
    write!(
        rejected,
        "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{error}",
        error.len()
    )
    .unwrap();
    drop(rejected);
    chat.poll_until(|app| !app.ai.busy);
    let ids = chat.app.ai.messages.last().unwrap().undo_ids.clone();
    assert_eq!(ids.len(), 1);
    assert!(chat.app.ai.status_hint.contains("原生工具调用"));

    let mut cfg = chat.app.ai.cfg.clone();
    cfg.native_tools = false;
    chat.app.ai.update_retry_tool_protocol(&cfg);
    chat.app.ai.cfg = cfg;
    assert!(chat.app.can_retry_ai_round());
    chat.app.retry_failed_ai_round();
    let (third, text_request) = chat.request();
    assert!(text_request.get("tools").is_none());
    let messages = text_request["messages"].as_array().unwrap();
    assert!(
        messages
            .iter()
            .all(|m| m["role"] != "tool" && m.get("tool_calls").is_none())
    );
    assert!(messages.iter().any(|m| {
        m["role"] == "assistant"
            && m["content"]
                .as_str()
                .unwrap()
                .contains("text-mode-observation")
    }));
    assert!(!messages.iter().any(|m| {
        m["role"] != "assistant"
            && m["content"]
                .as_str()
                .unwrap()
                .contains("text-mode-observation")
    }));
    let tag = r#"<tool_call>{"name":"inspect_sheet","arguments":{"range":"A1"}}</tool_call>"#;
    respond(third, json!({"choices":[{"delta":{"content":tag}}]}));
    let (last, followup) = chat.request();
    assert!(followup.get("tools").is_none());
    assert_eq!(
        followup["messages"].as_array().unwrap().last().unwrap()["role"],
        "user"
    );
    respond(last, json!({"choices":[{"delta":{"content":"已核对"}}]}));
    chat.poll_until(|app| !app.ai.busy);
    assert_eq!(chat.app.ai.messages.last().unwrap().undo_ids, ids);
    assert_eq!(chat.app.ai.messages.last().unwrap().content, "已核对");
}

#[test]
fn ai_executes_multi_step_workflow_beyond_sixty_four_rounds() {
    let mut chat = Conversation::new();
    chat.app.start_ai_prompt("分 70 步依次写入单元格".into());
    for step in 0..70u32 {
        let (stream, _) = chat.request();
        let addr = cell_name(step, 0);
        respond(
            stream,
            tool_event("set_cells", json!({"edits":[{"cell":addr,"value":step + 1}]})),
        );
    }
    let (final_stream, _) = chat.request();
    respond(
        final_stream,
        json!({"choices":[{"delta":{"content":"70 步全部完成"}}]}),
    );
    chat.poll_until(|app| !app.ai.busy);
    let last = chat.app.ai.messages.last().unwrap();
    assert!(last.error.is_none(), "error: {:?}", last.error);
    assert_eq!(last.content, "70 步全部完成");
    assert_eq!(last.tool_logs.len(), 70);
    for step in 0..70u32 {
        assert_eq!(
            chat.app.wb.sheet(0).value(step, 0),
            Value::Number(f64::from(step + 1))
        );
    }
    chat.app.undo_last_ai_change();
    for step in 0..70u32 {
        assert_eq!(chat.app.wb.sheet(0).value(step, 0), Value::Empty);
    }
}

#[test]
fn ai_context_overflow_400_triggers_automatic_compaction_and_recovers() {
    let mut chat = Conversation::new();
    // Seed large text cells so tool observations carry substantial payload.
    let big = "财报明细数据".repeat(250);
    for r in 0..6u32 {
        chat.app.wb.sheet_mut(0).set(
            r,
            0,
            Cell {
                value: Value::Text(format!("R{r}:{big}").into()),
                formula: None,
            },
        );
    }
    chat.app.start_ai_prompt("依次检查各行并在 B1 写入完成".into());
    for r in 0..6u32 {
        let (stream, _) = chat.request();
        let range = format!("A{}:A{}", r + 1, r + 1);
        respond(stream, tool_event("inspect_sheet", json!({"range": range})));
    }

    // Round 7 hits HTTP 400 context_length_exceeded from a smaller-window server.
    let (mut overflow_stream, before_req) = chat.request();
    let before_len = before_req.to_string().len();
    let err_body = r#"{"error":{"message":"This model's maximum context length is 32768 tokens. context_length_exceeded"}}"#;
    write!(
        overflow_stream,
        "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
        err_body.len()
    )
    .unwrap();
    drop(overflow_stream);

    // Harness automatically compacts older observations and retries the same round seamlessly.
    let (retry_stream, after_req) = chat.request();
    let after_len = after_req.to_string().len();
    assert!(
        after_len < before_len,
        "auto-compacted retry request should shrink: before={before_len}, after={after_len}"
    );
    respond(
        retry_stream,
        tool_event("set_cells", json!({"edits":[{"cell":"B1","value":"ok"}]})),
    );
    let (final_stream, _) = chat.request();
    respond(
        final_stream,
        json!({"choices":[{"delta":{"content":"已自动压缩上下文并完成写入"}}]}),
    );
    chat.poll_until(|app| !app.ai.busy);
    let last = chat.app.ai.messages.last().unwrap();
    assert!(last.error.is_none(), "error: {:?}", last.error);
    assert_eq!(last.content, "已自动压缩上下文并完成写入");
    assert_eq!(chat.app.wb.sheet(0).value(0, 1), Value::Text("ok".into()));
}

#[test]
fn ai_large_data_operation_completes_asynchronously_without_false_conflict_and_supports_undo() {
    let mut chat = Conversation::new();
    // 6,000 × 4 = 24,000 cells (> ASYNC_REORDER_CELLS = 20,000), triggering background run_reorder!
    let sh = chat.app.wb.sheet_mut(0);
    for row in 0..6_000u32 {
        let v = f64::from(6_000 - row);
        for col in 0..4u32 {
            sh.set(
                row,
                col,
                Cell {
                    value: Value::Number(v + f64::from(col)),
                    formula: None,
                },
            );
        }
    }

    chat.app.start_ai_prompt("先查看顶部数据再对 A1:D6000 升序排序".into());
    let (first, _) = chat.request();
    respond(first, tool_event("inspect_sheet", json!({"range": "A1:D5"})));

    let (second, _) = chat.request();
    respond(
        second,
        tool_event(
            "data_operation",
            json!({"op": "sort_asc", "range": "A1:D6000"}),
        ),
    );
    // Large sort on populated cells stages a confirmation card; approve it, then await async reorder!
    chat.poll_until(|app| app.ai.confirmation_label.is_some());
    chat.app.answer_ai_confirmation(true, &chat.ctx);

    let (third, followup) = chat.request();
    let tool_msg = followup["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(tool_msg["role"], "tool");
    let parsed: JsonValue = serde_json::from_str(tool_msg["content"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["ok"], true, "async reorder must report ok=true: {parsed}");
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Number(1.0));
    assert_eq!(chat.app.wb.sheet(0).value(5_999, 0), Value::Number(6_000.0));

    respond(
        third,
        json!({"choices":[{"delta":{"content":"已完成 6000 行升序排序"}}]}),
    );
    chat.poll_until(|app| !app.ai.busy);
    let last = chat.app.ai.messages.last().unwrap();
    assert!(last.error.is_none(), "unexpected conflict error: {:?}", last.error);
    assert_eq!(last.undo_ids.len(), 1);

    chat.app.undo_last_ai_change();
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Number(6_000.0));
}

#[test]
fn ai_manual_large_workbook_reuses_calc_base_deps_and_broadcasts_fill_formula_styles() {
    let mut chat = Conversation::new();
    chat.app.doc.calc.manual_calc = true;
    chat.app.wb.calc_manual = true;
    chat.app.wb.calc_pending = true;
    chat.app.doc.calc.deps_built = false;

    // Pair with a LAN Guest so we also verify tool_fill_formula_range broadcasts number formats!
    let (net_host, port) = crate::net::host_for_test(1, "Host", "ai-fill-doc", "pw");
    let mut peer_host = sheetcore::sync::Peer::new(1);
    for row in 0..3_000u32 {
        chat.app.wb.sheet_mut(0).set(
            row,
            0,
            Cell {
                value: Value::Number(f64::from(row + 1)),
                formula: None,
            },
        );
    }
    peer_host.seed_workbook(&chat.app.wb);
    net_host.seed_snapshot(
        &peer_host,
        &chat.app.wb,
        sheetcore::sync::Cursor {
            site: 1,
            name: "Host".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    chat.app.doc.collab.peer = Some(peer_host);
    chat.app.net = Some(net_host);
    chat.app.undo.set_site(1);

    let mut guest = SheetApp::new_with_context(&chat.ctx, None);
    guest.net = Some(
        crate::net::join(
            2,
            "Guest".into(),
            "ai-fill-doc".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .unwrap(),
    );
    guest.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));
    let sync_deadline = Instant::now() + Duration::from_secs(8);
    while guest.doc.collab.in_snapshot || guest.wb.sheet(0).value(2_999, 0) != Value::Number(3_000.0) {
        chat.app.poll_net();
        guest.poll_net();
        assert!(Instant::now() < sync_deadline, "guest sync timed out");
        std::thread::sleep(Duration::from_millis(2));
    }

    chat.app.start_ai_prompt("在手动重算大表上填充公式并设置格式".into());
    let (first, _) = chat.request();
    respond(
        first,
        tool_event(
            "fill_formula_range",
            json!({
                "range": "B1:B50",
                "top_left_formula": "=A1*2",
                "format": "0.00"
            }),
        ),
    );
    let (second, req2) = chat.request();
    assert!(!chat.app.doc.calc.deps_built, "manual mode must not force live deps_built");
    assert!(
        chat.app
            .ai
            .calc_base
            .as_ref()
            .is_some_and(|b| b.has_deps()),
        "AiCalcBase must retain built Deps after initial manual snapshot calc"
    );
    let obs1: JsonValue = serde_json::from_str(
        req2["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(obs1["ok"], true);
    assert_eq!(obs1["samples"][0]["value"], "2");

    // Round 2 write overwrites A1 (approving confirmation) and reuses AiCalcBase.deps incrementally!
    respond(
        second,
        tool_event("set_cells", json!({"edits": [{"cell": "A1", "value": 10}]})),
    );
    chat.poll_until(|app| app.ai.confirmation_label.is_some());
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    let (third, _) = chat.request();
    respond(third, tool_event("inspect_sheet", json!({"range": "B1:B2"})));
    let (fourth, req4) = chat.request();
    let obs3: JsonValue = serde_json::from_str(
        req4["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(obs3["cells"][0]["value"], "20.00");
    assert_eq!(obs3["cells"][1]["value"], "4.00");

    respond(fourth, json!({"choices":[{"delta":{"content":"已验证"}}]}));
    chat.poll_until(|app| !app.ai.busy);

    // Verify LAN Guest received both translated formulas AND the "0.00" format broadcast!
    let style_deadline = Instant::now() + Duration::from_secs(8);
    while guest.wb.styles.get(guest.wb.sheet(0).style_of(49, 1)).format != "0.00" {
        chat.app.poll_net();
        guest.poll_net();
        assert!(Instant::now() < style_deadline, "guest did not receive fill_formula_range format");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        guest.wb.sheet(0).get(49, 1).unwrap().formula.as_deref(),
        Some("A50*2")
    );
}

#[test]
fn ai_consecutive_write_tools_coalesce_recalc_and_streaming_blocks_stay_stable() {
    // 1. 验证长流式回复增量分块：闭合段落前缀在后续 SSE token 追加时保持 100% 字节稳定（命中 egui Galley 缓存）
    let long_para_a = "第一段财务分析结论：".repeat(50); // > 768 bytes
    let long_para_b = "第二段现金流预测明细：".repeat(50); // > 768 bytes
    let s1 = format!("{long_para_a}\n\n{long_para_b}\n\n正在生成的尾部第1字");
    let s2 = format!("{long_para_a}\n\n{long_para_b}\n\n正在生成的尾部第1字、第2字、第3字");
    let b1 = crate::ai_agent::split_streaming_text_blocks(&s1);
    let b2 = crate::ai_agent::split_streaming_text_blocks(&s2);
    assert!(b1.len() >= 3 && b2.len() == b1.len());
    assert_eq!(
        b1[..b1.len() - 1],
        b2[..b2.len() - 1],
        "已封口的历史段落块在追加新 SSE token 时必须完全不变，仅最后一个活跃尾块重排"
    );

    // 2. 验证单轮连续多个无确认写工具调用（set_cells + fill_formula_range）合并重算且保留逐条撤销
    let mut chat = Conversation::new();
    chat.app.start_ai_prompt("录入三行基础数据并填充汇总公式".into());
    let (first, _) = chat.request();
    let args_w1 = json!({
        "edits": [
            {"cell": "A1", "value": 10},
            {"cell": "A2", "value": 20},
            {"cell": "A3", "value": 30}
        ]
    })
    .to_string();
    let args_w2 = json!({
        "range": "B1:B3",
        "top_left_formula": "=A1*10"
    })
    .to_string();
    respond(
        first,
        json!({
            "choices": [{
                "delta": {
                    "tool_calls": [
                        {"index": 0, "id": "call_w1", "function": {"name": "set_cells", "arguments": args_w1}},
                        {"index": 1, "id": "call_w2", "function": {"name": "fill_formula_range", "arguments": args_w2}}
                    ]
                }
            }]
        }),
    );

    let (second, req2) = chat.request();
    let msgs = req2["messages"].as_array().unwrap();
    let n = msgs.len();
    let obs_w1: JsonValue = serde_json::from_str(msgs[n - 2]["content"].as_str().unwrap()).unwrap();
    let obs_w2: JsonValue = serde_json::from_str(msgs[n - 1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(obs_w1["ok"], true);
    assert_eq!(obs_w2["ok"], true);
    assert_eq!(obs_w2["samples"][0]["value"], "100");
    assert_eq!(chat.app.wb.sheet(0).value(2, 1), Value::Number(300.0));

    respond(second, json!({"choices": [{"delta": {"content": "已完成批量写入"}}]}));
    chat.poll_until(|app| !app.ai.busy);

    // 两个写工具各自的 undo_id 均被完整保留在当前轮消息中，一键撤销同时回退两条写入
    assert_eq!(chat.app.ai.messages.last().unwrap().undo_ids.len(), 2);
    chat.app.undo_last_ai_change();
    assert_eq!(chat.app.wb.sheet(0).value(2, 1), Value::Empty);
    assert_eq!(chat.app.wb.sheet(0).value(2, 0), Value::Empty);
}

#[test]
fn ai_scheduled_slices_send_one_parent_result_and_no_intermediate_requests() {
    let mut chat = Conversation::new();
    chat.app.start_ai_prompt("分五批写入编号".into());
    let (first, _) = chat.request();
    respond(first, tool_event("run_python", json!({
        "summary":"分批写 10 行编号",
        "code":"for i in range(batch_start,batch_end):\n    wb_set_cell(i+1,1,i+1)",
        "repeat":{"total":10,"batch_size":2,"unit":"rows"}
    })));
    chat.poll_until(|app| app.ai.confirmation_label.is_some());
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    chat.poll_until(|app| app.ai.round == 2 || app.ai.confirmation_label.is_some());
    assert!(chat.app.ai.confirmation_label.is_none());
    let (last, body) = chat.request();
    let replies: Vec<_> = body["messages"].as_array().unwrap().iter()
        .filter(|m| m["role"] == "tool").collect();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["tool_call_id"], "call_unit");
    let result: JsonValue = serde_json::from_str(replies[0]["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["schedule"]["batches"], 5, "{result}");
    assert_eq!(result["schedule"]["cells_written"], 10);
    respond(last, json!({"choices":[{"delta":{"content":"完成"}}]}));
    chat.poll_until(|app| !app.ai.busy);
    let message = chat.app.ai.messages.last().unwrap();
    assert!(message.tool_logs.last().unwrap().contains("2 次请求"));
    let timing = message.tool_logs.last().unwrap();
    assert!(timing.contains(crate::ai_sandbox::runtime::VERSION) && timing.contains("脚本预检"));
    assert_eq!(message.undo_ids.len(), 5);
    assert!(matches!(chat.listener.accept(), Err(e) if e.kind()==std::io::ErrorKind::WouldBlock));
}

#[test]
fn ai_business_reconciliation_one_tool_round_trip_and_no_silent_success() {
    let mut chat = Conversation::new();
    let root = chat._env.path("ledgers");
    std::fs::create_dir_all(&root).unwrap();
    // A displaced Excel table with a title, a repeated header and a footer.
    let mut book = sheetcore::Workbook::new_blank();
    for (r, c, v) in [
        (39, 2, "华东订单明细"),
        (40, 2, "订单编号"),
        (40, 3, "金额"),
        (41, 2, "0001"),
        (41, 3, "10.50"),
        (42, 2, "订单编号"),
        (42, 3, "金额"),
        (43, 2, "0002"),
        (43, 3, "20.50"),
        (44, 2, "合计"),
        (44, 3, "31.00"),
    ] {
        book.sheet_mut(0).set(
            r,
            c,
            Cell {
                value: Value::Text(v.into()),
                formula: None,
            },
        );
    }
    sheetcore::xlsx::save_atomic(&root.join("a.xlsx"), &book).unwrap();
    std::fs::write(
        root.join("b.csv"),
        "\u{feff}金额,订单号\r\n\r\n20.51,0002\r\n10.49,0001\r\n",
    )
    .unwrap();
    chat.app.ai.add_sandbox_mount(chat.app.doc_uid, root);
    chat.app
        .start_ai_prompt("请按订单号对账，列出逐笔差异，不修改原表".into());
    let (first, body) = chat.request();
    assert!(
        body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("analyze_tables")
    );
    respond(
        first,
        tool_event(
            "run_python",
            json!({
                "summary":"核对两份订单",
                "code":"analyze_tables({'path':'/input/a.xlsx'}, {'path':'/input/b.csv'}, reconcile=True)"
            }),
        ),
    );
    chat.poll_until(|app| app.ai.confirmation_label.is_some());
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    chat.poll_until(|app| app.ai.round == 2 || app.ai.confirmation_label.is_some());
    assert!(chat.app.ai.confirmation_label.is_none());
    let (last, body) = chat.request();
    let observations: Vec<_> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(observations.len(), 1);
    let result: JsonValue =
        serde_json::from_str(observations[0]["content"].as_str().unwrap()).unwrap();
    let report = &result["value"];
    assert_eq!(report["status"], "differences", "{result}");
    assert_eq!(report["left"]["header_row"], 41);
    assert_eq!(report["left"]["start_col"], 3);
    assert_eq!(report["left"]["repeated_headers"], json!([43]));
    assert_eq!(report["left"]["total_rows"], json!([45]));
    assert_eq!(report["reconciliation"]["columns"]["key"], json!([3, 2]));
    assert_eq!(
        report["reconciliation"]["issue_counts"]["amount_mismatch"],
        2
    );
    assert_eq!(
        report["reconciliation"]["totals_by_currency"]["unspecified"]["delta_cents"],
        0
    );
    let first_diff = &report["reconciliation"]["examples"][0];
    assert_eq!(first_diff["left_row"], 42);
    assert_eq!(first_diff["right_row"], 4);
    assert_eq!(first_diff["delta_cents"], 1);
    assert_eq!(result["business_check"]["issues"], 2);
    assert_eq!(result["stats"]["files_read"], 2);
    respond(last, json!({"choices":[{"delta":{"content":"处理完成"}}]}));
    chat.poll_until(|app| !app.ai.busy);
    let m = chat.app.ai.messages.last().unwrap();
    assert!(m.content.contains("表格分析曾发现差异"), "{}", m.content);
    assert!(m.tool_logs.last().unwrap().contains("2 次请求"));
    assert!(m.undo_ids.is_empty() && !chat.app.undo.can_undo());
    assert!(matches!(chat.listener.accept(),Err(e) if e.kind()==std::io::ErrorKind::WouldBlock));
}

#[test]
fn ai_business_folder_settlement_delivers_checked_excel_in_one_tool_call() {
    let mut chat = Conversation::new();
    let root = chat._env.path("batch");
    let out = chat._env.path("out");
    for (path, text) in [
        (
            "orders/a.csv",
            "订单号,客户名称,金额,币种\n001,甲,100,CNY\n002,乙,90,CNY\n",
        ),
        (
            "payments/a.csv",
            "金额,订单编号,币种\n30,001,CNY\n20,002,CNY\n",
        ),
        (
            "payments/other/b.csv",
            "订单号,币种,金额\n001,CNY,70\n999,CNY,5\n",
        ),
    ] {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, format!("\u{feff}{text}")).unwrap();
    }
    chat.app.ai.add_sandbox_mount(chat.app.doc_uid, root);
    chat.app.ai.sandbox_output_dir = Some(out.clone());
    chat.app.start_ai_prompt("核对文件夹里所有销售订单和银行回款，考虑分次付款，把没有收齐款的客户、金额不一致的订单和无法匹配的流水整理成一份 Excel，最后给我一份汇总说明。".into());
    let (first, body) = chat.request();
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("mode='one_to_many'") && system.contains("核实交付的 Excel 报告"));
    respond(
        first,
        tool_event(
            "reconcile_ledgers",
            json!({"left":[{"folder":"/input/orders"}],"right":[{"folder":"/input/payments"}],"report":"check.xlsx"}),
        ),
    );
    chat.poll_until(|a| a.ai.confirmation_label.is_some());
    assert!(!out.join("check.xlsx").exists());
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    let (last, body) = chat.request();
    let tools: Vec<_> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(tools.len(), 1);
    let r: JsonValue = serde_json::from_str(tools[0]["content"].as_str().unwrap()).unwrap();
    assert_eq!(r["ok"], true, "{r}");
    let proof = &r["ledger_check"];
    assert_eq!(proof["sources"], 3, "{r}");
    assert_eq!(proof["rows"], 6);
    assert_eq!(proof["issues"], 2);
    assert!(proof.to_string().len() <= 1024);
    for field in [
        "coverage_verified",
        "folder_verified",
        "report_verified",
        "complete",
        "party",
    ] {
        assert_eq!(proof[field], true, "{r}");
    }
    assert_eq!(
        r["value"]["totals_by_currency"]["CNY"]["outstanding_cents"],
        7000
    );
    assert_eq!(r["stats"]["files_exported"], 1);
    assert!(
        body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("\"complete\":true")
    );
    assert!(body["messages"][0]["content"].as_str().unwrap().contains("已由程序重开并逐格核验"));
    let book = sheetcore::xlsx::load(&out.join("check.xlsx")).unwrap();
    assert_eq!(
        book.sheets
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        [
            "核销汇总",
            "未收齐",
            "金额差异",
            "未匹配",
            "异常清单",
            "核销明细",
            "来源清单"
        ]
    );
    assert_eq!(book.sheet(1).value(1, 1), Value::Text("002".into()));
    assert_eq!(book.sheet(1).value(1, 2), Value::Text("乙".into()));
    assert_eq!(book.sheet(1).value(1, 6), Value::Number(70.0));
    assert_eq!(book.sheet(3).value(1, 1), Value::Text("999".into()));
    assert_eq!(
        book.sheet(6).value(3, 2),
        Value::Text("/input/payments/other/b.csv".into())
    );
    respond(
        last,
        json!({"choices":[{"delta":{"content":"报告已生成"}}]}),
    );
    chat.poll_until(|a| !a.ai.busy);
    let m = chat.app.ai.messages.last().unwrap();
    assert!(
        m.content.contains("2 项差异") && !m.content.contains("仍需"),
        "{}",
        m.content
    );
    assert!(m.tool_logs.last().unwrap().contains("2 次请求"));
    assert_eq!(m.exported_files.len(), 1);
    assert!(m.content.contains("CNY 未收齐 70.00，未分配回款 5.00"), "{}", m.content);
    assert!(!chat.app.undo.can_undo() && m.undo_ids.is_empty());
}

#[test]
fn ai_business_claim_without_execution_keeps_missing_steps_visible() {
    let mut chat = Conversation::new();
    chat.app
        .start_ai_prompt("把所有附件合并成一个 Excel 文件".into());
    let (first, _) = chat.request();
    respond(
        first,
        json!({"choices":[{"delta":{"content":"全部处理完毕"}}]}),
    );
    chat.poll_until(|a| !a.ai.busy);
    let m = chat.app.ai.messages.last().unwrap();
    assert!(
        m.content.contains("仍需确认来源清单") && m.content.contains("尚未确认 Excel 报告交付"),
        "{}",
        m.content
    );
    assert!(m.exported_files.is_empty() && m.undo_ids.is_empty());
}

#[test]
fn ai_business_recovers_bad_mapping_once_and_skips_dependent_writes() {
    let mut chat = Conversation::new();
    let dir = chat._env.path("inputs");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.csv"), "\u{feff}订单号,金额\n001,100\n").unwrap();
    std::fs::write(dir.join("b.csv"), "\u{feff}金额,单号,备注\n20,002,样本\n").unwrap();
    chat.app.ai.add_sandbox_mount(chat.app.doc_uid, dir);
    chat.app.ai.sandbox_output_dir = Some(chat._env.path("out"));
    chat.app.start_ai_prompt(
        // Exercise the general multi-call Python route, including a dependent
        // workbook edit. A focused attachment job only accepts one native call.
        "用 Python 合并所有附件，只要订单号与金额两列，单号对应订单号，导出 result.xlsx".into(),
    );
    let (first, _) = chat.request();
    let mut evt = tool_event(
        "run_python",
        json!({"summary":"合并","code":"combine_tables({'folder':'/input'},'result.xlsx',True)"}),
    );
    evt["choices"][0]["delta"]["tool_calls"]
        .as_array_mut()
        .unwrap()
        .push(json!({
        "index":1,"id":"dependent","type":"function","function":{"name":"run_python",
        "arguments":json!({"summary":"写入","code":"wb_set_cell(1,1,99)"}).to_string()}}));
    respond(first, evt);
    let (second, body) = chat.request();
    let obs: Vec<JsonValue> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["role"] == "tool")
        .map(|r| serde_json::from_str(r["content"].as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(obs.len(), 2);
    assert_eq!(obs[0]["recovery"]["action"], "remap_fields", "{obs:?}");
    assert_eq!(obs[0]["recovery"]["source_index"], 2);
    assert_eq!(obs[1]["executed"], false);
    assert!(!chat.app.undo.can_undo());
    respond(second, json!({"choices":[{"delta":{"content":"已完成"}}]}));
    let (third, body) = chat.request();
    assert!(
        body["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("仅修复失败项")
    );
    respond(
        third,
        tool_event(
            "run_python",
            json!({"summary":"修正单号字段",
        "code":"combine_tables([{'path':'/input/a.csv','columns':{'订单号':1,'金额':2}},{'path':'/input/b.csv','columns':{'订单号':2,'金额':1}}],report='result.xlsx',verify_all=True)"}),
        ),
    );
    let (last, body) = chat.request();
    assert!(
        body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("\"business_repair\":null")
    );
    respond(last, json!({"choices":[{"delta":{"content":"已完成"}}]}));
    chat.poll_until(|a| !a.ai.busy);
    let m = chat.app.ai.messages.last().unwrap();
    assert_eq!(m.exported_files.len(), 1, "{}", m.content);
    assert!(!m.content.contains("仍需") && !chat.app.undo.can_undo());
}

#[test]
fn ai_business_reuses_only_confirmed_rules_and_rechecks_new_inputs() {
    let mut chat = Conversation::new();
    let dir = chat._env.path("rules");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("L.csv"), "\u{feff}订单号,含税应收金额\n001,100\n").unwrap();
    std::fs::write(
        dir.join("R.csv"),
        "\u{feff}订单号,含税实收金额\n001,20\n001,80\n",
    )
    .unwrap();
    chat.app.ai.add_sandbox_mount(chat.app.doc_uid, dir);
    chat.app
        .start_ai_prompt("按含税应收和实收对账，考虑分次付款，先预览".into());
    let (first, _) = chat.request();
    respond(
        first,
        tool_event(
            "run_python",
            json!({"summary":"核对",
        "code":"reconcile_ledgers({'path':'/input/L.csv','key_col':'A','amount_col':'B'},{'path':'/input/R.csv','key_col':1,'amount_col':2},mode='one_to_many')"}),
        ),
    );
    let (end, body) = chat.request();
    let last = body["messages"].as_array().unwrap().last().unwrap();
    let r: JsonValue = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
    assert_eq!(r["ledger_check"]["matched"], true, "{r}");
    respond(end, json!({"choices":[{"delta":{"content":"核对完毕"}}]}));
    chat.poll_until(|a| !a.ai.busy);
    assert!(chat.app.ai.business_rules.is_some());
    chat.app.ai.wire_history.clear(); // independent of natural language history
    chat.app
        .start_ai_prompt("按刚才的规则再处理这几份，只预览".into());
    let (next, body) = chat.request();
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.contains("上次列映射")
            && system.contains("\"amount_col\":2")
            && system.contains("mode='one_to_many'")
    );
    assert!(system.contains("\"completed_steps\":0") && !system.contains("L.csv"));
    respond(next, json!({"choices":[{"delta":{"content":"完成"}}]}));
    chat.poll_until(|a| !a.ai.busy);
    assert!(
        chat.app
            .ai
            .messages
            .last()
            .unwrap()
            .content
            .contains("仍需确认来源清单")
    );
    chat.app.ai.clear_conversation();
    assert!(chat.app.ai.business_rules.is_none());
}

#[test]
fn ai_business_structured_plan_uses_confirmation_and_local_template_after_new_chat() {
    let mut chat = Conversation::new();
    let dir = chat._env.path("inputs");
    let out = chat._env.path("out");
    std::fs::create_dir_all(&dir).unwrap();
    for id in ["a", "b"] {
        std::fs::write(
            dir.join(format!("{id}.csv")),
            format!("\u{feff}订单号,金额\n{id},23\n"),
        )
        .unwrap();
    }
    chat.app.ai.add_sandbox_mount(chat.app.doc_uid, dir.clone());
    chat.app.ai.sandbox_output_dir = Some(out.clone());
    chat.app
        .start_ai_prompt("合并文件夹下所有文件，保留来源行号，导出本月.xlsx".into());
    let (first, body) = chat.request();
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["function"]["name"], "combine_tables");
    assert!(!body.to_string().contains("wb_insert_images"));
    respond(
        first,
        tool_event(
            "combine_tables",
            json!({"sources":[{"folder":"/input"}],"report":"本月.xlsx"}),
        ),
    );
    chat.poll_until(|a| a.ai.confirmation_label.is_some());
    assert!(!out.join("本月.xlsx").exists());
    assert!(
        chat.app
            .ai
            .pending_python
            .as_ref()
            .unwrap()
            .code
            .contains("verify_all=True")
    );
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    let (end, body) = chat.request();
    let messages = body["messages"].as_array().unwrap();
    let receipt: JsonValue =
        serde_json::from_str(messages.last().unwrap()["content"].as_str().unwrap()).unwrap();
    assert_eq!(
        receipt["combine_check"]["report_verified"], true,
        "{receipt}"
    );
    let call = &messages[messages.len() - 2]["tool_calls"][0];
    assert_eq!(call["function"]["name"], "combine_tables");
    assert_eq!(call["id"], messages.last().unwrap()["tool_call_id"]);
    respond(
        end,
        json!({"choices":[{"delta":{"content":"已合并，旧记录不应随模板发送"}}]}),
    );
    chat.poll_until(|a| !a.ai.busy);
    assert!(out.join("本月.xlsx").exists());
    let cfg = chat.app.ai.cfg.clone();
    chat.app.ai.cfg = AiConfig::default();
    chat.app.start_ai_prompt("保存为模板 月度合并".into());
    assert!(!chat.app.ai.busy);
    assert!(
        chat.app
            .ai
            .messages
            .last()
            .unwrap()
            .content
            .contains("已在本机保存业务模板")
    );
    chat.app.ai.clear_conversation();
    chat.app.start_ai_prompt("列出模板".into());
    assert!(
        chat.app
            .ai
            .messages
            .last()
            .unwrap()
            .content
            .contains("月度合并")
    );
    chat.app.ai.cfg = cfg;
    chat.app.ai.add_sandbox_mount(chat.app.doc_uid, dir);
    chat.app
        .start_ai_prompt("使用模板 月度合并 处理所有附件，先预览".into());
    let (next, body) = chat.request();
    assert_eq!(body["tools"][0]["function"]["name"], "combine_tables");
    assert!(
        body["tools"][0]["function"]["parameters"]["properties"]
            .get("report")
            .is_none()
    );
    assert!(!body.to_string().contains("月度合并") && !body.to_string().contains("本月.xlsx"));
    respond(
        next,
        tool_event("combine_tables", json!({"sources":[{"folder":"/input"}]})),
    );
    let (last, body) = chat.request();
    let r: JsonValue = serde_json::from_str(
        body["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(r["combine_check"]["rows"], 2, "{r}");
    assert_eq!(r["combine_check"]["report_created"], false);
    respond(
        last,
        json!({"choices":[{"delta":{"content":"预览两条明细"}}]}),
    );
    chat.poll_until(|a| !a.ai.busy);
    chat.app.start_ai_prompt("删除模板 月度合并".into());
    assert!(
        chat.app
            .ai
            .messages
            .last()
            .unwrap()
            .content
            .contains("已删除本机业务模板")
    );
    assert!(!chat.app.undo.can_undo());
    assert_eq!(std::fs::read_dir(out).unwrap().count(), 1);
}

#[test]
fn ai_business_scoped_job_rejects_out_of_scope_actions_before_execution() {
    let mut chat = Conversation::new();
    chat.app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    let dir = chat._env.path("inputs");
    std::fs::create_dir_all(&dir).unwrap();
    chat.app.ai.add_sandbox_mount(chat.app.doc_uid, dir);
    chat.app.start_ai_prompt("合并文件夹中的所有附件，只预览".into());
    let (first, body) = chat.request();
    assert_eq!(body["tools"][0]["function"]["name"],"combine_tables");
    respond(first, tool_event("run_python",json!({"summary":"改表","code":"wb_set_cell(1,1,42)"})));
    let (second, body) = chat.request();
    assert!(body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().contains("整批未执行"));
    assert!(!chat.app.undo.can_undo());
    assert!(chat.app.ai.confirmation_label.is_none());
    respond(second,json!({"choices":[{"delta":{"content":"请确认待合并文件。"}}]}));
    chat.poll_until(|a|!a.ai.busy);
    assert!(!chat.app.undo.can_undo());
}
