#![cfg(test)]
//! M5 P3C RED/GREEN regression tests for AI, Workbook Slimmer, Audit, and Backstage
//! (`#756`, `#757`, `#865`, `#866`, `#963`, `#1154`, `#1158`, `#1160`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{
    self,
    accesskit::{Role, Toggled},
    Event, Modifiers, Pos2, Rect, Vec2,
};
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use serde_json::{json, Value as JsonValue};
use sheetcore::cell_images::CellImage;
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::pic::Picture;
use sheetcore::protection::SheetProtection;
use sheetcore::style::CellStyle;
use sheetcore::workbook_slim::{analyze_workbook_with_disk, SlimExecutionSummary, SlimOptions};

use crate::ai_agent::{AiMessage, AiRole};
use crate::ai_runtime::patch::{
    PatchCommitReceipt, PatchDiffEntry, PatchPreview, PendingRoomTxKind, SheetPatchPreview,
    WorkbookPatch,
};
use crate::ai_runtime::protocol::{
    ApprovalDecision, ApprovalRequest, Event as RuntimeEvent, EventMsg, Op, RiskLevel, TokenUsage,
    TurnEndStatus, WorkbookRevision,
};
use crate::ai_runtime::sandbox_backend::MontyBackend;
use crate::ai_runtime::session::offline_steer_events_for_render_tests;
use crate::ai_runtime::traits::{
    CancelToken, CodeExecRequest, CodeExecutionBackend, ReadQuery, SandboxBackendKind,
    SandboxSnapshot, StagedSandboxPatchBox, StaleCheckResult, WorkbookEnvSnapshot,
    WorkbookHostPort,
};
use crate::backup_center::PreSlimBackupReceipt;
use crate::backstage_ui::{show_options_dialog, OptionsAction, OptionsCtx};
use crate::error_opts::ErrorCheckOptions;
use crate::i18n::{self, AppLang};
use crate::test_env::{FixtureSheets, TestEnv};
use crate::ui_prefs::UiPrefs;
use crate::wb_slimmer::{format_bytes, SlimCompletionReport, WbSlimmerDialog};
use crate::SheetApp;

struct LangGuard(AppLang);

impl LangGuard {
    fn set(lang: AppLang) -> Self {
        let prev = i18n::current_lang();
        i18n::set_current_lang(lang);
        Self(prev)
    }
}

impl Drop for LangGuard {
    fn drop(&mut self) {
        i18n::set_current_lang(self.0);
    }
}

fn contains_cjk_or_fullwidth(s: &str) -> bool {
    s.chars().any(|c| {
        ('\u{3000}'..='\u{303F}').contains(&c)
            || ('\u{3400}'..='\u{4DBF}').contains(&c)
            || ('\u{4E00}'..='\u{9FFF}').contains(&c)
            || ('\u{FF00}'..='\u{FFEF}').contains(&c)
    })
}

fn collect_shape_texts(shape: &egui::Shape, out: &mut Vec<String>) {
    match shape {
        egui::Shape::Text(t) => {
            let txt = t.galley.text();
            if !txt.is_empty() {
                out.push(txt.to_owned());
            }
        }
        egui::Shape::Vec(items) => {
            for item in items {
                collect_shape_texts(item, out);
            }
        }
        _ => {}
    }
}

fn collect_painted_texts(out: &egui::FullOutput) -> Vec<String> {
    let mut texts = Vec::new();
    for clipped in &out.shapes {
        collect_shape_texts(&clipped.shape, &mut texts);
    }
    texts
}

fn collect_visible_text_positions(
    shape: &egui::Shape,
    clip: Rect,
    out: &mut Vec<(String, Pos2)>,
) {
    match shape {
        egui::Shape::Text(t) => {
            let rect = t.galley.rect.translate(t.pos.to_vec2());
            if rect.intersects(clip) {
                let txt = t.galley.text();
                if !txt.is_empty() {
                    out.push((txt.to_owned(), rect.center()));
                }
            }
        }
        egui::Shape::Vec(items) => {
            for item in items {
                collect_visible_text_positions(item, clip, out);
            }
        }
        _ => {}
    }
}

fn visible_texts_with_pos(out: &egui::FullOutput) -> Vec<(String, Pos2)> {
    let mut items = Vec::new();
    for clipped in &out.shapes {
        collect_visible_text_positions(&clipped.shape, clipped.clip_rect, &mut items);
    }
    items
}

fn click_events(pos: Pos2) -> [Vec<Event>; 3] {
    [
        vec![Event::PointerMoved(pos)],
        vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ],
    ]
}

fn make_gradient_png(w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut raw = vec![0u8; (w * h * 3) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 3) as usize;
            let n = ((x.wrapping_mul(97) ^ y.wrapping_mul(193)) & 0xFF) as u8;
            raw[idx] = ((x * 255 / w.max(1)) as u8).wrapping_add(n / 4);
            raw[idx + 1] = ((y * 255 / h.max(1)) as u8).wrapping_add(n / 3);
            raw[idx + 2] = n;
        }
    }
    let enc = PngEncoder::new(&mut out);
    enc.write_image(&raw, w, h, ExtendedColorType::Rgb8)
        .expect("encode rgb png");
    out
}

fn empty_ai_message(role: AiRole, content: impl Into<String>) -> AiMessage {
    AiMessage {
        role,
        content: content.into(),
        reasoning: String::new(),
        reasoning_open: false,
        tool_logs: Vec::new(),
        timeline: Vec::new(),
        error: None,
        undo_ids: Vec::new(),
        exported_files: Vec::new(),
    }
}

struct MinimalSandboxHost {
    wb: Mutex<Workbook>,
    rev_gen: AtomicUsize,
}

impl MinimalSandboxHost {
    fn new_sheet1() -> Self {
        let mut wb = Workbook::new_blank();
        wb.fixture_sheet_mut(0).name = "Sheet1".into();
        wb.fixture_sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("Header".into()),
                formula: None,
            },
        );
        Self {
            wb: Mutex::new(wb),
            rev_gen: AtomicUsize::new(1),
        }
    }
}

impl WorkbookHostPort for MinimalSandboxHost {
    fn current_revision(&self) -> Result<WorkbookRevision, String> {
        Ok(WorkbookRevision::new(
            1,
            self.rev_gen.load(Ordering::SeqCst) as u64,
            1,
        ))
    }

    fn environment_snapshot(&self) -> Result<WorkbookEnvSnapshot, String> {
        Ok(WorkbookEnvSnapshot::default())
    }

    fn check_staleness(&self, expected: WorkbookRevision) -> Result<StaleCheckResult, String> {
        let cur = self.current_revision()?;
        Ok(StaleCheckResult {
            is_stale: cur != expected,
            current_revision: cur,
            reason: None,
        })
    }

    fn execute_read(
        &self,
        _query: ReadQuery,
        _cancel: &CancelToken,
    ) -> Result<JsonValue, String> {
        Ok(json!({}))
    }

