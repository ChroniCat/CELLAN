use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

struct Conversation {
    ctx: egui::Context,
    app: Box<SheetApp>,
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
        let (stream, _path, body) = self.request_with_path();
        (stream, body)
    }

    fn request_with_path(&mut self) -> (TcpStream, String, JsonValue) {
        let deadline = Instant::now() + Duration::from_secs(10);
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
        self.read_http_request(stream)
    }

    fn request_no_auto_confirm(&mut self) -> (TcpStream, String, JsonValue) {
        let deadline = Instant::now() + Duration::from_secs(15);
        let stream = loop {
            match self.listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("{error}"),
            }
            self.app.poll_ai(&self.ctx);
            assert!(Instant::now() < deadline, "{}", self.app.ai.status_hint);
            std::thread::sleep(Duration::from_millis(5));
        };
        self.read_http_request(stream)
    }

    fn read_http_request(&self, stream: TcpStream) -> (TcpStream, String, JsonValue) {
        stream.set_nonblocking(false).unwrap();
        // Reading the first request can include WinHTTP connection setup. The
        // subsequent workflow assertions keep their independent short deadlines.
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut request_line = String::new();
        assert!(reader.read_line(&mut request_line).unwrap() > 0);
        let path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_owned();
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
        (stream, path, body)
    }
}

fn respond(mut stream: TcpStream, event: JsonValue) {
    let body = format!("data: {event}\n\ndata: [DONE]\n\n");
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
}

fn respond_responses_sse(mut stream: TcpStream, frames: &[(&str, JsonValue)]) {
    let mut body = String::new();
    for (event, data) in frames {
        body.push_str("event: ");
        body.push_str(event);
        body.push_str("\ndata: ");
        body.push_str(&data.to_string());
        body.push_str("\n\n");
    }
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn last_tool_message(body: &JsonValue) -> &JsonValue {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .expect("missing tool observation message")
}

fn tool_event(name: &str, args: JsonValue) -> JsonValue {
    json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_unit","type":"function",
        "function":{"name":name,"arguments":args.to_string()}}]},"finish_reason":"tool_calls"}]})
}

fn pending_sheet_request(
    change: JsonValue,
    next: &str,
    args: JsonValue,
) -> (Conversation, Box<SheetApp>) {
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
        let (second, body) = chat.request();
        let tool_message = last_tool_message(&body);
        let result: JsonValue =
            serde_json::from_str(tool_message["content"].as_str().unwrap()).unwrap();
        assert_eq!(result["ok"], false, "lock={lock_after_preview}: {result}");
        if !lock_after_preview {
            assert_eq!(result["error_code"], "stale_revision", "{result}");
        }
        respond(second, json!({"choices":[{"delta":{"content":"未修改"}}]}));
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
    let observation = last_tool_message(&request);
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

    // Seed a new uninspected cell before Turn 2: Codex's SessionTranscript intentionally
    // retains Turn 1's ToolOutput for KV prompt caching, while STILL never leaking any new
    // uninspected workbook cell data before a real tool call reads it.
    chat.app.wb.sheet_mut(0).set(
        0,
        1,
        Cell {
            value: Value::Text("second-turn-uninspected-secret".into()),
            formula: None,
        },
    );
    chat.app.doc_gen += 1;
    chat.app.start_ai_prompt("谢谢".into());
    let (third, next_turn) = chat.request();
    assert_eq!(next_turn["messages"][0], opening["messages"][0]);
    assert_eq!(next_turn["tools"], opening["tools"]);
    assert!(
        !next_turn
            .to_string()
            .contains("second-turn-uninspected-secret"),
        "Turn 2 must not leak uninspected cell data without a tool call"
    );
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
        (Some((4, 2, 1.0)), true, Value::Number(8.0)),
        (None, true, Value::Empty),
    ] {
        let mut chat = Conversation::new();
        chat.app.wb.sheet_mut(0).set(0, 0, number(8.0));
        chat.app.start_ai_prompt("清空 A1".into());
        let (first, _, _) = chat.request_no_auto_confirm();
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
        if !approved {
            assert!(
                chat.app.ai.busy,
                "non-fatal Deny must keep turn active so the model can adapt"
            );
        }
        let (next, _, body) = chat.request_no_auto_confirm();
        let obs_msg = last_tool_message(&body);
        let obs: JsonValue = serde_json::from_str(obs_msg["content"].as_str().unwrap()).unwrap();
        if expected == Value::Empty {
            assert_eq!(obs["ok"], true, "{obs}");
            respond(next, json!({"choices":[{"delta":{"content":"已清空"}}]}));
        } else if !approved {
            assert_eq!(obs["ok"], false, "{obs}");
            assert_eq!(obs["denied"], true, "{obs}");
            respond(next, json!({"choices":[{"delta":{"content":"已取消清空"}}]}));
        } else {
            assert_eq!(obs["ok"], false, "{obs}");
            assert_eq!(obs["error_code"], "stale_revision", "{obs}");
            assert!(
                obs["error"].as_str().unwrap_or("").contains("变更"),
                "{obs}"
            );
            respond(
                next,
                json!({"choices":[{"delta":{"content":"工作簿已变更，未修改 A1"}}]}),
            );
        }
        chat.poll_until(|app| !app.ai.busy);
        assert_eq!(chat.app.wb.sheet(0).value(0, 0), expected);
        if let Some((row, col, n)) = edit {
            assert_eq!(chat.app.wb.sheet(0).value(row, col), Value::Number(n));
        }
        if expected == Value::Empty {
            assert_eq!(chat.app.ai.messages.last().unwrap().undo_ids.len(), 1);
        } else {
            assert!(chat.app.ai.messages.last().unwrap().undo_ids.is_empty());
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
    let calculated = chat.app.ai_calculated_workbook().expect("current calculated view");
    assert_eq!(calculated.sheet(0).value(0, 1), Value::Number(2.0));
    assert_eq!(obs1["samples"][0]["cell"], "B1");
    assert_eq!(obs1["samples"][0]["value"], "2.00");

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
fn codex_responses_api_e2e_streaming_reasoning_patch_and_undo() {
    use crate::ai_runtime::protocol::WireApi;

    let mut chat = Conversation::new();
    chat.app.ai.cfg.wire_api = WireApi::Responses;
    chat.app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
    chat.app.ai.cfg.confirm_blank_writes = true;
    chat.app.ai.cfg.enable_rollout = false;

    chat.app
        .start_ai_prompt("录入货品 A 金额并用公式翻倍且加粗表头".into());
    let (stream1, path1, req1) = chat.request_no_auto_confirm();
    assert_eq!(path1, "/v1/responses", "Responses wire API must hit /v1/responses");
    assert_eq!(req1["stream"], true);
    assert_eq!(req1["store"], false);
    assert!(
        req1["instructions"].as_str().is_some_and(|s| !s.is_empty()),
        "Responses request must include static instructions"
    );
    let tools1 = req1["tools"].as_array().expect("tools array");
    assert!(tools1.iter().any(|t| t["name"] == "apply_workbook_patch"));
    let tool_names: Vec<&str> = tools1
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    let mut sorted_names = tool_names.clone();
    sorted_names.sort();
    assert_eq!(tool_names, sorted_names, "Responses tools must be sorted for KV cache");

    let patch_args = json!({
        "summary": "录入货品金额、设置表头样式并填充汇总公式",
        "ops": [
            {
                "op": "set_cells",
                "edits": [
                    {"cell": "A1", "value": "项目"},
                    {"cell": "B1", "value": "金额"},
                    {"cell": "A2", "value": "货品A"},
                    {"cell": "B2", "value": 12.5}
                ]
            },
            {
                "op": "fill_formula_range",
                "range": "B3:B3",
                "top_left_formula": "=B2*2",
                "format": "0.00"
            },
            {
                "op": "style_range",
                "range": "A1:B1",
                "bold": true,
                "fill_hex": "#E8F0FE"
            }
        ]
    })
    .to_string();
    let split_at = patch_args.len() / 2;
    let (args_head, args_tail) = patch_args.split_at(split_at);

    respond_responses_sse(
        stream1,
        &[
            (
                "response.created",
                json!({"type": "response.created", "response": {"id": "resp_e2e_1"}}),
            ),
            (
                "response.reasoning_summary_text.delta",
                json!({"type": "response.reasoning_summary_text.delta", "delta": "使用 apply_workbook_patch 一次原子提交数据、公式与样式。"}),
            ),
            (
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "reasoning",
                        "id": "rs_e2e_1",
                        "summary": [{"type": "summary_text", "text": "使用 apply_workbook_patch 一次原子提交数据、公式与样式。"}],
                        "encrypted_content": "enc_reasoning_blob_v1"
                    }
                }),
            ),
            (
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": 1,
                    "item": {
                        "type": "function_call",
                        "id": "fc_e2e_1",
                        "call_id": "call_patch_1",
                        "name": "apply_workbook_patch",
                        "arguments": ""
                    }
                }),
            ),
            (
                "response.function_call_arguments.delta",
                json!({"type": "response.function_call_arguments.delta", "item_id": "fc_e2e_1", "output_index": 1, "delta": args_head}),
            ),
            (
                "response.function_call_arguments.delta",
                json!({"type": "response.function_call_arguments.delta", "item_id": "fc_e2e_1", "output_index": 1, "delta": args_tail}),
            ),
            (
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 1,
                    "item": {
                        "type": "function_call",
                        "id": "fc_e2e_1",
                        "call_id": "call_patch_1",
                        "name": "apply_workbook_patch",
                        "arguments": patch_args
                    }
                }),
            ),
            (
                "response.completed",
                json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_e2e_1",
                        "usage": {
                            "input_tokens": 120,
                            "input_tokens_details": {"cached_tokens": 80},
                            "output_tokens": 40,
                            "output_tokens_details": {"reasoning_tokens": 15},
                            "total_tokens": 160
                        }
                    }
                }),
            ),
        ],
    );

    chat.poll_until(|app| app.ai.pending_approval.is_some());
    assert_eq!(
        chat.app.ai.pending_approval.as_ref().unwrap().tool_name,
        "apply_workbook_patch"
    );
    assert!(chat.app.ai.pending_preview.is_some());
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Empty);

    chat.app.answer_ai_confirmation(true, &chat.ctx);
    let (stream2, path2, req2) = chat.request_no_auto_confirm();
    assert_eq!(path2, "/v1/responses");
    assert_eq!(
        req2["instructions"], req1["instructions"],
        "Responses static instructions must remain byte-identical across rounds"
    );
    assert_eq!(
        req2["tools"], req1["tools"],
        "Responses sorted tools must remain byte-identical across rounds"
    );
    let input2 = req2["input"].as_array().expect("input array");
    assert!(
        input2.iter().any(|item| {
            item["type"] == "reasoning" && item["encrypted_content"] == "enc_reasoning_blob_v1"
        }),
        "Responses input must preserve opaque encrypted reasoning across rounds: {input2:?}"
    );
    let call_output = input2
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == "call_patch_1")
        .expect("function_call_output for apply_workbook_patch");
    let parsed_out: JsonValue =
        serde_json::from_str(call_output["output"].as_str().unwrap()).unwrap();
    assert_eq!(parsed_out["ok"], true, "{parsed_out}");

    respond_responses_sse(
        stream2,
        &[
            (
                "response.created",
                json!({"type": "response.created", "response": {"id": "resp_e2e_2"}}),
            ),
            (
                "response.output_text.delta",
                json!({"type": "response.output_text.delta", "delta": "已通过原子补丁写入 "}),
            ),
            (
                "response.output_text.delta",
                json!({"type": "response.output_text.delta", "delta": "B3 = 25.00。"}),
            ),
            (
                "response.completed",
                json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_e2e_2",
                        "usage": {
                            "input_tokens": 180,
                            "input_tokens_details": {"cached_tokens": 120},
                            "output_tokens": 20,
                            "total_tokens": 200
                        }
                    }
                }),
            ),
        ],
    );
    chat.poll_until(|app| !app.ai.busy);

    let last = chat.app.ai.messages.last().unwrap();
    assert!(last.error.is_none(), "unexpected error: {:?}", last.error);
    assert_eq!(last.content, "已通过原子补丁写入 B3 = 25.00。");
    assert!(
        last.timeline.iter().any(|entry| matches!(
            &entry.kind,
            AiTimelineKind::Reasoning { text, .. } if text.contains("apply_workbook_patch")
        )),
        "expected reasoning timeline entry mentioning apply_workbook_patch, got {:?}",
        last.timeline
    );
    assert_eq!(chat.app.ai.token_usage.cached_input_tokens, 200);
    assert_eq!(chat.app.ai.token_usage.reasoning_tokens, 15);
    assert_eq!(chat.app.ai.token_usage.total_tokens, 360);

    let sh = chat.app.wb.sheet(0);
    assert_eq!(sh.value(0, 0), Value::Text("项目".into()));
    assert_eq!(sh.value(1, 0), Value::Text("货品A".into()));
    assert_eq!(sh.value(1, 1), Value::Number(12.5));
    assert_eq!(sh.value(2, 1), Value::Number(25.0));
    assert!(chat.app.wb.styles.get(sh.style_of(0, 0)).bold);
    assert_eq!(
        chat.app.wb.styles.get(sh.style_of(0, 0)).fill,
        Some([0xE8, 0xF0, 0xFE])
    );

    assert!(!last.undo_ids.is_empty());
    chat.app.undo_last_ai_change();
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(chat.app.wb.sheet(0).value(1, 1), Value::Empty);
    assert_eq!(chat.app.wb.sheet(0).value(2, 1), Value::Empty);
}

