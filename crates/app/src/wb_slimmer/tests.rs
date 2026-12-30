//! 工作簿瘦身端到端、M6 事务契约、M7-M10 协作/取消/保护/备份与无头 UI 回归测试。

use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, GenericImageView, ImageEncoder};
use sheetcore::cell_images::CellImage;
use sheetcore::model::{Cell, Sheet, Value};
use sheetcore::pic::Picture;
use sheetcore::protection::SheetProtection;
use sheetcore::style::CellStyle;
use sheetcore::tx::TxError;
use sheetcore::workbook_slim::{
    analyze_workbook_with_disk, ImageQualityPreset, SlimExecutionSummary, SlimOptions,
    WorkbookSlimIntent,
};

use super::{
    build_apply_plan_sync, compress_single_image_bytes, SlimCompletionReport, WbSlimmerDialog,
    WbSlimmerEvent, WbSlimmerView,
};
use crate::backup_center::PreSlimBackupReceipt;
use crate::test_env::TestEnv;
use crate::theme::AppTheme;
use crate::SheetApp;

fn make_gradient_png(w: u32, h: u32, with_alpha: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if with_alpha {
        let mut raw = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                // 混合梯度 + 确定性噪声以制造较大 PNG 体积
                let n = ((x.wrapping_mul(73) ^ y.wrapping_mul(151)) & 0xFF) as u8;
                raw[idx] = ((x * 255 / w.max(1)) as u8).wrapping_add(n / 3);
                raw[idx + 1] = ((y * 255 / h.max(1)) as u8).wrapping_add(n / 2);
                raw[idx + 2] = n;
                raw[idx + 3] = if x < w / 3 { 128 } else { 255 };
            }
        }
        let enc = PngEncoder::new(&mut out);
        enc.write_image(&raw, w, h, ExtendedColorType::Rgba8)
            .expect("encode rgba png");
    } else {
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
    }
    out
}

#[test]
fn wb_slimmer_compress_preserves_transparent_png_and_shrinks_opaque_png_to_jpeg() {
    let _env = TestEnv::new("wb_slimmer_compress_codec");

    // 1. 不透明大图 PNG -> 缩放至 960px 并转为显著更小的 JPEG
    let opaque_png = make_gradient_png(1280, 720, false);
    let (jpg_bytes, jpg_ext, jw, jh) =
        compress_single_image_bytes(&opaque_png, "png", 960, 78).expect("opaque png shrinks");
    assert_eq!(jpg_ext, "jpg");
    assert_eq!(jw, 960);
    assert_eq!(jh, 540);
    assert!(
        jpg_bytes.len() * 3 < opaque_png.len(),
        "expected JPEG to be much smaller than raw opaque PNG: jpg={} png={}",
        jpg_bytes.len(),
        opaque_png.len()
    );

    // 2. 含半透明像素的大图 PNG -> 严格保留 PNG 格式与真实 Alpha 通道且体积更小
    let alpha_png = make_gradient_png(1200, 800, true);
    let (png_bytes, png_ext, pw, ph) =
        compress_single_image_bytes(&alpha_png, "png", 480, 78).expect("alpha png shrinks");
    assert_eq!(png_ext, "png");
    assert_eq!(pw, 480);
    assert_eq!(ph, 320);
    assert!(png_bytes.len() < alpha_png.len());
    let decoded = image::load_from_memory(&png_bytes).expect("decode compressed alpha png");
    assert_eq!(decoded.dimensions(), (480, 320));
    assert!(
        decoded.color().has_alpha() && decoded.to_rgba8().pixels().any(|p| p[3] < 255),
        "alpha channel must be preserved"
    );

    // 3. 极小图片压缩不会变小时返回 None（绝不反向膨胀）
    let tiny_png = make_gradient_png(4, 4, true);
    assert!(compress_single_image_bytes(&tiny_png, "png", 1440, 85).is_none());
}

#[test]
fn wb_slimmer_e2e_tx_undo_redo_and_xlsx_size_reduction() {
    let env = TestEnv::new("wb_slimmer_e2e_roundtrip");
    let xlsx_path = env.path("bloated_book.xlsx");

    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    // 构造真实内容 + 幽灵空样式/行高/列宽 + 失效名称 + 重复样式 + 不透明/透明大图 + 重复图 + 孤立内嵌图
    app.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Text("报表标题".into()),
            formula: None,
        },
    );
    app.wb.sheet_mut(0).set(
        1,
        0,
        Cell {
            value: Value::Number(123.45),
            formula: None,
        },
    );
    let ghost_st = app.wb.styles.intern(CellStyle {
        bold: true,
        ..CellStyle::default_dark()
    });
    for r in 300..360u32 {
        app.wb.sheet_mut(0).set_style(r, 0, ghost_st);
    }
    app.wb.sheet_mut(0).rows.set(400, 38.0);
    app.wb.sheet_mut(0).cols.set(45, 160.0);

    app.wb.names.push(("DeadName".into(), None, "Sheet1!#REF!".into()));
    app.wb.names.push(("KeepLive".into(), None, "Sheet1!$A$2".into()));
    app.wb.sheet_mut(0).set(
        2,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("=KeepLive*2".into()),
        },
    );

    let opaque_big = make_gradient_png(1200, 800, false);
    let alpha_big = make_gradient_png(1000, 600, true);
    app.wb.sheet_mut(0).pictures.push(Picture {
        rect: (0, 2, 4, 5),
        part: "xl/media/image1.png".into(),
        data: Some(Arc::new(opaque_big.clone())),
        ext: "png".into(),
        name: "大图1".into(),
        ..Picture::default()
    });
    app.wb.sheet_mut(0).pictures.push(Picture {
        rect: (5, 2, 9, 5),
        part: "xl/media/image2.png".into(),
        data: Some(Arc::new(opaque_big.clone())),
        ext: "png".into(),
        name: "大图1重复".into(),
        ..Picture::default()
    });
    app.wb.sheet_mut(0).pictures_dirty = true;

    app.wb.cell_images.insert(
        "ID_ALPHA".into(),
        CellImage {
            data: Arc::new(alpha_big.clone()),
            ext: "png".into(),
            alt: "透明徽标".into(),
            width: 1000,
            height: 600,
        },
    );
    app.wb.cell_image_catalog.insert("ID_ALPHA".into());
    app.wb.cell_images.insert(
        "ID_ORPHAN".into(),
        CellImage {
            data: Arc::new(opaque_big.clone()),
            ext: "png".into(),
            alt: "孤立图".into(),
            width: 1200,
            height: 800,
        },
    );
    app.wb.cell_image_catalog.insert("ID_ORPHAN".into());
    app.wb.sheet_mut(0).set(
        3,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("=DISPIMG(\"ID_ALPHA\",1)".into()),
        },
    );

    sheetcore::xlsx::save_atomic(&xlsx_path, &app.wb).expect("save baseline xlsx");
    let before_size = std::fs::metadata(&xlsx_path).expect("stat baseline").len();

    // 重新载入以覆盖真实延迟加载图片路径
    app.wb = sheetcore::xlsx::load(&xlsx_path).expect("reload baseline");
    assert!(app.wb.sheets[0].pictures.iter().all(|p| p.data.is_none()));

    let analysis = analyze_workbook_with_disk(&app.wb);
    assert!(analysis.total_ghost_style_cells >= 60);
    assert_eq!(analysis.broken_names.len(), 1);
    assert_eq!(analysis.orphan_cell_image_ids, vec!["ID_ORPHAN".to_owned()]);
    assert!(analysis.compressible_image_count >= 2);

    let opts = SlimOptions {
        image_preset: ImageQualityPreset::Screen960,
        jpeg_quality: 78,
        auto_backup: false,
        ..SlimOptions::default()
    };
    let plan = build_apply_plan_sync(&app.wb, &analysis, &opts, None, None).expect("build plan");
    let expected_doc = app.doc_uid;
    let expected_epoch = app.workspace.wb_epoch;
    let summary = app
        .execute_workbook_slim_tx(plan.intent, expected_doc, expected_epoch)
        .expect("commit slim tx");

    assert!(summary.ghost_style_cells_removed >= 60);
    assert_eq!(summary.names_removed, 1);
    assert_eq!(summary.orphan_cell_images_removed, 1);
    assert!(summary.images_compressed >= 2);
    assert!(app.wb.dirty);

    // 落盘后真实 .xlsx 体积必须显著下降
    sheetcore::xlsx::save_atomic(&xlsx_path, &app.wb).expect("save slimmed xlsx");
    let after_size = std::fs::metadata(&xlsx_path).expect("stat slimmed").len();
    assert!(
        after_size * 2 < before_size,
        "expected >50% real .xlsx reduction: before={before_size}, after={after_size}"
    );

    // 重开校验透明 PNG 保持 PNG 与透明通道、孤立图已消失、失效名称已清除
    let reopened = sheetcore::xlsx::load(&xlsx_path).expect("reopen slimmed");
    assert!(!reopened.cell_images.contains_key("ID_ORPHAN"));
    assert_eq!(reopened.cell_images["ID_ALPHA"].ext, "png");
    let alpha_dec = image::load_from_memory(&reopened.cell_images["ID_ALPHA"].data)
        .expect("decode reopened alpha");
    assert!(alpha_dec.to_rgba8().pixels().any(|p| p[3] < 255));
    assert!(reopened.names.iter().all(|(n, _, _)| n != "DeadName"));
    assert!(reopened.names.iter().any(|(n, _, _)| n == "KeepLive"));

    // 单步撤销 → 再保存 → 重开必须 100% 无损恢复全部原始图片、幽灵样式与名称
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(app.wb.names.iter().any(|(n, _, _)| n == "DeadName"));
    assert!(app.wb.cell_images.contains_key("ID_ORPHAN"));
    assert_eq!(app.wb.cell_images["ID_ALPHA"].data.as_ref(), &alpha_big);
    assert_eq!(
        app.wb.sheets[0].explicit_style_of(300, 0),
        Some(ghost_st)
    );
    sheetcore::xlsx::save_atomic(&xlsx_path, &app.wb).expect("save undone xlsx");
    let restored = sheetcore::xlsx::load(&xlsx_path).expect("reload undone");
    assert_eq!(restored.cell_images["ID_ALPHA"].data.as_ref(), &alpha_big);
    assert_eq!(
        restored
            .read_picture_bytes(&restored.sheets[0].pictures[0])
            .expect("restored floating pic"),
        opaque_big
    );

    // 重做再次恢复瘦身状态
    assert!(app.apply_undo(true), "{}", app.status);
    assert!(!app.wb.cell_images.contains_key("ID_ORPHAN"));
    assert!(app.wb.names.iter().all(|(n, _, _)| n != "DeadName"));
    assert_eq!(app.wb.sheets[0].explicit_style_of(300, 0), None);
}

