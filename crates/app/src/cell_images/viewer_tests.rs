//! Comprehensive unit, headless `egui::RawInput` interaction, and TCP collaboration tests
//! for the Unified Image Lightbox Viewer, double-click behavior, floating picture context menu,
//! single-image export/copy, and atomic Embedded -> Floating conversion (M6 / M7-M10).

use std::sync::Arc;

use eframe::egui::{self, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, Vec2};
use sheetcore::model::{Cell, Value};
use sheetcore::pic::Picture;
use sheetcore::protection::SheetProtection;

use super::viewer::{ImageViewerModal, ImageViewerTarget};
use super::{make_asset, save_single_image_to_path};
use crate::SheetApp;
use crate::ctx_menu_ops::{CellImageCtxKind, CtxAct, CtxRow};
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;

fn make_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
    let mut cur = std::io::Cursor::new(Vec::new());
    img.write_to(&mut cur, image::ImageFormat::Png).unwrap();
    cur.into_inner()
}

fn step_frame(ctx: &egui::Context, app: &mut SheetApp, events: Vec<Event>, time: f64) {
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
        time: Some(time),
        events,
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    let _ = ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame));
}

fn click_at(ctx: &egui::Context, app: &mut SheetApp, pos: Pos2, button: PointerButton, t: &mut f64) {
    *t += 0.04;
    step_frame(
        ctx,
        app,
        vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        *t,
    );
    *t += 0.04;
    step_frame(
        ctx,
        app,
        vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ],
        *t,
    );
    *t += 0.02;
    step_frame(ctx, app, vec![Event::PointerMoved(pos)], *t);
}

fn double_click_at(ctx: &egui::Context, app: &mut SheetApp, pos: Pos2, t: &mut f64) {
    click_at(ctx, app, pos, PointerButton::Primary, t);
    click_at(ctx, app, pos, PointerButton::Primary, t);
}

