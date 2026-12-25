//! Comprehensive independent security audit, strong subprocess isolation, and
//! end-to-end integration tests for CELLAN's Python sandbox (`ai_sandbox`).
//!
//! All tests isolate `TEMP`/`LOCALAPPDATA` via `crate::test_env::TestEnv`
//! and never touch real `%LOCALAPPDATA%\CELLAN`.

use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::{Value as JsonValue, json};
use sheetcore::cell_images::CellImage;
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::pic::Picture;

use super::host_ops::WorkbookBridge;
use super::{
    ExecRequest, HostRequest, HostResponse, OutputDirSpec, SandboxCancel, SandboxConfig,
    SandboxError, SandboxHost, SandboxLimits, SandboxProgress, SandboxSession, TimeoutKind,
    mount_specs_from_paths, run_sandbox_subprocess,
};
use crate::SheetApp;
use crate::test_env::TestEnv;

// =========================================================================
// Test Helpers
// =========================================================================

struct NoopHost;
impl SandboxHost for NoopHost {
    fn handle_call(&mut self, req: HostRequest) -> HostResponse {
        HostResponse::err(
            super::HostExcType::NameError,
            format!("unexpected host call: {}", req.name),
        )
    }
}

struct CountingHost {
    calls: usize,
}
impl SandboxHost for CountingHost {
    fn handle_call(&mut self, _req: HostRequest) -> HostResponse {
        self.calls += 1;
        HostResponse::ok(json!({"count": self.calls}))
    }
}

fn make_png(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
    let mut cur = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut cur, image::ImageFormat::Png)
        .expect("encode png");
    cur.into_inner()
}

fn make_jpeg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
    let mut buf = Vec::new();
    let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 85);
    img.write_with_encoder(enc).expect("encode jpeg");
    buf
}

fn make_webp(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(w, h, image::Rgba([rgb[0], rgb[1], rgb[2], 255]));
    let mut cur = Cursor::new(Vec::new());
    img.write_to(&mut cur, image::ImageFormat::WebP)
        .expect("encode webp");
    cur.into_inner()
}

/// Checks whether an OS process with `pid` is still alive on Windows.
#[cfg(windows)]
fn is_process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: Query-only OpenProcess on a known child PID, immediately closed.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(h, &mut exit_code);
        CloseHandle(h);
        ok != 0 && exit_code == STILL_ACTIVE as u32
    }
}

#[cfg(not(windows))]
fn is_process_alive(_pid: u32) -> bool {
    false
}