#[test]
fn wb_slimmer_rejects_in_collab_room_with_zero_mutation() {
    let _env = TestEnv::new("wb_slimmer_collab_reject");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let st = app.wb.styles.intern(CellStyle {
        bold: true,
        ..CellStyle::default_dark()
    });
    app.wb.sheet_mut(0).set_style(100, 0, st);
    app.wb.names.push(("DeadName".into(), None, "Sheet1!#REF!".into()));
    app.wb.dirty = false;

    let analysis = analyze_workbook_with_disk(&app.wb);
    let plan = build_apply_plan_sync(&app.wb, &analysis, &SlimOptions::default(), None, None)
        .expect("build plan");

    // 模拟协作房间断线/在线态：必须硬拒绝且零副作用
    app.doc.collab.room_lost = true;
    let before_undo = app.undo.depth();
    let before_gen = app.doc_gen;
    let before_styles_len = app.wb.styles.len();

    let err = app
        .execute_workbook_slim_tx(plan.intent, app.doc_uid, app.workspace.wb_epoch)
        .expect_err("collab must reject slim");
    assert!(matches!(err, TxError::CollabRejected));
    assert_eq!(app.undo.depth(), before_undo);
    assert_eq!(app.doc_gen, before_gen);
    assert_eq!(app.wb.styles.len(), before_styles_len);
    assert!(!app.wb.dirty);
    assert_eq!(app.wb.sheets[0].explicit_style_of(100, 0), Some(st));
    assert_eq!(app.wb.names.len(), 1);
}

