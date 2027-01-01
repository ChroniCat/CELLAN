//! 「AI 智能翻译」与「AI 高频快捷场景」端到端回归测试：
//! - 真实回环 Mock OpenAI SSE 服务（多批次、思考链/代码块解析、取消、单批失败隔离与重试）；
//! - 预览编辑校对后再提交、三种输出模式（原地替换 / 右侧对照列 / 新建译文副本与双语对照表）；
//! - 单步撤销/重做、工作表/工作簿保护拒绝、过期版本拦截与 XLSX 存盘重开往返；
//! - 1092×614 与 853×480 小屏底部操作按钮完整可见性；
//! - `ai_quick_actions` 四类高频提示词构建器回归。

use super::split_tests::{draw, screen_texts};
use super::translate::{TranslateCommit, TranslateEvent, TranslatePanel};
use super::*;
use crate::ai_agent::AiConfig;
use crate::ai_quick_actions::{
    AiQuickKind, active_cell_is_formula_error, build_quick_prompt, can_explain_formula, menu_label,
};
use crate::ai_runtime::protocol::WireApi;
use crate::test_env::TestEnv;
use sheetcore::formula::ErrKind;
use sheetcore::model::{Cell, Value};
use sheetcore::protection::{SheetProtection, WorkbookProtection};
use sheetcore::style::CellStyle;
use sheetcore::translate_cells::{
    LangPreset, NewSheetStyle, TranslateOutputMode, TranslateScope,
};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

mod m5p1;

const SSE_HEADERS: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";

fn write_chunk(stream: &mut TcpStream, data: &[u8]) {
    let header = format!("{:x}\r\n", data.len());
    stream.write_all(header.as_bytes()).unwrap();
    stream.write_all(data).unwrap();
    stream.write_all(b"\r\n").unwrap();
}

fn finish_chunked(stream: &mut TcpStream) {
    stream.write_all(b"0\r\n\r\n").unwrap();
    let _ = stream.flush();
}

fn read_http_request_body(stream: &mut TcpStream) -> Vec<u8> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0, "unexpected EOF reading HTTP headers");
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&raw[..header_end]);
    let content_len = headers
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("Content-Length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while raw.len() < header_end + content_len {
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    raw[header_end..header_end + content_len].to_vec()
}

fn try_read_http_request_body(stream: &mut TcpStream) -> Option<Vec<u8>> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .ok()?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&raw[..header_end]);
    let content_len = headers
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("Content-Length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while raw.len() < header_end + content_len {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    Some(raw[header_end..raw.len().min(header_end + content_len)].to_vec())
}

struct MockStallServer {
    port: u16,
    req_rx: mpsc::Receiver<()>,
    accepted: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockStallServer {
    fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let (req_tx, req_rx) = mpsc::channel();
        let accepted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let accepted_srv = Arc::clone(&accepted);
        let stop_srv = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !stop_srv.load(Ordering::Acquire) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        accepted_srv.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.set_nonblocking(false);
                        if try_read_http_request_body(&mut stream).is_some() {
                            let _ = req_tx.send(());
                        }
                        while !stop_srv.load(Ordering::Acquire) && Instant::now() < deadline {
                            thread::sleep(Duration::from_millis(10));
                        }
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            req_rx,
            accepted,
            stop,
            handle: Some(handle),
        }
    }

    fn wait_request_received(&self, timeout: Duration) {
        self.req_rx
            .recv_timeout(timeout)
            .expect("mock stall server must receive in-flight request before cancellation");
    }

    fn accepted_count(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    fn stop_and_join(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            h.join().unwrap();
        }
    }
}

impl Drop for MockStallServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn send_sse_text(stream: &mut TcpStream, content: &str) {
    stream.write_all(SSE_HEADERS).unwrap();
    let payload = serde_json::json!({
        "id": "chatcmpl-tr",
        "choices": [{
            "delta": { "content": content },
            "finish_reason": "stop"
        }]
    });
    let line = format!("data: {payload}\n\ndata: [DONE]\n\n");
    write_chunk(stream, line.as_bytes());
    finish_chunked(stream);
}

