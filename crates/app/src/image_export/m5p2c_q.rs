#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1362_original_webp_and_tiff_reach_pdf_after_xlsx_roundtrip() {
    use crate::test_env::TestEnv;
    use sheetcore::{Cell, Value, Workbook, pic::Picture};
    use std::{path::Path, sync::Arc};
    fn picdata(n: u8, kind: image::ImageFormat) -> Vec<u8> {
        let raw = image::RgbaImage::from_pixel(2, 2, image::Rgba([n, 45, 82, 255]));
        let mut buf = std::io::Cursor::new(Vec::<u8>::new());
        image::DynamicImage::ImageRgba8(raw)
            .write_to(&mut buf, kind)
            .unwrap();
        buf.into_inner()
    }
    fn text(v: &str) -> Cell {
        Cell {
            value: Value::text(v),
            formula: None,
        }
    }
    fn reload(path: &Path, w: &Workbook) -> Workbook {
        sheetcore::xlsx::save_atomic(path, w).unwrap();
        sheetcore::xlsx::load(path).unwrap()
    }
    fn font() -> sheetcore::pdf::Font {
        let defs = egui::FontDefinitions::default();
        let key = defs.families[&egui::FontFamily::Proportional].first().unwrap();
        sheetcore::pdf::Font::parse(defs.font_data[key].font.to_vec()).unwrap()
    }
    let e = TestEnv::new("qhimga_format");
    for (ext, raw) in [
        ("png", picdata(24, image::ImageFormat::Png)),
        ("webp", picdata(24, image::ImageFormat::WebP)),
        ("tiff", picdata(24, image::ImageFormat::Tiff)),
    ] {
        let mut w = Workbook::new_blank();
        let sh = w.sheet_mut(0);
        sh.set(0, 0, text("row"));
        sh.pictures.push(Picture {
            rect: (1, 0, 3, 2),
            ext: ext.into(),
            data: Some(Arc::new(raw.clone())),
            ..Default::default()
        });
        sh.pictures_dirty = true;
        let src = e.path(&format!("src{ext}.xlsx"));
        let w = reload(&src, &w);
        let pdf = e.path(&format!("{ext}.pdf"));
        let layout = sheetcore::print::paginate(w.sheet(0), &sheetcore::print::effective_page_setup(&w, 0));
        let ops = sheetcore::print::page_ops_with(&w, 0, &layout, 0, Some(&src));
        let count =
            sheetcore::print::export_pdf_pages_with_fonts(&w, 0, &pdf, font(), None, Some(&src), None).unwrap();
        let bytes = std::fs::read(&pdf).unwrap();
        let pdf_image_count = String::from_utf8_lossy(&bytes).matches("/Subtype /Image").count();

        assert_eq!(w.sheet(0).pictures.len(), 1);
        assert_eq!(ops.images.len(), 1);
        assert_eq!(count, 1);
        assert_eq!(pdf_image_count, 1, "{ext}");
        let (img, baked) =
            sheetcore::image_embed::make_with_crop("Q", "wrong", &raw, [0., 0., 0.5, 0.]).unwrap();
        assert_eq!((img.width, img.height, baked), (1, 2, true));
    }
    let mut w = Workbook::new_blank();
    let sh = w.sheet_mut(0);
    sh.set(0, 0, text("row"));
    sh.pictures.push(Picture {
        rect: (1, 0, 3, 2),
        ext: "webp".into(),
        data: Some(Arc::new(b"broken".to_vec())),
        ..Default::default()
    });
    let pdf = e.path("missing.pdf");
    let font = sheetcore::pdf::Font::parse_static(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf"
    )))
    .unwrap();
    sheetcore::print::export_pdf_pages_with_fonts(&w, 0, &pdf, font, None, None, None).unwrap();
    let bytes = std::fs::read(&pdf).unwrap();
    let read = sheetcore::pdf_import::inspect_pdf(&bytes, &Default::default(), &Default::default()).unwrap();
    assert!(
        read.preview_rows
            .into_iter()
            .flatten()
            .collect::<String>()
            .contains("图片无法解码")
    );
}

