//! A picture goes into a cell looking the way it did and comes back with everything it had.

use std::sync::Arc;

use eframe::egui;
use image::{Rgb, RgbImage, Rgba, RgbaImage};
use sheetcore::image_batch::{
    AnchorPolicy, ConvertDirection, ConvertOptions, EmbeddedConvertScope, ExportFormat,
    ExportOptions, ExportScope, ExportSourceFilter, FloatingConvertScope,
    plan_embedded_to_floating, plan_floating_to_embedded, plan_image_export,
};
use sheetcore::model::Sheet;
use sheetcore::pic::{Picture, PicturePlacement};
use sheetcore::picture_origin::{self, PictureOrigin};
use sheetcore::textbox::AnchorEditAs;

use super::float_embed::{embed, float};
use super::worker::{SheetCommitStamp, spawn_convert_prepare_job, spawn_export_run_job};
use crate::SheetApp;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;

const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 160, 0, 255];
const MB: usize = 1024 * 1024;

fn file(img: &image::DynamicImage, format: image::ImageFormat) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, format).unwrap();
    out.into_inner()
}

/// Green on the left quarter, then red, then blue on the right half.
fn banner() -> image::DynamicImage {
    let color = |x| if x < 20 { GREEN } else if x < 40 { RED } else { BLUE };
    RgbaImage::from_fn(80, 40, |x, _| Rgba(color(x))).into()
}

fn picture(bytes: Vec<u8>, ext: &str) -> Picture {
    Picture {
        rect: (3, 2, 6, 4),
        off: [30_000, 20_000, 40_000, 50_000],
        placement: PicturePlacement::TwoCell { edit_as: AnchorEditAs::OneCell },
        part: sheetcore::pic_write::memory_part(&bytes, ext),
        data: Some(Arc::new(bytes)),
        ext: ext.into(),
        name: "发票".into(),
        ..Picture::default()
    }
}

fn assert_same(got: &Picture, want: &Picture) {
    assert_eq!(got.rect, want.rect);
    assert!(got.off.iter().zip(&want.off).all(|(a, b)| (a - b).abs() <= 2), "{:?} {:?}", got.off, want.off);
    let settings = |p: &Picture| (p.placement, p.rot_deg, p.flip_h, p.flip_v, p.crop, p.ext.clone(), p.name.clone());
    assert_eq!(settings(got), settings(want));
    if let (Some(got), Some(want)) = (&got.data, &want.data) {
        assert!(got == want, "the original file, byte for byte");
    }
}

fn reopen(env: &TestEnv, app: &SheetApp, name: &str) -> SheetApp {
    let path = env.path(name);
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let mut next = SheetApp::new_with_context(&egui::Context::default(), None);
    next.wb = sheetcore::xlsx::load(&path).unwrap();
    *next
}