fn press_key(ctx: &egui::Context, app: &mut SheetApp, key: Key, t: &mut f64) {
    *t += 0.05;
    step_frame(
        ctx,
        app,
        vec![Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
        *t,
    );
    *t += 0.03;
    step_frame(
        ctx,
        app,
        vec![Event::Key {
            key,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
        *t,
    );
}

fn cell_center_screen(app: &SheetApp, row: u32, col: u32) -> Pos2 {
    let hit = app
        .interaction
        .last_grid_hit
        .as_ref()
        .expect("render at least one grid frame before querying cell coordinates");
    let (cols, rows) = app.view_axes();
    let zoom = app.doc.view.zoom;
    let x = hit.body.x
        + (cols.pos(col) + cols.size(col) * 0.5) * zoom
        - app.doc.view.scroll.x;
    let y = hit.body.y
        + (rows.pos(row) + rows.size(row) * 0.5) * zoom
        - app.doc.view.scroll.y;
    Pos2::new(x, y)
}

fn find_ctx_row(rows: &[CtxRow], act: CtxAct) -> Option<&CtxRow> {
    for r in rows {
        if r.act == Some(act) {
            return Some(r);
        }
        if let Some(kid) = find_ctx_row(&r.children, act) {
            return Some(kid);
        }
    }
    None
}

#[test]
fn double_click_embedded_cell_image_opens_viewer_instead_of_editing_formula_and_f2_or_show_formulas_still_edits()
{
    let _env = TestEnv::new("img-dblclick-embedded");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    let asset = make_asset(make_png(24, 16, [220, 40, 50, 255]), "合同照片.png".into()).unwrap();
    app.insert_cell_image_at((1, 1), asset.clone()).unwrap();

    // Also add a conditional formula cell in B3: =IF(A1=1, DISPIMG("ID_COND",1), "无")
    app.wb.cell_images.insert("ID_COND".into(), asset);
    app.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(1.0),
            formula: None,
        },
    );
    app.wb.sheet_mut(0).set(
        2,
        1,
        Cell {
            value: Value::Empty,
            formula: Some(r#"=IF(A1=1,DISPIMG("ID_COND",1),"无")"#.into()),
        },
    );
    sheetcore::formula::recalc_all_force(&mut app.wb);

    let mut t = 1.0;
    for _ in 0..3 {
        t += 0.05;
        step_frame(&ctx, &mut app, vec![], t);
    }

    // 1) Double-click direct DISPIMG cell B2 -> opens Lightbox Viewer, MUST NOT open inline formula edit!
    let b2_pos = cell_center_screen(&app, 1, 1);
    double_click_at(&ctx, &mut app, b2_pos, &mut t);
    assert!(
        app.editing.is_none(),
        "double-clicking embedded cell image must NOT enter text edit mode showing DISPIMG string"
    );
    let viewer = app
        .dialogs
        .data
        .image_viewer
        .as_ref()
        .expect("double-clicking embedded cell image must open ImageViewerModal");
    assert_eq!(
        viewer.target,
        ImageViewerTarget::Embedded {
            sheet: 0,
            row: 1,
            col: 1,
        }
    );
    assert!(
        app.chrome.dialog_modal,
        "open image viewer must set dialog_modal so grid keys do not leak"
    );

    // Esc closes the lightbox cleanly.
    press_key(&ctx, &mut app, Key::Escape, &mut t);
    assert!(app.dialogs.data.image_viewer.is_none());
    assert!(app.editing.is_none());

    // 1b) Clicking the compact outside-right preview icon button on selected B2 opens viewer WITHOUT moving selection to C2!
    let hit = app.interaction.last_grid_hit.as_ref().unwrap();
    let (cols, _) = app.view_axes();
    let preview_btn_pos = Pos2::new(
        hit.body.x + (cols.pos(1) + cols.size(1)) * app.doc.view.zoom - app.doc.view.scroll.x + 10.0,
        b2_pos.y,
    );
    click_at(&ctx, &mut app, preview_btn_pos, PointerButton::Primary, &mut t);
    assert_eq!(app.sel, (1, 1), "clicking preview icon button must keep selection on B2");
    assert_eq!(
        app.dialogs.data.image_viewer.as_ref().map(|v| &v.target),
        Some(&ImageViewerTarget::Embedded {
            sheet: 0,
            row: 1,
            col: 1,
        }),
        "clicking outside-right preview icon button must open ImageViewerModal"
    );
    press_key(&ctx, &mut app, Key::Escape, &mut t);
    assert!(app.dialogs.data.image_viewer.is_none());

    // 2) Pressing F2 on B2 still allows editing the underlying formula when explicitly requested.
    press_key(&ctx, &mut app, Key::F2, &mut t);
    assert!(
        app.editing
            .as_ref()
            .is_some_and(|ed| ed.buf.contains("DISPIMG")),
        "F2 must still allow editing the underlying formula"
    );
    press_key(&ctx, &mut app, Key::Escape, &mut t);
    assert!(app.editing.is_none());

    // 3) Nested IF(..., DISPIMG(...), "无") opens viewer when resolving to an image (A1=1)...
    let b3_pos = cell_center_screen(&app, 2, 1);
    double_click_at(&ctx, &mut app, b3_pos, &mut t);
    assert!(app.editing.is_none());
    assert_eq!(
        app.dialogs.data.image_viewer.as_ref().map(|v| &v.target),
        Some(&ImageViewerTarget::Embedded {
            sheet: 0,
            row: 2,
            col: 1,
        })
    );
    press_key(&ctx, &mut app, Key::Escape, &mut t);
    assert!(app.dialogs.data.image_viewer.is_none());

    // ...and enters normal formula edit when A1=0 (resolves to "无", not an image)!
    app.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(0.0),
            formula: None,
        },
    );
    sheetcore::formula::recalc_all_force(&mut app.wb);
    t += 0.2;
    step_frame(&ctx, &mut app, vec![], t);
    double_click_at(&ctx, &mut app, b3_pos, &mut t);
    assert!(app.dialogs.data.image_viewer.is_none());
    assert!(
        app.editing.is_some(),
        "nested formula resolving to text must still enter normal edit mode on double-click"
    );
    press_key(&ctx, &mut app, Key::Escape, &mut t);

    // 4) In show_formulas mode, double-clicking B2 enters formula editing instead of lightbox.
    app.doc.view.show_formulas = true;
    t += 0.5;
    step_frame(&ctx, &mut app, vec![], t);
    double_click_at(&ctx, &mut app, b2_pos, &mut t);
    assert!(app.dialogs.data.image_viewer.is_none());
    assert!(
        app.editing.is_some(),
        "show_formulas mode must allow double-clicking to edit formula"
    );
}