    fn preview_patch(
        &self,
        _patch: &WorkbookPatch,
        _cancel: &CancelToken,
    ) -> Result<PatchPreview, String> {
        Err("unused in shadow rollback test".into())
    }

    fn commit_patch(
        &self,
        _patch: WorkbookPatch,
        _cancel: &CancelToken,
    ) -> Result<PatchCommitReceipt, String> {
        Err("unused in shadow rollback test".into())
    }

    fn capture_sandbox_snapshot(
        &self,
        _require_calculated: bool,
        _cancel: &CancelToken,
    ) -> Result<SandboxSnapshot, String> {
        let wb = self.wb.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let rev = self.current_revision()?;
        Ok(SandboxSnapshot::new(rev, true, 0, wb))
    }

    fn commit_staged_sandbox_patch(
        &self,
        _patch: StagedSandboxPatchBox,
        _expected_revision: Option<WorkbookRevision>,
        _cancel: &CancelToken,
    ) -> Result<PatchCommitReceipt, String> {
        Err("host rejected staged patch".into())
    }

    fn await_room_receipt(
        &self,
        _room_tx_id: u64,
        _kind: PendingRoomTxKind,
        _cancel: &CancelToken,
    ) -> Result<PatchCommitReceipt, String> {
        Err("unused in shadow rollback test".into())
    }
}

fn warm_monty_req(code: &str) -> CodeExecRequest {
    CodeExecRequest {
        expected_revision: None,
        code: code.to_owned(),
        summary: "m5p3c-865".to_owned(),
        backend: SandboxBackendKind::Monty,
        mounts: Vec::new(),
        output_dir: None,
        slice: None,
        warm_session: true,
        allow_workbook_writes: true,
        allow_disk_exports: false,
        timeout_ms: Some(15_000),
        max_memory_bytes: None,
    }
}

// ============================================================================
// #756: English Workbook Slimmer localizes categories, stats, and completion status
// ============================================================================