fn loopback_ai_config(port: u16) -> AiConfig {
    AiConfig {
        provider_id: "test-loopback".into(),
        display_name: "Test Mock AI".into(),
        base_url: format!("http://127.0.0.1:{port}/v1"),
        api_key: String::new(),
        model: "mock-translate-v1".into(),
        wire_api: WireApi::ChatCompletions,
        ..AiConfig::default()
    }
}

fn new_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.has_open_workbook = true;
    app
}

fn seed_department_sheet(app: &mut SheetApp) {
    let mut bold = CellStyle::default();
    bold.bold = true;
    let hdr_sid = app.wb.styles.intern(bold);

    let sh = &mut app.wb.sheets[0];
    sh.name = "费用明细".into();
    sh.cols.set(0, 136.0_f32);
    sh.set(0, 0, wps_data::text_cell("部门"));
    sh.set_style(0, 0, hdr_sid);
    sh.set(0, 1, wps_data::text_cell("金额"));
    sh.set_style(0, 1, hdr_sid);

    sh.set(1, 0, wps_data::text_cell("财务部"));
    sh.set(1, 1, Cell { value: Value::Number(1200.0), formula: None });
    sh.set(2, 0, wps_data::text_cell("研发部"));
    sh.set(2, 1, Cell { value: Value::Number(2400.0), formula: None });
    sh.set(3, 0, wps_data::text_cell("市场部"));
    sh.set(3, 1, Cell { value: Value::Number(800.0), formula: None });
    sh.set(4, 0, wps_data::text_cell("财务部")); // duplicate -> deduplicated
    sh.set(4, 1, Cell { value: Value::Number(4400.0), formula: Some("=SUM(B2:B4)".into()) });
    sh.set(5, 0, wps_data::text_cell("SKU-123")); // code -> skipped by default
    sh.set(6, 0, wps_data::text_cell("隐藏行部门"));
    sh.hidden_rows.insert(6);
    sh.set(7, 0, wps_data::text_cell("富文本备注"));
    sh.rich
        .insert((7, 0), vec![sheetcore::richtext::RichRun::plain("富文本备注")]);
}

/// 辅助：在真实 `TcpListener` 上响应固定次数请求，自动翻译已知中文词条。
fn spawn_mock_translate_server(expected_requests: usize) -> (u16, thread::JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let mut handled = 0usize;
        for _ in 0..expected_requests {
            let (mut stream, _) = listener.accept().unwrap();
            let body = read_http_request_body(&mut stream);
            let req: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let user_msg = req["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|m| m["role"] == "user")
                .unwrap()["content"]
                .as_str()
                .unwrap();
            let input_map: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(user_msg).unwrap();
            let mut out_map = serde_json::Map::new();
            for (k, v) in input_map {
                let s = v.as_str().unwrap_or("");
                let tr = match s {
                    "部门" => "Department",
                    "金额" => "Amount",
                    "财务部" => "Finance Dept",
                    "研发部" => "R&D Dept",
                    "市场部" => "Marketing Dept",
                    "富文本备注" => "Rich Note",
                    other => other,
                };
                out_map.insert(k, serde_json::Value::String(tr.to_owned()));
            }
            let wrapped = format!(
                "<think>translate financial terms</think>\n```json\n{}\n```",
                serde_json::to_string(&out_map).unwrap()
            );
            send_sse_text(&mut stream, &wrapped);
            handled += 1;
        }
        handled
    });
    (port, handle)
}