#[test]
fn embedding_and_floating_again_keeps_every_setting_through_save_undo_and_redo() {
    let env = TestEnv::new("img-float-embed");
    let png = file(&banner(), image::ImageFormat::Png);
    let fixed = PicturePlacement::OneCell { width_emu: 1_500_003, height_emu: 700_001 };
    let cases = [
        // Only a size of its own.
        picture(png.clone(), "png"),
        Picture { crop: [0.25, 0.0, 0.0, 0.5], ..picture(png.clone(), "png") },
        Picture { rot_deg: 90.0, flip_h: true, ..picture(png.clone(), "png") },
        Picture { rot_deg: 270.0, flip_v: true, placement: fixed, ..picture(png.clone(), "png") },
        Picture { rot_deg: 33.3, crop: [0.25, 0.1, 0.05, 0.0], ..picture(png, "png") },
        Picture { rot_deg: 12.0, ..picture(file(&image::DynamicImage::ImageRgb8(RgbImage::from_pixel(60, 40, Rgb([200, 90, 20]))), image::ImageFormat::Jpeg), "jpeg") },
    ];
    // Opened from a file, because a new workbook gets other default row heights once it is saved.
    let mut blank = SheetApp::new_with_context(&egui::Context::default(), None);
    blank.wb.sheet_mut(0).cols.set(3, 133.0);
    let blank = reopen(&env, &blank, "blank.xlsx");
    for (i, mut pic) in cases.into_iter().enumerate() {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb = blank.wb.clone();
        // Low enough to be wholly on the sheet when turned. A file cannot say anything else.
        (pic.rect.0, pic.rect.2) = (pic.rect.0 + 10, pic.rect.2 + 10);
        pic.reconcile_rect_for_sheet(app.wb.sheet(0));
        app.wb.sheet_mut(0).pictures.push(pic.clone());
        app.wb.sheet_mut(0).pictures_dirty = true;
        // The one its upper left corner is in as shown, also when it is turned.
        let (row, col, _, _) = pic.shown_cells(app.wb.sheet(0));

        app.pic_embed_in_cell(0);
        assert!(app.wb.sheet(0).pictures.is_empty(), "{}", app.status);
        assert!(!app.status.contains("未能"), "{}", app.status);

        // The cell picture carries everything through a file.
        let mut app = reopen(&env, &app, &format!("embedded{i}.xlsx"));
        assert_eq!(app.cell_image_to_floating(0, &[(row, col)], true).unwrap(), 1);
        assert_same(&app.wb.sheet(0).pictures[0], &pic);
        assert!(app.wb.cell_images.is_empty());

        assert!(app.apply_undo(false), "{}", app.status);
        assert!(app.wb.sheet(0).pictures.is_empty());
        assert!(app.wb.sheet(0).formula_of(row, col).unwrap().contains("DISPIMG"));
        assert!(app.apply_undo(true), "{}", app.status);
        assert_same(&app.wb.sheet(0).pictures[0], &pic);

        // And the floating picture is an ordinary one again.
        let mut app = reopen(&env, &app, &format!("floating{i}.xlsx"));
        let sheet = app.wb.sheet(0);
        assert_same(&sheet.pictures[0], &pic);
        let stored = app.wb.read_picture_bytes(&sheet.pictures[0]).unwrap();
        assert_eq!(&stored, &**pic.data.as_ref().unwrap());

        // A copy taken out leaves the cell as it is.
        app.pic_embed_in_cell(0);
        assert_eq!(app.cell_image_to_floating(0, &[(row, col)], false).unwrap(), 1);
        assert_same(&app.wb.sheet(0).pictures[0], &pic);
        assert!(app.wb.sheet(0).formula_of(row, col).is_some());
    }
}

#[test]
fn batch_conversion_restores_or_fits_and_follows_moved_cells() {
    let _env = TestEnv::new("img-float-embed-batch");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let png = file(&banner(), image::ImageFormat::Png);
    let pics: Vec<Picture> = [(1, 0.0), (10, 90.0), (20, 30.0)]
        .map(|(row, rot_deg)| Picture {
            rect: (row, 1, row + 4, 3),
            rot_deg,
            crop: [0.25, 0.0, 0.0, 0.0],
            ..picture(png.clone(), "png")
        })
        .into();
    app.wb.sheet_mut(0).pictures = pics.clone();
    let convert = |app: &mut SheetApp, opts: ConvertOptions| {
        let plan = match opts.direction {
            ConvertDirection::FloatingToEmbedded => plan_floating_to_embedded(&app.wb, 0, &[], &[], &opts),
            ConvertDirection::EmbeddedToFloating => plan_embedded_to_floating(&app.wb, 0, &[], &opts),
        };
        let stamp = SheetCommitStamp::capture(app.doc_uid, app.workspace.wb_epoch, &app.wb, 0).unwrap();
        let prepared = spawn_convert_prepare_job(&app.wb, stamp, &plan, opts, false).wait().unwrap();
        app.commit_prepared_convert_images(prepared).unwrap();
    };
    let embed_all = ConvertOptions { floating_scope: FloatingConvertScope::EntireSheet, ..Default::default() };
    let float_all = ConvertOptions {
        direction: ConvertDirection::EmbeddedToFloating,
        embedded_scope: EmbeddedConvertScope::EntireSheet,
        ..Default::default()
    };
    for anchor_policy in [AnchorPolicy::TopLeft, AnchorPolicy::Center] {
        convert(&mut app, ConvertOptions { anchor_policy, ..embed_all.clone() });
        assert_eq!(app.wb.cell_images.len(), 3);
        convert(&mut app, float_all.clone());
        let got = &app.wb.sheet(0).pictures;
        assert_eq!(got.len(), 3);
        for want in &pics {
            assert_same(got.iter().find(|p| p.rot_deg == want.rot_deg).unwrap(), want);
        }
    }

    // Showing the whole file in the cell does not lose the settings either.
    convert(&mut app, ConvertOptions { bake_transform: false, ..embed_all.clone() });
    for asset in app.wb.cell_images.values() {
        assert_eq!((asset.width, asset.height), (80, 40));
    }
    // On request they float inside their cells, still cropped and turned.
    convert(&mut app, ConvertOptions { fit_to_cell_bounds: true, ..float_all });
    let sheet = app.wb.sheet(0);
    for pic in &sheet.pictures {
        assert_eq!(pic.crop, [0.25, 0.0, 0.0, 0.0]);
        let origin = PictureOrigin::of(sheet, pic, (pic.rect.0, 1));
        let (w, h) = origin.rotated_size_emu();
        let cell = (sheet.cols.size(1) * 9525.0, sheet.rows.size(pic.rect.0) * 9525.0);
        assert!(w as f32 <= cell.0 && h as f32 <= cell.1, "{w}x{h} in {cell:?}");
    }
}

