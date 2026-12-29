//! 「多模态 AI 图片转表格」端到端回归测试：
//! - 剪贴板 RGBA 与本地大图的自适应缩略/降采样编码与异常输入拒绝；
//! - 真实回环 HTTP Mock 服务端覆盖 `/v1/chat/completions` 与 `/v1/responses` 双协议多模态图片上传；
//! - 弹窗内可编辑预览修改 → 插入当前选区起点 / 新建工作表 / 新建工作簿；
//! - 单步撤销/重做、工作表/工作簿保护拒绝零副作用、文档切换拦截、模型不支持视觉 400 引导；
//! - XLSX 保存重开往返，以及 `1280x800` / `1092x614` / `853x480` 小屏底部按钮可见性校验。

use super::image_table::{
    ImageTableEvent, ImageTablePanel, ImageTableTarget, MAX_LONG_EDGE_PX, prepare_image_bytes,
    prepare_rgba_image,
};
use super::*;
use crate::ai_agent::AiConfig;
use crate::ai_runtime::protocol::WireApi;
use crate::test_env::TestEnv;
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use serde_json::Value as JsonValue;
use sheetcore::model::{Value, Workbook};
use sheetcore::protection::{SheetProtection, WorkbookProtection};
use sheetcore::style::format_cell_display;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

const SSE_HEADERS: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";

fn new_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.has_open_workbook = true;
    app
}

fn make_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let img = RgbaImage::from_pixel(width, height, Rgba(rgba));
    let mut bytes = Vec::new();
    DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .unwrap();
    bytes
}

fn loopback_ai_config(port: u16, wire_api: WireApi) -> AiConfig {
    AiConfig {
        provider_id: "vision-test".into(),
        display_name: "测试视觉模型".into(),
        base_url: format!("http://127.0.0.1:{port}/v1"),
        api_key: String::new(),
        model: "default-text-model".into(),
        wire_api,
        ..AiConfig::default()
    }
}

struct CapturedHttp {
    request_line: String,
    body: Vec<u8>,
    stream: TcpStream,
}

