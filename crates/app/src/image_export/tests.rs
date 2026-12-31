//! 高清图片导出全链路回归测试（严格使用 `TestEnv` 隔离，覆盖 3 大模式、透明 PNG / JPEG、
//! 隐藏与筛选行跳过、多选区包围盒与剪贴板、防覆盖与命名模板、像素安全上限、取消清理与 M7/M9 标签隔离）。

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use eframe::egui::{self, Pos2, Rect, Vec2};
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::style::CellStyle;
use sheetcore::xlsx::SaveTarget;

use crate::SheetApp;
use crate::image_export::ImageExportState;
use crate::image_export::engine::{
    BatchScope, ClarityTier, ExportDestination, ImageExportConfig, ImageExportMode,
    ImageExportOutcome, ImageExportRequest, ImageFormat, MAX_IMG_HEIGHT_PX, MAX_IMG_PIXELS,
    MAX_IMG_WIDTH_PX, PaddingPreset, compute_export_estimate, compute_selection_bounds,
    render_batch_filename_stem, spawn_image_export, take_test_clipboard_image,
};
use crate::test_env::TestEnv;

fn make_sample_workbook() -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "利润表".into();
    let header_sid = wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([30, 64, 175]),
        color: [255, 255, 255],
        ..Default::default()
    });
    let num_sid = wb.styles.intern(CellStyle {
        format: "#,##0.00".into(),
        ..Default::default()
    });
    let sh = &mut wb.sheets[0];
    sh.set(
        0,
        0,
        Cell {
            value: Value::Text("项目".into()),
            formula: None,
        },
    );
    sh.set(
        0,
        1,
        Cell {
            value: Value::Text("金额".into()),
            formula: None,
        },
    );
    sh.set_style(0, 0, header_sid);
    sh.set_style(0, 1, header_sid);
    for r in 1..=20u32 {
        sh.set(
            r,
            0,
            Cell {
                value: Value::Text(format!("科目-{r:02}").into()),
                formula: None,
            },
        );
        sh.set(
            r,
            1,
            Cell {
                value: Value::Number(f64::from(r) * 1234.5),
                formula: None,
            },
        );
        sh.set_style(r, 1, num_sid);
    }
    wb
}

#[test]
fn batch_publication_honors_cancellation_even_on_final_raster_or_comment() {
    let env = TestEnv::new("batch-cancel-publication");
    let _display_guard = env.chinese_controls();

    for notes in [false, true] {
        for cancel_after in [0, 1, 2] {
            let path = env.path(&format!("pages-{notes}-{cancel_after}"));
            std::fs::create_dir(&path).unwrap();
            let mut book = Workbook::new_blank();
            let sh = book.sheet_mut(0);
            sh.page.paper = 70;
            for r in 0..if notes { 1 } else { 500 } {
                sh.set(
                    r,
                    0,
                    Cell {
                        value: Value::Text(format!("Row{}", r + 1).into()),
                        formula: None,
                    },
                );
            }
            if notes {
                sh.page.print_comments = 1;
                sh.notes.insert(
                    sheetcore::model::CellRef { row: 0, col: 0 },
                    sheetcore::notes::Note {
                        r: 0,
                        c: 0,
                        author: "核对".into(),
                        text: "请核对期初余额".into(),
                    },
                );
            }
            let mut config = ImageExportConfig::from_sheet(sh, ImageExportMode::BatchPages);
            config.clarity = ClarityTier::X1;
            config.batch_scope = BatchScope::ActiveSheet;
            config.batch_page_range = if notes { "" } else { "9,10" }.into();
            let plan = crate::image_export::engine::build_batch_plan(&book, 0, &config).unwrap();
            assert_eq!(plan.total_pages, 2);
            assert_eq!(plan.sheets[0].comment_summary_count, usize::from(notes));
            let watch = path.clone();
            let seen = Arc::new(AtomicUsize::new(0));
            let last = Arc::clone(&seen);
            let outcome = spawn_image_export(ImageExportRequest {
                doc_uid: 21,
                book,
                sheet_idx: 0,
                sel_rects: vec![(0, 0, 0, 0)],
                needs_formula_refresh: false,
                config,
                dest: ExportDestination::BatchFolder(path.clone()),
                test_on_step: Some(Arc::new(move |step, ctl| {
                    last.store(step, Ordering::SeqCst);
                    let children = std::fs::read_dir(&watch)
                        .unwrap()
                        .map(|e| e.unwrap().path())
                        .collect::<Vec<_>>();
                    assert_eq!(children.len(), 1);
                    assert!(
                        children[0]
                            .file_name()
                            .unwrap()
                            .to_string_lossy()
                            .starts_with(".cellan-export-")
                    );
                    assert_eq!(std::fs::read_dir(&children[0]).unwrap().count(), step);
                    if cancel_after == step {
                        ctl.cancel();
                        assert!(ctl.is_cancelled());
                    }
                })),
            })
            .wait()
            .unwrap();
            if cancel_after > 0 {
                assert_eq!(seen.load(Ordering::SeqCst), cancel_after);
                assert!(matches!(outcome, ImageExportOutcome::Cancelled));
                assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0);
            } else {
                let ImageExportOutcome::BatchFolder { folder, files, .. } = outcome else {
                    panic!("正常两页导出没有发布")
                };
                assert_eq!(seen.load(Ordering::SeqCst), 2);
                assert_eq!(files, 2);
                assert_eq!(std::fs::read_dir(&path).unwrap().count(), 1);
                let outputs = std::fs::read_dir(&folder).unwrap().collect::<Vec<_>>();
                assert_eq!(outputs.len(), 2);
                for output in outputs {
                    let raw = std::fs::read(output.unwrap().path()).unwrap();
                    assert!(image::load_from_memory(&raw).is_ok());
                }
            }
        }
    }
}