#[test]
fn cells_show_the_picture_as_it_was_on_the_sheet() {
    let sheet = Sheet::new("S");
    let png = file(&banner(), image::ImageFormat::Png);
    let show = |pic: &Picture| {
        let origin = PictureOrigin::of(&sheet, pic, (3, 2));
        let asset = embed(pic.data.as_ref().unwrap(), &origin, "图".into(), true, 32 * MB).unwrap().asset;
        let img = super::decode_image_for_transcode(&asset.data, None).unwrap().to_rgba8();
        (asset, img)
    };
    let at = |img: &RgbaImage, x: f32, y: f32| {
        img.get_pixel((x * img.width() as f32) as u32, (y * img.height() as f32) as u32).0
    };
    let size = |w: i64, h: i64| PicturePlacement::OneCell { width_emu: w * 9525, height_emu: h * 9525 };

    // A frame stretched to other proportions: the pixels stay, the size says how to draw them.
    let (asset, img) = show(&Picture { placement: size(100, 200), ..picture(png.clone(), "png") });
    assert_eq!((asset.width, asset.height, img.width(), img.height()), (80, 160, 80, 40));
    // Cropped to red and blue, mirrored, then turned a quarter clockwise: blue on top.
    let (asset, img) = show(&Picture {
        crop: [0.25, 0.0, 0.0, 0.0],
        flip_h: true,
        rot_deg: 90.0,
        placement: size(300, 200),
        ..picture(png.clone(), "png")
    });
    assert_eq!((asset.width, asset.height), (40, 60));
    assert_eq!([at(&img, 0.5, 0.05), at(&img, 0.5, 0.95)], [BLUE, RED]);
    // Turned by 30 degrees: the left end goes up, and the corners are see-through.
    let (asset, img) = show(&Picture { rot_deg: 30.0, placement: size(400, 200), ..picture(png.clone(), "png") });
    let ratio = asset.width as f64 / asset.height as f64;
    let (sin, cos) = 30f64.to_radians().sin_cos();
    assert!((ratio - (2.0 * cos + sin) / (2.0 * sin + cos)).abs() < 0.02, "{ratio}");
    assert_eq!((img.width(), img.height()), (asset.width, asset.height));
    assert_eq!([at(&img, 0.02, 0.02)[3], at(&img, 0.98, 0.02)[3], at(&img, 0.98, 0.98)[3]], [0; 3]);
    assert_eq!([at(&img, 0.17, 0.25), at(&img, 0.4, 0.4), at(&img, 0.8, 0.7)], [GREEN, RED, BLUE]);

    // A sideways photo, cropped the way it is seen: its red corner is at the top right.
    let photo = crate::image_cache::make_exif_jpeg_for_test(80, 40, 6);
    let turned = Picture { crop: [0.5, 0.0, 0.0, 0.5], placement: size(100, 200), ..picture(photo.clone(), "jpeg") };
    let (asset, img) = show(&turned);
    assert_eq!((asset.ext.as_str(), asset.width, asset.height), ("jpeg", 20, 40));
    let [r, _, b, _] = at(&img, 0.5, 0.5);
    assert!(r > 200 && b < 80);
    let back = float(&sheet, (3, 2), &asset, false).unwrap();
    assert_eq!(**back.data.as_ref().unwrap(), photo);
    // Stretched to exactly swapped proportions, it must not be mistaken for an older file.
    let lying = file(&banner().to_rgb8().into(), image::ImageFormat::Jpeg);
    let (asset, _) = show(&Picture { placement: size(100, 200), ..picture(lying, "jpeg") });
    assert_eq!(super::upright_size(&asset, None), (asset.width, asset.height));
}