fn render_overlay(
    env: &crate::test_env::TestEnv,
    name: &str,
    angle: f32,
    opacity: u8,
    transparent: bool,
    shift: u32,
) -> image::RgbaImage {
    use crate::image_export::engine::{
        ClarityTier, ExportDestination, ImageExportConfig, ImageExportMode, ImageExportOutcome,
        ImageExportRequest, PaddingPreset, spawn_image_export,
    };
    use sheetcore::{Workbook, style::CellStyle, xlsx::SaveTarget};
    use std::sync::Arc;
    let mut wb = Workbook::new_blank();
    let fill = wb.styles.intern(CellStyle {
        fill: Some([10, 40, 200]),
        ..Default::default()
    });
    let sh = &mut wb.sheets[0];
    for c in 0..6 {
        sh.cols.set(c, 50.);
    }
    for r in 0..(15 + shift) {
        sh.rows.set(r, 20.);
        for c in 0..6 {
            if c != 2 && c != 3 {
                sh.set_style(r, c, fill);
            }
        }
    }
    let rects = vec![(0, 0, 14 + shift, 5)];
    let mut book = wb;
    let sh = &mut book.sheets[0];
    if name != "none" {
        let mut b = std::io::Cursor::new(vec![]);
        let src = image::RgbaImage::from_fn(200, 40, |x, _| {
            image::Rgba([240, 20, 60, if x >= 100 { 255 } else { opacity }])
        });
        image::DynamicImage::ImageRgba8(src)
            .write_to(&mut b, image::ImageFormat::Png)
            .unwrap();
        sh.pictures.push(sheetcore::pic::Picture {
            rect: (6 + shift, 1, 8 + shift, 5),
            rot_deg: angle,
            part: "xl/media/rect.png".into(),
            name: "Test".into(),
            ext: "png".into(),
            data: Some(Arc::new(b.into_inner())),
            ..Default::default()
        });
    }
    let mut cfg = ImageExportConfig::from_sheet(sh, ImageExportMode::SelectionImage);
    cfg.clarity = ClarityTier::X1;
    cfg.padding = PaddingPreset::None;
    cfg.show_gridlines = false;
    cfg.transparent_bg = transparent;
    let path = env.path(&format!("{name}{shift}.png"));
    let res = spawn_image_export(ImageExportRequest {
        doc_uid: 24,
        book,
        sheet_idx: 0,
        sel_rects: rects.clone(),
        needs_formula_refresh: false,
        config: cfg,
        dest: ExportDestination::SingleFile(SaveTarget::capture(&path).unwrap()),
        test_on_step: None,
    })
    .wait()
    .unwrap();
    let img = image::open(&path).unwrap().to_rgba8();

    assert!(matches!(res, ImageExportOutcome::SingleFile { .. }));
    img
}

#[test]
fn m5p2c_q_1553_png_alpha_composites_over_fill_instead_of_matte() {
    let env = crate::test_env::TestEnv::new("q-overlay-alpha");
    for (name, opacity, transparent) in [
        ("none", 0, false),
        ("full", 255, false),
        ("full-clear", 255, true),
        ("hole", 0, false),
        ("clear", 0, true),
        ("pink", 128, false),
        ("alpha", 128, true),
    ] {
        let img = render_overlay(&env, name, 0., opacity, transparent, 0);
        let at = |x, y| img.get_pixel(x, y).0;
        let [r, g, b, a] = at(80, 140);
        assert_eq!(a, 255);
        match opacity {
            0 => assert_eq!([r, g, b], [10, 40, 200], "{name}"),
            128 => assert!(
                r.abs_diff(125) < 3 && g.abs_diff(30) < 3 && b.abs_diff(130) < 3,
                "{name} {r} {g} {b}"
            ),
            _ => assert_eq!([r, g, b], [240, 20, 60]),
        }

        if name != "none" {
            assert_eq!(at(220, 140), [240, 20, 60, 255]);
            assert_eq!(at(175, 140), [240, 20, 60, 255]);
        }
        // The same left half spans a filled and an unfilled cell.
        let blank = at(115, 140);
        if transparent {
            assert_eq!(blank[3], opacity);
            if opacity > 0 {
                assert!(
                    blank[0].abs_diff(240) <= 2 && blank[1].abs_diff(20) <= 2 && blank[2].abs_diff(60) <= 2,
                    "{name} {blank:?}"
                );
            }
        } else {
            assert_eq!(blank[3], 255);
            for (channel, source) in blank[..3].iter().zip([240, 20, 60]) {
                let expected = (source * u32::from(opacity) + 255 * u32::from(255 - opacity) + 127) / 255;
                assert!(channel.abs_diff(expected as u8) <= 1, "{name} {blank:?}");
            }
        }
    }
}

#[test]
fn m5p2c_q_1556_png_output_rotates_full_picture_and_corners() {
    let env = crate::test_env::TestEnv::new("q-overlay-turn");
    for shift in [0, 96] {
        for (name, angle) in [
            ("full", 0.),
            ("thirty", 30.),
            ("sixty", 60.),
            ("ninety", 90.),
            ("thirtyneg", -30.),
        ] {
            let img = render_overlay(&env, name, angle, 255, false, shift);
            let mut bb = (u32::MAX, u32::MAX, 0u32, 0u32);
            for (x, y, p) in img.enumerate_pixels() {
                if p[0] > 200 && p[1] < 40 && p[2] < 90 {
                    bb = (bb.0.min(x), bb.1.min(y), bb.2.max(x), bb.3.max(y));
                }
            }
            let at = |x, y| img.get_pixel(x, y).0;

            let theta = f32::to_radians(angle);
            let ideal_w = 200. * theta.cos().abs() + 40. * theta.sin().abs();
            let ideal_h = 40. * theta.cos().abs() + 200. * theta.sin().abs();
            assert!(bb.0 <= bb.2 && bb.1 <= bb.3);
            assert!(
                ((bb.2 - bb.0 + 1) as f32 - ideal_w).abs() < 4.
                    && ((bb.3 - bb.1 + 1) as f32 - ideal_h).abs() < 4.,
                "{angle} {bb:?}"
            );
            if angle.abs() == 30. {
                assert_eq!(at(219, 180 + shift * 20)[0] > 200, angle > 0.);
            }

            if shift > 0 {
                let boundary = crate::native_print::RASTER_BAND_HEIGHT_PX;
                assert!(bb.1 < boundary && bb.3 > boundary);
                for y in (boundary - 1)..=boundary {
                    assert_eq!(at(150, y), [240, 20, 60, 255], "{angle} {y}");
                }
            }
        }
    }
}