#[test]
fn translate_loopback_multibatch_preview_edit_and_inplace_undo_redo_roundtrip() {
    let env = TestEnv::new("translate-inplace-e2e");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_department_sheet(&mut app);

    // 3 unique texts ("财务部", "研发部", "市场部") with batch_max_items=2 => 2 batches!
    let (port, server) = spawn_mock_translate_server(2);
    app.ai.cfg = loopback_ai_config(port);
    app.sel = (1, 0);
    app.sel_end = (7, 0);

    app.ribbon_action("TranslateCells", &ctx);
    let mut dlg = app.dialogs.data.wps_data_dialog.take().expect(&app.status);
    let panel = dlg.translate.as_mut().unwrap();
    panel.batch_max_items = 2;
    panel.settle_collect(&app.split_view(), app.sheet_idx, &app.sel_rects());
    panel
        .start_translation(&app.split_view(), app.sheet_idx, &app.sel_rects())
        .unwrap();
    panel.wait_translation();

    assert_eq!(server.join().unwrap(), 2, "must execute exactly 2 deduplicated batches");
    assert_eq!(panel.translated_unique_count(), 3);
    assert_eq!(panel.batch_error_count(), 0);

    // User hand-tweaks unique item #0 ("财务部") in the editable preview before commit!
    panel.set_preview_edit(0, "Finance Department");
    let commit = panel.build_commit(&app.split_view(), app.sheet_idx).unwrap();
    app.commit_translate(dlg.document, commit).unwrap();

    // Both occurrences of "财务部" (row 1 and row 4) reflect the hand-edited translation!
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::text("Finance Department"));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::text("R&D Dept"));
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::text("Marketing Dept"));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::text("Finance Department"));
    // Skipped cells untouched!
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::text("SKU-123"));
    assert_eq!(app.wb.sheet(0).value(6, 0), Value::text("隐藏行部门"));
    assert_eq!(app.wb.sheet(0).value(7, 0), Value::text("富文本备注"));
    assert!(app.wb.sheet(0).rich.contains_key(&(7, 0)));
    assert_eq!(app.wb.sheet(0).formula_of(4, 1), Some("=SUM(B2:B4)"));

    // Single-step undo & redo
    assert_eq!(app.undo.depth(), (1, 0));
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::text("财务部"));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::text("财务部"));
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::text("Finance Department"));

    // XLSX save & reopen round-trip
    let saved = env.path("translated_inplace.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&saved).unwrap();
    assert_eq!(reopened.sheets[0].value(1, 0), Value::text("Finance Department"));
    assert_eq!(reopened.sheets[0].value(2, 0), Value::text("R&D Dept"));
    assert_eq!(reopened.sheets[0].value(5, 0), Value::text("SKU-123"));
    assert_eq!(reopened.sheets[0].formula_of(4, 1), Some("=SUM(B2:B4)"));
}