#[test]
fn wb_slimmer_skips_protected_sheets_and_creates_pre_slim_backup() {
    let env = TestEnv::new("wb_slimmer_prot_and_backup");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let mut prot = Sheet::new("受保护表");
    let st = app.wb.styles.intern(CellStyle {
        bold: true,
        ..CellStyle::default_dark()
    });
    prot.set_style(200, 0, st);
    prot.protection = Some(SheetProtection::default());
    app.wb.sheets.push(prot);
    app.wb.sheet_mut(0).set_style(200, 0, st);

    let path = env.path("with_protected.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).expect("save workbook");
    app.wb.path = Some(path.clone());

    // 1. 验证瘦身前自动备份（真实 `BackupCenterState` + `BackupWorker`）
    let title = app.tab_title(app.workspace.active_tab);
    let triggered = app.app.backup_center.trigger_pre_slim_backup(
        Some(&ctx),
        app.doc_uid,
        title,
        &app.wb,
        &app.app.prefs,
    );
    assert!(triggered, "pre-slim backup should enqueue");

    let active_doc_id = Some(
        app.app.backup_center.doc_key_and_id(app.doc_uid, app.wb.path.as_deref()).1,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut receipt_opt = None;
    while Instant::now() < deadline {
        let _ = app.app.backup_center.poll_worker(
            Some(&ctx),
            active_doc_id.clone(),
            app.wb.path.clone(),
            &app.app.prefs,
        );
        if let Some(outcome) = app.app.backup_center.take_pre_slim_backup_outcome(app.doc_uid) {
            receipt_opt = Some(outcome.expect("pre-slim backup should succeed"));
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let receipt = receipt_opt.expect("pre-slim backup receipt must arrive");
    assert!(!receipt.receipt.snap_id.is_empty());
    assert!(receipt.receipt.display_name.contains("备份"));

    // 2. 执行瘦身：跳过受保护工作表，仅清理未受保护的 Sheet1
    let analysis = analyze_workbook_with_disk(&app.wb);
    assert_eq!(analysis.protected_sheets, vec!["受保护表".to_owned()]);
    let plan = build_apply_plan_sync(&app.wb, &analysis, &SlimOptions::default(), None, None)
        .expect("plan");
    let summary = app
        .execute_workbook_slim_tx(plan.intent, app.doc_uid, app.workspace.wb_epoch)
        .expect("commit");
    assert_eq!(summary.skipped_protected_sheets, vec!["受保护表".to_owned()]);
    assert_eq!(app.wb.sheets[0].explicit_style_of(200, 0), None);
    assert_eq!(app.wb.sheets[1].explicit_style_of(200, 0), Some(st));

    // 3. 验证瘦身前备份失败时对话框自动中止，不发射 CommitSlim
    let ctx = egui::Context::default();
    let mut dlg = WbSlimmerDialog::new_ready_for_test(app.doc_uid, app.workspace.wb_epoch, analysis);
    dlg.opts.auto_backup = true;
    // 模拟进入 BackingUp 后收到错误回执
    dlg.phase = super::DialogPhase::BackingUp {
        analysis: Box::new(analyze_workbook_with_disk(&app.wb)),
        opts: dlg.opts.clone(),
    };
    dlg.on_pre_slim_backup_outcome(
        Err("磁盘空间不足".into()),
        app.doc_uid,
        app.workspace.wb_epoch,
        None,
        &ctx,
    );
    assert!(!dlg.is_backing_up());
    assert!(matches!(dlg.phase, super::DialogPhase::Failed { .. }));
}

#[test]
fn wb_slimmer_noop_and_cancel_doc_switch_leave_zero_history_or_leaks() {
    let _env = TestEnv::new("wb_slimmer_noop_cancel");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.dirty = false;
    let before_undo = app.undo.depth();
    let before_gen = app.doc_gen;

    // 1. 无变化空意图提交必须完全 no-op（不涨撤销栈、不标 dirty）
    let noop_intent = WorkbookSlimIntent {
        expected_coord_epoch: app.wb.coord_epoch(),
        sheet_patches: Vec::new(),
        next_names: None,
        cell_image_updates: Vec::new(),
        remove_orphan_cell_images: Vec::new(),
        save_compaction: Default::default(),
        skipped_protected_sheets: Vec::new(),
    };
    let summary = app
        .execute_workbook_slim_tx(noop_intent, app.doc_uid, app.workspace.wb_epoch)
        .expect("noop succeeds");
    assert!(summary.is_noop());
    assert_eq!(app.undo.depth(), before_undo);
    assert_eq!(app.doc_gen, before_gen);
    assert!(!app.wb.dirty);

    // 2. 过期 doc_uid / wb_epoch 必须被硬拒绝
    let stale_intent = WorkbookSlimIntent {
        expected_coord_epoch: app.wb.coord_epoch(),
        sheet_patches: Vec::new(),
        next_names: None,
        cell_image_updates: Vec::new(),
        remove_orphan_cell_images: Vec::new(),
        save_compaction: Default::default(),
        skipped_protected_sheets: Vec::new(),
    };
    assert!(app
        .execute_workbook_slim_tx(stale_intent, app.doc_uid.wrapping_add(1), app.workspace.wb_epoch)
        .is_err());

    // 3. 后台取消令牌立即中止 `build_apply_plan_sync`
    let progress = super::worker::SlimJobProgress::new(1);
    progress.request_cancel();
    let analysis = analyze_workbook_with_disk(&app.wb);
    let cancelled =
        build_apply_plan_sync(&app.wb, &analysis, &SlimOptions::default(), Some(&progress), None);
    assert!(cancelled.is_err());
}

#[test]
fn wb_slimmer_dialog_headless_ui_smoke_light_and_high_contrast() {
    let _env = TestEnv::new("wb_slimmer_ui_smoke");
    let ctx_init = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx_init, None);

    // Ribbon 真实入口端到端派发检查（确保入口直达模态对话框且无未处理动作）
    assert!(app.dialogs.data.wb_slimmer_dlg.is_none());
    app.ribbon_action("WorkbookSlimmer", &ctx_init);
    assert!(app.dialogs.data.wb_slimmer_dlg.is_some());
    assert!(app.app.unhandled_action.is_none());
    let _ = ctx_init.run(egui::RawInput::default(), |ctx| {
        app.draw_wb_slimmer_dialog(ctx);
    });
    assert!(app.dialogs.data.wb_slimmer_dlg.is_some());
    app.dialogs.data.wb_slimmer_dlg = None;

    let st = app.wb.styles.intern(CellStyle {
        bold: true,
        ..CellStyle::default_dark()
    });
    app.wb.sheet_mut(0).set_style(120, 0, st);
    app.wb.names.push(("DeadName".into(), None, "Sheet1!#REF!".into()));
    app.wb
        .names
        .push(("TaxFallback".into(), None, "IFERROR(OldSheet!#REF!, 0.06)".into()));
    app.wb.names.push(("UnusedArea".into(), None, "Sheet1!$A$1:$A$5".into()));
    app.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("=INDIRECT(\"A1\")+TaxFallback".into()),
        },
    );

    let analysis = analyze_workbook_with_disk(&app.wb);
    assert_eq!(analysis.broken_names.len(), 1);
    assert_eq!(analysis.broken_names[0].name, "DeadName");
    assert_eq!(analysis.referenced_broken_names.len(), 1);
    assert_eq!(analysis.referenced_broken_names[0].name, "TaxFallback");
    let view = WbSlimmerView {
        doc_uid: app.doc_uid,
        wb_epoch: app.workspace.wb_epoch,
        coord_epoch: app.wb.coord_epoch(),
        title: "财务汇总.xlsx".into(),
        is_collab: false,
        load_incomplete: false,
    };

    for theme in [AppTheme::Light, AppTheme::HighContrast] {
        crate::theme::set_current_theme(theme);
        let ctx = egui::Context::default();
        let mut dlg =
            WbSlimmerDialog::new_ready_for_test(app.doc_uid, app.workspace.wb_epoch, analysis.clone());
        dlg.unref_names_expanded = true;
        dlg.ref_broken_names_expanded = true;
        dlg.ghost_sheets_expanded = true;
        dlg.opts.clean_unreferenced_names = true;

        // Ready 态渲染
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let events = dlg.poll_and_draw(ctx, &view);
            assert!(events.iter().all(|e| !matches!(e, WbSlimmerEvent::Close)));
        });

        // Done 态（含预备份回执）渲染
        dlg.on_commit_succeeded(SlimCompletionReport {
            summary: SlimExecutionSummary {
                ghost_style_cells_removed: 1,
                names_removed: 1,
                styles_compacted_on_save: true,
                images_compressed: 2,
                images_deduplicated: 1,
                media_bytes_before: 1024 * 500,
                media_bytes_after: 1024 * 120,
                ..Default::default()
            },
            before_bytes_ref: 1024 * 800,
            before_is_exact_disk: true,
            images_skipped_not_smaller: 1,
            backup_receipt: Some(PreSlimBackupReceipt {
                snap_id: "snap_001".into(),
                title: "财务汇总".into(),
                created_hhmm: "13:30".into(),
                display_name: "财务汇总 · 13:30 瘦身前备份".into(),
            }),
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let _ = dlg.poll_and_draw(ctx, &view);
        });
    }
    crate::theme::set_current_theme(AppTheme::Light);
}

fn make_textured_exif_jpeg(w: u32, h: u32, orientation: u8) -> Vec<u8> {
    let mut img = image::RgbImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let n = ((x.wrapping_mul(73) ^ y.wrapping_mul(151)) & 0x3F) as u8;
            // Raw top-left quadrant is clearly red-tinted; all others are clearly blue-tinted.
            let px = if x < w / 2 && y < h / 2 {
                image::Rgb([235u8.saturating_sub(n / 2), 20 + n / 3, 20 + n / 3])
            } else {
                image::Rgb([20 + n / 3, 55 + n / 3, 235u8.saturating_sub(n / 2)])
            };
            img.put_pixel(x, y, px);
        }
    }
    let mut jpeg = Vec::new();
    let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95);
    enc.write_image(img.as_raw(), w, h, ExtendedColorType::Rgb8)
        .expect("encode high-quality textured jpeg");
    assert!(jpeg.starts_with(&[0xFF, 0xD8]));

    // Minimal little-endian EXIF APP1 segment with Orientation tag (0x0112).
    let mut app1 = Vec::with_capacity(36);
    app1.extend_from_slice(&[0xFF, 0xE1]);
    app1.extend_from_slice(&(34u16).to_be_bytes());
    app1.extend_from_slice(b"Exif\0\0");
    app1.extend_from_slice(b"II");
    app1.extend_from_slice(&42u16.to_le_bytes());
    app1.extend_from_slice(&8u32.to_le_bytes());
    app1.extend_from_slice(&1u16.to_le_bytes());
    app1.extend_from_slice(&0x0112u16.to_le_bytes());
    app1.extend_from_slice(&3u16.to_le_bytes());
    app1.extend_from_slice(&1u32.to_le_bytes());
    app1.extend_from_slice(&[orientation, 0, 0, 0]);
    app1.extend_from_slice(&0u32.to_le_bytes());

    let mut out = Vec::with_capacity(jpeg.len() + app1.len());
    out.extend_from_slice(&jpeg[..2]);
    out.extend_from_slice(&app1);
    out.extend_from_slice(&jpeg[2..]);
    out
}