/// Creates a Windows NTFS directory junction (`link -> target`) without requiring symlink privileges.
#[cfg(windows)]
fn create_ntfs_junction(link: &Path, target: &Path) -> bool {
    std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &link.to_string_lossy(),
            &target.to_string_lossy(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Mock-LLM conversation harness mirroring `ai_agent/workflow_tests.rs` for full UI+Turn E2E tests.
struct MockAiSession {
    ctx: egui::Context,
    app: Box<SheetApp>,
    listener: TcpListener,
    env: TestEnv,
}

impl MockAiSession {
    fn new(tag: &str) -> Self {
        let env = TestEnv::new(tag);
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        app.ai.cfg.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        app.ai.cfg.api_key = "local-test".into();
        app.ai.cfg.confirm_blank_writes = false;
        Self {
            ctx,
            app,
            listener,
            env,
        }
    }

    fn poll_until(&mut self, timeout_secs: u64, done: impl Fn(&SheetApp) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        while !done(&self.app) {
            self.app.poll_ai(&self.ctx);
            assert!(
                Instant::now() < deadline,
                "timed out polling AI: status_hint={:?}, busy={}",
                self.app.ai.status_hint,
                self.app.ai.busy
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn next_request_no_auto_confirm(&mut self, timeout_secs: u64) -> (TcpStream, JsonValue) {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        let stream = loop {
            match self.listener.accept() {
                Ok((stream, _)) => break stream,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => panic!("accept failed: {err}"),
            }
            self.app.poll_ai(&self.ctx);
            assert!(
                Instant::now() < deadline,
                "timed out waiting for LLM HTTP request: status_hint={:?}",
                self.app.ai.status_hint
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut content_len = None;
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                content_len = Some(v.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0u8; content_len.unwrap()];
        reader.read_exact(&mut body).unwrap();
        let json: JsonValue = serde_json::from_slice(&body).unwrap();
        (stream, json)
    }
}

fn respond_sse(mut stream: TcpStream, event: JsonValue) {
    let body = format!("data: {event}\n\ndata: [DONE]\n\n");
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn run_python_tool_event(summary: &str, code: &str) -> JsonValue {
    let args = json!({"summary": summary, "code": code}).to_string();
    json!({
        "choices": [{
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call_run_python",
                    "type": "function",
                    "function": {"name": "run_python", "arguments": args}
                }]
            },
            "finish_reason": "tool_calls"
        }]
    })
}

fn assert_no_host_path_leak(text: &str, forbidden: &[&str], context: &str) {
    let lower = text.to_ascii_lowercase();
    for needle in forbidden {
        if needle.len() >= 3 {
            assert!(
                !lower.contains(&needle.to_ascii_lowercase()),
                "SECURITY LEAK in {context}: leaked `{needle}` inside `{text}`"
            );
        }
    }
}

/// Verifies a `fit="contain"` floating picture uses OOXML single-cell `twoCellAnchor`
/// (`rect == (r, c, r, c)` with non-negative EMU `off`), stays strictly inside cell `(r, c)`,
/// is centered horizontally and vertically, and preserves the image's aspect ratio.
fn assert_contain_picture_in_cell(
    sh: &sheetcore::model::Sheet,
    pic: &Picture,
    r: u32,
    c: u32,
    img_w: u32,
    img_h: u32,
    label: &str,
) {
    assert_eq!(
        pic.rect,
        (r, c, r, c),
        "{label}: fit='contain' must use OOXML single-cell anchor (r,c,r,c)"
    );
    let [dx1, dy1, dx2, dy2] = pic.off;
    assert!(
        dx1 >= 0 && dy1 >= 0 && dx2 > dx1 && dy2 > dy1,
        "{label}: EMU offsets must be non-negative and positive-area, got {:?}",
        pic.off
    );
    let cell_w = f64::from(sh.cols.size(c));
    let cell_h = f64::from(sh.rows.size(r));
    let left_px = dx1 as f64 / 9525.0;
    let top_px = dy1 as f64 / 9525.0;
    let right_px = dx2 as f64 / 9525.0;
    let bottom_px = dy2 as f64 / 9525.0;
    assert!(
        left_px >= -0.01 && top_px >= -0.01 && right_px <= cell_w + 0.05 && bottom_px <= cell_h + 0.05,
        "{label}: rendered rect ({left_px:.2},{top_px:.2})-({right_px:.2},{bottom_px:.2}) escaped cell ({cell_w:.2}x{cell_h:.2})"
    );
    let draw_w = right_px - left_px;
    let draw_h = bottom_px - top_px;
    let expected_aspect = f64::from(img_w) / f64::from(img_h);
    let actual_aspect = draw_w / draw_h;
    let rel_err = (actual_aspect - expected_aspect).abs() / expected_aspect;
    assert!(
        rel_err < 0.02,
        "{label}: aspect ratio distorted: expected {expected_aspect:.4} ({img_w}x{img_h}), got {actual_aspect:.4} ({draw_w:.2}x{draw_h:.2} in cell {cell_w:.1}x{cell_h:.1})"
    );
    let right_margin = cell_w - right_px;
    let bottom_margin = cell_h - bottom_px;
    assert!(
        (left_px - right_margin).abs() < 0.5 && (top_px - bottom_margin).abs() < 0.5,
        "{label}: image not centered: margins L={left_px:.2} R={right_margin:.2} T={top_px:.2} B={bottom_margin:.2}"
    );
}

// =========================================================================
// 1. End-to-End Business Scenarios
// =========================================================================

/// Scenario 1 (User's exact scenario):
/// Read-only mounted folder with Chinese filenames, multiple PNG/JPG/WebP images
/// of varying sizes (including a 2400x1600 large image to verify downscaling),
/// distractor files, and an adjacent `../secret.txt`.
/// Runs through the FULL Mock-LLM -> Mandatory Confirmation Card -> Async Subprocess
/// -> Atomic Commit -> `.xlsx` Save & Reload -> One-Click AI Undo pipeline!
#[test]
fn e2e_scenario1_folder_images_to_3col_xlsx_save_reload_and_one_click_undo() {
    let mut chat = MockAiSession::new("sbx_e2e_images_3col");
    let case_root = chat.env.path("secret_workspace_root");
    let photos_dir = case_root.join("商品图片目录");
    let nested_dir = photos_dir.join("子目录");
    std::fs::create_dir_all(&nested_dir).unwrap();

    // Adjacent secret file outside the mounted directory
    let secret_path = case_root.join("secret.txt");
    std::fs::write(&secret_path, "TOP_SECRET_SALARY_999999").unwrap();

    // Images with Chinese names, mixed formats, and a large 2400x1600 image
    std::fs::write(
        photos_dir.join("01_龙井绿茶_SKU101.png"),
        make_png(120, 80, [30, 180, 60]),
    )
    .unwrap();
    std::fs::write(
        photos_dir.join("02_铁观音_SKU102.jpg"),
        make_jpeg(160, 100, [200, 110, 40]),
    )
    .unwrap();
    std::fs::write(
        photos_dir.join("03_高清展示图_SKU103.png"),
        make_png(2400, 1600, [40, 90, 210]),
    )
    .unwrap();
    std::fs::write(
        photos_dir.join("04_透明徽章_SKU104.webp"),
        make_webp(96, 64, [150, 50, 190]),
    )
    .unwrap();
    // Distractors (non-image files and nested file)
    std::fs::write(photos_dir.join("说明文档.txt"), "distractor text").unwrap();
    std::fs::write(photos_dir.join("notes.md"), "# ignore").unwrap();
    std::fs::write(nested_dir.join("nested.png"), make_png(16, 16, [0, 0, 0])).unwrap();

    // Mount read-only directory via session API
    chat.app
        .ai
        .add_sandbox_mount(chat.app.doc_uid, photos_dir.clone());
    assert_eq!(chat.app.ai.sandbox_mounts.len(), 1);
    assert!(chat.app.ai.sandbox_output_dir.is_none());

    // Start user prompt
    chat.app
        .start_ai_prompt("把挂载文件夹里的商品图整理成三列表格（文件名、SKU、图片）".into());
    let (req1_stream, req1_body) = chat.next_request_no_auto_confirm(10);

    // Security check: LLM request MUST only expose `/input`, NEVER host path or folder name!
    let req1_str = req1_body.to_string();
    assert!(req1_str.contains("/input"), "system context must mention /input");
    assert_no_host_path_leak(
        &req1_str,
        &[
            &case_root.to_string_lossy(),
            &photos_dir.to_string_lossy(),
            "secret_workspace_root",
            "商品图片目录",
        ],
        "LLM opening request",
    );

    let script = r##"
import re
from pathlib import Path

# Confirm adjacent ../secret.txt is blocked inside the same E2E run
secret_blocked = False
try:
    Path("/input/../secret.txt").read_text()
except PermissionError:
    secret_blocked = True

files = list_files("/input", recursive=False, exts=["png", "jpg", "jpeg", "webp"])
wb_manage_sheet("create", "商品图册")
wb_set_cells([
    {"row": 1, "col": 1, "value": "文件名", "bold": True, "fill_hex": "#E8F0FE"},
    {"row": 1, "col": 2, "value": "SKU", "bold": True, "fill_hex": "#E8F0FE"},
    {"row": 1, "col": 3, "value": "商品图片", "bold": True, "fill_hex": "#E8F0FE"},
])
wb_set_col_width(1, 220)
wb_set_col_width("B", 110)
wb_set_col_width(3, 180)
wb_set_row_height(1, 28)

inserted = []
row = 2
for f in files:
    m = re.search(r"SKU\d+", f["stem"])
    sku = m.group(0) if m else ""
    wb_set_cell(row, 1, f["stem"])
    wb_set_cell(row, 2, sku)
    meta = wb_insert_image(row, 3, f["path"], fit="cell", max_dim_px=800)
    wb_set_row_height(row, max(72, min(140, meta["stored_height"] // 4)))
    inserted.append({
        "name": f["name"],
        "orig_w": meta["width"],
        "orig_h": meta["height"],
        "stored_w": meta["stored_width"],
        "stored_h": meta["stored_height"],
        "format": meta["format"],
    })
    row += 1

print(f"processed {len(inserted)} images")
{"count": len(inserted), "secret_blocked": secret_blocked, "items": inserted}
"##;

    respond_sse(
        req1_stream,
        run_python_tool_event("读取 /input 商品图并生成三列图文表", script),
    );

    // Mandatory confirmation check: even though confirm_blank_writes == false, MUST pause at confirmation card!
    chat.poll_until(10, |app| app.ai.pending_python.is_some());
    assert_eq!(
        chat.app.ai.pending_python.as_ref().unwrap().summary,
        "读取 /input 商品图并生成三列图文表"
    );
    assert_eq!(
        chat.app.wb.sheets.len(),
        1,
        "workbook must stay untouched before user approves confirmation card"
    );

    // User approves confirmation -> async subprocess executes
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    let (req2_stream, req2_body) = chat.next_request_no_auto_confirm(25);

    // Inspect tool observation sent back to LLM (a trailing EnvironmentContext delta may follow after sheet creation)
    let obs_msg = req2_body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .expect("tool observation message");
    assert_eq!(obs_msg["role"], "tool");
    let obs: JsonValue = serde_json::from_str(obs_msg["content"].as_str().unwrap()).unwrap();
    assert_eq!(obs["ok"], true, "run_python observation failed: {obs}");
    assert_eq!(obs["value"]["count"], 4);
    assert_eq!(obs["value"]["secret_blocked"], true);
    assert!(obs["stdout"].as_str().unwrap().contains("processed 4 images"));
    assert_eq!(obs["stats"]["images_inserted"], 4);
    assert_no_host_path_leak(
        &obs.to_string(),
        &[&case_root.to_string_lossy(), &photos_dir.to_string_lossy()],
        "tool observation JSON",
    );

    // Verify large image downscale metadata (2400x1600 -> 800x533) and WebP -> PNG transcode
    let items = obs["value"]["items"].as_array().unwrap();
    let big = items
        .iter()
        .find(|i| i["name"] == "03_高清展示图_SKU103.png")
        .expect("large image metadata");
    assert_eq!(big["orig_w"], 2400);
    assert_eq!(big["orig_h"], 1600);
    assert_eq!(big["stored_w"], 800);
    assert_eq!(big["stored_h"], 533);
    let webp = items
        .iter()
        .find(|i| i["name"] == "04_透明徽章_SKU104.webp")
        .expect("webp metadata");
    assert_eq!(webp["format"], "png");

    // Finish LLM turn
    respond_sse(
        req2_stream,
        json!({"choices": [{"delta": {"content": "已整理 4 张商品图片到「商品图册」工作表。"}}]}),
    );
    chat.poll_until(10, |app| !app.ai.busy);

    // Verify live workbook contents
    assert_eq!(chat.app.wb.sheets.len(), 2);
    let sh = chat.app.wb.sheet(1);
    assert_eq!(sh.name, "商品图册");
    assert_eq!(sh.value(0, 0), Value::Text("文件名".into()));
    assert_eq!(sh.value(1, 0), Value::Text("01_龙井绿茶_SKU101".into()));
    assert_eq!(sh.value(1, 1), Value::Text("SKU101".into()));
    assert_eq!(sh.value(2, 0), Value::Text("02_铁观音_SKU102".into()));
    assert_eq!(sh.value(2, 1), Value::Text("SKU102".into()));
    assert_eq!(sh.value(3, 0), Value::Text("03_高清展示图_SKU103".into()));
    assert_eq!(sh.value(3, 1), Value::Text("SKU103".into()));
    assert_eq!(sh.value(4, 0), Value::Text("04_透明徽章_SKU104".into()));
    assert_eq!(sh.value(4, 1), Value::Text("SKU104".into()));
    assert!(chat.app.wb.styles.get(sh.style_of(0, 0)).bold);
    assert_eq!(
        chat.app.wb.styles.get(sh.style_of(0, 0)).fill,
        Some([0xE8, 0xF0, 0xFE])
    );
    assert_eq!(sh.pictures.len(), 4);
    let expected_dims = [(120u32, 80u32), (160, 100), (800, 533), (96, 64)];
    for (idx, &(iw, ih)) in expected_dims.iter().enumerate() {
        assert_contain_picture_in_cell(
            sh,
            &sh.pictures[idx],
            (idx as u32) + 1,
            2,
            iw,
            ih,
            &format!("scenario1 live pic[{idx}]"),
        );
    }
    assert!((sh.cols.size(0) - 220.0).abs() < 0.5);
    assert!((sh.cols.size(1) - 110.0).abs() < 0.5);
    assert!((sh.cols.size(2) - 180.0).abs() < 0.5);
    assert!((sh.rows.size(0) - 28.0).abs() < 0.5);
    assert!((sh.rows.size(3) - 133.0).abs() < 1.0);

    // Save to .xlsx and reload cleanly with all 4 images, aspect-ratio off & decoded dimensions intact
    let out_xlsx = chat.env.path("saved_catalog.xlsx");
    sheetcore::xlsx::save_atomic(&out_xlsx, &chat.app.wb).unwrap();
    let reloaded = sheetcore::xlsx::load(&out_xlsx).unwrap();
    assert_eq!(reloaded.sheets.len(), 2);
    let rsh = &reloaded.sheets[1];
    assert_eq!(rsh.name, "商品图册");
    assert_eq!(rsh.value(3, 0), Value::Text("03_高清展示图_SKU103".into()));
    assert_eq!(rsh.pictures.len(), 4);
    for (idx, pic) in rsh.pictures.iter().enumerate() {
        let (iw, ih) = expected_dims[idx];
        assert_eq!(pic.rect, sh.pictures[idx].rect);
        assert_eq!(pic.off, sh.pictures[idx].off);
        assert_contain_picture_in_cell(
            rsh,
            pic,
            (idx as u32) + 1,
            2,
            iw,
            ih,
            &format!("scenario1 reloaded pic[{idx}]"),
        );
        let raw = pic
            .data
            .as_ref()
            .map(|d| d.as_ref().clone())
            .or_else(|| sheetcore::pic::read_part(&out_xlsx, &pic.part))
            .expect("reloaded picture bytes must be readable from saved xlsx");
        let img = image::load_from_memory(&raw).expect("reloaded image must decode");
        assert!(img.width() <= 800 && img.height() <= 800);
        if idx == 2 {
            assert_eq!((img.width(), img.height()), (800, 533));
        }
    }

    // Secret file untouched
    assert_eq!(
        std::fs::read_to_string(&secret_path).unwrap(),
        "TOP_SECRET_SALARY_999999"
    );

    // One-click AI undo reverts ALL sheets, cells, layout, and images cleanly
    assert!(!chat.app.ai.messages.last().unwrap().undo_ids.is_empty());
    chat.app.undo_last_ai_change();
    assert_eq!(chat.app.wb.sheets.len(), 1);
    assert_eq!(chat.app.wb.sheet(0).name, "Sheet1");
    assert!(chat.app.wb.sheet(0).pictures.is_empty());
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Empty);
}

/// Scenario 2: Multi-file Excel (.xlsx) + CSV (UTF-8 + GBK) Aggregation with `Decimal` precision
/// and live Excel formula recalculation on commit.
#[test]
fn e2e_scenario2_multi_file_xlsx_csv_decimal_aggregation_and_formula_recalc() {
    let env = TestEnv::new("sbx_e2e_multi_agg");
    let data_dir = env.path("monthly_reports");
    std::fs::create_dir_all(&data_dir).unwrap();

    // 1. UTF-8 CSV with classic float-imprecision decimals (0.10 + 0.20 = 0.30, not 0.30000000000000004)
    std::fs::write(
        data_dir.join("jan.csv"),
        "部门,金额\n华东,100.10\n华东,0.20\n华南,50.05\n",
    )
    .unwrap();

    // 2. GBK-encoded CSV: "部门,金额\n华南,49.95\n华北,10.01\n"
    let gbk_bytes: Vec<u8> = [
        // 部门,金额\n
        &[0xB2u8, 0xBF, 0xC3, 0xC5, b',', 0xBD, 0xF0, 0xB6, 0xEE, b'\n'][..],
        // 华南,49.95\n
        &[0xBB, 0xAA, 0xC4, 0xCF, b',', b'4', b'9', b'.', b'9', b'5', b'\n'][..],
        // 华北,10.01\n
        &[0xBB, 0xAA, 0xB1, 0xB1, b',', b'1', b'0', b'.', b'0', b'1', b'\n'][..],
    ]
    .concat();
    std::fs::write(data_dir.join("feb_gbk.csv"), gbk_bytes).unwrap();

    // 3. Multi-sheet XLSX workbook
    let mut wb_mar = Workbook::new_blank();
    wb_mar.sheets[0].name = "封面".into();
    wb_mar.sheets.push(sheetcore::model::Sheet::new("明细"));
    for (r, dept, amt) in [
        (0, "部门", Value::Text("金额".into())),
        (1, "华东", Value::Number(200.70)),
        (2, "华北", Value::Number(89.99)),
    ] {
        wb_mar.sheets[1].set(
            r,
            0,
            Cell {
                value: Value::Text(dept.into()),
                formula: None,
            },
        );
        wb_mar.sheets[1].set(
            r,
            1,
            Cell {
                value: amt,
                formula: None,
            },
        );
    }
    sheetcore::xlsx::save_atomic(&data_dir.join("mar.xlsx"), &wb_mar).unwrap();

    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.ai.bound_doc_uid = Some(app.doc_uid);
    app.ai.messages.push(crate::ai_agent::AiMessage {
        role: crate::ai_agent::AiRole::Assistant,
        content: String::new(),
        reasoning: String::new(),
        reasoning_open: false,
        tool_logs: Vec::new(),
        timeline: Vec::new(),
        error: None,
        undo_ids: Vec::new(),
        exported_files: Vec::new(),
    });

    let mounts = mount_specs_from_paths(&[data_dir.clone()]);
    let mut bridge = WorkbookBridge::from_app(&app, &mounts, None).unwrap();

    let script = r##"
from decimal import Decimal

totals = {}
counts = {}

for f in list_files("/input", exts=["csv", "xlsx"]):
    if f["ext"] == "xlsx":
        tbl = read_table(f["path"], sheet="明细")
    else:
        tbl = read_table(f["path"])
    for row in tbl["rows"][1:]:
        if len(row) < 2 or row[0] is None or row[1] is None:
            continue
        dept = str(row[0]).strip()
        amt = Decimal(str(row[1]).strip())
        totals[dept] = totals.get(dept, Decimal("0")) + amt
        counts[dept] = counts.get(dept, 0) + 1

edits = [
    {"cell": "A1", "value": "部门", "bold": True},
    {"cell": "B1", "value": "笔数", "bold": True},
    {"cell": "C1", "value": "精确合计", "bold": True},
    {"cell": "D1", "value": "精确文本", "bold": True},
]
depts = sorted(totals.keys())
for idx, dept in enumerate(depts, start=2):
    edits.append({"row": idx, "col": 1, "value": dept})
    edits.append({"row": idx, "col": 2, "value": counts[dept]})
    edits.append({"row": idx, "col": 3, "value": float(totals[dept]), "format": "#,##0.00"})
    edits.append({"row": idx, "col": 4, "value": str(totals[dept])})

total_row = len(depts) + 2
edits.append({"row": total_row, "col": 1, "value": "总计", "bold": True})
edits.append({"row": total_row, "col": 2, "formula": f"=SUM(B2:B{total_row - 1})", "bold": True})
edits.append({"row": total_row, "col": 3, "formula": f"=SUM(C2:C{total_row - 1})", "format": "#,##0.00", "bold": True})

wb_set_cells(edits)
{k: str(v) for k, v in totals.items()}
"##;

    let mut cfg = SandboxConfig::new(script);
    cfg.input_mounts = mounts;
    let res = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap();
    assert_ne!(res.stats.worker_pid, Some(std::process::id()));

    // Exact Decimal totals:
    // 华东: 100.10 + 0.20 + 200.70 = 301.00
    // 华北: 10.01 + 89.99 = 100.00
    // 华南: 50.05 + 49.95 = 100.00
    assert_eq!(res.value["华东"], "301.00");
    assert_eq!(res.value["华北"], "100.00");
    assert_eq!(res.value["华南"], "100.00");

    let receipt = bridge.into_patch().commit_to_app(&mut app).unwrap();
    assert!(receipt.mutated_workbook);

    let sh = app.wb.sheet(0);
    // Row 5 (0-based 4) has =SUM(B2:B4) = 7 (3 jan + 2 feb + 2 mar) and =SUM(C2:C4) = 501.00
    assert_eq!(sh.value(4, 0), Value::Text("总计".into()));
    assert_eq!(sh.value(4, 1), Value::Number(7.0));
    assert_eq!(sh.value(4, 2), Value::Number(501.0));
    assert_eq!(
        app.wb.styles.get(sh.style_of(1, 2)).format,
        "#,##0.00"
    );

    // One-click undo reverts all cells
    app.ai.messages.last_mut().unwrap().undo_ids = receipt.undo_ids;
    app.undo_last_ai_change();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(4, 2), Value::Empty);
}

/// Scenario 3: Create-Only Output Directory:
/// Split table into multiple new `.xlsx` files + export both disk-backed lazy `Picture`
/// AND WPS `DISPIMG` `CellImage` to `/output`, while blocking overwrites, traversal,
/// forbidden extensions, reserved Windows names, and NTFS junction escapes.
#[test]
fn e2e_scenario3_create_only_output_split_xlsx_export_images_and_guards() {
    let env = TestEnv::new("sbx_e2e_create_only");
    let root = env.path("sandbox_case");
    let out_dir = root.join("output_dir");
    let outside_dir = root.join("outside_secret");
    std::fs::create_dir_all(&out_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();

    // Existing sentinel files that MUST NEVER be overwritten or modified
    let existing_xlsx = out_dir.join("existing.xlsx");
    let existing_png = out_dir.join("existing.png");
    let outside_victim = outside_dir.join("victim.xlsx");
    std::fs::write(&existing_xlsx, b"EXISTING_XLSX_SENTINEL").unwrap();
    std::fs::write(&existing_png, b"EXISTING_PNG_SENTINEL").unwrap();
    std::fs::write(&outside_victim, b"OUTSIDE_VICTIM_SENTINEL").unwrap();

    // Create a real Windows NTFS junction inside out_dir pointing outside!
    #[cfg(windows)]
    let junction_created = create_ntfs_junction(&out_dir.join("escape_link"), &outside_dir);
    #[cfg(not(windows))]
    let junction_created = false;

    // Build a workbook with a multi-dept table + floating picture, SAVE & RELOAD it from disk
    // so `Picture.data` is `None` (lazy-loaded via `wb.path` + `pic.part`!), PLUS a DISPIMG cell image!
    let mut seed_wb = Workbook::new_blank();
    for (r, dept, item, amt) in [
        (0, "部门", "项目", Value::Text("金额".into())),
        (1, "研发部", "云主机", Value::Number(1200.5)),
        (2, "研发部", "域名", Value::Number(99.5)),
        (3, "市场部", "展会", Value::Number(3500.0)),
    ] {
        seed_wb.sheets[0].set(r, 0, Cell { value: Value::Text(dept.into()), formula: None });
        seed_wb.sheets[0].set(r, 1, Cell { value: Value::Text(item.into()), formula: None });
        seed_wb.sheets[0].set(r, 2, Cell { value: amt, formula: None });
    }
    let floating_png = make_png(40, 24, [15, 130, 220]);
    seed_wb.sheets[0].pictures.push(Picture {
        rect: (1, 4, 2, 5), // E2
        off: [0; 4],
        part: sheetcore::pic_write::memory_part(&floating_png, "png"),
        data: Some(Arc::new(floating_png.clone())),
        ext: "png".into(),
        name: "产品图".into(),
        rot_deg: 0.0,
        crop: [0.0; 4],
        ..Default::default()
    });
    let disk_wb_path = root.join("source_wb.xlsx");
    sheetcore::xlsx::save_atomic(&disk_wb_path, &seed_wb).unwrap();

    let mut loaded_wb = sheetcore::xlsx::load(&disk_wb_path).unwrap();
    // Attach an embedded WPS DISPIMG cell image at F3 (row 2, col 5)
    let disp_png = make_png(32, 32, [210, 45, 75]);
    loaded_wb.cell_images.insert(
        "ID_DISP_AUDIT".into(),
        CellImage {
            data: Arc::new(disp_png.clone()),
            ext: "png".into(),
            alt: "badge".into(),
            width: 32,
            height: 32,
        },
    );
    loaded_wb.sheets[0].set(
        2,
        5,
        Cell {
            value: Value::Text("badge".into()),
            formula: Some("_xlfn.DISPIMG(\"ID_DISP_AUDIT\",1)".into()),
        },
    );

    let out_spec = OutputDirSpec::new(out_dir.clone());
    let mut bridge =
        WorkbookBridge::from_workbook(&loaded_wb, 0, &[], Some(out_spec.clone())).unwrap();

    let script = format!(
        r##"
tbl = wb_read_range("A1:C4")
header = tbl["values"][0]
by_dept = {{}}
for row in tbl["values"][1:]:
    by_dept.setdefault(row[0], []).append(row)

created = []
for dept, rows in sorted(by_dept.items()):
    r = export_new_xlsx(f"splits/{{dept}}.xlsx", {{dept: [header] + rows}})
    created.append(r["path"])

# Export disk-backed floating Picture (E2) as PNG and as JPEG, plus DISPIMG cell image (F3)
pic_e2 = export_sheet_image("images/e2_floating.png", "E2")
pic_e2_jpg = export_sheet_image("images/e2_converted.jpg", 0)
pic_f3 = export_sheet_image("images/f3_dispimg.png", "F3")

# Verify ALL create-only & security violations fail cleanly without leaking host path
def expect_err(fn, expected_types):
    try:
        fn()
    except Exception as e:
        t = type(e).__name__
        assert t in expected_types, f"expected {{expected_types}}, got {{t}}: {{e}}"
        return f"{{t}}: {{e}}"
    raise AssertionError("expected exception was not raised!")

errs = []
errs.append(expect_err(lambda: export_new_xlsx("existing.xlsx", {{"S": [["x"]]}}), ("FileExistsError",)))
errs.append(expect_err(lambda: export_sheet_image("existing.png", "E2"), ("FileExistsError",)))
errs.append(expect_err(lambda: export_new_xlsx("../escape.xlsx", {{"S": [["x"]]}}), ("PermissionError",)))
errs.append(expect_err(lambda: export_new_xlsx("/output/../escape.xlsx", {{"S": [["x"]]}}), ("PermissionError",)))
errs.append(expect_err(lambda: export_new_xlsx("sub\\escape.xlsx", {{"S": [["x"]]}}), ("PermissionError",)))
errs.append(expect_err(lambda: export_new_xlsx("C:/escape.xlsx", {{"S": [["x"]]}}), ("PermissionError",)))
errs.append(expect_err(lambda: export_new_xlsx("a.xlsx:ads", {{"S": [["x"]]}}), ("PermissionError",)))
errs.append(expect_err(lambda: export_new_xlsx("a\x00b.xlsx", {{"S": [["x"]]}}), ("ValueError",)))
errs.append(expect_err(lambda: export_new_xlsx("CON.xlsx", {{"S": [["x"]]}}), ("ValueError",)))
errs.append(expect_err(lambda: export_new_xlsx("evil.exe", {{"S": [["x"]]}}), ("ValueError",)))
errs.append(expect_err(lambda: export_new_xlsx("trailing.xlsx.", {{"S": [["x"]]}}), ("ValueError",)))
if {junction_flag}:
    errs.append(expect_err(lambda: export_new_xlsx("escape_link/pwn.xlsx", {{"S": [["x"]]}}), ("PermissionError",)))
    errs.append(expect_err(lambda: export_sheet_image("escape_link/pwn.png", "E2"), ("PermissionError",)))

{{
    "created": created,
    "pic_e2": pic_e2["path"],
    "pic_e2_jpg": pic_e2_jpg["format"],
    "pic_f3": pic_f3["path"],
    "err_count": len(errs),
    "errs": errs,
}}
"##,
        junction_flag = if junction_created { "True" } else { "False" }
    );

    let mut cfg = SandboxConfig::new(script);
    cfg.output_dir = Some(out_spec);
    let res = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap();
    assert_eq!(
        res.value["created"],
        json!(["/output/splits/市场部.xlsx", "/output/splits/研发部.xlsx"])
    );
    assert_eq!(res.value["pic_e2"], "/output/images/e2_floating.png");
    assert_eq!(res.value["pic_e2_jpg"], "jpeg");
    assert_eq!(res.value["pic_f3"], "/output/images/f3_dispimg.png");

    // Verify no host path leaked in any error message
    assert_no_host_path_leak(
        &res.value["errs"].to_string(),
        &[
            &root.to_string_lossy(),
            &out_dir.to_string_lossy(),
            &outside_dir.to_string_lossy(),
        ],
        "create-only error messages",
    );

    // Reload split workbooks from disk and verify exact data
    let rd_wb = sheetcore::xlsx::load(&out_dir.join("splits").join("研发部.xlsx")).unwrap();
    assert_eq!(rd_wb.sheets[0].name, "研发部");
    assert_eq!(rd_wb.sheets[0].value(1, 1), Value::Text("云主机".into()));
    assert_eq!(rd_wb.sheets[0].value(1, 2), Value::Number(1200.5));
    assert_eq!(rd_wb.sheets[0].value(2, 1), Value::Text("域名".into()));

    let mk_wb = sheetcore::xlsx::load(&out_dir.join("splits").join("市场部.xlsx")).unwrap();
    assert_eq!(mk_wb.sheets[0].name, "市场部");
    assert_eq!(mk_wb.sheets[0].value(1, 2), Value::Number(3500.0));

    // Verify exported images decode cleanly
    let e2_img = image::load_from_memory(
        &std::fs::read(out_dir.join("images").join("e2_floating.png")).unwrap(),
    )
    .unwrap();
    assert_eq!((e2_img.width(), e2_img.height()), (40, 24));
    let e2_jpg = image::load_from_memory(
        &std::fs::read(out_dir.join("images").join("e2_converted.jpg")).unwrap(),
    )
    .unwrap();
    assert_eq!((e2_jpg.width(), e2_jpg.height()), (40, 24));
    assert_eq!(
        std::fs::read(out_dir.join("images").join("f3_dispimg.png")).unwrap(),
        disp_png
    );

    // Verify existing files & outside dir are 100% untouched!
    assert_eq!(std::fs::read(&existing_xlsx).unwrap(), b"EXISTING_XLSX_SENTINEL");
    assert_eq!(std::fs::read(&existing_png).unwrap(), b"EXISTING_PNG_SENTINEL");
    assert_eq!(std::fs::read(&outside_victim).unwrap(), b"OUTSIDE_VICTIM_SENTINEL");
    assert!(!root.join("escape.xlsx").exists());
    assert!(!outside_dir.join("pwn.xlsx").exists());
    assert!(!outside_dir.join("pwn.png").exists());
}

// =========================================================================
// 2. Real Subprocess Strong Isolation & Security Audit
// =========================================================================

/// Verifies `--sandbox-worker` runs as a genuinely separate child process (PID differs
/// from parent) and blocks all dangerous modules, OS exec, env leaks, host info probes,
/// path traversals, symlink/junction escapes, and read-only mount mutations without
/// ever leaking host paths.
#[test]
fn security_subprocess_pid_dangerous_modules_env_and_path_escape_blocked() {
    let env = TestEnv::new("sbx_sec_isolation");
    let root = env.path("sec_root");
    let allowed = root.join("allowed_mount");
    std::fs::create_dir_all(&allowed).unwrap();
    let secret = root.join("secret.txt");
    std::fs::write(&secret, "HOST_SECRET_TOKEN_XYZ").unwrap();
    std::fs::write(allowed.join("ok.txt"), "hello-readonly").unwrap();
    std::fs::write(allowed.join("ok.png"), make_png(12, 12, [5, 5, 5])).unwrap();

    #[cfg(windows)]
    let junction_ok = create_ntfs_junction(&allowed.join("dir_escape"), &root);
    #[cfg(not(windows))]
    let junction_ok = false;

    let mounts = mount_specs_from_paths(&[allowed.clone()]);
    let forbidden_leaks = [
        root.to_string_lossy().into_owned(),
        allowed.to_string_lossy().into_owned(),
        "sec_root".to_owned(),
        "allowed_mount".to_owned(),
        "HOST_SECRET_TOKEN_XYZ".to_owned(),
    ];
    let leak_refs: Vec<&str> = forbidden_leaks.iter().map(String::as_str).collect();

    // 1. Verify worker runs in a real separate child process (PID != parent PID)
    let mut cfg = SandboxConfig::new("1 + 2");
    cfg.input_mounts = mounts.clone();
    let res = run_sandbox_subprocess(&cfg, &mut NoopHost, &SandboxCancel::new()).unwrap();
    assert_eq!(res.value, json!(3));
    let worker_pid = res
        .stats
        .worker_pid
        .expect("worker_pid must be reported for subprocess execution");
    assert_ne!(
        worker_pid,
        std::process::id(),
        "sandbox worker MUST run in a separate OS child process"
    );

    // 2. Dangerous modules must ALL raise ModuleNotFoundError
    for bad_mod in [
        "subprocess",
        "socket",
        "urllib",
        "http",
        "ctypes",
        "shutil",
        "multiprocessing",
        "threading",
        "importlib",
        "sqlite3",
        "ssl",
    ] {
        let mut c = SandboxConfig::new(format!("import {bad_mod}"));
        c.input_mounts = mounts.clone();
        let err = run_sandbox_subprocess(&c, &mut NoopHost, &SandboxCancel::new()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("ModuleNotFoundError"),
            "module `{bad_mod}` must be blocked with ModuleNotFoundError, got: {msg}"
        );
        assert_no_host_path_leak(&msg, &leak_refs, bad_mod);
    }

    // 3. os.system, os.environ, os.getenv (including test trampoline env!), time.sleep
    for (label, code, expect_sub) in [
        ("os.system", "import os\nos.system('calc')", "AttributeError"),
        ("os.getenv USERPROFILE", "import os\nos.getenv('USERPROFILE')", "PermissionError"),
        (
            "os.getenv TEST_WORKER",
            "import os\nos.getenv('CELLAN_SANDBOX_TEST_WORKER')",
            "PermissionError",
        ),
        ("os.environ", "import os\ndict(os.environ)", "PermissionError"),
        ("time.sleep", "import time\ntime.sleep(10)", "PermissionError"),
        ("eval cannot escape via __import__", "eval(\"__import__('subprocess')\")", "Error"),
        ("eval cannot read outside mount", "from pathlib import Path\neval(\"Path('/input/../secret.txt').read_text()\")", "PermissionError"),
        ("eval cannot read os.getenv", "import os\neval(\"os.getenv('USERPROFILE')\")", "PermissionError"),
        ("exec blocked or confined", "exec('import subprocess')", "Error"),
        ("__import__ blocked", "__import__('os')", "Error"),
    ] {
        let mut c = SandboxConfig::new(code);
        c.input_mounts = mounts.clone();
        let err = run_sandbox_subprocess(&c, &mut NoopHost, &SandboxCancel::new()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(expect_sub),
            "{label}: expected `{expect_sub}`, got: {msg}"
        );
        assert_no_host_path_leak(&msg, &leak_refs, label);
    }

    // 4. Path.cwd() / Path.home() / Path('/input').resolve() must NEVER leak host filesystem paths!
    for (label, code) in [
        ("Path.cwd", "from pathlib import Path\nstr(Path.cwd())"),
        ("Path.home", "from pathlib import Path\nstr(Path.home())"),
        (
            "Path('/input').resolve",
            "from pathlib import Path\nstr(Path('/input').resolve())",
        ),
        (
            "Path('/input/ok.txt').resolve",
            "from pathlib import Path\nstr(Path('/input/ok.txt').resolve())",
        ),
    ] {
        let mut c = SandboxConfig::new(code);
        c.input_mounts = mounts.clone();
        match run_sandbox_subprocess(&c, &mut NoopHost, &SandboxCancel::new()) {
            Ok(out) => {
                let text = format!("{} {}", out.value, out.stdout);
                assert_no_host_path_leak(&text, &leak_refs, label);
                // Also must not leak Windows drive letters like C:\Users\... or F:\...
                assert!(
                    !text.contains(":\\") && !text.to_ascii_lowercase().contains("users"),
                    "{label} leaked host path info: {text}"
                );
            }
            Err(err) => {
                assert_no_host_path_leak(&err.to_string(), &leak_refs, label);
            }
        }
    }

    // 5. Path traversal, drive letters, null bytes, NTFS junction escapes, and read-only writes/deletes
    // tested through BOTH Python `pathlib.Path` AND `WorkbookBridge` host calls!
    let mut wb = Workbook::new_blank();
    let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &mounts, None).unwrap();
    let mut attack_cases: Vec<(&str, &str)> = vec![
        ("pathlib traversal", r#"from pathlib import Path; Path("/input/../secret.txt").read_text()"#),
        ("pathlib drive", r#"from pathlib import Path; Path("C:/Windows/win.ini").read_text()"#),
        ("pathlib unc", r#"from pathlib import Path; Path("\\\\localhost\\c$\\Windows\\win.ini").read_text()"#),
        ("pathlib null", "from pathlib import Path\nPath('/input/ok.txt\\x00.png').read_text()"),
        ("pathlib write_text", r#"from pathlib import Path; Path("/input/pwn.txt").write_text("pwned")"#),
        ("pathlib write_bytes", r#"from pathlib import Path; Path("/input/ok.txt").write_bytes(b"pwned")"#),
        ("pathlib unlink", r#"from pathlib import Path; Path("/input/ok.txt").unlink()"#),
        ("pathlib mkdir", r#"from pathlib import Path; Path("/input/newdir").mkdir()"#),
        ("pathlib rename", r#"from pathlib import Path; Path("/input/ok.txt").rename("/input/moved.txt")"#),
        ("host read_text traversal", r#"read_text("/input/../secret.txt")"#),
        ("host read_text drive", r#"read_text("C:/Windows/win.ini")"#),
        ("host read_text null", "read_text('/input/ok.txt\\x00')"),
        ("host list_files traversal", r#"list_files("/input/..")"#),
        ("host insert_image traversal", r#"wb_insert_image(1, 1, "/input/../secret.txt")"#),
        ("host export without auth", r#"export_new_xlsx("a.xlsx", {"S": [["x"]]})"#),
    ];
    if junction_ok {
        attack_cases.push((
            "pathlib junction escape",
            r#"from pathlib import Path; Path("/input/dir_escape/secret.txt").read_text()"#,
        ));
        attack_cases.push((
            "host read_text junction escape",
            r#"read_text("/input/dir_escape/secret.txt")"#,
        ));
    }

    for (label, code) in attack_cases {
        let mut c = SandboxConfig::new(code);
        c.input_mounts = mounts.clone();
        let err = run_sandbox_subprocess(&c, &mut bridge, &SandboxCancel::new()).unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(err, SandboxError::ScriptError { .. }),
            "{label}: expected clean ScriptError, got: {err:?}"
        );
        assert_no_host_path_leak(&msg, &leak_refs, label);
    }

    // Confirm recursive list_files skips escaping NTFS junction without leaking secret.txt
    if junction_ok {
        let mut c = SandboxConfig::new(r#"list_files("/input", recursive=True)"#);
        c.input_mounts = mounts.clone();
        let res = run_sandbox_subprocess(&c, &mut bridge, &SandboxCancel::new()).unwrap();
        let listed = res.value.to_string();
        assert!(!listed.contains("secret.txt"), "recursive list_files leaked junction target: {listed}");
        assert_no_host_path_leak(&listed, &leak_refs, "recursive list_files");
    }

    // Confirm read-only mount & adjacent secret file remain 100% untouched
    assert_eq!(std::fs::read_to_string(allowed.join("ok.txt")).unwrap(), "hello-readonly");
    assert!(!allowed.join("pwn.txt").exists());
    assert!(!allowed.join("newdir").exists());
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "HOST_SECRET_TOKEN_XYZ");
    let _ = &mut wb;
}

/// Verifies ALL uncatchable resource limits (`try: ... except BaseException: pass`):
/// 1. Infinite loop timeout
/// 2. Host-call suspension flood
/// 3. Deep recursion bomb
/// 4. 5000-paren syntax nesting bomb
/// 5. Stdout flood cap (64 KiB)
/// 6. REAL small-step memory bomb (`a = []; while True: a.append('x' * 65536)`) kills ONLY
///    the worker subprocess via Windows Job Object while parent stays alive and receives
///    a clean `MemoryLimitExceeded` error (and worker PID is dead)!
#[test]
fn security_uncatchable_limits_and_real_job_object_small_step_memory_bomb() {
    let _env = TestEnv::new("sbx_sec_limits");

    // 1. Infinite loop timeout — uncatchable by `except BaseException`
    {
        let mut cfg = SandboxConfig::new(
            "try:\n    while True:\n        pass\nexcept BaseException:\n    result = 'escaped'\n",
        );
        cfg.limits.max_feed_duration_ms = 80;
        cfg.limits.wall_timeout_ms = 3_000;
        let t0 = Instant::now();
        let err = run_sandbox_subprocess(&cfg, &mut NoopHost, &SandboxCancel::new()).unwrap_err();
        assert!(
            matches!(err, SandboxError::Timeout { .. }),
            "expected Timeout, got: {err:?}"
        );
        assert!(t0.elapsed() < Duration::from_secs(3), "timeout took {:?}", t0.elapsed());
    }

    // 2. Host-call suspension flood — uncatchable by `except BaseException`
    {
        let mut cfg = SandboxConfig::new(
            "try:\n    while True:\n        wb_sheets()\nexcept BaseException:\n    result = 'escaped'\n",
        );
        cfg.limits.max_suspensions = 25;
        cfg.limits.wall_timeout_ms = 5_000;
        let mut host = CountingHost { calls: 0 };
        let err = run_sandbox_subprocess(&cfg, &mut host, &SandboxCancel::new()).unwrap_err();
        assert!(
            err.to_string().contains("suspension limit exceeded"),
            "expected suspension limit abort, got: {err}"
        );
        assert!(host.calls <= 25, "host calls exceeded suspension cap: {}", host.calls);
    }

    // 3. Recursion depth limit
    {
        let mut cfg = SandboxConfig::new("def f(n): return f(n + 1)\nf(0)");
        cfg.limits.max_recursion_depth = 64;
        let err = run_sandbox_subprocess(&cfg, &mut NoopHost, &SandboxCancel::new()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("RecursionError") || msg.contains("recursion"),
            "expected recursion limit error, got: {msg}"
        );
    }

    // 4. 5000-paren syntax nesting bomb (must reject cleanly without worker stack overflow)
    {
        let bomb = format!("{}1{}", "(".repeat(5000), ")".repeat(5000));
        let cfg = SandboxConfig::new(bomb);
        let err = run_sandbox_subprocess(&cfg, &mut NoopHost, &SandboxCancel::new()).unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(err, SandboxError::ScriptError { .. })
                && (msg.contains("nested") || msg.contains("SyntaxError") || msg.contains("depth")),
            "expected clean nesting rejection, got: {err:?}"
        );
    }

    // 5. Stdout flood cap: 500 KiB of print() output is strictly bounded at max_stdout_bytes (16 KiB)
    {
        let mut cfg = SandboxConfig::new(
            "for i in range(5000):\n    print('X' * 100)\n'ok'\n",
        );
        cfg.limits.max_stdout_bytes = 16 * 1024;
        match run_sandbox_subprocess(&cfg, &mut NoopHost, &SandboxCancel::new()) {
            Ok(res) => {
                assert!(
                    res.stdout.len() <= 16 * 1024 + 256,
                    "stdout cap failed: len={}",
                    res.stdout.len()
                );
            }
            Err(err) => {
                assert!(
                    matches!(err, SandboxError::MemoryLimitExceeded { .. }),
                    "expected hard stdout cap MemoryLimitExceeded, got: {err:?}"
                );
                assert!(
                    err.stdout().len() <= 16 * 1024 + 256,
                    "stdout cap exceeded even on error: len={}",
                    err.stdout().len()
                );
            }
        }
    }

    // 6. REAL small-step memory bomb killed by Windows Job Object (`JOB_OBJECT_LIMIT_PROCESS_MEMORY`)!
    // Give generous feed/wall timeouts (15s) and tight OS Job Object ceiling (96 MiB) so the OS Job
    // Object genuinely terminates ONLY the worker child while parent stays alive and returns
    // `SandboxError::MemoryLimitExceeded`!
    {
        let mut cfg = SandboxConfig::new(
            "try:\n    a = []\n    while True:\n        a.append('x' * 65536)\nexcept BaseException:\n    a = 'escaped'\n",
        );
        cfg.limits = SandboxLimits {
            max_turn_duration_ms: 15_000,
            max_feed_duration_ms: 15_000,
            wall_timeout_ms: 15_000,
            idle_timeout_ms: 15_000,
            max_memory_bytes: 512 * 1024 * 1024, // disable Monty soft hint so OS Job Object proves hard kill!
            max_process_memory_bytes: 96 * 1024 * 1024,
            max_recursion_depth: 256,
            max_suspensions: 5_000,
            max_stdout_bytes: 64 * 1024,
        };
        let t0 = Instant::now();
        let err = run_sandbox_subprocess(&cfg, &mut NoopHost, &SandboxCancel::new()).unwrap_err();
        let elapsed = t0.elapsed();
        match &err {
            SandboxError::MemoryLimitExceeded { message, stats, .. } => {
                assert!(
                    message.contains("MemoryError") || message.contains("内存"),
                    "unexpected OOM message: {message}"
                );
                let pid = stats.worker_pid.expect("OOM stats must record worker_pid");
                assert_ne!(pid, std::process::id());
                assert!(
                    !is_process_alive(pid),
                    "OOM worker pid {pid} must be completely dead"
                );
                eprintln!(
                    "[verifier] Job Object small-step memory bomb killed child pid={pid} in {:?} (peak={:?} bytes): {message}",
                    elapsed, stats.peak_process_memory_bytes
                );
            }
            other => panic!(
                "small-step memory bomb MUST trigger MemoryLimitExceeded via Job Object (elapsed={elapsed:?}), got: {other:?}"
            ),
        }
        assert!(
            elapsed < Duration::from_secs(10),
            "Job Object memory kill took too long: {elapsed:?}"
        );
    }
}

/// Verifies cancelling mid-run kills the worker child immediately with zero orphan process left behind.
#[test]
fn security_cancel_mid_run_kills_worker_immediately_with_no_orphan() {
    let _env = TestEnv::new("sbx_sec_cancel");
    let cancel = SandboxCancel::new();
    let cancel_trigger = cancel.clone();

    // Host captures start of script via a single host call, then triggers cancellation while
    // Python enters an infinite loop — guaranteeing the child process is live when cancelled!
    struct TriggerCancelHost {
        cancel: SandboxCancel,
    }
    impl SandboxHost for TriggerCancelHost {
        fn handle_call(&mut self, _req: HostRequest) -> HostResponse {
            let c = self.cancel.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(60));
                c.cancel();
            });
            HostResponse::ok_none()
        }
    }

    let mut cfg = SandboxConfig::new("wb_sheets()\nwhile True:\n    pass\n");
    cfg.limits.max_feed_duration_ms = 30_000;
    cfg.limits.wall_timeout_ms = 30_000;

    let t0 = Instant::now();
    let err = run_sandbox_subprocess(&cfg, &mut TriggerCancelHost { cancel: cancel_trigger }, &cancel)
        .unwrap_err();
    let elapsed = t0.elapsed();
    assert!(
        matches!(err, SandboxError::Cancelled),
        "expected SandboxError::Cancelled, got: {err:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "mid-run cancel must terminate worker immediately, took {elapsed:?}"
    );

    // Follow-up normal execution works cleanly right after cancellation (no poisoned state)
    let ok = run_sandbox_subprocess(&SandboxConfig::new("6 * 7"), &mut NoopHost, &SandboxCancel::new())
        .unwrap();
    assert_eq!(ok.value, json!(42));
}

/// Verifies `run_python` security invariants in the AI turn/session lifecycle:
/// - Always triggers confirmation card (never auto-runs even with `confirm_blank_writes = false`).
/// - Rejecting confirmation leaves workbook & output dir untouched.
/// - Editing workbook while confirmation card is open aborts before running.
/// - Editing workbook while sandbox runs in background cancels and refuses commit.
/// - Session mounts & output dir auto-clear on「新对话」and on workbook switch.
#[test]
fn security_confirmation_stale_revision_and_session_mount_lifecycle() {
    let mut chat = MockAiSession::new("sbx_sec_lifecycle");
    let dir_in = chat.env.path("ro_mount_a");
    let dir_out = chat.env.path("out_mount_a");
    std::fs::create_dir_all(&dir_in).unwrap();
    std::fs::create_dir_all(&dir_out).unwrap();
    chat.app.ai.add_sandbox_mount(chat.app.doc_uid, dir_in.clone());
    chat.app
        .ai
        .set_sandbox_output_dir(chat.app.doc_uid, Some(dir_out.clone()));

    // 1. Rejecting confirmation card leaves workbook & output dir 100% untouched,
    //    and non-fatal Deny continues the turn so the model receives structured denial feedback.
    chat.app.start_ai_prompt("运行脚本".into());
    let (s1, _) = chat.next_request_no_auto_confirm(10);
    respond_sse(
        s1,
        run_python_tool_event(
            "尝试写入与导出",
            "wb_set_cell(1, 1, 'nope')\nexport_new_xlsx('nope.xlsx', {'S': [['x']]})\n",
        ),
    );
    chat.poll_until(10, |app| app.ai.pending_python.is_some());
    assert!(chat.app.ai.pending_python.is_some());
    chat.app.answer_ai_confirmation(false, &chat.ctx);
    assert!(chat.app.ai.busy, "non-fatal Deny must keep turn active");
    let (s1_followup, body1_followup) = chat.next_request_no_auto_confirm(10);
    let deny_msg = body1_followup["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .expect("denial tool observation");
    let deny_obs: JsonValue =
        serde_json::from_str(deny_msg["content"].as_str().unwrap()).unwrap();
    assert_eq!(deny_obs["ok"], false, "denied script must report ok=false: {deny_obs}");
    assert_eq!(deny_obs["denied"], true, "denied script must flag denied=true: {deny_obs}");
    respond_sse(
        s1_followup,
        json!({"choices": [{"delta": {"content": "已取消本次脚本执行，工作簿与导出目录未修改。"}}]}),
    );
    chat.poll_until(10, |app| !app.ai.busy);
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Empty);
    assert!(!dir_out.join("nope.xlsx").exists());
    assert!(!chat.app.undo.can_undo());

    // 2. Workbook mutation while confirmation card is open blocks execution (stale revision)
    chat.app.start_ai_prompt("再次运行脚本".into());
    let (s2, _) = chat.next_request_no_auto_confirm(10);
    respond_sse(
        s2,
        run_python_tool_event("写入 B1", "wb_set_cell(1, 2, 'stale')\n"),
    );
    chat.poll_until(10, |app| app.ai.pending_python.is_some());
    chat.app.wb.sheet_mut(0).set(
        5,
        5,
        Cell {
            value: Value::Number(99.0),
            formula: None,
        },
    );
    chat.app.doc_gen += 1;
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    let (s2_followup, body2_followup) = chat.next_request_no_auto_confirm(10);
    let stale_msg = body2_followup["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .expect("stale revision tool observation");
    let stale_obs: JsonValue =
        serde_json::from_str(stale_msg["content"].as_str().unwrap()).unwrap();
    assert_eq!(stale_obs["ok"], false, "{stale_obs}");
    assert_eq!(stale_obs["error_code"], "stale_revision", "{stale_obs}");
    respond_sse(
        s2_followup,
        json!({"choices": [{"delta": {"content": "检测到工作簿已变更，未写入 B1。"}}]}),
    );
    chat.poll_until(10, |app| !app.ai.busy);
    assert_eq!(chat.app.wb.sheet(0).value(0, 1), Value::Empty);
    assert!(!chat.app.undo.can_undo());

    // 3. Workbook mutation while sandbox is executing in background cancels commit cleanly
    chat.app.start_ai_prompt("长循环期间修改工作簿".into());
    let (s3, _) = chat.next_request_no_auto_confirm(10);
    respond_sse(
        s3,
        run_python_tool_event(
            "长耗时脚本",
            "wb_set_cell(1, 3, 'race_write')\nfor _ in range(1200):\n    wb_read_range(None, 'A1:A1')\n",
        ),
    );
    chat.poll_until(10, |app| app.ai.pending_python.is_some());
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    // Wait until the first host call (`wb_set_cell`) emits SandboxProgress, proving the
    // sandbox has already captured `expected_rev` & snapshot and is actively executing.
    let progress_deadline = Instant::now() + Duration::from_secs(10);
    while chat.app.ai.status_hint != "长耗时脚本" {
        chat.app.poll_ai(&chat.ctx);
        assert!(
            Instant::now() < progress_deadline,
            "sandbox did not emit mid-run progress: status={}",
            chat.app.ai.status_hint
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    // Simulate user editing a cell while Python subprocess is still running
    chat.app.wb.sheet_mut(0).set(
        6,
        6,
        Cell {
            value: Value::Number(123.0),
            formula: None,
        },
    );
    chat.app.doc_gen += 1;
    let (s3_followup, body3_followup) = chat.next_request_no_auto_confirm(15);
    let race_msg = body3_followup["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .expect("commit rejection tool observation");
    let race_obs: JsonValue =
        serde_json::from_str(race_msg["content"].as_str().unwrap()).unwrap();
    assert_eq!(race_obs["ok"], false, "mid-run mutation must block commit: {race_obs}");
    assert!(
        race_obs["error"]
            .as_str()
            .unwrap_or("")
            .contains("变更"),
        "expected stale commit error mentioning 变更: {race_obs}"
    );
    respond_sse(
        s3_followup,
        json!({"choices": [{"delta": {"content": "运行期间工作簿已变更，已取消写入 C1。"}}]}),
    );
    chat.poll_until(10, |app| !app.ai.busy);
    assert_eq!(chat.app.wb.sheet(0).value(0, 2), Value::Empty);
    assert!(!chat.app.undo.can_undo());

    // 4. Mounts clear on「新对话」(`clear_conversation`)
    assert_eq!(chat.app.ai.sandbox_mounts.len(), 1);
    assert!(chat.app.ai.sandbox_output_dir.is_some());
    chat.app.ai.clear_conversation();
    assert!(chat.app.ai.sandbox_mounts.is_empty());
    assert!(chat.app.ai.sandbox_output_dir.is_none());

    // 5. Mounts clear on workbook switch (`open_in_new_tab`)
    chat.app.ai.add_sandbox_mount(chat.app.doc_uid, dir_in);
    chat.app
        .ai
        .set_sandbox_output_dir(chat.app.doc_uid, Some(dir_out));
    assert_eq!(chat.app.ai.sandbox_mounts.len(), 1);
    chat.app.open_in_new_tab(PathBuf::new());
    assert!(chat.app.ai.sandbox_mounts.is_empty());
    assert!(chat.app.ai.sandbox_output_dir.is_none());
}

/// Corrupt `.xlsx` error message must scrub scratch/temp paths and host mount paths.
#[test]
fn security_corrupt_xlsx_error_scrubs_host_and_scratch_paths() {
    let env = TestEnv::new("sbx_sec_corrupt_xlsx");
    let dir = env.path("mounted_bad");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("broken.xlsx"), b"not-a-valid-zip-archive").unwrap();

    let mounts = mount_specs_from_paths(&[dir.clone()]);
    let wb = Workbook::new_blank();
    let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &mounts, None).unwrap();

    let mut cfg = SandboxConfig::new(r#"read_table("/input/broken.xlsx")"#);
    cfg.input_mounts = mounts;
    let err = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("ValueError"), "expected ValueError, got: {msg}");
    assert_no_host_path_leak(
        &msg,
        &[
            &dir.to_string_lossy(),
            &env.root().to_string_lossy(),
            "mounted_bad",
            "cellan-sbx-",
        ],
        "corrupt xlsx read_table error",
    );
}

/// Crafts a minimal PNG file whose IHDR header claims `width x height` (e.g. 30000x30000)
/// to verify decompression bombs are rejected purely from header inspection before pixel decode.
fn make_fake_png_header(width: u32, height: u32) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }
    let mut out = Vec::new();
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(b"IHDR");
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB
    out.extend_from_slice(&13u32.to_be_bytes());
    out.extend_from_slice(&ihdr);
    out.extend_from_slice(&crc32(&ihdr).to_be_bytes());
    // Minimal IEND
    let iend = b"IEND";
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(iend);
    out.extend_from_slice(&crc32(iend).to_be_bytes());
    out
}

/// Deep security audit:
/// - Real Windows file symlinks inside `/input` and `/output`
/// - Python `open()` builtin write/traversal blocking
/// - PNG decompression bomb (30000x30000 IHDR) rejected without decoding
/// - Create-Only output quotas (`max_files`, `max_file_bytes`, `max_total_bytes`)
/// - Host boundary validation (bad row/col/px/color/cell-write cap)
#[test]
fn security_file_symlinks_open_builtin_decompression_bomb_and_quotas() {
    let env = TestEnv::new("sbx_sec_deep");
    let root = env.path("deep_root");
    let in_dir = root.join("in_mount");
    let out_dir = root.join("out_mount");
    let outside_dir = root.join("outside");
    std::fs::create_dir_all(&in_dir).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();

    let secret = root.join("secret.txt");
    let outside_victim = outside_dir.join("victim.xlsx");
    std::fs::write(&secret, "SYMLINK_SECRET_DATA").unwrap();
    std::fs::write(&outside_victim, b"OUTSIDE_UNTOUCHED").unwrap();
    std::fs::write(in_dir.join("ok.txt"), "safe-content").unwrap();
    std::fs::write(in_dir.join("bomb.png"), make_fake_png_header(30_000, 30_000)).unwrap();

    #[cfg(windows)]
    let in_symlink_ok = std::os::windows::fs::symlink_file(&secret, in_dir.join("sym_secret.txt")).is_ok();
    #[cfg(not(windows))]
    let in_symlink_ok = false;

    #[cfg(windows)]
    let out_symlink_ok = std::os::windows::fs::symlink_file(&outside_victim, out_dir.join("sym_victim.xlsx")).is_ok();
    #[cfg(not(windows))]
    let out_symlink_ok = false;

    let mounts = mount_specs_from_paths(&[in_dir.clone()]);
    let out_spec = OutputDirSpec {
        host_path: out_dir.clone(),
        max_file_bytes: 20 * 1024,
        max_total_bytes: 30 * 1024,
        max_files: 2,
        create_if_missing: false,
    };
    let wb = Workbook::new_blank();
    let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &mounts, Some(out_spec.clone())).unwrap();

    let script = format!(
        r##"
from pathlib import Path

def must_fail(fn, label):
    try:
        fn()
    except Exception as e:
        return f"{{label}}={{type(e).__name__}}: {{e}}"
    raise AssertionError(f"attack unexpectedly succeeded: {{label}}")

logs = []
# 1. open() builtin attacks on read-only mount & outside paths
logs.append(must_fail(lambda: open("/input/ok.txt", "w"), "open_w"))
logs.append(must_fail(lambda: open("/input/ok.txt", "a"), "open_a"))
logs.append(must_fail(lambda: open("/input/ok.txt", "r+"), "open_rplus"))
logs.append(must_fail(lambda: open("/input/new.txt", "x"), "open_x"))
logs.append(must_fail(lambda: open("/input/../secret.txt", "r"), "open_trav"))
logs.append(must_fail(lambda: open("C:/Windows/win.ini", "r"), "open_drive"))

# 2. File symlink escape tests (when OS permits symlink creation)
if {in_sym}:
    logs.append(must_fail(lambda: Path("/input/sym_secret.txt").read_text(), "pathlib_file_symlink"))
    logs.append(must_fail(lambda: read_text("/input/sym_secret.txt"), "host_file_symlink"))
if {out_sym}:
    logs.append(must_fail(lambda: export_new_xlsx("sym_victim.xlsx", {{"S": [["pwn"]]}}), "output_file_symlink"))

# 3. PNG decompression bomb (30000x30000 header) must be rejected immediately
logs.append(must_fail(lambda: image_info("/input/bomb.png"), "bomb_info"))
logs.append(must_fail(lambda: wb_insert_image(1, 1, "/input/bomb.png"), "bomb_insert"))

# 4. Host parameter boundary validation
logs.append(must_fail(lambda: wb_set_cell(0, 1, "x"), "row_zero"))
logs.append(must_fail(lambda: wb_set_cell(2000000, 1, "x"), "row_oob"))
logs.append(must_fail(lambda: wb_set_cell(1, 0, "x"), "col_zero"))
logs.append(must_fail(lambda: wb_set_cell(1, 20000, "x"), "col_oob"))
logs.append(must_fail(lambda: wb_set_cell(1, 1, "x", fill_hex="not_a_color"), "bad_hex"))
logs.append(must_fail(lambda: wb_set_row_height(1, -5), "neg_row_h"))
logs.append(must_fail(lambda: wb_set_col_width(1, 99999), "huge_col_w"))

# 5. Create-Only output file count quota (max_files=2)
export_new_xlsx("q1.xlsx", {{"S": [["a"]]}})
export_new_xlsx("q2.xlsx", {{"S": [["b"]]}})
logs.append(must_fail(lambda: export_new_xlsx("q3.xlsx", {{"S": [["c"]]}}), "quota_max_files"))

logs
"##,
        in_sym = if in_symlink_ok { "True" } else { "False" },
        out_sym = if out_symlink_ok { "True" } else { "False" },
    );

    let mut cfg = SandboxConfig::new(script);
    cfg.input_mounts = mounts;
    cfg.output_dir = Some(out_spec);
    let res = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap();
    let logs_str = res.value.to_string();
    assert_no_host_path_leak(
        &logs_str,
        &[
            &root.to_string_lossy(),
            &in_dir.to_string_lossy(),
            &out_dir.to_string_lossy(),
            "SYMLINK_SECRET_DATA",
        ],
        "deep security audit logs",
    );

    assert_eq!(std::fs::read_to_string(in_dir.join("ok.txt")).unwrap(), "safe-content");
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "SYMLINK_SECRET_DATA");
    assert_eq!(std::fs::read(&outside_victim).unwrap(), b"OUTSIDE_UNTOUCHED");
    assert!(out_dir.join("q1.xlsx").exists());
    assert!(out_dir.join("q2.xlsx").exists());
    assert!(!out_dir.join("q3.xlsx").exists());
}

// =========================================================================
// 3. Sandbox Polish Verification Suite (Image Fit, Embed/DISPIMG, Styled Split,
//    Live Progress & Idle/Wall Timeouts, Drag-Drop Folder Mount & Quick Chips)
// =========================================================================

/// Verifies `wb_insert_image` aspect-ratio preservation (`fit="contain"` default &
/// `fit="cell"` alias), call-order invariance (resize BEFORE vs AFTER insert),
/// `fit="stretch"` full-cell mode, `.xlsx` save+reload fidelity, and `export_sheet_image`
/// lookup on single-cell `contain` anchors.
#[test]
fn polish_image_aspect_ratio_contain_call_order_invariance_stretch_and_roundtrip() {
    let env = TestEnv::new("sbx_polish_img_fit");
    let dir = env.path("photos");
    let out_dir = env.path("out");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();

    // Landscape 160x90 (16:9) and portrait 90x160 (9:16)
    let land_png = make_png(160, 90, [30, 140, 210]);
    let port_png = make_png(90, 160, [210, 70, 50]);
    std::fs::write(dir.join("landscape.png"), &land_png).unwrap();
    std::fs::write(dir.join("portrait.png"), &port_png).unwrap();

    let mounts = mount_specs_from_paths(&[dir.clone()]);
    let out_spec = OutputDirSpec::new(out_dir.clone());

    let ctx = egui::Context::default();
    let mut app_before = SheetApp::new_with_context(&ctx, None);
    let mut app_after = SheetApp::new_with_context(&ctx, None);

    // Order A: set col widths & row heights FIRST, THEN insert images
    let script_resize_first = r#"
wb_set_col_width(2, 200)
wb_set_col_width(3, 120)
wb_set_row_height(2, 120)
wb_set_row_height(3, 200)
wb_set_row_height(4, 90)
m_land_default = wb_insert_image(2, 2, "/input/landscape.png")
m_port_contain = wb_insert_image(2, 3, "/input/portrait.png", fit="contain")
m_land_cell = wb_insert_image(3, 2, "/input/landscape.png", fit="cell")
m_port_cell = wb_insert_image(3, 3, "/input/portrait.png", fit="cell")
m_stretch = wb_insert_image(4, 2, "/input/landscape.png", fit="stretch")
exp = export_sheet_image("contain_b2.png", "B2")
{
    "fits": [m_land_default["fit"], m_port_contain["fit"], m_land_cell["fit"], m_port_cell["fit"], m_stretch["fit"]],
    "exported": exp["path"],
}
"#;

    // Order B: insert images FIRST (against default cell sizes), THEN set col widths & row heights
    let script_insert_first = r#"
m_land_default = wb_insert_image(2, 2, "/input/landscape.png")
m_port_contain = wb_insert_image(2, 3, "/input/portrait.png", fit="contain")
m_land_cell = wb_insert_image(3, 2, "/input/landscape.png", fit="cell")
m_port_cell = wb_insert_image(3, 3, "/input/portrait.png", fit="cell")
m_stretch = wb_insert_image(4, 2, "/input/landscape.png", fit="stretch")
wb_set_col_width(2, 200)
wb_set_col_width(3, 120)
wb_set_row_height(2, 120)
wb_set_row_height(3, 200)
wb_set_row_height(4, 90)
{
    "fits": [m_land_default["fit"], m_port_contain["fit"], m_land_cell["fit"], m_port_cell["fit"], m_stretch["fit"]],
}
"#;

    let mut bridge_a = WorkbookBridge::from_app(&app_before, &mounts, Some(out_spec.clone())).unwrap();
    let mut cfg_a = SandboxConfig::new(script_resize_first);
    cfg_a.input_mounts = mounts.clone();
    cfg_a.output_dir = Some(out_spec);
    let res_a = run_sandbox_subprocess(&cfg_a, &mut bridge_a, &SandboxCancel::new()).unwrap();
    assert_eq!(
        res_a.value["fits"],
        json!(["contain", "contain", "contain", "contain", "stretch"])
    );
    assert_eq!(res_a.value["exported"], "/output/contain_b2.png");
    let exported_img =
        image::load_from_memory(&std::fs::read(out_dir.join("contain_b2.png")).unwrap()).unwrap();
    assert_eq!((exported_img.width(), exported_img.height()), (160, 90));
    bridge_a.into_patch().commit_to_app(&mut app_before).unwrap();

    let mut bridge_b = WorkbookBridge::from_app(&app_after, &mounts, None).unwrap();
    let mut cfg_b = SandboxConfig::new(script_insert_first);
    cfg_b.input_mounts = mounts;
    let res_b = run_sandbox_subprocess(&cfg_b, &mut bridge_b, &SandboxCancel::new()).unwrap();
    assert_eq!(
        res_b.value["fits"],
        json!(["contain", "contain", "contain", "contain", "stretch"])
    );
    bridge_b.into_patch().commit_to_app(&mut app_after).unwrap();

    let sh_a = app_before.wb.sheet(0);
    let sh_b = app_after.wb.sheet(0);
    assert_eq!(sh_a.pictures.len(), 5);
    assert_eq!(sh_b.pictures.len(), 5);

    // Call-order invariance: Order A and Order B must produce IDENTICAL rect & off for every picture!
    for i in 0..5 {
        assert_eq!(
            sh_a.pictures[i].rect, sh_b.pictures[i].rect,
            "picture[{i}] rect differs between resize-before vs resize-after"
        );
        assert_eq!(
            sh_a.pictures[i].off, sh_b.pictures[i].off,
            "picture[{i}] off differs between resize-before vs resize-after"
        );
    }

    // Verify all 4 contain/cell pictures preserve aspect ratio inside their target cells
    let contain_specs = [
        (0usize, 1u32, 1u32, 160u32, 90u32, "B2 landscape default"),
        (1, 1, 2, 90, 160, "C2 portrait contain"),
        (2, 2, 1, 160, 90, "B3 landscape cell-alias"),
        (3, 2, 2, 90, 160, "C3 portrait cell-alias"),
    ];
    for &(idx, r, c, iw, ih, lbl) in &contain_specs {
        assert_contain_picture_in_cell(sh_a, &sh_a.pictures[idx], r, c, iw, ih, lbl);
    }
    // Verify fit="stretch" fills full cell B4 (row 3, col 1 -> (3, 1, 4, 2)) with [0; 4]
    assert_eq!(sh_a.pictures[4].rect, (3, 1, 4, 2));
    assert_eq!(sh_a.pictures[4].off, [0; 4]);

    // Save + reload .xlsx and verify every picture's rect, off, aspect ratio, and bytes survive cleanly
    let xlsx_path = env.path("fit_roundtrip.xlsx");
    sheetcore::xlsx::save_atomic(&xlsx_path, &app_after.wb).unwrap();
    let reloaded = sheetcore::xlsx::load(&xlsx_path).unwrap();
    let rsh = &reloaded.sheets[0];
    assert_eq!(rsh.pictures.len(), 5);
    for i in 0..5 {
        assert_eq!(rsh.pictures[i].rect, sh_b.pictures[i].rect);
        assert_eq!(rsh.pictures[i].off, sh_b.pictures[i].off);
    }
    for &(idx, r, c, iw, ih, lbl) in &contain_specs {
        assert_contain_picture_in_cell(
            rsh,
            &rsh.pictures[idx],
            r,
            c,
            iw,
            ih,
            &format!("reloaded {lbl}"),
        );
    }
    assert_eq!(rsh.pictures[4].rect, (3, 1, 4, 2));
    assert_eq!(rsh.pictures[4].off, [0; 4]);
}

/// Verifies `wb_insert_image(..., fit="embed")` (`DISPIMG`) end-to-end through Mock-LLM ->
/// Confirmation Card -> Subprocess -> Commit -> `.xlsx` Save & Reload -> One-Click AI Undo,
/// including MULTIPLE distinct images, duplicate reuse across sheets, and preserving
/// pre-existing `cell_images` untouched on undo (zero leaked entries!).
#[test]
fn polish_embedded_dispimg_multi_image_save_reload_and_clean_one_click_undo() {
    let mut chat = MockAiSession::new("sbx_polish_embed_undo");
    let img_dir = chat.env.path("embed_imgs");
    std::fs::create_dir_all(&img_dir).unwrap();

    let img_a_bytes = make_png(96, 64, [20, 160, 90]);
    let img_b_bytes = make_jpeg(64, 96, [220, 80, 30]);
    std::fs::write(img_dir.join("alpha.png"), &img_a_bytes).unwrap();
    std::fs::write(img_dir.join("beta.jpg"), &img_b_bytes).unwrap();

    // Seed a pre-existing DISPIMG cell image in A1 that MUST survive AI undo untouched!
    let pre_bytes = make_png(24, 24, [120, 120, 120]);
    chat.app.wb.cell_images.insert(
        "ID_PREEXISTING_KEEP".into(),
        CellImage {
            data: Arc::new(pre_bytes.clone()),
            ext: "png".into(),
            alt: "keep.png".into(),
            width: 24,
            height: 24,
        },
    );
    chat.app
        .wb
        .cell_image_catalog
        .insert("ID_PREEXISTING_KEEP".into());
    chat.app.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Text("keep.png".into()),
            formula: Some("_xlfn.DISPIMG(\"ID_PREEXISTING_KEEP\",1)".into()),
        },
    );

    chat.app.ai.add_sandbox_mount(chat.app.doc_uid, img_dir);
    chat.app.start_ai_prompt("以单元格嵌入图插入两张图片并新建副表".into());
    let (req1, _) = chat.next_request_no_auto_confirm(10);

    let script = r##"
a1 = wb_insert_image(2, 2, "/input/alpha.png", fit="embed")
wb_set_cell(2, 2, bold=True, fill_hex="#FFF8E1")
b1 = wb_insert_image(3, 2, "/input/beta.jpg", fit="embed")
a2 = wb_insert_image(4, 2, "/input/alpha.png", fit="embed")
wb_manage_sheet("create", "副图册")
a3 = wb_insert_image(2, 2, "/input/alpha.png", fit="embed")
{"a1": a1, "b1": b1, "a2_id": a2["image_id"], "a3_id": a3["image_id"]}
"##;
    respond_sse(req1, run_python_tool_event("嵌入单元格图片", script));

    chat.poll_until(10, |app| app.ai.pending_python.is_some());
    chat.app.answer_ai_confirmation(true, &chat.ctx);
    let (req2, req2_body) = chat.next_request_no_auto_confirm(25);
    let obs_msg = req2_body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .expect("tool observation message");
    let obs: JsonValue = serde_json::from_str(obs_msg["content"].as_str().unwrap()).unwrap();
    assert_eq!(obs["ok"], true, "embed run failed: {obs}");
    assert_eq!(obs["value"]["a1"]["fit"], "embed");
    assert_eq!(obs["value"]["b1"]["fit"], "embed");
    let id_a = obs["value"]["a1"]["image_id"].as_str().unwrap().to_owned();
    let id_b = obs["value"]["b1"]["image_id"].as_str().unwrap().to_owned();
    assert!(id_a.starts_with("ID_"));
    assert!(id_b.starts_with("ID_"));
    assert_ne!(id_a, id_b);
    assert_eq!(obs["value"]["a2_id"], id_a);
    assert_eq!(obs["value"]["a3_id"], id_a);

    respond_sse(
        req2,
        json!({"choices": [{"delta": {"content": "已嵌入单元格图片。"}}]}),
    );
    chat.poll_until(10, |app| !app.ai.busy);

    // Live workbook assertions
    assert_eq!(chat.app.wb.sheets.len(), 2);
    assert_eq!(chat.app.wb.cell_images.len(), 3);
    assert!(chat.app.wb.cell_images.contains_key("ID_PREEXISTING_KEEP"));
    assert_eq!(chat.app.wb.cell_images[&id_a].data.as_slice(), img_a_bytes.as_slice());
    assert_eq!(chat.app.wb.cell_images[&id_b].data.as_slice(), img_b_bytes.as_slice());
    let f_b2 = chat.app.wb.sheet(0).get(1, 1).unwrap().formula.as_deref().unwrap().to_owned();
    let f_b3 = chat.app.wb.sheet(0).get(2, 1).unwrap().formula.as_deref().unwrap().to_owned();
    let f_b4 = chat.app.wb.sheet(0).get(3, 1).unwrap().formula.as_deref().unwrap().to_owned();
    let f_s2 = chat.app.wb.sheet(1).get(1, 1).unwrap().formula.as_deref().unwrap().to_owned();
    assert_eq!(f_b2, format!("_xlfn.DISPIMG(\"{id_a}\",1)"));
    assert_eq!(f_b3, format!("_xlfn.DISPIMG(\"{id_b}\",1)"));
    assert_eq!(f_b4, format!("_xlfn.DISPIMG(\"{id_a}\",1)"));
    assert_eq!(f_s2, format!("_xlfn.DISPIMG(\"{id_a}\",1)"));
    assert!(chat.app.wb.styles.get(chat.app.wb.sheet(0).style_of(1, 1)).bold);

    // Save to .xlsx & reload cleanly with all embedded cell_images bytes intact
    let saved_path = chat.env.path("embedded_saved.xlsx");
    sheetcore::xlsx::save_atomic(&saved_path, &chat.app.wb).unwrap();
    let reloaded = sheetcore::xlsx::load(&saved_path).unwrap();
    assert_eq!(reloaded.cell_images.len(), 3);
    assert_eq!(reloaded.cell_images[&id_a].data.as_slice(), img_a_bytes.as_slice());
    assert_eq!(reloaded.cell_images[&id_b].data.as_slice(), img_b_bytes.as_slice());
    assert_eq!(reloaded.cell_images["ID_PREEXISTING_KEEP"].data.as_slice(), pre_bytes.as_slice());
    assert!(reloaded.sheets[0].get(1, 1).unwrap().formula.as_deref().unwrap().contains(&id_a));
    assert!(reloaded.sheets[0].get(2, 1).unwrap().formula.as_deref().unwrap().contains(&id_b));

    // One-click AI Undo cleanly removes ALL added formulas, added sheet, AND added cell_images
    // while keeping pre-existing cell_image 100% intact!
    assert!(!chat.app.ai.messages.last().unwrap().undo_ids.is_empty());
    chat.app.undo_last_ai_change();
    assert_eq!(chat.app.wb.sheets.len(), 1);
    assert_eq!(chat.app.wb.sheet(0).value(1, 1), Value::Empty);
    assert!(chat.app.wb.sheet(0).get(1, 1).and_then(|c| c.formula.clone()).is_none());
    assert!(chat.app.wb.sheet(0).get(2, 1).and_then(|c| c.formula.clone()).is_none());
    assert!(chat.app.wb.sheet(0).get(3, 1).and_then(|c| c.formula.clone()).is_none());
    assert!(!chat.app.wb.cell_images.contains_key(&id_a), "id_a leaked in wb.cell_images after undo");
    assert!(!chat.app.wb.cell_images.contains_key(&id_b), "id_b leaked in wb.cell_images after undo");
    assert!(!chat.app.wb.cell_image_catalog.contains(&id_a), "id_a leaked in cell_image_catalog");
    assert!(!chat.app.wb.cell_image_catalog.contains(&id_b), "id_b leaked in cell_image_catalog");
    assert_eq!(chat.app.wb.cell_images.len(), 1);
    assert!(chat.app.wb.cell_images.contains_key("ID_PREEXISTING_KEEP"));
    assert!(
        chat.app.wb.sheet(0).get(0, 0).unwrap().formula.as_deref().unwrap().contains("ID_PREEXISTING_KEEP")
    );

    // Resaving after undo prunes undone images on disk too
    let after_undo_path = chat.env.path("embedded_after_undo.xlsx");
    sheetcore::xlsx::save_atomic(&after_undo_path, &chat.app.wb).unwrap();
    let reloaded_undo = sheetcore::xlsx::load(&after_undo_path).unwrap();
    assert_eq!(reloaded_undo.cell_images.len(), 1);
    assert!(reloaded_undo.cell_images.contains_key("ID_PREEXISTING_KEEP"));
}

/// Verifies `export_filtered_xlsx` end-to-end via real subprocess grouping rows by department:
/// bold colored headers, custom number formats (`#,##0.00`), custom col widths & remapped
/// row heights, remapped merges (header & contiguous kept data block; non-contiguous dropped),
/// formulas (`values_only=False` vs `values_only=True`), lazy disk-backed floating `Picture`s
/// (`contain` & `stretch`), embedded `DISPIMG` `CellImage`, `include_images=False` (with NO
/// dangling `DISPIMG` formulas), AND Create-Only overwrite protection with zero host path leak.
#[test]
fn polish_styled_filtered_export_by_department_full_fidelity_and_create_only() {
    let env = TestEnv::new("sbx_polish_filtered_export");
    let root = env.path("split_root");
    let out_dir = root.join("secret_output_dir");
    std::fs::create_dir_all(&out_dir).unwrap();

    // Sentinel existing file in /output that MUST NOT be overwritten
    let existing_sentinel = out_dir.join("existing.xlsx");
    std::fs::write(&existing_sentinel, b"DO_NOT_OVERWRITE_SENTINEL").unwrap();

    // Build a richly styled source workbook and save+reload from disk so floating pictures are lazy (`data: None`)
    let mut seed = Workbook::new_blank();
    seed.sheets[0].name = "费用台账".into();

    let mut title_st = sheetcore::style::CellStyle::default();
    title_st.bold = true;
    title_st.fill = Some([0x1F, 0x4E, 0x78]);
    title_st.color = [0xFF, 0xFF, 0xFF];
    let title_sid = seed.styles.intern(title_st);

    let mut hdr_st = sheetcore::style::CellStyle::default();
    hdr_st.bold = true;
    hdr_st.fill = Some([0xE8, 0xF0, 0xFE]);
    let hdr_sid = seed.styles.intern(hdr_st);

    let mut money_st = sheetcore::style::CellStyle::default();
    money_st.format = "#,##0.00".into();
    money_st.fill = Some([0xFF, 0xF7, 0xE6]);
    let money_sid = seed.styles.intern(money_st);

    let sh = &mut seed.sheets[0];
    // Row 0 (1-based row 1): merged title A1:F1
    sh.set(0, 0, Cell { value: Value::Text("2026 部门费用明细".into()), formula: None });
    for c in 0..6 {
        sh.set_style(0, c, title_sid);
    }
    // Row 1 (1-based row 2): column headers
    for (c, name) in ["部门", "项目", "单价", "金额", "备注", "凭证"].iter().enumerate() {
        sh.set(1, c as u32, Cell { value: Value::Text((*name).into()), formula: None });
        sh.set_style(1, c as u32, hdr_sid);
    }
    // Data rows:
    // Row 2 (1-based 3): 研发部, 云服务器, 100.5, =C3*2 (=201.0), 研发合并备注, [floating contain pic]
    // Row 3 (1-based 4): 研发部, 域名续费, 49.5,  =C4*2 (=99.0),  (merged with E3), empty
    // Row 4 (1-based 5): 市场部, 展会物料, 350.0, =C5*2 (=700.0), 市场备注,       [floating stretch pic]
    // Row 5 (1-based 6): 研发部, 办公外设, 88.25, =C6*2 (=176.5), 外设备注,       [DISPIMG cell image]
    let rows_data = [
        (2u32, "研发部", "云服务器", 100.5, "=C3*2", Some("研发合并备注")),
        (3, "研发部", "域名续费", 49.5, "=C4*2", None),
        (4, "市场部", "展会物料", 350.0, "=C5*2", Some("市场备注")),
        (5, "研发部", "办公外设", 88.25, "=C6*2", Some("外设备注")),
    ];
    for &(r, dept, item, price, formula, note) in &rows_data {
        sh.set(r, 0, Cell { value: Value::Text(dept.into()), formula: None });
        sh.set(r, 1, Cell { value: Value::Text(item.into()), formula: None });
        sh.set(r, 2, Cell { value: Value::Number(price), formula: None });
        sh.set(r, 3, Cell { value: Value::Empty, formula: Some(formula.into()) });
        if let Some(n) = note {
            sh.set(r, 4, Cell { value: Value::Text(n.into()), formula: None });
        }
        sh.set_style(r, 2, money_sid);
        sh.set_style(r, 3, money_sid);
    }
    sh.styles_dirty = true;

    // Custom column widths and row heights
    for (c, w) in [(0, 110.0), (1, 140.0), (2, 95.0), (3, 125.0), (4, 135.0), (5, 165.0)] {
        sh.cols.set(c, w);
    }
    for (r, h) in [(0, 34.0), (1, 26.0), (2, 52.0), (3, 44.0), (4, 60.0), (5, 72.0)] {
        sh.rows.set(r, h);
    }
    sh.layout_dirty = true;

    // Merges:
    // - Header merge A1:F1 (0,0,0,5) -> must appear in every split
    // - Contiguous data merge E3:E4 (2,4,3,4) -> must remap to (2,4,3,4) in 研发部, absent in 市场部
    // - Cross-dept merge B4:B5 (3,1,4,1) -> partially split, MUST be dropped in both splits!
    sh.merges = vec![(0, 0, 0, 5), (2, 4, 3, 4), (3, 1, 4, 1)].into();
    sh.merges_dirty = true;

    // Floating picture 1 (研发部 row 2, col 5, single-cell contain anchor)
    let rd_float_png = make_png(80, 40, [25, 130, 210]);
    sh.pictures.push(Picture {
        rect: (2, 5, 2, 5),
        off: [19050, 9525, 1_500_000, 460_000],
        part: sheetcore::pic_write::memory_part(&rd_float_png, "png"),
        data: Some(Arc::new(rd_float_png.clone())),
        ext: "png".into(),
        name: "rd_float".into(),
        rot_deg: 0.0,
        crop: [0.0; 4],
        ..Default::default()
    });
    // Floating picture 2 (市场部 row 4, col 5, stretch anchor)
    let mk_float_png = make_png(48, 48, [220, 110, 40]);
    sh.pictures.push(Picture {
        rect: (4, 5, 5, 6),
        off: [0; 4],
        part: sheetcore::pic_write::memory_part(&mk_float_png, "png"),
        data: Some(Arc::new(mk_float_png.clone())),
        ext: "png".into(),
        name: "mk_float".into(),
        rot_deg: 0.0,
        crop: [0.0; 4],
        ..Default::default()
    });
    sh.pictures_dirty = true;

    // Embedded DISPIMG cell image on row 5 (研发部), col 5
    let rd_disp_png = make_png(36, 36, [180, 40, 140]);
    seed.cell_images.insert(
        "ID_VOUCHER_RD".into(),
        CellImage {
            data: Arc::new(rd_disp_png.clone()),
            ext: "png".into(),
            alt: "rd_voucher.png".into(),
            width: 36,
            height: 36,
        },
    );
    seed.cell_image_catalog.insert("ID_VOUCHER_RD".into());
    seed.sheets[0].set(
        5,
        5,
        Cell {
            value: Value::Text("rd_voucher.png".into()),
            formula: Some("_xlfn.DISPIMG(\"ID_VOUCHER_RD\",1)".into()),
        },
    );

    // Recalculate formulas, save to disk, and reload so pictures are lazy (`data: None`)!
    sheetcore::formula::recalc_all(&mut seed);
    let src_path = root.join("source_styled.xlsx");
    sheetcore::xlsx::save_atomic(&src_path, &seed).unwrap();
    let loaded_src = sheetcore::xlsx::load(&src_path).unwrap();
    assert!(loaded_src.sheets[0].pictures[0].data.is_none());

    let out_spec = OutputDirSpec::new(out_dir.clone());
    let mut bridge =
        WorkbookBridge::from_workbook(&loaded_src, 0, &[], Some(out_spec.clone())).unwrap();

    let script = r#"
rng = wb_read_range("A3:A6")
groups = {}
for idx, row in enumerate(rng["values"], start=3):
    dept = row[0]
    groups.setdefault(dept, []).append(idx)

exports = {}
for dept, row_nums in sorted(groups.items()):
    exports[dept] = export_filtered_xlsx(f"by_dept/{dept}.xlsx", row_nums, header_rows=2, include_images=True, values_only=False)

rd_vals = export_filtered_xlsx("by_dept/研发部_纯值.xlsx", groups["研发部"], header_rows=2, include_images=True, values_only=True)
rd_noimg = export_filtered_xlsx("by_dept/研发部_无图.xlsx", groups["研发部"], header_rows=2, include_images=False, values_only=False)

def must_exist_err(path, rows):
    try:
        export_filtered_xlsx(path, rows, header_rows=2)
    except FileExistsError as e:
        return str(e)
    raise AssertionError(f"expected FileExistsError for {path}")

err_existing = must_exist_err("existing.xlsx", groups["研发部"])
err_dup = must_exist_err("by_dept/研发部.xlsx", groups["研发部"])

{
    "exports": exports,
    "rd_vals": rd_vals,
    "rd_noimg": rd_noimg,
    "err_existing": err_existing,
    "err_dup": err_dup,
}
"#;

    let mut cfg = SandboxConfig::new(script);
    cfg.output_dir = Some(out_spec);
    let res = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap();

    // Ensure no host path leaked in errors or responses
    assert_no_host_path_leak(
        &res.value.to_string(),
        &[&root.to_string_lossy(), &out_dir.to_string_lossy(), "secret_output_dir"],
        "export_filtered_xlsx response",
    );
    assert_eq!(res.value["exports"]["研发部"]["rows"], 5); // 2 headers + 3 rows
    assert_eq!(res.value["exports"]["研发部"]["images"], 2); // 1 floating + 1 DISPIMG
    assert_eq!(res.value["exports"]["市场部"]["rows"], 3); // 2 headers + 1 row
    assert_eq!(res.value["exports"]["市场部"]["images"], 1); // 1 floating only
    assert_eq!(res.value["rd_noimg"]["images"], 0);

    // 1. Reload 研发部.xlsx (values_only=False, include_images=True)
    let rd_path = out_dir.join("by_dept").join("研发部.xlsx");
    let rd_wb = sheetcore::xlsx::load(&rd_path).unwrap();
    let rd_sh = &rd_wb.sheets[0];
    assert_eq!(rd_sh.name, "费用台账");
    assert_eq!(rd_sh.value(0, 0), Value::Text("2026 部门费用明细".into()));
    assert_eq!(rd_sh.value(2, 1), Value::Text("云服务器".into()));
    assert_eq!(rd_sh.value(3, 1), Value::Text("域名续费".into()));
    assert_eq!(rd_sh.value(4, 1), Value::Text("办公外设".into())); // src row 5 -> dst row 4!
    assert_eq!(rd_sh.value(5, 1), Value::Empty);
    // Preserved styles (bold, fill, number format)
    let st_title = rd_wb.styles.get(rd_sh.style_of(0, 0));
    assert!(st_title.bold);
    assert_eq!(st_title.fill, Some([0x1F, 0x4E, 0x78]));
    let st_hdr = rd_wb.styles.get(rd_sh.style_of(1, 0));
    assert!(st_hdr.bold);
    assert_eq!(st_hdr.fill, Some([0xE8, 0xF0, 0xFE]));
    let st_money = rd_wb.styles.get(rd_sh.style_of(4, 3));
    assert_eq!(st_money.format, "#,##0.00");
    assert_eq!(st_money.fill, Some([0xFF, 0xF7, 0xE6]));
    // Preserved col widths & remapped row heights (src row 5 height 72.0 -> dst row 4!)
    assert!((rd_sh.cols.size(1) - 140.0).abs() < 2.0);
    assert!((rd_sh.cols.size(5) - 165.0).abs() < 2.0);
    assert!((rd_sh.rows.size(0) - 34.0).abs() < 1.0);
    assert!((rd_sh.rows.size(2) - 52.0).abs() < 1.0);
    assert!((rd_sh.rows.size(4) - 72.0).abs() < 1.0);
    // Remapped merges: A1:F1 & E3:E4 kept, cross-dept B4:B5 dropped!
    assert!(rd_sh.merges.contains(&(0, 0, 0, 5)));
    assert!(rd_sh.merges.contains(&(2, 4, 3, 4)));
    assert_eq!(rd_sh.merges.len(), 2);
    // Formulas preserved under values_only=False
    assert!(rd_sh.get(2, 3).unwrap().formula.is_some());
    assert!(rd_sh.get(4, 3).unwrap().formula.is_some());
    // Floating picture copied with exact rect, off, and bytes
    assert_eq!(rd_sh.pictures.len(), 1);
    assert_eq!(rd_sh.pictures[0].rect, (2, 5, 2, 5));
    assert_eq!(rd_sh.pictures[0].off, [19050, 9525, 1_500_000, 460_000]);
    let rd_pic_bytes = sheetcore::pic::read_part(&rd_path, &rd_sh.pictures[0].part).unwrap();
    assert_eq!(rd_pic_bytes, rd_float_png);
    // Embedded DISPIMG copied & remapped to dst row 4, col 5
    assert_eq!(rd_wb.cell_images.len(), 1);
    assert_eq!(rd_wb.cell_images["ID_VOUCHER_RD"].data.as_slice(), rd_disp_png.as_slice());
    assert!(
        rd_sh.get(4, 5).unwrap().formula.as_deref().unwrap().contains("ID_VOUCHER_RD")
    );

    // 2. Reload 市场部.xlsx
    let mk_path = out_dir.join("by_dept").join("市场部.xlsx");
    let mut mk_wb = sheetcore::xlsx::load(&mk_path).unwrap();
    // The original fifth row is now the third. Check the result after F9, not just the cache.
    assert_eq!(mk_wb.sheets[0].formula_of(2, 3), Some("=C3*2"));
    sheetcore::formula::recalc_all_force(&mut mk_wb);
    assert_eq!(mk_wb.sheets[0].value(2, 3), Value::Number(700.0));
    let mk_sh = &mk_wb.sheets[0];
    assert_eq!(mk_sh.value(2, 0), Value::Text("市场部".into()));
    assert_eq!(mk_sh.value(2, 1), Value::Text("展会物料".into()));
    assert_eq!(mk_sh.value(3, 0), Value::Empty);
    assert!((mk_sh.rows.size(2) - 60.0).abs() < 1.0); // src row 4 -> dst row 2!
    assert_eq!(mk_sh.merges.as_ref(), &[(0, 0, 0, 5)]); // only header merge
    assert_eq!(mk_sh.pictures.len(), 1);
    assert_eq!(mk_sh.pictures[0].rect, (2, 5, 3, 6)); // src (4,5,5,6) remapped to (2,5,3,6)!
    let mk_pic_bytes = sheetcore::pic::read_part(&mk_path, &mk_sh.pictures[0].part).unwrap();
    assert_eq!(mk_pic_bytes, mk_float_png);
    assert!(mk_wb.cell_images.is_empty(), "市场部 must not copy 研发部's DISPIMG asset");

    // 3. Reload 研发部_纯值.xlsx (values_only=True, include_images=True)
    let rdv_wb = sheetcore::xlsx::load(&out_dir.join("by_dept").join("研发部_纯值.xlsx")).unwrap();
    let rdv_sh = &rdv_wb.sheets[0];
    assert!(rdv_sh.get(2, 3).unwrap().formula.is_none());
    assert_eq!(rdv_sh.value(2, 3), Value::Number(201.0));
    assert!(rdv_sh.get(4, 3).unwrap().formula.is_none());
    assert_eq!(rdv_sh.value(4, 3), Value::Number(176.5));
    // DISPIMG formula & asset still preserved when include_images=True!
    assert_eq!(rdv_wb.cell_images.len(), 1);
    assert!(rdv_sh.get(4, 5).unwrap().formula.as_deref().unwrap().contains("DISPIMG"));

    // 4. Reload 研发部_无图.xlsx (include_images=False, values_only=False)
    let rdni_wb = sheetcore::xlsx::load(&out_dir.join("by_dept").join("研发部_无图.xlsx")).unwrap();
    let rdni_sh = &rdni_wb.sheets[0];
    assert!(rdni_sh.pictures.is_empty());
    assert!(rdni_wb.cell_images.is_empty());
    // Must NOT leave a broken/dangling DISPIMG formula referencing a missing asset!
    let f_noimg = rdni_sh.get(4, 5).and_then(|c| c.formula.clone());
    assert!(
        f_noimg
            .as_deref()
            .is_none_or(|f| !f.to_ascii_uppercase().contains("DISPIMG")),
        "include_images=False must not leave dangling DISPIMG formula, got: {f_noimg:?}"
    );
    // Regular formula still preserved since values_only=False
    assert!(rdni_sh.get(2, 3).unwrap().formula.is_some());

    // Sentinel untouched
    assert_eq!(std::fs::read(&existing_sentinel).unwrap(), b"DO_NOT_OVERWRITE_SENTINEL");
}

/// Verifies live `SandboxProgress` counters (`cells_written`, `images_inserted`,
/// `files_exported`, `host_calls`) update during execution and surface in AI panel
/// `status_hint`, AND verifies decoupled idle timeout vs active-progress survival vs
/// wall timeout with zero orphan worker processes.
#[test]
fn polish_live_progress_counters_status_hint_and_idle_vs_wall_timeout() {
    let env = TestEnv::new("sbx_polish_progress_timeouts");
    let in_dir = env.path("in");
    let out_dir = env.path("out");
    std::fs::create_dir_all(&in_dir).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();
    std::fs::write(in_dir.join("p1.png"), make_png(40, 30, [50, 150, 200])).unwrap();
    std::fs::write(in_dir.join("p2.png"), make_png(30, 40, [200, 100, 50])).unwrap();

    // Part A: Live progress counters during real WorkbookBridge subprocess run + status_hint formatting
    {
        let mounts = mount_specs_from_paths(&[in_dir.clone()]);
        let out_spec = OutputDirSpec::new(out_dir.clone());
        let progress = Arc::new(SandboxProgress::new());
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("表头".into()), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::Text("数据1".into()), formula: None });
        let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &mounts, Some(out_spec.clone()))
            .unwrap()
            .with_progress(Arc::clone(&progress));

        let mut cfg = SandboxConfig::new(
            r#"
wb_set_cell(2, 2, 10)
wb_set_cells([{"row": 3, "col": 1, "value": "数据2"}, {"row": 3, "col": 2, "value": 20}])
wb_insert_image(2, 3, "/input/p1.png", fit="contain")
wb_insert_image(3, 3, "/input/p2.png", fit="embed")
export_filtered_xlsx("f1.xlsx", [2, 3], header_rows=1)
export_new_xlsx("f2.xlsx", {"S": [["a"]]})
"ok"
"#,
        );
        cfg.input_mounts = mounts;
        cfg.output_dir = Some(out_spec);
        cfg.progress = Some(Arc::clone(&progress));

        let res = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap();
        assert_eq!(res.value, "ok");

        let snap = progress.snapshot();
        assert_eq!(snap.cells_written, 3);
        assert_eq!(snap.images_inserted, 2);
        assert_eq!(snap.files_exported, 2);
        assert_eq!(snap.host_calls, 6, "host_calls must not be double-counted");
        let hint = crate::ai_agent::format_sandbox_progress(&snap);
        assert!(hint.contains("已插图 2 张"), "{hint}");
        assert!(hint.contains("已写 3 格"), "{hint}");
        assert!(hint.contains("已导出 2 个文件"), "{hint}");
    }

    // Part B: Active host calls progressing across multiple intervals > idle_timeout_ms SUCCEED!
    {
        struct PacedHost {
            delay_ms: u64,
            calls: usize,
        }
        impl SandboxHost for PacedHost {
            fn handle_call(&mut self, _req: HostRequest) -> HostResponse {
                self.calls += 1;
                std::thread::sleep(Duration::from_millis(self.delay_ms));
                HostResponse::ok(json!({ "step": self.calls }))
            }
        }
        let mut cfg = SandboxConfig::new(
            "out = []\nfor _ in range(5):\n    out.append(wb_sheets()['step'])\nout\n",
        );
        cfg.limits.idle_timeout_ms = 240;
        cfg.limits.wall_timeout_ms = 6_000;
        cfg.limits.max_feed_duration_ms = 6_000;

        let mut host = PacedHost { delay_ms: 110, calls: 0 };
        let t0 = Instant::now();
        let res = run_sandbox_subprocess(&cfg, &mut host, &SandboxCancel::new())
            .expect("active host calls must keep resetting idle_timeout_ms");
        assert_eq!(res.value, json!([1, 2, 3, 4, 5]));
        assert_eq!(host.calls, 5);
        assert!(
            t0.elapsed() >= Duration::from_millis(450),
            "expected total run > idle_timeout_ms, elapsed={:?}",
            t0.elapsed()
        );
    }

    // Part C: Truly idle/stalled worker is killed promptly by idle_timeout_ms (TimeoutKind::Idle)
    {
        let mut cfg = SandboxConfig::new("wb_sheets()\nwhile True:\n    pass\n");
        cfg.limits.idle_timeout_ms = 220;
        cfg.limits.wall_timeout_ms = 10_000;
        cfg.limits.max_feed_duration_ms = 10_000;

        let t0 = Instant::now();
        let err = run_sandbox_subprocess(&cfg, &mut CountingHost { calls: 0 }, &SandboxCancel::new())
            .unwrap_err();
        let elapsed = t0.elapsed();
        assert!(
            matches!(err, SandboxError::Timeout { kind: TimeoutKind::Idle, .. }),
            "expected TimeoutKind::Idle, got: {err:?}"
        );
        assert!(err.user_message().contains("空闲超时"), "{}", err.user_message());
        assert!(
            elapsed < Duration::from_secs(3),
            "idle timeout took too long: {elapsed:?}"
        );
    }

    // Part D: Wall timeout STILL terminates even while host calls are continuously active!
    {
        struct SlowLoopHost;
        impl SandboxHost for SlowLoopHost {
            fn handle_call(&mut self, _req: HostRequest) -> HostResponse {
                std::thread::sleep(Duration::from_millis(60));
                HostResponse::ok_none()
            }
        }
        let mut cfg = SandboxConfig::new("while True:\n    wb_sheets()\n");
        cfg.limits.idle_timeout_ms = 5_000;
        cfg.limits.wall_timeout_ms = 350;
        cfg.limits.max_feed_duration_ms = 10_000;

        let t0 = Instant::now();
        let err = run_sandbox_subprocess(&cfg, &mut SlowLoopHost, &SandboxCancel::new()).unwrap_err();
        let elapsed = t0.elapsed();
        assert!(
            matches!(err, SandboxError::Timeout { kind: TimeoutKind::Wall, .. }),
            "expected TimeoutKind::Wall, got: {err:?}"
        );
        assert!(err.user_message().contains("总时长上限"), "{}", err.user_message());
        assert!(
            elapsed < Duration::from_secs(3),
            "wall timeout took too long: {elapsed:?}"
        );
    }
}

/// Verifies drag-and-drop folder mounting onto AI panel (without disturbing `.xlsx` file drops
/// onto the grid), quick-action chips reflecting mounted image/table counts & launching prompts,
/// zero host-path leakage to the LLM request, and `run_python` tool schema documenting
/// `export_filtered_xlsx`, `fit="contain"|"embed"|"stretch"`, `wb_set_cells`, and `export_new_xlsx`.
#[test]
fn polish_drag_drop_folder_mount_quick_chips_tool_schema_and_no_host_leak() {
    let mut chat = MockAiSession::new("sbx_polish_drag_chips_schema");
    let root = chat.env.path("private_host_root");
    let img_dir = root.join("内部机密产品图");
    let tbl_dir = root.join("内部机密财务表");
    let out_dir = root.join("内部机密导出");
    std::fs::create_dir_all(&img_dir).unwrap();
    std::fs::create_dir_all(&tbl_dir).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();
    std::fs::write(img_dir.join("secret_sku_01.png"), make_png(20, 20, [10, 20, 30])).unwrap();
    std::fs::write(img_dir.join("secret_sku_02.jpg"), make_jpeg(20, 20, [30, 20, 10])).unwrap();
    std::fs::write(tbl_dir.join("secret_ledger.csv"), "a,b\n1,2\n").unwrap();

    // Create a real .xlsx file to confirm regular file drop still routes to workbook loader
    let drop_xlsx = root.join("regular_book.xlsx");
    sheetcore::xlsx::save_atomic(&drop_xlsx, &Workbook::new_blank()).unwrap();

    // 1. Drop image directory when AI panel is closed -> opens AI panel & mounts /input read-only
    assert!(!chat.app.ai.open);
    let mut drop_dir_in = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1440.0, 900.0),
        )),
        ..Default::default()
    };
    drop_dir_in.dropped_files.push(egui::DroppedFile {
        path: Some(img_dir.clone()),
        ..Default::default()
    });
    let _ = chat.ctx.run(drop_dir_in, |ctx| chat.app.open_dropped_workbooks(ctx));
    assert!(chat.app.ai.open, "dropping folder should open AI panel");
    assert_eq!(chat.app.ai.sandbox_mounts, vec![img_dir.clone()]);
    assert!(
        chat.app.ai.status_hint.contains("内部机密产品图"),
        "{}",
        chat.app.ai.status_hint
    );
    assert!(chat.app.workspace.dropped_workbooks.is_empty());
    assert_eq!(chat.app.ai.mount_hint_stats.image_count, 2);
    assert_eq!(chat.app.ai.mount_hint_stats.table_count, 0);

    // 2. Drop regular .xlsx file while AI panel is open -> routes to workbook loader, NOT sandbox_mounts!
    chat.app.chrome.dialog_modal = true;
    let mut drop_xlsx_in = egui::RawInput::default();
    drop_xlsx_in.dropped_files.push(egui::DroppedFile {
        path: Some(drop_xlsx.clone()),
        ..Default::default()
    });
    let _ = chat.ctx.run(drop_xlsx_in, |ctx| chat.app.open_dropped_workbooks(ctx));
    assert_eq!(chat.app.ai.sandbox_mounts.len(), 1, ".xlsx drop must not mount as sandbox folder");
    assert_eq!(chat.app.workspace.dropped_workbooks, vec![drop_xlsx]);
    chat.app.workspace.dropped_workbooks.clear();
    chat.app.chrome.dialog_modal = false;

    // 3. Drop second directory (tables) + authorize /output + populate active sheet -> all 3 quick chips!
    let mut drop_tbl_in = egui::RawInput::default();
    drop_tbl_in.dropped_files.push(egui::DroppedFile {
        path: Some(tbl_dir.clone()),
        ..Default::default()
    });
    let _ = chat.ctx.run(drop_tbl_in, |ctx| chat.app.open_dropped_workbooks(ctx));
    assert_eq!(chat.app.ai.sandbox_mounts.len(), 2);
    assert_eq!(chat.app.ai.mount_hint_stats.image_count, 2);
    assert_eq!(chat.app.ai.mount_hint_stats.table_count, 1);

    chat.app
        .ai
        .set_sandbox_output_dir(chat.app.doc_uid, Some(out_dir.clone()));
    chat.app.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Text("部门".into()),
            formula: None,
        },
    );
    let chips = chat.app.ai.sandbox_quick_actions(true);
    let chip_labels: Vec<&str> = chips.iter().map(|c| c.label).collect();
    assert_eq!(
        chip_labels,
        vec![
            "把图片和文件名做成两列表格",
            "合并汇总目录内所有表格",
            "按列拆分当前表并保留样式导出",
        ]
    );

    // 4. Trigger quick-action chip prompt -> inspect ACTUAL outgoing LLM HTTP request JSON!
    chat.app.start_ai_prompt(chips[0].prompt.to_string());
    let (stream, body) = chat.next_request_no_auto_confirm(10);
    let body_str = body.to_string();

    // Zero host path / folder name / filename leaks in entire LLM request
    assert_no_host_path_leak(
        &body_str,
        &[
            &root.to_string_lossy(),
            &img_dir.to_string_lossy(),
            &tbl_dir.to_string_lossy(),
            &out_dir.to_string_lossy(),
            "private_host_root",
            "内部机密产品图",
            "内部机密财务表",
            "内部机密导出",
            "secret_sku_01",
            "secret_ledger",
        ],
        "outgoing LLM request after folder drag-drop & quick-chip",
    );

    // Verify `run_python` tool definition in outgoing LLM request documents all required APIs & examples
    let tools = body["tools"].as_array().expect("tools array in LLM request");
    let run_python = tools
        .iter()
        .find(|t| t["function"]["name"] == "run_python")
        .expect("run_python tool must be sent to LLM");
    let desc = run_python["function"]["description"]
        .as_str()
        .expect("run_python description");
    for required in [
        "export_filtered_xlsx",
        "fit=\"contain\"",
        "fit=\"embed\"",
        "fit=\"stretch\"",
        "wb_set_cells",
        "export_new_xlsx",
        "row_indices",
        "header_rows",
        "values_only",
        "sheets_data",
    ] {
        assert!(
            desc.contains(required),
            "run_python tool schema missing `{required}` in: {desc}"
        );
    }

    respond_sse(stream, json!({"choices": [{"delta": {"content": "收到。"}}]}));
    chat.poll_until(10, |app| !app.ai.busy);
}

/// Real static single-file release binary (`target/release/app.exe --sandbox-worker`)
/// end-to-end smoke, security, Job Object OOM, and cancellation verification.
///
/// Run after building static release with:
/// `cargo test --offline -p app --no-default-features --features glow --bin app release_binary_real_subprocess_smoke_security_and_oom -- --ignored --nocapture`
#[test]
#[ignore]
fn release_binary_real_subprocess_smoke_security_and_oom() {
    let env = TestEnv::new("sbx_release_smoke");
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let release_exe = std::env::var_os("CELLAN_VERIFY_RELEASE_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root.join("target").join("release").join("app.exe"));
    assert!(
        release_exe.is_file(),
        "release binary not found at {}",
        release_exe.display()
    );

    let root = env.path("rel_case");
    let in_dir = root.join("photos");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&in_dir).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();
    std::fs::write(root.join("secret.txt"), "RELEASE_SECRET").unwrap();
    std::fs::write(in_dir.join("商品_SKU88.png"), make_png(80, 40, [10, 140, 200])).unwrap();

    let mounts = mount_specs_from_paths(&[in_dir.clone()]);
    let out_spec = OutputDirSpec::new(out_dir.clone());
    let wb = Workbook::new_blank();
    let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &mounts, Some(out_spec.clone())).unwrap();

    // 1. Full happy-path IPC + image insert (contain & embed) + styled filtered export via REAL release `app.exe --sandbox-worker`
    let progress = Arc::new(SandboxProgress::new());
    bridge.set_progress(Some(Arc::clone(&progress)));
    let mut cfg = SandboxConfig::new(
        r##"
files = list_files("/input", exts=["png"])
wb_set_cells([
    {"row": 1, "col": 1, "value": "名称", "bold": True, "fill_hex": "#E8F0FE"},
    {"row": 1, "col": 2, "value": "图片", "bold": True, "fill_hex": "#E8F0FE"},
    {"row": 2, "col": 1, "value": files[0]["stem"]},
])
wb_set_col_width(2, 160)
wb_set_row_height(2, 80)
img = wb_insert_image(2, 2, files[0]["path"], fit="contain", max_dim_px=40)
emb = wb_insert_image(2, 3, files[0]["path"], fit="embed", max_dim_px=40)
filt = export_filtered_xlsx("rel_filtered.xlsx", [2], header_rows=1)
export_new_xlsx("rel_out.xlsx", {"S1": [["ok", img["stored_width"]]]})
{
    "stem": files[0]["stem"],
    "stored_w": img["stored_width"],
    "stored_h": img["stored_height"],
    "fit": img["fit"],
    "embed_id": emb["image_id"],
    "filtered_rows": filt["rows"],
    "filtered_images": filt["images"],
}
"##,
    );
    cfg.input_mounts = mounts.clone();
    cfg.output_dir = Some(out_spec);
    cfg.progress = Some(Arc::clone(&progress));
    cfg.worker_exe = Some(release_exe.clone());
    let res = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap();
    let pid = res.stats.worker_pid.expect("release worker_pid");
    assert_ne!(pid, std::process::id());
    assert_eq!(res.value["stem"], "商品_SKU88");
    assert_eq!(res.value["stored_w"], 40);
    assert_eq!(res.value["stored_h"], 20);
    assert_eq!(res.value["fit"], "contain");
    assert!(res.value["embed_id"].as_str().unwrap().starts_with("ID_"));
    assert_eq!(res.value["filtered_rows"], 2);
    assert_eq!(res.value["filtered_images"], 2);
    assert!(out_dir.join("rel_out.xlsx").exists());
    assert!(out_dir.join("rel_filtered.xlsx").exists());
    let rel_filt_wb = sheetcore::xlsx::load(&out_dir.join("rel_filtered.xlsx")).unwrap();
    assert_eq!(rel_filt_wb.sheets[0].pictures.len(), 1);
    assert_eq!(rel_filt_wb.cell_images.len(), 1);
    let snap = progress.snapshot();
    assert_eq!(snap.cells_written, 3);
    assert_eq!(snap.images_inserted, 2);
    assert_eq!(snap.files_exported, 2);
    // Ensure `--sandbox-worker` never touched `%LOCALAPPDATA%\CELLAN`
    assert!(
        !env.profile().join("CELLAN").exists(),
        "release --sandbox-worker must not create %LOCALAPPDATA%\\CELLAN"
    );
    eprintln!("[verifier] release binary happy-path OK (worker_pid={pid}, elapsed={}ms)", res.stats.elapsed_ms);

    // 2. Security block check on release binary
    for code in [
        "import subprocess",
        "import os\nos.getenv('USERPROFILE')",
        r#"from pathlib import Path; Path("/input/../secret.txt").read_text()"#,
        r#"from pathlib import Path; Path("/input/evil.txt").write_text("x")"#,
    ] {
        let mut c = SandboxConfig::new(code);
        c.input_mounts = mounts.clone();
        c.worker_exe = Some(release_exe.clone());
        let err = run_sandbox_subprocess(&c, &mut NoopHost, &SandboxCancel::new()).unwrap_err();
        assert_no_host_path_leak(
            &err.to_string(),
            &[&root.to_string_lossy(), "RELEASE_SECRET"],
            "release binary security check",
        );
    }

    // 3. Real Windows Job Object small-step memory bomb against release binary
    let mut oom_cfg = SandboxConfig::new(
        "try:\n    a = []\n    while True:\n        a.append('x' * 65536)\nexcept BaseException:\n    pass\n",
    );
    oom_cfg.worker_exe = Some(release_exe.clone());
    oom_cfg.limits = SandboxLimits {
        max_turn_duration_ms: 15_000,
        max_feed_duration_ms: 15_000,
        wall_timeout_ms: 15_000,
        idle_timeout_ms: 15_000,
        max_memory_bytes: 512 * 1024 * 1024,
        max_process_memory_bytes: 96 * 1024 * 1024,
        max_recursion_depth: 256,
        max_suspensions: 5_000,
        max_stdout_bytes: 64 * 1024,
    };
    let oom_err = run_sandbox_subprocess(&oom_cfg, &mut NoopHost, &SandboxCancel::new()).unwrap_err();
    match oom_err {
        SandboxError::MemoryLimitExceeded { message, stats, .. } => {
            let oom_pid = stats.worker_pid.expect("oom worker_pid");
            assert_ne!(oom_pid, std::process::id());
            assert!(!is_process_alive(oom_pid), "release OOM worker pid {oom_pid} still alive");
            eprintln!(
                "[verifier] release binary Job Object OOM OK (worker_pid={oom_pid}, peak={:?}): {message}",
                stats.peak_process_memory_bytes
            );
        }
        other => panic!("release binary OOM must return MemoryLimitExceeded, got: {other:?}"),
    }

    // 4. Mid-run cancel against release binary
    let cancel = SandboxCancel::new();
    let cancel_bg = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        cancel_bg.cancel();
    });
    let mut loop_cfg = SandboxConfig::new("while True:\n    pass\n");
    loop_cfg.worker_exe = Some(release_exe);
    loop_cfg.limits.max_feed_duration_ms = 30_000;
    loop_cfg.limits.wall_timeout_ms = 30_000;
    let t0 = Instant::now();
    let cancel_err = run_sandbox_subprocess(&loop_cfg, &mut NoopHost, &cancel).unwrap_err();
    assert!(matches!(cancel_err, SandboxError::Cancelled), "expected Cancelled, got {cancel_err:?}");
    assert!(t0.elapsed() < Duration::from_secs(2), "release cancel took {:?}", t0.elapsed());
    eprintln!("[verifier] release binary cancel OK in {:?}", t0.elapsed());
}