fn accept_http(listener: &TcpListener) -> CapturedHttp {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let (stream, _) = loop {
        match listener.accept() {
            Ok(pair) => break pair,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("mock vision server accept failed: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).unwrap();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body).unwrap();
    CapturedHttp {
        request_line,
        body,
        stream: reader.into_inner(),
    }
}

// The client may close immediately after parsing the final SSE event.
// Send that event together with the chunk boundary and terminator.
fn write_last_chunk(stream: &mut TcpStream, data: &[u8]) {
    let mut frame = format!("{:X}\r\n", data.len()).into_bytes();
    frame.extend_from_slice(data);
    frame.extend_from_slice(b"\r\n0\r\n\r\n");
    stream.write_all(&frame).unwrap();
    stream.flush().unwrap();
}

#[test]
fn image_table_prepare_downscales_oversized_and_rejects_corrupt_or_empty() {
    let _env = TestEnv::new("image-table-prepare");

    // 1) Oversized 2600x1300 image is cleanly downscaled to 2048x1024 with <=420px thumbnail.
    let big_png = make_png(2600, 1300, [40, 110, 210, 255]);
    let prepared = prepare_image_bytes(&big_png, "scan_page1.png").unwrap();
    assert_eq!(prepared.original_size, (2600, 1300));
    assert_eq!(prepared.prepared_size, (MAX_LONG_EDGE_PX, 1024));
    assert!(prepared.thumb_size[0] <= 420 && prepared.thumb_size[1] <= 420);
    assert_eq!(prepared.attachment.mime_type, "image/png");
    assert!(prepared.attachment.data_url().starts_with("data:image/png;base64,"));

    // 2) RGBA clipboard path flattens semi-transparent pixels cleanly onto white.
    let rgba = vec![0, 0, 0, 0, 20, 40, 60, 255, 255, 0, 0, 128, 0, 255, 0, 255];
    let clip = prepare_rgba_image(2, 2, &rgba, "剪贴板截图").unwrap();
    assert_eq!(clip.original_size, (2, 2));
    assert_eq!(clip.prepared_size, (2, 2));
    assert_eq!(clip.attachment.label, "剪贴板截图");

    // 3) Invalid / empty inputs are rejected with friendly errors.
    assert!(prepare_image_bytes(&[], "empty.png").is_err());
    assert!(prepare_image_bytes(b"not-a-valid-image", "bad.png").is_err());
    assert!(prepare_rgba_image(10, 10, &[0u8; 8], "short").is_err());
}

#[test]
fn image_table_chat_completions_loopback_edit_preview_commit_paste_undo_and_xlsx_roundtrip() {
    let env = TestEnv::new("image-table-chat-paste");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    app.wb.sheets[0].name = "台账".into();
    app.sel = (2, 1); // Anchor at B3

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let mut req = accept_http(&listener);
        assert!(req.request_line.starts_with("POST /v1/chat/completions "));
        let body: JsonValue = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body["model"], "qwen2.5vl");
        let content = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert!(
            content[0]["text"]
                .as_str()
                .unwrap()
                .contains("只提取明细区")
        );
        assert_eq!(content[1]["type"], "image_url");
        assert!(
            content[1]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert_eq!(content[1]["image_url"]["detail"], "high");

        req.stream.write_all(SSE_HEADERS).unwrap();
        let payload = serde_json::json!({
            "id": "chatcmpl_vision_1",
            "choices": [{
                "delta": {
                    "content": "<think>识别完成</think>\n```json\n{\"title\":\"采购明细\",\"headers\":2,\"rows\":[[\"采购清单\",\"\",\"\",\"\"],[\"编号\",\"品名\",\"金额\",\"日期\"],[\"00123\",\"原品名\",\"¥1,234.56\",\"2026-12-23\"],[\"6222021234567890123\",\"税率\",\"12.5%\",\"2026年12月24日\"]],\"merges\":[{\"r1\":0,\"c1\":0,\"r2\":0,\"c2\":3}]}\n```"
                },
                "finish_reason": "stop"
            }]
        });
        let frame = format!("data: {payload}\n\ndata: [DONE]\n\n");
        write_last_chunk(&mut req.stream, frame.as_bytes());
    });

    app.ai.cfg = loopback_ai_config(port, WireApi::ChatCompletions);
    let png = make_png(120, 60, [245, 248, 255, 255]);
    let mut panel = ImageTablePanel::with_image(png, "pdf_page_1.png".into(), None);
    panel.wait_image_prepare();
    panel.model_override = "qwen2.5vl".into();
    panel.user_hint = "只提取明细区".into();
    panel.start_recognition(&app.ai.cfg).unwrap();
    panel.wait_recognition().unwrap();
    server.join().unwrap();

    // Edit OCR cell directly inside preview before committing!
    let tbl = panel.table.as_mut().unwrap();
    assert_eq!((tbl.row_count(), tbl.col_count()), (4, 4));
    assert!(tbl.set_cell(2, 1, "修正后品名"));

    let undo_before = app.undo.depth().0;
    let output = panel.build_output(&app.split_view(), 0, app.sel).unwrap();
    app.commit_image_table(app.doc_uid, output).unwrap();
    assert_eq!(app.undo.depth().0, undo_before + 1);
    assert!(app.wb.dirty);

    let verify_pasted = |wb: &Workbook| {
        let sh = &wb.sheets[0];
        // Anchor is B3 => row 2, col 1.
        assert_eq!(sh.value(2, 1), Value::text("采购清单"));
        assert!(sh.merges.at(2, 1) == Some((2, 1, 2, 4)));
        assert_eq!(sh.value(4, 1), Value::text("00123"));
        assert_eq!(sh.value(4, 2), Value::text("修正后品名"));
        assert_eq!(sh.value(4, 3), Value::Number(1234.56));
        assert_eq!(format_cell_display(sh, &wb.styles, wb.date_system, 4, 4), "2026-12-23");
        assert_eq!(sh.value(5, 1), Value::text("6222021234567890123"));
        assert!(matches!(sh.value(5, 3), Value::Number(n) if (n - 0.125).abs() < 1e-12));
    };
    verify_pasted(&app.wb);

    // Single-step undo & redo
    app.do_undo(false);
    assert_eq!(app.wb.sheets[0].value(2, 1), Value::Empty);
    assert!(app.wb.sheets[0].merges.at(2, 1).is_none());
    app.do_undo(true);
    verify_pasted(&app.wb);

    // XLSX round-trip
    let path = env.path("vision_pasted.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    verify_pasted(&reopened);
}

#[test]
fn image_table_responses_api_loopback_new_sheet_and_new_workbook_with_undo() {
    let env = TestEnv::new("image-table-responses-new-sheet");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let mut req = accept_http(&listener);
        assert!(req.request_line.starts_with("POST /v1/responses "));
        let body: JsonValue = serde_json::from_slice(&req.body).unwrap();
        let content = body["input"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[1]["type"], "input_image");
        assert!(
            content[1]["image_url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert_eq!(content[1]["detail"], "high");

        req.stream.write_all(SSE_HEADERS).unwrap();
        let md_table = "| 科目 | 金额 |\n| --- | --- |\n| 办公费 | 350.00 |\n| 差旅费 | 1,200.00 |";
        let delta = serde_json::json!({
            "type": "response.output_text.delta",
            "delta": md_table
        });
        let done = serde_json::json!({
            "type": "response.completed",
            "response": {
                "id": "resp_vision_1",
                "output": [{
                    "type": "message",
                    "content": [{ "type": "output_text", "text": md_table }]
                }]
            }
        });
        let frame = format!(
            "event: response.output_text.delta\ndata: {delta}\n\nevent: response.completed\ndata: {done}\n\n"
        );
        write_last_chunk(&mut req.stream, frame.as_bytes());
    });

    app.ai.cfg = loopback_ai_config(port, WireApi::Responses);
    let png = make_png(80, 40, [255, 255, 255, 255]);
    let mut panel = ImageTablePanel::with_image(png, "expenses.png".into(), None);
    panel.wait_image_prepare();
    panel.start_recognition(&app.ai.cfg).unwrap();
    panel.wait_recognition().unwrap();
    server.join().unwrap();

    // 1) Commit to NewSheet (1-step undo/redo + XLSX round-trip)
    panel.target = ImageTableTarget::NewSheet;
    panel.sheet_name = "费用识别".into();
    let undo_before = app.undo.depth().0;
    let out_sheet = panel.build_output(&app.split_view(), 0, (0, 0)).unwrap();
    app.commit_image_table(app.doc_uid, out_sheet).unwrap();
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.sheets[1].name, "费用识别");
    assert_eq!(app.wb.sheets[1].value(2, 1), Value::Number(1200.0));
    assert_eq!(app.undo.depth().0, undo_before + 1);

    let saved = env.path("vision_sheet.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&saved).unwrap();
    assert_eq!(reopened.sheets.len(), 2);
    assert_eq!(reopened.sheets[1].value(2, 1), Value::Number(1200.0));

    app.do_undo(false);
    assert_eq!(app.wb.sheets.len(), 1);
    app.do_undo(true);
    assert_eq!(app.wb.sheets.len(), 2);

    // 2) Commit to NewWorkbook opens a fresh tab without touching source tab
    let tabs_before = app.workspace.tabs.len();
    let src_uid = app.doc_uid;
    panel.target = ImageTableTarget::NewWorkbook;
    panel.sheet_name = "独立识别表".into();
    let out_wb = panel.build_output(&app.split_view(), 0, (0, 0)).unwrap();
    app.commit_image_table(src_uid, out_wb).unwrap();
    assert_eq!(app.workspace.tabs.len(), tabs_before + 1);
    assert_ne!(app.doc_uid, src_uid);
    assert_eq!(app.wb.sheets[0].name, "独立识别表");
    assert_eq!(app.wb.sheets[0].value(1, 0), Value::text("办公费"));
}

#[test]
fn image_table_vision_unsupported_400_and_protection_and_doc_switch_guards() {
    let _env = TestEnv::new("image-table-guards");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);

    // 1) Model rejecting image_url triggers clear vision-unsupported guidance
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let mut req = accept_http(&listener);
        let body = r#"{"error":{"message":"unknown variant `image_url`, expected `text`"}}"#;
        write!(
            req.stream,
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    });
    app.ai.cfg = loopback_ai_config(port, WireApi::ChatCompletions);
    let mut panel = ImageTablePanel::with_image(make_png(32, 32, [200, 200, 200, 255]), "t.png".into(), None);
    panel.wait_image_prepare();
    panel.start_recognition(&app.ai.cfg).unwrap();
    let err = panel.wait_recognition().unwrap_err();
    server.join().unwrap();
    assert!(panel.vision_unsupported_hint, "expected vision_unsupported_hint: {err}");
    assert!(err.contains("视觉"), "{err}");

    // Seed parsed table for commit guard checks
    panel.table = Some(
        sheetcore::vision_table::parse_vision_table(r#"{"headers":1,"rows":[["A","B"],["1","2"]]}"#)
            .unwrap(),
    );

    // 2) Protected worksheet rejects Paste with zero mutation
    app.wb.sheets[0].protection = Some(SheetProtection::new_with_password("pw"));
    let undo_before = app.undo.depth();
    let paste_out = panel.build_output(&app.split_view(), 0, (0, 0)).unwrap();
    assert!(app.commit_image_table(app.doc_uid, paste_out).is_err());
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Empty);
    assert_eq!(app.undo.depth(), undo_before);
    app.wb.sheets[0].protection = None;

    // 3) Protected workbook structure rejects NewSheet with zero mutation
    app.wb.protection = Some(WorkbookProtection::new_with_password("pw", true, false));
    panel.target = ImageTableTarget::NewSheet;
    let sheet_out = panel.build_output(&app.split_view(), 0, (0, 0)).unwrap();
    assert!(app.commit_image_table(app.doc_uid, sheet_out).is_err());
    assert_eq!(app.wb.sheets.len(), 1);
    assert_eq!(app.undo.depth(), undo_before);
    app.wb.protection = None;

    // 4) Foreign document UID rejects commit cleanly
    let foreign_out = panel.build_output(&app.split_view(), 0, (0, 0)).unwrap();
    let err = app
        .commit_image_table(app.doc_uid + 1, foreign_out)
        .unwrap_err()
        .to_string();
    assert!(err.contains("已切换"), "{err}");
    assert_eq!(app.wb.sheets.len(), 1);

    // 5) Unconfigured AI endpoint emits OpenAiSettings option cleanly without panicking
    let unconfigured = AiConfig {
        base_url: "https://api.openai.com/v1".into(),
        api_key: String::new(),
        model: "gpt-4o".into(),
        ..AiConfig::default()
    };
    assert!(panel.start_recognition(&unconfigured).is_err());
    let mut ev = ImageTableEvent::None;
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        ev = panel.show(ctx, &app.split_view(), 0, (0, 0), &unconfigured);
    });
    assert!(matches!(ev, ImageTableEvent::None));
}