#[test]
fn double_click_floating_picture_opens_viewer_even_on_protected_sheet_and_avoids_false_double_click()
{
    let _env = TestEnv::new("img-dblclick-floating");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    let png = make_png(80, 60, [30, 140, 220, 255]);
    app.wb.sheet_mut(0).pictures.push(Picture {
        rect: (1, 1, 5, 3),
        off: [0; 4],
        part: sheetcore::pic_write::memory_part(&png, "png"),
        data: Some(Arc::new(png)),
        ext: "png".into(),
        name: "产品浮图".into(),
        ..Default::default()
    });

    let mut t = 1.0;
    for _ in 0..3 {
        t += 0.05;
        step_frame(&ctx, &mut app, vec![], t);
    }

    let a1_pos = cell_center_screen(&app, 0, 0);
    let pic_pos = cell_center_screen(&app, 2, 2);

    // Clicking A1 then quickly clicking the floating picture must ONLY select the picture (no false dbl-click).
    click_at(&ctx, &mut app, a1_pos, PointerButton::Primary, &mut t);
    click_at(&ctx, &mut app, pic_pos, PointerButton::Primary, &mut t);
    assert_eq!(app.interaction.selected_picture(), Some(0));
    assert!(
        app.dialogs.data.image_viewer.is_none(),
        "single click after clicking another cell must not trigger false double-click"
    );

    // Wait beyond double-click window, then genuinely double-click the floating picture -> opens Lightbox!
    t += 0.8;
    step_frame(&ctx, &mut app, vec![], t);
    double_click_at(&ctx, &mut app, pic_pos, &mut t);
    assert!(matches!(
        app.dialogs.data.image_viewer.as_ref().map(|v| &v.target),
        Some(ImageViewerTarget::Floating {
            sheet: 0,
            index: 0,
            ..
        })
    ));

    // Esc closes viewer.
    press_key(&ctx, &mut app, Key::Escape, &mut t);
    assert!(app.dialogs.data.image_viewer.is_none());

    // Protect sheet (disallow object edits) -> double-click MUST still open read-only Lightbox!
    let mut prot = SheetProtection::new_with_password("");
    prot.sheet = true;
    prot.perms.edit_objects = false;
    app.wb.sheet_mut(0).protection = Some(prot);
    t += 0.8;
    step_frame(&ctx, &mut app, vec![], t);
    double_click_at(&ctx, &mut app, pic_pos, &mut t);
    assert!(
        app.dialogs.data.image_viewer.is_some(),
        "read-only full-size preview must still work on protected sheets"
    );
}

