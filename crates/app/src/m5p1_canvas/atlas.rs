#![cfg(test)]
//! 大字号、放大倍数和高像素密度叠加时的字形绘制。

use super::*;
use sheetcore::style::CellStyle;

/// 画一帧只含 A1 的网格，返回该格文字的排版尺寸和字形实际占的范围。
fn draw(text_: &str, font: &str, bold: bool, size: f32, zoom: f32, ppp: f32) -> (egui::Vec2, Rect) {
    let ctx = Context::default();
    let mut a = SheetApp::new_with_context(&ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    let id = a.wb.styles.intern(CellStyle { font: font.into(), size, bold, ..Default::default() });
    let sh = a.wb.sheet_mut(0);
    sh.set(0, 0, text(text_));
    sh.set_style(0, 0, id);
    sh.cols.set(0, 900.0);
    a.doc.view.zoom = zoom;
    ctx.set_pixels_per_point(ppp);
    let mut seen = None;
    for _ in 0..3 {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(960.0, 600.0))),
            max_texture_side: Some(8192),
            ..Default::default()
        };
        let out = ctx.run(input, |c| {
            egui::CentralPanel::default().show(c, |ui| a.draw_grid(ui, c));
        });
        assert_eq!(ctx.pixels_per_point(), ppp);
        fn walk(s: &Shape, want: &str, seen: &mut Option<(egui::Vec2, Rect)>) {
            match s {
                Shape::Text(t) if t.galley.text() == want => {
                    *seen = Some((t.galley.size(), t.galley.mesh_bounds));
                }
                Shape::Vec(all) => all.iter().for_each(|s| walk(s, want, seen)),
                _ => {}
            }
        }
        out.shapes.iter().for_each(|s| walk(&s.shape, text_, &mut seen));
    }
    seen.unwrap_or_else(|| panic!("{text_} at {size} × {zoom} × {ppp} was not painted"))
}

#[test]
fn m5p1_981_the_largest_text_draws_at_full_zoom_on_dense_screens() {
    let _env = TestEnv::new("m5p1-981");
    for (glyph, font, bold) in [("W", "Inter", false), ("W", "Inter", true), ("国", "", false), ("8", "", false)] {
        // 基准也用高密度屏幕，降低掩码两侧各取整一个像素对窄字形的误差。
        let (size, ink) = draw(glyph, font, bold, 20.0, 1.0, 4.0);
        for (points, zoom, ppp) in
            [(20.0, 4.0, 3.0), (409.0, 4.0, 1.0), (409.0, 1.0, 3.0), (409.0, 4.0, 3.0), (409.0, 4.0, 4.0)]
        {
            let (big, big_ink) = draw(glyph, font, bold, points, zoom, ppp);
            let scale = points / 20.0 * zoom;
            let near = |a: f32, b: f32| (a / b / scale - 1.0).abs() < 0.06;
            let case = format!("{glyph} {font} bold={bold} {points}pt × {zoom} × {ppp}");
            // 占位不变，字形按原大小填满占位。
            assert!(near(big.x, size.x) && near(big.y, size.y), "{case}: {big:?} against {size:?}");
            assert!(
                near(big_ink.width(), ink.width()) && near(big_ink.height(), ink.height()),
                "{case}: {big_ink:?} against {ink:?}"
            );
        }
    }
}