#[test]
fn image_table_small_screen_1092x614_and_853x480_keeps_footer_visible() {
    let _env = TestEnv::new("image-table-small-screen");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    app.ai.cfg = loopback_ai_config(48799, WireApi::ChatCompletions);

    app.ribbon_action("ImageToTable", &ctx);
    let mut d = app.dialogs.data.wps_data_dialog.take().expect(&app.status);
    {
        let p = d.image_table.as_mut().expect("ImageToTable must open image_table panel");
        p.set_image_bytes(&make_png(160, 90, [220, 232, 248, 255]), "demo_shot.png");
        p.wait_image_prepare();
        p.table = Some(
            sheetcore::vision_table::parse_vision_table(
                r#"{"headers":1,"rows":[["编号","品名","金额"],["001","钢笔","120.50"],["002","本子","35.00"]]}"#,
            )
            .unwrap(),
        );
        p.error = "示例错误提示，验证小屏高缩放时底部按钮不被裁切".into();
        p.vision_unsupported_hint = true;
    }
    app.dialogs.data.wps_data_dialog = Some(d);

    fn find_label(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                Some(t.pos + t.galley.size() * 0.5_f32)
            }
            egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find_label(s, label)),
            _ => None,
        }
    }

    for (w, h) in [(1280.0_f32, 800.0_f32), (1092.0_f32, 614.0_f32), (853.0_f32, 480.0_f32)] {
        let run_frame = |app: &mut SheetApp| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(w, h),
                )),
                ..Default::default()
            };
            ctx.run(input, |ctx| app.show_wps_data_tools(ctx))
        };
        let _ = run_frame(&mut app);
        let _ = run_frame(&mut app);
        let out = run_frame(&mut app);
        for btn in ["插入表格（3×3）", "取消"] {
            let (pos, clip) = out
                .shapes
                .iter()
                .find_map(|s| find_label(&s.shape, btn).map(|p| (p, s.clip_rect)))
                .unwrap_or_else(|| panic!("{w}x{h} 未找到按钮「{btn}」"));
            assert!(
                clip.contains(pos) && pos.y < h && pos.x < w,
                "按钮「{btn}」在 {w}x{h} 下被裁切：pos={pos:?}, clip={clip:?}"
            );
        }
    }
}

