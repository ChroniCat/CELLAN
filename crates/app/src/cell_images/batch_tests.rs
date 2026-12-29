//! End-to-end M6 / M7–M10 tests for Batch Cell Image Companion Tools (isolated via `TestEnv`).

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use eframe::egui;
use sheetcore::cell_images::CellImage;
use sheetcore::image_batch::{
    AnchorPolicy, BatchInsertMode, ConflictPolicy, ConvertDirection, ConvertOptions,
    EmbeddedConvertScope, ExportFormat, ExportOptions, ExportScope, ExportSourceFilter,
    FloatingConvertScope, MatchInsertOptions, MatchMode, allocate_cell_image_id,
    plan_embedded_to_floating, plan_floating_to_embedded, plan_image_export,
};
use sheetcore::model::{Cell, Sheet, Value};
use sheetcore::pic::Picture;
use sheetcore::protection::SheetProtection;

use super::batch_ui::{BatchImageTab, BatchImageToolsDialog, BatchImageView};
use super::worker::{
    SheetCommitStamp, WorkerControl, atomic_write_bytes, spawn_convert_prepare_job, spawn_export_run_job, spawn_match_decode_job,
    spawn_match_preview_job,
};
use crate::SheetApp;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;

fn make_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
    let mut cur = std::io::Cursor::new(Vec::new());
    img.write_to(&mut cur, image::ImageFormat::Png).unwrap();
    cur.into_inner()
}

fn make_jpg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
    let mut cur = std::io::Cursor::new(Vec::new());
    img.write_to(&mut cur, image::ImageFormat::Jpeg).unwrap();
    cur.into_inner()
}

fn write_test_file(dir: &Path, rel: &str, bytes: &[u8]) {
    let path = dir.join(rel);
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    std::fs::write(path, bytes).unwrap();
}

fn text_cell(s: &str) -> Cell {
    Cell {
        value: Value::text(s),
        formula: None,
    }
}

#[test]
fn batch_match_insert_embedded_with_row_height_downscale_undo_redo_and_xlsx_roundtrip() {
    let env = TestEnv::new("img-batch-match-embed");
    let img_dir = env.path("photos");
    write_test_file(&img_dir, "001.png", &make_png(40, 20, [20, 120, 220, 255]));
    write_test_file(&img_dir, "sub/002.jpg", &make_jpg(24, 12, [220, 80, 40]));
    write_test_file(&img_dir, "DUP.png", &make_png(10, 10, [10, 10, 10, 255]));
    write_test_file(&img_dir, "sub/dup.jpg", &make_jpg(10, 10, [20, 20, 20]));

    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text_cell("商品编号"));
        sh.set(0, 1, text_cell("商品图片"));
        sh.set(1, 0, text_cell(" 001 "));
        sh.set(2, 0, text_cell("002"));
        sh.set(3, 0, text_cell("1")); // must NOT match 001
        sh.set(4, 0, text_cell("DUP")); // ambiguous: DUP.png + dup.jpg
        sh.set(5, 0, text_cell("合计")); // total row skipped
    }

    let opts = MatchInsertOptions {
        folder: img_dir.clone(),
        recursive: true,
        key_col: 0,
        target_col: 1,
        header_row: Some(0),
        skip_header: true,
        skip_hidden: true,
        skip_totals: true,
        overwrite: false,
        match_mode: MatchMode::ExactStem,
        case_insensitive: true,
        insert_mode: BatchInsertMode::Embedded,
        auto_fit_row_height: true,
        target_row_height_px: 88.0,
        max_dim_px: Some(20),
    };

    let plan = spawn_match_preview_job(&app.wb, false, 0, opts.clone())
        .wait()
        .unwrap();
    assert_eq!(plan.matched_count, 2);
    assert_eq!(plan.missing_count, 1);
    assert_eq!(plan.ambiguous_count, 1);
    assert_eq!(plan.skipped_totals, 1);

    let stamp = SheetCommitStamp::capture(app.doc_uid, app.workspace.wb_epoch, &app.wb, 0).unwrap();
    let prepared = spawn_match_decode_job(&app.wb, stamp, &plan, opts, false)
        .wait()
        .unwrap();
    assert_eq!(prepared.inserted_count, 2);
    // Verify max_dim_px=20 downscaled the 40x20 image to 20x10!
    assert!(prepared
        .intent
        .added_cell_images
        .values()
        .all(|a| a.width <= 20 && a.height <= 20));

    let msg = app.commit_prepared_match_images(prepared).unwrap();
    assert!(msg.contains("2"));
    assert_eq!(app.undo.depth(), (1, 0));
    assert_eq!(app.wb.cell_images.len(), 2);
    assert!(app.wb.sheet(0).formula_of(1, 1).unwrap().contains("DISPIMG"));
    assert!(app.wb.sheet(0).formula_of(2, 1).unwrap().contains("DISPIMG"));
    assert!(app.wb.sheet(0).get(3, 1).is_none());
    assert!(app.wb.sheet(0).get(4, 1).is_none());
    assert!((app.wb.sheet(0).rows.size(1) - 88.0).abs() < 0.01);
    assert!((app.wb.sheet(0).rows.size(2) - 88.0).abs() < 0.01);

    // Save & reopen roundtrip
    let xlsx_path = env.path("batch_matched.xlsx");
    sheetcore::xlsx::save_atomic(&xlsx_path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&xlsx_path).unwrap();
    assert_eq!(reopened.cell_images.len(), 2);
    assert!(reopened.sheet(0).formula_of(1, 1).unwrap().contains("DISPIMG"));
    assert!((reopened.sheet(0).rows.size(1) - 88.0).abs() < 0.5);

    // Single-step Undo reverts BOTH DISPIMG formulas, cell_images gallery, AND row heights!
    app.wb.path = Some(xlsx_path.clone());
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.undo.depth(), (0, 1));
    assert!(app.wb.sheet(0).get(1, 1).is_none());
    assert!(app.wb.sheet(0).get(2, 1).is_none());
    assert!(app.wb.cell_images.is_empty());
    assert!((app.wb.sheet(0).rows.size(1) - app.wb.sheet(0).rows.default_size()).abs() < 0.01);

    // Single-step Redo restores everything!
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.cell_images.len(), 2);
    assert!(app.wb.sheet(0).formula_of(1, 1).unwrap().contains("DISPIMG"));
    assert!((app.wb.sheet(0).rows.size(1) - 88.0).abs() < 0.01);
}

