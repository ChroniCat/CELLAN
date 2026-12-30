#![cfg(test)]

use super::*;
use crate::test_env::{FixtureSheets as _, TestEnv};

#[test]
fn m4_1450_summary_is_selectable_in_preview_native_print_and_pdf() {
    let env = TestEnv::new("m4-1450");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = crate::document_tests::app();
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.print_studio.printers_requested = true;
    let sh = a.wb.fixture_sheet_mut(0);
    sh.set(
        0,
        0,
        sheetcore::Cell {
            value: sheetcore::Value::Number(735.),
            formula: None,
        },
    );
    sh.notes.insert(
        sheetcore::CellRef::new(0, 0),
        sheetcore::notes::Note {
            r: 0,
            c: 0,
            text: "Margin42".into(),
            author: "Tester".into(),
        },
    );
    sh.page.print_comments = 1;
    sh.page.replace_print_area(Some((0, 0, 2, 2)));
    let (_, eff) = a.current_studio_effective_setup();
    let (_, note, total) = a.cached_preview_layout_and_ops(&eff, 1);
    assert_eq!(total, 2);
    let is_note = |out: &Out| out.texts.iter().any(|t| t.text.contains("Margin42"));
    assert!(is_note(&note));
    for (range, custom, want) in [
        (0, "", vec![false, true]),
        (1, "", vec![true]),
        (2, "2", vec![true]),
    ] {
        let plan = build_native_print_plan(&a.wb, 0, 0, &[], range, 1, 1, 1, custom, true).unwrap();
        let native: Vec<_> = NativePrintPageStream::new(&a.wb, plan.sheets)
            .map(|p| is_note(&p.unwrap().out))
            .collect();
        assert_eq!(native, want);
        a.dialogs.page_setup.print_range = range;
        a.dialogs.page_setup.preview_page = 1;
        a.print_studio.page_range_text = custom.into();
        let path = env.path(&format!("summary{range}.pdf"));
        a.export_pdf_from_studio_to(&path);
        let report = sheetcore::pdf_import::inspect_pdf(
            &std::fs::read(path).unwrap(),
            &Default::default(),
            &Default::default(),
        )
        .unwrap();
        assert_eq!(report.total_pages, want.len());
        let found: Vec<_> = report
            .pages
            .iter()
            .map(|p| p.rows.iter().flatten().any(|t| t.contains("Margin42")))
            .collect();
        assert_eq!(found, want);
    }
    let other = [(1, 1, 2, 2)];
    assert!(build_native_print_plan(&a.wb, 0, 2, &other, 2, 0, 2, 2, "2", true).is_err());
}

#[test]
fn m4_1450_batch_images_export_the_summary_page_alone() {
    use crate::image_export::engine::{
        ClarityTier, ExportDestination, ImageExportConfig, ImageExportMode, ImageExportOutcome,
        ImageExportRequest, build_batch_plan, spawn_image_export,
    };
    let env = TestEnv::new("m4-1450-images");
    let mut book = sheetcore::Workbook::new_blank();
    let sh = book.fixture_sheet_mut(0);
    sh.page.print_comments = 1;
    sh.page.replace_print_area(Some((0, 0, 0, 0)));
    sh.notes.insert(
        sheetcore::CellRef::new(0, 0),
        sheetcore::notes::Note {
            r: 0,
            c: 0,
            text: "Margin42".into(),
            author: "Tester".into(),
        },
    );
    let mut config = ImageExportConfig::from_sheet(sh, ImageExportMode::BatchPages);
    config.clarity = ClarityTier::X1;
    config.batch_name_template = "note-{page}".into();
    assert_eq!(build_batch_plan(&book, 0, &config).unwrap().total_pages, 2);
    config.batch_page_range = "3".into();
    assert!(build_batch_plan(&book, 0, &config).is_err());
    config.batch_page_range = "2".into();
    let plan = build_batch_plan(&book, 0, &config).unwrap();
    assert_eq!(plan.total_pages, 1);
    let only = &plan.sheets[0];
    assert_eq!(only.page_indices, [1]);
    let out = sheetcore::print::SheetPageRenderer::new(&book, 0).page_ops(&only.layout, 1, None);
    assert!(out.texts.iter().any(|t| t.text.contains("Margin42")));
    let dir = env.path("output");
    std::fs::create_dir(&dir).unwrap();
    let result = spawn_image_export(ImageExportRequest {
        doc_uid: 1,
        book,
        sheet_idx: 0,
        sel_rects: vec![(0, 0, 0, 0)],
        needs_formula_refresh: false,
        config,
        dest: ExportDestination::BatchFolder(dir),
        test_on_step: None,
    })
    .wait()
    .unwrap();
    let ImageExportOutcome::BatchFolder { folder, files, .. } = result else {
        panic!("expected one exported summary page");
    };
    assert_eq!(files, 1);
    assert!(image::open(folder.join("note-2.png")).is_ok());
}