#[test]
fn all_picture_formats_and_large_originals_come_back() {
    let sheet = Sheet::new("S");
    // Noise, so that the file is several megabytes and needs many JPEG segments.
    let mut seed = 7u32;
    let noise = RgbImage::from_fn(1300, 900, |_, _| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [_, r, g, b] = seed.to_be_bytes();
        Rgb([r, g, b])
    });
    let noise = image::DynamicImage::from(noise);
    let jpeg = {
        let mut out = Vec::new();
        noise.write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 98)).unwrap();
        out
    };
    assert!(jpeg.len() > MB);
    let png = file(&noise, image::ImageFormat::Png);
    let files = [
        (png, "png"),
        (jpeg, "jpeg"),
        (file(&banner(), image::ImageFormat::Gif), "gif"),
        (file(&banner().to_rgb8().into(), image::ImageFormat::Bmp), "bmp"),
    ];
    for (bytes, ext) in files {
        for (rot_deg, crop) in [(0.0, [0.0; 4]), (180.0, [0.1; 4]), (10.0, [0.0; 4])] {
            let pic = Picture { rot_deg, crop, ..picture(bytes.clone(), ext) };
            let origin = PictureOrigin::of(&sheet, &pic, (3, 2));
            let embedded = embed(&bytes, &origin, "发票".into(), true, 32 * MB).unwrap();
            assert!(!embedded.original_lost);
            let asset = embedded.asset;
            super::check_shared_asset(&asset).unwrap();
            assert_eq!(picture_origin::read(&asset.data).unwrap().origin, origin);
            let back = float(&sheet, (3, 2), &asset, false).unwrap();
            if ext == "bmp" {
                // Kept without loss in a format that has room for the settings.
                assert_eq!(back.ext, "png");
                let decode = |b: &[u8]| image::load_from_memory(b).unwrap().to_rgba8();
                assert_eq!(decode(back.data.as_ref().unwrap()), decode(&bytes));
            } else {
                assert_same(&back, &pic);
            }
            // Embedding what came back gives the same cell picture.
            let again = embed(back.data.as_ref().unwrap(), &origin, "发票".into(), true, 32 * MB).unwrap();
            assert!(again.asset.data == asset.data);
        }
    }
}

#[test]
fn a_picture_too_large_to_keep_floats_again_as_it_looks() {
    let sheet = Sheet::new("S");
    let png = file(&banner(), image::ImageFormat::Png);
    let pic = Picture { rot_deg: 90.0, crop: [0.25, 0.0, 0.0, 0.0], ..picture(png.clone(), "png") };
    let origin = PictureOrigin::of(&sheet, &pic, (3, 2));
    let whole = embed(&png, &origin, "图".into(), true, MB).unwrap();
    let limit = whole.asset.data.len() - 1;
    let small = embed(&png, &origin, "图".into(), true, limit).unwrap();
    assert!(!whole.original_lost && small.original_lost);
    assert!(small.asset.data.len() <= limit);
    assert_eq!((small.asset.width, small.asset.height), (whole.asset.width, whole.asset.height));
    // The same box on the sheet, with the crop and rotation in the pixels.
    let back = float(&sheet, (3, 2), &small.asset, false).unwrap();
    assert_eq!((back.rot_deg, back.crop), (0.0, [0.0; 4]));
    let got = PictureOrigin::of(&sheet, &back, (3, 2));
    assert!((got.width_emu - origin.height_emu).abs() <= 2 && (got.height_emu - origin.width_emu).abs() <= 2);
    let img = image::load_from_memory(back.data.as_ref().unwrap()).unwrap();
    assert_eq!((img.width(), img.height()), (40, 60));
}