#[test]
fn image_viewer_zoom_rotate_gallery_navigation_and_remote_blocked_state() {
    let _env = TestEnv::new("img-viewer-controls");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    let a1 = make_asset(make_png(40, 30, [200, 30, 30, 255]), "图1".into()).unwrap();
    let a2 = make_asset(make_png(50, 20, [30, 200, 30, 255]), "图2".into()).unwrap();
    app.insert_cell_image_at((0, 0), a1).unwrap();
    app.insert_cell_image_at((2, 0), a2).unwrap();
    app.wb.sheet_mut(0).set(
        3,
        0,
        Cell {
            value: Value::Empty,
            formula: Some(r#"=IMAGE("https://example.invalid/logo.png","远程图",0)"#.into()),
        },
    );
    let fpng = make_png(64, 48, [30, 30, 200, 255]);
    app.wb.sheet_mut(0).pictures.push(Picture {
        rect: (1, 0, 2, 1),
        part: sheetcore::pic_write::memory_part(&fpng, "png"),
        data: Some(Arc::new(fpng)),
        ext: "png".into(),
        name: "浮图A".into(),
        ..Default::default()
    });

    app.open_image_viewer_for_cell(0, 0, 0, 0);
    let mut t = 1.0;
    step_frame(&ctx, &mut app, vec![], t);
    step_frame(&ctx, &mut app, vec![], t + 0.05);

    let v = app.dialogs.data.image_viewer.as_ref().unwrap();
    assert_eq!(v.gallery.len(), 4, "gallery must include both embedded, floating, and IMAGE() entries");
    assert_eq!(
        v.target,
        ImageViewerTarget::Embedded {
            sheet: 0,
            row: 0,
            col: 0
        }
    );

    // ArrowRight steps from A1 (embedded) -> floating pic at row 1!
    press_key(&ctx, &mut app, Key::ArrowRight, &mut t);
    assert!(matches!(
        app.dialogs.data.image_viewer.as_ref().unwrap().target,
        ImageViewerTarget::Floating {
            sheet: 0,
            index: 0,
            ..
        }
    ));

    // Rotate + zoom controls via keyboard
    press_key(&ctx, &mut app, Key::R, &mut t);
    assert_eq!(app.dialogs.data.image_viewer.as_ref().unwrap().view_rot_steps, 1);
    press_key(&ctx, &mut app, Key::Num1, &mut t);
    assert!(!app.dialogs.data.image_viewer.as_ref().unwrap().fit_mode);
    assert!((app.dialogs.data.image_viewer.as_ref().unwrap().zoom - 1.0).abs() < 0.01);
    press_key(&ctx, &mut app, Key::Num0, &mut t);
    assert!(app.dialogs.data.image_viewer.as_ref().unwrap().fit_mode);

    // Step forward twice to reach A4 remote IMAGE() (currently blocked)
    press_key(&ctx, &mut app, Key::ArrowRight, &mut t);
    press_key(&ctx, &mut app, Key::ArrowRight, &mut t);
    assert_eq!(
        app.dialogs.data.image_viewer.as_ref().unwrap().target,
        ImageViewerTarget::Embedded {
            sheet: 0,
            row: 3,
            col: 0
        }
    );
    // ArrowLeft steps back cleanly
    press_key(&ctx, &mut app, Key::ArrowLeft, &mut t);
    assert_eq!(
        app.dialogs.data.image_viewer.as_ref().unwrap().target,
        ImageViewerTarget::Embedded {
            sheet: 0,
            row: 2,
            col: 0
        }
    );
}

#[test]
fn embedded_cell_image_to_floating_atomic_undo_redo_shared_id_and_xlsx_roundtrip() {
    let env = TestEnv::new("img-unembed-roundtrip");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    let png = make_png(32, 24, [180, 60, 90, 255]);
    app.wb.sheet_mut(0).pictures.push(Picture {
        rect: (1, 1, 3, 2),
        part: sheetcore::pic_write::memory_part(&png, "png"),
        data: Some(Arc::new(png.clone())),
        ext: "png".into(),
        name: "单据扫描件".into(),
        ..Default::default()
    });
    app.wb.sheet_mut(0).pictures_dirty = true;

    // 1) Embed floating picture -> cell B2
    app.pic_embed_in_cell(0);
    assert!(app.wb.sheet(0).pictures.is_empty());
    assert_eq!(app.wb.cell_images.len(), 1);
    let disp_formula = app.wb.sheet(0).formula_of(1, 1).unwrap().to_owned();
    assert!(disp_formula.contains("DISPIMG"));

    // 2) Convert embedded cell image B2 BACK to floating directly (without undo!)
    let count = app.cell_image_to_floating(0, &[(1, 1)], true).unwrap();
    assert_eq!(count, 1);
    assert_eq!(app.wb.sheet(0).pictures.len(), 1);
    assert_eq!(
        app.interaction.selected_picture(),
        Some(0),
        "single floated image must auto-focus as CanvasFocus::Picture(0)"
    );
    assert!(app.wb.sheet(0).get(1, 1).is_none(), "source cell must be cleared");
    assert!(app.wb.cell_images.is_empty(), "unreferenced cell image asset must retire");
    assert_eq!(app.wb.retired_cell_images.len(), 1);

    // 3) Save & reopen -> 1 floating picture, 0 cell images
    let path = env.path("unembed_roundtrip.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheet(0).pictures.len(), 1);
    assert!(reopened.cell_images.is_empty());

    // 4) Single-step Undo restores DISPIMG cell & wb.cell_images & removes floating picture
    app.wb.path = Some(path.clone());
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(app.wb.sheet(0).pictures.is_empty());
    assert_eq!(app.wb.sheet(0).formula_of(1, 1), Some(disp_formula.as_str()));
    assert_eq!(app.wb.cell_images.len(), 1);
    assert!(app.wb.retired_cell_images.is_empty());
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let reopened_undo = sheetcore::xlsx::load(&path).unwrap();
    assert!(reopened_undo.sheet(0).pictures.is_empty());
    assert_eq!(reopened_undo.cell_images.len(), 1);

    // 5) Single-step Redo converts back to floating cleanly
    assert!(app.apply_undo(true), "{}", app.status);
    assert_eq!(app.wb.sheet(0).pictures.len(), 1);
    assert!(app.wb.sheet(0).get(1, 1).is_none());
    assert!(app.wb.cell_images.is_empty());

    // 6) Shared DISPIMG ID: if two cells reference the same asset, floating one preserves the asset for the other!
    let shared_asset = make_asset(make_png(16, 16, [10, 120, 210, 255]), "共享图".into()).unwrap();
    app.insert_cell_image_at((5, 0), shared_asset.clone()).unwrap();
    app.insert_cell_image_at((6, 0), shared_asset).unwrap();
    assert_eq!(app.wb.cell_images.len(), 1);
    let shared_id = app.wb.cell_images.keys().next().unwrap().clone();
    assert_eq!(app.cell_image_to_floating(0, &[(5, 0)], true).unwrap(), 1);
    assert!(app.wb.sheet(0).get(5, 0).is_none());
    assert!(app.wb.sheet(0).formula_of(6, 0).unwrap().contains(&shared_id));
    assert!(
        app.wb.cell_images.contains_key(&shared_id),
        "shared asset must stay alive when another cell still references it"
    );
}

#[test]
fn embedded_cell_image_to_floating_rejects_protected_formula_and_noop_preserving_redo() {
    let _env = TestEnv::new("img-unembed-guards");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);

    let asset = make_asset(make_png(20, 20, [90, 180, 40, 255]), "测试图".into()).unwrap();
    app.insert_cell_image_at((0, 0), asset.clone()).unwrap();
    app.insert_cell_image_at((1, 0), asset).unwrap();
    // Undo once so we have an active redo branch (1, 1)
    assert!(app.apply_undo(false));
    assert_eq!(app.undo.depth(), (1, 1));
    app.wb.dirty = false;

    // 1) Empty cell -> rejected with zero mutation & redo branch intact
    let snap = (app.wb.dirty, app.doc_gen, app.undo.depth(), app.wb.sheet(0).pictures.len());
    assert!(app.cell_image_to_floating(0, &[(5, 5)], true).is_err());
    assert_eq!(
        (app.wb.dirty, app.doc_gen, app.undo.depth(), app.wb.sheet(0).pictures.len()),
        snap
    );

    // 2) Protected sheet without EditObjects -> rejected with zero mutation & redo branch intact
    let mut prot = SheetProtection::new_with_password("");
    prot.sheet = true;
    prot.perms.edit_objects = false;
    app.wb.sheet_mut(0).protection = Some(prot);
    assert!(app.cell_image_to_floating(0, &[(0, 0)], true).is_err());
    assert_eq!(
        (app.wb.dirty, app.doc_gen, app.undo.depth(), app.wb.sheet(0).pictures.len()),
        snap
    );
    assert!(app.wb.sheet(0).formula_of(0, 0).is_some());

    // 3) Reference formula cell `=A1` -> clear_source=true rejected, clear_source=false extracts copy keeping formula!
    app.wb.sheet_mut(0).protection = None;
    app.wb.sheet_mut(0).set(
        2,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("=A1".into()),
        },
    );
    sheetcore::formula::recalc_all_force(&mut app.wb);
    app.wb.dirty = false;
    let snap2 = (app.wb.dirty, app.doc_gen, app.undo.depth(), app.wb.sheet(0).pictures.len());
    assert!(app.cell_image_to_floating(0, &[(2, 0)], true).is_err());
    assert_eq!(
        (app.wb.dirty, app.doc_gen, app.undo.depth(), app.wb.sheet(0).pictures.len()),
        snap2
    );
    assert_eq!(app.cell_image_to_floating(0, &[(2, 0)], false).unwrap(), 1);
    assert_eq!(app.wb.sheet(0).pictures.len(), 1);
    assert_eq!(app.wb.sheet(0).formula_of(2, 0), Some("=A1"));
}

