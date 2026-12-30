#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1548_batch_transcode_matches_single_display_dimensions() {
    use sheetcore::image_batch::{ExportFormat, ExportOptions, plan_image_export};
    use sheetcore::pic::Picture;
    let env = crate::test_env::TestEnv::new("ocr-raw09-batch");
    for (i, orientation) in [1, 6].into_iter().enumerate() {
        let mut wb = sheetcore::Workbook::new_blank();
        let bytes = crate::image_cache::make_exif_jpeg_for_test(80, 40, orientation);
        let a = Picture {
            data: Some(Arc::new(bytes.clone())),
            rect: (1, 1, 3, 2),
            part: "xl/media/item.jpg".into(),
            name: "A".into(),
            ext: "jpeg".into(),
            ..Default::default()
        };
        wb.sheets[0].pictures = vec![
            a,
            Picture {
                data: None,
                rect: (6, 1, 8, 2),
                part: "xl/media/absent.jpg".into(),
                name: "offline".into(),
                ext: "jpeg".into(),
                ..Default::default()
            },
        ];
        let one = env.path(&format!("single{i}.png"));
        save_single_image_to_path(&bytes, "jpeg", &one).unwrap();
        assert_eq!(
            image::image_dimensions(one).unwrap(),
            if orientation == 6 { (40, 80) } else { (80, 40) }
        );
        for format in [ExportFormat::Original, ExportFormat::Jpeg, ExportFormat::Png] {
            let opt = ExportOptions {
                format,
                output_dir: env.path(&format!("{format:?}{i}")),
                ..Default::default()
            };
            let p = plan_image_export(&wb, 0, &[], &Default::default(), &opt);
            let path = opt.output_dir.join(&p.items[0].file_name);
            assert_eq!(p.items.len(), 2);
            let report = worker::spawn_export_run_job(&wb, p, opt).wait().unwrap();
            let out = std::fs::read(path).unwrap();
            let expected = if orientation == 6 { (40, 80) } else { (80, 40) };
            assert_eq!(crate::image_cache::oriented_dimensions(&out), Some(expected));
            if matches!(format, ExportFormat::Original) {
                assert_eq!(out, bytes);
            } else {
                let pixels = image::load_from_memory(&out).unwrap().to_rgb8();
                for (right, bottom) in [(false, false), (true, false), (true, true), (false, true)] {
                    let x = pixels.width() * if right { 3 } else { 1 } / 4;
                    let y = pixels.height() * if bottom { 3 } else { 1 } / 4;
                    let [red, _, blue] = pixels.get_pixel(x, y).0;
                    assert_eq!(red > blue, !bottom && (right == (orientation == 6)));
                }
            }
            assert_eq!(report.exported_count, 1);
        }
    }
}

#[test]
fn m5p2c_q_1595_viewer_reports_original_dimensions_after_reopening() {
    let env = crate::test_env::TestEnv::new("ocr-raw09");
    env.sc("SC_AUTO_SHARE", "0");
    for (n, (width, screen, save)) in [(3000, 1000., true), (3000, 1450., true)].into_iter().enumerate() {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        let img = env.path(&format!("item{n}.png"));
        image::RgbaImage::from_pixel(width, 60, image::Rgba([40u8, 128, 15, 255]))
            .save(&img)
            .unwrap();
        app.insert_picture_files_at(&[img], (2, 2));
        if save {
            let path = env.path(&format!("case{n}.xlsx"));
            sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
            app.wb = sheetcore::xlsx::load(&path).unwrap();
        }
        app.open_image_viewer_for_floating(0, 0, 0);
        let mut draw = |mode: Option<egui::Key>| {
            let events = if let Some(key) = mode {
                [true, false]
                    .map(|pressed| egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                        repeat: false,
                    })
                    .into()
            } else {
                vec![]
            };
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(screen, 750.))),
                    events,
                    ..Default::default()
                },
                |c| app.draw_image_viewer_modal(c),
            )
        };
        for key in [
            None,
            Some(egui::Key::Num1),
            Some(egui::Key::Plus),
            Some(egui::Key::Num0),
        ] {
            let _ = draw(key);
            for i in 0..250 {
                let out = draw(None);
                let mesh = out.shapes.iter().find_map(|s| match &s.shape {
                    egui::Shape::Mesh(m) if m.texture_id != egui::TextureId::default() => {
                        Some((m.calc_bounds(), s.clip_rect))
                    }
                    _ => None,
                });
                if let Some((bbox, _clip)) = mesh
                    && i > 2
                {
                    let meta = out
                        .shapes
                        .iter()
                        .filter_map(|s| match &s.shape {
                            egui::Shape::Text(t)
                                if t.galley.text().contains(" px") || t.galley.text().contains('%') =>
                            {
                                Some(t.galley.text())
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    if let Some(key) = key {
                        if matches!(key, egui::Key::Num1 | egui::Key::Plus) {
                            let target = if key == egui::Key::Num1 { 3000. } else { 3750. };
                            assert!(
                                (bbox.width() - target).abs() < 3.,
                                "{key:?} width={} metadata={meta:?}",
                                bbox.width()
                            );
                            assert!(meta.iter().any(|m| m.contains("3000")));
                        }
                    }
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(12));
                assert!(i < 249);
            }
        }
    }
}