#[test]
fn wb_slimmer_compress_applies_exif_orientation_for_floating_and_cell_images() {
    let env = TestEnv::new("wb_slimmer_exif_orientation");

    // Raw 1200x600 landscape JPEG tagged EXIF Orientation=6 (90° CW -> upright 600x1200 portrait).
    let exif_jpg = make_textured_exif_jpeg(1200, 600, 6);
    assert_eq!(crate::image_cache::oriented_dimensions(&exif_jpg), Some((600, 1200)));

    // 1. Direct bitmap compression bakes Orientation=6 into upright 480x960 portrait pixels.
    let (out_bytes, out_ext, nw, nh) =
        compress_single_image_bytes(&exif_jpg, "jpg", 960, 75).expect("exif photo must shrink");
    assert_eq!(out_ext, "jpg");
    assert_eq!((nw, nh), (480, 960), "upright dimensions must be portrait 480x960");
    assert_eq!(
        crate::image_cache::image_orientation(&out_bytes),
        image::metadata::Orientation::NoTransforms
    );
    let dec = image::load_from_memory(&out_bytes).expect("decode slimmed jpeg").to_rgb8();
    assert_eq!(dec.dimensions(), (480, 960));
    // Raw top-left red quadrant rotated 90° CW must land in upright top-right quadrant.
    let top_right = dec.get_pixel(360, 120);
    let top_left = dec.get_pixel(120, 120);
    assert!(
        top_right[0] > 150 && top_right[2] < 100,
        "expected upright top-right pixel red, got {top_right:?}"
    );
    assert!(
        top_left[2] > 150 && top_left[0] < 100,
        "expected upright top-left pixel blue, got {top_left:?}"
    );

    // 2. Cell image carrying `picture_origin` with an EXIF-oriented original also keeps upright pixels.
    let origin = sheetcore::picture_origin::PictureOrigin::of(
        &Sheet::new("Sheet1"),
        &Picture::default(),
        (0, 0),
    );
    let shown_bytes = make_gradient_png(1200, 600, false);
    let wrapped = sheetcore::picture_origin::attach(&shown_bytes, &origin, Some((&exif_jpg, "jpeg")))
        .expect("attach picture origin");
    let (ci_out, _, _, _) = super::worker::compress_cell_image_bytes(
        &wrapped,
        "png",
        960,
        75,
        Some((600, 1200)),
    )
    .expect("wrapped cell image must shrink");
    let kept = sheetcore::picture_origin::read(&ci_out).expect("origin preserved after slim");
    let orig_dec = image::load_from_memory(&kept.bytes).expect("decode kept original").to_rgb8();
    assert_eq!(orig_dec.dimensions(), (480, 960), "kept floating original must remain upright portrait");
    let orig_tr = orig_dec.get_pixel(360, 120);
    let orig_tl = orig_dec.get_pixel(120, 120);
    assert!(orig_tr[0] > 150 && orig_tr[2] < 100, "kept original top-right red: {orig_tr:?}");
    assert!(orig_tl[2] > 150 && orig_tl[0] < 100, "kept original top-left blue: {orig_tl:?}");

    // 3. End-to-end workbook slimming + save + reload preserves upright portrait pixels.
    let xlsx_path = env.path("exif_slim.xlsx");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).pictures.push(Picture {
        rect: (0, 0, 8, 4),
        part: "xl/media/photo1.jpeg".into(),
        data: Some(Arc::new(exif_jpg.clone())),
        ext: "jpeg".into(),
        name: "竖拍照片".into(),
        ..Picture::default()
    });
    app.wb.sheet_mut(0).pictures_dirty = true;
    let analysis = analyze_workbook_with_disk(&app.wb);
    let opts = SlimOptions {
        image_preset: ImageQualityPreset::Screen960,
        jpeg_quality: 75,
        auto_backup: false,
        ..SlimOptions::default()
    };
    let plan = build_apply_plan_sync(&app.wb, &analysis, &opts, None, None).expect("build exif plan");
    let summary = app
        .execute_workbook_slim_tx(plan.intent, app.doc_uid, app.workspace.wb_epoch)
        .expect("commit exif slim");
    assert_eq!(summary.images_compressed, 1);
    sheetcore::xlsx::save_atomic(&xlsx_path, &app.wb).expect("save slimmed exif xlsx");
    let reopened = sheetcore::xlsx::load(&xlsx_path).expect("reload slimmed exif xlsx");
    let saved_bytes = reopened
        .read_picture_bytes(&reopened.sheets[0].pictures[0])
        .expect("read saved photo bytes");
    let saved_img = image::load_from_memory(&saved_bytes).expect("decode saved photo").to_rgb8();
    assert_eq!(saved_img.dimensions(), (480, 960));
    let saved_tr = saved_img.get_pixel(360, 120);
    let saved_tl = saved_img.get_pixel(120, 120);
    assert!(saved_tr[0] > 150 && saved_tr[2] < 100, "reloaded top-right red: {saved_tr:?}");
    assert!(saved_tl[2] > 150 && saved_tl[0] < 100, "reloaded top-left blue: {saved_tl:?}");
}

#[cfg(test)]
#[test]
fn slimmer_handles_escape_before_accepting_the_ready_plan() {
    let _env = crate::test_env::TestEnv::new("qv-slim-close");
    let _display_guard = _env.chinese_controls();

    _env.sc("SC_AUTO_SHARE", "0");
    for mode in ["early", "same_frame", "completed", "post_commit"] {
        let ready = mode != "early";
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut a = crate::SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.wb.names
            .push(("DeadName".into(), None, "Sheet1!#REF!".into()));
        let style = a.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..sheetcore::style::CellStyle::default_dark()
        });
        a.wb.sheets[0].set_style(200, 0, style);
        let analysis = analyze_workbook_with_disk(&a.wb);
        let plan =
            build_apply_plan_sync(&a.wb, &analysis, &SlimOptions::default(), None, None).unwrap();
        let dlg = super::WbSlimmerDialog::new_ready_for_test(
            a.doc_uid,
            a.workspace.wb_epoch,
            analysis.clone(),
        );
        a.dialogs.data.wb_slimmer_dlg = Some(Box::new(dlg));
        let step = |a: &mut crate::SheetApp, escape: bool| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200., 1100.),
                    )),
                    events: if escape {
                        vec![egui::Event::Key {
                            key: egui::Key::Escape,
                            physical_key: None,
                            pressed: true,
                            repeat: false,
                            modifiers: egui::Modifiers::NONE,
                        }]
                    } else {
                        vec![]
                    },
                    ..Default::default()
                },
                |ctx| a.draw_wb_slimmer_dialog(ctx),
            )
        };
        for _ in 0..2 {
            let _ = step(&mut a, false);
        }

        let (tx, handle) = super::worker::staged_slim_job_for_test(a.doc_uid, a.workspace.wb_epoch);
        a.dialogs.data.wb_slimmer_dlg.as_mut().unwrap().phase = super::DialogPhase::Applying {
            analysis: Box::new(analysis),
            handle,
            backup_receipt: None,
        };
        let _ = step(&mut a, false);
        if ready {
            tx.send(Ok(plan)).unwrap();
        }

        let cancelled = matches!(mode, "early" | "same_frame");
        let dirty = a.wb.dirty;
        let history = a.undo.depth();
        let _ = step(&mut a, cancelled);
        if cancelled {
            assert!(a.dialogs.data.wb_slimmer_dlg.is_none());
        }
        if mode == "post_commit" {
            assert!(a.wb.names.is_empty());
            let _ = step(&mut a, true);
            assert!(a.dialogs.data.wb_slimmer_dlg.is_none());
        }

        if cancelled {
            assert_eq!((a.wb.dirty, a.undo.depth()), (dirty, history));
            assert_eq!(a.wb.names.len(), 1);
            assert_eq!(a.wb.names[0].0, "DeadName");
            assert_eq!(a.wb.sheet(0).style_of(200, 0), style);
        } else {
            assert!(a.wb.names.is_empty() && a.wb.dirty);
            assert_eq!(a.undo.depth(), (history.0 + 1, 0));
            let file = _env.path(&format!("slim-{mode}.xlsx"));
            sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
            assert!(
                sheetcore::xlsx::load(&file)
                    .unwrap()
                    .names
                    .iter()
                    .all(|n| n.0 != "DeadName")
            );
            a.do_undo(false);
            assert_eq!(a.wb.names[0].0, "DeadName");
            a.do_undo(true);
            assert!(a.wb.names.is_empty());
        }
    }
}