#[test]
fn embedded_cell_image_to_floating_live_tcp_collab_contract() {
    let env = TestEnv::new("img-unembed-collab");
    let asset = make_asset(make_png(16, 16, [210, 90, 30, 255]), "协作图".into()).unwrap();
    let id = "ID_COLLAB_EXTRACT".to_string();

    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        wb.cell_images.insert(id.clone(), asset.clone());
        wb.sheet_mut(0).set(
            1,
            1,
            Cell {
                value: Value::Empty,
                formula: Some(format!("=_xlfn.DISPIMG(\"{id}\",1)").into()),
            },
        );
    });

    // 1) clear_source=true moves the picture out of its cell on both peers, and undo puts it back.
    guest.sel = (1, 1);
    guest.sel_end = (1, 1);
    let rows = guest.cell_ctx_menu_rows();
    assert!(find_ctx_row(&rows, CtxAct::FloatCellImage).unwrap().enabled);
    assert!(find_ctx_row(&rows, CtxAct::ExtractCellImageToFloating).unwrap().enabled);
    assert_eq!(guest.cell_image_to_floating(0, &[(1, 1)], true).unwrap(), 1);
    until(&mut host, &mut guest, |h, g| {
        [h, g].iter().all(|a| {
            a.wb.sheet(0).pictures.len() == 1
                && a.wb.sheet(0).formula_of(1, 1).is_none()
                && a.wb.cell_images.is_empty()
        })
    });
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        [h, g].iter().all(|a| {
            a.wb.sheet(0).pictures.is_empty()
                && a.wb.sheet(0).formula_of(1, 1).is_some()
                && a.wb.cell_images.get(&id) == Some(&asset)
        })
    });

    // 2) clear_source=false (extract floating copy) commits atomically via Gen 5 CanvasObjectsPatch!
    assert_eq!(guest.cell_image_to_floating(0, &[(1, 1)], false).unwrap(), 1);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).pictures.len() == 1 && g.wb.sheet(0).pictures.len() == 1
    });
    assert!(host.wb.sheet(0).formula_of(1, 1).unwrap().contains("DISPIMG"));
    assert!(guest.wb.sheet(0).formula_of(1, 1).unwrap().contains("DISPIMG"));

    // 3) Undo removes the extracted floating picture on BOTH peers while preserving the embedded cell image.
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).pictures.is_empty() && g.wb.sheet(0).pictures.is_empty()
    });
    assert!(host.wb.sheet(0).formula_of(1, 1).unwrap().contains("DISPIMG"));
}