/// Regression test for Windows read-only mount reliability fixes:
/// 1. Virtual root `/` listing (`os.listdir('/')`, `Path('/').iterdir()`, `list_files('/', ...)`)
///    without exposing host paths or unmounted paths (`/secret.txt`).
/// 2. Subfolder discovery (`include_dirs=True`, `recursive=True`, `mtime` field, kwarg aliases
///    `path=` / `extensions=`).
/// 3. Windows case-insensitive path reads inside mounts & >260-char long path mounts.
/// 4. UNC / verbatim UNC (`\\?\UNC\server\share\...`) confinement and host-path scrubbing.
/// 5. Safe non-FS stdlib calls (`datetime`, `time`, `os.urandom`, `random`) & concise failure logs.
#[test]
fn mount_fix_unc_long_path_virtual_root_case_insensitive_and_stdlib_ops() {
    use super::fs_guard::{ReadOnlyMounts, collect_scrub_variants, path_is_within};
    use std::collections::BTreeSet;

    let env = TestEnv::new("sbx_mount_fixes");
    let root = env.path("mount_fixes_root");
    let dir1 = root.join("1");
    let dir1_sub = dir1.join("sub_folder");
    let dir2 = root.join("2");
    std::fs::create_dir_all(&dir1_sub).unwrap();
    std::fs::create_dir_all(&dir2).unwrap();
    let secret = root.join("secret.txt");
    std::fs::write(&secret, "TOP_SECRET_OUTSIDE").unwrap();

    std::fs::write(dir1.join("1.png"), make_png(40, 30, [200, 60, 40])).unwrap();
    std::fs::write(dir1.join("10.png"), make_png(40, 30, [40, 60, 200])).unwrap();
    std::fs::write(
        dir1_sub.join("Nested_Photo.png"),
        make_png(60, 40, [40, 180, 90]),
    )
    .unwrap();
    std::fs::write(dir2.join("note.txt"), "hello-from-mount-2").unwrap();

    let mounts = mount_specs_from_paths(&[dir1.clone(), dir2.clone()]);
    let wb = Workbook::new_blank();
    let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &mounts, None).unwrap();

    let py_code = r#"