#[test]
fn batch_match_rejects_stale_revision_and_protected_sheet_with_zero_mutation() {
    let env = TestEnv::new("img-batch-match-guards");
    let img_dir = env.path("photos");
    write_test_file(&img_dir, "A100.png", &make_png(8, 8, [50, 100, 150, 255]));

    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheet_mut(0).set(0, 0, text_cell("Code"));
    app.wb.sheet_mut(0).set(1, 0, text_cell("A100"));

    let opts = MatchInsertOptions {
        folder: img_dir,
        key_col: 0,
        target_col: 1,
        header_row: Some(0),
        skip_header: true,
        auto_fit_row_height: false,
        ..Default::default()
    };
    let plan = spawn_match_preview_job(&app.wb, false, 0, opts.clone())
        .wait()
        .unwrap();
    let stamp = SheetCommitStamp::capture(app.doc_uid, app.workspace.wb_epoch, &app.wb, 0).unwrap();
    let prepared = spawn_match_decode_job(&app.wb, stamp, &plan, opts.clone(), false)
        .wait()
        .unwrap();

    // Mutate sheet while background decode was in-flight -> stale commit must be rejected!
    app.wb.sheet_mut(0).set(1, 0, text_cell("CHANGED"));
    let before_state = (app.doc_gen, app.undo.depth(), app.wb.cell_images.len());
    assert!(app.commit_prepared_match_images(prepared).is_err());
    assert_eq!(
        (app.doc_gen, app.undo.depth(), app.wb.cell_images.len()),
        before_state
    );

    // Protected sheet without EditObjects -> rejected with zero mutation!
    app.wb.sheet_mut(0).set(1, 0, text_cell("A100"));
    let plan2 = spawn_match_preview_job(&app.wb, false, 0, opts.clone())
        .wait()
        .unwrap();
    let stamp2 =
        SheetCommitStamp::capture(app.doc_uid, app.workspace.wb_epoch, &app.wb, 0).unwrap();
    let prepared2 = spawn_match_decode_job(&app.wb, stamp2, &plan2, opts, false)
        .wait()
        .unwrap();
    let mut prot = SheetProtection::new_with_password("");
    prot.sheet = true;
    prot.perms.edit_objects = false;
    app.wb.sheet_mut(0).protection = Some(prot);
    let before_prot = (app.doc_gen, app.undo.depth(), app.wb.cell_images.len());
    assert!(app.commit_prepared_match_images(prepared2).is_err());
    assert_eq!(
        (app.doc_gen, app.undo.depth(), app.wb.cell_images.len()),
        before_prot
    );

    // Non-active target sheet FormatRows protection rejects even when active sheet is unprotected.
    app.wb.sheet_mut(0).protection = None;
    app.wb.sheets.push(Sheet::new("ProtectedTarget"));
    app.wb.sheet_mut(1).set(0, 0, text_cell("Code"));
    app.wb.sheet_mut(1).set(1, 0, text_cell("A100"));
    let opts_row_h = MatchInsertOptions {
        folder: env.path("photos"),
        key_col: 0,
        target_col: 1,
        header_row: Some(0),
        skip_header: true,
        auto_fit_row_height: true,
        target_row_height_px: 72.0,
        ..Default::default()
    };
    let plan3 = spawn_match_preview_job(&app.wb, false, 1, opts_row_h.clone())
        .wait()
        .unwrap();
    let stamp3 =
        SheetCommitStamp::capture(app.doc_uid, app.workspace.wb_epoch, &app.wb, 1).unwrap();
    let prepared3 = spawn_match_decode_job(&app.wb, stamp3, &plan3, opts_row_h, false)
        .wait()
        .unwrap();
    let mut row_prot = SheetProtection::new_with_password("");
    row_prot.sheet = true;
    row_prot.perms.edit_objects = true;
    row_prot.perms.format_rows = false;
    app.wb.sheet_mut(1).protection = Some(row_prot);
    app.sheet_idx = 0; // Active sheet is unprotected; target sheet 1 blocks FormatRows.
    let before_non_active = (app.doc_gen, app.undo.depth(), app.wb.cell_images.len());
    assert!(app.commit_prepared_match_images(prepared3).is_err());
    assert_eq!(
        (app.doc_gen, app.undo.depth(), app.wb.cell_images.len()),
        before_non_active
    );
    assert!(app.wb.sheet(1).get(1, 1).is_none());

    // True no-op through execute_image_batch_tx leaves wb.dirty, doc_gen, and undo/redo intact.
    let asset = CellImage {
        data: Arc::new(make_png(8, 8, [50, 100, 150, 255])),
        ext: "png".into(),
        alt: "A100".into(),
        width: 8,
        height: 8,
    };
    let id = allocate_cell_image_id(&app.wb, &asset);
    let formula = format!("_xlfn.DISPIMG(\"{id}\",1)");
    let mk_intent = |row: u32| sheetcore::image_batch::ImageBatchIntent {
        sheet: 0,
        label: "批量插图".into(),
        cell_writes: vec![sheetcore::tx::CellWrite::cell(
            row,
            1,
            Cell {
                value: Value::text("A100"),
                formula: Some(formula.clone().into()),
            },
        )],
        added_cell_images: [(id.clone(), asset.clone())].into_iter().collect(),
        retire_cell_image_ids: Vec::new(),
        pictures_after: None,
        hydrated_before_pictures: None,
        row_heights: Vec::new(),
    };
    assert_ne!(
        app.execute_image_batch_tx(mk_intent(1), (0, 1, 1))
            .unwrap()
            .entry_id,
        0
    );
    assert_ne!(
        app.execute_image_batch_tx(mk_intent(2), (0, 2, 1))
            .unwrap()
            .entry_id,
        0
    );
    assert!(app.apply_undo(false)); // Now undo depth is (1, 1) with an active redo branch!
    app.wb.dirty = false;
    let before_noop = (
        app.wb.dirty,
        app.doc_gen,
        app.undo.depth(),
        app.wb.cell_images.len(),
    );
    let mut noop_intent = mk_intent(1);
    noop_intent.retire_cell_image_ids = vec![id.clone()];
    let noop_outcome = app.execute_image_batch_tx(noop_intent, (0, 1, 1)).unwrap();
    assert_eq!(noop_outcome.entry_id, 0);
    assert_eq!(
        (
            app.wb.dirty,
            app.doc_gen,
            app.undo.depth(),
            app.wb.cell_images.len(),
        ),
        before_noop
    );
    assert_eq!(app.undo.depth(), (1, 1));
}