#[test]
fn cell_and_floating_picture_context_menus_reconciliation_and_single_save_copy() {
    let env = TestEnv::new("img-menus-save-reconcile");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    // 1) Non-image cell menu contains NO image items.
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let plain_rows = app.cell_ctx_menu_rows();
    assert!(find_ctx_row(&plain_rows, CtxAct::PreviewCellImage).is_none());
    assert!(find_ctx_row(&plain_rows, CtxAct::FloatCellImage).is_none());

    // 2) Embedded DISPIMG cell menu includes Preview, Float, SaveAs, BatchConvert.
    let png = make_png(24, 18, [40, 160, 220, 255]);
    let asset = make_asset(png.clone(), "凭证.png".into()).unwrap();
    app.insert_cell_image_at((1, 1), asset).unwrap();
    app.sel = (1, 1);
    app.sel_end = (1, 1);
    assert_eq!(app.cell_image_ctx_kind_at_sel(), CellImageCtxKind::LocalDirect);
    let img_rows = app.cell_ctx_menu_rows();
    assert!(find_ctx_row(&img_rows, CtxAct::PreviewCellImage).unwrap().enabled);
    assert!(find_ctx_row(&img_rows, CtxAct::FloatCellImage).unwrap().enabled);
    assert!(find_ctx_row(&img_rows, CtxAct::SaveCellImageAs).unwrap().enabled);
    assert!(find_ctx_row(&img_rows, CtxAct::OpenBatchImageConvert).unwrap().enabled);

    // On protected locked cell: Preview & SaveAs remain enabled; Float is disabled!
    let mut prot = SheetProtection::new_with_password("");
    prot.sheet = true;
    prot.perms.edit_objects = false;
    app.wb.sheet_mut(0).protection = Some(prot);
    let prot_rows = app.cell_ctx_menu_rows();
    assert!(find_ctx_row(&prot_rows, CtxAct::PreviewCellImage).unwrap().enabled);
    assert!(find_ctx_row(&prot_rows, CtxAct::SaveCellImageAs).unwrap().enabled);
    assert!(!find_ctx_row(&prot_rows, CtxAct::FloatCellImage).unwrap().enabled);
    app.wb.sheet_mut(0).protection = None;

    // 3) Single-image atomic save (original PNG & transcoded JPEG) + no leftover .tmp
    let out_png = env.path("single_out.png");
    let out_jpg = env.path("single_out.jpg");
    save_single_image_to_path(&png, "png", &out_png).unwrap();
    save_single_image_to_path(&png, "png", &out_jpg).unwrap();
    assert_eq!(std::fs::read(&out_png).unwrap(), png);
    assert_eq!(&std::fs::read(&out_jpg).unwrap()[..2], &[0xFF, 0xD8]);
    let leftover_tmp = std::fs::read_dir(env.root())
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
    assert!(!leftover_tmp, "atomic save must never leave .tmp files behind");

    // Copy image to clipboard updates internal image clip cleanly
    assert!(app.copy_image_bytes_to_clipboard(&png, "凭证"));
    assert!(app.clipboard.clip_pic.is_some());

    // 4) Floating picture right-click opens pic_ctx_menu (and NOT cell ctx_menu underneath)
    app.wb.sheet_mut(0).pictures.push(Picture {
        rect: (3, 1, 7, 3),
        part: sheetcore::pic_write::memory_part(&png, "png"),
        data: Some(Arc::new(png.clone())),
        ext: "png".into(),
        name: "浮图一".into(),
        ..Default::default()
    });
    app.wb.sheet_mut(0).pictures.push(Picture {
        rect: (8, 1, 10, 3),
        part: sheetcore::pic_write::memory_part(&png, "png"),
        data: Some(Arc::new(png)),
        ext: "png".into(),
        name: "浮图二".into(),
        ..Default::default()
    });
    let mut t = 1.0;
    for _ in 0..3 {
        t += 0.05;
        step_frame(&ctx, &mut app, vec![], t);
    }
    let pic0_pos = cell_center_screen(&app, 4, 2);
    click_at(&ctx, &mut app, pic0_pos, PointerButton::Secondary, &mut t);
    assert!(
        matches!(app.interaction.pic_ctx_menu, Some((0, _))),
        "right-clicking floating picture must open pic_ctx_menu for picture 0"
    );
    assert!(
        app.interaction.ctx_menu.is_none(),
        "floating picture right-click must NOT fall through to cell context menu"
    );
    press_key(&ctx, &mut app, Key::Escape, &mut t);
    assert!(app.interaction.pic_ctx_menu.is_none());

    // 5) Remote/reorder reconciliation remaps image_viewer floating index, delete closes viewer, sheet switch clears both.
    app.open_image_viewer_for_floating(0, 1, 0);
    assert!(matches!(
        app.dialogs.data.image_viewer.as_ref().map(|v| &v.target),
        Some(ImageViewerTarget::Floating { index: 1, .. })
    ));
    let guard = app.capture_canvas_ui_before_remote_mutation(&[0], false, false, true);
    app.wb.sheet_mut(0).pictures.remove(0);
    app.reconcile_canvas_ui_after_remote_mutation(guard, None, true, false);
    assert!(
        matches!(
            app.dialogs.data.image_viewer.as_ref().map(|v| &v.target),
            Some(ImageViewerTarget::Floating { index: 0, .. })
        ),
        "reconcile must remap surviving floating picture index from 1 -> 0"
    );
    app.pic_delete(0);
    assert!(
        app.dialogs.data.image_viewer.is_none(),
        "deleting the currently viewed floating picture must close image_viewer"
    );

    // Sheet switch and doc switch clear image_viewer and pic_ctx_menu cleanly.
    app.dialogs.data.image_viewer = Some(Box::new(ImageViewerModal::new(
        app.doc_uid,
        ImageViewerTarget::Embedded {
            sheet: 0,
            row: 1,
            col: 1,
        },
        0,
    )));
    app.clear_canvas_focus_on_sheet_switch();
    assert!(app.dialogs.data.image_viewer.is_none());
    assert!(app.interaction.pic_ctx_menu.is_none());
}

