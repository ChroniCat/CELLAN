#![cfg(test)]

use eframe::egui;
use sheetcore::model::{Cell, Value, Workbook};

use crate::SheetApp;
use crate::ai_agent::{AiConfig, AiExecutionMode};
use crate::ai_runtime::protocol::{AgentItem, ImageAttachment, ModelProviderConfig, WireApi};
use crate::ai_runtime::provider::{
    HttpModelProvider, ProviderError, build_chat_completions_request_body,
    build_responses_request_body, parse_provider_endpoint,
};
use crate::ai_runtime::traits::{CancelToken, ProviderRequest};
use crate::ai_sandbox::SandboxCancel;
use crate::ai_sandbox::fs_guard::{CreateOnlyOutputDir, OutputDirSpec};
use crate::ai_sandbox::io_helpers::export_filtered_xlsx_file_cancelable;
use crate::ai_sandbox::protocol::HostExcType;
use crate::test_env::{FixtureSheets as _, TestEnv};

// ============================================================================
// #881 — Filtered export merge projection contract & cancellation
// (Phase 2 adds deterministic O(1)-per-merge lookup & mid-merge cancel counter assertions)
// ============================================================================

#[test]
fn m5p3b_881_filtered_export_merge_projection_and_cancel_contract() {
    let env = TestEnv::new("m5p3b-881-merges");
    let out_dir = env.path("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut guard = CreateOnlyOutputDir::new(OutputDirSpec::new_lazy(out_dir.clone())).unwrap();

    // 1. Multi-column tall vertical merges kept verbatim when kept rows are contiguous.
    const ROWS: u32 = 1200;
    const COLS: u32 = 32;
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.fixture_sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::text("One"), formula: None });
        sh.merges = (0..COLS).map(|c| (0, c, ROWS - 1, c)).collect::<Vec<_>>().into();
        sh.merges_dirty = true;
    }
    let kept_all: Vec<u32> = (1..=ROWS).collect();
    let receipt = export_filtered_xlsx_file_cancelable(
        &mut guard,
        &wb,
        0,
        std::iter::empty(),
        "tall_merges.xlsx",
        &kept_all,
        0,
        false,
        false,
        None,
        None,
    )
    .expect("contiguous tall vertical merges export must succeed");
    assert_eq!(receipt.rows_written, ROWS as usize);
    let loaded = sheetcore::xlsx::load(&out_dir.join("tall_merges.xlsx")).unwrap();
    assert_eq!(loaded.sheet(0).merges.len(), COLS as usize);
    for c in 0..COLS {
        assert!(
            loaded.sheet(0).merges.iter().any(|&m| m == (0, c, ROWS - 1, c)),
            "missing projected vertical merge for col {c}"
        );
    }

    // 2. Contiguous header+body merge kept; gap or reordered rows drop spanning merge.
    let mut wb2 = Workbook::new_blank();
    {
        let sh = wb2.fixture_sheet_mut(0);
        for r in 0..6u32 {
            sh.set(r, 2, Cell { value: Value::Number(f64::from(r + 1)), formula: None });
        }
        // Col 0 spans rows 0..=5; col 1 spans rows 0..=2; col 3 overlaps col 3's duplicate.
        sh.merges = vec![(0, 0, 5, 0), (0, 1, 2, 1), (0, 3, 2, 3), (1, 3, 3, 3)].into();
        sh.merges_dirty = true;
    }
    // With gap (row 4 omitted): (0,0,5,0) dropped, (0,1,2,1) kept, (0,3,2,3) kept, overlapping (1,3,3,3) dropped.
    export_filtered_xlsx_file_cancelable(
        &mut guard,
        &wb2,
        0,
        std::iter::empty(),
        "gap_merges.xlsx",
        &[2, 3, 5, 6],
        1,
        false,
        false,
        None,
        None,
    )
    .unwrap();
    let gap_wb = sheetcore::xlsx::load(&out_dir.join("gap_merges.xlsx")).unwrap();
    assert_eq!(gap_wb.sheet(0).merges.len(), 2);
    assert!(gap_wb.sheet(0).merges.iter().any(|&m| m == (0, 1, 2, 1)));
    assert!(gap_wb.sheet(0).merges.iter().any(|&m| m == (0, 3, 2, 3)));

    // Reordered rows (3, 2, 1): merge (0, 1, 2, 1) must be dropped.
    export_filtered_xlsx_file_cancelable(
        &mut guard,
        &wb2,
        0,
        std::iter::empty(),
        "reordered_merges.xlsx",
        &[3, 2, 1],
        0,
        false,
        false,
        None,
        None,
    )
    .unwrap();
    let reordered_wb = sheetcore::xlsx::load(&out_dir.join("reordered_merges.xlsx")).unwrap();
    assert!(
        reordered_wb.sheet(0).merges.is_empty(),
        "reordered rows must not preserve spanning vertical merges"
    );

    // 3. Pre-cancelled export aborts without creating output file.
    let cancel = SandboxCancel::new();
    cancel.cancel();
    let err = export_filtered_xlsx_file_cancelable(
        &mut guard,
        &wb,
        0,
        std::iter::empty(),
        "cancelled_merges.xlsx",
        &kept_all,
        0,
        false,
        false,
        None,
        Some(&cancel),
    )
    .expect_err("pre-cancelled export must fail");
    assert_eq!(err.exc_type, HostExcType::RuntimeError);
    assert!(!out_dir.join("cancelled_merges.xlsx").exists());
}