#[test]
fn m4_1465_page_setup_clamps_both_ends_after_fit_to_one_page() {
    let env = TestEnv::new("m4-1465");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = crate::document_tests::app();
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.print_studio.printers_requested = true;
    let sh = a.wb.fixture_sheet_mut(0);
    for r in 0..210 {
        sh.set(
            r,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number((r + 1) as f64),
                formula: None,
            },
        );
    }
    let (_, setup) = a.current_studio_effective_setup();
    assert_eq!(a.cached_preview_layout_and_ops(&setup, 0).2, 4);
    a.dialogs.page_setup.print_range = 2;
    a.dialogs.page_setup.print_from = 3;
    a.dialogs.page_setup.print_to = 4;
    a.open_page_setup();
    assert_eq!(
        (
            a.dialogs.page_setup.print_from,
            a.dialogs.page_setup.print_to
        ),
        (3, 4)
    );
    a.cancel_page_setup();
    a.set_page(|p| {
        p.fit_to_page = true;
        p.fit_width = 1;
        p.fit_height = 1;
    });
    let (_, setup) = a.current_studio_effective_setup();
    assert_eq!(a.cached_preview_layout_and_ops(&setup, 0).2, 1);
    a.open_page_setup();
    assert_eq!(
        (
            a.dialogs.page_setup.print_from,
            a.dialogs.page_setup.print_to
        ),
        (1, 1)
    );
    a.cancel_page_setup();
    assert!(!a.dialogs.page_setup.page_setup_open);
}

#[test]
fn m4_1256_native_pages_show_only_the_requested_half_of_a_picture() {
    let env = TestEnv::new("m4-1256");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = crate::document_tests::app();
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.print_studio.printers_requested = true;
    let image = image::RgbImage::from_fn(64, 64, |_, y| {
        if y < 32 {
            image::Rgb([255, 0, 0])
        } else {
            image::Rgb([0, 0, 255])
        }
    });
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let sh = a.wb.fixture_sheet_mut(0);
    sh.page.replace_print_area(Some((0, 0, 19, 2)));
    sh.page.row_breaks = vec![10];
    sh.pictures.push(sheetcore::pic::Picture {
        rect: (7, 0, 13, 1),
        part: "xl/media/cross.png".into(),
        data: Some(std::sync::Arc::new(png.into_inner())),
        ..Default::default()
    });
    let (_, setup) = a.current_studio_effective_setup();
    for i in 0..2 {
        let (layout, ops, total) = a.cached_preview_layout_and_ops(&setup, i);
        assert_eq!(total, 2);
        let (pw, ph) = layout.page_size;
        assert_eq!(ops.images.len(), 1);
        let (x, y, w, h, ..) = ops.images[0];
        let png = native_print::render_out_to_png_bytes(pw, ph, 96, &ops).unwrap();
        let raster = image::load_from_memory(&png).unwrap().to_rgb8();
        let sample = |frac: f32| {
            let u = ((x + w * 0.5) * 96. / 72.) as u32;
            let v = ((ph - y - h * frac) * 96. / 72.) as u32;
            raster.get_pixel(u, v).0
        };
        let (top, bottom) = (sample(0.75), sample(0.25));
        if i == 0 {
            assert!(top[0] > 200 && top[2] < 60, "{top:?}");
            assert!(bottom.into_iter().all(|v| v > 230), "{bottom:?}");
        } else {
            assert!(bottom[2] > 200 && bottom[0] < 60, "{bottom:?}");
            assert!(top.into_iter().all(|v| v > 230), "{top:?}");
        }
    }
}