/// The picture is far below the window, so the only textured mesh is the viewer's own.
#[test]
fn viewer_mirrors_flipped_pictures_like_the_sheet_does() {
    let _env = TestEnv::new("img-viewer-flip");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let png = make_png(40, 30, [30, 140, 220, 255]);
    app.wb.sheet_mut(0).pictures.push(Picture {
        rect: (400, 1, 405, 3),
        part: sheetcore::pic_write::memory_part(&png, "png"),
        data: Some(Arc::new(png)),
        ext: "png".into(),
        name: "翻转图".into(),
        crop: [0.25, 0.0, 0.0, 0.0],
        flip_h: true,
        ..Default::default()
    });
    app.open_image_viewer_for_floating(0, 0, 0);

    let mut time = 1.0;
    let mut frame = |app: &mut SheetApp| {
        time += 0.05;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            time: Some(time),
            ..Default::default()
        };
        let mut host = eframe::Frame::_new_kittest();
        let out = ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut host));
        out.shapes.into_iter().find_map(|s| match s.shape {
            egui::Shape::Mesh(m) if m.vertices.len() == 4 && m.texture_id != egui::TextureId::default() => {
                Some(m.vertices.iter().map(|v| v.uv).collect::<Vec<_>>())
            }
            _ => None,
        })
    };
    let start = std::time::Instant::now();
    let uv = loop {
        if let Some(uv) = frame(&mut app) {
            break uv;
        }
        assert!(start.elapsed().as_secs() < 20, "the viewer never showed the picture");
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let corners = [Pos2::new(1.0, 0.0), Pos2::new(0.25, 0.0), Pos2::new(0.25, 1.0), Pos2::new(1.0, 1.0)];
    assert_eq!(uv, corners, "left and right are swapped, the crop stays on the source's left");

    // "Original" shows the untouched file.
    app.dialogs.data.image_viewer.as_mut().unwrap().show_raw_uncropped = true;
    let whole = [Pos2::new(0.0, 0.0), Pos2::new(1.0, 0.0), Pos2::new(0.0, 1.0), Pos2::new(1.0, 1.0)];
    assert_eq!(frame(&mut app).unwrap(), whole, "no transform left to draw");
}