#[test]
fn floating_to_embedded_and_back_atomic_undo_redo_and_lazy_xlsx_roundtrip() {
    let env = TestEnv::new("img-batch-convert-roundtrip");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    let png1 = make_png(16, 12, [200, 30, 40, 255]);
    let png2 = make_png(12, 16, [30, 180, 70, 255]);
    {
        let sh = app.wb.sheet_mut(0);
        sh.pictures.push(Picture {
            rect: (1, 1, 3, 2),
            part: sheetcore::pic_write::memory_part(&png1, "png"),
            data: Some(Arc::new(png1.clone())),
            ext: "png".into(),
            name: "图一".into(),
            ..Default::default()
        });
        sh.pictures.push(Picture {
            rect: (4, 1, 6, 2),
            part: sheetcore::pic_write::memory_part(&png2, "png"),
            data: Some(Arc::new(png2.clone())),
            ext: "png".into(),
            name: "图二".into(),
            ..Default::default()
        });
        sh.pictures_dirty = true;
    }

    // Save & reload so floating pictures become lazy disk-backed (`pic.data == None`)!
    let path = env.path("lazy_convert.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    assert!(app.wb.sheet(0).pictures.iter().all(|p| p.data.is_none()));

    // 1. Batch Floating -> Embedded (TopLeft, entire sheet)
    let opts_f2e = ConvertOptions {
        direction: ConvertDirection::FloatingToEmbedded,
        floating_scope: FloatingConvertScope::EntireSheet,
        anchor_policy: AnchorPolicy::TopLeft,
        conflict_policy: ConflictPolicy::SkipNonEmpty,
        ..Default::default()
    };
    let plan = plan_floating_to_embedded(&app.wb, 0, &[], &[], &opts_f2e);
    assert_eq!(plan.ready_count, 2);
    let stamp = SheetCommitStamp::capture(app.doc_uid, app.workspace.wb_epoch, &app.wb, 0).unwrap();
    let prepared = spawn_convert_prepare_job(&app.wb, stamp, &plan, opts_f2e, false)
        .wait()
        .unwrap();
    app.commit_prepared_convert_images(prepared).unwrap();

    assert!(app.wb.sheet(0).pictures.is_empty());
    assert_eq!(app.wb.cell_images.len(), 2);
    assert!(app.wb.sheet(0).formula_of(1, 1).unwrap().contains("DISPIMG"));
    assert!(app.wb.sheet(0).formula_of(4, 1).unwrap().contains("DISPIMG"));

    // Save after Convert -> Undo -> Save again! Must restore lazy pictures WITHOUT missing media error!
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.wb.sheet(0).pictures.len(), 2);
    assert!(app.wb.cell_images.is_empty());
    assert!(app.wb.sheet(0).get(1, 1).is_none());
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened_after_undo = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened_after_undo.sheet(0).pictures.len(), 2);
    assert!(reopened_after_undo.cell_images.is_empty());

    // Redo back to embedded
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.cell_images.len(), 2);
    assert!(app.wb.sheet(0).pictures.is_empty());

    // 2. Batch Embedded -> Floating (clear source cell + retire orphaned cell_images)
    let opts_e2f = ConvertOptions {
        direction: ConvertDirection::EmbeddedToFloating,
        embedded_scope: EmbeddedConvertScope::EntireSheet,
        clear_source_cell: true,
        fit_to_cell_bounds: true,
        ..Default::default()
    };
    let plan2 = plan_embedded_to_floating(&app.wb, 0, &[], &opts_e2f);
    assert_eq!(plan2.ready_count, 2);
    let stamp2 =
        SheetCommitStamp::capture(app.doc_uid, app.workspace.wb_epoch, &app.wb, 0).unwrap();
    let prepared2 = spawn_convert_prepare_job(&app.wb, stamp2, &plan2, opts_e2f, false)
        .wait()
        .unwrap();
    app.commit_prepared_convert_images(prepared2).unwrap();

    assert_eq!(app.wb.sheet(0).pictures.len(), 2);
    assert!(app.wb.sheet(0).get(1, 1).is_none());
    assert!(app.wb.sheet(0).get(4, 1).is_none());
    assert!(app.wb.cell_images.is_empty());
    assert_eq!(app.wb.retired_cell_images.len(), 2);

    // Save & reopen -> 2 floating pictures, 0 embedded images!
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened2 = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened2.sheet(0).pictures.len(), 2);
    assert!(reopened2.cell_images.is_empty());

    // Single-step Undo restores DISPIMG cells & wb.cell_images & removes floating pics!
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(app.wb.sheet(0).pictures.is_empty());
    assert_eq!(app.wb.cell_images.len(), 2);
    assert!(app.wb.sheet(0).formula_of(1, 1).unwrap().contains("DISPIMG"));
    assert!(app.wb.retired_cell_images.is_empty());
}

