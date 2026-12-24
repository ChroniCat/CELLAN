//! 「批量格式转换（BatchConvert）」应用层端到端回归测试：
//! - 严格使用 `TestEnv` 隔离，绝不污染真实 `%LOCALAPPDATA%\CELLAN`；
//! - 真实 PDF 渲染管线（`print_studio::build_pdf_font_pack()` + 整簿书签目录 & 单表导出），
//!   校验输出为合法 `%PDF-` 字节流且 `AutoRename` 绝不覆盖已有文件；
//! - 真实文件夹扫描、故障隔离、受保护工作簿拒绝无副作用、转换报告表单步撤销/重做与 XLSX 往返；
//! - 小屏高缩放（`1092x614` & `853x480`）三格式下页脚按钮与超长文件名状态徽标零裁切校验。

use super::convert::ConvertPanel;
use super::split_tests::{click, draw, frames_until};
use super::*;
use crate::test_env::TestEnv;
use sheetcore::batch_convert::{
    BatchResult, BatchSummary, CollisionPolicy, ConvertFormat, ConvertInput, FileRecord,
    FileStatus, PdfScope,
};
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::protection::WorkbookProtection;

fn new_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.has_open_workbook = true;
    app
}

fn convert_panel(app: &SheetApp) -> &ConvertPanel {
    app.dialogs
        .data
        .wps_data_dialog
        .as_ref()
        .expect("ToolsDialog should be open")
        .convert
        .as_ref()
        .expect("ConvertPanel should be active")
}

fn convert_panel_mut(app: &mut SheetApp) -> &mut ConvertPanel {
    app.dialogs
        .data
        .wps_data_dialog
        .as_mut()
        .expect("ToolsDialog should be open")
        .convert
        .as_mut()
        .expect("ConvertPanel should be active")
}

fn make_two_sheet_xlsx(path: &Path) {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "销售明细".into();
    wb.sheets[0].set(0, 0, wps_data::text_cell("单号"));
    wb.sheets[0].set(0, 1, wps_data::text_cell("金额"));
    wb.sheets[0].set(1, 0, wps_data::text_cell("001"));
    wb.sheets[0].set(
        1,
        1,
        Cell {
            value: Value::Number(120.5),
            formula: None,
        },
    );
    wb.sheets[0].set(2, 0, wps_data::text_cell("002"));
    wb.sheets[0].set(
        2,
        1,
        Cell {
            value: Value::Number(79.5),
            formula: None,
        },
    );
    wb.sheets[0].set(3, 0, wps_data::text_cell("合计"));
    wb.sheets[0].set(
        3,
        1,
        Cell {
            value: Value::Number(0.0),
            formula: Some("=SUM(B2:B3)".into()),
        },
    );

    let mut s2 = Sheet::new("地区汇总");
    s2.set(0, 0, wps_data::text_cell("大区"));
    s2.set(0, 1, wps_data::text_cell("总额"));
    s2.set(1, 0, wps_data::text_cell("华东"));
    s2.set(
        1,
        1,
        Cell {
            value: Value::Number(200.0),
            formula: None,
        },
    );
    wb.sheets.push(s2);
    sheetcore::xlsx::save_atomic(path, &wb).unwrap();
}