#[test]
fn m5p3c_756_english_workbook_slimmer_localizes_cards_done_and_status() {
    let env = TestEnv::new("m5p3c-756-slim-en");
    let _lang = LangGuard::set(AppLang::EnUs);

    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.app.prefs.lang = AppLang::EnUs as u8;
    i18n::set_current_lang(AppLang::EnUs);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.doc.collab.auto_share = false;
    app.wb.path = Some(env.path("Book.xlsx"));
    app.wb.fixture_sheet_mut(0).name = "Sheet1".into();

    // Seed real data + ghost trailing styles/dimensions + protected sheet
    app.wb.fixture_sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(10.0),
            formula: None,
        },
    );
    app.wb.fixture_sheet_mut(0).set(
        0,
        1,
        Cell {
            value: Value::Empty,
            formula: Some("=IFERROR(RefBroken,0)".into()),
        },
    );
    app.wb.fixture_sheet_mut(0).set(
        0,
        2,
        Cell {
            value: Value::Empty,
            formula: Some("=INDIRECT(\"A1\")".into()),
        },
    );
    let bold_st = app.wb.styles.intern(CellStyle {
        bold: true,
        ..CellStyle::default_dark()
    });
    let _unused_st = app.wb.styles.intern(CellStyle {
        italic: true,
        ..CellStyle::default_dark()
    });
    app.wb.fixture_sheet_mut(0).set_style(220, 0, bold_st);
    app.wb.fixture_sheet_mut(0).rows.set(240, 36.0);
    app.wb.fixture_sheet_mut(0).cols.set(30, 140.0);

    let mut locked = Sheet::new("Locked");
    locked.protection = Some(SheetProtection::default());
    app.wb.sheets.push(locked);

    // Seed broken, referenced-broken, and unreferenced defined names
    app.wb
        .names
        .push(("DeadName".into(), None, "Sheet1!#REF!".into()));
    app.wb
        .names
        .push(("RefBroken".into(), None, "Sheet1!#REF!".into()));
    app.wb
        .names
        .push(("UnusedName".into(), None, "Sheet1!$A$1".into()));

    // Seed duplicate compressible PNGs + orphan embedded cell image
    let big_png = make_gradient_png(640, 480);
    app.wb.fixture_sheet_mut(0).pictures.push(Picture {
        rect: (1, 1, 5, 4),
        part: "xl/media/image1.png".into(),
        data: Some(Arc::new(big_png.clone())),
        ext: "png".into(),
        name: "Photo1".into(),
        ..Picture::default()
    });
    app.wb.fixture_sheet_mut(0).pictures.push(Picture {
        rect: (6, 1, 10, 4),
        part: "xl/media/image2.png".into(),
        data: Some(Arc::new(big_png.clone())),
        ext: "png".into(),
        name: "Photo2".into(),
        ..Picture::default()
    });
    app.wb.fixture_sheet_mut(0).pictures_dirty = true;
    app.wb.cell_images.insert(
        "ID_ORPHAN".into(),
        CellImage {
            data: Arc::new(big_png),
            ext: "png".into(),
            alt: "Orphan".into(),
            width: 640,
            height: 480,
        },
    );
    app.wb.cell_image_catalog.insert("ID_ORPHAN".into());

    let analysis = analyze_workbook_with_disk(&app.wb);
    assert!(analysis.total_ghost_items() > 0);
    assert_eq!(analysis.broken_names.len(), 1);
    assert_eq!(analysis.referenced_broken_names.len(), 1);
    assert_eq!(analysis.unreferenced_names.len(), 1);
    assert!(analysis.compressible_image_count >= 2);
    assert_eq!(analysis.duplicate_media_items, 1);
    assert_eq!(analysis.orphan_cell_image_ids.len(), 1);

    let mut dlg =
        WbSlimmerDialog::new_ready_for_test(app.doc_uid, app.workspace.wb_epoch, analysis);
    dlg.opts.auto_backup = false;
    dlg.opts.clean_unreferenced_names = true;
    dlg.ghost_sheets_expanded = true;
    dlg.unref_names_expanded = true;
    dlg.ref_broken_names_expanded = true;
    app.dialogs.data.wb_slimmer_dlg = Some(Box::new(dlg));

    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 2600.0));
    let run_frame = |app: &mut SheetApp, events: Vec<Event>| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| app.draw_wb_slimmer_dialog(ctx),
        )
    };

    // 1. Ready state (3+ passes so centered egui::Window layout and button coordinates settle)
    let _ = run_frame(&mut app, Vec::new());
    let _ = run_frame(&mut app, Vec::new());
    let ready_out = run_frame(&mut app, Vec::new());
    let ready_texts = collect_painted_texts(&ready_out);
    let ready_joined = ready_texts.join("\n");
    assert!(
        ready_joined.contains("Workbook Slimmer"),
        "expected English dialog title: {ready_joined}"
    );
    let cjk_ready: Vec<&String> = ready_texts
        .iter()
        .filter(|t| contains_cjk_or_fullwidth(t))
        .collect();
    assert!(
        cjk_ready.is_empty(),
        "English Workbook Slimmer Ready view must not paint Chinese copy: {cjk_ready:?}"
    );

    // 2. Click "Slim Workbook" and wait for real background apply + commit
    let slim_pos = visible_texts_with_pos(&ready_out)
        .into_iter()
        .find(|(t, _)| t == "Slim Workbook")
        .map(|(_, p)| p)
        .expect("Slim Workbook button must be visible in English Ready view");
    for evs in click_events(slim_pos) {
        let _ = run_frame(&mut app, evs);
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut done_texts = Vec::new();
    while Instant::now() < deadline {
        let out = run_frame(&mut app, Vec::new());
        let texts = collect_painted_texts(&out);
        if texts.iter().any(|t| t.contains("Workbook slimming complete")) {
            done_texts = texts;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !done_texts.is_empty(),
        "timed out waiting for Workbook Slimmer Done phase; status={:?}",
        app.status
    );
    assert!(
        app.wb.names.iter().all(|(n, _, _)| n != "DeadName"),
        "DeadName should be removed by real slim commit"
    );
    assert!(app.undo.depth().0 >= 1, "slim commit must record undo step");

    // Verify real completion status in SheetApp::status is localized to English
    assert!(
        !app.status.is_empty() && !contains_cjk_or_fullwidth(&app.status),
        "English slim completion status must not be Chinese: {:?}",
        app.status
    );
    let cjk_done: Vec<&String> = done_texts
        .iter()
        .filter(|t| contains_cjk_or_fullwidth(t))
        .collect();
    assert!(
        cjk_done.is_empty(),
        "English Workbook Slimmer Done view must not paint Chinese copy: {cjk_done:?}"
    );

    // 3. Also verify Done footnotes with skipped-not-smaller images, protected sheets, and backup
    app.dialogs
        .data
        .wb_slimmer_dlg
        .as_mut()
        .expect("dialog open")
        .on_commit_succeeded(SlimCompletionReport {
            summary: SlimExecutionSummary {
                ghost_style_cells_removed: 1,
                names_removed: 1,
                styles_compacted_on_save: true,
                images_compressed: 1,
                skipped_protected_sheets: vec!["Locked".into()],
                ..Default::default()
            },
            before_bytes_ref: 256 * 1024,
            before_is_exact_disk: false,
            images_skipped_not_smaller: 2,
            backup_receipt: Some(PreSlimBackupReceipt {
                snap_id: "snap_001".into(),
                title: "Book".into(),
                created_hhmm: "12:00".into(),
                display_name: "Book · 12:00".into(),
            }),
        });
    let _ = run_frame(&mut app, Vec::new());
    let footnotes_out = run_frame(&mut app, Vec::new());
    let footnote_texts = collect_painted_texts(&footnotes_out);
    let cjk_footnotes: Vec<&String> = footnote_texts
        .iter()
        .filter(|t| contains_cjk_or_fullwidth(t))
        .collect();
    assert!(
        cjk_footnotes.is_empty(),
        "English Done footnotes must not paint Chinese copy: {cjk_footnotes:?}"
    );
}

// ============================================================================
// #757: Slimmer separates actual disk file size from estimated unsaved media baseline
// ============================================================================

#[test]
fn m5p3c_757_slimmer_separates_actual_disk_size_from_unsaved_media_estimate() {
    let env = TestEnv::new("m5p3c-757-slim-size");
    let disk_path = env.path("small_disk.xlsx");

    let mut base_wb = Workbook::new_blank();
    base_wb.fixture_sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Text("Baseline".into()),
            formula: None,
        },
    );
    sheetcore::xlsx::save_atomic(&disk_path, &base_wb).expect("save small baseline xlsx");
    let disk_len = std::fs::metadata(&disk_path).expect("stat small baseline").len();
    assert!(disk_len < 16 * 1024, "baseline workbook should be small, got {disk_len}");

    // Insert a large unsaved PNG in memory without saving to disk
    let big_png = make_gradient_png(800, 600);
    assert!(
        big_png.len() as u64 > disk_len * 10,
        "unsaved PNG ({}) must dwarf disk file ({disk_len})",
        big_png.len()
    );

    let mut unsaved_wb = sheetcore::xlsx::load(&disk_path).expect("load baseline");
    unsaved_wb.path = Some(disk_path.clone());
    unsaved_wb.fixture_sheet_mut(0).pictures.push(Picture {
        rect: (1, 1, 8, 6),
        part: "xl/media/unsaved_big.png".into(),
        data: Some(Arc::new(big_png.clone())),
        ext: "png".into(),
        name: "UnsavedBig".into(),
        ..Picture::default()
    });
    unsaved_wb.fixture_sheet_mut(0).pictures_dirty = true;

    let analysis = analyze_workbook_with_disk(&unsaved_wb);
    let opts = SlimOptions {
        auto_backup: false,
        ..SlimOptions::default()
    };
    let est = analysis.estimate_savings(&opts);
    assert_eq!(analysis.disk_file_bytes, Some(disk_len));
    assert_eq!(analysis.total_media_bytes, big_png.len() as u64);
    assert!(est.before_bytes >= analysis.total_media_bytes);
    assert!(
        !est.before_is_exact_disk,
        "estimated unsaved media baseline ({}) must NOT set before_is_exact_disk=true when disk file is only {disk_len} bytes",
        est.before_bytes
    );

    let disk_str = format_bytes(disk_len);
    let est_str = format_bytes(est.before_bytes);

    // Check Ready and Done UI in both ZH and EN
    for lang in [AppLang::ZhCn, AppLang::EnUs] {
        let _guard = LangGuard::set(lang);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.prefs.lang = lang as u8;
        i18n::set_current_lang(lang);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.wb = unsaved_wb.clone();

        let mut dlg = WbSlimmerDialog::new_ready_for_test(
            app.doc_uid,
            app.workspace.wb_epoch,
            analysis.clone(),
        );
        dlg.opts.auto_backup = false;
        app.dialogs.data.wb_slimmer_dlg = Some(Box::new(dlg));

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1400.0, 1800.0));
        let run_frame = |app: &mut SheetApp, events: Vec<Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| app.draw_wb_slimmer_dialog(ctx),
            )
        };

        let _ = run_frame(&mut app, Vec::new());
        let _ = run_frame(&mut app, Vec::new());
        let ready_out = run_frame(&mut app, Vec::new());
        let ready_joined = collect_painted_texts(&ready_out).join("\n");
        let (est_lbl, wrong_disk_lbl, apply_btn, done_banner) = match lang {
            AppLang::EnUs => (
                "Estimated size",
                "Current file size",
                "Slim Workbook",
                "Workbook slimming complete",
            ),
            _ => (
                "当前估算体积",
                "当前文件体积",
                "一键瘦身",
                "工作簿瘦身已完成",
            ),
        };
        assert!(
            ready_joined.contains(est_lbl) && !ready_joined.contains(wrong_disk_lbl),
            "{lang:?} Ready view must label inflated unsaved media baseline as {est_lbl}, not {wrong_disk_lbl}:\n{ready_joined}"
        );
        assert!(
            ready_joined.contains(&est_str) && ready_joined.contains(&disk_str),
            "{lang:?} Ready view must display both estimated baseline ({est_str}) and actual disk file size ({disk_str}):\n{ready_joined}"
        );

        let btn_pos = visible_texts_with_pos(&ready_out)
            .into_iter()
            .find(|(t, _)| t == apply_btn)
            .map(|(_, p)| p)
            .unwrap_or_else(|| panic!("missing {apply_btn} button"));
        for evs in click_events(btn_pos) {
            let _ = run_frame(&mut app, evs);
        }

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut done_joined = String::new();
        let mut last_joined = String::new();
        while Instant::now() < deadline {
            let out = run_frame(&mut app, Vec::new());
            let joined = collect_painted_texts(&out).join("\n");
            if joined.contains(done_banner) {
                done_joined = joined;
                break;
            }
            last_joined = joined;
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !done_joined.is_empty(),
            "{lang:?} timed out waiting for Done view (status={:?}):\n{last_joined}",
            app.status
        );
        assert!(
            done_joined.contains(est_lbl) && !done_joined.contains(wrong_disk_lbl),
            "{lang:?} Done view must label baseline as {est_lbl}, not {wrong_disk_lbl}:\n{done_joined}"
        );
        assert!(
            done_joined.contains(&est_str) && done_joined.contains(&disk_str),
            "{lang:?} Done view must display both estimated baseline ({est_str}) and actual disk file size ({disk_str}):\n{done_joined}"
        );
        assert!(
            done_joined.contains('%'),
            "{lang:?} Done view should show percentage relative to estimated baseline:\n{done_joined}"
        );
    }

    // Control: once the large PNG IS saved on disk, exact disk size holds
    let saved_path = env.path("saved_with_media.xlsx");
    sheetcore::xlsx::save_atomic(&saved_path, &unsaved_wb).expect("save with media");
    let saved_disk_len = std::fs::metadata(&saved_path).expect("stat saved").len();
    let mut reloaded = sheetcore::xlsx::load(&saved_path).expect("reload with media");
    reloaded.path = Some(saved_path.clone());
    let saved_analysis = analyze_workbook_with_disk(&reloaded);
    let saved_est = saved_analysis.estimate_savings(&opts);
    assert!(
        saved_est.before_is_exact_disk,
        "saved workbook whose disk size covers its media should keep before_is_exact_disk=true"
    );
    assert_eq!(saved_est.before_bytes, saved_disk_len);
}

