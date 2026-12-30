#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1124_covered_pivot_button_respects_front_picture() {
    use super::refresh_tests::report_app;
    use crate::test_env::TestEnv;
    let _env = TestEnv::new("qccross-pivot");
    for cover in [false, true] {
        let mut a = report_app(false);
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::font_defs());
        a.sel = (1, 0);
        a.sel_end = a.sel;
        assert!(a.run_pivot_command("PivotChart"));
        let src = a.wb.sheet(1).charts[0].pivot_source.clone();
        a.wb.sheets[1].charts[0] = sheetcore::charts::Chart {
            anchor: (5, 2, 15, 7),
            title: "销售".into(),
            picture_depth: 0,
            pivot_source: src,
            ..Default::default()
        };
        a.clear_canvas_focus();
        a.pivot_ui.hide_chart_field_buttons = false;
        if cover {
            let mut cur = std::io::Cursor::new(vec![]);
            image::RgbaImage::from_pixel(6, 5, image::Rgba([30u8, 140, 100, 255]))
                .write_to(&mut cur, image::ImageFormat::Png)
                .unwrap();
            let data = cur.into_inner();
            a.wb.sheets[1].pictures.push(sheetcore::pic::Picture {
                rect: (12, 1, 17, 5),
                part: sheetcore::pic_write::memory_part(&data, "png"),
                data: Some(std::sync::Arc::new(data)),
                ext: "png".into(),
                name: "图".into(),
                ..Default::default()
            });
        }
        let paint = |a: &mut crate::SheetApp, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1000., 700.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| a.draw_grid_pane(ui, ctx, false));
                },
            )
        };
        for _ in 0..3 {
            let _ = paint(&mut a, vec![]);
        }
        let h = a.interaction.last_grid_hit.as_ref().unwrap();
        let s = a.wb.sheet(1);
        let pos = h.rect.min + h.header + egui::vec2(s.cols.pos(2) + 25., s.rows.pos(15) - 16.);
        let _ = paint(&mut a, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = paint(
                &mut a,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        println!(
            "cover={cover} pos={pos:?} filter={} picture={:?} chart={:?}",
            a.pivot_ui.grid_filter.is_some(),
            a.interaction.selected_picture(),
            a.interaction.selected_chart()
        );
        assert_eq!(a.pivot_ui.grid_filter.is_some(), !cover);
        assert_eq!(a.interaction.selected_picture(), cover.then_some(0));
    }
}