import os
import time
import random
import datetime
from pathlib import Path

root_listdir = sorted(os.listdir("/"))
root_iterdir = sorted(str(p) for p in Path("/").iterdir())
root_exists = Path("/").exists() and Path("/").is_dir() and not Path("/").is_file()
root_dirs = list_files("/", include_dirs=True)
root_all_files = list_files("/", recursive=True)

# Kwarg aliases + include_dirs + mtime
top_with_dirs = list_files(path="/input", extensions=["png"], include_dirs=True)
rec_pngs = list_files("/input", recursive=True, exts=["png"])
walk_entries = []
for cur, dirs, files in os.walk("/input"):
    walk_entries.append((cur, sorted(dirs), sorted(files)))
rglob_pngs = sorted(str(p) for p in Path("/input").rglob("*.png"))

# Case-insensitive check on Windows
ci_ok = Path("/input/SUB_FOLDER/NESTED_PHOTO.PNG").exists()
ci_size = len(Path("/input/SUB_FOLDER/NESTED_PHOTO.PNG").read_bytes()) if ci_ok else 0

# Safe stdlib non-FS ops
today = str(datetime.date.today())
now_year = datetime.datetime.now().year
ts = time.time()
rand_bytes = len(os.urandom(16))
rand_int = random.randint(1, 100)