// ============================================================================
// #865: Rejected staged patch rolls back shadowed_builtins alongside interpreter
// ============================================================================

#[test]
fn m5p3c_865_rejected_staged_patch_rolls_back_shadowed_builtins_preflight() {
    let _env = TestEnv::new("m5p3c-865-shadow-rb");
    let host = MinimalSandboxHost::new_sheet1();
    let cancel = CancelToken::new();
    let sheets = vec!["Sheet1".to_owned()];

    let bad_set_cell = warm_monty_req("wb_set_cell(0, 1, 'bad_row')");
    let unknown_helper = warm_monty_req("wb_only_in_rejected()");

    // Clean session baseline: both bad built-in args and unknown wb_* fail preflight
    let clean = MontyBackend::new();
    assert!(
        clean
            .preflight_with_context(&bad_set_cell, &sheets, &cancel)
            .is_err(),
        "clean session must reject 0-based row in wb_set_cell"
    );
    assert!(
        clean
            .preflight_with_context(&unknown_helper, &sheets, &cancel)
            .is_err(),
        "clean session must reject unknown wb_* helper"
    );

    // Scenario A: first warm execution stages a write and shadows wb_set_cell, then host rejects
    let backend = MontyBackend::new();
    let staged_and_shadow = warm_monty_req(concat!(
        "wb_set_cell(1, 1, 'staged', sheet='Sheet1')\n",
        "wb_set_cell = lambda *args, **kwargs: None\n",
        "def wb_only_in_rejected():\n",
        "    return 1\n",
        "1",
    ));
    let out1 = backend
        .execute(staged_and_shadow, &host, &cancel, &mut |_| {})
        .expect("warm exec 1");
    assert!(out1.ok, "unexpected error: {:?}", out1.error);
    assert!(out1.staged_patch.is_some(), "expected staged workbook patch");
    assert!(backend.has_warm_session());

    // Host rejects staged patch -> schedules rollback
    backend.reject_last_exec();

    let err_after_reject = backend
        .preflight_with_context(&bad_set_cell, &sheets, &cancel)
        .expect_err("after reject_last_exec, shadowed wb_set_cell must be rolled back for preflight");
    assert!(
        err_after_reject.contains("行号"),
        "expected row coordinate preflight error, got: {err_after_reject}"
    );

    let unknown_err = backend
        .preflight_with_context(&unknown_helper, &sheets, &cancel)
        .expect_err("after rejecting the only warm exec, unknown wb_* must fail preflight like a clean session");
    assert!(
        unknown_err.contains("未注册宿主函数"),
        "expected unknown host function preflight error, got: {unknown_err}"
    );

    // Executing bad call after rejection fails at preflight, while valid call uses real wb_set_cell
    let out_bad = backend
        .execute(bad_set_cell.clone(), &host, &cancel, &mut |_| {})
        .expect("exec bad after reject");
    assert!(!out_bad.ok);
    assert_eq!(out_bad.error_code.as_deref(), Some("preflight_error"));

    let out_good = backend
        .execute(
            warm_monty_req("wb_set_cell(2, 1, 'restored', sheet='Sheet1')\n2"),
            &host,
            &cancel,
            &mut |_| {},
        )
        .expect("exec valid after reject");
    assert!(out_good.ok, "unexpected error: {:?}", out_good.error);
    assert!(
        out_good.staged_patch.is_some(),
        "real wb_set_cell builtin must remain active after interpreter rollback"
    );

    // Scenario B: committed Exec 1 shadow is preserved when Exec 2 is rejected
    let backend2 = MontyBackend::new();
    let commit_shadow = warm_monty_req("wb_read_range = lambda *args, **kwargs: 'custom'\n1");
    let c1 = backend2
        .execute(commit_shadow, &host, &cancel, &mut |_| {})
        .expect("committed exec 1");
    assert!(c1.ok, "unexpected error: {:?}", c1.error);

    let reject_shadow = warm_monty_req(
        "wb_set_cell(1, 1, 'staged2', sheet='Sheet1')\n\
         wb_set_cell = lambda *args, **kwargs: None\n\
         2",
    );
    let c2 = backend2
        .execute(reject_shadow, &host, &cancel, &mut |_| {})
        .expect("rejected exec 2");
    assert!(c2.ok && c2.staged_patch.is_some());
    backend2.reject_last_exec();

    // Exec 2's shadow of wb_set_cell must be rolled back...
    assert!(
        backend2
            .preflight_with_context(&bad_set_cell, &sheets, &cancel)
            .is_err(),
        "rejected exec 2's wb_set_cell shadow must be rolled back"
    );
    // ...while Exec 1's committed shadow of wb_read_range stays intact (even after repeated reject)
    let custom_read = warm_monty_req("wb_read_range(1, 2, 3, 4, 5)");
    assert!(
        backend2
            .preflight_with_context(&custom_read, &sheets, &cancel)
            .is_ok(),
        "committed exec 1's wb_read_range shadow must survive rejecting exec 2"
    );
    backend2.reject_last_exec();
    assert!(
        backend2
            .preflight_with_context(&custom_read, &sheets, &cancel)
            .is_ok(),
        "idempotent second reject_last_exec must not clobber earlier committed shadow state"
    );
}