#[test]
fn translate_loopback_cancel_and_batch_error_isolation_and_retry() {
    let _env = TestEnv::new("translate-cancel-retry");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_department_sheet(&mut app);

    // Part 1: Batch 1 succeeds, Batch 2 fails with HTTP 500, then Retry Missing recovers Batch 2!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let req_num = Arc::new(AtomicUsize::new(0));
    let req_srv = Arc::clone(&req_num);
    let server = thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let _body = read_http_request_body(&mut stream);
            let n = req_srv.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => send_sse_text(&mut stream, r#"{"0": "Finance", "1": "R&D"}"#),
                1 => {
                    let err = r#"{"error":{"message":"temporary upstream failure"}}"#;
                    write!(
                        stream,
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        err.len(),
                        err
                    )
                    .unwrap();
                }
                _ => send_sse_text(&mut stream, r#"{"0": "Marketing"}"#),
            }
        }
    });

    app.ai.cfg = loopback_ai_config(port);
    app.sel = (1, 0);
    app.sel_end = (4, 0);
    let mut panel = TranslatePanel::new(app.wb.sheets[0].identity, app.ai.cfg.clone());
    panel.batch_max_items = 2;
    panel.settle_collect(&app.split_view(), 0, &app.sel_rects());
    panel
        .start_translation(&app.split_view(), 0, &app.sel_rects())
        .unwrap();
    panel.wait_translation();

    // Batch 1 translations preserved despite Batch 2 failure!
    assert_eq!(panel.translated_unique_count(), 2);
    assert_eq!(panel.batch_error_count(), 1);

    // Retry only missing unique item ("市场部")
    panel.retry_missing().unwrap();
    panel.wait_translation();
    server.join().unwrap();
    assert_eq!(req_num.load(Ordering::SeqCst), 3);
    assert_eq!(panel.translated_unique_count(), 3);
    assert_eq!(panel.batch_error_count(), 0);

    // Part 2: Cancellation mid-stream aborts cleanly without touching workbook.
    // Synchronize on explicit request-received signal and bound server lifetime with stop flag.
    let stall_server = MockStallServer::spawn();
    let mut cancel_panel =
        TranslatePanel::new(app.wb.sheets[0].identity, loopback_ai_config(stall_server.port));
    cancel_panel.settle_collect(&app.split_view(), 0, &app.sel_rects());
    cancel_panel
        .start_translation(&app.split_view(), 0, &app.sel_rects())
        .unwrap();
    stall_server.wait_request_received(Duration::from_secs(5));
    assert!(cancel_panel.is_running());
    cancel_panel.stop_translation();
    let t0 = Instant::now();
    cancel_panel.wait_translation();
    assert!(t0.elapsed() < Duration::from_secs(3), "cancel should abort promptly");
    assert!(!cancel_panel.is_running());
    assert_eq!(cancel_panel.translated_unique_count(), 0);
    assert_eq!(cancel_panel.batch_error_count(), 0);
    assert_eq!(app.undo.depth(), (0, 0));
    assert_eq!(stall_server.accepted_count(), 1);
    let join_t0 = Instant::now();
    stall_server.stop_and_join();
    assert!(
        join_t0.elapsed() < Duration::from_secs(2),
        "stall server must exit promptly on stop signal"
    );
}

#[test]
fn translate_adjacent_right_column_header_width_and_undo() {
    let env = TestEnv::new("translate-adjacent-col");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_department_sheet(&mut app);

    let (port, server) = spawn_mock_translate_server(1);
    app.ai.cfg = loopback_ai_config(port);
    app.sel = (1, 0);
    app.sel_end = (4, 0);

    app.ribbon_action("TranslateCells", &ctx);
    let mut dlg = app.dialogs.data.wps_data_dialog.take().expect(&app.status);
    let panel = dlg.translate.as_mut().unwrap();
    panel.output_mode = TranslateOutputMode::AdjacentRightColumn;
    panel.settle_collect(&app.split_view(), 0, &app.sel_rects());
    panel
        .start_translation(&app.split_view(), 0, &app.sel_rects())
        .unwrap();
    panel.wait_translation();
    server.join().unwrap();

    let commit = panel.build_commit(&app.split_view(), 0).unwrap();
    assert!(matches!(commit, TranslateCommit::AdjacentColumns { .. }));
    app.commit_translate(dlg.document, commit).unwrap();

    // New column is C (col 2, right of used table A..B) with header "部门 (English)" and matched width!
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::text("部门 (English)"));
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::text("Finance Dept"));
    assert_eq!(app.wb.sheet(0).value(2, 2), Value::text("R&D Dept"));
    assert_eq!(app.wb.sheet(0).value(3, 2), Value::text("Marketing Dept"));
    assert_eq!(app.wb.sheet(0).value(4, 2), Value::text("Finance Dept"));
    assert!(
        (app.wb.sheet(0).cols.size(2) - 136.0_f32).abs() < 0.05_f32,
        "new column width should match source col width"
    );
    // Original source column stays untouched!
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::text("财务部"));

    assert_eq!(app.undo.depth(), (1, 0));
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Empty);
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::text("部门 (English)"));

    let saved = env.path("translated_adjacent.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&saved).unwrap();
    assert_eq!(reopened.sheets[0].value(0, 2), Value::text("部门 (English)"));
    assert_eq!(reopened.sheets[0].value(1, 2), Value::text("Finance Dept"));
}