#[test]
fn codex_prompt_cache_prefix_invariance_across_rounds_and_turns() {
    let mut chat = Conversation::new();
    chat.app.ai.cfg.enable_rollout = false;
    chat.app.start_ai_prompt("查看工作簿、写入 A1 并新建汇总表".into());

    let (s1, req1) = chat.request();
    let sys_prefix = serde_json::to_string(&req1["messages"][0]).unwrap();
    let tools_prefix = serde_json::to_string(&req1["tools"]).unwrap();
    let tool_names: Vec<&str> = req1["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    let mut sorted_names = tool_names.clone();
    sorted_names.sort();
    assert_eq!(tool_names, sorted_names, "ChatCompletions tools must stay sorted");

    respond(s1, tool_event("inspect_workbook", json!({})));
    let (s2, req2) = chat.request();
    assert_eq!(serde_json::to_string(&req2["messages"][0]).unwrap(), sys_prefix);
    assert_eq!(serde_json::to_string(&req2["tools"]).unwrap(), tools_prefix);
    let m1 = req1["messages"].as_array().unwrap();
    let m2 = req2["messages"].as_array().unwrap();
    assert_eq!(&m2[..m1.len()], m1, "Round 2 must strictly preserve Round 1 prefix");

    respond(
        s2,
        tool_event("set_cells", json!({"edits":[{"cell":"A1","value":123}]})),
    );
    let (s3, req3) = chat.request();
    assert_eq!(serde_json::to_string(&req3["messages"][0]).unwrap(), sys_prefix);
    assert_eq!(serde_json::to_string(&req3["tools"]).unwrap(), tools_prefix);
    let m3 = req3["messages"].as_array().unwrap();
    assert_eq!(&m3[..m2.len()], m2, "Round 3 must strictly preserve Round 2 prefix");

    respond(
        s3,
        tool_event("manage_sheet", json!({"op":"create","name":"汇总表"})),
    );
    let (s4, req4) = chat.request();
    assert_eq!(serde_json::to_string(&req4["messages"][0]).unwrap(), sys_prefix);
    assert_eq!(serde_json::to_string(&req4["tools"]).unwrap(), tools_prefix);
    let m4 = req4["messages"].as_array().unwrap();
    assert_eq!(&m4[..m3.len()], m3, "Round 4 must strictly preserve Round 3 prefix");
    let tail = m4.last().unwrap();
    assert_eq!(tail["role"], "user");
    let tail_text = tail["content"].as_str().unwrap();
    assert!(
        tail_text.contains("<environment_context>") && tail_text.contains("汇总表"),
        "structural sheet change must append EnvironmentContext delta at tail: {tail_text}"
    );

    respond(s4, json!({"choices":[{"delta":{"content":"已完成建表与写入"}}]}));
    chat.poll_until(|app| !app.ai.busy);

    // Turn 2 must preserve both static prefix and Turn 1 transcript prefix verbatim.
    chat.app.start_ai_prompt("继续确认刚才的新表名称".into());
    let (s5, req5) = chat.request();
    assert_eq!(serde_json::to_string(&req5["messages"][0]).unwrap(), sys_prefix);
    assert_eq!(serde_json::to_string(&req5["tools"]).unwrap(), tools_prefix);
    let m5 = req5["messages"].as_array().unwrap();
    assert_eq!(
        &m5[..m4.len()],
        m4,
        "Turn 2 must keep Turn 1 transcript prefix byte-identical for KV caching"
    );
    respond(s5, json!({"choices":[{"delta":{"content":"新表名称是汇总表。"}}]}));
    chat.poll_until(|app| !app.ai.busy);
    assert_eq!(chat.app.wb.sheets.len(), 2);
}

#[test]
fn codex_mid_turn_steer_injects_guidance_without_aborting() {
    use crate::ai_runtime::protocol::ApprovalDecision;

    let mut chat = Conversation::new();
    chat.app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
    chat.app.ai.cfg.confirm_blank_writes = true;
    chat.app.ai.cfg.enable_rollout = false;

    chat.app.start_ai_prompt("把 A1 设为 10".into());
    let (s1, _, req1) = chat.request_no_auto_confirm();
    respond(
        s1,
        tool_event("set_cells", json!({"edits":[{"cell":"A1","value":10}]})),
    );
    chat.poll_until(|app| app.ai.pending_approval.is_some());

    // User steers mid-turn without interrupting or cancelling the active turn.
    chat.app.steer_ai_turn("另外把 B1 设为 88".into());
    assert!(chat.app.ai.busy);
    chat.app
        .resolve_ai_approval(ApprovalDecision::Approve, &chat.ctx);

    let (s2, _, req2) = chat.request_no_auto_confirm();
    assert_eq!(req2["messages"][0], req1["messages"][0]);
    let m2 = req2["messages"].as_array().unwrap();
    assert!(
        m2.iter().any(|m| {
            m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.contains("另外把 B1 设为 88"))
        }),
        "Round 2 must include mid-turn steered instruction: {m2:?}"
    );
    let tool1: JsonValue =
        serde_json::from_str(last_tool_message(&req2)["content"].as_str().unwrap()).unwrap();
    assert_eq!(tool1["ok"], true);

    respond(
        s2,
        tool_event("set_cells", json!({"edits":[{"cell":"B1","value":88}]})),
    );
    chat.poll_until(|app| app.ai.pending_approval.is_some());
    chat.app
        .resolve_ai_approval(ApprovalDecision::Approve, &chat.ctx);

    let (s3, _, _) = chat.request_no_auto_confirm();
    respond(
        s3,
        json!({"choices":[{"delta":{"content":"已写入 A1=10，并按补充要求写入 B1=88。"}}]}),
    );
    chat.poll_until(|app| !app.ai.busy);

    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Number(10.0));
    assert_eq!(chat.app.wb.sheet(0).value(0, 1), Value::Number(88.0));
    let last = chat.app.ai.messages.last().unwrap();
    assert!(
        last.tool_logs.iter().any(|l| l.contains("用户插话")),
        "tool_logs should record steered message: {:?}",
        last.tool_logs
    );
    assert_eq!(last.undo_ids.len(), 2);
    chat.app.undo_last_ai_change();
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(chat.app.wb.sheet(0).value(0, 1), Value::Empty);
}