// This exercises WPS-style DISPIMG assets. It does not create an Excel vm binding.
#[test]
fn undo_215_between_image_snapshot_and_receipt_preserves_the_original_png_on_resave() {
    use crate::audit_history_tests as h;
    use crate::test_env::FixtureSheets;
    use sheetcore::{Workbook, xlsx};
    let env = TestEnv::new("m2-slim-215");
    env.sc("SC_AUTO_SHARE", "0");
    env.sc("SC_SAVE_AS", "<cancel>");
    let original = Arc::new(make_gradient_png(1100, 660, true));
    let check = |b: &Workbook, expected: &[u8], dims: (u32, u32)| {
        assert!(
            b.sheet(0)
                .formula_of(3, 0)
                .is_some_and(|f| f.contains("ID_ALPHA"))
        );
        let img = &b.cell_images["ID_ALPHA"];
        assert_eq!(
            image::load_from_memory(img.data.as_slice())
                .unwrap()
                .dimensions(),
            dims
        );
        assert!(
            img.data.as_slice() == expected,
            "different PNG, {} vs {} bytes",
            img.data.len(),
            expected.len()
        );
    };
    for when in ["before", "after", "pending", "pending_and_edit"] {
        let p = env.path(&format!("image-{when}.xlsx"));
        let mut seed = Workbook::new_blank();
        seed.cell_images.insert(
            "ID_ALPHA".into(),
            CellImage {
                data: original.clone(),
                ext: "png".into(),
                alt: "Alpha".into(),
                width: 1100,
                height: 660,
            },
        );
        seed.cell_image_catalog.insert("ID_ALPHA".into());
        seed.fixture_sheet_mut(0).set(
            3,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=DISPIMG(\"ID_ALPHA\",1)".into()),
            },
        );
        xlsx::save_atomic(&p, &seed).unwrap();
        let mut a = h::open(&p, "Test");
        assert!(a.net.is_none());
        assert_eq!(a.wb.path.as_deref(), Some(p.as_path()));
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.autorecover = false;
        a.doc.collab.auto_share = false;
        check(&a.wb, original.as_slice(), (1100, 660));
        let opts = SlimOptions {
            clean_styles: false,
            clean_ghost_ranges: false,
            clean_broken_names: false,
            dedup_media: false,
            compress_images: true,
            clean_orphan_cell_images: false,
            image_preset: ImageQualityPreset::Screen960,
            auto_backup: false,
            ..Default::default()
        };
        let plan =
            build_apply_plan_sync(&a.wb, &analyze_workbook_with_disk(&a.wb), &opts, None, None)
                .unwrap();
        let (uid, epoch) = (a.doc_uid, a.workspace.wb_epoch);
        let result = a.execute_workbook_slim_tx(plan.intent, uid, epoch).unwrap();
        assert_eq!(result.images_compressed, 1);
        let compressed = a.wb.cell_images["ID_ALPHA"].data.clone();
        assert!(compressed.as_slice() != original.as_slice());
        check(&a.wb, compressed.as_slice(), (960, 576));
        if when == "before" {
            assert!(a.apply_undo(false));
            // Ensure the cancellation control also writes something.
            h::type_in(&mut a, 0, 3, "61");
        }
        a.save(false);
        assert!(a.has_pending_save(), "save worker expected for {when}");
        if when.starts_with("pending") {
            assert!(a.apply_undo(false));
            assert!(a.has_pending_save());
            check(&a.wb, original.as_slice(), (1100, 660));
        }
        h::wait(
            &mut a,
            "first image save",
            |a| a.has_pending_save(),
            |a| a.poll_save(),
        );
        let disk = xlsx::load(&p).unwrap();
        if when == "before" {
            check(&disk, original.as_slice(), (1100, 660));
            assert_eq!(disk.sheet(0).value(0, 3), Value::Number(61.));
            continue;
        }
        check(&disk, compressed.as_slice(), (960, 576));
        if when == "after" {
            assert!(a.apply_undo(false));
        }
        assert!(
            a.wb.dirty && a.wb.cell_images_dirty,
            "{when}: old receipt acknowledged different bytes"
        );
        check(&a.wb, original.as_slice(), (1100, 660));
        if when == "pending_and_edit" {
            h::type_in(&mut a, 0, 3, "62");
        }
        h::save(&mut a);
        assert!(
            !a.wb.dirty && !a.wb.cell_images_dirty,
            "{when}: {}",
            a.status
        );
        let final_book = xlsx::load(&p).unwrap();
        check(&final_book, original.as_slice(), (1100, 660));
        if when == "pending_and_edit" {
            assert_eq!(final_book.sheet(0).value(0, 3), Value::Number(62.));
        }
    }
}

// Full quota cases use isolated local files, real backup jobs and offscreen app frames.
// Pause only at the existing worker seam. Check the published ID before drawing the
// next dialog frame, since planning and commit may both finish in that frame.
#[cfg(test)]
mod m3_quota_ui {
    use super::super::DialogPhase;
    use crate::test_env::FixtureSheets as _;
    use crate::{
        SheetApp,
        backup_center::{retention_policy_from_prefs, storage_root},
        test_env::TestEnv,
    };
    use eframe::egui::{self, Event, Key, Modifiers, Pos2, Rect};
    use sheetcore::{
        Cell, Value, Workbook,
        backup::vault::{BackupTrigger, CaptureFileRequest, DocKey, Vault, VaultError, doc_id_for_path},
        style::CellStyle,
        xlsx,
    };
    use std::{
        fs,
        path::{Path, PathBuf},
        time::{Duration, Instant},
    };

    const SIZE: [f32; 2] = [1910., 1600.];
    const CTRL: Modifiers = Modifiers {
        command: true,
        ctrl: true,
        alt: false,
        shift: false,
        mac_cmd: false,
    };