// ============================================================================
// #866: First mid-turn user steer is not counted as completed/failed sheet action
// ============================================================================

#[test]
fn m5p3c_866_first_mid_turn_steer_not_counted_as_sheet_action_or_failure() {
    let _env = TestEnv::new("m5p3c-866-steer-count");

    for lang in [AppLang::ZhCn, AppLang::EnUs] {
        let _guard = LangGuard::set(lang);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.ai.open = true;
        app.ai.bound_doc_uid = Some(app.doc_uid);
        app.ai.bound_session_key = Some(app.ai_session_binding_key());
        let (handle, rx, tx) = offline_steer_events_for_render_tests();
        app.ai.runtime_session = Some(handle);

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1640.0, 1050.0));
        let run_frame = |app: &mut SheetApp, events: Vec<Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| app.draw_ai_panel(ctx),
            )
        };
        let settle = |app: &mut SheetApp| {
            for _ in 0..4 {
                let _ = run_frame(app, Vec::new());
            }
            run_frame(app, Vec::new())
        };

        for (turn_idx, steer_text) in ["请检查错误", "按月份合计"].into_iter().enumerate() {
            let turn_id = turn_idx as u64 + 1;
            let emit = |msg: EventMsg| {
                tx.send(RuntimeEvent {
                    attempt: 0,
                    seq: 1,
                    turn_id: Some(turn_id),
                    timestamp_ms: 1,
                    msg,
                })
                .expect("send offline event");
            };

            app.ai
                .messages
                .push(empty_ai_message(AiRole::User, format!("Summarize {turn_id}")));
            app.ai.messages.push(empty_ai_message(AiRole::Assistant, ""));
            app.ai.busy = true;
            emit(EventMsg::TurnStarted {
                turn_id,
                config_summary: String::new(),
            });
            app.poll_ai(&ctx);

            app.ai.draft = steer_text.to_owned();
            let before_out = settle(&mut app);
            let steer_pos = visible_texts_with_pos(&before_out)
                .into_iter()
                .find(|(t, _)| t == "插话" || t == "Steer")
                .map(|(_, p)| p)
                .expect("Steer button must be visible while turn is busy");
            for evs in click_events(steer_pos) {
                let _ = run_frame(&mut app, evs);
            }
            assert!(
                app.ai.draft.is_empty(),
                "{lang:?} clicking Steer must submit and clear draft"
            );
            assert!(
                matches!(rx.try_recv(), Ok((Op::Steer { .. }, _))),
                "{lang:?} clicking Steer must emit Op::Steer"
            );

            // Before SteerApplied (timeline still empty, zero real tool calls):
            let pending_out = settle(&mut app);
            let pending_texts = collect_painted_texts(&pending_out);
            let pending_joined = pending_texts.join("\n");
            assert!(
                pending_joined.contains(steer_text),
                "{lang:?} pending steer {steer_text:?} must be displayed:\n{pending_joined}"
            );
            for forbidden in [
                "正在执行表格操作",
                "已完成",
                "表格操作",
                "项失败",
                "Running sheet actions",
                "sheet actions",
                "failed",
            ] {
                assert!(
                    !pending_joined.contains(forbidden),
                    "{lang:?} turn {turn_id} pending steer {steer_text:?} must NOT be counted as tool action/failure ({forbidden}):\n{pending_joined}"
                );
            }

            // After SteerApplied: pending steer transitions cleanly to applied timeline entry
            emit(EventMsg::SteerApplied {
                turn_id,
                item_id: turn_id * 10,
                text: steer_text.to_owned(),
                attachments: Vec::new(),
            });
            app.poll_ai(&ctx);
            let applied_out = settle(&mut app);
            let applied_texts = collect_painted_texts(&applied_out);
            let applied_joined = applied_texts.join("\n");
            let occurrences = applied_texts
                .iter()
                .filter(|t| t.contains(steer_text))
                .count();
            assert_eq!(
                occurrences, 1,
                "{lang:?} steer {steer_text:?} should appear exactly once after SteerApplied (no duplicate pending + applied cards):\n{applied_joined}"
            );
            assert!(
                !applied_joined.contains("表格操作") && !applied_joined.contains("sheet actions"),
                "{lang:?} applied steer with zero tools must not show sheet action count:\n{applied_joined}"
            );

            emit(EventMsg::TurnCompleted {
                turn_id,
                status: TurnEndStatus::Completed,
                final_text: "Done".into(),
                usage: TokenUsage::default(),
                undo_ids: Vec::new(),
                exported_files: Vec::new(),
                completion_notes: Vec::new(),
            });
            app.poll_ai(&ctx);
            let done_out = settle(&mut app);
            let done_joined = collect_painted_texts(&done_out).join("\n");
            assert!(
                !done_joined.contains("表格操作") && !done_joined.contains("sheet actions"),
                "{lang:?} completed steer-only turn must not show sheet action count:\n{done_joined}"
            );
        }
    }
}

// ============================================================================
// #963: English AI UI localizes Python scope, Settings tool options, and preview headers
// ============================================================================

