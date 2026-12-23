//! 「导入 PDF 表格」从功能区按钮到后台预览、单步撤销/重做、新建工作簿、保护拦截、
//! XLSX 保存重开往返、扫描页一键转交事件与小屏底部按钮可见性的全链路回归测试。

use super::pdf_import::{PdfImportEvent, PdfImportPanel, PdfImportTarget};
use super::split_tests::{click, draw, frames_until};
use super::*;
use crate::test_env::TestEnv;
use sheetcore::model::{Value, Workbook};
use sheetcore::pdf::{Doc, Font, PdfImage};
use sheetcore::pdf_import::PdfMultiPageMode;

fn new_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.has_open_workbook = true;
    app
}

fn load_noto_font() -> Font {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf");
    Font::load(&path).unwrap()
}

/// 生成一份带中文、边框、金额、日期与前导零编码的真实 CELLAN 矢量 PDF 文件（支持多页重复表头）。
fn generate_sample_pdf(env: &TestEnv, file_name: &str, two_pages: bool) -> PathBuf {
    let font = load_noto_font();
    let mut doc = Doc::new(font);

    let emit_page = |doc: &mut Doc, rows: &[&[&str]]| {
        doc.add_page(595.0, 842.0);
        let cols = [40.0_f32, 160.0, 290.0, 420.0, 540.0];
        let top = 780.0_f32;
        let row_h = 24.0_f32;
        let bottom = top - (rows.len() as f32) * row_h;
        for r in 0..=rows.len() {
            let y = top - (r as f32) * row_h;
            doc.page_mut().line(cols[0], y, cols[4], y, 0.8, [90, 90, 90]);
        }
        for &x in &cols {
            doc.page_mut().line(x, bottom, x, top, 0.8, [90, 90, 90]);
        }
        for (r, row) in rows.iter().enumerate() {
            let baseline = top - ((r + 1) as f32) * row_h + 7.0;
            for (c, &text) in row.iter().enumerate() {
                doc.draw_text_auto(
                    cols[c] + 6.0,
                    baseline,
                    10.0,
                    text,
                    [0, 0, 0],
                    r == 0,
                    false,
                    0.0,
                    1.0,
                );
            }
        }
    };

    emit_page(
        &mut doc,
        &[
            &["凭证编号", "部门", "金额", "日期"],
            &["00123", "财务部", "¥1,234.56", "2026-12-23"],
            &["6222021234567890", "研发部", "2,500.00", "2026/12/24"],
        ],
    );
    if two_pages {
        emit_page(
            &mut doc,
            &[
                &["凭证编号", "部门", "金额", "日期"],
                &["00456", "市场部", "880.00", "2026年12月25日"],
            ],
        );
    }

    let path = env.path(file_name);
    doc.write(&path).unwrap();
    path
}

fn generate_scanned_jpeg_pdf(env: &TestEnv, file_name: &str) -> (PathBuf, Vec<u8>) {
    let font = load_noto_font();
    let mut doc = Doc::new(font);
    let jpeg = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00, 0xFF, 0xD9,
    ];
    doc.add_image(PdfImage {
        name: "ScanPage0".into(),
        width: 1200,
        height: 1600,
        colors: 3,
        dct: true,
        data: jpeg.clone(),
    });
    doc.add_page(595.0, 842.0);
    doc.page_mut().image("ScanPage0", 10.0, 10.0, 575.0, 822.0);
    let path = env.path(file_name);
    doc.write(&path).unwrap();
    (path, jpeg)
}

fn panel(app: &SheetApp) -> &PdfImportPanel {
    app.dialogs
        .data
        .wps_data_dialog
        .as_ref()
        .unwrap()
        .pdf_import
        .as_ref()
        .unwrap()
}

fn panel_mut(app: &mut SheetApp) -> &mut PdfImportPanel {
    app.dialogs
        .data
        .wps_data_dialog
        .as_mut()
        .unwrap()
        .pdf_import
        .as_mut()
        .unwrap()
}

fn names(wb: &Workbook) -> Vec<&str> {
    wb.sheets.iter().map(|s| s.name.as_str()).collect()
}