#[test]
fn sheet_long_image_exports_seamless_png_and_skips_hidden_filtered_rows() {
    let env = TestEnv::new("img-export-long-hidden");
    let mut wb = make_sample_workbook();
    // 无隐藏行时先导出基准长图
    let mut cfg_base = ImageExportConfig::from_sheet(&wb.sheets[0], ImageExportMode::SheetLongImage);
    cfg_base.clarity = ClarityTier::X1;
    cfg_base.padding = PaddingPreset::Compact;
    cfg_base.show_gridlines = false;
    cfg_base.enable_watermark = false;

    let path_all = env.path("all_rows.png");
    let target_all = SaveTarget::capture(&path_all).expect("capture all_rows.png");
    let out_all = spawn_image_export(ImageExportRequest {
        doc_uid: 1,
        book: wb.clone(),
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg_base.clone(),
        dest: ExportDestination::SingleFile(target_all),
        test_on_step: None,
    })
    .wait()
    .expect("export all rows");
    let (w_all, h_all) = match out_all {
        ImageExportOutcome::SingleFile { width, height, .. } => (width, height),
        other => panic!("unexpected outcome: {other:?}"),
    };
    let bytes_all = std::fs::read(&path_all).expect("read all_rows.png");
    assert!(bytes_all.starts_with(b"\x89PNG\r\n\x1a\n"));
    let img_all = image::load_from_memory(&bytes_all).expect("decode all_rows.png");
    assert_eq!((img_all.width(), img_all.height()), (w_all, h_all));

    // 隐藏 5 行筛选行 + 5 行手动隐藏行 -> 导出高度必须显著缩小且报告跳过 10 行
    for r in 3..=7u32 {
        wb.sheets[0].hidden_rows.insert(r);
    }
    for r in 10..=14u32 {
        wb.sheets[0].hidden_rows_user.insert(r);
    }
    let est = compute_export_estimate(&wb, 0, &[(0, 0, 0, 0)], &cfg_base, None);
    assert_eq!(est.skipped_hidden_rows, 10);

    let path_vis = env.path("visible_rows.png");
    let target_vis = SaveTarget::capture(&path_vis).expect("capture visible_rows.png");
    let out_vis = spawn_image_export(ImageExportRequest {
        doc_uid: 1,
        book: wb.clone(),
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg_base.clone(),
        dest: ExportDestination::SingleFile(target_vis),
        test_on_step: None,
    })
    .wait()
    .expect("export visible rows");
    let (w_vis, h_vis) = match out_vis {
        ImageExportOutcome::SingleFile { width, height, .. } => (width, height),
        other => panic!("unexpected outcome: {other:?}"),
    };
    assert_eq!(w_vis, w_all);
    assert!(
        h_vis + 120 < h_all,
        "skipping 10 hidden/filtered rows must shrink long-image height: visible={h_vis}, all={h_all}"
    );

    // 对比开启网格线 + 水印 + 行号列标后的输出（尺寸扩大且像素显著变化）
    let mut cfg_rich = cfg_base;
    cfg_rich.show_gridlines = true;
    cfg_rich.show_headings = true;
    cfg_rich.enable_watermark = true;
    cfg_rich.watermark.text = "机密测试".into();
    cfg_rich.watermark.opacity = 0.35;
    cfg_rich.watermark.tiled = true;

    let path_rich = env.path("visible_rich.png");
    let target_rich = SaveTarget::capture(&path_rich).expect("capture visible_rich.png");
    let out_rich = spawn_image_export(ImageExportRequest {
        doc_uid: 1,
        book: wb,
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg_rich,
        dest: ExportDestination::SingleFile(target_rich),
        test_on_step: None,
    })
    .wait()
    .expect("export rich png");
    let (w_rich, h_rich) = match out_rich {
        ImageExportOutcome::SingleFile { width, height, .. } => (width, height),
        other => panic!("unexpected outcome: {other:?}"),
    };
    assert!(
        w_rich > w_vis && h_rich > h_vis,
        "enabling row/col headings must expand canvas: rich=({w_rich},{h_rich}) vs plain=({w_vis},{h_vis})"
    );
    let img_rich = image::open(&path_rich).expect("open rich png").to_rgb8();
    let non_white = img_rich
        .pixels()
        .filter(|p| p[0] < 248 || p[1] < 248 || p[2] < 248)
        .count();
    assert!(
        non_white > 1_000,
        "rich long image with headings/gridlines/watermark must render visible pixels, got {non_white}"
    );
}

