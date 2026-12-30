#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1131_picture_click_and_drag_match_painted_quad() {
    let _env = crate::test_env::TestEnv::new("qcpic-angle");
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(3, 2, image::Rgba([120u8, 30, 0, 255]))
        .write_to(&mut encoded, image::ImageFormat::Png)
        .unwrap();
    let bytes = std::sync::Arc::new(encoded.into_inner());
    for source in ["memory", "part", "placeholder"] {
        for deg in [0.0_f32, 30., -30., 90.] {
            let mut sh = sheetcore::Sheet::new("Summary");
            sh.cols.set(1, 200.);
            sh.rows.set(5, 40.);
            sh.pictures.push(sheetcore::pic::Picture {
                rect: (5, 1, 6, 2),
                rot_deg: deg,
                data: (source == "memory").then(|| bytes.clone()),
                part: if source == "part" {
                    "xl/media/visible.png".into()
                } else {
                    String::new()
                },
                ..Default::default()
            });
            let r = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000., 700.));
            let h = egui::vec2(48., 24.);
            let view = GridViewport::new(
                r,
                h,
                r.min + h,
                (&sh.cols, &sh.rows),
                (0, 0),
                egui::Vec2::ZERO,
                egui::Vec2::ZERO,
                false,
                None,
                1.,
            );
            let rect = view.picture_rect(&sh.pictures[0]);
            let mesh = build_picture_mesh(egui::TextureId::Managed(1), rect, [0.; 4], deg, false, false);
            for (x, y) in [(69., 40.), (80., 0.), (0., 80.)] {
                let point = rect.center() + egui::vec2(x, y);
                let painted = (0..4).all(|i| {
                    let e = mesh.vertices[i].pos;
                    let f = mesh.vertices[(i + 1) % 4].pos;
                    let d = f - e;
                    d.x * (point.y - e.y) - d.y * (point.x - e.x) >= 0.
                });
                let painted = if source == "placeholder" {
                    view.picture_box(&sh.pictures[0]).contains(point)
                } else {
                    painted
                };
                let top = view.top_object(&sh, point).is_some();
                let drag = hit_test_picture_drag(&sh.pictures, None, &view, point).is_some();
                assert_eq!((top, drag), (painted, painted), "angle={deg} x={x} y={y}");
            }
        }
    }
}