#[test]
fn codex_non_fatal_deny_and_approve_for_session_rules() {
    use crate::ai_runtime::protocol::ApprovalDecision;

    let mut chat = Conversation::new();
    chat.app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
    chat.app.ai.cfg.confirm_blank_writes = true;
    chat.app.ai.cfg.enable_rollout = false;

    chat.app.start_ai_prompt("依次写入单元格".into());
    let (s1, _, _) = chat.request_no_auto_confirm();
    respond(
        s1,
        tool_event("set_cells", json!({"edits":[{"cell":"A1","value":10}]})),
    );
    chat.poll_until(|app| app.ai.pending_approval.is_some());

    // 1) Non-fatal Deny with custom reason keeps the turn alive and feeds denial to model.
    chat.app.resolve_ai_approval(
        ApprovalDecision::Deny {
            reason: "不要写 A1，改写 B1=20 和 B2=30".into(),
        },
        &chat.ctx,
    );
    assert!(chat.app.ai.busy);
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Empty);

    let (s2, _, req2) = chat.request_no_auto_confirm();
    let deny_obs: JsonValue =
        serde_json::from_str(last_tool_message(&req2)["content"].as_str().unwrap()).unwrap();
    assert_eq!(deny_obs["ok"], false, "{deny_obs}");
    assert_eq!(deny_obs["denied"], true, "{deny_obs}");
    assert_eq!(deny_obs["error_code"], "approval_denied", "{deny_obs}");
    assert!(
        deny_obs["reason"]
            .as_str()
            .unwrap_or("")
            .contains("不要写 A1，改写 B1=20 和 B2=30"),
        "{deny_obs}"
    );

    // 2) ApproveForSession remembers the rule for matching `set_cells` scope.
    respond(
        s2,
        tool_event("set_cells", json!({"edits":[{"cell":"B1","value":20}]})),
    );
    chat.poll_until(|app| app.ai.pending_approval.is_some());
    let rule = chat
        .app
        .ai
        .pending_approval
        .as_ref()
        .and_then(|r| r.suggested_session_rule.clone())
        .expect("suggested_session_rule for set_cells");
    chat.app
        .resolve_ai_approval(ApprovalDecision::ApproveForSession { rule }, &chat.ctx);

    let (s3, _, req3) = chat.request_no_auto_confirm();
    let ok1: JsonValue =
        serde_json::from_str(last_tool_message(&req3)["content"].as_str().unwrap()).unwrap();
    assert_eq!(ok1["ok"], true);

    // 3) Next `set_cells` call MUST skip confirmation prompt via remembered session rule!
    respond(
        s3,
        tool_event("set_cells", json!({"edits":[{"cell":"B2","value":30}]})),
    );
    let (s4, _, req4) = chat.request_no_auto_confirm();
    assert!(
        chat.app.ai.pending_approval.is_none(),
        "remembered session rule must skip repeat confirmation prompt"
    );
    let ok2: JsonValue =
        serde_json::from_str(last_tool_message(&req4)["content"].as_str().unwrap()).unwrap();
    assert_eq!(ok2["ok"], true);

    respond(s4, json!({"choices":[{"delta":{"content":"已改写 B1=20、B2=30，A1 保持为空。"}}]}));
    chat.poll_until(|app| !app.ai.busy);

    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(chat.app.wb.sheet(0).value(0, 1), Value::Number(20.0));
    assert_eq!(chat.app.wb.sheet(0).value(1, 1), Value::Number(30.0));
    assert!(chat.app.ai.session_approval_count >= 1);
    chat.app.undo_last_ai_change();
    assert_eq!(chat.app.wb.sheet(0).value(0, 1), Value::Empty);
    assert_eq!(chat.app.wb.sheet(0).value(1, 1), Value::Empty);
}