#[test]
fn convert_e2e_xlsx_to_pdf_produces_real_pdf_with_bookmarks_and_single_sheet() {
    let env = TestEnv::new("convert-e2e-xlsx-to-pdf");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);

    let src_dir = env.path("src");
    let out_dir = env.path("pdf_out");
    std::fs::create_dir_all(&src_dir).unwrap();
    let src_xlsx = src_dir.join("季度财务报表.xlsx");
    make_two_sheet_xlsx(&src_xlsx);

    // 1. 经功能区真实入口打开「批量格式转换」，整本工作簿导出 PDF（含书签目录）
    app.ribbon_action("BatchConvert", &ctx);
    {
        let p = convert_panel_mut(&mut app);
        p.add_files(vec![src_xlsx.clone()]);
        p.set_output_dir(out_dir.clone());
        p.format = ConvertFormat::Pdf;
        p.pdf_scope = PdfScope::WholeWorkbook;
        p.collision = CollisionPolicy::AutoRename;
    }

    click(&mut app, &ctx, "开始转换（1 个文件）");
    frames_until(&mut app, &ctx, |a| {
        !convert_panel(a).is_running() && convert_panel(a).result().is_some()
    });

    let res1 = convert_panel(&app).result().unwrap();
    assert_eq!(res1.summary.succeeded, 1);
    assert_eq!(res1.summary.failed, 0);
    let pdf_whole = out_dir.join("季度财务报表.pdf");
    let bytes_whole = std::fs::read(&pdf_whole).expect("whole workbook PDF must exist");
    assert!(bytes_whole.starts_with(b"%PDF-"), "输出必须为真实 PDF 字节流");
    assert!(bytes_whole.len() > 1024, "PDF 体积异常过小: {}", bytes_whole.len());
    let pdf_ascii = String::from_utf8_lossy(&bytes_whole);
    assert!(pdf_ascii.contains("%%EOF"), "PDF 必须完整写入尾部 %%EOF");
    assert!(
        pdf_ascii.contains("/Outlines"),
        "整本工作簿 PDF 必须包含书签目录 /Outlines"
    );

    // 2. 切换为「仅首张可见表」再次转换：AutoRename 绝不覆盖首份 PDF，自动生成 (2).pdf
    convert_panel_mut(&mut app).pdf_scope = PdfScope::FirstVisibleSheet;
    click(&mut app, &ctx, "重新转换（1 个文件）");
    frames_until(&mut app, &ctx, |a| {
        !convert_panel(a).is_running() && convert_panel(a).result().is_some()
    });

    let pdf_first = out_dir.join("季度财务报表 (2).pdf");
    let bytes_first = std::fs::read(&pdf_first).expect("auto-renamed second PDF must exist");
    assert!(bytes_first.starts_with(b"%PDF-"));
    assert_eq!(
        std::fs::read(&pdf_whole).unwrap(),
        bytes_whole,
        "已有 PDF 绝不可被覆盖"
    );
}