#[test]
fn batch_export_names_via_display_cell_converts_jpg_dedups_and_atomic_cancel_leaves_no_tmp() {
    let env = TestEnv::new("img-batch-export");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    let png_alpha = make_png(12, 12, [20, 140, 220, 128]);
    let asset = CellImage {
        data: Arc::new(png_alpha.clone()),
        ext: "png".into(),
        alt: "alpha.png".into(),
        width: 12,
        height: 12,
    };
    let id = allocate_cell_image_id(&app.wb, &asset);
    app.wb.cell_images.insert(id.clone(), asset);

    let mut fmt_style = app.wb.styles.get(0).clone();
    fmt_style.format = "0000".into();
    let padded_sid = app.wb.styles.intern(fmt_style);

    {
        let sh = app.wb.sheet_mut(0);
        sh.name = "产品".into();
        // Formatted numeric code 7 -> displays as "0007" via display_cell!
        sh.set(1, 0, Cell { value: Value::Number(7.0), formula: None });
        sh.set_style(1, 0, padded_sid);
        sh.set(1, 1, text_cell("A/B:C")); // invalid Windows chars -> A_B_C
        sh.set(
            1,
            2,
            Cell {
                value: Value::text("alpha.png"),
                formula: Some(format!("_xlfn.DISPIMG(\"{id}\",1)").into()),
            },
        );
        // Duplicate naming on row 2 -> must auto-dedup to 0007_A_B_C_1.jpg
        sh.set(2, 0, Cell { value: Value::Number(7.0), formula: None });
        sh.set_style(2, 0, padded_sid);
        sh.set(2, 1, text_cell("A/B:C"));
        sh.pictures.push(Picture {
            rect: (2, 2, 3, 3),
            part: sheetcore::pic_write::memory_part(&png_alpha, "png"),
            data: Some(Arc::new(png_alpha.clone())),
            ext: "png".into(),
            name: "浮图".into(),
            ..Default::default()
        });
        // Row 3 has blank naming columns -> fallback 产品_C4.jpg
        sh.set(
            3,
            2,
            Cell {
                value: Value::text("alpha.png"),
                formula: Some(format!("_xlfn.DISPIMG(\"{id}\",1)").into()),
            },
        );
    }

    let out_dir = env.path("exported_imgs");
    let opts = ExportOptions {
        scope: ExportScope::CurrentSheet,
        source_filter: ExportSourceFilter::Both,
        naming_cols: vec![0, 1],
        separator: "_".into(),
        floating_anchor: AnchorPolicy::TopLeft,
        format: ExportFormat::Jpeg,
        jpeg_quality: 85,
        output_dir: out_dir.clone(),
        avoid_existing_overwrite: true,
    };

    let plan = plan_image_export(&app.wb, 0, &[], &HashSet::new(), &opts);
    assert_eq!(plan.items.len(), 3);
    assert_eq!(plan.items[0].file_name, "0007_A_B_C.jpg");
    assert_eq!(plan.items[1].file_name, "产品_C4.jpg");
    assert_eq!(plan.items[2].file_name, "0007_A_B_C_1.jpg");

    let report = spawn_export_run_job(&app.wb, plan.clone(), opts.clone())
        .wait()
        .unwrap();
    assert!(!report.cancelled);
    assert_eq!(report.exported_count, 3);
    assert!(report.failed_items.is_empty());

    for name in ["0007_A_B_C.jpg", "0007_A_B_C_1.jpg", "产品_C4.jpg"] {
        let p = out_dir.join(name);
        let bytes = std::fs::read(&p).unwrap();
        // Valid JPEG SOI header
        assert_eq!(&bytes[..2], &[0xFF, 0xD8], "{name} must be valid JPEG");
    }

    // Immediate cancel leaves zero .tmp files
    let cancel_dir = env.path("exported_cancelled");
    let cancel_opts = ExportOptions {
        output_dir: cancel_dir.clone(),
        ..opts
    };
    let job = spawn_export_run_job(&app.wb, plan, cancel_opts);
    job.cancel();
    let _ = job.wait();
    if cancel_dir.exists() {
        for entry in std::fs::read_dir(&cancel_dir).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".tmp"), "orphan temp file left behind: {name}");
        }
    }
}

