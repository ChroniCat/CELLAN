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
    assert!(!receipt.snap_id.is_empty());
    assert!(receipt.display_name.contains("备份"));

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
