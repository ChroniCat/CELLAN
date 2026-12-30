//! Production session, loopback HTTP and the real workbook host. A retried round belongs to the
//! same turn, so it asks at the same cumulative overwrite as an uninterrupted one.
use super::tests::{MockLlmServer as Llm, number, poll_until_done, runtime_app};
use super::*;
use crate::test_env::TestEnv;
use std::io::Write as _;
use std::time::{Duration, Instant};

fn cells(first: u32, last: u32) -> JsonValue {
    let edits: Vec<_> = (first..=last).map(|r| json!({"cell": format!("A{r}"), "value": 99})).collect();
    json!({ "edits": edits })
}

fn refuse(server: &Llm, app: &mut SheetApp, ctx: &egui::Context) {
    let (mut stream, _) = server.accept(app, ctx);
    let body = r#"{"error":{"message":"synthetic outage"}}"#;
    write!(stream, "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    drop(stream);
    poll_until_done(app, ctx);
}

/// 49 cells are overwritten first; the turn then either goes on or fails and is retried.
fn after_49_cells(ctx: &egui::Context, server: &Llm, fail: bool) -> Box<SheetApp> {
    let mut app = runtime_app(ctx, &server.base_url);
    app.ai.cfg.execution_mode = AiExecutionMode::Auto;
    for r in 0..60 {
        app.wb.sheet_mut(0).set(r, 0, number(7.0));
    }
    app.start_ai_prompt("把 A 列改成 99".into());
    let (first, _) = server.accept(&mut app, ctx);
    Llm::send_tool_call(first, "write49", "set_cells", &cells(1, 49));
    if fail {
        refuse(server, &mut app, ctx);
        assert!(app.can_retry_ai_round(), "{}", app.ai.status_hint);
        app.retry_failed_ai_round();
    }
    let (next, _) = server.accept(&mut app, ctx);
    assert_eq!(app.wb.sheet(0).value(48, 0), Value::Number(99.0));
    assert_eq!(app.undo.depth().0, 1, "前 49 格只写一次");
    Llm::send_tool_call(next, "write1", "set_cells", &cells(50, 50));
    app
}

fn wait_for_prompt(app: &mut SheetApp, ctx: &egui::Context) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(12) {
        app.poll_ai(ctx);
        if app.ai.pending_approval.is_some() {
            return true;
        }
        if app.wb.sheet(0).value(49, 0) != Value::Number(7.0) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    panic!("timeout: {}", app.ai.status_hint);
}

fn finish(server: &Llm, app: &mut SheetApp, ctx: &egui::Context) {
    let (last, _) = server.accept(app, ctx);
    Llm::send_text(last, "完成");
    poll_until_done(app, ctx);
}

#[test]
fn m5p1_898_a_retried_round_keeps_the_turns_overwrite_count() {
    let env = TestEnv::new("m5p1-898");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for fail in [false, true] {
        let server = Llm::bind();
        let mut app = after_49_cells(&ctx, &server, fail);
        assert!(wait_for_prompt(&mut app, &ctx), "失败重试={fail}：累计第 50 格必须先确认");
        app.resolve_ai_approval(ApprovalDecision::Deny { reason: "先不改".into() }, &ctx);
        finish(&server, &mut app, &ctx);
        assert_eq!(app.wb.sheet(0).value(49, 0), Value::Number(7.0), "拒绝后 A50 保持 7");
        assert_eq!(app.undo.depth().0, 1);
    }
}

#[test]
fn m5p1_898_confirming_and_a_new_turn_each_start_a_new_count() {
    let env = TestEnv::new("m5p1-898-approve");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let server = Llm::bind();
    let mut app = after_49_cells(&ctx, &server, true);
    assert!(wait_for_prompt(&mut app, &ctx));
    app.resolve_ai_approval(ApprovalDecision::Approve, &ctx);
    // The confirmation covers the 50 cells so far. One more in the same turn needs no prompt.
    let (next, _) = server.accept(&mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(49, 0), Value::Number(99.0));
    Llm::send_tool_call(next, "write51", "set_cells", &cells(51, 51));
    finish(&server, &mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(50, 0), Value::Number(99.0));

    // An independent request counts from zero.
    for r in 0..60 {
        app.wb.sheet_mut(0).set(r, 0, number(7.0));
    }
    app.start_ai_prompt("再改一次".into());
    let (first, _) = server.accept(&mut app, &ctx);
    Llm::send_tool_call(first, "again49", "set_cells", &cells(1, 49));
    finish(&server, &mut app, &ctx);
    assert!(app.ai.pending_approval.is_none());
    assert_eq!(app.wb.sheet(0).value(48, 0), Value::Number(99.0));
    assert_eq!(app.wb.sheet(0).value(49, 0), Value::Number(7.0));
}