#[test]
fn pdf_import_real_clicks_single_undo_redo_and_xlsx_roundtrip() {
    let env = TestEnv::new("pdf-import-clicks-undo-roundtrip");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    let pdf_path = generate_sample_pdf(&env, "财务报表.pdf", true);

    let undo_before = app.undo.depth().0;
    app.ribbon_action("PdfImport", &ctx);
    panel_mut(&mut app).set_file(pdf_path);
    frames_until(&mut app, &ctx, |a| {
        panel(a)
            .preview_result()
            .is_some_and(|r| r.as_ref().is_ok_and(|p| p.total_output_rows == 4))
    });

    let seen = draw(&mut app, &ctx);
    assert!(
        seen.iter().any(|t| t.contains("已选 2/2 页") && t.contains("4 行")),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(|t| t.contains("已自动跳过 1 行跨页重复表头")),
        "{seen:?}"
    );

    // 真实点击底部确认按钮，后台导入并在当前工作簿中原子新增工作表
    click(&mut app, &ctx, "导入表格（4 行）");
    frames_until(&mut app, &ctx, |a| a.dialogs.data.wps_data_dialog.is_none());

    assert_eq!(names(&app.wb), ["Sheet1", "财务报表"]);
    assert_eq!(app.undo.depth().0, undo_before + 1, "PDF 导入必须是单步可撤销事务");

    let sh = &app.wb.sheets[1];
    assert_eq!(sh.value(0, 0), Value::text("凭证编号"));
    assert_eq!(sh.value(1, 0), Value::text("00123"), "前导零编码保持文本");
    assert_eq!(sh.value(1, 1), Value::text("财务部"));
    assert_eq!(sh.value(1, 2), Value::Number(1234.56));
    assert_eq!(
        sheetcore::style::format_cell_display(sh, &app.wb.styles, app.wb.date_system, 1, 3),
        "2026-12-23"
    );
    assert_eq!(
        sh.value(2, 0),
        Value::text("6222021234567890"),
        "16位长卡号保持文本不丢精度"
    );
    assert_eq!(sh.value(3, 0), Value::text("00456"));
    assert_eq!(sh.value(3, 2), Value::Number(880.0));

    // XLSX 保存重开往返校验
    let saved = env.path("pdf_imported_roundtrip.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&saved).unwrap();
    assert_eq!(names(&reopened), ["Sheet1", "财务报表"]);
    assert_eq!(reopened.sheets[1].value(1, 0), Value::text("00123"));
    assert_eq!(reopened.sheets[1].value(1, 2), Value::Number(1234.56));
    assert_eq!(
        reopened.sheets[1].value(2, 0),
        Value::text("6222021234567890")
    );
    assert_eq!(
        sheetcore::style::format_cell_display(
            &reopened.sheets[1],
            &reopened.styles,
            reopened.date_system,
            1,
            3
        ),
        "2026-12-23"
    );

    // 单步撤销与重做
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(names(&app.wb), ["Sheet1"]);
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(names(&app.wb), ["Sheet1", "财务报表"]);
}

#[test]
fn pdf_import_new_workbook_output_and_separate_sheets_leave_source_untouched() {
    let env = TestEnv::new("pdf-import-new-wb");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    let pdf_path = generate_sample_pdf(&env, "季度台账.pdf", true);

    let (tabs_before, uid_before, sheets_before) =
        (app.workspace.tabs.len(), app.doc_uid, app.wb.sheets.len());
    app.ribbon_action("PdfImport", &ctx);
    let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
    {
        let p = d.pdf_import.as_mut().unwrap();
        p.options.multi_page = PdfMultiPageMode::SeparateSheetPerPage;
        p.target = PdfImportTarget::NewWorkbook;
        p.set_file(pdf_path);
        p.settle(&app.split_view());
    }
    let p = d.pdf_import.as_mut().unwrap();
    app.start_pdf_import(p).unwrap();
    let output = p.wait_exec().unwrap();
    app.commit_pdf_import(d.document, output).unwrap();

    assert_eq!(app.workspace.tabs.len(), tabs_before + 1);
    assert_ne!(app.doc_uid, uid_before);
    assert_eq!(names(&app.wb), ["季度台账-P1", "季度台账-P2"]);
    assert!(app.wb.dirty && app.wb.path.is_none());

    app.switch_tab(0);
    assert_eq!(app.wb.sheets.len(), sheets_before, "原工作簿不应被修改");
}

#[test]
fn pdf_import_rejects_protected_workbook_and_stale_document_zero_side_effects() {
    let env = TestEnv::new("pdf-import-protection-guards");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    let pdf_path = generate_sample_pdf(&env, "受保护测试.pdf", false);

    // 1. 闲置多帧不重复触发预览解析
    app.ribbon_action("PdfImport", &ctx);
    panel_mut(&mut app).set_file(pdf_path.clone());
    frames_until(&mut app, &ctx, |a| {
        panel(a).preview_result().is_some_and(Result::is_ok)
    });
    let runs = panel(&app).preview_runs();
    assert_eq!(runs, 1);
    for _ in 0..15 {
        let _ = draw(&mut app, &ctx);
    }
    assert_eq!(panel(&app).preview_runs(), runs, "无改动不重复解析 PDF");

    // 2. 切文档后旧文档输出被拒绝且零副作用
    let (depth_before, sheets_before) = (app.undo.depth(), app.wb.sheets.len());
    let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
    let p = d.pdf_import.as_mut().unwrap();
    app.start_pdf_import(p).unwrap();
    let output = p.wait_exec().unwrap();
    assert!(app.commit_pdf_import(d.document + 1, output).is_err());
    assert_eq!((app.undo.depth(), app.wb.sheets.len()), (depth_before, sheets_before));

    // 3. 工作簿结构受保护时拒绝往当前工作簿导入，但允许输出到新建工作簿
    app.wb.protection = Some(
        sheetcore::protection::WorkbookProtection::new_with_password("sec", true, false),
    );
    app.ribbon_action("PdfImport", &ctx);
    let mut d2 = app.dialogs.data.wps_data_dialog.take().unwrap();
    {
        let p2 = d2.pdf_import.as_mut().unwrap();
        p2.set_file(pdf_path);
        p2.settle(&app.split_view());
    }
    let p2 = d2.pdf_import.as_mut().unwrap();
    assert!(app.start_pdf_import(p2).is_err(), "受保护工作簿必须拦截当前簿导入");
    assert!(!p2.has_exec_job());
    assert_eq!((app.undo.depth(), app.wb.sheets.len()), (depth_before, sheets_before));

    p2.target = PdfImportTarget::NewWorkbook;
    p2.settle(&app.split_view());
    app.start_pdf_import(p2).unwrap();
    assert!(p2.wait_exec().is_ok());
}

#[test]
fn pdf_import_scanned_page_emits_handoff_event_with_valid_image_bytes() {
    let env = TestEnv::new("pdf-import-scanned-handoff");
    let ctx = egui::Context::default();
    let app = new_app(&ctx);
    let (pdf_path, expected_jpeg) = generate_scanned_jpeg_pdf(&env, "发票扫描件.pdf");

    let mut panel = PdfImportPanel::new(None);
    panel.set_file(pdf_path);
    panel.settle(&app.split_view());
    let preview = panel.preview_result().unwrap().as_ref().unwrap();
    assert_eq!(preview.scanned_pages, vec![0]);

    // 验证界面展示扫描页提示和一键转交按钮
    let view = app.split_view();
    let run_frame = |p: &mut PdfImportPanel| -> (egui::FullOutput, PdfImportEvent) {
        let mut ev = PdfImportEvent::None;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            },
            |ctx| {
                ev = p.show(ctx, &view);
            },
        );
        (out, ev)
    };
    let _ = run_frame(&mut panel);
    let (out, _) = run_frame(&mut panel);
    let texts = super::split_tests::screen_texts(&out);
    assert!(
        texts.iter().any(|t| t.contains("检测到扫描图片页")),
        "应显示扫描页提示：{texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("一键转交多模态 AI 识别")),
        "应显示一键转交按钮：{texts:?}"
    );

    // 触发转交事件并校验载荷与标题
    let ev = panel.trigger_scanned_handoff_for_test(0);
    match ev {
        PdfImportEvent::HandoffScannedImage { png_or_jpeg, label } => {
            assert_eq!(png_or_jpeg, expected_jpeg);
            assert!(
                label.contains("发票扫描件.pdf") && label.contains("第 1 页"),
                "{label}"
            );
        }
        _ => panic!("expected HandoffScannedImage event"),
    }
}