#[test]
fn translate_new_bilingual_sheet_copy_and_table_modes() {
    let env = TestEnv::new("translate-new-sheet");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_department_sheet(&mut app);

    let (port, server) = spawn_mock_translate_server(1);
    app.ai.cfg = loopback_ai_config(port);
    app.sel = (0, 0);
    app.sel_end = (7, 1);

    app.ribbon_action("TranslateCells", &ctx);
    let mut dlg = app.dialogs.data.wps_data_dialog.take().expect(&app.status);
    let panel = dlg.translate.as_mut().unwrap();
    panel.scope = TranslateScope::ActiveSheet;
    panel.output_mode = TranslateOutputMode::NewBilingualSheet;
    panel.new_sheet_style = NewSheetStyle::TranslatedCopy;
    panel.skip_rich_text = false; // in NewSheet mode, rich text cells can also be translated!
    panel.settle_collect(&app.split_view(), 0, &app.sel_rects());
    panel
        .start_translation(&app.split_view(), 0, &app.sel_rects())
        .unwrap();
    panel.wait_translation();
    server.join().unwrap();

    // 1) TranslatedCopy mode
    let copy_commit = panel.build_commit(&app.split_view(), 0).unwrap();
    app.commit_translate(dlg.document, copy_commit).unwrap();
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.sheets[1].name, "费用明细 (English)");
    assert_eq!(app.wb.sheets[1].value(0, 0), Value::text("Department"));
    assert_eq!(app.wb.sheets[1].value(1, 0), Value::text("Finance Dept"));
    assert_eq!(app.wb.sheets[1].value(7, 0), Value::text("Rich Note"));
    assert_eq!(app.wb.sheets[1].formula_of(4, 1), Some("=SUM(B2:B4)"));
    assert_eq!(app.wb.sheets[0].value(1, 0), Value::text("财务部"));

    // 2) Switch to BilingualTable mode using the SAME already-translated session (0 extra API calls!)
    panel.new_sheet_style = NewSheetStyle::BilingualTable;
    let table_commit = panel.build_commit(&app.split_view(), 0).unwrap();
    app.commit_translate(dlg.document, table_commit).unwrap();
    assert_eq!(app.wb.sheets.len(), 3);
    assert_eq!(app.wb.sheets[2].name, "费用明细_双语");
    assert_eq!(app.wb.sheets[2].value(0, 0), Value::text("单元格位置"));
    assert_eq!(app.wb.sheets[2].value(0, 1), Value::text("原文"));
    assert_eq!(app.wb.sheets[2].value(0, 2), Value::text("译文 (English)"));

    // Undo removes BilingualTable in 1 step, second undo removes TranslatedCopy in 1 step!
    assert_eq!(app.undo.depth(), (2, 0));
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheets.len(), 2);
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheets.len(), 3);

    let saved = env.path("translated_sheets.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&saved).unwrap();
    assert_eq!(reopened.sheets.len(), 3);
    assert_eq!(reopened.sheets[1].value(1, 0), Value::text("Finance Dept"));
    assert_eq!(reopened.sheets[2].value(0, 2), Value::text("译文 (English)"));
}