#[test]
fn convert_e2e_report_sheet_insertion_single_undo_redo_and_protected_reject() {
    let env = TestEnv::new("convert-e2e-report-undo");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    app.wb.sheets[0].name = "主台账".into();

    let src_dir = env.path("batch_src");
    let out_dir = env.path("batch_out");
    std::fs::create_dir_all(&src_dir).unwrap();

    // GB18030 中文 CSV（含前导零编号）+ 损坏文件 + Office 临时锁文件（应自动跳过）
    let mut csv_wb = Workbook::new_blank();
    csv_wb.sheets[0].set(0, 0, wps_data::text_cell("单号"));
    csv_wb.sheets[0].set(0, 1, wps_data::text_cell("部门"));
    csv_wb.sheets[0].set(0, 2, wps_data::text_cell("金额"));
    csv_wb.sheets[0].set(1, 0, wps_data::text_cell("001"));
    csv_wb.sheets[0].set(1, 1, wps_data::text_cell("华东"));
    csv_wb.sheets[0].set(1, 2, Cell { value: Value::Number(350.5), formula: None });
    csv_wb.sheets[0].set(2, 0, wps_data::text_cell("020"));
    csv_wb.sheets[0].set(2, 1, wps_data::text_cell("华南"));
    csv_wb.sheets[0].set(2, 2, Cell { value: Value::Number(149.5), formula: None });
    let gbk = sheetcore::csv::export_sheet_csv_bytes(
        &csv_wb.sheets[0],
        &csv_wb.styles,
        csv_wb.date_system,
        ',',
        sheetcore::csv::Encoding::Gb18030,
        false,
    )
    .unwrap();
    std::fs::write(src_dir.join("台账.csv"), &gbk).unwrap();
    std::fs::write(src_dir.join("损坏表.xlsx"), b"corrupt-invalid-zip").unwrap();
    std::fs::write(src_dir.join("~$台账.xlsx"), b"office-lock").unwrap();

    app.ribbon_action("BatchConvert", &ctx);
    {
        let p = convert_panel_mut(&mut app);
        p.scan_folder(src_dir.clone());
        p.set_output_dir(out_dir.clone());
        p.format = ConvertFormat::Xlsx;
    }
    frames_until(&mut app, &ctx, |a| {
        !convert_panel(a).is_scanning() && convert_panel(a).queue_len() == 2
    });
    assert_eq!(
        convert_panel(&app).queue_len(),
        2,
        "文件夹扫描应纳入有效 CSV 与损坏 XLSX，并自动跳过 ~$ 锁文件"
    );

    click(&mut app, &ctx, "开始转换（2 个文件）");
    frames_until(&mut app, &ctx, |a| {
        !convert_panel(a).is_running() && convert_panel(a).result().is_some()
    });

    let res = convert_panel(&app).result().unwrap();
    assert_eq!(res.summary.succeeded, 1);
    assert_eq!(res.summary.failed, 1);
    let converted = sheetcore::xlsx::load(&out_dir.join("台账.xlsx")).unwrap();
    assert_eq!(converted.sheets[0].value(1, 0), Value::text("001"));
    assert_eq!(converted.sheets[0].value(1, 1), Value::text("华东"));

    let texts = draw(&mut app, &ctx);
    assert!(texts.iter().any(|t| t == "打开文件夹"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "生成转换报告表"), "{texts:?}");

    // 1. 工作簿结构保护启用时，点击「生成转换报告表」必须拒绝且零副作用
    app.wb.protection = Some(WorkbookProtection::new_with_password("lockpw", true, false));
    let sheets_before = app.wb.sheets.len();
    let undo_before = app.undo.depth().0;
    click(&mut app, &ctx, "生成转换报告表");
    assert_eq!(app.wb.sheets.len(), sheets_before, "受保护工作簿不得新增表");
    assert_eq!(app.undo.depth().0, undo_before, "拒写不得污染撤销栈");
    assert!(
        app.dialogs.data.wps_data_dialog.is_some() && !convert_panel(&app).error.is_empty(),
        "拒写后弹窗应保留并显示错误提示"
    );

    // 2. 解除保护后插入转换报告表：单步撤销 / 重做 + XLSX 往返
    app.wb.protection = None;
    click(&mut app, &ctx, "生成转换报告表");
    assert!(
        app.dialogs.data.wps_data_dialog.is_none(),
        "提交报告表后应自动关闭弹窗：{}",
        app.status
    );
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.sheets[1].name, "批量转换报告");
    assert_eq!(app.undo.depth().0, undo_before + 1, "报告表插入须为单步撤销");

    let report = &app.wb.sheets[1];
    assert_eq!(report.value(0, 0), Value::text("序号"));
    assert_eq!(report.value(0, 3), Value::text("状态"));
    let statuses: Vec<String> = (1..=2)
        .map(|r| {
            sheetcore::style::format_cell_display(report, &app.wb.styles, app.wb.date_system, r, 3)
        })
        .collect();
    assert!(statuses.contains(&"完成".to_owned()), "{statuses:?}");
    assert!(statuses.contains(&"失败".to_owned()), "{statuses:?}");

    // 单步撤销与重做校验
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheets.len(), 1);
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheets.len(), 2);
    assert_eq!(app.wb.sheets[1].name, "批量转换报告");

    // XLSX 往返保存重开校验
    let saved = env.path("with_report.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&saved).unwrap();
    assert_eq!(reopened.sheets.len(), 2);
    assert_eq!(reopened.sheets[1].name, "批量转换报告");
    assert_eq!(reopened.sheets[1].freeze, Some((1, 0)));
}