#[test]
fn collab_embedded_batch_syncs_and_multi_convert_rejects_cleanly() {
    let env = TestEnv::new("img-batch-collab");
    let img_dir = env.path("photos");
    write_test_file(&img_dir, "K01.png", &make_png(10, 10, [10, 200, 100, 255]));
    write_test_file(&img_dir, "K02.png", &make_png(10, 10, [100, 10, 200, 255]));

    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheets[0].set(0, 0, text_cell("Key"));
        wb.sheets[0].set(1, 0, text_cell("K01"));
        wb.sheets[0].set(2, 0, text_cell("K02"));
    });

    // 1. Embedded batch match insert in collab (auto_fit_row_height = false) syncs cleanly to guest!
    let opts = MatchInsertOptions {
        folder: img_dir,
        key_col: 0,
        target_col: 1,
        header_row: Some(0),
        skip_header: true,
        auto_fit_row_height: false,
        ..Default::default()
    };
    let plan = spawn_match_preview_job(&host.wb, false, 0, opts.clone())
        .wait()
        .unwrap();
    let stamp =
        SheetCommitStamp::capture(host.doc_uid, host.workspace.wb_epoch, &host.wb, 0).unwrap();
    let prepared = spawn_match_decode_job(&host.wb, stamp, &plan, opts, true)
        .wait()
        .unwrap();
    host.commit_prepared_match_images(prepared).unwrap();

    until(&mut host, &mut guest, |h, g| {
        h.wb.cell_images.len() == 2 && h.wb.cell_images == g.wb.cell_images
    });
    assert!(guest.wb.sheet(0).formula_of(1, 1).unwrap().contains("DISPIMG"));
    assert!(guest.wb.sheet(0).formula_of(2, 1).unwrap().contains("DISPIMG"));

    // 2. Embedded -> Floating with clear_source_cell=true empties all cells in one undoable step.
    let opts_e2f_clear = ConvertOptions {
        direction: ConvertDirection::EmbeddedToFloating,
        embedded_scope: EmbeddedConvertScope::EntireSheet,
        clear_source_cell: true,
        ..Default::default()
    };
    let plan_clear = plan_embedded_to_floating(&host.wb, 0, &[], &opts_e2f_clear);
    let stamp_clear =
        SheetCommitStamp::capture(host.doc_uid, host.workspace.wb_epoch, &host.wb, 0).unwrap();
    let prep_clear = spawn_convert_prepare_job(&host.wb, stamp_clear, &plan_clear, opts_e2f_clear, true)
        .wait()
        .unwrap();
    let gallery = host.wb.cell_images.clone();
    host.commit_prepared_convert_images(prep_clear).unwrap();
    until(&mut host, &mut guest, |h, g| {
        [h, g].iter().all(|a| {
            let sh = a.wb.sheet(0);
            sh.pictures.len() == 2
                && sh.formula_of(1, 1).is_none()
                && sh.formula_of(2, 1).is_none()
                && a.wb.cell_images.is_empty()
        })
    });
    assert!(host.apply_undo(false), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        [h, g].iter().all(|a| {
            let sh = a.wb.sheet(0);
            sh.pictures.is_empty()
                && sh.formula_of(1, 1).is_some()
                && sh.formula_of(2, 1).is_some()
                && a.wb.cell_images == gallery
        })
    });

    // 3. Embedded -> Floating with keep_source (clear_source_cell=false) syncs via Gen 5 CanvasObjectsPatch!
    let opts_e2f_keep = ConvertOptions {
        direction: ConvertDirection::EmbeddedToFloating,
        embedded_scope: EmbeddedConvertScope::EntireSheet,
        clear_source_cell: false,
        ..Default::default()
    };
    let plan_keep = plan_embedded_to_floating(&host.wb, 0, &[], &opts_e2f_keep);
    let stamp_keep =
        SheetCommitStamp::capture(host.doc_uid, host.workspace.wb_epoch, &host.wb, 0).unwrap();
    let prep_keep = spawn_convert_prepare_job(&host.wb, stamp_keep, &plan_keep, opts_e2f_keep, true)
        .wait()
        .unwrap();
    host.commit_prepared_convert_images(prep_keep).unwrap();
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).pictures.len() == 2 && g.wb.sheet(0).pictures.len() == 2
    });
}

#[test]
fn batch_image_dialog_headless_ui_smoke_and_doc_switch_closes_cleanly() {
    let _env = TestEnv::new("img-batch-ui-smoke");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.wb.sheets.push(Sheet::new("Sheet2"));
    app.wb.sheet_mut(0).set(0, 0, text_cell("编号"));
    app.wb.sheet_mut(0).set(1, 0, text_cell("001"));

    for (action, expected_tab) in [
        ("BatchInsertCellImages", BatchImageTab::MatchInsert),
        ("ConvertSheetImages", BatchImageTab::Convert),
        ("ExportSheetImages", BatchImageTab::Export),
    ] {
        app.ribbon_action(action, &ctx);
        assert!(
            app.app.unhandled_action.is_none(),
            "ribbon action {action} was unhandled"
        );
        let dlg = app
            .dialogs
            .data
            .batch_image_tools
            .as_ref()
            .expect("ribbon action must open batch image tools dialog");
        assert_eq!(dlg.tab, expected_tab as u8);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.draw_batch_image_tools_dialog(ctx);
        });
    }

    // Switching document closes dialog (and drops any active background job).
    let sel_rects = app.sel_rects();
    let view = BatchImageView {
        doc_uid: app.doc_uid,
        wb_epoch: app.workspace.wb_epoch,
        book: &app.wb,
        sheet: 0,
        active: (0, 0),
        sel_rects: &sel_rects,
        selected_pics: &[],
        finish_pending_calc: false,
        in_collab: false,
        can_float_cells: true,
        room_lost: false,
    };
    let dlg = BatchImageToolsDialog::new(BatchImageTab::MatchInsert, &view);
    assert_eq!(dlg.doc_uid, app.doc_uid);
    app.dialogs.close_doc_bound_on_switch(false);
    assert!(app.dialogs.data.batch_image_tools.is_none());
}