    fn scope() -> (TestEnv, PathBuf) {
        let env = TestEnv::new("m3-quota-ui");
        env.sc("SC_AUTO_SHARE", "0");
        let root = storage_root().expect("required TestEnv-only backup root");
        assert_eq!(root, env.profile().join("CELLAN").join("backups"));
        assert!(!root.exists());
        assert_eq!(std::env::temp_dir(), env.root());
        assert_eq!(
            PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap()),
            env.profile()
        );
        let canon = fs::canonicalize(env.root()).unwrap();
        assert!(canon.starts_with(fs::canonicalize(crate::test_env::run_root()).unwrap()));
        assert!(fs::canonicalize(env.profile()).unwrap().starts_with(&canon));
        assert!(!sheetcore::office_compat::enabled());
        (env, root)
    }
    fn seed(v: &Vault, env: &TestEnv, n: usize) {
        assert_eq!(v.stats().unwrap().snapshot_count, 0);
        let mut seq = 49121u64;
        let mut added = 0u64;
        let data_path = env.path("filler.bin");
        assert_eq!(data_path.parent(), Some(env.root()));
        if n == 0 {
            return;
        }
        let mut data = vec![0u8; 8 * 1024 * 1024];
        for _ in 0..n {
            for t in data.chunks_exact_mut(8) {
                seq = seq.wrapping_mul(6364136223846793005).wrapping_add(1);
                t.copy_from_slice(&seq.to_le_bytes());
            }
            fs::write(&data_path, &data).unwrap();
            let m = v
                .capture_file(CaptureFileRequest {
                    source_path: data_path.clone(),
                    doc_key: DocKey::Untitled("qh-fill".into()),
                    title: "Synthetic".into(),
                    original_path: None,
                    ext: Some("bin".into()),
                    trigger: BackupTrigger::Manual,
                    note: String::new(),
                    is_unsigned_draft: false,
                    load_incomplete: false,
                    sheet_names: vec![],
                })
                .unwrap()
                .meta()
                .clone();
            added += m.added_bytes;
            v.set_pinned(&m.doc_id, &m.snap_id, true).unwrap();
        }
        let stats = v.stats().unwrap();
        assert_eq!(stats.pinned_count, n);
        assert_eq!(stats.snapshot_count, n);
        println!(
            "M3-765 seed isolated=true pinned={} added={} stored={} count={}",
            stats.pinned_count, added, stats.total_stored_bytes, stats.snapshot_count
        );
    }
    fn styled(w: &Workbook) -> usize {
        (300..360u32)
            .filter(|r| {
                w.sheet(0)
                    .explicit_style_of(*r, 0)
                    .is_some_and(|id| w.styles.get(id).bold)
            })
            .count()
    }
    fn make_workbook(path: &Path) {
        let mut w = Workbook::new_blank();
        let st = w.styles.intern(CellStyle {
            bold: true,
            ..CellStyle::default_dark()
        });
        w.fixture_sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(42.),
                formula: None,
            },
        );
        for r in 300..360 {
            w.fixture_sheet_mut(0).set_style(r, 0, st);
        }
        xlsx::save_atomic(path, &w).unwrap();
        assert_eq!(styled(&xlsx::load(path).unwrap()), 60);
    }

    struct View(egui::FullOutput);
    impl View {
        fn pos(&self, label: &str) -> Option<Pos2> {
            fn walk(shape: &egui::Shape, label: &str) -> Option<Pos2> {
                match shape {
                    egui::Shape::Text(t) if t.galley.text() == label => {
                        Some(t.galley.rect.translate(t.pos.to_vec2()).center())
                    }
                    egui::Shape::Vec(v) => v.iter().rev().find_map(|s| walk(s, label)),
                    _ => None,
                }
            }
            let raw = self
                .0
                .shapes
                .iter()
                .rev()
                .find_map(|s| walk(&s.shape, label).filter(|p| s.clip_rect.contains(*p)));
            raw.or_else(|| {
                self.0
                    .platform_output
                    .accesskit_update
                    .as_ref()?
                    .nodes
                    .iter()
                    .find_map(|(_, n)| {
                        if n.label() != Some(label) {
                            return None;
                        }
                        let b = n.bounds()?;
                        Some(egui::pos2(
                            ((b.x0 + b.x1) / 2.) as f32,
                            ((b.y0 + b.y1) / 2.) as f32,
                        ))
                    })
            })
        }
        fn painted(&self, label: &str) -> bool {
            fn walk(shape: &egui::Shape, label: &str, clip: Rect) -> bool {
                match shape {
                    egui::Shape::Text(t) => {
                        t.galley.text() == label && clip.intersects(t.galley.rect.translate(t.pos.to_vec2()))
                    }
                    egui::Shape::Vec(v) => v.iter().any(|s| walk(s, label, clip)),
                    _ => false,
                }
            }
            self.0.shapes.iter().any(|s| walk(&s.shape, label, s.clip_rect))
        }
    }
    struct FrameApp {
        a: Box<SheetApp>,
        c: egui::Context,
        frame: eframe::Frame,
        n: u64,
    }
    fn key(k: Key, down: bool, m: Modifiers) -> Event {
        Event::Key {
            key: k,
            physical_key: Some(k),
            pressed: down,
            repeat: false,
            modifiers: m,
        }
    }
    impl FrameApp {
        fn new(open: Option<&Path>, cap: u32) -> Self {
            let c = egui::Context::default();
            crate::install_fonts(&c);
            c.enable_accesskit();
            let mut a = SheetApp::new_with_context(&c, None);
            a.app.prefs.name_onboarded = true;
            a.app.my_name = "Synthetic".into();
            a.app.prefs.user_name = "Synthetic".into();
            a.doc.collab.auto_share = false;
            a.app.autosave = false;
            a.app.prefs.autorecover = false;
            a.app.prefs.backup_enabled = true;
            a.app.prefs.backup_on_save = false;
            a.app.prefs.backup_interval_secs = 3600;
            a.app.prefs.backup_max_mb = cap;
            a.workspace.has_open_workbook = true;
            a.workspace.show_start = false;
            if let Some(path) = open {
                a.open_any(path.to_path_buf());
            }
            let mut t = Self {
                a,
                c,
                frame: eframe::Frame::_new_kittest(),
                n: 0,
            };
            t.settle();
            assert_eq!(t.a.wb.path.as_deref(), open);
            t
        }
        fn tick(&mut self, events: Vec<Event>) -> View {
            self.n += 1;
            let mods = events
                .iter()
                .find_map(|e| match e {
                    Event::Key { modifiers, .. } => Some(*modifiers),
                    _ => None,
                })
                .unwrap_or_default();
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SIZE.into())),
                time: Some(1. + self.n as f64 * 0.04),
                events,
                modifiers: mods,
                ..Default::default()
            };
            let out = self.c.run(input, |ctx| {
                eframe::App::update(self.a.as_mut(), ctx, &mut self.frame)
            });
            assert!(
                self.a.net.is_none() && !self.a.app.outputs.is_busy() && self.a.app.bg_printers_rx.is_none()
            );
            View(out)
        }
        fn settle(&mut self) -> View {
            let start = Instant::now();
            let mut n = 0;
            loop {
                let out = self.tick(vec![]);
                if !self.a.tasks.busy
                    && !self.a.has_pending_save()
                    && self.a.tasks.open_rx.is_none()
                    && self.a.tasks.open_aux_rx.is_none()
                    && !self.a.app.backup_center.is_busy()
                    && self.a.doc.calc.bg_recalc_rx.is_none()
                    && !self.a.tasks.recalc_pending()
                {
                    n += 1;
                } else {
                    n = 0;
                }
                if n >= 5 {
                    return out;
                }
                assert!(start.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(4));
            }
        }
        fn click(&mut self, p: Pos2) {
            assert!(Rect::from_min_size(Pos2::ZERO, SIZE.into()).contains(p));
            self.tick(vec![Event::PointerMoved(p)]);
            for pressed in [true, false] {
                self.tick(vec![
                    Event::PointerMoved(p),
                    Event::PointerButton {
                        pos: p,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ]);
            }
        }
        fn button(&mut self, s: &str) {
            let v = self.settle();
            if let Some(p) = v.pos(s) {
                println!("M3-765 button {s:?} pos={p:?}");
                self.click(p);
            } else {
                let words: Vec<_> =
                    v.0.shapes
                        .iter()
                        .filter_map(|k| {
                            if let egui::Shape::Text(x) = &k.shape {
                                let text = x.galley.text();
                                if text.len() >= 6 && text.len() <= 50 && !text.contains('\\') {
                                    Some(text)
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        })
                        .take(110)
                        .collect();
                panic!("missing control {s:?} visible labels {words:?}");
            }
        }
        fn press(&mut self, k: Key, m: Modifiers) {
            self.tick(vec![key(k, true, m)]);
            self.tick(vec![key(k, false, m)]);
        }
        fn save(&mut self, path: &Path) {
            let was_path = self.a.wb.path.as_deref() == Some(path);
            let dirty = self.a.wb.dirty;
            self.tick(vec![key(Key::S, true, CTRL)]);
            let pending = self.a.has_pending_save();
            self.tick(vec![key(Key::S, false, CTRL)]);
            self.settle();
            let bound = self.a.wb.path.as_deref() == Some(path);
            println!(
                "M3-765 Ctrl+S dirty_before={dirty} existing_path={was_path} pending_after_press={pending} bound={bound} dirty_after={} disk_exists={}",
                self.a.wb.dirty,
                path.exists()
            );
            assert!(bound && path.is_file() && !self.a.wb.dirty);
        }
    }

    fn inspect(v: &Vault, env: &TestEnv, id: &str, snap: &str, stage: &str, mb: u32, filler: usize) {
        let stats = v.stats().unwrap();
        let list = v.list_snapshots(id).unwrap();
        let by_id = list.iter().any(|m| m.snap_id == snap);
        let meta_ok = v.get_snapshot_meta(id, snap).is_ok();
        println!(
            "M3-765 {stage} listed={} receipt_in_list={by_id} metadata={meta_ok} total={} pinned={} stored={} pinned_exceeds={}",
            list.len(),
            stats.snapshot_count,
            stats.pinned_count,
            stats.total_stored_bytes,
            stats.pinned_exceeds_quota
        );
        match v.materialize_to_temp(id, snap) {
            Ok(s) => {
                assert!(
                    fs::canonicalize(s.path())
                        .unwrap()
                        .starts_with(fs::canonicalize(env.root()).unwrap())
                );
                let w = xlsx::load(s.path()).unwrap();
                assert!(by_id && meta_ok, "{stage}: not in catalogue");
                assert_eq!(s.meta().snap_id, snap);
                assert_eq!(s.meta().doc_id, id);
                assert_eq!(s.meta().trigger, BackupTrigger::PreRestore);
                assert_eq!(w.sheet(0).value(0, 0), Value::Number(42.));
                assert_eq!(styled(&w), 60, "{stage}: wrong version");
                if stage == "after_save" {
                    env.retain_xlsx(&format!("m3-quota-prior-{mb}-{filler}"), s.path());
                }
                println!(
                    "M3-765 {stage} materialize=ok receipt_id_matches={} trigger={:?} amount={:?} pre_slim_bold={}",
                    s.meta().snap_id == snap,
                    s.meta().trigger,
                    w.sheet(0).value(0, 0),
                    styled(&w)
                );
            }
            Err(VaultError::SnapshotNotFound { .. }) => panic!("{stage}: snapshot already evicted"),
            Err(_) => panic!("unexpected materialization error"),
        }
    }
    fn state(t: &FrameApp, stage: &str) {
        println!(
            "M3-765 {stage} frame={} amount={:?} bold_count={} dirty={} undo_redo={:?}",
            t.n,
            t.a.wb.sheet(0).value(0, 0),
            styled(&t.a.wb),
            t.a.wb.dirty,
            t.a.undo.depth()
        );
    }
    fn trial(mb: u32, filler: usize, late: Option<&str>) {
        let (env, root) = scope();
        let _lang = env.chinese_controls();
        let path = env.path("Budget.xlsx");
        assert_eq!(path.parent(), Some(env.root()));
        println!("M3-765 BEGIN max_MiB={mb} filler_versions={filler}");
        let vault = Vault::open(root.clone()).unwrap();
        assert!(
            fs::canonicalize(&root)
                .unwrap()
                .starts_with(fs::canonicalize(env.root()).unwrap())
        );
        seed(&vault, &env, filler);
        make_workbook(&path);
        let orig = fs::read(&path).unwrap();
        let full = mb == 128 && filler == 17;
        let occupied = vault.stats().unwrap().total_stored_bytes;
        assert_eq!(occupied > mb as u64 * 1024 * 1024, full);
        let mut t = FrameApp::new(Some(&path), mb);
        let policy = retention_policy_from_prefs(&t.a.app.prefs);
        let id =
            t.a.app
                .backup_center
                .doc_key_and_id(t.a.doc_uid, t.a.wb.path.as_deref())
                .1;
        assert_eq!(id, doc_id_for_path(&path));
        assert_eq!(policy.max_total_bytes, u64::from(mb) * 1024 * 1024);
        assert_eq!(storage_root().unwrap(), root);
        assert!(vault.list_snapshots(&id).unwrap().is_empty());
        println!(
            "M3-765 before cap_bytes={} active_snapshots=0 route=WorkbookSlimmer full_update=true",
            policy.max_total_bytes
        );
        state(&t, "before");
        assert_eq!(styled(&t.a.wb), 60);
        t.a.ribbon_action("WorkbookSlimmer", &t.c);
        let until = Instant::now();
        loop {
            t.tick(vec![]);
            let dlg = t.a.dialogs.data.wb_slimmer_dlg.as_ref().unwrap();
            if let DialogPhase::Ready { analysis } = &dlg.phase {
                println!(
                    "M3-765 ready auto_backup={} clean_ghost={} ghost_cells={}",
                    dlg.opts.auto_backup, dlg.opts.clean_ghost_ranges, analysis.total_ghost_style_cells
                );
                assert!(dlg.opts.auto_backup && dlg.opts.clean_ghost_ranges);
                assert_eq!(analysis.total_ghost_style_cells, 60);
                break;
            }
            assert!(until.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(5));
        }
        let before = (t.a.undo.depth(), t.a.doc_gen, t.a.wb.dirty);
        let prev_ack = t.a.app.backup_center.last_captured_fp_for_test(t.a.doc_uid);
        let first = t.settle().pos("一键瘦身").expect("missing optimize button");
        t.a.app.backup_center.set_worker_paused_for_test(Some(&t.c), true);
        t.click(first);
        let seen_backup = t.a.dialogs.data.wb_slimmer_dlg.as_ref().unwrap().is_backing_up();
        assert!(seen_backup && t.a.app.backup_center.is_busy());
        state(&t, "backing_up");
        t.a.app
            .backup_center
            .set_worker_paused_for_test(Some(&t.c), false);
        let until = Instant::now();
        while t.a.app.backup_center.is_busy() {
            let path = t.a.wb.path.clone();
            let app = &mut t.a.app;
            let effects = app
                .backup_center
                .poll_worker(Some(&t.c), Some(id.clone()), path, &app.prefs);
            t.a.apply_backup_host_effects(&t.c, effects);
            assert!(
                until.elapsed() < Duration::from_secs(30),
                "the backup must finish"
            );
            std::thread::sleep(Duration::from_millis(3));
        }
        let snapshots = vault.list_snapshots(&id).unwrap();
        let prior_snap = snapshots.first().map(|m| m.snap_id.clone());
        assert_eq!((t.a.undo.depth(), t.a.doc_gen, t.a.wb.dirty), before);
        assert_eq!(styled(&t.a.wb), 60);
        assert_eq!(fs::read(&path).unwrap(), orig);
        if !full {
            assert_eq!(snapshots.len(), 1);
            inspect(
                &vault,
                &env,
                &id,
                prior_snap.as_deref().unwrap(),
                "before_commit",
                mb,
                filler,
            );
        }
        println!(
            "M3-765 before_commit retained={} original_unchanged=true",
            snapshots.len()
        );
        if let Some(interruption) = late {
            let snap = prior_snap.as_deref().unwrap();
            // Check a late edit independently at the backup-result and plan-result boundaries.
            // The modal is not a way to type through the UI. Simulate application of an
            // already dispatched edit using the real editing transaction.
            if interruption == "plan" {
                let uid = t.a.doc_uid;
                let epoch = t.a.workspace.wb_epoch;
                let permit =
                    t.a.app
                        .backup_center
                        .take_pre_slim_backup_outcome(uid)
                        .unwrap()
                        .unwrap();
                let dlg = t.a.dialogs.data.wb_slimmer_dlg.as_ref().unwrap();
                let DialogPhase::BackingUp { analysis, opts } = &dlg.phase else {
                    panic!("expected pending backup")
                };
                let analysis = analysis.clone();
                let plan = super::build_apply_plan_sync(&t.a.wb, &analysis, opts, None, None).unwrap();
                let (tx, handle) = super::super::worker::staged_slim_job_for_test(uid, epoch);
                t.a.dialogs.data.wb_slimmer_dlg.as_mut().unwrap().phase = DialogPhase::Applying {
                    analysis,
                    handle,
                    backup_receipt: Some(permit),
                };
                tx.send(Ok(plan)).unwrap();
            }
            let coord = t.a.wb.coord_epoch();
            t.a.sel = (0, 1);
            t.a.begin_edit(Some("73".into()));
            assert!(t.a.commit_edit(None));
            assert_ne!(t.a.doc_gen, before.1);
            assert_eq!(
                t.a.wb.coord_epoch(),
                coord,
                "the changed document must still have identical coordinates"
            );
            let edited = (t.a.undo.depth(), t.a.doc_gen, t.a.wb.dirty);
            t.tick(vec![]);
            let dlg = t.a.dialogs.data.wb_slimmer_dlg.as_ref().unwrap();
            assert!(matches!(&dlg.phase,DialogPhase::Failed{message,..} if message.contains("备份")));
            assert_eq!((t.a.undo.depth(), t.a.doc_gen, t.a.wb.dirty), edited);
            assert_eq!(t.a.wb.sheet(0).value(0, 1), Value::Number(73.));
            assert_eq!(styled(&t.a.wb), 60);
            assert_eq!(fs::read(&path).unwrap(), orig);
            vault
                .delete_snapshot(&id, snap)
                .expect("canceled operation must release its receipt");
            return;
        }
        let until = Instant::now();
        let mut seen_apply = false;
        let (snap, display) = loop {
            let dlg = t.a.dialogs.data.wb_slimmer_dlg.as_ref().unwrap();
            match &dlg.phase {
                DialogPhase::Applying {
                    backup_receipt: Some(_),
                    ..
                } if !seen_apply => {
                    seen_apply = true;
                    state(&t, "applying_before_commit");
                }
                DialogPhase::Done { report } => {
                    let receipt = report.backup_receipt.as_ref().expect("app receipt");
                    println!(
                        "M3-765 done summary_removed={} receipt_nonempty={} same_as_precommit={:?} backing_up={} applying={}",
                        report.summary.ghost_style_cells_removed,
                        !receipt.snap_id.is_empty(),
                        prior_snap.as_ref().map(|p| p == &receipt.snap_id),
                        seen_backup,
                        seen_apply
                    );
                    assert!(
                        !full,
                        "the UI claims backup {} despite an exhausted quota",
                        receipt.snap_id
                    );
                    assert_eq!(report.summary.ghost_style_cells_removed, 60);
                    break (receipt.snap_id.clone(), receipt.display_name.clone());
                }
                DialogPhase::Failed { message, .. } => {
                    assert!(full && !message.is_empty(), "unexpected failure: {message}");
                    assert!(
                        seen_backup && !seen_apply,
                        "must stop before applying an unprotected edit"
                    );
                    assert_eq!((t.a.undo.depth(), t.a.doc_gen, t.a.wb.dirty), before);
                    assert_eq!(t.a.wb.sheet(0).value(0, 0), Value::Number(42.));
                    assert_eq!(styled(&t.a.wb), 60);
                    assert_eq!(orig, fs::read(&path).unwrap());
                    assert_eq!(vault.stats().unwrap().pinned_count, filler);
                    assert!(message.contains("备份") || message.contains("快照"));
                    assert!(
                        message.contains("配额"),
                        "must give an actionable reason: {message}"
                    );
                    assert_eq!(
                        t.a.app.backup_center.last_captured_fp_for_test(t.a.doc_uid),
                        prev_ack
                    );
                    assert!(
                        prior_snap.is_none(),
                        "the quota should have reclaimed the unpinned candidate"
                    );
                    println!("M3-765 denied_before_edit=true amount=42 styles=60 same_history=true");
                    return;
                }
                _ => {}
            }
            assert!(until.elapsed() < Duration::from_secs(18));
            std::thread::sleep(Duration::from_millis(4));
            t.tick(vec![]);
        };
        assert_eq!(prior_snap.as_deref(), Some(snap.as_str()));
        assert_eq!(vault.stats().unwrap().pinned_count, filler);
        let v = t.settle();
        let heading = v.painted("工作簿瘦身已完成");
        let success = v.painted(&format!("已自动创建瘦身前备份：{display}"));
        println!(
            "M3-765 result heading_visible={heading} saved_claim_visible={success} center_button_visible={} action_status={} displayed_id_matches={}",
            v.pos("打开备份中心").is_some(),
            t.a.status.contains("工作簿瘦身完成"),
            display.contains(&snap)
        );
        assert!(heading && success && display.contains(&snap));
        state(&t, "after_commit");
        assert!(t.a.wb.dirty);
        assert_eq!(t.a.undo.depth(), (before.0.0 + 1, 0));
        assert_eq!(styled(&t.a.wb), 0);
        assert_eq!(orig, fs::read(&path).unwrap());
        println!("M3-765 before_user_save original_unchanged=true");
        inspect(&vault, &env, &id, &snap, "after_commit", mb, filler);
        t.button("完成");
        t.settle();
        assert!(t.a.dialogs.data.wb_slimmer_dlg.is_none());
        t.press(Key::Z, CTRL);
        t.settle();
        state(&t, "Ctrl+Z");
        assert_eq!(styled(&t.a.wb), 60);
        assert_eq!(t.a.undo.depth(), (before.0.0, 1));
        t.press(Key::Y, CTRL);
        t.settle();
        state(&t, "Ctrl+Y");
        assert_eq!(styled(&t.a.wb), 0);
        assert_eq!(t.a.undo.depth(), (before.0.0 + 1, 0));
        assert_eq!(t.a.wb.path.as_deref(), Some(path.as_path()));
        t.save(&path);
        let disk = xlsx::load(&path).unwrap();
        println!(
            "M3-765 saved_disk amount={:?} bold_count={} changed_from_original={}",
            disk.sheet(0).value(0, 0),
            styled(&disk),
            orig != fs::read(&path).unwrap()
        );
        assert_eq!(disk.sheet(0).value(0, 0), Value::Number(42.));
        assert_eq!(styled(&disk), 0);
        assert_ne!(orig, fs::read(&path).unwrap());
        env.retain_xlsx(&format!("m3-quota-saved-{mb}-{filler}"), &path);
        inspect(&vault, &env, &id, &snap, "after_save", mb, filler);
        println!("M3-765 END max_MiB={mb} filler_versions={filler}");
    }
    #[test]
    fn quota_765_full128() {
        trial(128, 17, None);
    }
    #[test]
    fn quota_765_free256() {
        trial(256, 17, None);
    }
    #[test]
    fn quota_765_free128() {
        trial(128, 0, None);
    }

    #[test]
    fn pre_slim_765_late_edit_blocks_the_backup_and_the_prepared_plan() {
        for stage in ["receipt", "plan"] {
            trial(128, 0, Some(stage));
        }
    }
}

#[cfg(test)]
mod m5p2a_r;

#[cfg(test)]
mod m5p2b_history;