// ============================================================================
// #884 — Filtered export empty styled span budget & fidelity contract
// (Phase 2 adds deterministic O(runs) pre-check / run-write / content-style cancel checks)
// ============================================================================

#[test]
fn m5p3b_884_filtered_export_empty_styled_span_budget_and_fidelity() {
    let env = TestEnv::new("m5p3b-884-styles");
    let out_dir = env.path("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut guard = CreateOnlyOutputDir::new(OutputDirSpec::new_lazy(out_dir.clone())).unwrap();

    // 1. Small styled empty span (1024 x 1) within budget succeeds and preserves styles.
    let mut small = Workbook::new_blank();
    let bold_sid = small.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        ..Default::default()
    });
    {
        let sh = small.fixture_sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::text("One"), formula: None });
        sh.set_style_rect(0, 0, 1023, 0, bold_sid);
    }
    let kept_1024: Vec<u32> = (1..=1024).collect();
    export_filtered_xlsx_file_cancelable(
        &mut guard,
        &small,
        0,
        std::iter::empty(),
        "styled_1024x1.xlsx",
        &kept_1024,
        0,
        false,
        false,
        None,
        None,
    )
    .expect("in-budget empty styled span must export cleanly");
    let loaded_small = sheetcore::xlsx::load(&out_dir.join("styled_1024x1.xlsx")).unwrap();
    assert_eq!(loaded_small.sheet(0).value(0, 0), Value::text("One"));
    assert_eq!(loaded_small.sheet(0).styles.len(), 1024);
    let sid_last = loaded_small
        .sheet(0)
        .explicit_style_of(1023, 0)
        .expect("styled empty tail cell must retain explicit style");
    assert!(loaded_small.styles.get(sid_last).bold);

    // 2. Non-contiguous & reordered rows preserve both bold styles and explicit General (0)
    //    overrides over row styles.
    let mut mixed = Workbook::new_blank();
    let percent_sid = mixed.styles.intern(sheetcore::style::CellStyle {
        format: "0%".into(),
        ..Default::default()
    });
    let bold_mixed = mixed.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        ..Default::default()
    });
    {
        let sh = mixed.fixture_sheet_mut(0);
        for r in 0..8u32 {
            sh.row_styles.insert(r, percent_sid);
        }
        sh.row_styles_dirty = true;
        sh.set_style_rect(0, 0, 7, 0, bold_mixed);
        sh.set_style(1, 1, 0);
        sh.set_style(5, 1, 0);
        sh.set(5, 1, Cell { value: Value::Number(0.5), formula: None });
    }
    export_filtered_xlsx_file_cancelable(
        &mut guard,
        &mixed,
        0,
        std::iter::empty(),
        "styled_reordered.xlsx",
        &[6, 2],
        0,
        false,
        false,
        None,
        None,
    )
    .unwrap();
    let loaded_mixed = sheetcore::xlsx::load(&out_dir.join("styled_reordered.xlsx")).unwrap();
    for r in 0..2u32 {
        let s_col0 = loaded_mixed.sheet(0).explicit_style_of(r, 0).expect("bold col 0");
        assert!(loaded_mixed.styles.get(s_col0).bold);
        let s_col1 = loaded_mixed
            .sheet(0)
            .explicit_style_of(r, 1)
            .expect("explicit General override on col 1");
        let fmt = &loaded_mixed.styles.get(s_col1).format;
        assert!(fmt.is_empty() || sheetcore::style::is_general_format_code(fmt));
        assert_eq!(
            loaded_mixed.styles.get(loaded_mixed.sheet(0).style_of(r, 2)).format,
            "0%"
        );
    }
    assert_eq!(loaded_mixed.display_cell(0, 0, 1), "0.5");

    // 3. Large empty styled span (1024 x 256 = 262,144 > MAX_XLSX_EXPORT_CELLS) must be rejected
    //    without writing a partial file.
    let mut big = Workbook::new_blank();
    let big_bold = big.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        ..Default::default()
    });
    {
        let sh = big.fixture_sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::text("One"), formula: None });
        sh.set_style_rect(0, 0, 1023, 255, big_bold);
    }
    let err = export_filtered_xlsx_file_cancelable(
        &mut guard,
        &big,
        0,
        std::iter::empty(),
        "styled_1024x256.xlsx",
        &kept_1024,
        0,
        false,
        false,
        None,
        None,
    )
    .expect_err("262,144 empty styled cells must exceed MAX_XLSX_EXPORT_CELLS");
    assert_eq!(err.exc_type, HostExcType::ValueError);
    assert!(
        err.message.contains("maximum cell limit"),
        "unexpected error: {}",
        err.message
    );
    assert!(!out_dir.join("styled_1024x256.xlsx").exists());
}