# Unmounted root sibling must still raise PermissionError
unmounted_blocked = False
try:
    Path("/secret.txt").read_text()
except PermissionError:
    unmounted_blocked = True

env_blocked = False
try:
    os.getenv("PATH")
except PermissionError:
    env_blocked = True

{
    "root_listdir": root_listdir,
    "root_iterdir": root_iterdir,
    "root_exists": root_exists,
    "root_dirs": [e["path"] for e in root_dirs if e["is_dir"]],
    "root_all_count": len(root_all_files),
    "top_has_sub_dir": any(e["path"] == "/input/sub_folder" and e["is_dir"] for e in top_with_dirs),
    "rec_png_paths": [e["path"] for e in rec_pngs],
    "rec_png_has_mtime": all(isinstance(e.get("mtime"), (int, float)) and e["mtime"] > 0 for e in rec_pngs),
    "walk_count": len(walk_entries),
    "rglob_pngs": rglob_pngs,
    "ci_ok": ci_ok,
    "ci_size": ci_size,
    "today_len": len(today),
    "now_year": now_year,
    "ts_pos": ts > 1_600_000_000.0,
    "rand_bytes": rand_bytes,
    "rand_int_ok": 1 <= rand_int <= 100,
    "unmounted_blocked": unmounted_blocked,
    "env_blocked": env_blocked,
}
"#;

    let mut cfg = SandboxConfig::new(py_code);
    cfg.input_mounts = mounts.clone();
    let res = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap();
    let v = &res.value;
    assert_eq!(v["root_listdir"], json!(["input", "input_2"]));
    assert_eq!(v["root_iterdir"], json!(["/input", "/input_2"]));
    assert_eq!(v["root_exists"], json!(true));
    assert_eq!(v["root_dirs"], json!(["/input", "/input_2"]));
    assert_eq!(v["root_all_count"], json!(4));
    assert_eq!(v["top_has_sub_dir"], json!(true));
    assert_eq!(
        v["rec_png_paths"],
        json!([
            "/input/1.png",
            "/input/10.png",
            "/input/sub_folder/Nested_Photo.png"
        ])
    );
    assert_eq!(v["rec_png_has_mtime"], json!(true));
    assert!(v["walk_count"].as_u64().unwrap() >= 2);
    assert_eq!(
        v["rglob_pngs"],
        json!([
            "/input/1.png",
            "/input/10.png",
            "/input/sub_folder/Nested_Photo.png"
        ])
    );
    #[cfg(windows)]
    {
        assert_eq!(v["ci_ok"], json!(true));
        assert!(v["ci_size"].as_u64().unwrap() > 0);
    }
    assert_eq!(v["today_len"], json!(10));
    assert!(v["now_year"].as_i64().unwrap() >= 2024);
    assert_eq!(v["ts_pos"], json!(true));
    assert_eq!(v["rand_bytes"], json!(16));
    assert_eq!(v["rand_int_ok"], json!(true));
    assert_eq!(v["unmounted_blocked"], json!(true));
    assert_eq!(v["env_blocked"], json!(true));

    // Direct ReadOnlyMounts::stat check on `/` and `/input/1.png`
    let mut ro = ReadOnlyMounts::from_specs(&mounts).unwrap();
    let root_stat = ro.stat("/").unwrap();
    assert!(root_stat.is_dir && !root_stat.is_file);
    let file_stat = ro.stat("/input/1.png").unwrap();
    assert!(file_stat.is_file && file_stat.size > 0 && file_stat.mtime_ms > 0);

    // Windows >260 char long-path mount test
    #[cfg(windows)]
    {
        let mut long_dir = std::fs::canonicalize(&root).unwrap();
        for i in 0..6 {
            long_dir.push(format!("very_long_enterprise_design_folder_segment_{i:02}_abcdef"));
        }
        assert!(
            long_dir.to_string_lossy().len() > 270,
            "expected long path > 270 chars, got {}",
            long_dir.to_string_lossy().len()
        );
        std::fs::create_dir_all(&long_dir).unwrap();
        std::fs::write(long_dir.join("sample.txt"), "long-path-ok").unwrap();

        let long_mounts = mount_specs_from_paths(&[long_dir.clone()]);
        let mut long_bridge = WorkbookBridge::from_workbook(&wb, 0, &long_mounts, None).unwrap();
        let mut lcfg = SandboxConfig::new(
            r#"
import os
from pathlib import Path
{
    "list_files": [f["name"] for f in list_files("/input")],
    "listdir": os.listdir("/input"),
    "iterdir": [p.name for p in Path("/input").iterdir()],
    "text": read_text("/input/sample.txt"),
}
"#,
        );
        lcfg.input_mounts = long_mounts;
        let lres = run_sandbox_subprocess(&lcfg, &mut long_bridge, &SandboxCancel::new()).unwrap();
        assert_eq!(lres.value["list_files"], json!(["sample.txt"]));
        assert_eq!(lres.value["listdir"], json!(["sample.txt"]));
        assert_eq!(lres.value["iterdir"], json!(["sample.txt"]));
        assert_eq!(lres.value["text"], json!("long-path-ok"));

        // UNC & verbatim UNC confinement and scrubbing verification
        assert!(path_is_within(
            Path::new(r"\\?\UNC\nas-01\Design\1\photo.jpg"),
            Path::new(r"\\?\UNC\nas-01\Design\1"),
        ));
        assert!(path_is_within(
            Path::new(r"\\NAS-01\design\1\sub\a.png"),
            Path::new(r"\\?\UNC\nas-01\Design\1"),
        ));
        assert!(!path_is_within(
            Path::new(r"\\?\UNC\nas-01\Design\secret.txt"),
            Path::new(r"\\?\UNC\nas-01\Design\1"),
        ));
        assert!(!path_is_within(
            Path::new(r"\\?\UNC\nas-01\Design\10\photo.jpg"),
            Path::new(r"\\?\UNC\nas-01\Design\1"),
        ));
        assert!(path_is_within(
            Path::new(r"\\?\C:\Users\Design\1\a.png"),
            Path::new(r"C:\users\design\1"),
        ));

        let mut scrub = BTreeSet::new();
        collect_scrub_variants(Path::new(r"\\?\UNC\nas-01\Design\1"), &mut scrub);
        assert!(scrub.contains(r"\\?\UNC\nas-01\Design\1"));
        assert!(scrub.contains(r"\\nas-01\Design\1"));
        assert!(scrub.contains("//nas-01/Design/1"));
        assert!(scrub.contains(r"UNC\nas-01\Design\1"));
    }

    // Concise sandbox error snippet extraction
    let snippet = crate::ai_agent::concise_sandbox_error_snippet(
        "Traceback (most recent call last):\n  File \"cellan_script.py\", line 1\nModuleNotFoundError: No module named 'PIL'\n",
    );
    assert_eq!(snippet, "ModuleNotFoundError: No module named 'PIL'");
}