#[test]
fn codex_parallel_read_only_batch_and_serialized_writes_preserve_order() {
    let mut chat = Conversation::new();
    chat.app.ai.cfg.enable_rollout = false;
    let sh = chat.app.wb.sheet_mut(0);
    for (r, dept, amt) in [
        (0, "部门", Value::Text("金额".into())),
        (1, "甲", Value::Number(18.0)),
        (2, "乙", Value::Number(24.0)),
    ] {
        sh.set(
            r,
            0,
            Cell {
                value: Value::Text(dept.into()),
                formula: None,
            },
        );
        sh.set(
            r,
            1,
            Cell {
                value: amt,
                formula: None,
            },
        );
    }

    chat.app
        .start_ai_prompt("并行读取工作簿和统计信息，再依次写入关联公式".into());
    let (s1, _) = chat.request();
    respond(
        s1,
        json!({
            "choices": [{
                "delta": {
                    "tool_calls": [
                        {"index": 0, "id": "call_r1", "type": "function", "function": {"name": "inspect_workbook", "arguments": "{}"}},
                        {"index": 1, "id": "call_r2", "type": "function", "function": {"name": "inspect_sheet", "arguments": "{\"range\":\"A1:B3\"}"}},
                        {"index": 2, "id": "call_r3", "type": "function", "function": {"name": "profile_columns", "arguments": "{\"range\":\"A1:B3\",\"header\":true,\"mode\":\"exact\"}"}},
                        {"index": 3, "id": "call_r4", "type": "function", "function": {"name": "eval_preview", "arguments": "{\"formula\":\"=SUM(B2:B3)\"}"}}
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        }),
    );

    let (s2, req2) = chat.request();
    let tool_msgs: Vec<&JsonValue> = req2["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    let call_ids: Vec<&str> = tool_msgs
        .iter()
        .map(|m| m["tool_call_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        call_ids,
        vec!["call_r1", "call_r2", "call_r3", "call_r4"],
        "parallel read-only batch must preserve exact call_id order"
    );
    let prof: JsonValue =
        serde_json::from_str(tool_msgs[2]["content"].as_str().unwrap()).unwrap();
    assert_eq!(prof["columns"][1]["sum"], 42.0, "{prof}");
    let eval: JsonValue =
        serde_json::from_str(tool_msgs[3]["content"].as_str().unwrap()).unwrap();
    assert_eq!(eval["result"], "42", "{eval}");

    // Two sequential write calls in one round: second formula depends on first cell write.
    respond(
        s2,
        json!({
            "choices": [{
                "delta": {
                    "tool_calls": [
                        {"index": 0, "id": "call_w1", "type": "function", "function": {"name": "set_cells", "arguments": "{\"edits\":[{\"cell\":\"C2\",\"value\":100}]}"}},
                        {"index": 1, "id": "call_w2", "type": "function", "function": {"name": "fill_formula_range", "arguments": "{\"range\":\"D2:D2\",\"top_left_formula\":\"=C2*3\"}"}}
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        }),
    );

    let (s3, req3) = chat.request();
    let all_tools: Vec<&JsonValue> = req3["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    let tail_ids: Vec<&str> = all_tools[all_tools.len() - 2..]
        .iter()
        .map(|m| m["tool_call_id"].as_str().unwrap())
        .collect();
    assert_eq!(tail_ids, vec!["call_w1", "call_w2"]);
    let w2: JsonValue =
        serde_json::from_str(all_tools.last().unwrap()["content"].as_str().unwrap()).unwrap();
    assert_eq!(w2["ok"], true, "{w2}");
    assert_eq!(w2["samples"][0]["value"], "300", "{w2}");
    assert_eq!(chat.app.wb.sheet(0).value(1, 2), Value::Number(100.0));
    assert_eq!(chat.app.wb.sheet(0).value(1, 3), Value::Number(300.0));

    respond(s3, json!({"choices":[{"delta":{"content":"读取与顺序写入均已完成。"}}]}));
    chat.poll_until(|app| !app.ai.busy);

    assert_eq!(chat.app.ai.messages.last().unwrap().undo_ids.len(), 2);
    chat.app.undo_last_ai_change();
    assert_eq!(chat.app.wb.sheet(0).value(1, 2), Value::Empty);
    assert_eq!(chat.app.wb.sheet(0).value(1, 3), Value::Empty);
}

#[test]
fn codex_progressive_disclosure_load_skill_and_financial_reconciliation_e2e() {
    // Phase 1: Progressive disclosure (`load_skill("ledger_reconcile")`) + full 7-sheet Excel
    // settlement via `reconcile_ledgers` WITHOUT keyword narrow-rail tool hiding or messages[0] mutation.
    {
        let mut chat = Conversation::new();
        chat.app.ai.cfg.enable_rollout = false;
        let root = chat._env.path("settlement_batch");
        let out = chat._env.path("settlement_out");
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
        chat.app.start_ai_prompt(
            "核对文件夹里所有销售订单和银行回款，考虑分次付款，输出核销报告 check.xlsx。".into(),
        );

        let (s1, _, req1) = chat.request_no_auto_confirm();
        let sys1 = req1["messages"][0]["content"].as_str().unwrap().to_owned();
        let tools1 = serde_json::to_string(&req1["tools"]).unwrap();
        let req1_msgs = req1["messages"].as_array().unwrap();
        assert!(
            req1_msgs.iter().any(|m| {
                m["content"].as_str().is_some_and(|c| {
                    c.contains("load_skill") && c.contains("ledger_reconcile")
                })
            }),
            "opening request should advertise compact skill catalog in environment context"
        );
        assert!(
            !req1.to_string().contains("reconcile_ledgers(left, right"),
            "full playbook instructions must stay behind progressive disclosure"
        );
        let offered: Vec<&str> = req1["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(
            offered.contains(&"load_skill")
                && offered.contains(&"run_python")
                && offered.contains(&"apply_workbook_patch"),
            "no keyword tool restriction; full toolset must stay available: {offered:?}"
        );

        // Round 1: Model dynamically loads the `ledger_reconcile` skill (read-only, zero confirmation).
        respond(
            s1,
            tool_event("load_skill", json!({"skill_id": "ledger_reconcile"})),
        );
        let (s2, _, req2) = chat.request_no_auto_confirm();
        assert_eq!(req2["messages"][0]["content"].as_str().unwrap(), sys1);
        assert_eq!(serde_json::to_string(&req2["tools"]).unwrap(), tools1);
        let skill_obs: JsonValue =
            serde_json::from_str(last_tool_message(&req2)["content"].as_str().unwrap()).unwrap();
        assert_eq!(skill_obs["ok"], true, "{skill_obs}");
        assert_eq!(skill_obs["skill"]["id"], "ledger_reconcile");
        let instructions = skill_obs["skill"]["instructions"].as_str().unwrap();
        assert!(instructions.contains("reconcile_ledgers") && instructions.contains("ledger_check"));

        // Round 2: Model executes `reconcile_ledgers` inside `run_python` -> requires approval before writing disk.
        respond(
            s2,
            tool_event(
                "run_python",
                json!({
                    "summary": "按分次付款核销全部订单与回款并导出 check.xlsx",
                    "allow_workbook_writes": false,
                    "allow_disk_exports": true,
                    "code": "reconcile_ledgers({'folder':'/input/orders'}, {'folder':'/input/payments'}, mode='one_to_many', report='check.xlsx', verify_all=True)"
                }),
            ),
        );
        chat.poll_until(|a| a.ai.confirmation_label.is_some());
        assert!(!out.join("check.xlsx").exists(), "export must wait for user confirmation");
        chat.app.answer_ai_confirmation(true, &chat.ctx);

        let (s3, _, req3) = chat.request_no_auto_confirm();
        assert_eq!(
            req3["messages"][0]["content"].as_str().unwrap(),
            sys1,
            "system prompt must stay byte-identical even after financial reconciliation"
        );
        assert_eq!(serde_json::to_string(&req3["tools"]).unwrap(), tools1);
        let r: JsonValue =
            serde_json::from_str(last_tool_message(&req3)["content"].as_str().unwrap()).unwrap();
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
            assert_eq!(proof[field], true, "missing {field} in {r}");
        }
        assert_eq!(
            r["value"]["totals_by_currency"]["CNY"]["outstanding_cents"],
            7000
        );
        assert_eq!(
            r["value"]["totals_by_currency"]["CNY"]["unallocated_cents"],
            500
        );
        assert_eq!(r["stats"]["files_exported"], 1);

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
            s3,
            json!({"choices":[{"delta":{"content":"核销报告 check.xlsx 已核验生成：CNY 未收齐 70.00，未分配回款 5.00，共 2 项差异。"}}]}),
        );
        chat.poll_until(|a| !a.ai.busy);
        let m = chat.app.ai.messages.last().unwrap();
        assert_eq!(m.exported_files.len(), 1);
        assert_eq!(m.exported_files[0].virtual_path, "/output/check.xlsx");
        assert!(!chat.app.undo.can_undo() && m.undo_ids.is_empty());
    }

    // Phase 2: Displaced Excel table (title + repeated header + footer) vs CSV cent-exact
    // reconciliation via `analyze_tables` preserves exact offsetting-difference detection.
    {
        let mut chat = Conversation::new();
        chat.app.ai.cfg.enable_rollout = false;
        let root = chat._env.path("displaced_ledgers");
        std::fs::create_dir_all(&root).unwrap();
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
            .start_ai_prompt("请按订单号逐笔对账，不修改原表".into());
        let (s1, _, _) = chat.request_no_auto_confirm();
        respond(
            s1,
            tool_event(
                "run_python",
                json!({
                    "summary": "核对两份订单明细",
                    "allow_workbook_writes": false,
                    "code": "analyze_tables({'path':'/input/a.xlsx'}, {'path':'/input/b.csv'}, reconcile=True)"
                }),
            ),
        );
        chat.poll_until(|a| a.ai.confirmation_label.is_some());
        chat.app.answer_ai_confirmation(true, &chat.ctx);
        let (s2, _, req2) = chat.request_no_auto_confirm();
        let result: JsonValue =
            serde_json::from_str(last_tool_message(&req2)["content"].as_str().unwrap()).unwrap();
        assert_eq!(result["ok"], true, "{result}");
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

        respond(
            s2,
            json!({"choices":[{"delta":{"content":"发现 2 笔 0.01 元互抵金额差异，原表未改动。"}}]}),
        );
        chat.poll_until(|a| !a.ai.busy);
        assert!(!chat.app.undo.can_undo() && chat.app.ai.messages.last().unwrap().undo_ids.is_empty());
    }
}

#[test]
fn codex_progressive_disclosure_table_combine_bad_mapping_recovery_e2e() {
    let mut chat = Conversation::new();
    chat.app.ai.cfg.enable_rollout = false;
    let dir = chat._env.path("combine_inputs");
    let out = chat._env.path("combine_out");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.csv"), "\u{feff}订单号,金额\n001,100\n").unwrap();
    std::fs::write(dir.join("b.csv"), "\u{feff}金额,单号,备注\n20,002,样本\n").unwrap();
    chat.app.ai.add_sandbox_mount(chat.app.doc_uid, dir);
    chat.app.ai.sandbox_output_dir = Some(out.clone());

    chat.app.start_ai_prompt(
        "合并所有附件为 result.xlsx，只保留订单号和金额两列，保留文本前导零。".into(),
    );
    let (s1, req1) = chat.request();
    let sys1 = req1["messages"][0]["content"].as_str().unwrap().to_owned();
    respond(
        s1,
        tool_event("load_skill", json!({"skill_id": "table_combine"})),
    );

    let (s2, req2) = chat.request();
    assert_eq!(req2["messages"][0]["content"].as_str().unwrap(), sys1);
    let skill_obs: JsonValue =
        serde_json::from_str(last_tool_message(&req2)["content"].as_str().unwrap()).unwrap();
    assert_eq!(skill_obs["skill"]["id"], "table_combine");

    // Attempt 1: ambiguous column header on b.csv fails cleanly with zero disk export.
    respond(
        s2,
        tool_event(
            "run_python",
            json!({
                "summary": "尝试自动合并目录表格",
                "allow_workbook_writes": false,
                "allow_disk_exports": true,
                "code": "combine_tables({'folder':'/input'}, 'result.xlsx', True)"
            }),
        ),
    );
    let (s3, req3) = chat.request();
    assert_eq!(req3["messages"][0]["content"].as_str().unwrap(), sys1);
    let failed_obs: JsonValue =
        serde_json::from_str(last_tool_message(&req3)["content"].as_str().unwrap()).unwrap();
    assert_eq!(failed_obs["ok"], false, "{failed_obs}");
    assert_eq!(failed_obs["combine_check"]["failed"], true, "{failed_obs}");
    assert!(!out.join("result.xlsx").exists());
    assert!(!chat.app.undo.can_undo());

    // Attempt 2: model supplies explicit column mapping and succeeds with full verification.
    respond(
        s3,
        tool_event(
            "run_python",
            json!({
                "summary": "显式映射单号与金额列并导出 result.xlsx",
                "allow_workbook_writes": false,
                "allow_disk_exports": true,
                "code": "combine_tables([{'path':'/input/a.csv','columns':{'订单号':1,'金额':2}},{'path':'/input/b.csv','columns':{'订单号':2,'金额':1}}], report='result.xlsx', verify_all=True)"
            }),
        ),
    );
    let (s4, req4) = chat.request();
    assert_eq!(req4["messages"][0]["content"].as_str().unwrap(), sys1);
    let ok_obs: JsonValue =
        serde_json::from_str(last_tool_message(&req4)["content"].as_str().unwrap()).unwrap();
    assert_eq!(ok_obs["ok"], true, "{ok_obs}");
    assert_eq!(ok_obs["combine_check"]["report_verified"], true, "{ok_obs}");
    assert_eq!(ok_obs["combine_check"]["coverage_verified"], true, "{ok_obs}");
    assert_eq!(ok_obs["combine_check"]["rows"], 2, "{ok_obs}");

    let book = sheetcore::xlsx::load(&out.join("result.xlsx")).unwrap();
    assert_eq!(
        book.sheets
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["汇总明细", "来源清单", "字段映射"]
    );
    assert_eq!(book.sheet(0).value(1, 2), Value::Text("001".into()));
    assert_eq!(book.sheet(0).value(2, 2), Value::Text("002".into()));
    assert_eq!(book.sheet(0).value(2, 3), Value::Text("20".into()));

    respond(s4, json!({"choices":[{"delta":{"content":"已修正列映射并生成 result.xlsx。"}}]}));
    chat.poll_until(|a| !a.ai.busy);
    let m = chat.app.ai.messages.last().unwrap();
    assert_eq!(m.exported_files.len(), 1);
    assert!(!chat.app.undo.can_undo() && m.undo_ids.is_empty());
}

#[test]
fn business_skills_separate_preview_and_export_without_copying_user_text() {
    let mut chat = Conversation::new();
    chat.app.ai.cfg.enable_rollout = false;
    let prompt = "样本 Case_Ledger_73X。先只预览多表合并，另说明清洗、配图、核销和分组导出步骤。";
    chat.app.start_ai_prompt(prompt.into());
    let (first, _, opening) = chat.request_no_auto_confirm();
    // The model selects the skills. The application supplies the catalog and the playbooks.
    let skills = [
        ("table_combine", ["combine_tables", "report=None", "combine_check"]),
        ("sheet_split_export", ["export_filtered_xlsx", "allow_disk_exports", "exported_files"]),
        ("data_clean_dedup", ["match_keys", "deduplicate", "apply_workbook_patch"]),
        ("image_batch_insert", ["match_keys", "wb_insert_images", "verify_files"]),
        ("ledger_reconcile", ["analyze_tables", "reconcile_ledgers", "ledger_check"]),
    ];
    let catalog = opening["messages"].as_array().unwrap().iter()
        .filter_map(|m| m["content"].as_str())
        .find(|s| s.contains("load_skill") && s.contains("table_combine"))
        .expect("skill catalog");
    let calls: Vec<_> = skills.iter().enumerate().map(|(i, (id, _))| {
        assert!(catalog.contains(*id), "{id}");
        json!({
            "index": i, "id": format!("call_{id}"), "type": "function",
            "function": {"name": "load_skill", "arguments": json!({"skill_id": id}).to_string()}
        })
    }).collect();
    respond(first, json!({"choices":[{"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}));
    let (last, _, loaded) = chat.request_no_auto_confirm();
    for request in [&opening, &loaded] {
        assert!(request["messages"].as_array().unwrap().iter().any(|m| {
            m["role"] == "user" && m["content"].as_str().is_some_and(|s| s.contains(prompt))
        }));
        // Count the original user message, including any second copy in generated context.
        assert_eq!(request.to_string().to_ascii_lowercase().matches("case_ledger_73x").count(), 1);
    }
    for (id, terms) in skills {
        let result = sheet_observation(&loaded, &format!("call_{id}"));
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["skill"]["id"], id);
        let instructions = result["skill"]["instructions"].as_str().unwrap();
        for term in terms {
            assert!(instructions.contains(term), "{id}: missing {term}");
        }
        if id == "table_combine" {
            assert!(!instructions.contains("export_new_xlsx"));
            assert!(!instructions.contains("export_filtered_xlsx"));
        }
    }
    respond(last, json!({"choices":[{"delta":{"content":"已列出步骤。"}}]}));
    chat.poll_until(|app| !app.ai.busy);
    assert!(!chat.app.undo.can_undo());
    assert!(chat.app.ai.messages.last().unwrap().exported_files.is_empty());
}

#[test]
fn monty_slices_recalculate_before_the_next_batch_reads_formulas() {
    let mut chat = Conversation::new();
    chat.app.ai.cfg.enable_rollout = false;
    chat.app.ai.cfg.code_backend = crate::ai_runtime::traits::SandboxBackendKind::Monty;
    chat.app.start_ai_prompt("首批填入金额和倍数公式，下一批把公式结果复制为值。".into());
    let (first, _, _) = chat.request_no_auto_confirm();
    respond(
        first,
        tool_event(
            "run_python",
            json!({
                "summary": "第二批读取第一批写入的公式",
                "code": r#"for i in range(batch_start, batch_end):
    if i == 0:
        wb_set_cell(1, 1, 21)
        wb_set_cell(1, 2, None, formula='=A1*2')
    else:
        value = wb_read_range('B1:B1')['values'][0][0]
        assert value == 42, str(value)
        wb_set_cell(1, 3, value)"#,
                "slice": {"total": 2, "batch_size": 1, "mode": "workbook", "unit": "items"}
            }),
        ),
    );
    chat.poll_until(|app| app.ai.confirmation_label.is_some());
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Empty);
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    let (last, _, body) = chat.request_no_auto_confirm();
    let result = sheet_observation(&body, "call_unit");
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["slice_report"]["batches_completed"], 2);
    assert_eq!(result["slice_report"]["cells_written"], 3);
    let sheet = chat.app.wb.sheet(0);
    assert_eq!(sheet.value(0, 0), Value::Number(21.0));
    assert_eq!(sheet.get(0, 1).unwrap().formula.as_deref(), Some("A1*2"));
    // A literal, captured inside the second batch, cannot be repaired by a later recalc.
    assert_eq!(sheet.value(0, 2), Value::Number(42.0));
    assert!(sheet.get(0, 2).unwrap().formula.is_none());
    respond(last, json!({"choices":[{"delta":{"content":"两批已完成。"}}]}));
    chat.poll_until(|app| !app.ai.busy);
    assert_eq!(chat.app.ai.messages.last().unwrap().undo_ids.len(), 2);
    chat.app.undo_last_ai_change();
    for col in 0..3 {
        assert!(chat.app.wb.sheet(0).get(0, col).is_none());
    }
}

#[test]
fn monty_one_call_observes_its_own_formula_inputs_before_publishing_literals() {
    use crate::open_formula_tests::recalc_receipts::{
        assert_cache, finish_calculation, finish_save, offline_open,
    };
    let mut chat = Conversation::new();
    chat._env.sc("SC_AUTO_SHARE", "0");
    chat.app.app.autosave = false;
    chat.app.app.prefs.backup_enabled = false;
    chat.app.doc.collab.auto_share = false;
    chat.app.workspace.show_start = false;
    chat.app.workspace.has_open_workbook = true;
    chat.app.ai.cfg.enable_rollout = false;
    chat.app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
    chat.app.ai.cfg.code_backend = crate::ai_runtime::traits::SandboxBackendKind::Monty;
    crate::install_fonts(&chat.ctx);
    let sheet = chat.app.wb.sheet_mut(0);
    sheet.set(
        0,
        0,
        Cell {
            value: Value::Number(2.),
            formula: None,
        },
    );
    sheet.set(
        0,
        1,
        Cell {
            value: Value::Empty,
            formula: Some("=A1*5".into()),
        },
    );
    chat.app.recalc_all_and_deps_adaptive();
    finish_calculation(&mut chat.app, &chat.ctx);
    let depth = chat.app.undo.depth().0;
    assert_eq!(chat.app.wb.sheet(0).value(0, 1), Value::Number(10.));
    chat.app.start_ai_prompt(
        "把 B1 的原结果抄到 D1，再将 A1 改成 12，把新的 B1 结果记录为 C1 的常量。".into(),
    );
    let (first, _, _) = chat.request_no_auto_confirm();
    respond(
        first,
        tool_event(
            "run_python",
            json!({
                "summary": "在同一次运行里保留调整前后的金额",
                "allow_workbook_writes": true,
                "allow_disk_exports": false,
                "code": r#"before = wb_read_range('B1:B1')['values'][0][0]
wb_set_cell(1, 4, before)
wb_set_cell(1, 1, 12)
after = wb_read_range('B1:B1')['values'][0][0]
wb_set_cell(1, 3, after)
[before, after]"#,
            }),
        ),
    );
    chat.poll_until(|a| a.ai.confirmation_label.is_some());
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Number(2.));
    for c in [2, 3] {
        assert_eq!(chat.app.wb.sheet(0).value(0, c), Value::Empty);
    }
    assert_eq!(chat.app.undo.depth().0, depth);
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    let (last, _, body) = chat.request_no_auto_confirm();
    let outcome = sheet_observation(&body, "call_unit");
    assert_eq!(outcome["ok"], true, "{outcome}");
    assert!(chat.app.ai.confirmation_label.is_none());
    respond(
        last,
        json!({"choices":[{"delta":{"content":"已记录两次结果。"}}]}),
    );
    chat.poll_until(|a| !a.ai.busy);
    finish_calculation(&mut chat.app, &chat.ctx);
    let check = |wb: &sheetcore::Workbook| {
        let s = wb.sheet(0);
        assert_eq!(s.value(0, 0), Value::Number(12.));
        assert_eq!(s.value(0, 1), Value::Number(60.));
        assert_eq!(s.formula_of(0, 1).unwrap().trim_start_matches('='), "A1*5");
        assert_eq!(s.value(0, 3), Value::Number(10.), "D1 records the pre-edit read");
        assert_eq!(s.value(0, 2), Value::Number(60.), "C1 records the post-edit read");
        assert!(s.formula_of(0, 2).is_none() && s.formula_of(0, 3).is_none());
    };
    check(&chat.app.wb);
    assert_eq!(chat.app.undo.depth().0, depth + 1);
    let path = chat._env.path("amounts.xlsx");
    chat._env.sc("SC_SAVE_AS", path.to_str().unwrap());
    assert!(chat.app.command_exec("FileSaveAs", &chat.ctx));
    assert!(chat.app.has_pending_save(), "{}", chat.app.status);
    finish_save(&mut chat.app, &chat.ctx, &path);
    assert_cache(&path, &[("A1", 12.), ("B1", 60.), ("C1", 60.), ("D1", 10.)]);
    let (fresh, _) = offline_open(&path);
    check(&fresh.wb);
    drop(fresh);
    chat.app.do_undo(false);
    finish_calculation(&mut chat.app, &chat.ctx);
    assert_eq!(chat.app.undo.depth().0, depth);
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Number(2.));
    assert_eq!(chat.app.wb.sheet(0).value(0, 1), Value::Number(10.));
    for c in [2, 3] {
        assert_eq!(chat.app.wb.sheet(0).value(0, c), Value::Empty);
    }
}


#[test]
fn codex_internalized_slice_batching_and_rollout_resume_e2e() {
    let mut chat = Conversation::new();
    chat.app.ai.cfg.enable_rollout = true;
    chat.app.ai.cfg.api_key = "sk-local-secret-do-not-persist-123456".into();

    chat.app.start_ai_prompt("分 5 批写入 1 到 10 编号".into());
    let (first, _, _) = chat.request_no_auto_confirm();
    respond(
        first,
        tool_event(
            "run_python",
            json!({
                "summary": "分批写 10 行编号",
                "code": "for i in range(batch_start, batch_end):\n    wb_set_cell(i + 1, 1, i + 1)",
                "slice": {"total": 10, "batch_size": 2, "mode": "workbook", "unit": "rows"}
            }),
        ),
    );
    chat.poll_until(|app| app.ai.confirmation_label.is_some());
    chat.app.answer_ai_confirmation(true, &chat.ctx);

    // InternalizedSliceRunner executes all 5 slices with ONE approval and ZERO intermediate LLM requests.
    let (second, _, body) = chat.request_no_auto_confirm();
    assert!(chat.app.ai.confirmation_label.is_none());
    let replies: Vec<&JsonValue> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(replies.len(), 1, "slice batching must return one consolidated tool result");
    assert_eq!(replies[0]["tool_call_id"], "call_unit");
    let result: JsonValue = serde_json::from_str(replies[0]["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["slice_report"]["batches_completed"], 5, "{result}");
    assert_eq!(result["slice_report"]["completed"], 10, "{result}");
    assert_eq!(result["slice_report"]["cells_written"], 10, "{result}");

    respond(second, json!({"choices":[{"delta":{"content":"5 批共 10 行编号写入完成。"}}]}));
    chat.poll_until(|app| !app.ai.busy);
    for row in 0..10u32 {
        assert_eq!(
            chat.app.wb.sheet(0).value(row, 0),
            Value::Number(f64::from(row + 1))
        );
    }
    let last_msg = chat.app.ai.messages.last().unwrap();
    assert_eq!(
        last_msg.undo_ids.len(),
        5,
        "all 5 slice commit undo_ids must be collected for one-click undo"
    );
    assert!(
        matches!(chat.listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "no stray intermediate HTTP requests may be sent during slicing"
    );

    // One-click AI undo cleanly reverts all 5 slices.
    chat.app.undo_last_ai_change();
    for row in 0..10u32 {
        assert_eq!(chat.app.wb.sheet(0).value(row, 0), Value::Empty);
    }

    // Verify JSONL Rollout persistence in isolated TestEnv, secret redaction, and session resume.
    let rollouts = chat.app.list_ai_rollouts();
    assert!(!rollouts.is_empty(), "rollout JSONL must be persisted in TestEnv");
    assert!(
        rollouts[0].starts_with(crate::test_env::run_root()),
        "rollout must stay strictly inside TestEnv: {:?}",
        rollouts[0]
    );
    let raw_jsonl = std::fs::read_to_string(&rollouts[0]).unwrap();
    assert!(
        !raw_jsonl.contains("sk-local-secret-do-not-persist-123456"),
        "rollout JSONL must NEVER persist API keys"
    );

    chat.app.new_ai_chat();
    assert!(chat.app.ai.messages.is_empty());
    chat.app.resume_ai_rollout(&rollouts[0]).unwrap();
    assert!(
        chat.app
            .ai
            .messages
            .iter()
            .any(|m| m.content.contains("5 批共 10 行编号写入完成")),
        "resumed timeline must restore Turn 1 output: {:?}",
        chat.app.ai.messages
    );

    chat.app.start_ai_prompt("复述刚才写了多少行".into());
    let (third, _, req3) = chat.request_no_auto_confirm();
    assert!(
        req3.to_string().contains("5 批共 10 行编号写入完成"),
        "resumed session must send Turn 1 transcript to provider"
    );
    respond(third, json!({"choices":[{"delta":{"content":"刚才共分 5 批写入了 10 行。"}}]}));
    chat.poll_until(|app| !app.ai.busy);
    assert_eq!(
        chat.app.ai.messages.last().unwrap().content,
        "刚才共分 5 批写入了 10 行。"
    );
}

#[test]
fn codex_reasoning_effort_and_interleaved_timeline_e2e() {
    use crate::ai_runtime::protocol::{ApprovalDecision, ReasoningEffort, WireApi};

    let mut chat = Conversation::new();
    chat.app.ai.cfg.wire_api = WireApi::Responses;
    chat.app.ai.cfg.reasoning_effort = Some(ReasoningEffort::High);
    chat.app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
    chat.app.ai.cfg.confirm_blank_writes = true;
    chat.app.ai.cfg.enable_rollout = true;

    chat.app
        .start_ai_prompt("先用 Python 验算 12+30，再加载核销技能并写表".into());

    // Round 1: Verify Responses API payload carries `reasoning: {effort: "high", summary: "auto"}`
    // and `include: ["reasoning.encrypted_content"]`, then stream reasoning + note + `run_python`.
    let (stream1, path1, req1) = chat.request_no_auto_confirm();
    assert_eq!(path1, "/v1/responses");
    assert_eq!(req1["reasoning"]["effort"], "high", "{req1}");
    assert_eq!(req1["reasoning"]["summary"], "auto", "{req1}");
    assert!(
        req1["include"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v == "reasoning.encrypted_content")),
        "high reasoning effort must request encrypted_content: {req1}"
    );

    let py_args = json!({
        "summary": "计算 12+30",
        "allow_workbook_writes": false,
        "code": "total = 12 + 30\nprint('SUM=', total)\ntotal"
    })
    .to_string();
    respond_responses_sse(
        stream1,
        &[
            (
                "response.created",
                json!({"type": "response.created", "response": {"id": "resp_tl_1"}}),
            ),
            (
                "response.reasoning_summary_text.delta",
                json!({"type": "response.reasoning_summary_text.delta", "delta": "第一轮思考：先在沙箱运行 Python 验算 12+30。"}),
            ),
            (
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "reasoning",
                        "id": "rs_tl_1",
                        "summary": [{"type": "summary_text", "text": "第一轮思考：先在沙箱运行 Python 验算 12+30。"}],
                        "encrypted_content": "enc_tl_r1"
                    }
                }),
            ),
            (
                "response.output_text.delta",
                json!({"type": "response.output_text.delta", "delta": "我先运行 Python 沙箱核算结果。"}),
            ),
            (
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 1,
                    "item": {
                        "type": "function_call",
                        "id": "fc_tl_py",
                        "call_id": "call_tl_py",
                        "name": "run_python",
                        "arguments": py_args
                    }
                }),
            ),
            (
                "response.completed",
                json!({"type": "response.completed", "response": {"id": "resp_tl_1"}}),
            ),
        ],
    );

    chat.poll_until(|app| app.ai.pending_approval.is_some());
    assert_eq!(
        chat.app.ai.pending_approval.as_ref().unwrap().tool_name,
        "run_python"
    );
    // Approve `run_python` and queue a mid-turn steer right after.
    chat.app
        .resolve_ai_approval(ApprovalDecision::Approve, &chat.ctx);
    chat.app
        .steer_ai_turn("加载账表核销技能后再决定写入位置".into());

    // Round 2: Model sees Python stdout (`SUM= 42`) + Steer, then calls `load_skill` + `set_cells`.
    let (stream2, path2, req2) = chat.request_no_auto_confirm();
    assert_eq!(path2, "/v1/responses");
    let req2_str = req2.to_string();
    assert!(req2_str.contains("SUM= 42"), "missing python stdout in req2: {req2_str}");
    assert!(
        req2_str.contains("加载账表核销技能后再决定写入位置"),
        "missing steer text in req2: {req2_str}"
    );

    let skill_args = json!({"skill_id": "ledger_reconcile"}).to_string();
    let set_args = json!({"edits": [{"cell": "A1", "value": 42}]}).to_string();
    respond_responses_sse(
        stream2,
        &[
            (
                "response.created",
                json!({"type": "response.created", "response": {"id": "resp_tl_2"}}),
            ),
            (
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "function_call",
                        "id": "fc_tl_skill",
                        "call_id": "call_tl_skill",
                        "name": "load_skill",
                        "arguments": skill_args
                    }
                }),
            ),
            (
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 1,
                    "item": {
                        "type": "function_call",
                        "id": "fc_tl_deny",
                        "call_id": "call_tl_deny",
                        "name": "set_cells",
                        "arguments": set_args
                    }
                }),
            ),
            (
                "response.completed",
                json!({"type": "response.completed", "response": {"id": "resp_tl_2"}}),
            ),
        ],
    );

    // `load_skill` auto-runs (read-only); `set_cells` pauses for approval -> Deny with reason!
    chat.poll_until(|app| app.ai.pending_approval.is_some());
    assert_eq!(
        chat.app.ai.pending_approval.as_ref().unwrap().tool_name,
        "set_cells"
    );
    chat.app.resolve_ai_approval(
        ApprovalDecision::Deny {
            reason: "不要写入 A1，只汇报计算结果".into(),
        },
        &chat.ctx,
    );
    assert!(chat.app.ai.busy, "denying approval must keep turn active");

    // Round 3: Trigger reactive context overflow -> `/v1/responses/compact` -> `Compacted` node!
    let (mut stream3, path3, req3) = chat.request_no_auto_confirm();
    assert_eq!(path3, "/v1/responses");
    assert!(
        req3.to_string().contains("不要写入 A1，只汇报计算结果"),
        "denial reason must be fed back to model: {req3}"
    );
    let overflow_body = r#"{"error":{"message":"maximum context length exceeded"}}"#;
    write!(
        stream3,
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        overflow_body.len(),
        overflow_body
    )
    .unwrap();

    let (mut compact_stream, compact_path, _compact_req) = chat.request_no_auto_confirm();
    assert_eq!(compact_path, "/v1/responses/compact");
    let compact_payload = json!({
        "id": "resp_tl_cmp",
        "object": "response.compaction",
        "output": [
            {
                "type": "compaction",
                "summary": "已压缩前期计算与拒绝反馈上下文，保留结果 42",
                "encrypted_content": "cmp_enc_tl_1"
            }
        ],
        "usage": {
            "input_tokens": 900,
            "output_tokens": 60,
            "total_tokens": 960
        }
    })
    .to_string();
    write!(
        compact_stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        compact_payload.len(),
        compact_payload
    )
    .unwrap();

    // Round 4: Post-compaction retry streams Round 2 reasoning + final answer.
    let (stream4, path4, req4) = chat.request_no_auto_confirm();
    assert_eq!(path4, "/v1/responses");
    assert_eq!(req4["reasoning"]["effort"], "high", "{req4}");
    respond_responses_sse(
        stream4,
        &[
            (
                "response.created",
                json!({"type": "response.created", "response": {"id": "resp_tl_4"}}),
            ),
            (
                "response.reasoning_summary_text.delta",
                json!({"type": "response.reasoning_summary_text.delta", "delta": "第二轮思考：已遵守拒绝反馈，仅回报 12+30=42。"}),
            ),
            (
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "reasoning",
                        "id": "rs_tl_2",
                        "summary": [{"type": "summary_text", "text": "第二轮思考：已遵守拒绝反馈，仅回报 12+30=42。"}],
                        "encrypted_content": "enc_tl_r2"
                    }
                }),
            ),
            (
                "response.output_text.delta",
                json!({"type": "response.output_text.delta", "delta": "验算结果 12 + 30 = 42，已按要求未写入 A1。"}),
            ),
            (
                "response.completed",
                json!({"type": "response.completed", "response": {"id": "resp_tl_4"}}),
            ),
        ],
    );

    chat.poll_until(|app| !app.ai.busy);
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Empty);

    let last = chat.app.ai.messages.last().expect("assistant message");
    assert!(last.error.is_none(), "unexpected error: {:?}", last.error);
    assert_eq!(last.content, "验算结果 12 + 30 = 42，已按要求未写入 A1。");

    let tl = &last.timeline;
    let idx_r1 = tl
        .iter()
        .position(|e| {
            !e.expanded
                && matches!(
                    &e.kind,
                    AiTimelineKind::Reasoning {
                        round: 1,
                        live: false,
                        text,
                        ..
                    } if text.contains("第一轮思考")
                )
        })
        .unwrap_or_else(|| panic!("missing auto-collapsed Reasoning round 1: {tl:#?}"));
    let idx_note = tl
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                AiTimelineKind::AssistantNote { text, .. } if text.contains("先运行 Python 沙箱")
            )
        })
        .unwrap_or_else(|| panic!("missing AssistantNote: {tl:#?}"));
    let idx_py = tl
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                AiTimelineKind::ToolCall {
                    tool_name,
                    status: AiTimelineToolStatus::Ok,
                    python_code: Some(code),
                    output_detail,
                    ..
                } if tool_name == "run_python"
                    && code.contains("total = 12 + 30")
                    && output_detail.contains("SUM= 42")
            )
        })
        .unwrap_or_else(|| panic!("missing completed run_python ToolCall: {tl:#?}"));
    let idx_steer = tl
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                AiTimelineKind::Steer { text, .. } if text.contains("加载账表核销技能后再决定写入位置")
            )
        })
        .unwrap_or_else(|| panic!("missing Steer node: {tl:#?}"));
    let idx_skill = tl
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                AiTimelineKind::SkillLoaded {
                    skill_id,
                    skill_name,
                    ..
                } if skill_id == "ledger_reconcile" && !skill_name.is_empty()
            )
        })
        .unwrap_or_else(|| panic!("missing SkillLoaded node: {tl:#?}"));
    let idx_denied = tl
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                AiTimelineKind::ApprovalDenied {
                    tool_name,
                    reason,
                    ..
                } if tool_name == "set_cells" && reason.contains("不要写入 A1")
            )
        })
        .unwrap_or_else(|| panic!("missing ApprovalDenied node: {tl:#?}"));
    let idx_compact = tl
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                AiTimelineKind::Compacted {
                    mode_label,
                    summary_preview: Some(prev),
                    ..
                } if mode_label == "远端压缩" && prev.contains("已压缩前期计算与拒绝反馈上下文")
            )
        })
        .unwrap_or_else(|| panic!("missing Compacted node: {tl:#?}"));
    let idx_r2 = tl
        .iter()
        .position(|e| {
            !e.expanded
                && matches!(
                    &e.kind,
                    AiTimelineKind::Reasoning {
                        round: 2,
                        live: false,
                        text,
                        ..
                    } if text.contains("第二轮思考")
                )
        })
        .unwrap_or_else(|| panic!("missing auto-collapsed Reasoning round 2: {tl:#?}"));

    assert!(
        idx_r1 < idx_note
            && idx_note < idx_py
            && idx_py < idx_steer
            && idx_steer < idx_skill
            && idx_skill < idx_denied
            && idx_denied < idx_compact
            && idx_compact < idx_r2,
        "timeline nodes out of chronological order: r1={idx_r1}, note={idx_note}, py={idx_py}, steer={idx_steer}, skill={idx_skill}, denied={idx_denied}, compact={idx_compact}, r2={idx_r2}\n{tl:#?}"
    );

    // Rollout resume reconstructs final answer and post-compaction timeline nodes cleanly.
    let rollouts = chat.app.list_ai_rollouts();
    assert!(!rollouts.is_empty(), "expected persisted rollout file");
    chat.app.new_ai_chat();
    chat.app.resume_ai_rollout(&rollouts[0]).unwrap();
    let resumed_assistant = chat
        .app
        .ai
        .messages
        .iter()
        .rev()
        .find(|m| m.role == AiRole::Assistant)
        .expect("resumed assistant message");
    assert_eq!(
        resumed_assistant.content,
        "验算结果 12 + 30 = 42，已按要求未写入 A1。"
    );
    let resumed_cmp_idx = resumed_assistant
        .timeline
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                AiTimelineKind::Compacted {
                    mode_label,
                    summary_preview: Some(prev),
                    ..
                } if mode_label == "远端压缩" && prev.contains("已压缩前期计算与拒绝反馈上下文")
            )
        })
        .unwrap_or_else(|| {
            panic!(
                "resumed timeline must restore leading CompactionSummary as Compacted node: {:#?}",
                resumed_assistant.timeline
            )
        });
    let resumed_r2_idx = resumed_assistant
        .timeline
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                AiTimelineKind::Reasoning { text, live: false, .. } if text.contains("第二轮思考")
            )
        })
        .unwrap_or_else(|| {
            panic!(
                "resumed timeline should restore Reasoning item: {:#?}",
                resumed_assistant.timeline
            )
        });
    assert!(
        resumed_cmp_idx < resumed_r2_idx,
        "restored Compacted node ({resumed_cmp_idx}) must precede post-compaction Reasoning ({resumed_r2_idx})"
    );
}