#[test]
fn m5p3c_963_english_ai_ui_localizes_python_scope_settings_and_preview_headers() {
    let env = TestEnv::new("m5p3c-963-ai-en");
    let _lang = LangGuard::set(AppLang::EnUs);

    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.app.prefs.lang = AppLang::EnUs as u8;
    i18n::set_current_lang(AppLang::EnUs);
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    app.app.autosave = false;
    app.doc.collab.auto_share = false;
    app.ai.open = true;
    app.ai.bound_doc_uid = Some(app.doc_uid);
    app.ai.bound_session_key = Some(app.ai_session_binding_key());
    let (handle, _rx, tx) = offline_steer_events_for_render_tests();
    app.ai.runtime_session = Some(handle);

    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1300.0, 1050.0));
    let render_panel = |app: &mut SheetApp| {
        for _ in 0..3 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| app.draw_ai_panel(ctx),
            );
        }
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| app.draw_ai_panel(ctx),
        );
        collect_painted_texts(&out).join("\n")
    };

    // 1a. Python approval card (Monty, 0 attachments, default export dir, collapsed code)
    app.ai.busy = true;
    tx.send(RuntimeEvent {
        attempt: 0,
        seq: 1,
        turn_id: Some(1),
        timestamp_ms: 1,
        msg: EventMsg::ApprovalRequested {
            request: ApprovalRequest {
                approval_id: 1,
                turn_id: 1,
                call_id: "py_1".into(),
                tool_name: "run_python".into(),
                risk: RiskLevel::DestructiveOrExternal,
                summary: "Count the records".into(),
                detail: Some("Python".into()),
                suggested_session_rule: None,
                preview: None,
                captured_revision: None,
            },
        },
    })
    .unwrap();
    app.poll_ai(&ctx);
    if let Some(py) = app.ai.pending_python.as_mut() {
        py.code = "x = 1\ny = 2\n".into();
        py.code_open = false;
    }
    let py_default_txt = render_panel(&mut app);
    assert!(
        py_default_txt.contains("Confirm Python Script"),
        "expected English Python confirm title:\n{py_default_txt}"
    );
    for cn in [
        "只读附带",
        "导出目录",
        "隔离边界",
        "Python 脚本源码",
        "展开审阅",
        "收起",
    ] {
        assert!(
            !py_default_txt.contains(cn),
            "English Python approval card (default scope) must not contain Chinese {cn:?}:\n{py_default_txt}"
        );
    }

    // 1b. Python approval card (mounted read-only CSV + custom export dir + OS Python + expanded)
    let csv_file = env.path("branch_2026.csv");
    std::fs::write(&csv_file, b"item,amount\nA,100\n").unwrap();
    let export_dir = env.path("Exports_Q4");
    std::fs::create_dir_all(&export_dir).unwrap();
    let uid = app.doc_uid;
    app.ai.mount_dropped_sandbox_dirs(uid, vec![csv_file]);
    app.ai.sandbox_output_dir = Some(export_dir);
    tx.send(RuntimeEvent {
        attempt: 0,
        seq: 2,
        turn_id: Some(1),
        timestamp_ms: 2,
        msg: EventMsg::ApprovalRequested {
            request: ApprovalRequest {
                approval_id: 2,
                turn_id: 1,
                call_id: "py_2".into(),
                tool_name: "run_python".into(),
                risk: RiskLevel::DestructiveOrExternal,
                summary: "Export summary".into(),
                detail: Some("本机隔离 Python".into()),
                suggested_session_rule: None,
                preview: None,
                captured_revision: None,
            },
        },
    })
    .unwrap();
    app.poll_ai(&ctx);
    if let Some(py) = app.ai.pending_python.as_mut() {
        py.code = "x = 1\ny = 2\n".into();
        py.code_open = true;
    }
    let py_mounted_txt = render_panel(&mut app);
    assert!(
        py_mounted_txt.contains("branch_2026.csv") && py_mounted_txt.contains("Exports_Q4"),
        "expected attachment and export dir names:\n{py_mounted_txt}"
    );
    for cn in [
        "只读附带",
        "导出目录",
        "隔离边界",
        "Python 脚本源码",
        "展开审阅",
        "收起",
        "导出至 ",
    ] {
        assert!(
            !py_mounted_txt.contains(cn),
            "English Python approval card (mounted scope) must not contain Chinese {cn:?}:\n{py_mounted_txt}"
        );
    }

    // 2. Settings panel with Advanced Settings expanded (tool call & streaming options)
    tx.send(RuntimeEvent {
        attempt: 0,
        seq: 3,
        turn_id: Some(1),
        timestamp_ms: 3,
        msg: EventMsg::ApprovalResolved {
            turn_id: 1,
            approval_id: 2,
            call_id: "py_2".into(),
            tool_name: "run_python".into(),
            decision: ApprovalDecision::Approve,
        },
    })
    .unwrap();
    app.poll_ai(&ctx);
    app.ai.busy = false;
    app.ai.settings_open = true;
    app.ai.advanced_settings_open = true;
    let settings_txt = render_panel(&mut app);
    assert!(
        settings_txt.contains("Model Configuration") && settings_txt.contains("Advanced Settings"),
        "expected English Settings headers:\n{settings_txt}"
    );
    for cn in [
        "启用原生工具调用",
        "纯文本指令",
        "兼容旧版流式网关",
        "放宽分段结束校验",
        "老旧内网中转代理",
    ] {
        assert!(
            !settings_txt.contains(cn),
            "English AI Settings panel must not contain Chinese {cn:?}:\n{settings_txt}"
        );
    }

    // 3. Approval preview diff table headers & empty-cell marker
    app.ai.settings_open = false;
    app.ai.busy = true;
    let preview = PatchPreview {
        summary: "Update totals".into(),
        risk: RiskLevel::ReversibleWrite,
        overwritten_non_blank_cells: 1,
        clears_non_blank: Some(false),
        requires_private_parts_consent: false,
        lifts_sheet_protection: false,
        sheet_previews: vec![SheetPatchPreview {
            sheet_idx: 0,
            sheet_name: "Sheet1".into(),
            rects: vec![(0, 0, 1, 0)],
            cells: vec![
                PatchDiffEntry {
                    row: 0,
                    col: 0,
                    before: String::new(),
                    after: "100".into(),
                },
                PatchDiffEntry {
                    row: 1,
                    col: 0,
                    before: "50".into(),
                    after: "200".into(),
                },
            ],
        }],
        captured_revision: WorkbookRevision::new(app.doc_uid, app.doc_gen, app.workspace.wb_epoch),
        settled_pending_calc: false,
        notes: Vec::new(),
    };
    tx.send(RuntimeEvent {
        attempt: 0,
        seq: 4,
        turn_id: Some(2),
        timestamp_ms: 4,
        msg: EventMsg::ApprovalRequested {
            request: ApprovalRequest {
                approval_id: 3,
                turn_id: 2,
                call_id: "patch_1".into(),
                tool_name: "apply_workbook_patch".into(),
                risk: RiskLevel::ReversibleWrite,
                summary: "Update totals".into(),
                detail: None,
                suggested_session_rule: None,
                preview: Some(preview),
                captured_revision: None,
            },
        },
    })
    .unwrap();
    app.poll_ai(&ctx);
    let preview_txt = render_panel(&mut app);
    assert!(
        preview_txt.contains("Confirm Sheet Changes") && preview_txt.contains("A1"),
        "expected English sheet confirmation card and diff row:\n{preview_txt}"
    );
    for cn in [
        "预览明细",
        "条示例",
        "位置",
        "原值 / 公式",
        "新值 / 公式",
        "（空）",
    ] {
        assert!(
            !preview_txt.contains(cn),
            "English approval preview table must not contain Chinese {cn:?}:\n{preview_txt}"
        );
    }
}

// ============================================================================
// #1154: Audit empty-state message matches disabled / pending / tracked / unsupported
// ============================================================================