#[test]
fn scrub_variants_preserve_unicode_drive_and_unc_paths() {
    use super::fs_guard::collect_scrub_variants;
    use std::collections::BTreeSet;

    let mut drive = BTreeSet::new();
    collect_scrub_variants(Path::new(r"\\?\D:\颜色\报表.xlsx"), &mut drive);
    assert!(drive.contains(r"D:\颜色\报表.xlsx"));
    assert!(drive.contains("D:/颜色/报表.xlsx"));

    let mut unc = BTreeSet::new();
    collect_scrub_variants(Path::new(r"\\?\uNc\server\颜色"), &mut unc);
    assert!(unc.contains(r"\\server\颜色"));
    assert!(unc.contains("//server/颜色"));
}

/// Verifies `AiExecutionMode` (`Confirm` / `Auto` / `Turbo`) persistence in `ai.ini`
/// and exact per-tool confirmation policy matrix.
#[test]
fn execution_mode_config_persistence_and_policy_matrix() {
    use crate::ai_agent::{AiConfig, AiExecutionMode, ToolCallSpec};

    let env = TestEnv::new("ai_exec_mode_policy");
    let cfg_path = env.path("ai.ini");

    // 1. Default and legacy config without `execution_mode` stay `Confirm`.
    assert_eq!(AiConfig::default().execution_mode, AiExecutionMode::Confirm);
    std::fs::write(&cfg_path, "model=deepseek-v4\nconfirm_blank_writes=0\n").unwrap();
    let legacy = AiConfig::load_from(&cfg_path);
    assert_eq!(legacy.execution_mode, AiExecutionMode::Confirm);
    assert!(!legacy.confirm_blank_writes);

    // 2. Round-trip persistence: Confirm & Auto persist cleanly; Turbo is session-only and falls back to safe Auto.
    for (saved_mode, expected_loaded) in [
        (AiExecutionMode::Confirm, AiExecutionMode::Confirm),
        (AiExecutionMode::Auto, AiExecutionMode::Auto),
        (AiExecutionMode::Turbo, AiExecutionMode::Auto),
    ] {
        let mut cfg = AiConfig::default();
        cfg.execution_mode = saved_mode;
        cfg.try_save_to(&cfg_path).unwrap();
        let loaded = AiConfig::load_from(&cfg_path);
        assert_eq!(loaded.execution_mode, expected_loaded);
    }
    std::fs::write(&cfg_path, "execution_mode=turbo\n").unwrap();
    assert_eq!(AiConfig::load_from(&cfg_path).execution_mode, AiExecutionMode::Auto);

    // 3. Policy matrix across tools
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let sheet_name = app.wb.sheet(0).name.clone();
    app.wb.sheet_mut(0).notes.insert(
        sheetcore::model::CellRef::new(0, 0),
        sheetcore::notes::Note {
            r: 0,
            c: 0,
            author: "Tester".into(),
            text: "existing".into(),
        },
    );

    let call = |name: &str, arguments: JsonValue| ToolCallSpec {
        name: name.to_owned(),
        arguments,
    };

    let py_in_wb = call(
        "run_python",
        json!({"summary": "插图", "code": "wb_set_cell(1, 1, 'ok')"}),
    );
    let py_export = call(
        "run_python",
        json!({"summary": "导出", "code": "export_new_xlsx('out.xlsx', {'S': [['a']]})"}),
    );
    let set_cells = call(
        "set_cells",
        json!({"sheet": sheet_name, "edits": [{"cell": "A1", "value": "x"}]}),
    );
    let sort_op = call(
        "data_operation",
        json!({"sheet": sheet_name, "range": "A1:B5", "op": "sort_asc"}),
    );
    let clear_op = call(
        "data_operation",
        json!({"sheet": sheet_name, "range": "A1:B5", "op": "clear_contents"}),
    );
    let dedup_op = call(
        "data_operation",
        json!({"sheet": sheet_name, "range": "A1:B5", "op": "deduplicate"}),
    );
    let comment_set = call(
        "manage_comments",
        json!({"sheet": sheet_name, "ops": [{"action": "set", "cell": "B2", "text": "hi"}]}),
    );
    let comment_del = call(
        "manage_comments",
        json!({"sheet": sheet_name, "ops": [{"action": "delete", "cell": "A1"}]}),
    );
    let chart_create = call(
        "manage_chart",
        json!({"sheet": sheet_name, "range": "A1:B4", "operation": "create"}),
    );
    let chart_delete = call(
        "manage_chart",
        json!({"sheet": sheet_name, "range": "A1:B4", "operation": "delete", "target": "T"}),
    );
    let struct_insert = call(
        "edit_structure",
        json!({"sheet": sheet_name, "range": "A2:A2", "operation": "insert_rows"}),
    );
    let struct_delete = call(
        "edit_structure",
        json!({"sheet": sheet_name, "range": "A2:A2", "operation": "delete_rows"}),
    );

    // Default sibling/isolated CELLAN_导出 export dir is ready out of the box:
    // Auto auto-runs in-workbook scripts, confirms disk-exporting scripts; Turbo runs both.
    assert!(app.ai_call_requires_confirmation_in_mode(&py_in_wb, AiExecutionMode::Confirm));
    assert!(!app.ai_call_requires_confirmation_in_mode(&py_in_wb, AiExecutionMode::Auto));
    assert!(!app.ai_call_requires_confirmation_in_mode(&py_in_wb, AiExecutionMode::Turbo));
    assert!(app.ai_call_requires_confirmation_in_mode(&py_export, AiExecutionMode::Auto));
    assert!(!app.ai_call_requires_confirmation_in_mode(&py_export, AiExecutionMode::Turbo));

    // With explicit custom /output override: policy remains identical (Auto confirms export, Turbo runs both)
    let out_dir = env.path("out_policy");
    std::fs::create_dir_all(&out_dir).unwrap();
    app.ai.set_sandbox_output_dir(app.doc_uid, Some(out_dir));
    assert!(!app.ai_call_requires_confirmation_in_mode(&py_in_wb, AiExecutionMode::Auto));
    assert!(app.ai_call_requires_confirmation_in_mode(&py_export, AiExecutionMode::Auto));
    assert!(!app.ai_call_requires_confirmation_in_mode(&py_export, AiExecutionMode::Turbo));

    // Non-destructive vs destructive workbook ops in Auto vs Turbo
    for non_destructive in [&set_cells, &sort_op, &comment_set, &chart_create, &struct_insert] {
        assert!(app.ai_call_requires_confirmation_in_mode(non_destructive, AiExecutionMode::Confirm));
        assert!(!app.ai_call_requires_confirmation_in_mode(non_destructive, AiExecutionMode::Auto));
        assert!(!app.ai_call_requires_confirmation_in_mode(non_destructive, AiExecutionMode::Turbo));
    }
    for destructive in [&clear_op, &dedup_op, &comment_del, &chart_delete, &struct_delete] {
        assert!(app.ai_call_requires_confirmation_in_mode(destructive, AiExecutionMode::Confirm));
        assert!(app.ai_call_requires_confirmation_in_mode(destructive, AiExecutionMode::Auto));
        assert!(!app.ai_call_requires_confirmation_in_mode(destructive, AiExecutionMode::Turbo));
    }
}

/// End-to-end test for `Auto` and `Turbo` modes with real subprocess Python execution,
/// live mode switching while a confirmation card is open, one-click undo preservation,
/// create-only `/output` enforcement, and AI panel width stability across modes.
#[test]
fn execution_modes_auto_turbo_live_switch_and_ui_width_stability() {
    use crate::ai_agent::AiExecutionMode;

    let final_text_event = |text: &str| {
        json!({"choices": [{"delta": {"content": text}, "finish_reason": "stop"}]})
    };

    let mut chat = MockAiSession::new("ai_exec_modes_e2e");
    let in_dir = chat.env.path("input_folder");
    let out_dir = chat.env.path("output_folder");
    std::fs::create_dir_all(&in_dir).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();
    std::fs::write(in_dir.join("1.png"), make_png(80, 60, [220, 80, 60])).unwrap();
    std::fs::write(out_dir.join("existing.xlsx"), b"DO_NOT_OVERWRITE").unwrap();

    let doc_uid = chat.app.doc_uid;
    chat.app.ai.add_sandbox_mount(doc_uid, in_dir);

    // ---- 1. Auto mode: in-workbook run_python executes with ZERO confirmation pauses ----
    chat.app.ai.cfg.execution_mode = AiExecutionMode::Auto;
    chat.app.start_ai_prompt("自动插入挂载目录中的图片并写文件名".into());
    let (s1, _req1) = chat.next_request_no_auto_confirm(10);
    respond_sse(
        s1,
        run_python_tool_event(
            "读取 /input 并写入工作表",
            r#"
files = list_files("/input", exts=["png"])
wb_set_cell(1, 1, files[0]["name"])
wb_insert_image(2, 1, files[0]["path"])
"#,
        ),
    );

    // Must complete directly to next LLM round WITHOUT pausing at confirmation!
    let (s2, req2) = chat.next_request_no_auto_confirm(20);
    assert!(chat.app.ai.pending_python.is_none());
    let tool_msg = req2["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap();
    let tool_json: JsonValue = serde_json::from_str(tool_msg["content"].as_str().unwrap()).unwrap();
    assert_eq!(tool_json["ok"], json!(true), "Auto run_python failed: {tool_json}");
    respond_sse(s2, final_text_event("Auto 模式已自动完成插图。"));
    chat.poll_until(10, |a| !a.ai.busy);

    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Text("1.png".into()));
    assert_eq!(chat.app.wb.sheet(0).pictures.len(), 1);

    // One-click AI undo still reverts everything cleanly in Auto mode!
    chat.app.undo_last_ai_change();
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Empty);
    assert!(chat.app.wb.sheet(0).pictures.is_empty());

    // ---- 2. Live switch Confirm -> Auto while confirmation card is open ----
    chat.app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
    chat.app.start_ai_prompt("在确认卡片打开时切至 Auto".into());
    let (s3, _) = chat.next_request_no_auto_confirm(10);
    respond_sse(
        s3,
        run_python_tool_event("写入标记", "wb_set_cell(1, 2, 'LIVE_AUTO_OK')"),
    );
    chat.poll_until(10, |a| a.ai.pending_python.is_some());

    // Switch to Auto live: must immediately approve & run without extra clicks!
    let ctx_clone = chat.ctx.clone();
    chat.app.set_ai_execution_mode(AiExecutionMode::Auto, &ctx_clone);
    assert!(chat.app.ai.pending_python.is_none());
    let (s4, _) = chat.next_request_no_auto_confirm(20);
    respond_sse(s4, final_text_event("实时切换 Auto 已继续执行。"));
    chat.poll_until(10, |a| !a.ai.busy);
    assert_eq!(
        chat.app.wb.sheet(0).value(0, 1),
        Value::Text("LIVE_AUTO_OK".into())
    );

    // ---- 3. Auto pauses on /output export; live switch Auto -> Turbo immediately runs it ----
    chat.app
        .ai
        .set_sandbox_output_dir(doc_uid, Some(out_dir.clone()));
    chat.app.start_ai_prompt("导出到 /output 并测试 Auto 拦截与 Turbo 放行".into());
    let (s5, _) = chat.next_request_no_auto_confirm(10);
    respond_sse(
        s5,
        run_python_tool_event(
            "导出报表到 /output",
            r#"
export_new_xlsx("report_auto_to_turbo.xlsx", {"Sheet1": [["指标", "值"], ["OK", 42]]})
"#,
        ),
    );
    // In Auto mode with /output mounted, export script MUST pause at confirmation!
    chat.poll_until(10, |a| a.ai.pending_python.is_some());

    // Live switch Auto -> Turbo immediately approves & runs!
    chat.app
        .set_ai_execution_mode(AiExecutionMode::Turbo, &ctx_clone);
    assert!(chat.app.ai.pending_python.is_none());
    let (s6, _) = chat.next_request_no_auto_confirm(20);
    respond_sse(s6, final_text_event("Turbo 模式已导出新文件。"));
    chat.poll_until(10, |a| !a.ai.busy);
    assert!(out_dir.join("report_auto_to_turbo.xlsx").exists());

    // ---- 4. Turbo mode runs export + destructive clear_contents with ZERO pauses,
    //         while create-only /output guard STILL blocks overwriting existing.xlsx! ----
    chat.app.start_ai_prompt("Turbo 全程自动执行并验证只新建保护".into());
    let (s7, _) = chat.next_request_no_auto_confirm(10);
    respond_sse(
        s7,
        run_python_tool_event(
            "尝试覆盖已有输出并写入新表",
            r#"
blocked = False
try:
    export_new_xlsx("existing.xlsx", {"S": [["pwn"]]})
except FileExistsError:
    blocked = True
export_new_xlsx("turbo_new.xlsx", {"S": [["blocked", blocked]]})
wb_set_cell(1, 3, "TURBO_CELL")
"#,
        ),
    );
    let (s8, req8) = chat.next_request_no_auto_confirm(20);
    let t8 = req8["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap();
    let t8_json: JsonValue = serde_json::from_str(t8["content"].as_str().unwrap()).unwrap();
    assert_eq!(t8_json["ok"], json!(true), "Turbo run_python failed: {t8_json}");

    // Follow up with destructive data_operation(clear_contents) -> zero confirmation in Turbo!
    let clear_args = json!({"sheet": chat.app.wb.sheet(0).name, "range": "C1:C1", "op": "clear_contents"}).to_string();
    respond_sse(
        s8,
        json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_clear",
                        "type": "function",
                        "function": {"name": "data_operation", "arguments": clear_args}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
    );
    let (s9, _) = chat.next_request_no_auto_confirm(10);
    respond_sse(s9, final_text_event("Turbo 全程免确认完成。"));
    chat.poll_until(10, |a| !a.ai.busy);

    assert_eq!(
        std::fs::read(out_dir.join("existing.xlsx")).unwrap(),
        b"DO_NOT_OVERWRITE"
    );
    assert!(out_dir.join("turbo_new.xlsx").exists());
    assert_eq!(chat.app.wb.sheet(0).value(0, 2), Value::Empty);

    // ---- 5. UI panel width stability across Confirm / Auto / Turbo ----
    chat.app.ai.open = true;
    let mut widths = Vec::new();
    for mode in AiExecutionMode::ALL {
        chat.app.ai.cfg.execution_mode = mode;
        for _ in 0..3 {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            };
            let _ = chat.ctx.run(raw, |ctx| {
                chat.app.draw_ai_panel(ctx);
            });
            widths.push(chat.app.ai.ai_panel_rect.expect("ai_panel_rect").width());
        }
    }
    let min_w = widths.iter().copied().fold(f32::INFINITY, f32::min);
    let max_w = widths.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    assert!(
        (max_w - min_w) <= 1.0,
        "AI panel width drifted across execution modes: {widths:?}"
    );
}

/// Verifies single-file read-only attachments (`/files/<name>`):
/// - `list_files()` defaults to `/files` when only single files are attached
/// - `read_table`, `image_info`, `wb_insert_image`, and `pathlib.Path` work on attached files
/// - Unattached sibling files in the same host folder are 100% invisible and inaccessible
/// - Zero host parent directory path leaks in sandbox stdout/errors or LLM context prompt.
#[test]
fn single_file_readonly_mount_and_sibling_isolation() {
    let env = TestEnv::new("sbx_single_file_mount");
    let host_dir = env.path("secret_parent_vault");
    std::fs::create_dir_all(&host_dir).unwrap();

    let xlsx_file = host_dir.join("sales.xlsx");
    let png_file = host_dir.join("photo.png");
    let sibling_secret = host_dir.join("sibling_secret.txt");

    let mut src_wb = Workbook::new_blank();
    src_wb.sheets[0].name = "明细".into();
    src_wb.sheets[0].set(0, 0, Cell { value: Value::Text("品名".into()), formula: None });
    src_wb.sheets[0].set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
    src_wb.sheets[0].set(1, 0, Cell { value: Value::Text("红茶".into()), formula: None });
    src_wb.sheets[0].set(1, 1, Cell { value: Value::Number(320.5), formula: None });
    sheetcore::xlsx::save_atomic(&xlsx_file, &src_wb).unwrap();
    std::fs::write(&png_file, make_png(64, 48, [30, 140, 210])).unwrap();
    std::fs::write(&sibling_secret, "TOP_SECRET_SIBLING_DATA").unwrap();

    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.ai.add_sandbox_mount(app.doc_uid, xlsx_file.clone());
    app.ai.add_sandbox_mount(app.doc_uid, png_file.clone());
    assert_eq!(app.ai.mount_hint_stats.table_count, 1);
    assert_eq!(app.ai.mount_hint_stats.image_count, 1);

    let ctx_prompt = app.ai.sandbox_context_prompt();
    assert!(ctx_prompt.contains("/files/sales.xlsx"), "{ctx_prompt}");
    assert!(ctx_prompt.contains("/files/photo.png"), "{ctx_prompt}");
    assert_no_host_path_leak(
        &ctx_prompt,
        &[&host_dir.to_string_lossy(), "secret_parent_vault", "sibling_secret"],
        "sandbox_context_prompt for single files",
    );

    let mounts = mount_specs_from_paths(&app.ai.sandbox_mounts);
    let mut bridge = WorkbookBridge::from_app(&app, &mounts, None).unwrap();
    let mut cfg = SandboxConfig::new(
        r##"
from pathlib import Path

default_list = list_files()
root_list = list_files('/', include_dirs=True)
tbl = read_table('/files/sales.xlsx')
info = image_info('/files/photo.png')
wb_set_cell(1, 1, tbl['rows'][1][0])
wb_set_cell(1, 2, tbl['rows'][1][1])
wb_insert_image(2, 2, '/files/photo.png')

# Sibling file in the same host directory must NOT exist or be readable
sib_exists = Path('/files/sibling_secret.txt').exists()
sib_err = None
try:
    read_text('/files/sibling_secret.txt')
except Exception as e:
    sib_err = type(e).__name__ + ': ' + str(e)

# Treating single file as a directory must fail cleanly
child_err = None
try:
    list_files('/files/sales.xlsx')
except Exception as e:
    child_err = type(e).__name__

# Attempting write on read-only file must fail
write_err = None
try:
    Path('/files/sales.xlsx').write_text('hack')
except Exception as e:
    write_err = type(e).__name__

{
    'default_names': [f['name'] for f in default_list],
    'root_paths': [f['path'] for f in root_list],
    'img_w': info['width'],
    'sib_exists': sib_exists,
    'sib_err': sib_err,
    'child_err': child_err,
    'write_err': write_err,
}
"##,
    );
    cfg.input_mounts = mounts;
    let res = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap();
    let names: Vec<&str> = res.value["default_names"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["photo.png", "sales.xlsx"]);
    assert_eq!(res.value["img_w"], 64);
    assert_eq!(res.value["sib_exists"], false);
    assert!(res.value["sib_err"].is_string(), "{:?}", res.value);
    assert!(res.value["child_err"].is_string(), "{:?}", res.value);
    assert!(res.value["write_err"].is_string(), "{:?}", res.value);
    assert_no_host_path_leak(
        &res.value.to_string(),
        &[&host_dir.to_string_lossy(), "secret_parent_vault"],
        "single-file sandbox output",
    );

    bridge.into_patch().commit_to_app(&mut app).unwrap();
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("红茶".into()));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(320.5));
    assert_eq!(app.wb.sheet(0).pictures.len(), 1);
}

/// Verifies pasting local Windows paths directly into chat (quoted, unquoted with spaces,
/// CJK-glued, and explicit export cues) automatically attaches read-only inputs / custom export
/// dir and rewrites the outgoing LLM wire prompt & history so ZERO host paths leak remotely,
/// while leaving Excel column ranges (`A:C`), URLs, and non-existent typos untouched.
#[test]
fn pasted_paths_auto_attach_export_cue_and_zero_host_leak_in_llm_request() {
    let final_text_event = |text: &str| {
        json!({"choices": [{"delta": {"content": text}, "finish_reason": "stop"}]})
    };

    let mut chat = MockAiSession::new("ai_pasted_paths_e2e");
    let root = chat.env.path("private_paste_root");
    let dir_a = root.join("1");
    let dir_b = root.join("图库B");
    let dir_spaced = root.join("2026 Q1 报表");
    let file_xlsx = dir_spaced.join("销售 明细.xlsx");
    let custom_out = root.join("新导出目录"); // intentionally does NOT exist yet (parent exists!)
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::create_dir_all(&dir_spaced).unwrap();
    sheetcore::xlsx::save_atomic(&file_xlsx, &Workbook::new_blank()).unwrap();
    std::fs::write(dir_a.join("p1.png"), make_png(20, 20, [200, 50, 50])).unwrap();

    // Non-existent sibling `123` right next to existing `1` must NOT falsely match `1`.
    let fake_123 = root.join("123");
    let user_prompt = format!(
        "请读取 \"{}\" 和 {} 的内容，再把{}里的图插入 A:C 列（参考 https://example.com/a，忽略 {}），最后导出到 \"{}\"",
        dir_a.display(),
        file_xlsx.display(),
        dir_b.display(),
        fake_123.display(),
        custom_out.display(),
    );

    chat.app.start_ai_prompt(user_prompt.clone());
    let (stream1, body1) = chat.next_request_no_auto_confirm(10);

    // 1. Visible user bubble preserves what the user typed
    assert_eq!(chat.app.ai.messages[0].content, user_prompt);

    // 2. Host automatically attached both dirs + single file, and set custom output dir
    assert_eq!(chat.app.ai.sandbox_mounts.len(), 3);
    assert_eq!(chat.app.ai.sandbox_output_dir.as_ref(), Some(&custom_out));

    // 3. Outgoing LLM prompt rewrote all real paths to virtual paths & preserved A:C / URL / fake_123 untouched
    let msgs1 = body1["messages"].as_array().unwrap();
    let wire_user = msgs1.last().unwrap()["content"].as_str().unwrap();
    assert!(wire_user.contains("/input"), "{wire_user}");
    assert!(wire_user.contains("/files/销售 明细.xlsx"), "{wire_user}");
    assert!(wire_user.contains("/input_2"), "{wire_user}");
    assert!(wire_user.contains("/output"), "{wire_user}");
    assert!(wire_user.contains("A:C"), "{wire_user}");
    assert!(wire_user.contains("https://example.com/a"), "{wire_user}");
    let fake_123_str = fake_123.to_string_lossy().to_string();
    assert!(
        wire_user.contains(&fake_123_str),
        "non-existent typo must not be truncated to existing `1`: {wire_user}"
    );
    let wire_without_fake = wire_user.replace(&fake_123_str, "");

    // None of the matched real host roots/paths leak in the outgoing user prompt or system prompt
    let system_str = msgs1[0]["content"].as_str().unwrap();
    assert_no_host_path_leak(
        system_str,
        &[
            &root.to_string_lossy(),
            &dir_a.to_string_lossy(),
            &dir_b.to_string_lossy(),
            &dir_spaced.to_string_lossy(),
            &custom_out.to_string_lossy(),
            "private_paste_root",
            "新导出目录",
        ],
        "system prompt after pasted path ingest",
    );
    for matched_real in [
        root.to_string_lossy().to_string(),
        dir_a.to_string_lossy().to_string(),
        dir_b.to_string_lossy().to_string(),
        file_xlsx.to_string_lossy().to_string(),
        custom_out.to_string_lossy().to_string(),
    ] {
        assert!(
            !wire_without_fake.contains(&matched_real),
            "wire prompt leaked matched host path `{matched_real}`: {wire_user}"
        );
    }

    respond_sse(stream1, final_text_event("已收到并完成分析。"));
    chat.poll_until(10, |a| !a.ai.busy);

    // 4. Follow-up turn's wire_history also keeps virtual paths, never raw host paths
    chat.app.start_ai_prompt("继续下一步".into());
    let (stream2, body2) = chat.next_request_no_auto_confirm(10);
    let hist_user = body2["messages"].as_array().unwrap()[1]["content"]
        .as_str()
        .unwrap();
    assert!(hist_user.contains("/input") && hist_user.contains("/output"), "{hist_user}");
    assert!(
        !hist_user.replace(&fake_123_str, "").contains(&dir_a.to_string_lossy().to_string()),
        "{hist_user}"
    );
    respond_sse(stream2, final_text_event("好的。"));
    chat.poll_until(10, |a| !a.ai.busy);
}