#[test]
fn convert_small_screen_1092x614_and_853x480_keeps_footer_and_badges_visible() {
    let env = TestEnv::new("convert-small-screen-footer");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);

    let out_dir = env.path("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let long_name = "华东大区二零二六年度第一季度各门店财务收支明细对账台账汇总表_终稿.xlsx";
    let fake_paths: Vec<PathBuf> = [
        long_name,
        "华南明细_2026Q1.xls",
        "流水导出_GBK.csv",
        "对账底稿.xlsb",
        "项目预算.xlsm",
        "制表符清单.tsv",
    ]
    .into_iter()
    .map(|name| env.path(name))
    .collect();

    // 先校验 1280x800 空队列下全部选项与底部控件无截断、无需滚动即可完整呈现
    app.ribbon_action("BatchConvert", &ctx);
    let render_at = |app: &mut SheetApp, w: f32, h: f32| {
        let mut out = None;
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(w, h),
                )),
                ..Default::default()
            };
            out = Some(ctx.run(input, |ctx| app.show_wps_data_tools(ctx)));
        }
        out.unwrap()
    };

    fn find_label_bounds(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Rect> {
        match shape {
            egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
            }
            egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find_label_bounds(s, label)),
            _ => None,
        }
    }

    for fmt in [ConvertFormat::Xlsx, ConvertFormat::Pdf, ConvertFormat::Csv] {
        convert_panel_mut(&mut app).format = fmt;
        let out_1280 = render_at(&mut app, 1280.0_f32, 800.0_f32);
        for label in [
            "自动编号防覆盖",
            "跳过已有文件",
            "保持子目录结构",
            "遇加密文件询问密码",
            "开始转换",
            "取消",
        ] {
            let (rect, clip) = out_1280
                .shapes
                .iter()
                .find_map(|s| find_label_bounds(&s.shape, label).map(|r| (r, s.clip_rect)))
                .unwrap_or_else(|| {
                    panic!("1280x800 空队列 格式 {fmt:?} 未找到控件「{label}」")
                });
            assert!(
                clip.contains(rect.min)
                    && clip.contains(rect.max)
                    && rect.top() >= 0.0_f32
                    && rect.bottom() <= 800.0_f32,
                "1280x800 空队列 格式 {fmt:?} 控件「{label}」被裁切：rect={rect:?}, clip={clip:?}"
            );
        }
    }

    {
        let p = convert_panel_mut(&mut app);
        p.format = ConvertFormat::Xlsx;
        p.add_files(fake_paths.clone());
        p.set_output_dir(out_dir.clone());
        p.set_status_for_test(
            0,
            FileStatus::Done {
                outputs: vec![out_dir.join("out.xlsx")],
                elapsed_ms: 18,
            },
        );
        p.set_status_for_test(1, FileStatus::Skipped("目标文件已存在".into()));
        p.set_status_for_test(2, FileStatus::Failed("文件已加密，需要打开密码".into()));
        p.set_result_for_test(BatchResult {
            records: vec![FileRecord {
                input: ConvertInput::from_path(fake_paths[0].clone(), PathBuf::new()),
                status: FileStatus::Done {
                    outputs: vec![out_dir.join("out.xlsx")],
                    elapsed_ms: 18,
                },
            }],
            summary: BatchSummary {
                total: 6,
                succeeded: 4,
                skipped: 1,
                failed: 1,
                pending: 0,
                output_files: 4,
                total_elapsed_ms: 120,
                cancelled: false,
            },
            output_dir: out_dir.clone(),
            format: ConvertFormat::Xlsx,
        });
    }

    for (vw, vh) in [(1092.0_f32, 614.0_f32), (853.0_f32, 480.0_f32)] {
        for fmt in [ConvertFormat::Xlsx, ConvertFormat::Pdf, ConvertFormat::Csv] {
            // 场景 A：结果横幅 + 错报横幅同时出现的最坏纵向高度，底部全部操作按钮必须完整可见
            {
                let p = convert_panel_mut(&mut app);
                p.format = fmt;
                p.error =
                    "示例错误横幅：验证 1092x614 与 853x480 小屏高缩放时底部按钮绝不被裁切".into();
            }
            let out_worst = render_at(&mut app, vw, vh);
            for btn in ["重新转换（6 个文件）", "关闭", "打开文件夹", "生成转换报告表"] {
                let (rect, clip) = out_worst
                    .shapes
                    .iter()
                    .find_map(|s| find_label_bounds(&s.shape, btn).map(|r| (r, s.clip_rect)))
                    .unwrap_or_else(|| {
                        panic!("视口 {vw}x{vh} 格式 {fmt:?} 未找到按钮「{btn}」")
                    });
                assert!(
                    clip.contains(rect.center())
                        && rect.top() >= 0.0_f32
                        && rect.bottom() <= vh
                        && rect.left() >= 0.0_f32
                        && rect.right() <= vw,
                    "视口 {vw}x{vh} 格式 {fmt:?} 按钮「{btn}」被裁切：rect={rect:?}, clip={clip:?}"
                );
            }

            // 场景 B：正常完成后队列首行超长文件名旁的「完成」状态徽标完整落在视口与裁剪区内
            convert_panel_mut(&mut app).error.clear();
            let out_normal = render_at(&mut app, vw, vh);
            let (badge_rect, badge_clip) = out_normal
                .shapes
                .iter()
                .find_map(|s| find_label_bounds(&s.shape, "完成").map(|r| (r, s.clip_rect)))
                .unwrap_or_else(|| {
                    panic!("视口 {vw}x{vh} 格式 {fmt:?} 未找到队列状态徽标「完成」")
                });
            assert!(
                badge_clip.contains(badge_rect.center())
                    && badge_rect.right() <= badge_clip.right() + 0.5_f32
                    && badge_rect.right() <= vw,
                "视口 {vw}x{vh} 格式 {fmt:?} 状态徽标「完成」被裁切：rect={badge_rect:?}, clip={badge_clip:?}"
            );
        }
    }
}