#[test]
fn transparent_png_preserves_alpha_and_jpeg_respects_quality_with_white_bg() {
    let env = TestEnv::new("img-export-alpha-jpeg");
    let wb = make_sample_workbook();

    // 1) 透明背景 PNG：外边距角落像素必须全透明（alpha == 0），填充表头单元格像素必须不透明（alpha == 255）
    let mut cfg_trans = ImageExportConfig::from_sheet(&wb.sheets[0], ImageExportMode::SheetLongImage);
    cfg_trans.format = ImageFormat::Png;
    cfg_trans.transparent_bg = true;
    cfg_trans.clarity = ClarityTier::X1;
    cfg_trans.padding = PaddingPreset::Standard;
    cfg_trans.show_gridlines = false;
    cfg_trans.enable_watermark = true;
    cfg_trans.watermark.text = "水印".into();
    cfg_trans.watermark.opacity = 0.25;

    let trans_path = env.path("transparent.png");
    let target_trans = SaveTarget::capture(&trans_path).unwrap();
    spawn_image_export(ImageExportRequest {
        doc_uid: 2,
        book: wb.clone(),
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg_trans,
        dest: ExportDestination::SingleFile(target_trans),
        test_on_step: None,
    })
    .wait()
    .expect("export transparent png");

    let trans_img = image::open(&trans_path).expect("open transparent png");
    assert!(
        trans_img.color().has_alpha(),
        "transparent PNG must encode an alpha channel, got {:?}",
        trans_img.color()
    );
    let rgba = trans_img.to_rgba8();
    let corner = rgba.get_pixel(1, 1);
    assert_eq!(
        corner[3], 0,
        "unfilled outer margin corner must be fully transparent (alpha=0), got {corner:?}"
    );
    let opaque_count = rgba.pixels().filter(|p| p[3] == 255).count();
    let transparent_count = rgba.pixels().filter(|p| p[3] == 0).count();
    assert!(
        opaque_count > 500 && transparent_count > 500,
        "transparent PNG should contain both opaque content ({opaque_count}) and transparent background ({transparent_count})"
    );

    // 2) JPEG 白底 + 质量档位对比（高质量文件体积大于低质量，且带标准 SOI 魔数 FF D8 FF）
    let mut cfg_jpg_hi = ImageExportConfig::from_sheet(&wb.sheets[0], ImageExportMode::SheetLongImage);
    cfg_jpg_hi.format = ImageFormat::Jpeg;
    cfg_jpg_hi.transparent_bg = true; // JPEG 必须忽略透明开关，始终白底
    cfg_jpg_hi.jpeg_quality = 98;
    cfg_jpg_hi.clarity = ClarityTier::X2;

    let hi_path = env.path("high.jpg");
    spawn_image_export(ImageExportRequest {
        doc_uid: 2,
        book: wb.clone(),
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg_jpg_hi.clone(),
        dest: ExportDestination::SingleFile(SaveTarget::capture(&hi_path).unwrap()),
        test_on_step: None,
    })
    .wait()
    .expect("export high quality jpeg");

    let mut cfg_jpg_lo = cfg_jpg_hi;
    cfg_jpg_lo.jpeg_quality = 60;
    let lo_path = env.path("low.jpg");
    spawn_image_export(ImageExportRequest {
        doc_uid: 2,
        book: wb,
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg_jpg_lo,
        dest: ExportDestination::SingleFile(SaveTarget::capture(&lo_path).unwrap()),
        test_on_step: None,
    })
    .wait()
    .expect("export low quality jpeg");

    let hi_bytes = std::fs::read(&hi_path).unwrap();
    let lo_bytes = std::fs::read(&lo_path).unwrap();
    assert!(hi_bytes.starts_with(&[0xFF, 0xD8, 0xFF]));
    assert!(lo_bytes.starts_with(&[0xFF, 0xD8, 0xFF]));
    assert!(
        hi_bytes.len() > lo_bytes.len(),
        "quality 98 JPEG ({} B) must be larger than quality 60 JPEG ({} B)",
        hi_bytes.len(),
        lo_bytes.len()
    );
    let hi_img = image::load_from_memory(&hi_bytes).expect("decode jpeg").to_rgb8();
    let corner_rgb = hi_img.get_pixel(1, 1);
    assert!(
        corner_rgb[0] >= 250 && corner_rgb[1] >= 250 && corner_rgb[2] >= 250,
        "JPEG background must remain white, got {corner_rgb:?}"
    );
}

#[test]
fn selection_image_merges_multi_selection_bbox_expands_merges_and_copies_to_clipboard_hook() {
    let _env = TestEnv::new("img-export-selection-clip");
    let mut wb = make_sample_workbook();
    // 添加一个跨越选区边界的合并单元格 (0,0)-(0,3)
    wb.sheets[0].merges.push((0, 0, 0, 3));

    // 多选区：(0,0)-(2,1) 与 (4,2)-(6,2) -> 合并包围盒应为 (0,0)-(6,2)，再因合并格扩展至 (0,0)-(6,3)
    let summary = compute_selection_bounds(&wb.sheets[0], &[(0, 0, 2, 1), (4, 2, 6, 2)])
        .expect("selection summary");
    assert_eq!(summary.rect_count, 2);
    assert!(summary.expanded_for_merges);
    assert_eq!(summary.bounds, (0, 0, 6, 3));

    // 整列选中（A:A）必须自动裁剪空尾至实际内容行
    let col_summary =
        compute_selection_bounds(&wb.sheets[0], &[(0, 0, sheetcore::sync::MAX_ROWS - 1, 0)])
            .expect("whole col summary");
    assert!(col_summary.trimmed_empty_tail);
    assert_eq!(col_summary.bounds.2, 20);

    // 复制选区高清图到测试隔离剪贴板槽
    const CLIP_TEST_UID: u64 = 0x5E1E_0003;
    let _ = take_test_clipboard_image(CLIP_TEST_UID);
    let mut cfg = ImageExportConfig::from_sheet(&wb.sheets[0], ImageExportMode::SelectionImage);
    cfg.clarity = ClarityTier::X2;
    cfg.padding = PaddingPreset::Standard;
    cfg.show_gridlines = true;

    let res = spawn_image_export(ImageExportRequest {
        doc_uid: CLIP_TEST_UID,
        book: wb,
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 2, 1), (4, 2, 6, 2)],
        needs_formula_refresh: false,
        config: cfg,
        dest: ExportDestination::Clipboard,
        test_on_step: None,
    })
    .wait()
    .expect("clipboard export");
    let (cw, ch) = match res {
        ImageExportOutcome::Clipboard { width, height } => (width, height),
        other => panic!("expected Clipboard outcome, got {other:?}"),
    };
    let (tw, th, rgba) =
        take_test_clipboard_image(CLIP_TEST_UID).expect("test clipboard image captured");
    assert_eq!((tw, th), (cw, ch));
    assert_eq!(rgba.len(), (cw as usize) * (ch as usize) * 4);
    assert!(cw > 200 && ch > 150);
}