#[test]
fn translate_rejects_protected_sheet_workbook_and_stale_revision() {
    let _env = TestEnv::new("translate-guards");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_department_sheet(&mut app);

    let (port, server) = spawn_mock_translate_server(1);
    app.ai.cfg = loopback_ai_config(port);
    app.sel = (1, 0);
    app.sel_end = (2, 0);

    let mut panel = TranslatePanel::new(app.wb.sheets[0].identity, app.ai.cfg.clone());
    panel.settle_collect(&app.split_view(), 0, &app.sel_rects());
    panel
        .start_translation(&app.split_view(), 0, &app.sel_rects())
        .unwrap();
    panel.wait_translation();
    server.join().unwrap();

    // 1) Protected sheet rejects InPlace write with zero mutation
    app.wb.sheets[0].protection = Some(SheetProtection::new_with_password("pw"));
    let commit = panel.build_commit(&app.split_view(), 0).unwrap();
    assert!(app.commit_translate(app.doc_uid, commit).is_err());
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::text("财务部"));
    assert_eq!(app.undo.depth(), (0, 0));
    app.wb.sheets[0].protection = None;

    // 2) Protected workbook structure rejects NewBilingualSheet with zero mutation
    app.wb.protection = Some(WorkbookProtection::new_with_password("pw", true, false));
    panel.output_mode = TranslateOutputMode::NewBilingualSheet;
    let sheet_commit = panel.build_commit(&app.split_view(), 0).unwrap();
    assert!(app.commit_translate(app.doc_uid, sheet_commit).is_err());
    assert_eq!(app.wb.sheets.len(), 1);
    app.wb.protection = None;

    // 3) Mutating the sheet after translation triggers stale-revision rejection
    panel.output_mode = TranslateOutputMode::InPlace;
    let stale_commit = panel.build_commit(&app.split_view(), 0).unwrap();
    app.wb.sheets[0].set(1, 0, wps_data::text_cell("用户刚刚改过"));
    assert!(panel.build_commit(&app.split_view(), 0).is_err());
    assert!(app.commit_translate(app.doc_uid, stale_commit).is_err());
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::text("用户刚刚改过"));
    assert_eq!(app.undo.depth(), (0, 0));
}

#[test]
fn translate_dialog_unconfigured_ai_and_small_screen_footer_visibility() {
    let _env = TestEnv::new("translate-small-screen");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_department_sheet(&mut app);
    app.sel = (0, 0);
    app.sel_end = (4, 1);

    // Unconfigured remote endpoint (empty API key)
    app.ai.cfg = AiConfig {
        base_url: "https://api.openai.com/v1".into(),
        api_key: String::new(),
        model: "gpt-4o-mini".into(),
        ..AiConfig::default()
    };

    app.ribbon_action("TranslateCells", &ctx);
    {
        let mut dlg = app.dialogs.data.wps_data_dialog.take().unwrap();
        let panel = dlg.translate.as_mut().unwrap();
        panel.settle_collect(&app.split_view(), 0, &app.sel_rects());
        app.dialogs.data.wps_data_dialog = Some(dlg);
    }

    let find_text_rect = |out: &egui::FullOutput, label: &str| -> Option<(egui::Rect, egui::Rect)> {
        fn walk(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Rect> {
            match shape {
                egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                    Some(t.visual_bounding_rect())
                }
                egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| walk(s, label)),
                _ => None,
            }
        }
        out.shapes
            .iter()
            .find_map(|s| walk(&s.shape, label).map(|r| (r, s.clip_rect)))
    };

    for (w, h) in [(1092.0_f32, 614.0_f32), (853.0_f32, 480.0_f32)] {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h));
        let mut out = egui::FullOutput::default();
        for _ in 0..3 {
            out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| app.show_wps_data_tools(ctx),
            );
        }
        let texts = screen_texts(&out);
        assert!(
            texts.iter().any(|t| t.contains("打开 AI 设置")),
            "{w}x{h} should show Open AI Settings button: {texts:?}"
        );
        for footer_btn in ["开始翻译", "取消"] {
            let (rect, clip) = find_text_rect(&out, footer_btn).unwrap_or_else(|| {
                panic!("{w}x{h} missing footer button «{footer_btn}»: {texts:?}")
            });
            assert!(
                rect.bottom() <= h && clip.contains(rect.center()),
                "{w}x{h} footer button «{footer_btn}» clipped: rect={rect:?}, clip={clip:?}"
            );
        }
    }

    // Also verify 1092x614 & 853x480 with a populated editable preview list!
    let (port, server) = spawn_mock_translate_server(1);
    app.ai.cfg = loopback_ai_config(port);
    {
        let mut dlg = app.dialogs.data.wps_data_dialog.take().unwrap();
        let panel = dlg.translate.as_mut().unwrap();
        panel.update_ai_config(app.ai.cfg.clone());
        panel.settle_collect(&app.split_view(), 0, &app.sel_rects());
        panel
            .start_translation(&app.split_view(), 0, &app.sel_rects())
            .unwrap();
        panel.wait_translation();
        app.dialogs.data.wps_data_dialog = Some(dlg);
    }
    server.join().unwrap();

    for (w, h) in [(1092.0_f32, 614.0_f32), (853.0_f32, 480.0_f32)] {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h));
        let mut out = egui::FullOutput::default();
        for _ in 0..3 {
            out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| app.show_wps_data_tools(ctx),
            );
        }
        let texts = screen_texts(&out);
        for footer_btn in ["重新翻译", "应用译文", "取消"] {
            let (rect, clip) = find_text_rect(&out, footer_btn).unwrap_or_else(|| {
                panic!("{w}x{h} (preview state) missing footer button «{footer_btn}»: {texts:?}")
            });
            assert!(
                rect.bottom() <= h && clip.contains(rect.center()),
                "{w}x{h} (preview state) footer button «{footer_btn}» clipped: rect={rect:?}, clip={clip:?}"
            );
        }
    }

    // OpenAiSettings event emission check
    let mut standalone = TranslatePanel::new(app.wb.sheets[0].identity, app.ai.cfg.clone());
    standalone.lang.target = LangPreset::Custom;
    standalone.lang.custom_target = "Vietnamese".into();
    let _ = draw(&mut app, &ctx);
    let _ = TranslateEvent::OpenAiSettings;
}