#[test]
fn convert_stop_while_waiting_for_file_password_unblocks_immediately() {
    let env = TestEnv::new("convert-m7-stop-password");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);

    let enc_path = env.path("locked.xlsx");
    let out_dir = env.path("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, wps_data::text_cell("机密"));
    wb.encryption = Some(sheetcore::crypto::EncryptionSettings::new("pw123"));
    sheetcore::xlsx::save_atomic(&enc_path, &wb).unwrap();

    app.ribbon_action("BatchConvert", &ctx);
    let asker = app.data_tool_asker();
    {
        let p = convert_panel_mut(&mut app);
        p.add_files(vec![enc_path]);
        p.set_output_dir(out_dir);
        p.format = ConvertFormat::Csv;
        p.prompt_for_passwords = true;
        p.start(Some(asker)).unwrap();
    }

    // 等待后台线程弹出密码询问
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !app.dialogs.security.file_passwords.asking(app.doc_uid) {
        assert!(std::time::Instant::now() < deadline, "后台转换应当请求打开密码");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(
        app.dialogs
            .data
            .wps_data_dialog
            .as_ref()
            .unwrap()
            .has_uncancelled_external_reader()
    );

    // 点击停止转换：has_uncancelled_external_reader 立即转 false，file_password_ui 裁剪待答请求，后台线程立刻解除阻塞
    convert_panel(&app).cancel_run_for_test();
    assert!(
        !app.dialogs
            .data
            .wps_data_dialog
            .as_ref()
            .unwrap()
            .has_uncancelled_external_reader()
    );

    let stop_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while convert_panel(&app).is_running() {
        assert!(
            std::time::Instant::now() < stop_deadline,
            "等待密码期间点击停止转换发生死挂"
        );
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.file_password_ui(ctx);
            app.show_wps_data_tools(ctx);
        });
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!app.dialogs.security.file_passwords.asking(app.doc_uid));
    let res = convert_panel(&app).result().expect("停止后应结束并返回取消结果");
    assert!(res.summary.cancelled);
    assert_eq!(res.summary.succeeded, 0);
}