/// A phone stores a portrait photo lying on its side, with a note to turn it.
#[test]
fn portrait_photos_keep_their_proportions_in_cells_and_as_floating_pictures() {
    let _env = TestEnv::new("img-cell-portrait-photo");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    for i in 0..2 {
        app.wb.sheet_mut(0).cols.set(i, 200.0);
    }
    app.wb.sheet_mut(0).rows.set(0, 200.0);

    let photo = crate::image_cache::make_exif_jpeg_for_test(40, 20, 6);
    assert_eq!(super::decode_image_for_transcode(&photo, None).unwrap().width(), 20);
    let new = make_asset(photo, "新".into()).unwrap();
    assert_eq!((new.width, new.height), (20, 40));
    // Earlier versions wrote the size of the photo on its side.
    let mut old = make_asset(crate::image_cache::make_exif_jpeg_for_test(80, 40, 6), "旧".into()).unwrap();
    (old.width, old.height) = (80, 40);
    app.insert_cell_image_at((0, 0), new).unwrap();
    app.insert_cell_image_at((0, 1), old).unwrap();

    let start = std::time::Instant::now();
    let mut time = 1.0;
    let shown = loop {
        time += 0.05;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            time: Some(time),
            ..Default::default()
        };
        let mut host = eframe::Frame::_new_kittest();
        let out = ctx.run(input, |ctx| eframe::App::update(&mut *app, ctx, &mut host));
        let pictures: Vec<Rect> = out
            .shapes
            .into_iter()
            .filter_map(|s| match s.shape {
                egui::Shape::Mesh(m) if m.texture_id != egui::TextureId::default() => Some(m.calc_bounds()),
                _ => None,
            })
            .collect();
        let at = |col| pictures.iter().find(|r| r.contains(cell_center_screen(&app, 0, col))).copied();
        if let (Some(new), Some(old)) = (at(0), at(1)) {
            break [new, old];
        }
        assert!(start.elapsed().as_secs() < 20, "the cells never showed both photos");
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    for r in shown {
        assert!((r.height() / r.width() - 2.0).abs() < 0.02, "{r:?}");
    }

    assert_eq!(app.cell_image_to_floating(0, &[(0, 1)], true).unwrap(), 1);
    let sheet = app.wb.sheet(0);
    let pic = &sheet.pictures[0];
    let px = |emu: i64| emu as f32 / 9525.0;
    let w = sheet.cols.pos(pic.rect.3) + px(pic.off[2]) - sheet.cols.pos(pic.rect.1) - px(pic.off[0]);
    let h = sheet.rows.pos(pic.rect.2) + px(pic.off[3]) - sheet.rows.pos(pic.rect.0) - px(pic.off[1]);
    assert!((h / w - 2.0).abs() < 0.05, "{w} x {h}");
}