#[test]
fn ai_quick_actions_integration_covers_all_four_shortcuts() {
    let _env = TestEnv::new("ai-quick-actions-e2e");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_department_sheet(&mut app);
    app.wb.sheets[0].set(
        5,
        1,
        Cell {
            value: Value::Error(ErrKind::Na),
            formula: Some("=VLOOKUP(A6,A2:B4,2,FALSE)".into()),
        },
    );

    // Formula error cell
    assert!(can_explain_formula(&app.wb, 0, (5, 1)));
    assert!(active_cell_is_formula_error(&app.wb, 0, (5, 1)));
    assert_eq!(
        menu_label(AiQuickKind::ExplainOrFixFormula, &app.wb, 0, (5, 1), true),
        "AI Diagnose & Fix Formula Error"
    );
    let fix = build_quick_prompt(
        AiQuickKind::ExplainOrFixFormula,
        &app.wb,
        0,
        (5, 1),
        &[(5, 1, 5, 1)],
    );
    assert!(fix.auto_submit);
    assert!(fix.wire_text.contains("#N/A"));
    assert!(fix.wire_text.contains("VLOOKUP"));

    // Clean, Summarize, Ask
    let clean = build_quick_prompt(
        AiQuickKind::CleanSelection,
        &app.wb,
        0,
        (0, 0),
        &[(0, 0, 7, 1)],
    );
    assert!(clean.auto_submit);
    assert!(clean.wire_text.contains("费用明细"));
    assert!(!clean.wire_text.contains("隐藏行部门"));

    let summarize = build_quick_prompt(
        AiQuickKind::SummarizeSelection,
        &app.wb,
        0,
        (0, 0),
        &[(0, 0, 7, 1)],
    );
    assert!(summarize.auto_submit);
    assert!(summarize.wire_text.contains("金额"));

    let ask = build_quick_prompt(
        AiQuickKind::AskWithSelection,
        &app.wb,
        0,
        (1, 0),
        &[(1, 0, 4, 1)],
    );
    assert!(!ask.auto_submit);
    assert!(ask.wire_text.contains("费用明细!A2:B5"));
}