#[test]
fn convert_plan_follows_pictures_moved_by_someone_else() {
    let _env = TestEnv::new("img-convert-moved");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let png = make_png(10, 10, [200, 40, 40, 255]);
    app.wb.sheet_mut(0).pictures.push(Picture {
        rect: (0, 0, 1, 1),
        part: sheetcore::pic_write::memory_part(&png, "png"),
        data: Some(Arc::new(png)),
        ext: "png".into(),
        ..Default::default()
    });
    fn view(book: &sheetcore::model::Workbook) -> BatchImageView<'_> {
        BatchImageView {
            doc_uid: 1,
            wb_epoch: 1,
            book,
            sheet: 0,
            active: (0, 0),
            sel_rects: &[],
            selected_pics: &[],
            finish_pending_calc: false,
            in_collab: false,
            can_float_cells: true,
            room_lost: false,
        }
    }
    let mut dlg = BatchImageToolsDialog::new(BatchImageTab::Convert, &view(&app.wb));
    let first = dlg.convert_plan_signature(&view(&app.wb));
    assert_eq!(dlg.convert_plan_signature(&view(&app.wb)), first);
    app.wb.sheet_mut(0).pictures[0].rect = (6, 3, 7, 4);
    assert_ne!(dlg.convert_plan_signature(&view(&app.wb)), first, "the plan must be rebuilt");
}

#[cfg(windows)]
#[test]
fn image_export_writes_beyond_the_classic_path_limit() {
    let env = TestEnv::new("img-export-long-path");
    let mut dir = env.path("long");
    while dir.as_os_str().len() < 300 {
        dir = dir.join("0123456789012345678901234567890123456789");
    }
    std::fs::create_dir_all(&dir).unwrap();
    for expected in ["a.png", "a_1.png"] {
        let path = atomic_write_bytes(&dir, "a.png", b"x", true, &WorkerControl::default()).unwrap();
        assert_eq!(path.file_name().unwrap(), expected);
        assert_eq!(std::fs::read(&path).unwrap(), b"x");
    }
}

#[test]
fn batch_image_commit_stamp_detects_picture_chart_merge_axis_protection_and_appends_live() {
    let env = TestEnv::new("img-batch-h13-stamp");
    let img_dir = env.path("photos");
    write_test_file(&img_dir, "P1.png", &make_png(12, 12, [10, 120, 200, 255]));

    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let orig_png = make_png(10, 10, [200, 40, 40, 255]);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text_cell("Code"));
        sh.set(1, 0, text_cell("P1"));
        sh.pictures.push(Picture {
            rect: (0, 3, 2, 4),
            part: sheetcore::pic_write::memory_part(&orig_png, "png"),
            data: Some(Arc::new(orig_png.clone())),
            ext: "png".into(),
            name: "原图".into(),
            ..Default::default()
        });
    }

    let opts = MatchInsertOptions {
        folder: img_dir,
        key_col: 0,
        target_col: 1,
        header_row: Some(0),
        skip_header: true,
        insert_mode: BatchInsertMode::Floating,
        ..Default::default()
    };
    let plan = spawn_match_preview_job(&app.wb, false, 0, opts.clone())
        .wait()
        .unwrap();
    let stamp = SheetCommitStamp::capture(app.doc_uid, app.workspace.wb_epoch, &app.wb, 0).unwrap();
    let prepared = spawn_match_decode_job(&app.wb, stamp.clone(), &plan, opts, false)
        .wait()
        .unwrap();
    // Additive floating commit keeps `pictures_after == None` in worker and appends at commit time.
    assert!(prepared.intent.pictures_after.is_none());
    assert_eq!(prepared.appended_pictures.len(), 1);

    // 1) Picture rect/off/crop/rot_deg/name/media digest mutations MUST invalidate stamp even when pic_count == 1!
    let mut wb_moved = app.wb.clone();
    wb_moved.sheets[0].pictures[0].rect = (1, 3, 3, 4);
    assert!(!stamp.matches(app.doc_uid, app.workspace.wb_epoch, &wb_moved));

    let mut wb_cropped = app.wb.clone();
    wb_cropped.sheets[0].pictures[0].crop = [0.1, 0.0, 0.0, 0.0];
    assert!(!stamp.matches(app.doc_uid, app.workspace.wb_epoch, &wb_cropped));

    let mut wb_rot = app.wb.clone();
    wb_rot.sheets[0].pictures[0].rot_deg = 90.0;
    assert!(!stamp.matches(app.doc_uid, app.workspace.wb_epoch, &wb_rot));

    let mut wb_renamed = app.wb.clone();
    wb_renamed.sheets[0].pictures[0].name = "新名称".into();
    assert!(!stamp.matches(app.doc_uid, app.workspace.wb_epoch, &wb_renamed));

    let mut wb_media = app.wb.clone();
    wb_media.sheets[0].pictures[0].data = Some(Arc::new(make_png(10, 10, [1, 2, 3, 255])));
    assert!(!stamp.matches(app.doc_uid, app.workspace.wb_epoch, &wb_media));

    // 2) Chart addition / picture_depth change MUST invalidate stamp!
    let mut wb_chart = app.wb.clone();
    let mut ch = sheetcore::charts::Chart::default();
    ch.picture_depth = 1;
    wb_chart.sheets[0].charts.push(ch);
    assert!(!stamp.matches(app.doc_uid, app.workspace.wb_epoch, &wb_chart));

    // 3) Merge, row height, column width, and protection changes MUST invalidate stamp!
    let mut wb_merge = app.wb.clone();
    wb_merge.sheets[0].merges.push((5, 0, 5, 1));
    assert!(!stamp.matches(app.doc_uid, app.workspace.wb_epoch, &wb_merge));

    let mut wb_row = app.wb.clone();
    wb_row.sheets[0].rows.set(1, 55.0);
    assert!(!stamp.matches(app.doc_uid, app.workspace.wb_epoch, &wb_row));

    let mut wb_col = app.wb.clone();
    wb_col.sheets[0].cols.set(1, 140.0);
    assert!(!stamp.matches(app.doc_uid, app.workspace.wb_epoch, &wb_col));

    let mut wb_prot = app.wb.clone();
    wb_prot.sheets[0].protection = Some(SheetProtection {
        sheet: true,
        ..Default::default()
    });
    assert!(!stamp.matches(app.doc_uid, app.workspace.wb_epoch, &wb_prot));

    // Mutate existing picture on live app -> stale commit MUST be rejected without clobbering!
    app.wb.sheets[0].pictures[0].rot_deg = 45.0;
    assert!(app.commit_prepared_match_images(prepared.clone()).is_err());
    assert_eq!(app.wb.sheets[0].pictures.len(), 1);
    assert_eq!(app.wb.sheets[0].pictures[0].rot_deg, 45.0);

    // Restore and commit -> succeeds by appending onto live `sh.pictures`!
    app.wb.sheets[0].pictures[0].rot_deg = 0.0;
    app.commit_prepared_match_images(prepared).unwrap();
    assert_eq!(app.wb.sheets[0].pictures.len(), 2);
    assert_eq!(app.wb.sheets[0].pictures[0].name, "原图");
    assert_eq!(app.wb.sheets[0].pictures[1].name, "P1");
}