#[test]
fn batch_pages_export_naming_template_anti_overwrite_and_whole_workbook() {
    let env = TestEnv::new("img-export-batch-pages");
    let mut wb = Workbook::new_blank();
    wb.draft_title = Some("季度财务报告".into());
    wb.sheets[0].name = "资产/负债表".into();
    for r in 0..95u32 {
        wb.sheets[0].set(
            r,
            0,
            Cell {
                value: Value::Text(format!("行-{r}").into()),
                formula: None,
            },
        );
    }
    let mut s2 = sheetcore::model::Sheet::new("利润表");
    s2.set(
        0,
        0,
        Cell {
            value: Value::Text("营业收入".into()),
            formula: None,
        },
    );
    wb.sheets.push(s2);
    let mut s_hidden = sheetcore::model::Sheet::new("隐藏底稿");
    s_hidden.hidden = true;
    s_hidden.set(
        0,
        0,
        Cell {
            value: Value::Text("不应导出".into()),
            formula: None,
        },
    );
    wb.sheets.push(s_hidden);

    // 校验命名模板替换与补零逻辑
    assert_eq!(
        render_batch_filename_stem("{表名}_第{页码}页", "利润表", "季报", 2, 12, 5, 20),
        "利润表_第02页"
    );
    assert_eq!(
        render_batch_filename_stem("{工作簿}_{表名}_{序号}", "利润表", "季报", 1, 3, 4, 15),
        "季报_利润表_04"
    );

    let mut cfg = ImageExportConfig::from_sheet(&wb.sheets[0], ImageExportMode::BatchPages);
    cfg.batch_scope = BatchScope::WholeWorkbook;
    cfg.format = ImageFormat::Png;
    cfg.clarity = ClarityTier::X1;
    cfg.batch_name_template = "{表名}_第{页码}页".into();

    let out1 = spawn_image_export(ImageExportRequest {
        doc_uid: 4,
        book: wb.clone(),
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg.clone(),
        dest: ExportDestination::BatchFolder(env.root().to_path_buf()),
        test_on_step: None,
    })
    .wait()
    .expect("batch export 1");
    let (folder1, files1, sheets1) = match out1 {
        ImageExportOutcome::BatchFolder {
            folder,
            files,
            sheets,
            ..
        } => (folder, files, sheets),
        other => panic!("unexpected outcome: {other:?}"),
    };
    assert_eq!(sheets1, 2, "hidden sheet must be skipped");
    assert!(files1 >= 3, "multi-page sheet1 + sheet2 should produce >= 3 images, got {files1}");
    let entries1: Vec<String> = std::fs::read_dir(&folder1)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries1.len(), files1);
    assert!(entries1.iter().all(|n| n.ends_with(".png")));
    assert!(
        entries1.iter().all(|n| !n.contains("隐藏底稿")),
        "hidden sheet must never appear in exported files: {entries1:?}"
    );
    assert!(
        entries1.iter().any(|n| n.contains("资产_负债表_第1页.png")),
        "illegal path char `/` must be sanitized: {entries1:?}"
    );

    // 二次导出至同一父目录：必须自动生成带序号的新目录，绝不覆盖首次导出结果
    let out2 = spawn_image_export(ImageExportRequest {
        doc_uid: 4,
        book: wb,
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg,
        dest: ExportDestination::BatchFolder(env.root().to_path_buf()),
        test_on_step: None,
    })
    .wait()
    .expect("batch export 2");
    let folder2 = match out2 {
        ImageExportOutcome::BatchFolder { folder, .. } => folder,
        other => panic!("unexpected outcome: {other:?}"),
    };
    assert_ne!(folder1, folder2, "second batch export must not overwrite existing folder");
    assert!(folder1.exists() && folder2.exists());
}

#[test]
fn pixel_and_memory_safety_cap_rejects_oversized_and_allows_auto_fit() {
    let env = TestEnv::new("img-export-safety-cap");
    let mut wb = Workbook::new_blank();
    // 构造超高工作表：3,000 行 * 20 px = 60,000 px（1x 下已超过 32,768 px 高度硬上限）
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("起点".into()),
            formula: None,
        },
    );
    wb.sheets[0].set(
        2_999,
        2,
        Cell {
            value: Value::Text("终点".into()),
            formula: None,
        },
    );

    let mut cfg = ImageExportConfig::from_sheet(&wb.sheets[0], ImageExportMode::SheetLongImage);
    cfg.clarity = ClarityTier::X1;
    cfg.auto_fit_to_cap = false;

    let est_reject = compute_export_estimate(&wb, 0, &[(0, 0, 0, 0)], &cfg, None);
    assert!(est_reject.over_single_cap);
    assert!(
        est_reject.blocker.is_some(),
        "oversized sheet without auto_fit_to_cap must be blocked"
    );

    // 即使直接启动后台导出也必须拒绝，不生成半成品文件
    let reject_path = env.path("oversized.png");
    let err = spawn_image_export(ImageExportRequest {
        doc_uid: 5,
        book: wb.clone(),
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg.clone(),
        dest: ExportDestination::SingleFile(SaveTarget::capture(&reject_path).unwrap()),
        test_on_step: None,
    })
    .wait();
    assert!(err.is_err(), "oversized single image must fail safety check");
    assert!(!reject_path.exists());

    // 开启自动适配倍率：应缩放至安全上限以内并成功输出有效 PNG
    cfg.auto_fit_to_cap = true;
    let est_fit = compute_export_estimate(&wb, 0, &[(0, 0, 0, 0)], &cfg, None);
    assert!(est_fit.blocker.is_none(), "auto_fit should clear blocker: {:?}", est_fit.blocker);
    let (fw, fh) = est_fit.effective_px.expect("effective px");
    assert!(fw <= MAX_IMG_WIDTH_PX && fh <= MAX_IMG_HEIGHT_PX);
    assert!(u64::from(fw) * u64::from(fh) <= MAX_IMG_PIXELS);
    assert!(est_fit.effective_dpi < ClarityTier::X1.dpi());
}