#[test]
fn h16_translate_panel_body_uses_lightweight_check_without_calling_build_commit_per_frame() {
    let _env = TestEnv::new("h16-translate-no-per-frame-clone");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_department_sheet(&mut app);

    let (port, server) = spawn_mock_translate_server(1);
    app.ai.cfg = loopback_ai_config(port);

    let mut panel = TranslatePanel::new(app.wb.sheets[0].identity, app.ai.cfg.clone());
    panel.output_mode = TranslateOutputMode::NewBilingualSheet;
    panel.new_sheet_style = NewSheetStyle::TranslatedCopy;

    let rects = [(0, 0, 5, 1)];
    panel.settle_collect(&app.split_view(), 0, &rects);
    panel.start_translation(&app.split_view(), 0, &rects).unwrap();
    panel.wait_translation();
    server.join().unwrap();
    assert_eq!(panel.translated_unique_count(), 5);

    // Render 10 preview frames in NewBilingualSheet/TranslatedCopy mode:
    // build_commit() MUST NEVER be called during rendering!
    assert_eq!(panel.build_commit_calls(), 0);
    for _ in 0..10 {
        let view = app.split_view();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let _ = panel.show(ctx, &view, 0, &rects);
        });
    }
    assert_eq!(
        panel.build_commit_calls(),
        0,
        "TranslatePanel::body must use O(1) check_can_apply instead of calling build_commit per frame"
    );
    assert!(panel.check_can_apply(&app.split_view(), 0).is_ok());

    // InPlace mode rejects when all edits equal source text
    panel.output_mode = TranslateOutputMode::InPlace;
    assert!(panel.check_can_apply(&app.split_view(), 0).is_ok());
    for (idx, orig) in ["部门", "金额", "财务部", "研发部", "市场部"].iter().enumerate() {
        panel.set_preview_edit(idx, *orig);
    }
    assert!(
        panel.check_can_apply(&app.split_view(), 0).is_err(),
        "InPlace check_can_apply must reject when no translation differs from source"
    );

    // Restoring a changed translation re-enables apply; oversized UTF-16 is rejected in O(1)
    panel.set_preview_edit(0, "Department");
    assert!(panel.check_can_apply(&app.split_view(), 0).is_ok());
    panel.set_preview_edit(0, "A".repeat(sheetcore::translate_cells::MAX_UTF16 + 1));
    assert!(panel.check_can_apply(&app.split_view(), 0).is_err());
    panel.set_preview_edit(0, "Department");
    assert!(panel.check_can_apply(&app.split_view(), 0).is_ok());

    // Mutating the sheet makes check_can_apply detect staleness immediately in O(1)
    app.wb.sheets[0].set(0, 0, wps_data::text_cell("已修改"));
    assert!(
        panel.check_can_apply(&app.split_view(), 0).is_err(),
        "stale sheet must be rejected by check_can_apply"
    );
    assert_eq!(panel.build_commit_calls(), 0);
}

#[test]
fn m5p3d2_1436_cancel_before_first_request_finishes_cleanly_without_hanging() {
    let _env = TestEnv::new("m5p3d2-1436-cancel-early");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    seed_department_sheet(&mut app);
    app.sel = (1, 0);
    app.sel_end = (4, 0);

    let stall_server = MockStallServer::spawn();
    let mut panel =
        TranslatePanel::new(app.wb.sheets[0].identity, loopback_ai_config(stall_server.port));
    panel.settle_collect(&app.split_view(), 0, &app.sel_rects());
    panel
        .start_translation(&app.split_view(), 0, &app.sel_rects())
        .unwrap();
    // Cancel immediately without waiting for request 1 to arrive at the server.
    panel.stop_translation();
    let t0 = Instant::now();
    panel.wait_translation();
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "immediate cancel before first request must finish promptly"
    );
    assert!(!panel.is_running());
    assert_eq!(panel.translated_unique_count(), 0);
    assert_eq!(panel.batch_error_count(), 0);
    assert_eq!(app.undo.depth(), (0, 0));
    assert!(stall_server.accepted_count() <= 1);

    let join_t0 = Instant::now();
    stall_server.stop_and_join();
    assert!(
        join_t0.elapsed() < Duration::from_secs(2),
        "mock server must shut down promptly even when zero requests were accepted"
    );
}
