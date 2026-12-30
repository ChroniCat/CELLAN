#![cfg(test)]
use super::*;
#[test]
fn m5p2b_s_1443_dashes_carry_original_phase_and_skip_clipped_segments() {
    let _env = crate::test_env::TestEnv::new("s-view-dash");
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(640., 480.));
    for start in [10., -10_003.] {
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                let p = ctx
                    .layer_painter(egui::LayerId::background())
                    .with_clip_rect(screen);
                let mut path = vec![Pos2::new(120., start)];
                if start < 0.0 {
                    // The invisible first segment is not an integral number of periods.
                    path.push(Pos2::new(120., -9860.0));
                }
                path.push(Pos2::new(120., 10_000.));
                paint_stroked_path(
                    &p,
                    &path,
                    false,
                    Stroke::new(1.0_f32, Color32::BLACK),
                    ShapeLineDash::Dot,
                );
            },
        );
        let mut positions = vec![];
        let mut total = 0;
        for s in output.shapes {
            if let egui::Shape::LineSegment { points, .. } = s.shape {
                total += 1;
                if points[0].y > 1. && points[1].y < 479. {
                    positions.push(points[0].y);
                }
            }
        }
        assert!(
            (110..=120).contains(&positions.len()),
            "visible dots {}",
            positions.len()
        );
        assert!(
            positions
                .iter()
                .all(|&y| ((y - start) / 4.).fract().abs() < 0.001),
            "incorrect dot phase"
        );
        eprintln!("start={start}, segments={total}");
        assert!(total <= 124, "{total} segments for 480px");
    }
}