#[test]
fn cancel_and_doc_close_leave_zero_half_written_files_and_isolate_tabs() {
    let env = TestEnv::new("img-export-cancel-isolate");
    let mut wb = Workbook::new_blank();
    wb.draft_title = Some("取消测试".into());
    for r in 0..160u32 {
        wb.sheets[0].set(
            r,
            0,
            Cell {
                value: Value::Text(format!("条目-{r}").into()),
                formula: None,
            },
        );
    }

    // 1) 批量导出中途在第 1 页完成后触发取消 -> 必须返回 Cancelled 且磁盘不留任何输出目录或 `.cellan-export-*` 暂存目录
    let mut cfg = ImageExportConfig::from_sheet(&wb.sheets[0], ImageExportMode::BatchPages);
    cfg.clarity = ClarityTier::X1;
    let cancel_dir = env.path("cancel_out");
    std::fs::create_dir_all(&cancel_dir).unwrap();
    let steps = Arc::new(AtomicUsize::new(0));
    let steps_cb = Arc::clone(&steps);
    let outcome = spawn_image_export(ImageExportRequest {
        doc_uid: 6,
        book: wb.clone(),
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg,
        dest: ExportDestination::BatchFolder(cancel_dir.clone()),
        test_on_step: Some(Arc::new(move |done, ctl| {
            steps_cb.store(done, Ordering::SeqCst);
            if done >= 1 {
                ctl.cancel();
            }
        })),
    })
    .wait()
    .expect("cancelled batch returns Ok(Cancelled)");
    assert!(matches!(outcome, ImageExportOutcome::Cancelled));
    assert_eq!(steps.load(Ordering::SeqCst), 1);
    let leftovers: Vec<_> = std::fs::read_dir(&cancel_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        leftovers.is_empty(),
        "cancelled batch export must leave zero folders or temp staging dirs, found: {leftovers:?}"
    );

    // 2) M7/M9 标签隔离：标签 A 切至标签 B 后，标签 A 的后台导出错误只落到标签 A 停泊通知，绝不污染标签 B；
    //    `forget_document(uid_a)` 立即取消并移除标签 A 任务。
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("表A".into()),
            formula: None,
        },
    );
    let uid_a = app.doc_uid;
    app.open_image_export_dialog(Some(ImageExportMode::BatchPages));
    {
        let st = app.print_studio.image_export.as_mut().expect("image export state");
        let panel = st.panel.as_mut().expect("panel open");
        // 指向一个不存在的输出目录以确定性触发后台错误
        panel.batch_folder = Some(env.path("nonexistent_dir_xyz"));
    }
    {
        let mut panel = app
            .print_studio
            .image_export
            .as_mut()
            .unwrap()
            .panel
            .take()
            .unwrap();
        let view = app.image_export_view();
        panel.start_batch_folder(&view);
        assert!(panel.job.is_some());
        app.print_studio.image_export.as_mut().unwrap().panel = Some(panel);
    }
    // 切至新标签 B：标签 A 的运行中任务自动托管至 bg_jobs[uid_a]，标签 B 无模态弹窗
    crate::doc_io::tabs::open_detached_workbook_in_new_tab(
        &mut *app,
        Workbook::new_blank(),
        String::new(),
        None,
    );
    let uid_b = app.doc_uid;
    assert_ne!(uid_a, uid_b);
    assert!(!app.print_studio.has_open_image_export_dialog());

    let started = std::time::Instant::now();
    loop {
        let _ = ctx.run(egui::RawInput::default(), |c| app.draw_print_studio(c));
        let still_running = app
            .print_studio
            .image_export
            .as_ref()
            .is_some_and(|st| st.has_active_job_for(uid_a));
        if !still_running {
            break;
        }
        assert!(started.elapsed().as_secs() < 15, "parked tab image export poll timed out");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        app.doc.load.notice.is_none(),
        "parked Tab A image export error must NOT leak onto active Tab B: {:?}",
        app.doc.load.notice
    );
    let parked_notice = app
        .workspace
        .tabs
        .iter()
        .find_map(|t| match t {
            crate::doc_session::TabSlot::Parked(d) if d.core.doc_uid == uid_a => {
                d.state.load.notice.clone()
            }
            _ => None,
        })
        .expect("parked Tab A must receive its own image_export_err notice");
    assert_eq!(parked_notice.tag, Some("image_export_err"));
    assert_eq!(parked_notice.target_doc_uid, Some(uid_a));

    // 打开弹窗并验证 forget_document(uid_b) 精准清理当前标签的弹窗状态
    app.open_image_export_dialog(Some(ImageExportMode::SheetLongImage));
    assert!(app.print_studio.has_open_image_export_dialog());
    app.print_studio.forget_document(uid_a);
    assert!(
        app.print_studio.has_open_image_export_dialog(),
        "forgetting unrelated doc must not close active doc's dialog"
    );
    app.print_studio.forget_document(uid_b);
    assert!(
        !app.print_studio.has_open_image_export_dialog(),
        "forgetting owning doc must immediately close and cancel its dialog"
    );
}

#[test]
fn image_export_dialog_keeps_footer_on_short_screens() {
    let _env = TestEnv::new("image-export-short-screen");
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(760.0, 420.0));
    for action in ["ExportSheetLongImage", "ExportSelectionImage", "ExportAllPagesImages"] {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        app.ribbon_action(action, &ctx);
        let panel = app.print_studio.image_export.as_mut().unwrap().panel.as_mut().unwrap();
        panel.config.enable_watermark = true;
        panel.watermark_expanded = true;
        let mut cancel = None;
        for frame in 0..4 {
            let out = ctx.run(egui::RawInput {
                screen_rect: Some(screen),
                time: Some(frame as f64 * 0.2),
                ..Default::default()
            }, |ctx| {
                crate::ui_kit::reset_dialog_blocking(ctx);
                app.draw_print_studio(ctx);
            });
            cancel = out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == crate::i18n::pick("取消", "Cancel") => {
                    let center = t.galley.rect.translate(t.pos.to_vec2()).center();
                    s.clip_rect.contains(center).then_some(center)
                }
                _ => None,
            });
        }
        let button = cancel.unwrap_or_else(|| panic!("{action}: cancel button clipped"));
        assert!(button.y + 16.0 <= screen.bottom(), "{action}: {button:?}");
        let id = egui::Id::new(("dlgwin_id", "image_export_dialog")).with("area");
        let dialog = ctx.memory(|m| m.area_rect(id)).unwrap();
        assert!(screen.contains_rect(dialog), "{action}: {dialog:?}");
    }
}