// ============================================================================
// #892 — CreateOnlyOutputDir normal & pre-write failure receipt baseline
// (Phase 2 adds canonicalize-unsupported I/O seam for post-write unverified receipt)
// ============================================================================

#[test]
fn m5p3b_892_output_dir_normal_and_prewrite_failure_receipt_baseline() {
    let env = TestEnv::new("m5p3b-892-output");
    let out_dir = env.path("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let src_file = env.path("staged.csv");
    std::fs::write(&src_file, b"k,v\n1,2\n").unwrap();

    let mut spec = OutputDirSpec::new(out_dir.clone());
    spec.max_file_bytes = 64;
    spec.max_total_bytes = 128;
    let mut dir = CreateOnlyOutputDir::new(spec).unwrap();

    // Path 1: normal byte write and streamed path write both record exact receipts.
    let r1 = dir.write_new_file("a.csv", b"hello").unwrap();
    assert_eq!(r1.virtual_path, "/output/a.csv");
    assert_eq!(r1.bytes_written, 5);
    let r2 = dir.write_new_file_from_path("b.csv", &src_file).unwrap();
    assert_eq!(r2.virtual_path, "/output/b.csv");
    assert_eq!(r2.bytes_written, 8);
    assert_eq!(dir.created_files().len(), 2);
    assert_eq!(dir.total_bytes_written(), 13);

    // Path 2: pre-write failures (duplicate target / size limit) leave receipt & byte totals intact.
    let dup = dir.write_new_file("a.csv", b"overwrite").unwrap_err();
    assert_eq!(dup.exc_type, HostExcType::FileExistsError);
    let too_big = dir.write_new_file("big.csv", &[b'x'; 128]).unwrap_err();
    assert_eq!(too_big.exc_type, HostExcType::ValueError);
    assert_eq!(dir.created_files().len(), 2);
    assert_eq!(dir.total_bytes_written(), 13);
    assert_eq!(std::fs::read(out_dir.join("a.csv")).unwrap(), b"hello");
    assert!(!out_dir.join("big.csv").exists());
}

// ============================================================================
// #929 — Active-turn image validation parity with wire serialization
// (Phase 2 adds borrowed-slice active_image_items & zero-deep-copy assertion)
// ============================================================================

#[test]
fn m5p3b_929_stream_round_validates_only_active_turn_images_and_matches_wire_bodies() {
    let valid_img = ImageAttachment {
        mime_type: "image/png".to_owned(),
        base64_data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
            .to_owned(),
        label: "current.png".to_owned(),
    };
    let bad_img = ImageAttachment {
        mime_type: "image/png".to_owned(),
        base64_data: "!!!NOT_VALID_BASE64!!!".to_owned(),
        label: "old_invalid.png".to_owned(),
    };
    let user = |id: u64, text: &str, images: Vec<ImageAttachment>| AgentItem::UserMessage {
        id,
        text: text.to_owned(),
        attachments: Vec::new(),
        steered: false,
        images,
    };
    let assistant = |id: u64, text: &str| AgentItem::AssistantMessage {
        id,
        text: text.to_owned(),
        phase: None,
    };
    let make_req = |items: Vec<AgentItem>, wire_api: WireApi| ProviderRequest {
        config: ModelProviderConfig {
            base_url: "https://api.openai.com/v1".to_owned(),
            api_key: "sk-test".to_owned(),
            // Empty model causes deterministic failure in validate_provider_endpoint
            // immediately AFTER image validation, with zero network I/O.
            model: String::new(),
            wire_api,
            ..ModelProviderConfig::default()
        },
        wire_api,
        system_prompt: "offline".to_owned(),
        items: items.into(),
        tools: Default::default(),
        parallel_tool_calls: false,
        previous_response_id: None,
        prompt_cache_key: None,
    };

    let provider = HttpModelProvider::new();
    let ep = parse_provider_endpoint("https://api.openai.com/v1", WireApi::ChatCompletions).unwrap();

    // 1. Historical turn has invalid image, current turn has valid image:
    //    validation must ignore historical turn and wire bodies must transmit only current image.
    let items_hist_bad = vec![
        user(1, "turn 1", vec![bad_img.clone()]),
        assistant(2, "ok"),
        user(3, "turn 2", vec![valid_img.clone()]),
    ];
    let resp_body =
        build_responses_request_body(&make_req(items_hist_bad.clone(), WireApi::Responses))
            .to_string();
    let chat_body = build_chat_completions_request_body(
        &ep,
        &make_req(items_hist_bad.clone(), WireApi::ChatCompletions),
        true,
    )
    .to_string();
    assert_eq!(resp_body.matches("data:image/png").count(), 1);
    assert_eq!(chat_body.matches("data:image/png").count(), 1);
    assert!(!resp_body.contains("!!!NOT_VALID_BASE64!!!"));
    assert!(!chat_body.contains("!!!NOT_VALID_BASE64!!!"));

    let err = provider
        .stream_round_typed(
            make_req(items_hist_bad, WireApi::Responses),
            CancelToken::new(),
            &mut |_| {},
        )
        .expect_err("empty model must stop before network");
    assert!(
        matches!(&err, ProviderError::Protocol(msg) if msg.contains("模型名称")),
        "historical image must not fail active validation; got {err:?}"
    );

    // 2. Current turn has invalid image: must fail image validation before endpoint check.
    let items_cur_bad = vec![
        user(1, "turn 1", vec![valid_img.clone()]),
        assistant(2, "ok"),
        user(3, "turn 2", vec![bad_img.clone()]),
    ];
    let err = provider
        .stream_round_typed(
            make_req(items_cur_bad, WireApi::Responses),
            CancelToken::new(),
            &mut |_| {},
        )
        .expect_err("invalid active image must be rejected");
    assert!(
        matches!(&err, ProviderError::Protocol(msg) if msg.contains("图片")),
        "expected image validation failure; got {err:?}"
    );

    // 3. Answered turn 1 image carried into text-only turn 2 follow-up: must still be validated.
    let items_carried_bad = vec![
        user(1, "turn 1", vec![bad_img.clone()]),
        assistant(2, "ok"),
        user(3, "follow-up", Vec::new()),
    ];
    let err = provider
        .stream_round_typed(
            make_req(items_carried_bad, WireApi::Responses),
            CancelToken::new(),
            &mut |_| {},
        )
        .expect_err("carried active image must still be validated");
    assert!(
        matches!(&err, ProviderError::Protocol(msg) if msg.contains("图片")),
        "expected carried image validation failure; got {err:?}"
    );

    // 4. Unanswered turn 1 image before text-only turn 2 is NOT carried: must pass image validation.
    let items_unanswered_bad = vec![
        user(1, "turn 1", vec![bad_img]),
        user(2, "turn 2", Vec::new()),
    ];
    let err = provider
        .stream_round_typed(
            make_req(items_unanswered_bad, WireApi::Responses),
            CancelToken::new(),
            &mut |_| {},
        )
        .expect_err("empty model must stop before network");
    assert!(
        matches!(&err, ProviderError::Protocol(msg) if msg.contains("模型名称")),
        "unanswered historical image must not fail active validation; got {err:?}"
    );
}

// ============================================================================
// #959 — Temporary Auto mode UX clarity & explicit persist path (Composer + Settings)
// RED on unmodified e37a25c3: Settings shows no session-only/persist notice for temporary Auto.
// ============================================================================

#[test]
fn m5p3b_959_temporary_auto_mode_clear_persist_path_in_composer_and_settings() {
    fn collect_texts(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
            egui::Shape::Vec(v) => {
                for child in v {
                    collect_texts(child, out);
                }
            }
            _ => {}
        }
    }

    fn collect_label_centers(shape: &egui::Shape, label: &str, out: &mut Vec<egui::Pos2>) {
        match shape {
            egui::Shape::Text(t) if t.galley.text() == label => {
                out.push(t.visual_bounding_rect().center());
            }
            egui::Shape::Vec(v) => {
                for child in v {
                    collect_label_centers(child, label, out);
                }
            }
            _ => {}
        }
    }

    fn render_panel(app: &mut SheetApp, ctx: &egui::Context) -> egui::FullOutput {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };
        let mut last = None;
        for _ in 0..3 {
            last = Some(ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx)));
        }
        last.expect("rendered frame")
    }

    fn click_match(app: &mut SheetApp, ctx: &egui::Context, label: &str, topmost: bool) {
        let out = render_panel(app, ctx);
        let mut centers = Vec::new();
        for cs in &out.shapes {
            collect_label_centers(&cs.shape, label, &mut centers);
        }
        centers.sort_by(|a, b| a.y.total_cmp(&b.y));
        let pos = if topmost {
            centers.first().copied()
        } else {
            centers.last().copied()
        }
        .unwrap_or_else(|| panic!("button '{label}' not rendered"));

        for pressed in [true, false] {
            let mut inp = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1440.0, 900.0),
                )),
                ..Default::default()
            };
            inp.events.push(egui::Event::PointerMoved(pos));
            inp.events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
            let _ = ctx.run(inp, |ctx| app.draw_ai_panel(ctx));
        }
        let _ = render_panel(app, ctx);
    }

    let env = TestEnv::new("m5p3b-959-temp-auto");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    app.app.autosave = false;
    app.doc.collab.auto_share = false;
    app.ai.open = true;
    app.ai.cfg.api_key = "test-api-key".into();
    app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
    app.ai.persisted_exec_mode = AiExecutionMode::Confirm;
    app.ai.cfg.try_save().unwrap();
    let ini_path = crate::update::app_dir_opt().unwrap().join("ai.ini");
    assert!(ini_path.starts_with(env.profile()) && ini_path.exists());
    assert_eq!(AiConfig::load().execution_mode, AiExecutionMode::Confirm);

    // 1. Enter temporary session-only Auto: disk must remain Confirm.
    app.set_ai_execution_mode_with_persist(AiExecutionMode::Auto, false, &ctx);
    assert_eq!(app.ai.cfg.execution_mode, AiExecutionMode::Auto);
    assert_eq!(app.ai.persisted_exec_mode, AiExecutionMode::Confirm);
    assert_eq!(AiConfig::load().execution_mode, AiExecutionMode::Confirm);

    // 2. Open Settings after status_hint has cleared: Settings must clearly indicate
    //    that Auto is temporary for this session and how to persist it as default.
    app.ai.status_hint.clear();
    app.ai.settings_open = true;
    app.ai.draft_cfg = app.ai.cfg.clone();
    app.ai.draft_cfg.model = "model-keep-confirm".into();
    app.ai.draft_mode_explicitly_set = false;
    let out = render_panel(&mut app, &ctx);
    let mut texts = Vec::new();
    for cs in &out.shapes {
        collect_texts(&cs.shape, &mut texts);
    }
    assert!(
        texts
            .iter()
            .any(|t| t.contains("本次会话") && t.contains("自动")),
        "Settings must display a clear temporary-Auto session notice; rendered texts: {texts:?}"
    );

    // 3. Saving Settings without explicitly clicking Auto must NOT persist temporary Auto.
    click_match(&mut app, &ctx, "保存设置", true);
    assert_eq!(app.ai.cfg.model, "model-keep-confirm");
    assert_eq!(app.ai.cfg.execution_mode, AiExecutionMode::Auto);
    assert_eq!(app.ai.persisted_exec_mode, AiExecutionMode::Confirm);
    assert_eq!(AiConfig::load().execution_mode, AiExecutionMode::Confirm);

    // 4. Re-open Settings in temporary Auto, click Settings pill '自动' then '保存设置':
    //    must persist Auto as default on disk.
    app.ai.settings_open = true;
    app.ai.draft_cfg = app.ai.cfg.clone();
    app.ai.draft_mode_explicitly_set = false;
    click_match(&mut app, &ctx, "自动", true);
    assert!(app.ai.draft_mode_explicitly_set);
    assert_eq!(
        AiConfig::load().execution_mode,
        AiExecutionMode::Confirm,
        "clicking Auto in Settings must wait until Save Settings to flush disk"
    );
    click_match(&mut app, &ctx, "保存设置", true);
    assert_eq!(app.ai.persisted_exec_mode, AiExecutionMode::Auto);
    assert_eq!(AiConfig::load().execution_mode, AiExecutionMode::Auto);

    // 5. Reset to persisted Confirm -> temporary Auto -> click Composer pill '自动':
    //    must directly persist Auto as default on disk.
    app.set_ai_execution_mode_with_persist(AiExecutionMode::Confirm, true, &ctx);
    assert_eq!(AiConfig::load().execution_mode, AiExecutionMode::Confirm);
    app.set_ai_execution_mode_with_persist(AiExecutionMode::Auto, false, &ctx);
    assert_eq!(AiConfig::load().execution_mode, AiExecutionMode::Confirm);
    app.ai.settings_open = false;
    click_match(&mut app, &ctx, "自动", false);
    assert_eq!(app.ai.cfg.execution_mode, AiExecutionMode::Auto);
    assert_eq!(app.ai.persisted_exec_mode, AiExecutionMode::Auto);
    assert_eq!(AiConfig::load().execution_mode, AiExecutionMode::Auto);
}