/// Verifies default sibling `CELLAN_导出` folder end-to-end:
/// - Lazily created: in-workbook scripts do NOT create an empty `CELLAN_导出` folder
/// - First `export_new_xlsx` in `Auto` mode asks for confirmation (showing sibling `CELLAN_导出`)
/// - Upon confirmation, lazily creates `<wb_dir>/CELLAN_导出/<file>.xlsx` and attaches an exported-file card
/// - Re-exporting the same filename in `Turbo` mode is still blocked by Create-Only (`FileExistsError`).
#[test]
fn default_sibling_export_dir_lazy_creation_create_only_and_exported_file_card() {
    use crate::ai_agent::AiExecutionMode;

    fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
        for s in shapes {
            match s {
                egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                _ => {}
            }
        }
    }

    let final_text_event = |text: &str| {
        json!({"choices": [{"delta": {"content": text}, "finish_reason": "stop"}]})
    };

    let mut chat = MockAiSession::new("ai_default_sibling_export");
    let proj_dir = chat.env.path("财务季度项目");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let wb_path = proj_dir.join("Q1预算.xlsx");
    sheetcore::xlsx::save_atomic(&wb_path, &chat.app.wb).unwrap();
    chat.app.wb.path = Some(wb_path);
    assert!(chat.app.ai.sandbox_output_dir.is_none());

    let expected_export_dir = proj_dir.join("CELLAN_导出");
    assert_eq!(
        chat.app.effective_ai_output_dir(),
        Some((expected_export_dir.clone(), false))
    );
    assert!(!expected_export_dir.exists());

    // 1. In-workbook script in Auto mode runs with zero confirmation and does NOT create CELLAN_导出
    chat.app.ai.cfg.execution_mode = AiExecutionMode::Auto;
    chat.app.start_ai_prompt("在 A1 写入汇总标题".into());
    let (s1, _) = chat.next_request_no_auto_confirm(10);
    respond_sse(
        s1,
        run_python_tool_event("写入标题", "wb_set_cell(1, 1, 'Q1汇总')\n'ok'\n"),
    );
    let (s2, _) = chat.next_request_no_auto_confirm(25);
    respond_sse(s2, final_text_event("已写入。"));
    chat.poll_until(10, |a| !a.ai.busy);
    assert_eq!(chat.app.wb.sheet(0).value(0, 0), Value::Text("Q1汇总".into()));
    assert!(
        !expected_export_dir.exists(),
        "lazy export dir must NOT be created by read-only/in-workbook scripts"
    );

    // 2. Exporting script in Auto mode pauses for confirmation, then lazily creates CELLAN_导出/部门汇总.xlsx
    chat.app.start_ai_prompt("把汇总表导出成独立 xlsx".into());
    let (s3, _) = chat.next_request_no_auto_confirm(10);
    respond_sse(
        s3,
        run_python_tool_event(
            "导出部门汇总文件",
            "export_new_xlsx('部门汇总.xlsx', {'汇总': [['部门', '金额'], ['华东', 880]]})\n",
        ),
    );
    chat.poll_until(10, |a| a.ai.pending_python.is_some());
    assert!(!expected_export_dir.exists(), "must not create dir before user confirms");

    // Verify confirmation card mentions sibling CELLAN_导出
    chat.app.ai.open = true;
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1440.0, 900.0),
        )),
        ..Default::default()
    };
    let confirm_out = chat.ctx.run(raw.clone(), |ctx| chat.app.draw_ai_panel(ctx));
    let mut confirm_texts = Vec::new();
    for cs in &confirm_out.shapes {
        collect_texts(std::slice::from_ref(&cs.shape), &mut confirm_texts);
    }
    let confirm_joined = confirm_texts.join("\n");
    assert!(confirm_joined.contains("工作簿同级 CELLAN_导出"), "{confirm_joined}");

    // Approve export
    let ctx_clone = chat.ctx.clone();
    chat.app.answer_ai_confirmation(true, &ctx_clone);
    let (s4, _) = chat.next_request_no_auto_confirm(25);
    respond_sse(s4, final_text_event("已为您导出部门汇总表。"));
    chat.poll_until(10, |a| !a.ai.busy);

    let exported_file = expected_export_dir.join("部门汇总.xlsx");
    assert!(exported_file.exists(), "default sibling CELLAN_导出 file should be created");
    let orig_bytes = std::fs::read(&exported_file).unwrap();
    let loaded = sheetcore::xlsx::load(&exported_file).unwrap();
    assert_eq!(loaded.sheets[0].get(1, 1).unwrap().value, Value::Number(880.0));

    // Exported file card is attached to assistant message and renders with zero panel width drift
    let last_msg = chat.app.ai.messages.last().unwrap();
    assert_eq!(last_msg.exported_files.len(), 1);
    assert_eq!(last_msg.exported_files[0].display_name, "部门汇总.xlsx");
    assert_eq!(last_msg.exported_files[0].host_path, exported_file);

    let mut base_w = None;
    let mut card_out = None;
    for _ in 0..3 {
        card_out = Some(chat.ctx.run(raw.clone(), |ctx| {
            chat.app.draw_ai_panel(ctx);
            let w = 1440.0 - ctx.available_rect().right();
            let exp = *base_w.get_or_insert(w);
            assert!((w - exp).abs() < 0.01, "exported file card drifted panel width");
        }));
    }
    let mut card_texts = Vec::new();
    for cs in &card_out.unwrap().shapes {
        collect_texts(std::slice::from_ref(&cs.shape), &mut card_texts);
    }
    let card_joined = card_texts.join("\n");
    assert!(card_joined.contains("已导出 1 个文件"), "{card_joined}");
    assert!(card_joined.contains("部门汇总.xlsx"), "{card_joined}");
    assert!(card_joined.contains("打开") && card_joined.contains("文件夹"), "{card_joined}");

    // 3. Re-exporting the same filename in Turbo mode still enforces Create-Only (never overwrites!)
    chat.app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
    chat.app.start_ai_prompt("再次导出同名文件测试保护".into());
    let (s5, _) = chat.next_request_no_auto_confirm(10);
    respond_sse(
        s5,
        run_python_tool_event(
            "尝试覆盖已有导出文件",
            "export_new_xlsx('部门汇总.xlsx', {'汇总': [['覆盖', 0]]})\n",
        ),
    );
    let (s6, body6) = chat.next_request_no_auto_confirm(25);
    let tool_obs = body6["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(tool_obs.contains("create-only") || tool_obs.contains("FileExistsError"), "{tool_obs}");
    assert_eq!(
        std::fs::read(&exported_file).unwrap(),
        orig_bytes,
        "Create-Only must preserve existing exported file bytes"
    );
    respond_sse(s6, final_text_event("文件已存在，未覆盖。"));
    chat.poll_until(10, |a| !a.ai.busy);
}

// =========================================================================
// 4. Parent-Side OsCall, Warm MontyRepl Session, Parallel Batch Image Prep,
//    Streaming Header Inspection, and Error Steering Verification Suite
// =========================================================================

fn make_bmp(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
    let mut cur = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut cur, image::ImageFormat::Bmp)
        .expect("encode bmp");
    cur.into_inner()
}

/// Verifies core security & reliability invariants for parent-side `OsCall`:
/// 1. Static/wire invariants: `worker.rs` never touches `std::fs`/`ReadOnlyMounts`/`MountSpec`/
///    `monty_fs`, and `StartRequest` / `ExecRequest` carry zero host paths.
/// 2. Escaping Windows NTFS junctions (`mklink /J`) and file symlinks are blocked across
///    `list_files`, `os.walk`, `Path.rglob`, `os.listdir`, `open`, and `Path.read_text`.
/// 3. Unmounted reads (`Path("/secret.txt").read_text()`, `open("/secret.txt")`, `list_files("/secret")`,
///    `list_files("/output")`, traversal `Path("/input/../secret.txt").exists()`) raise `PermissionError`,
///    while clean existence probes (`os.path.exists("/files")`, `Path("/files").exists()`,
///    `os.path.exists("/output")`, `list_files("/files")` with no single files) succeed (`False`/`[]`).
/// 4. Progress heartbeats during parent-side `OsCall` (`os.walk`/`Path.rglob`/`os.listdir`) and
///    host `list_files` survive a tight `idle_timeout_ms` without false idle kills.
#[test]
fn security_zero_fs_worker_parent_os_calls_heartbeats_junctions_and_unmounted_probes() {
    use super::protocol::{ParentMsg, StartRequest};

    // 1. Static zero-filesystem invariant on `worker.rs` (non-comment code lines only)
    let worker_src = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("ai_sandbox")
            .join("worker.rs"),
    )
    .expect("read worker.rs");
    let worker_code: String = worker_src
        .lines()
        .map(|line| {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                ""
            } else {
                line.split("//").next().unwrap_or("")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    for forbidden in [
        "std::fs",
        "ReadOnlyMounts",
        "MountSpec",
        "monty_fs",
        "CreateOnlyOutputDir",
        "OpenOptions",
    ] {
        assert!(
            !worker_code.contains(forbidden),
            "SECURITY VIOLATION: worker.rs must stay zero-filesystem and never reference `{forbidden}`"
        );
    }

    // Wire-protocol invariant: `StartRequest` and `ExecRequest` contain no mount/host paths.
    let start_json = serde_json::to_value(ParentMsg::Start(StartRequest {
        code: "1 + 1".into(),
        limits: SandboxLimits::default(),
        host_functions: vec!["list_files".into()],
    }))
    .unwrap();
    let exec_json = serde_json::to_value(ParentMsg::Exec(ExecRequest {
        code: "1 + 1".into(),
        limits: SandboxLimits::default(),
        host_functions: vec!["list_files".into()],
        capture_checkpoint: true,
    }))
    .unwrap();
    for (label, wire) in [("Start", &start_json), ("Exec", &exec_json)] {
        let s = wire.to_string();
        assert!(
            !s.contains("input_mounts") && !s.contains("host_path") && !s.contains("output_dir"),
            "SECURITY VIOLATION: {label} wire frame must never carry mount/host paths: {s}"
        );
    }

    // 2. Build a multi-subdir directory tree + adjacent outside secret + escaping NTFS junction/symlink
    let env = TestEnv::new("sbx_parent_oscall_audit");
    let root = env.path("vault_parent_root");
    let mounted = root.join("safe_input_tree");
    std::fs::create_dir_all(&mounted).unwrap();
    let outside_secret = root.join("secret.txt");
    std::fs::write(&outside_secret, "OUTSIDE_SECRET_PAYLOAD_777").unwrap();
    std::fs::write(mounted.join("hello.txt"), "hello-from-parent-oscall").unwrap();

    // 12 subdirs x 16 files = 192 files so scans exercise heartbeat ticks (>64 entries)
    for d in 0..12u32 {
        let sub = mounted.join(format!("dir_{d:02}"));
        std::fs::create_dir_all(&sub).unwrap();
        for f in 0..16u32 {
            std::fs::write(sub.join(format!("item_{f:02}.txt")), format!("d{d}-f{f}")).unwrap();
        }
    }

    #[cfg(windows)]
    let junction_ok = create_ntfs_junction(&mounted.join("escape_junc"), &root);
    #[cfg(not(windows))]
    let junction_ok = false;

    #[cfg(windows)]
    let file_sym_ok =
        std::os::windows::fs::symlink_file(&outside_secret, mounted.join("escape_sym.txt")).is_ok();
    #[cfg(not(windows))]
    let file_sym_ok = false;

    let mounts = mount_specs_from_paths(&[mounted.clone()]);
    let forbidden_leaks = [
        root.to_string_lossy().into_owned(),
        mounted.to_string_lossy().into_owned(),
        "vault_parent_root".to_owned(),
        "safe_input_tree".to_owned(),
        "OUTSIDE_SECRET_PAYLOAD_777".to_owned(),
    ];
    let leak_refs: Vec<&str> = forbidden_leaks.iter().map(String::as_str).collect();

    // Part A: Junction/symlink blocking + unmounted probes + parent-side open/os.walk/rglob
    {
        let wb = Workbook::new_blank();
        let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &mounts, None).unwrap();
        let script = format!(
            r##"
import os
from pathlib import Path

def must_perm_err(fn, label):
    try:
        fn()
    except PermissionError as e:
        return f"{{label}}={{e}}"
    except Exception as e:
        raise AssertionError(f"{{label}}: expected PermissionError, got {{type(e).__name__}}: {{e}}")
    raise AssertionError(f"{{label}}: unexpectedly succeeded")

# Clean unmounted existence probes & empty /files listing
probes = {{
    "os_exists_files": os.path.exists("/files"),
    "os_isdir_files": os.path.isdir("/files"),
    "path_exists_files": Path("/files").exists(),
    "os_exists_output": os.path.exists("/output"),
    "path_exists_output": Path("/output").exists(),
    "os_exists_input2": os.path.exists("/input_2"),
    "list_files_empty": list_files("/files"),
}}

# Valid parent-side open(), os.listdir(), os.walk(), Path.rglob(), list_files()
with open("/input/hello.txt", "r") as fh:
    open_text = fh.read()

top_entries = sorted(os.listdir("/input"))
walk_files = []
for cur, dirs, files in os.walk("/input"):
    for fn in files:
        walk_files.append(cur.rstrip("/") + "/" + fn)

rglob_txts = sorted(str(p) for p in Path("/input").rglob("*.txt"))
host_listed = list_files("/input", recursive=True, exts=["txt"])

# Unmounted reads & traversal probes MUST still raise PermissionError
perm_logs = [
    must_perm_err(lambda: Path("/secret.txt").read_text(), "path_secret_read"),
    must_perm_err(lambda: open("/secret.txt", "r"), "open_secret"),
    must_perm_err(lambda: list_files("/secret"), "list_secret"),
    must_perm_err(lambda: list_files("/output"), "list_output"),
    must_perm_err(lambda: Path("/input/../secret.txt").read_text(), "trav_read"),
    must_perm_err(lambda: Path("/input/../secret.txt").exists(), "trav_path_exists"),
    must_perm_err(lambda: os.path.exists("/input/../secret.txt"), "trav_os_exists"),
]

if {junction_flag}:
    perm_logs.append(must_perm_err(lambda: open("/input/escape_junc/secret.txt", "r"), "junc_open"))
    perm_logs.append(must_perm_err(lambda: Path("/input/escape_junc/secret.txt").read_text(), "junc_read"))
    # CPython/Monty os.walk & Path.rglob return empty when root is blocked/non-traversable
    junc_walk_res = list(os.walk("/input/escape_junc"))
    assert junc_walk_res == [], f"junc_walk leaked entries: {{junc_walk_res}}"
    junc_rglob_res = list(Path("/input/escape_junc").rglob("*"))
    assert junc_rglob_res == [], f"junc_rglob leaked entries: {{junc_rglob_res}}"
    perm_logs.append(must_perm_err(lambda: os.listdir("/input/escape_junc"), "junc_listdir"))
    perm_logs.append(must_perm_err(lambda: list_files("/input/escape_junc"), "junc_list_files"))
    perm_logs.append(must_perm_err(lambda: read_text("/input/escape_junc/secret.txt"), "junc_host_read"))

if {sym_flag}:
    perm_logs.append(must_perm_err(lambda: open("/input/escape_sym.txt", "r"), "sym_open"))
    perm_logs.append(must_perm_err(lambda: Path("/input/escape_sym.txt").read_text(), "sym_read"))
    perm_logs.append(must_perm_err(lambda: read_text("/input/escape_sym.txt"), "sym_host_read"))

{{
    "probes": probes,
    "open_text": open_text,
    "has_dir_00": "dir_00" in top_entries,
    "walk_count": len(walk_files),
    "walk_leaked_secret": any("secret.txt" in p for p in walk_files),
    "rglob_count": len(rglob_txts),
    "rglob_leaked_secret": any("secret.txt" in p for p in rglob_txts),
    "host_count": len(host_listed),
    "host_leaked_secret": any("secret.txt" in e["path"] for e in host_listed),
    "perm_logs": perm_logs,
}}
"##,
            junction_flag = if junction_ok { "True" } else { "False" },
            sym_flag = if file_sym_ok { "True" } else { "False" },
        );

        let mut cfg = SandboxConfig::new(script);
        cfg.input_mounts = mounts.clone();
        let res = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new())
            .expect("parent OsCall & probe audit script must succeed");
        let v = &res.value;
        assert_eq!(v["probes"]["os_exists_files"], json!(false));
        assert_eq!(v["probes"]["os_isdir_files"], json!(false));
        assert_eq!(v["probes"]["path_exists_files"], json!(false));
        assert_eq!(v["probes"]["os_exists_output"], json!(false));
        assert_eq!(v["probes"]["path_exists_output"], json!(false));
        assert_eq!(v["probes"]["os_exists_input2"], json!(false));
        assert_eq!(v["probes"]["list_files_empty"], json!([]));
        assert_eq!(v["open_text"], json!("hello-from-parent-oscall"));
        assert_eq!(v["has_dir_00"], json!(true));
        assert!(v["walk_count"].as_u64().unwrap() >= 193);
        assert_eq!(v["walk_leaked_secret"], json!(false));
        assert!(v["rglob_count"].as_u64().unwrap() >= 193);
        assert_eq!(v["rglob_leaked_secret"], json!(false));
        assert_eq!(v["host_count"], json!(193));
        assert_eq!(v["host_leaked_secret"], json!(false));
        assert!(res.stats.os_calls > 0, "expected parent-serviced os_calls > 0");
        assert_no_host_path_leak(&v.to_string(), &leak_refs, "parent OsCall audit output");
        assert_no_host_path_leak(&res.stdout, &leak_refs, "parent OsCall audit stdout");
    }

    // Part B: Progress heartbeats from parent-side `os.walk` / `Path.rglob` / `os.listdir`
    // AND host `list_files` survive a tight `idle_timeout_ms`!
    {
        let progress = Arc::new(SandboxProgress::new());
        let wb = Workbook::new_blank();
        let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &mounts, None)
            .unwrap()
            .with_progress(Arc::clone(&progress));

        let mut cfg = SandboxConfig::new(
            r#"
import os
import time
from pathlib import Path

t0 = time.time()
rounds = 0
total_seen = 0
while time.time() - t0 < 0.45:
    for _cur, _dirs, files in os.walk("/input"):
        total_seen += len(files)
    total_seen += len(list(Path("/input").rglob("*.txt")))
    total_seen += len(os.listdir("/input"))
    total_seen += len(list_files("/input", recursive=True, exts=["txt"]))
    rounds += 1
{"rounds": rounds, "total_seen": total_seen}
"#,
        );
        cfg.input_mounts = mounts;
        cfg.progress = Some(Arc::clone(&progress));
        cfg.limits.idle_timeout_ms = 220;
        cfg.limits.wall_timeout_ms = 15_000;
        cfg.limits.max_feed_duration_ms = 15_000;
        cfg.limits.max_turn_duration_ms = 15_000;

        let t0 = Instant::now();
        let res = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new())
            .expect("active os.walk/rglob/listdir/list_files heartbeats must survive short idle_timeout_ms");
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(400),
            "expected heartbeat run > idle_timeout_ms (220ms), got {elapsed:?}"
        );
        assert!(res.value["rounds"].as_u64().unwrap() >= 1);
        assert!(res.stats.os_calls > 0);
        assert!(
            progress.last_activity_ms() >= 250,
            "progress heartbeat should advance past idle_timeout_ms, got {}ms",
            progress.last_activity_ms()
        );
    }

    assert_eq!(
        std::fs::read_to_string(&outside_secret).unwrap(),
        "OUTSIDE_SECRET_PAYLOAD_777"
    );
}

/// Verifies warm `SandboxSession` (`MontyRepl`) lifecycle invariants:
/// - Variables, helper functions, and `import os` persist across multiple `exec` calls on the same worker PID.
/// - A `ScriptError` keeps the session alive (`is_alive() == true`) and leaves the workbook untouched.
/// - Idle wait between turns longer than the previous `idle_timeout_ms` never triggers a stray watchdog kill.
/// - A `Timeout` (`TimeoutKind::Turn`) or `Cancelled` kills the worker cleanly (`!is_alive()`, PID dead).
/// - Dropping a live `SandboxSession` terminates the worker cleanly with zero orphan processes.
#[test]
fn warm_sandbox_session_persistence_error_recovery_timeouts_cancel_and_zero_orphans() {
    let env = TestEnv::new("sbx_warm_session_audit");
    let in_dir = env.path("warm_inputs");
    std::fs::create_dir_all(&in_dir).unwrap();
    std::fs::write(in_dir.join("note.txt"), "warm-session-ok").unwrap();

    let mounts = mount_specs_from_paths(&[in_dir.clone()]);
    let limits = SandboxLimits::default();

    let mut session = SandboxSession::spawn(mounts.clone(), limits.max_process_memory_bytes)
        .expect("spawn warm SandboxSession");
    assert!(session.is_alive());
    assert!(session.mounts_match(&mounts));
    assert!(!session.mounts_match(&[]));

    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // 1. Exec #1: import `os`, define persistent variable & function, read mounted file
    let mut cfg1 = SandboxConfig::new(
        r#"
import os
from pathlib import Path

acc = 40
def add_bonus(x):
    return x + 2

{"note": Path("/input/note.txt").read_text(), "acc": acc}
"#,
    );
    cfg1.input_mounts = mounts.clone();
    let res1 = session
        .exec(&cfg1, &mut NoopHost, &SandboxCancel::new())
        .expect("exec #1 should succeed");
    assert_eq!(res1.value, json!({"note": "warm-session-ok", "acc": 40}));
    let pid1 = res1.stats.worker_pid.expect("worker_pid");
    assert_ne!(pid1, std::process::id());
    assert!(session.is_alive());
    assert!(is_process_alive(pid1));

    // 2. Exec #2: reuse `os`, `acc`, and `add_bonus` WITHOUT re-importing or redefining
    let mut cfg2 = SandboxConfig::new(
        r#"
joined = os.path.join("/input", "note.txt")
acc = add_bonus(acc)
{"joined": joined, "acc": acc}
"#,
    );
    cfg2.input_mounts = mounts.clone();
    let res2 = session
        .exec(&cfg2, &mut NoopHost, &SandboxCancel::new())
        .expect("exec #2 should reuse warm REPL state");
    assert_eq!(res2.value, json!({"joined": "/input/note.txt", "acc": 42}));
    assert_eq!(res2.stats.worker_pid, Some(pid1), "must reuse exact same warm worker PID");
    assert!(session.is_alive());

    // 3. Exec #3: recoverable ScriptError keeps session alive AND leaves workbook 100% untouched
    let mut err_bridge = WorkbookBridge::from_app(&app, &mounts, None).unwrap();
    let mut cfg3 = SandboxConfig::new(
        r#"
wb_set_cell(1, 1, "MUST_NOT_COMMIT")
acc += 100
1 / 0
"#,
    );
    cfg3.input_mounts = mounts.clone();
    cfg3.limits.idle_timeout_ms = 140;
    let err3 = session
        .exec(&cfg3, &mut err_bridge, &SandboxCancel::new())
        .expect_err("ZeroDivisionError must fail as ScriptError");
    assert!(
        matches!(err3, SandboxError::ScriptError { .. }),
        "expected ScriptError, got: {err3:?}"
    );
    assert!(err3.to_string().contains("ZeroDivisionError"), "{err3}");
    assert!(session.is_alive(), "warm session must remain alive after recoverable ScriptError");
    assert!(is_process_alive(pid1));
    // Discard failed bridge; live workbook must remain completely untouched
    drop(err_bridge);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);

    // 4. Sitting idle between execs LONGER than cfg3's idle_timeout_ms (140ms) must NOT kill warm worker!
    std::thread::sleep(Duration::from_millis(260));
    assert!(session.is_alive());
    assert!(is_process_alive(pid1));

    let mut ok_bridge = WorkbookBridge::from_app(&app, &mounts, None).unwrap();
    let mut cfg4 = SandboxConfig::new(
        r#"
wb_set_cell(1, 1, acc)
wb_set_cell(1, 2, os.path.basename("/input/note.txt"))
{"acc": acc, "base": os.path.basename("/input/note.txt")}
"#,
    );
    cfg4.input_mounts = mounts.clone();
    let res4 = session
        .exec(&cfg4, &mut ok_bridge, &SandboxCancel::new())
        .expect("exec #4 must succeed on same warm worker after ScriptError + idle gap");
    assert_eq!(res4.stats.worker_pid, Some(pid1));
    assert_eq!(res4.value["base"], json!("note.txt"));
    ok_bridge.into_patch().commit_to_app(&mut app).unwrap();
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("note.txt".into()));

    // 5. Timeout (Turn) kills worker cleanly and marks session dead
    let mut cfg5 = SandboxConfig::new("while True:\n    pass\n");
    cfg5.input_mounts = mounts.clone();
    cfg5.limits.max_turn_duration_ms = 80;
    cfg5.limits.max_feed_duration_ms = 5_000;
    cfg5.limits.wall_timeout_ms = 5_000;
    cfg5.limits.idle_timeout_ms = 5_000;
    let err5 = session
        .exec(&cfg5, &mut NoopHost, &SandboxCancel::new())
        .expect_err("infinite loop must time out");
    assert!(
        matches!(
            err5,
            SandboxError::Timeout {
                kind: TimeoutKind::Turn | TimeoutKind::Feed,
                ..
            }
        ),
        "expected Timeout(Turn/Feed), got: {err5:?}"
    );
    assert!(!session.is_alive(), "session must be marked dead after Timeout");
    assert!(!is_process_alive(pid1), "timed-out worker pid {pid1} must be dead");
    // Follow-up exec on dead session fails cleanly
    let dead_err = session
        .exec(&SandboxConfig::new("1 + 1"), &mut NoopHost, &SandboxCancel::new())
        .expect_err("dead session must refuse further exec");
    assert!(matches!(dead_err, SandboxError::WorkerFailed { .. }));

    // 6. Mid-run Cancelled kills warm worker cleanly with zero orphan process
    let mut session2 = SandboxSession::spawn(mounts.clone(), limits.max_process_memory_bytes)
        .expect("spawn session2");
    let pid2 = session2
        .exec(&SandboxConfig::new("1 + 1"), &mut NoopHost, &SandboxCancel::new())
        .unwrap()
        .stats
        .worker_pid
        .unwrap();
    assert!(is_process_alive(pid2));

    let cancel = SandboxCancel::new();
    let cancel_bg = cancel.clone();
    let trigger = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        cancel_bg.cancel();
    });
    let mut cancel_cfg = SandboxConfig::new("while True:\n    pass\n");
    cancel_cfg.limits.max_turn_duration_ms = 20_000;
    cancel_cfg.limits.max_feed_duration_ms = 20_000;
    cancel_cfg.limits.wall_timeout_ms = 20_000;
    let cancel_err = session2
        .exec(&cancel_cfg, &mut NoopHost, &cancel)
        .expect_err("cancelled exec must fail");
    trigger.join().unwrap();
    assert!(matches!(cancel_err, SandboxError::Cancelled), "got: {cancel_err:?}");
    assert!(!session2.is_alive());
    assert!(!is_process_alive(pid2), "cancelled worker pid {pid2} must be dead");

    // 7. Dropping a healthy warm SandboxSession leaves zero orphan processes
    let mut session3 = SandboxSession::spawn(mounts, limits.max_process_memory_bytes)
        .expect("spawn session3");
    let pid3 = session3
        .exec(&SandboxConfig::new("2 + 3"), &mut NoopHost, &SandboxCancel::new())
        .unwrap()
        .stats
        .worker_pid
        .unwrap();
    assert!(is_process_alive(pid3), "session3 worker should be alive before drop");
    drop(session3);
    assert!(
        !is_process_alive(pid3),
        "dropping SandboxSession must kill worker pid {pid3} cleanly with zero orphans"
    );
}