#[test]
fn pictures_taken_out_of_the_workbook_do_not_carry_the_cropped_part() {
    let env = TestEnv::new("img-float-embed-export");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let jpeg = file(&banner().to_rgb8().into(), image::ImageFormat::Jpeg);
    for (row, bytes, ext) in [(1, file(&banner(), image::ImageFormat::Png), "png"), (10, jpeg, "jpeg")] {
        let pic = Picture { rect: (row, 1, row + 3, 3), crop: [0.5, 0.0, 0.0, 0.0], ..picture(bytes, ext) };
        app.wb.sheet_mut(0).pictures.push(pic);
        app.pic_embed_in_cell(0);
    }
    assert_eq!(app.wb.cell_images.len(), 2);
    let assert_clean = |bytes: &[u8]| {
        assert!(matches!(picture_origin::strip(bytes), std::borrow::Cow::Borrowed(_)));
        assert!(!bytes.windows(9).any(|w| w == b"width_emu"), "no settings, and no original after them");
    };

    let out = env.path("out");
    for format in [ExportFormat::Original, ExportFormat::Png, ExportFormat::Jpeg] {
        let opts = ExportOptions {
            scope: ExportScope::CurrentSheet,
            source_filter: ExportSourceFilter::Both,
            naming_cols: Vec::new(),
            separator: "_".into(),
            floating_anchor: AnchorPolicy::TopLeft,
            format,
            jpeg_quality: 85,
            output_dir: out.clone(),
            avoid_existing_overwrite: true,
        };
        let plan = plan_image_export(&app.wb, 0, &[], &Default::default(), &opts);
        let report = spawn_export_run_job(&app.wb, plan, opts).wait().unwrap();
        assert_eq!((report.exported_count, report.failed_items.len()), (2, 0));
    }
    for (i, asset) in app.wb.cell_images.values().enumerate() {
        assert!(picture_origin::read(&asset.data).is_some());
        super::save_single_image_to_path(&asset.data, &asset.ext, &out.join(format!("single{i}.{}", asset.ext))).unwrap();
    }
    let files: Vec<_> = std::fs::read_dir(&out).unwrap().flatten().collect();
    assert_eq!(files.len(), 8);
    for entry in files {
        let bytes = std::fs::read(entry.path()).unwrap();
        assert_clean(&bytes);
        assert!(image::load_from_memory(&bytes).is_ok());
    }

    let pdf = env.path("out.pdf");
    let font = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf");
    sheetcore::print::export_pdf(&app.wb, 0, &pdf, &font).unwrap();
    assert_clean(&std::fs::read(&pdf).unwrap());
}

#[test]
fn slimming_a_cell_picture_keeps_its_way_back() {
    let sheet = Sheet::new("S");
    let photo = RgbImage::from_fn(900, 600, |x, y| Rgb([(x / 4) as u8, (y / 3) as u8, (x * y / 2048) as u8]));
    let png = file(&photo.into(), image::ImageFormat::Png);
    let pic = Picture { rot_deg: 90.0, crop: [0.25, 0.0, 0.0, 0.0], ..picture(png, "png") };
    let origin = PictureOrigin::of(&sheet, &pic, (3, 2));
    let asset = embed(pic.data.as_ref().unwrap(), &origin, "图".into(), true, 32 * MB).unwrap().asset;
    let slim = |max_dim| {
        let size = Some((asset.width, asset.height));
        crate::wb_slimmer::worker::compress_cell_image_bytes(&asset.data, &asset.ext, max_dim, 75, size)
    };
    let (data, ext, width, height) = slim(300).unwrap();
    assert!(data.len() < asset.data.len());
    assert_eq!((width, height), (asset.width, asset.height));
    let small = sheetcore::cell_images::CellImage { data: Arc::new(data), ext, width, height, ..asset.clone() };
    super::check_shared_asset(&small).unwrap();
    let back = float(&sheet, (3, 2), &small, false).unwrap();
    assert_eq!((back.rect, back.off, back.rot_deg, back.crop), (pic.rect, pic.off, pic.rot_deg, pic.crop));
    let img = image::load_from_memory(back.data.as_ref().unwrap()).unwrap();
    assert_eq!((img.width(), img.height()), (300, 200), "the whole picture, made smaller");
}