#[test]
fn image_export_dialog_headless_ui_smoke_and_ui_kit_controls() {
    let _env = TestEnv::new("img-export-ui-smoke");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("测试报表".into()),
            formula: None,
        },
    );
    app.wb.sheets[0].set(
        1,
        1,
        Cell {
            value: Value::Number(88_888.0),
            formula: None,
        },
    );

    let input = |t: f64| egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 820.0))),
        time: Some(t),
        ..Default::default()
    };

    for (i, (action, expected_mode)) in [
        ("ExportSheetLongImage", ImageExportMode::SheetLongImage),
        ("ExportSelectionImage", ImageExportMode::SelectionImage),
        ("ExportAllPagesImages", ImageExportMode::BatchPages),
    ]
    .into_iter()
    .enumerate()
    {
        app.ribbon_action(action, &ctx);
        assert!(
            app.print_studio.has_open_image_export_dialog(),
            "ribbon_action({action}) must open the image export dialog"
        );
        let panel = app
            .print_studio
            .image_export
            .as_mut()
            .and_then(|s| s.panel.as_mut())
            .expect("image export panel must exist");
        assert_eq!(
            panel.config.mode, expected_mode,
            "ribbon_action({action}) must select {expected_mode:?}"
        );
        panel.config.enable_watermark = true;
        panel.watermark_expanded = true;
        panel.config.watermark.text = "内部审阅".into();
        panel.config.format = if i == 1 {
            ImageFormat::Jpeg
        } else {
            ImageFormat::Png
        };
        crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::Light);
        let _ = ctx.run(input(i as f64 * 0.2), |c| app.draw_print_studio(c));
        crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::HighContrast);
        let _ = ctx.run(input(i as f64 * 0.2 + 0.1), |c| app.draw_print_studio(c));
    }
    crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::Light);
    assert!(app.print_studio.has_open_image_export_dialog());

    // 通过 Ribbon 真实入口触发「复制选区高清图」，验证后台完成、测试剪贴板槽写入且不修改工作簿/撤销栈
    if let Some(st) = app.print_studio.image_export.as_mut() {
        st.panel = None;
    }
    app.sel = (0, 0);
    app.sel_end = (1, 1);
    app.wb.dirty = false;
    let undo_before = app.undo.depth();
    let uid = app.doc_uid;
    let _ = take_test_clipboard_image(uid);
    app.ribbon_action("CopySelectionAsImage", &ctx);
    let started = std::time::Instant::now();
    loop {
        let _ = ctx.run(input(1.0), |c| app.draw_print_studio(c));
        let still_running = app
            .print_studio
            .image_export
            .as_ref()
            .is_some_and(|st| st.has_active_job_for(uid));
        if !still_running {
            break;
        }
        assert!(
            started.elapsed().as_secs() < 15,
            "CopySelectionAsImage background job timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let (cw, ch, rgba) = take_test_clipboard_image(uid)
        .expect("ribbon_action(CopySelectionAsImage) must populate test clipboard image");
    assert!(cw > 100 && ch > 50);
    assert_eq!(rgba.len(), (cw as usize) * (ch as usize) * 4);
    assert!(
        !app.wb.dirty && app.undo.depth() == undo_before,
        "CopySelectionAsImage is read-only and must not dirty workbook or push undo history"
    );
}

#[test]
fn narrow_export_has_no_black_or_opaque_stripe_and_bg_jobs_do_not_drop_prior_job() {
    let env = TestEnv::new("img-export-m17");
    let mut wb = Workbook::new_blank();
    // Single very narrow column (6 px wide, PaddingPreset::None) -> width_pt < 12 -> raster_pixel_dims clamps px_w=16!
    wb.sheets[0].cols.set(0, 6.0);
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("I".into()),
            formula: None,
        },
    );

    // 1a) Direct narrow-canvas rasterization (`pw_pt = 4.0`, `dpi = 96.0`): `(pw_pt * sx).round() == 5`
    //     while `raster_pixel_dims` clamps `px_w = 16`. Every pixel in columns `5..16` MUST be
    //     transparent `[0, 0, 0, 0]` on transparent PNG and pure white `[255, 255, 255, 255]` on white PNG
    //     (never an opaque black stripe!).
    let empty_out = sheetcore::print::Out::default();
    let (rw_t, rh_t, trans_bytes) = crate::native_print::render_out_to_image_bytes_banded(
        4.0,
        20.0,
        crate::native_print::RasterOptions {
            dpi: 96.0,
            format: crate::native_print::RasterFormat::Png { transparent_bg: true },
            monochrome: false,
        },
        &empty_out,
        None,
        |_, _| {},
    )
    .expect("direct narrow transparent raster");
    assert_eq!(rw_t, 16, "4pt @ 96dpi must clamp to px_w = 16");
    let direct_trans = image::load_from_memory(&trans_bytes).unwrap().to_rgba8();
    assert_eq!((direct_trans.width(), direct_trans.height()), (rw_t, rh_t));
    for y in 0..direct_trans.height() {
        for x in 5..direct_trans.width() {
            let px = direct_trans.get_pixel(x, y).0;
            assert_eq!(
                px,
                [0, 0, 0, 0],
                "M17: transparent narrow pixel ({x},{y}) must be transparent, not opaque black: {px:?}"
            );
        }
    }

    let (rw_w, rh_w, white_bytes) = crate::native_print::render_out_to_image_bytes_banded(
        4.0,
        20.0,
        crate::native_print::RasterOptions {
            dpi: 96.0,
            format: crate::native_print::RasterFormat::Png { transparent_bg: false },
            monochrome: false,
        },
        &empty_out,
        None,
        |_, _| {},
    )
    .expect("direct narrow white raster");
    assert_eq!(rw_w, 16);
    let direct_white = image::load_from_memory(&white_bytes).unwrap().to_rgba8();
    assert_eq!((direct_white.width(), direct_white.height()), (rw_w, rh_w));
    for y in 0..direct_white.height() {
        for x in 5..direct_white.width() {
            let px = direct_white.get_pixel(x, y).0;
            assert_eq!(
                px,
                [255, 255, 255, 255],
                "M17: white-bg narrow pixel ({x},{y}) must be pure white, not black stripe: {px:?}"
            );
        }
    }

    // 1b) End-to-end narrow selection PNG exports (transparent & white bg) also have clean right edges!
    let mut cfg_trans = ImageExportConfig::from_sheet(&wb.sheets[0], ImageExportMode::SelectionImage);
    cfg_trans.format = ImageFormat::Png;
    cfg_trans.transparent_bg = true;
    cfg_trans.clarity = ClarityTier::X1;
    cfg_trans.padding = PaddingPreset::None;
    cfg_trans.show_gridlines = false;
    cfg_trans.show_headings = false;
    let trans_path = env.path("narrow_trans.png");
    spawn_image_export(ImageExportRequest {
        doc_uid: 170,
        book: wb.clone(),
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg_trans.clone(),
        dest: ExportDestination::SingleFile(SaveTarget::capture(&trans_path).unwrap()),
        test_on_step: None,
    })
    .wait()
    .expect("narrow transparent export");
    let img_trans = image::open(&trans_path).unwrap().to_rgba8();
    assert!(img_trans.width() >= 16);
    for y in 0..img_trans.height() {
        let right_px = img_trans.get_pixel(img_trans.width() - 1, y).0;
        assert_eq!(
            right_px[3], 0,
            "M17: right edge pixel at y={y} must be transparent, not opaque black stripe: {right_px:?}"
        );
    }

    // 1c) White-background PNG narrow export: right-edge pixels must be pure white `[255, 255, 255, 255]`!
    let mut cfg_white = cfg_trans;
    cfg_white.transparent_bg = false;
    let white_path = env.path("narrow_white.png");
    spawn_image_export(ImageExportRequest {
        doc_uid: 171,
        book: wb.clone(),
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg_white.clone(),
        dest: ExportDestination::SingleFile(SaveTarget::capture(&white_path).unwrap()),
        test_on_step: None,
    })
    .wait()
    .expect("narrow white export");
    let img_white = image::open(&white_path).unwrap().to_rgba8();
    for y in 0..img_white.height() {
        let right_px = img_white.get_pixel(img_white.width() - 1, y).0;
        assert_eq!(
            right_px,
            [255, 255, 255, 255],
            "M17: right edge pixel at y={y} must be pure white, not black stripe: {right_px:?}"
        );
    }

    // 2) Second background export on the SAME doc_uid must NOT silently drop/cancel the first running job!
    let ctx = egui::Context::default();
    let mut state = ImageExportState::default();
    let p1 = env.path("concurrent_1.png");
    let p2 = env.path("concurrent_2.png");
    let gate = Arc::new(AtomicBool::new(false));
    let gate_cb = Arc::clone(&gate);
    let job1 = spawn_image_export(ImageExportRequest {
        doc_uid: 777,
        book: wb.clone(),
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg_white.clone(),
        dest: ExportDestination::SingleFile(SaveTarget::capture(&p1).unwrap()),
        test_on_step: Some(Arc::new(move |_done, ctl| {
            let start = std::time::Instant::now();
            while !gate_cb.load(Ordering::SeqCst)
                && !ctl.is_cancelled()
                && start.elapsed().as_secs() < 5
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        })),
    });
    let job2 = spawn_image_export(ImageExportRequest {
        doc_uid: 777,
        book: wb,
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config: cfg_white,
        dest: ExportDestination::SingleFile(SaveTarget::capture(&p2).unwrap()),
        test_on_step: None,
    });
    state.push_bg_job(job1);
    state.push_bg_job(job2);
    assert_eq!(state.bg_job_count_for(777), 2);
    gate.store(true, Ordering::SeqCst);

    let mut results = Vec::new();
    let started = std::time::Instant::now();
    while state.has_active_job_for(777) {
        results.extend(state.poll_bg_jobs(&ctx));
        assert!(started.elapsed().as_secs() < 15, "concurrent bg jobs timed out");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(results.len(), 2, "M17: both concurrent exports on same doc_uid must finish");
    for (uid, res) in results {
        assert_eq!(uid, 777);
        assert!(
            matches!(res, Ok(ImageExportOutcome::SingleFile { .. })),
            "M17: neither job may be silently cancelled, got {res:?}"
        );
    }
    assert!(p1.exists() && p2.exists(), "both output files must exist on disk");
}