#[test]
fn pdf_import_small_screen_1092x614_and_853x480_keep_footer_visible() {
    let env = TestEnv::new("pdf-import-small-screen");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    let pdf_path = generate_sample_pdf(&env, "长表小屏测试.pdf", true);

    fn find_label(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                Some(t.pos + t.galley.size() * 0.5)
            }
            egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find_label(s, label)),
            _ => None,
        }
    }

    app.ribbon_action("PdfImport", &ctx);
    panel_mut(&mut app).set_file(pdf_path);
    frames_until(&mut app, &ctx, |a| {
        panel(a).preview_result().is_some_and(Result::is_ok)
    });
    // 同时附带错误提示横幅，验证最极端高度下底部按钮依然完全可见不被裁切
    panel_mut(&mut app).error = "示例提示：验证 1092x614 与 853x480 底部导入和取消按钮完全可见".into();

    for (w, h) in [(1092.0_f32, 614.0_f32), (853.0_f32, 480.0_f32)] {
        let size = egui::vec2(w, h);
        let mut draw_at = |a: &mut SheetApp| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    ..Default::default()
                },
                |ctx| a.show_wps_data_tools(ctx),
            )
        };
        let _ = draw_at(&mut app);
        let _ = draw_at(&mut app);
        let out = draw_at(&mut app);
        for btn in ["导入表格（4 行）", "取消"] {
            let (pos, clip) = out
                .shapes
                .iter()
                .find_map(|s| find_label(&s.shape, btn).map(|p| (p, s.clip_rect)))
                .unwrap_or_else(|| {
                    panic!(
                        "[PdfImport @ {w}x{h}] 找不到按钮「{btn}」：{:?}",
                        super::split_tests::screen_texts(&out)
                    )
                });
            assert!(
                clip.contains(pos)
                    && pos.x >= 0.0
                    && pos.y >= 0.0
                    && pos.x < size.x
                    && pos.y < size.y,
                "[PdfImport @ {w}x{h}] 按钮「{btn}」被裁切：pos={pos:?}, clip={clip:?}"
            );
        }
    }
}