#[test]
fn m5p3c_1154_audit_empty_state_reflects_disabled_pending_tracked_and_unsupported() {
    let env = TestEnv::new("m5p3c-1154-audit-empty");

    let render_empty_line = |app: &mut SheetApp, ctx: &egui::Context, lang: AppLang| -> String {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1100.0, 800.0));
        let mut out = egui::FullOutput::default();
        for _ in 0..2 {
            out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut jump = None;
                        let mut revert = None;
                        app.draw_unified_audit_panel(ui, &mut jump, &mut revert);
                    });
                },
            );
        }
        let texts = collect_painted_texts(&out);
        let prefix = match lang {
            AppLang::EnUs => "No edits yet",
            _ => "尚无编辑修改记录",
        };
        texts
            .into_iter()
            .find(|t| t.starts_with(prefix))
            .unwrap_or_else(|| panic!("missing empty-state message starting with {prefix:?}"))
    };

    for lang in [AppLang::ZhCn, AppLang::EnUs] {
        let _guard = LangGuard::set(lang);

        // 1. Default OFF blank workbook
        let ctx_off = egui::Context::default();
        crate::install_fonts(&ctx_off);
        let mut app_off = SheetApp::new_with_context(&ctx_off, None);
        app_off.app.prefs.lang = lang as u8;
        i18n::set_current_lang(lang);
        assert!(app_off.wb.audit.log.is_none());
        assert!(!app_off.doc.audit.audit_state.auto_enable_active(&app_off.wb));
        assert!(app_off.doc.audit.audit_state.can_opt_in(&app_off.wb));
        let off_msg = render_empty_line(&mut app_off, &ctx_off, lang);
        match lang {
            AppLang::EnUs => {
                assert!(
                    !off_msg.contains("Press Ctrl+S to sign and save in .xlsx"),
                    "default-off EN empty state must not claim Ctrl+S signs automatically: {off_msg}"
                );
                let low = off_msg.to_ascii_lowercase();
                assert!(
                    low.contains("off") || low.contains("session"),
                    "default-off EN empty state must clarify audit is off/session-only: {off_msg}"
                );
            }
            _ => {
                assert!(
                    !off_msg.contains("按 Ctrl+S 保存 .xlsx 时自动签名保护"),
                    "default-off ZH empty state must not claim Ctrl+S signs automatically: {off_msg}"
                );
                assert!(
                    off_msg.contains("未开启") || off_msg.contains("本次会话"),
                    "default-off ZH empty state must clarify audit is off/session-only: {off_msg}"
                );
            }
        }

        // 2. Pending opt-in (user opted in, awaiting first Ctrl+S save)
        app_off.opt_in_audit_for_current_workbook(false);
        assert!(app_off.wb.audit.log.is_none());
        assert!(app_off.doc.audit.audit_state.auto_enable_active(&app_off.wb));
        let pending_msg = render_empty_line(&mut app_off, &ctx_off, lang);
        assert_ne!(
            pending_msg, off_msg,
            "{lang:?} pending-enable empty state must differ from default-off empty state"
        );
        assert!(
            pending_msg.contains("Ctrl+S") && pending_msg.contains(".xlsx"),
            "{lang:?} pending-enable empty state should mention Ctrl+S and .xlsx: {pending_msg}"
        );

        // 3. Tracked workbook (active signed audit log, 0 edits after genesis)
        let ctx_tracked = egui::Context::default();
        crate::install_fonts(&ctx_tracked);
        let mut app_tracked = SheetApp::new_with_context(&ctx_tracked, None);
        app_tracked.app.prefs.lang = lang as u8;
        i18n::set_current_lang(lang);
        app_tracked.app.my_name = "Auditor".into();
        app_tracked.enable_audit_for_current_workbook();
        assert!(app_tracked.wb.audit.log.is_some());
        let tracked_msg = render_empty_line(&mut app_tracked, &ctx_tracked, lang);
        assert_ne!(
            tracked_msg, off_msg,
            "{lang:?} tracked empty state must differ from default-off empty state"
        );
        assert!(
            tracked_msg.contains("Ctrl+S") && tracked_msg.contains(".xlsx"),
            "{lang:?} tracked empty state should mention Ctrl+S and .xlsx: {tracked_msg}"
        );

        // 4. Unsupported format (.xls)
        let ctx_xls = egui::Context::default();
        crate::install_fonts(&ctx_xls);
        let mut app_xls = SheetApp::new_with_context(&ctx_xls, None);
        app_xls.app.prefs.lang = lang as u8;
        i18n::set_current_lang(lang);
        app_xls.wb.path = Some(env.path("legacy.xls"));
        assert!(!app_xls.doc.audit.audit_state.can_opt_in(&app_xls.wb));
        let xls_msg = render_empty_line(&mut app_xls, &ctx_xls, lang);
        match lang {
            AppLang::EnUs => {
                assert!(
                    !xls_msg.contains("Press Ctrl+S to sign and save in .xlsx"),
                    "unsupported-format EN empty state must not claim Ctrl+S signs: {xls_msg}"
                );
                let low = xls_msg.to_ascii_lowercase();
                assert!(
                    low.contains("format") && low.contains(".xlsx"),
                    "unsupported-format EN empty state must mention format and .xlsx: {xls_msg}"
                );
            }
            _ => {
                assert!(
                    !xls_msg.contains("按 Ctrl+S 保存 .xlsx 时自动签名保护"),
                    "unsupported-format ZH empty state must not claim Ctrl+S signs: {xls_msg}"
                );
                assert!(
                    xls_msg.contains("格式") && xls_msg.contains(".xlsx"),
                    "unsupported-format ZH empty state must mention format and .xlsx: {xls_msg}"
                );
            }
        }
    }
}

// ============================================================================
// #1158: Backstage Document Info explicitly labels active-sheet cell count
// ============================================================================