#[test]
fn batch_estimate_uses_largest_live_page_not_first_page_or_independent_maxima() {
    let env = TestEnv::new("m1-batch-pixels");
    let mut mismatches = Vec::new();
    for (first, second, sideways) in [(70, 8, false), (8, 70, false), (8, 8, true)] {
        let mut w = Workbook::new_blank();
        w.sheets.push(sheetcore::Sheet::new("Tail"));
        for (i, sh) in w.sheets.iter_mut().enumerate() {
            sh.name = (if i == 0 { "Front" } else { "Tail" }).into();
            sh.page.paper = [first, second][i];
            sh.page.landscape = i == 1 && sideways;
            sh.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        }
        let view = super::ImageExportView {
            doc_uid: 920,
            doc_gen: 0,
            wb_epoch: 1,
            wb: &w,
            sheet_idx: 0,
            sel_rects: vec![],
            needs_formula_refresh: false,
            default_folder: Some(env.root().to_owned()),
        };
        let mut panel = super::ImageExportPanel::new(&view, ImageExportMode::BatchPages);
        for tier in [ClarityTier::X1, ClarityTier::X2] {
            for transparent in [false, true] {
                let mut cfg = ImageExportConfig::from_sheet(&w.sheets[0], ImageExportMode::BatchPages);
                cfg.clarity = tier;
                cfg.transparent_bg = transparent;
                cfg.batch_name_template = "{表名}_{页码}".into();
                cfg.batch_scope = BatchScope::ActiveSheet;
                cfg.batch_page_range = "1".into();
                // 单页逐表取实际所选尺寸，自行按条带规则算字节，不调用被测的内存估算函数。
                let pages = [0, 1].map(|i| {
                    let e = compute_export_estimate(&w, i, &[], &cfg, Some(env.root()));
                    assert_eq!(e.batch_page_count, 1);
                    let px = e.effective_px.unwrap();
                    if tier == ClarityTier::X1 && !sideways {
                        let expected = if [first, second][i] == 8 { (1123, 1587) } else { (397, 559) };
                        assert_eq!(px, expected);
                    }
                    let (width, height) = (u64::from(px.0), u64::from(px.1));
                    let bytes = width * height * (if transparent { 4 } else { 3 })
                        + width * height.min(2048) * (if transparent { 8 } else { 4 });
                    let mb = bytes as f32 / 1_048_576.0;
                    assert!((mb - e.estimated_mem_mb).abs() < 0.001);
                    (px, bytes)
                });
                if sideways {
                    assert!(pages[0].0.0 < pages[1].0.0 && pages[0].0.1 > pages[1].0.1);
                    if tier == ClarityTier::X2 {
                        assert!(pages[0].0.1 > 2048);
                    }
                }
                let peak = pages.iter().map(|p| p.1).max().unwrap();
                cfg.batch_scope = BatchScope::WholeWorkbook;
                cfg.batch_page_range.clear();
                panel.config = cfg;
                let e = panel.current_estimate(&view);
                assert_eq!((e.batch_sheet_count, e.batch_page_count), (2, 2));
                assert!(e.sample_filename.as_deref().is_some_and(|s| s.starts_with("Front_")));
                let px = e.effective_px.unwrap();
                let ok = pages.contains(&(px, peak))
                    && (peak as f32 / 1_048_576.0 - e.estimated_mem_mb).abs() < 0.001;
                eprintln!(
                    "pages={pages:?} transparent={transparent} peak={peak} estimated={px:?} {:.4} MiB",
                    e.estimated_mem_mb
                );
                if !ok {
                    mismatches.push((pages, px, peak, e.estimated_mem_mb));
                }
            }
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:?}");
}

#[cfg(test)]
mod m3x_e_stair {
    use super::*;
    use crate::test_env::FixtureSheets as _;
    #[test]
    fn m3x1263_selection_png_encloses_the_entire_staircase_even_in_reverse_order() {
        let env = TestEnv::new("m3x1263");
        env.sc("SC_AUTO_SHARE", "0");
        for (rev, second) in [(false, 0u32), (true, 0), (false, 6), (true, 6)] {
            let ctx = egui::Context::default();
            let mut a = SheetApp::new_with_context(&ctx, None);
            a.workspace.has_open_workbook = true;
            a.workspace.show_start = false;
            a.app.autosave = false;
            a.app.prefs.autorecover = false;
            a.app.prefs.backup_enabled = false;
            a.doc.collab.auto_share = false;
            assert!(a.net.is_none());
            let marker = a.wb.styles.intern(CellStyle { fill: Some([250, 13, 121]), ..Default::default() });
            let sh = a.wb.fixture_sheet_mut(0);
            let txt = |label: &str| Cell { value: Value::Text(label.into()), formula: None };
            sh.set(0, 0, txt("A1"));
            sh.set(7, second, txt("end"));
            for c in 0..6 {
                let row = if rev { 1 + c } else { 6 - c };
                sh.set(row, c, txt(if c == 5 { "Sixth" } else { "Value" }));
                if c == 5 {
                    sh.set_style(row, c, marker);
                }
                sh.merges.merge_range(row, c, row, c + 1);
            }
            a.sel = (7, second);
            a.sel_end = a.sel;
            a.doc.view.extra_sel = vec![(0, 0, 0, 0)];
            let view = a.image_export_view();
            let rects = view.sel_rects;
            let bound = compute_selection_bounds(a.wb.sheet(0), &rects).unwrap().bounds;
            let mut cfg = ImageExportConfig::from_sheet(a.wb.sheet(0), ImageExportMode::SelectionImage);
            cfg.clarity = ClarityTier::X1;
            cfg.padding = PaddingPreset::Compact;
            cfg.show_gridlines = false;
            cfg.enable_watermark = false;
            let path = env.path(&format!("qvstair-{rev}-{second}.png"));
            let dest = SaveTarget::capture(&path).unwrap();
            let out = spawn_image_export(ImageExportRequest {
                doc_uid: view.doc_uid,
                book: a.wb.clone(),
                sheet_idx: 0,
                sel_rects: rects.clone(),
                needs_formula_refresh: false,
                config: cfg,
                dest: ExportDestination::SingleFile(dest),
                test_on_step: None,
            })
            .wait()
            .unwrap();
            assert!(matches!(out, ImageExportOutcome::SingleFile { .. }));
            let img = image::load_from_memory(&std::fs::read(path).unwrap()).unwrap().to_rgb8();
            let mark =
                img.pixels().filter(|px| px[0] > 230 && px[1] < 40 && px[2] > 110 && px[2] < 140).count();

            assert_eq!(bound, (0, 0, 7, 6), "rev={rev} c={second}");
            assert!(mark > 0, "missing the final pink merge rev={rev} c={second}");
        }
    }
}

#[test]
fn m4x_1555_tiled_watermark_changes_selection_png_pixels_around_first_row_threshold() {
    let env = TestEnv::new("m4x-short-selection");
    for (w, h) in [
        (160., 45.),
        (160., 69.),
        (160., 70.),
        (160., 71.),
        (24., 45.),
        (390., 290.),
    ] {
        let mut book = Workbook::new_blank();
        let sh = book.sheet_mut(0);
        sh.cols.set(0, w / 0.75);
        sh.rows.set(0, h / 0.75);
        sh.set(
            0,
            0,
            Cell {
                value: Value::Number(7.),
                formula: None,
            },
        );
        let mut config = ImageExportConfig::from_sheet(sh, ImageExportMode::SelectionImage);
        config.padding = PaddingPreset::None;
        config.clarity = ClarityTier::X1;
        config.show_gridlines = false;
        config.watermark.text = "M".into();
        config.watermark.color = [200, 0, 0];
        config.watermark.font_size = 18.;
        config.watermark.opacity = 0.65;
        config.watermark.angle_deg = 0.;
        config.watermark.tiled = true;
        let render = |enabled| {
            let mut cfg = config.clone();
            cfg.enable_watermark = enabled;
            let path = env.path(&format!("mark-{w}-{h}-{enabled}.png"));
            let dest = ExportDestination::SingleFile(SaveTarget::capture(&path).unwrap());
            spawn_image_export(ImageExportRequest {
                doc_uid: 1,
                book: book.clone(),
                sheet_idx: 0,
                sel_rects: vec![(0, 0, 0, 0)],
                needs_formula_refresh: false,
                config: cfg,
                dest,
                test_on_step: None,
            })
            .wait()
            .unwrap();
            image::open(&path).unwrap().to_rgb8()
        };
        let (clean, marked) = (render(false), render(true));
        assert_eq!(clean.dimensions(), marked.dimensions());
        assert!(
            clean.pixels().zip(marked.pixels()).filter(|(a, b)| a != b).count() > 5,
            "{w} x {h}"
        );
    }
}