#[test]
fn batch_export_avoid_overwrite_uses_noclobber_suffix_on_concurrent_collision() {
    let env = TestEnv::new("img-batch-m6-noclobber");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    let png_bytes = make_png(8, 8, [30, 160, 90, 255]);
    let asset = CellImage {
        data: Arc::new(png_bytes.clone()),
        ext: "png".into(),
        alt: "sku.png".into(),
        width: 8,
        height: 8,
    };
    let id = allocate_cell_image_id(&app.wb, &asset);
    app.wb.cell_images.insert(id.clone(), asset);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, text_cell("SKU01"));
        sh.set(
            0,
            1,
            Cell {
                value: Value::text("sku.png"),
                formula: Some(format!("_xlfn.DISPIMG(\"{id}\",1)").into()),
            },
        );
    }

    let out_dir = env.path("exports");
    std::fs::create_dir_all(&out_dir).unwrap();
    let opts = ExportOptions {
        scope: ExportScope::CurrentSheet,
        source_filter: ExportSourceFilter::EmbeddedOnly,
        naming_cols: vec![0],
        format: ExportFormat::Original,
        output_dir: out_dir.clone(),
        avoid_existing_overwrite: true,
        ..Default::default()
    };
    // Preview while directory is empty -> plan assigns `SKU01.png`
    let plan = plan_image_export(&app.wb, 0, &[], &HashSet::new(), &opts);
    assert_eq!(plan.items.len(), 1);
    assert_eq!(plan.items[0].file_name, "SKU01.png");

    // Simulate TOCTOU race: external process creates BOTH `SKU01.png` AND `SKU01_1.png` before export runs!
    let sentinel0 = b"EXISTING_SENTINEL_0";
    let sentinel1 = b"EXISTING_SENTINEL_1";
    std::fs::write(out_dir.join("SKU01.png"), sentinel0).unwrap();
    std::fs::write(out_dir.join("SKU01_1.png"), sentinel1).unwrap();

    let report = spawn_export_run_job(&app.wb, plan, opts).wait().unwrap();
    assert_eq!(report.exported_count, 1);
    assert!(report.failed_items.is_empty());
    assert_eq!(
        std::fs::read(out_dir.join("SKU01.png")).unwrap(),
        sentinel0,
        "M6: existing SKU01.png must NEVER be overwritten"
    );
    assert_eq!(
        std::fs::read(out_dir.join("SKU01_1.png")).unwrap(),
        sentinel1,
        "M6: existing SKU01_1.png must NEVER be overwritten"
    );
    assert_eq!(
        std::fs::read(out_dir.join("SKU01_2.png")).unwrap(),
        png_bytes,
        "M6: collided export must atomically land on SKU01_2.png"
    );
    let tmp_leftovers: Vec<_> = std::fs::read_dir(&out_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(tmp_leftovers.is_empty(), "must leave zero .tmp files");
}

#[test]
fn offline_multi_file_insert_cell_images_is_single_undo_and_atomic_on_block() {
    let env = TestEnv::new("img-batch-m12-atomic");
    let dir = env.path("multi");
    let p1 = dir.join("a.png");
    let p2 = dir.join("b.png");
    let p3 = dir.join("c.png");
    write_test_file(&dir, "a.png", &make_png(8, 8, [255, 0, 0, 255]));
    write_test_file(&dir, "b.png", &make_png(8, 8, [0, 255, 0, 255]));
    write_test_file(&dir, "c.png", &make_png(8, 8, [0, 0, 255, 255]));

    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    // 1) Multi-file offline insert -> ONE single Undo step!
    let depth_before = app.undo.depth().0;
    let inserted = app.insert_cell_image_files_at(&[p1.clone(), p2.clone(), p3.clone()], (0, 0));
    assert_eq!(inserted, 3);
    assert_eq!(
        app.undo.depth().0,
        depth_before + 1,
        "M12: offline multi-file insert must create exactly 1 undo step"
    );
    assert_eq!(app.wb.cell_images.len(), 3);
    for r in 0..3u32 {
        assert!(app.wb.sheet(0).formula_of(r, 0).unwrap().contains("DISPIMG"));
    }

    // 1-step Undo removes ALL 3 cells and ALL 3 image assets!
    assert!(app.apply_undo(false), "{}", app.status);
    assert_eq!(app.undo.depth().0, depth_before);
    assert!(app.wb.cell_images.is_empty());
    for r in 0..3u32 {
        assert!(app.wb.sheet(0).get(r, 0).is_none());
    }

    // 1-step Redo restores ALL 3 cells and ALL 3 image assets!
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.cell_images.len(), 3);
    for r in 0..3u32 {
        assert!(app.wb.sheet(0).formula_of(r, 0).unwrap().contains("DISPIMG"));
    }

    // 2) Atomic failure: lock cell (1, 2) on protected sheet with EditObjects=true while (0, 2) and (2, 2)
    //    are unlocked -> inserting 3 files at (0, 2) must fail atomically with ZERO cells or assets written!
    assert!(app.apply_undo(false));
    let unlocked = app.wb.styles.intern(sheetcore::style::CellStyle {
        locked: false,
        ..Default::default()
    });
    app.wb.sheets[0].set_style(0, 2, unlocked);
    app.wb.sheets[0].set_style(2, 2, unlocked);
    let mut prot = SheetProtection::new_with_password("");
    prot.sheet = true;
    prot.perms.edit_objects = true;
    app.wb.sheets[0].protection = Some(prot);
    let before_fail = (app.undo.depth(), app.wb.cell_images.len());
    let inserted_blocked = app.insert_cell_image_files_at(&[p1, p2, p3], (0, 2));
    assert_eq!(inserted_blocked, 0);
    assert_eq!((app.undo.depth(), app.wb.cell_images.len()), before_fail);
    for r in 0..3u32 {
        assert!(
            app.wb.sheet(0).get(r, 2).is_none(),
            "M12: failed batch must not leave partial cell at ({r}, 2)"
        );
    }
}