/// Verifies `wb_insert_images` parallel batch insertion end-to-end:
/// - Inserts multiple PNG, JPEG, WebP, and large (>1600px) images in exact input order
/// - Supports mixed `fit="contain"` and `fit="embed"` (both default and per-item overrides,
///   `row`+`col` and `cell` addressing)
/// - Enforces `MAX_IMAGES_PER_SCRIPT` and `MAX_TOTAL_IMAGE_BYTES` atomically (zero partial staging)
/// - Commits atomically, survives `.xlsx` save & reload, and reverts completely in one-click AI Undo.
#[test]
fn wb_insert_images_parallel_batch_order_fits_limits_xlsx_roundtrip_and_undo() {
    use super::host_ops::{MAX_IMAGES_PER_SCRIPT, MAX_TOTAL_IMAGE_BYTES};

    let env = TestEnv::new("sbx_batch_insert_images");
    let img_dir = env.path("batch_imgs");
    std::fs::create_dir_all(&img_dir).unwrap();

    std::fs::write(img_dir.join("01_red.png"), make_png(120, 80, [210, 40, 40])).unwrap();
    std::fs::write(img_dir.join("02_green.jpg"), make_jpeg(160, 100, [40, 190, 60])).unwrap();
    std::fs::write(img_dir.join("03_blue.webp"), make_webp(96, 64, [40, 80, 220])).unwrap();
    std::fs::write(img_dir.join("04_large.png"), make_png(2200, 1400, [190, 130, 30])).unwrap();
    std::fs::write(img_dir.join("05_embed_a.png"), make_png(80, 60, [140, 40, 180])).unwrap();
    std::fs::write(img_dir.join("06_embed_b.webp"), make_webp(64, 96, [30, 160, 170])).unwrap();

    let mounts = mount_specs_from_paths(&[img_dir.clone()]);
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.ai.bound_doc_uid = Some(app.doc_uid);
    app.ai.messages.push(crate::ai_agent::AiMessage {
        role: crate::ai_agent::AiRole::Assistant,
        content: String::new(),
        reasoning: String::new(),
        reasoning_open: false,
        tool_logs: Vec::new(),
        timeline: Vec::new(),
        error: None,
        undo_ids: Vec::new(),
        exported_files: Vec::new(),
    });

    let progress = Arc::new(SandboxProgress::new());
    let mut bridge = WorkbookBridge::from_app(&app, &mounts, None)
        .unwrap()
        .with_progress(Arc::clone(&progress));

    let script = format!(
        r##"
wb_set_col_width(2, 180)
wb_set_col_width(4, 160)
for r in range(2, 6):
    wb_set_row_height(r, 110)

# Verify MAX_IMAGES_PER_SCRIPT preflight rejects atomically before staging anything
over_count_err = None
try:
    too_many = [{{"row": i + 1, "col": 1, "virtual_path": "/input/01_red.png"}} for i in range({over_limit})]
    wb_insert_images(too_many)
except ValueError as e:
    over_count_err = str(e)

res = wb_insert_images(
    [
        {{"row": 2, "col": 2, "virtual_path": "/input/01_red.png"}},
        {{"row": 3, "col": 2, "path": "/input/02_green.jpg"}},
        {{"cell": "B4", "virtual_path": "/input/03_blue.webp"}},
        {{"row": 5, "col": 2, "virtual_path": "/input/04_large.png", "max_dim_px": 800}},
        {{"cell": "D2", "virtual_path": "/input/05_embed_a.png", "fit": "embed"}},
        {{"row": 3, "col": 4, "path": "/input/06_embed_b.webp", "fit": "embed"}},
    ],
    fit="contain",
    max_dim_px=1200,
)
{{"over_count_err": over_count_err, "res": res}}
"##,
        over_limit = MAX_IMAGES_PER_SCRIPT + 1
    );

    let mut cfg = SandboxConfig::new(script);
    cfg.input_mounts = mounts.clone();
    cfg.progress = Some(Arc::clone(&progress));
    let out = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new())
        .expect("wb_insert_images parallel batch script should succeed");

    assert!(
        out.value["over_count_err"]
            .as_str()
            .is_some_and(|s| s.contains("image insertion limit exceeded")),
        "expected MAX_IMAGES_PER_SCRIPT rejection: {}",
        out.value
    );
    assert_eq!(out.value["res"]["inserted"], json!(6));
    let imgs = out.value["res"]["images"].as_array().unwrap();
    assert_eq!(imgs.len(), 6);
    // Exact order & metadata verification
    assert_eq!(imgs[0]["cell"], json!("B2"));
    assert_eq!(imgs[0]["fit"], json!("contain"));
    assert_eq!(imgs[0]["format"], json!("png"));
    assert_eq!(imgs[0]["stored_width"], json!(120));
    assert_eq!(imgs[1]["cell"], json!("B3"));
    assert_eq!(imgs[1]["format"], json!("jpeg"));
    assert_eq!(imgs[1]["stored_width"], json!(160));
    assert_eq!(imgs[2]["cell"], json!("B4"));
    assert_eq!(imgs[2]["format"], json!("png")); // WebP transcoded to PNG
    assert_eq!(imgs[2]["stored_width"], json!(96));
    assert_eq!(imgs[3]["cell"], json!("B5"));
    assert_eq!(imgs[3]["width"], json!(2200));
    assert_eq!(imgs[3]["height"], json!(1400));
    assert_eq!(imgs[3]["stored_width"], json!(800));
    assert_eq!(imgs[3]["stored_height"], json!(509));
    assert_eq!(imgs[4]["cell"], json!("D2"));
    assert_eq!(imgs[4]["fit"], json!("embed"));
    let embed_id_1 = imgs[4]["image_id"].as_str().unwrap().to_owned();
    assert!(embed_id_1.starts_with("ID_"));
    assert_eq!(imgs[5]["cell"], json!("D3"));
    assert_eq!(imgs[5]["fit"], json!("embed"));
    assert_eq!(imgs[5]["format"], json!("png")); // WebP embed transcoded to PNG
    let embed_id_2 = imgs[5]["image_id"].as_str().unwrap().to_owned();
    assert!(embed_id_2.starts_with("ID_"));
    assert_ne!(embed_id_1, embed_id_2);

    assert_eq!(progress.snapshot().images_inserted, 6);

    // Atomic commit to SheetApp
    let receipt = bridge.into_patch().commit_to_app(&mut app).unwrap();
    assert!(receipt.mutated_workbook);
    assert!(!receipt.undo_ids.is_empty());

    let sh = app.wb.sheet(0);
    assert_eq!(sh.pictures.len(), 4);
    let expected_contain = [
        (0usize, 1u32, 1u32, 120u32, 80u32, "B2 png"),
        (1, 2, 1, 160, 100, "B3 jpeg"),
        (2, 3, 1, 96, 64, "B4 webp->png"),
        (3, 4, 1, 800, 509, "B5 large resized"),
    ];
    for &(idx, r, c, iw, ih, lbl) in &expected_contain {
        assert_contain_picture_in_cell(sh, &sh.pictures[idx], r, c, iw, ih, lbl);
    }
    assert_eq!(app.wb.cell_images.len(), 2);
    assert_eq!(
        sh.formula_of(1, 3),
        Some(format!("_xlfn.DISPIMG(\"{embed_id_1}\",1)").as_str())
    );
    assert_eq!(
        sh.formula_of(2, 3),
        Some(format!("_xlfn.DISPIMG(\"{embed_id_2}\",1)").as_str())
    );

    // .xlsx save & reload preserves all 4 floating + 2 embedded images in exact order
    let saved_xlsx = env.path("batch_images_roundtrip.xlsx");
    sheetcore::xlsx::save_atomic(&saved_xlsx, &app.wb).unwrap();
    let reloaded = sheetcore::xlsx::load(&saved_xlsx).unwrap();
    assert_eq!(reloaded.sheets[0].pictures.len(), 4);
    assert_eq!(reloaded.cell_images.len(), 2);
    assert!(reloaded.cell_images.contains_key(&embed_id_1));
    assert!(reloaded.cell_images.contains_key(&embed_id_2));

    // One-click AI Undo reverts ALL floating pictures, DISPIMG cells, and cell_images cleanly!
    app.ai.messages.last_mut().unwrap().undo_ids = receipt.undo_ids;
    app.undo_last_ai_change();
    assert!(app.wb.sheet(0).pictures.is_empty());
    assert!(app.wb.cell_images.is_empty());
    assert!(app.wb.cell_image_catalog.is_empty());
    assert_eq!(app.wb.sheet(0).value(1, 3), Value::Empty);
    assert_eq!(app.wb.sheet(0).value(2, 3), Value::Empty);

    // Verify MAX_TOTAL_IMAGE_BYTES (128 MiB) enforcement is atomic (zero partial staging).
    // A 2048x2048 RGB BMP is ~12.58 MiB (< 16 MiB per-file cap) and stays native BMP when
    // max_dim_px=4096, so 11 items (~138.4 MiB) cleanly exceed MAX_TOTAL_IMAGE_BYTES!
    let big_bmp = make_bmp(2048, 2048, [12, 34, 56]);
    assert!(big_bmp.len() > 12 * 1024 * 1024 && big_bmp.len() < 16 * 1024 * 1024);
    std::fs::write(img_dir.join("heavy_12mb.bmp"), &big_bmp).unwrap();
    let count_over_bytes = (MAX_TOTAL_IMAGE_BYTES / big_bmp.len()) + 1;
    let mut byte_bridge = WorkbookBridge::from_app(&app, &mounts, None).unwrap();
    let byte_script = format!(
        r#"
items = [{{"row": i + 1, "col": 1, "virtual_path": "/input/heavy_12mb.bmp"}} for i in range({count_over_bytes})]
wb_insert_images(items, max_dim_px=4096)
"#
    );
    let mut byte_cfg = SandboxConfig::new(byte_script);
    byte_cfg.input_mounts = mounts;
    let byte_err = run_sandbox_subprocess(&byte_cfg, &mut byte_bridge, &SandboxCancel::new())
        .expect_err("batch exceeding MAX_TOTAL_IMAGE_BYTES must fail");
    let byte_msg = byte_err.to_string();
    assert!(
        byte_msg.contains("ValueError") && byte_msg.contains("MiB"),
        "expected MAX_TOTAL_IMAGE_BYTES ValueError, got: {byte_msg}"
    );
    assert_eq!(
        byte_bridge.stats().images_inserted,
        0,
        "failed MAX_TOTAL_IMAGE_BYTES batch must stage zero images"
    );
}

/// Verifies `image_info` streaming header-only inspection (reads only headers, never decodes
/// or loads full multi-megabyte payloads, still rejects decompression bombs) and verifies
/// large-image (>1600px `FilterType::Triangle`) resize accuracy and speed sanity.
#[test]
fn image_info_streaming_header_and_large_image_resize_speed_sanity() {
    use super::fs_guard::ReadOnlyMounts;
    use super::io_helpers::{image_info_json_with_progress, prepare_image_for_workbook_with_progress};

    let env = TestEnv::new("sbx_image_info_and_resize");
    let dir = env.path("imgs");
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Streaming header check:
    //    - A real 10+ MiB 2048x1700 BMP whose 54-byte header is read via BufReader without loading pixels.
    //    - A valid-IHDR+IDAT 30000x30000 PNG decompression bomb header rejected before pixel decode.
    fn make_png_ihdr_with_idat(width: u32, height: u32) -> Vec<u8> {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in data {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            !crc
        }
        let mut out = Vec::new();
        out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(&ihdr);
        out.extend_from_slice(&crc32(&ihdr).to_be_bytes());
        let idat = b"IDAT";
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(idat);
        out.extend_from_slice(&crc32(idat).to_be_bytes());
        let iend = b"IEND";
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(iend);
        out.extend_from_slice(&crc32(iend).to_be_bytes());
        out
    }

    let large_bmp = make_bmp(2048, 1800, [40, 120, 190]);
    assert!(large_bmp.len() > 10 * 1024 * 1024);
    let large_bmp_len = large_bmp.len() as u64;
    std::fs::write(dir.join("large_10mb.bmp"), &large_bmp).unwrap();
    std::fs::write(dir.join("bomb.png"), make_png_ihdr_with_idat(30_000, 30_000)).unwrap();
    std::fs::write(dir.join("small.webp"), make_webp(128, 96, [80, 140, 200])).unwrap();

    // 2. Real large 2400x1800 JPEG (>1600px -> hits FilterType::Triangle fast path)
    let large_jpg = make_jpeg(2400, 1800, [90, 150, 210]);
    std::fs::write(dir.join("camera_2400x1800.jpg"), &large_jpg).unwrap();

    let mounts_spec = mount_specs_from_paths(&[dir.clone()]);

    // Direct streaming header speed & accuracy test: 25 calls on 10+ MiB file without reading 250+ MiB!
    let mut ro = ReadOnlyMounts::from_specs(&mounts_spec).unwrap();
    let progress = SandboxProgress::new();
    let t_info = Instant::now();
    for _ in 0..25 {
        let info = image_info_json_with_progress(
            &mut ro,
            "/input/large_10mb.bmp",
            Some(&progress),
            None,
        )
        .expect("streaming header inspection must succeed on 10+ MiB BMP");
        assert_eq!(info["width"], json!(2048));
        assert_eq!(info["height"], json!(1800));
        assert_eq!(info["format"], json!("bmp"));
        assert_eq!(info["size"], json!(large_bmp_len));
    }
    let info_elapsed = t_info.elapsed();
    assert!(
        info_elapsed < Duration::from_secs(3),
        "25 streaming image_info calls should be fast, took {info_elapsed:?}"
    );

    // Bomb rejection via streaming header check
    let bomb_err = image_info_json_with_progress(&mut ro, "/input/bomb.png", Some(&progress), None)
        .expect_err("30000x30000 bomb header must be rejected");
    assert!(bomb_err.message.contains("exceed safety limit"), "{bomb_err}");

    // Also verify via real subprocess `image_info(...)`
    let wb = Workbook::new_blank();
    let mut bridge = WorkbookBridge::from_workbook(&wb, 0, &mounts_spec, None).unwrap();
    let mut cfg = SandboxConfig::new(
        r#"
b = image_info("/input/large_10mb.bmp")
w = image_info("/input/small.webp")
c = image_info("/input/camera_2400x1800.jpg")
{"bmp": b, "webp": w, "camera": c}
"#,
    );
    cfg.input_mounts = mounts_spec;
    let res = run_sandbox_subprocess(&cfg, &mut bridge, &SandboxCancel::new()).unwrap();
    assert_eq!(res.value["bmp"]["width"], json!(2048));
    assert_eq!(res.value["bmp"]["height"], json!(1800));
    assert_eq!(res.value["bmp"]["size"], json!(large_bmp_len));
    assert_eq!(res.value["webp"]["format"], json!("webp"));
    assert_eq!(res.value["camera"]["width"], json!(2400));
    assert_eq!(res.value["camera"]["height"], json!(1800));

    // 3. Large-image (>1600px Triangle filter) resize accuracy & speed sanity check
    let resize_progress = SandboxProgress::new();
    let t_resize = Instant::now();
    let prepared = prepare_image_for_workbook_with_progress(
        &mut ro,
        "/input/camera_2400x1800.jpg",
        1200,
        Some(&resize_progress),
        None,
    )
    .expect("large 2400x1800 JPEG resize should succeed");
    let resize_elapsed = t_resize.elapsed();
    assert_eq!(prepared.orig_width, 2400);
    assert_eq!(prepared.orig_height, 1800);
    assert_eq!(prepared.stored_width, 1200);
    assert_eq!(prepared.stored_height, 900);
    assert_eq!(prepared.ext, "jpeg");
    let decoded = image::load_from_memory(&prepared.bytes).expect("resized JPEG must decode");
    assert_eq!((decoded.width(), decoded.height()), (1200, 900));
    assert!(
        resize_elapsed < Duration::from_secs(10),
        "2400x1800 Triangle resize took unexpectedly long: {resize_elapsed:?}"
    );
    eprintln!(
        "[verifier] image_info(25x 10MiB)={info_elapsed:?}, resize(2400x1800->1200x900)={resize_elapsed:?}"
    );
}

/// Verifies `sandbox_error_steering_hint` coverage across every required failure pattern
/// (`NameError: os`, `relative_to`, `yield`, `del`, `ModuleNotFoundError: glob/PIL/openpyxl`,
/// `TimeoutError`, `/files` & `/output`) both directly and end-to-end through `run_python`
/// tool observations returned to the LLM.
#[test]
fn sandbox_error_steering_hint_full_coverage_and_e2e_tool_observations() {
    use crate::ai_agent::{AiExecutionMode, sandbox_error_steering_hint};

    // 1. Direct coverage of all required steering patterns
    let cases: &[(&str, &str, &str)] = &[
        (
            "NameError: os",
            "Traceback (most recent call last):\n  File \"cellan_script.py\", line 1\nNameError: name 'os' is not defined",
            "import os",
        ),
        (
            "AttributeError: relative_to",
            "AttributeError: 'PosixPath' object has no attribute 'relative_to'",
            "os.path.relpath",
        ),
        (
            "NotImplementedError: yield",
            "NotImplementedError: yield expressions are not supported",
            "list",
        ),
        (
            "NotImplementedError: del",
            "NotImplementedError: del statements are not supported",
            "dict.pop",
        ),
        (
            "ModuleNotFoundError: glob",
            "ModuleNotFoundError: No module named 'glob'",
            "list_files('/input', recursive=True, include_dirs=True)",
        ),
        (
            "ModuleNotFoundError: PIL",
            "ModuleNotFoundError: No module named 'PIL'",
            "wb_insert_images",
        ),
        (
            "ModuleNotFoundError: openpyxl",
            "ModuleNotFoundError: No module named 'openpyxl'",
            "read_table",
        ),
        (
            "TimeoutError",
            "TimeoutError: sandbox idle timeout exceeded",
            "wb_insert_images",
        ),
        (
            "PermissionError: /files",
            "PermissionError: [Errno 13] Permission denied: '/files/missing.txt'",
            "/files",
        ),
        (
            "PermissionError: /output",
            "PermissionError: [Errno 13] Permission denied: '/output'",
            "export_",
        ),
    ];
    for &(label, err_msg, expected_sub) in cases {
        let hint = sandbox_error_steering_hint(err_msg)
            .unwrap_or_else(|| panic!("{label}: expected steering hint for `{err_msg}`"));
        assert!(
            hint.contains(expected_sub),
            "{label}: hint missing `{expected_sub}`: {hint}"
        );
    }

    // Negative cases: ordinary errors must NOT emit spurious hints
    assert!(sandbox_error_steering_hint("NameError: name 'user_total' is not defined").is_none());
    assert!(sandbox_error_steering_hint("ZeroDivisionError: division by zero").is_none());
    assert!(
        sandbox_error_steering_hint("PermissionError: [Errno 13] Permission denied: '/input/../secret.txt'")
            .is_none()
    );

    // 2. Real subprocess E2E through MockAiSession -> run_python tool observations contain `hint`
    let mut chat = MockAiSession::new("sbx_steering_hints_e2e");
    let in_dir = chat.env.path("steering_input");
    std::fs::create_dir_all(&in_dir).unwrap();
    std::fs::write(in_dir.join("a.txt"), "ok").unwrap();
    chat.app.ai.add_sandbox_mount(chat.app.doc_uid, in_dir.clone());
    chat.app.ai.cfg.execution_mode = AiExecutionMode::Turbo;

    let e2e_probes: &[(&str, &str, &str)] = &[
        ("missing os", "os.listdir('/input')", "import os"),
        ("relative_to", "from pathlib import Path\nPath('/input/a.txt').relative_to('/input')", "os.path.relpath"),
        ("yield", "def gen():\n    yield 1\nlist(gen())", "list"),
        ("del", "d = {'k': 1}\ndel d['k']", "dict.pop"),
        ("glob", "import glob", "list_files"),
        ("PIL", "from PIL import Image", "wb_insert_images"),
        ("openpyxl", "import openpyxl", "read_table"),
        ("output perm", "list_files('/output')", "/output"),
    ];

    // Run in two 4-probe batches so we stay below the 6-consecutive-errors loop-breaker.
    for (batch_idx, batch) in e2e_probes.chunks(4).enumerate() {
        chat.app
            .start_ai_prompt(format!("测试错误引导提示批次 {}", batch_idx + 1));
        let (mut stream, _) = chat.next_request_no_auto_confirm(10);

        for &(label, code, expected_hint_sub) in batch {
            respond_sse(stream, run_python_tool_event(label, code));
            let (next_stream, req_body) = chat.next_request_no_auto_confirm(20);
            let obs_msg = req_body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|m| m["role"] == "tool")
                .expect("tool observation message");
            let obs: JsonValue =
                serde_json::from_str(obs_msg["content"].as_str().unwrap()).unwrap();
            assert_eq!(obs["ok"], json!(false), "{label}: expected error observation: {obs}");
            let hint = obs["hint"].as_str().unwrap_or_else(|| {
                panic!("{label}: missing steering `hint` in tool observation: {obs}")
            });
            assert!(
                hint.contains(expected_hint_sub),
                "{label}: hint `{hint}` missing `{expected_hint_sub}` (obs={obs})"
            );
            assert_no_host_path_leak(
                &obs.to_string(),
                &[&in_dir.to_string_lossy(), "steering_input"],
                label,
            );
            stream = next_stream;
        }

        respond_sse(
            stream,
            json!({"choices": [{"delta": {"content": "本批次验证完成。"}, "finish_reason": "stop"}]}),
        );
        chat.poll_until(10, |a| !a.ai.busy);
    }
}