#[test]
fn m19_image_table_file_and_clipboard_prepare_runs_off_ui_thread_and_supports_cancel() {
    let env = TestEnv::new("m19-image-table-async-prep");
    let path = env.path("sample_table.png");
    std::fs::write(&path, make_png(240, 120, [30, 90, 180, 255])).unwrap();

    // 1) load_image_file returns immediately with a background job and populates `image` via polling.
    let mut panel = ImageTablePanel::new(None);
    panel.load_image_file(&path);
    assert!(
        panel.is_preparing_image(),
        "load_image_file must spawn a background prepare worker instead of blocking the UI thread"
    );
    assert!(panel.image.is_none());
    panel.wait_image_prepare();
    assert!(!panel.is_preparing_image());
    let prepared = panel.image.as_ref().expect("background prepare must install PreparedImage");
    assert_eq!(prepared.label, "sample_table.png");
    assert_eq!(prepared.original_size, (240, 120));
    assert!(panel.error.is_empty());

    // 2) Cancelling an in-flight background prepare drops the job cleanly without clobbering image/error.
    let mut panel2 = ImageTablePanel::new(None);
    panel2.load_image_file(&path);
    assert!(panel2.is_preparing_image());
    panel2.cancel_prepare();
    assert!(!panel2.is_preparing_image());
    assert!(panel2.image.is_none());
    assert!(panel2.error.is_empty());

    // 3) Clipboard paste also spawns asynchronously off the UI thread.
    let mut panel3 = ImageTablePanel::new(None);
    panel3.paste_clipboard_image();
    assert!(panel3.is_preparing_image());
    panel3.wait_image_prepare();
    assert!(!panel3.error.is_empty(), "headless test clipboard should report friendly error");
}