#[test]
fn room_members_keep_every_setting_and_agree_on_conflicts() {
    let env = TestEnv::new("img-float-embed-room");
    let png = file(&banner(), image::ImageFormat::Png);
    let pic = Picture {
        rot_deg: 33.3,
        flip_h: true,
        crop: [0.25, 0.1, 0.0, 0.0],
        ..picture(png.clone(), "png")
    };
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheet_mut(0).pictures.push(pic.clone());
        wb.sheet_mut(0).pictures_dirty = true;
    });
    let embedded = |a: &SheetApp| {
        a.wb.sheet(0).pictures.is_empty() && a.wb.sheet(0).formula_of(3, 2).is_some() && a.wb.cell_images.len() == 1
    };
    let floating = |a: &SheetApp| {
        a.wb.sheet(0).pictures.len() == 1 && a.wb.sheet(0).get(3, 2).is_none_or(|c| c.formula.is_none())
    };

    // One member puts the picture into a cell, the other takes it out again.
    guest.pic_embed_in_cell(0);
    until(&mut host, &mut guest, |h, g| embedded(h) && embedded(g));
    host.cell_image_to_floating(0, &[(3, 2)], true).unwrap();
    until(&mut host, &mut guest, |h, g| floating(h) && floating(g));
    for app in [&host, &guest] {
        let got = &app.wb.sheet(0).pictures[0];
        assert_same(got, &pic);
        assert_eq!(app.wb.read_picture_bytes(got).unwrap(), png);
        assert!(app.wb.cell_images.is_empty());
    }
    assert!(host.apply_undo(false), "{}", host.status);
    until(&mut host, &mut guest, |h, g| embedded(h) && embedded(g));
    assert!(host.apply_undo(true), "{}", host.status);
    until(&mut host, &mut guest, |h, g| floating(h) && floating(g));
    assert_same(&guest.wb.sheet(0).pictures[0], &pic);

    // Somebody has written into the emptied cell since: undo leaves everything as it is.
    let write = |app: &mut SheetApp, text: &str| {
        app.sel = (3, 2);
        app.sel_end = (3, 2);
        app.begin_edit(Some(text.into()));
        assert!(app.commit_edit(None), "{}", app.status);
    };
    let text = |a: &SheetApp| a.wb.sheet(0).value(3, 2).display();
    write(&mut guest, "已核对");
    until(&mut host, &mut guest, |h, g| text(h) == "已核对" && text(g) == "已核对");
    host.apply_undo(false);
    until(&mut host, &mut guest, |h, _| !h.net.as_ref().unwrap().pending_structure());
    assert!(floating(&host) && floating(&guest), "{}", host.status);
    assert_eq!((text(&host).as_str(), text(&guest).as_str()), ("已核对", "已核对"));

    // The cell is overwritten while the request is on its way: refused as a whole.
    host.clear_canvas_focus();
    write(&mut guest, "");
    until(&mut host, &mut guest, |h, g| text(h).is_empty() && text(g).is_empty());
    guest.pic_embed_in_cell(0);
    until(&mut host, &mut guest, |h, g| embedded(h) && embedded(g));
    write(&mut host, "占用");
    guest.cell_image_to_floating(0, &[(3, 2)], true).unwrap();
    until(&mut host, &mut guest, |h, g| {
        text(h) == "占用" && text(g) == "占用" && !g.net.as_ref().unwrap().pending_structure()
    });
    assert!(host.wb.sheet(0).pictures.is_empty() && guest.wb.sheet(0).pictures.is_empty());

    // Someone is typing in the cell, or the sheet is protected: refused before anything is sent.
    assert!(host.apply_undo(false), "{}", host.status);
    until(&mut host, &mut guest, |h, g| embedded(h) && embedded(g));
    host.begin_edit(Some("输入中".into()));
    until(&mut host, &mut guest, |_, g| g.doc.collab.locks.is_locked_by_other(0, 3, 2, 2));
    assert!(guest.cell_image_to_floating(0, &[(3, 2)], true).is_err());
    host.cancel_edit();
    until(&mut host, &mut guest, |_, g| !g.doc.collab.locks.is_locked_by_other(0, 3, 2, 2));
    guest.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::new_with_password(""));
    assert!(guest.cell_image_to_floating(0, &[(3, 2)], true).is_err());
    guest.wb.sheet_mut(0).protection = None;
    assert!(embedded(&host) && embedded(&guest));

    // What the room agreed on is what the file holds.
    guest.cell_image_to_floating(0, &[(3, 2)], true).unwrap();
    until(&mut host, &mut guest, |h, g| floating(h) && floating(g));
    let saved = reopen(&env, &host, "room.xlsx");
    assert_same(&saved.wb.sheet(0).pictures[0], &pic);
    assert!(saved.wb.cell_images.is_empty() && saved.wb.sheet(0).formula_of(3, 2).is_none());
}