#[test]
fn m5p3c_1158_backstage_info_explicitly_labels_active_sheet_cell_count() {
    let _env = TestEnv::new("m5p3c-1158-bs-count");

    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.app.prefs.lang = AppLang::EnUs as u8;
    i18n::set_current_lang(AppLang::EnUs);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.backstage = true;
    app.app.backstage_page = 0;

    // Sheet 0 empty (0 cells), Sheet 1 has 2 cells -> workbook total = 2
    let mut sh2 = Sheet::new("DataSheet");
    sh2.set(
        0,
        0,
        Cell {
            value: Value::Number(10.0),
            formula: None,
        },
    );
    sh2.set(
        0,
        1,
        Cell {
            value: Value::Number(20.0),
            formula: None,
        },
    );
    app.wb.sheets.push(sh2);

    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 800.0));
    for lang in [AppLang::ZhCn, AppLang::EnUs] {
        let _guard = LangGuard::set(lang);
        for (active_idx, expected_cells) in [(0usize, 0usize), (1, 2), (0, 0)] {
            app.sheet_idx = active_idx;
            let mut out = egui::FullOutput::default();
            for _ in 0..2 {
                out = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ctx| app.backstage_ui(ctx),
                );
            }
            let texts = collect_painted_texts(&out);
            match lang {
                AppLang::EnUs => {
                    assert!(
                        texts.iter().any(|t| t == "Cells (active sheet)"),
                        "EN backstage info must explicitly label active-sheet cell count (active={active_idx}): {texts:?}"
                    );
                    assert!(
                        !texts.iter().any(|t| t == "Cells"),
                        "EN backstage info must not use bare ambiguous \"Cells\" label: {texts:?}"
                    );
                    assert!(
                        texts.iter().any(|t| t == &expected_cells.to_string()),
                        "EN backstage info must show active count {expected_cells}: {texts:?}"
                    );
                }
                _ => {
                    assert!(
                        texts.iter().any(|t| t == "当前工作表单元格"),
                        "ZH backstage info must explicitly label active-sheet cell count (active={active_idx}): {texts:?}"
                    );
                    assert!(
                        !texts.iter().any(|t| t == "单元格"),
                        "ZH backstage info must not use bare ambiguous \"单元格\" label: {texts:?}"
                    );
                    let want = format!("{expected_cells} 个");
                    assert!(
                        texts.iter().any(|t| t == &want),
                        "ZH backstage info must show active count {want:?}: {texts:?}"
                    );
                    assert!(
                        texts.iter().any(|t| t == "2 张"),
                        "ZH backstage info must keep workbook sheet count \"2 张\": {texts:?}"
                    );
                }
            }
        }
    }
}

// ============================================================================
// #1160: Options language selector buttons localize AccessKit labels per active language
// ============================================================================

#[test]
fn m5p3c_1160_options_language_buttons_localize_accesskit_labels() {
    let _env = TestEnv::new("m5p3c-1160-bs-lang");
    let _guard = LangGuard::set(AppLang::ZhCn);

    let egui_ctx = egui::Context::default();
    crate::install_fonts(&egui_ctx);
    egui_ctx.enable_accesskit();

    let mut prefs = UiPrefs::default();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 720.0));

    let run = |events: Vec<Event>, prefs: &mut UiPrefs| {
        let mut open = true;
        let mut tab = 0u8;
        let mut autosave = false;
        let mut ec = ErrorCheckOptions::default();
        let mut manual = false;
        let mut wb_manual = false;
        let mut calc_iterate = false;
        let mut calc_max_iterations = 100u32;
        let mut calc_max_change = 0.001_f64;
        let mut actions = Vec::new();
        let out = egui_ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                let mut octx = OptionsCtx {
                    open: &mut open,
                    tab: &mut tab,
                    prefs,
                    autosave: &mut autosave,
                    ec: &mut ec,
                    manual_calc: &mut manual,
                    wb_calc_manual: &mut wb_manual,
                    calc_iterate: &mut calc_iterate,
                    calc_max_iterations: &mut calc_max_iterations,
                    calc_max_change: &mut calc_max_change,
                    my_name: "Tester",
                    wheel_scroll_lines: 3,
                    has_wb_path: false,
                };
                actions = show_options_dialog(ctx, &mut octx);
            },
        );
        (out, actions)
    };

    let find_a11y_btn = |out: &egui::FullOutput, label: &str| -> (Pos2, Option<Toggled>) {
        let tree = out
            .platform_output
            .accesskit_update
            .as_ref()
            .expect("accesskit update");
        let node = tree
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| n.role() == Role::Button && n.label() == Some(label))
            .unwrap_or_else(|| {
                let all: Vec<_> = tree
                    .nodes
                    .iter()
                    .filter(|(_, n)| n.role() == Role::Button)
                    .filter_map(|(_, n)| n.label())
                    .collect();
                panic!("missing AccessKit button {label:?}; available buttons: {all:?}");
            });
        let b = node.bounds().expect("button bounds");
        (
            Pos2::new(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32),
            node.toggled(),
        )
    };

    // 1. Initial Chinese mode: Chinese AccessKit labels
    let _ = run(Vec::new(), &mut prefs);
    let (zh_out, _) = run(Vec::new(), &mut prefs);
    assert_eq!(find_a11y_btn(&zh_out, "界面语言 auto").1, Some(Toggled::True));
    assert_eq!(
        find_a11y_btn(&zh_out, "界面语言 zh-CN").1,
        Some(Toggled::False)
    );
    let (en_pos, en_toggled) = find_a11y_btn(&zh_out, "界面语言 en-US");
    assert_eq!(en_toggled, Some(Toggled::False));

    // 2. Click en-US -> switch to English
    let mut switched_acts = Vec::new();
    for evs in click_events(en_pos) {
        let (_, acts) = run(evs, &mut prefs);
        switched_acts.extend(acts);
    }
    assert_eq!(prefs.lang, AppLang::EnUs as u8);
    assert!(i18n::is_en());
    assert!(switched_acts
        .iter()
        .any(|a| matches!(a, OptionsAction::SavePrefs)));

    // 3. Re-render in English -> AccessKit labels MUST switch to English prefix
    let _ = run(Vec::new(), &mut prefs);
    let (en_out, _) = run(Vec::new(), &mut prefs);
    let en_tree = en_out
        .platform_output
        .accesskit_update
        .as_ref()
        .expect("en accesskit update");
    let stale_cn_btns: Vec<&str> = en_tree
        .nodes
        .iter()
        .filter(|(_, n)| n.role() == Role::Button)
        .filter_map(|(_, n)| n.label())
        .filter(|lbl| lbl.contains("界面语言"))
        .collect();
    assert!(
        stale_cn_btns.is_empty(),
        "English Options language buttons must not keep Chinese AccessKit prefix: {stale_cn_btns:?}"
    );
    assert_eq!(
        find_a11y_btn(&en_out, "Interface Language auto").1,
        Some(Toggled::False)
    );
    assert_eq!(
        find_a11y_btn(&en_out, "Interface Language en-US").1,
        Some(Toggled::True)
    );
    let (zh_pos, zh_toggled) = find_a11y_btn(&en_out, "Interface Language zh-CN");
    assert_eq!(zh_toggled, Some(Toggled::False));

    // 4. Switch back to zh-CN via localized English AccessKit button -> labels revert to Chinese
    for evs in click_events(zh_pos) {
        let _ = run(evs, &mut prefs);
    }
    assert_eq!(prefs.lang, AppLang::ZhCn as u8);
    assert!(!i18n::is_en());
    let _ = run(Vec::new(), &mut prefs);
    let (zh_back_out, _) = run(Vec::new(), &mut prefs);
    assert_eq!(
        find_a11y_btn(&zh_back_out, "界面语言 zh-CN").1,
        Some(Toggled::True)
    );
    assert_eq!(
        find_a11y_btn(&zh_back_out, "界面语言 en-US").1,
        Some(Toggled::False)
    );
    assert_eq!(
        find_a11y_btn(&zh_back_out, "界面语言 auto").1,
        Some(Toggled::False)
    );
}