#[test]
fn embedding_with_transforms_keeps_the_mirror_image() {
    let _env = TestEnv::new("img-batch-embed-flip");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    // Red left half, blue right half.
    let img = image::RgbaImage::from_fn(8, 4, |x, _| image::Rgba(if x < 4 { [255, 0, 0, 255] } else { [0, 0, 255, 255] }));
    let mut png = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png).unwrap();
    let png = png.into_inner();
    // Mirrored, then turned a quarter clockwise: blue ends up on top.
    for (row, flip_h, rot_deg) in [(1, true, 0.0), (4, false, 90.0), (7, true, 90.0)] {
        app.wb.sheet_mut(0).pictures.push(Picture {
            rect: (row, 1, row + 1, 2),
            part: sheetcore::pic_write::memory_part(&png, "png"),
            data: Some(Arc::new(png.clone())),
            ext: "png".into(),
            name: format!("图{row}"),
            flip_h,
            rot_deg,
            ..Default::default()
        });
    }
    let opts = ConvertOptions {
        direction: ConvertDirection::FloatingToEmbedded,
        floating_scope: FloatingConvertScope::EntireSheet,
        anchor_policy: AnchorPolicy::TopLeft,
        bake_transform: true,
        ..Default::default()
    };
    let plan = plan_floating_to_embedded(&app.wb, 0, &[], &[], &opts);
    let stamp = SheetCommitStamp::capture(app.doc_uid, app.workspace.wb_epoch, &app.wb, 0).unwrap();
    let prepared = spawn_convert_prepare_job(&app.wb, stamp, &plan, opts, false).wait().unwrap();
    app.commit_prepared_convert_images(prepared).unwrap();
    let first_pixel = |name: &str| {
        let asset = app.wb.cell_images.values().find(|a| a.alt.contains(name)).unwrap();
        image::load_from_memory(&asset.data).unwrap().to_rgba8().get_pixel(0, 0).0
    };
    let (red, blue) = ([255, 0, 0, 255], [0, 0, 255, 255]);
    assert_eq!([first_pixel("图1"), first_pixel("图4"), first_pixel("图7")], [blue, red, blue]);
}

#[test] // #1361
fn match_images_rechecks_header_and_visibility_after_anchor_resolution() {
    let env = TestEnv::new("m2x04-match");
    env.sc("SC_AUTO_SHARE", "0");
    let dir = env.path("photo");
    std::fs::create_dir_all(&dir).unwrap();
    write_test_file(&dir, "sku.png", &make_png(2, 2, [27, 45, 82, 255]));
    for mode in ["plain", "manual", "filter", "header"] {
        let mut a = SheetApp::new_with_context(&egui::Context::default(), None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        let sh = crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0);
        sh.set(0, 0, text_cell("编号"));
        sh.set(2, 0, text_cell("sku"));
        if mode != "plain" {
            sh.merge_range(if mode == "header" { 0 } else { 1 }, 1, 2, 1);
        }
        if mode == "manual" {
            sh.hidden_rows_user.insert(1);
        }
        if mode == "filter" {
            sh.hidden_rows.insert(1);
        }
        let opts = MatchInsertOptions {
            folder: dir.clone(),
            auto_fit_row_height: false,
            skip_totals: false,
            key_col: 0,
            target_col: 1,
            header_row: Some(0),
            skip_header: true,
            ..Default::default()
        };
        let before = (a.doc_gen, a.undo.depth(), a.wb.cell_images.len());
        let p = spawn_match_preview_job(&a.wb, false, 0, opts.clone())
            .wait()
            .unwrap();
        if mode == "plain" {
            assert_eq!(p.matched_count, 1);
            let stamp =
                SheetCommitStamp::capture(a.doc_uid, a.workspace.wb_epoch, &a.wb, 0).unwrap();
            let ready = spawn_match_decode_job(&a.wb, stamp, &p, opts, false)
                .wait()
                .unwrap();
            a.commit_prepared_match_images(ready).unwrap();
            assert!(a.wb.sheet(0).formula_of(2, 1).is_some());
            assert!(a.apply_undo(false));
        } else {
            assert_eq!(p.matched_count, 0, "{mode}");
            assert_eq!((a.doc_gen, a.undo.depth(), a.wb.cell_images.len()), before);
        }
        for r in 0..3 {
            assert!(a.wb.sheet(0).formula_of(r, 1).is_none());
        }
    }
}
