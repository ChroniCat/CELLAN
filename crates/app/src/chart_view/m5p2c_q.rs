#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1324_negative_percent_stack_has_a_real_extent() {
    let _env = crate::test_env::TestEnv::new("q-stack");
    for kind in [ChartKind::ColumnStacked100, ChartKind::BarStacked100] {
        let mut chart = Chart {
            kind,
            series: vec![
                Series {
                    vals: vec![30., -10.],
                    ..Default::default()
                },
                Series {
                    vals: vec![-30., -20.],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        chart.series[0].color = Some([5, 177, 51]);
        chart.series[1].color = Some([16, 55, 204]);
        let vis = chart.series.iter().enumerate().collect::<Vec<_>>();
        let (axis, _, totals) = compute_cartesian_scales(&chart, &vis);
        assert!(axis.norm(-1.) < axis.norm(-0.5) && axis.norm(-0.5) < axis.norm(0.));
        assert!(axis.norm(0.) < axis.norm(0.5));
        assert_eq!(totals, vec![60., 30.]);
        let svg = sheetcore::chart_svg::render_chart_svg(&chart, 700., 440., DateSystem::D1900);
        let count = svg
            .lines()
            .filter(|l| {
                l.contains("<rect ")
                    && (l.contains("#05B133") || l.contains("#1037CC"))
                    && ["width", "height"].iter().all(|attr| {
                        l.split_once(&format!("{attr}=\""))
                            .and_then(|(_, raw)| raw.split('"').next()?.parse::<f32>().ok())
                            .is_some_and(|x| x > 16.)
                    })
            })
            .count();
        assert_eq!(count, 4);
        let mut out = sheetcore::print::Out::default();
        sheetcore::print::draw_chart_in_bounds(&chart, (0., 0., 700., 440.), false, &mut out);
        let rects = out
            .rects
            .iter()
            .filter(|&&(_, _, w, h, c)| w > 16. && h > 16. && matches!(c, [5, 177, 51] | [16, 55, 204]))
            .count();
        assert_eq!(rects, 4);
    }
}

#[test]
fn m5p2c_q_1512_box_uses_original_series_color_after_filtering() {
    let _env = crate::test_env::TestEnv::new("ocr-stats09");
    let ctx = egui::Context::default();
    let ser = |n: &str, vals: Vec<f64>| Series {
        name: n.into(),
        vals,
        ..Default::default()
    };
    let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(700., 440.));

    let _ = ctx.run(Default::default(), |ctx| {
        let painter = ctx.layer_painter(egui::LayerId::background());
        for hidden in [true, false] {
            let mut ch = Chart {
                kind: ChartKind::BoxWhisker,
                series: vec![
                    ser("Duplicate", vec![f64::NAN; 4]),
                    ser("Duplicate", vec![1., 2., 3., 5.]),
                ],
                ..Default::default()
            };
            ch.series[0].hidden = hidden;
            ch.series[1].color = Some([5, 177, 51]);
            let expected = series_color_in(&ch, &effective_chart_theme(&ch), 1);
            let shapes = build_chart_shapes(&painter, rect, &ch);
            let actual = shapes
                .iter()
                .filter_map(|s| match s {
                    egui::Shape::Rect(r) if (r.stroke.width - 1.6).abs() < 0.001 => Some(r.stroke.color),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert!(actual.contains(&expected), "{actual:?} want {expected:?}");
            let mut out = sheetcore::print::Out::default();
            sheetcore::print::draw_chart_in_bounds(&ch, (0., 0., 700., 440.), false, &mut out);
            assert!(
                out.rects
                    .iter()
                    .any(|&(_, _, w, h, c)| w > 16. && h > 16. && c == [5, 177, 51])
            );
            let svg = sheetcore::chart_svg::render_chart_svg(&ch, 700., 440., DateSystem::D1900);
            assert!(svg.contains(r##"stroke="#05B133""##));
        }
    });
}

#[test]
fn m5p2c_q_1531_radar_preserves_signed_distances_from_center() {
    let _env = crate::test_env::TestEnv::new("ocr-stats09");
    let ctx = egui::Context::default();
    let ser = |n: &str, vals: Vec<f64>| Series {
        name: n.into(),
        vals,
        ..Default::default()
    };
    let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(700., 440.));

    let _ = ctx.run(Default::default(), |ctx| {
        let painter = ctx.layer_painter(egui::LayerId::background());
        for data in [vec![-8., -2., 0., 5.], vec![-8., -5., -3., -1.], vec![0.; 4]] {
            let flat = data.iter().all(|x| *x == 0.);
            let ch = Chart {
                kind: ChartKind::Radar,
                series: vec![ser("Sales", data)],
                ..Default::default()
            };
            let plot = compute_chart_layout_in(Some(&painter), rect, &ch, DateSystem::D1900).plot;
            let shapes = build_chart_shapes(&painter, rect, &ch);
            let radii = shapes
                .iter()
                .find_map(|s| match s {
                    egui::Shape::Mesh(m) if m.vertices.len() > 4 => Some(
                        m.vertices
                            .iter()
                            .skip(1)
                            .take(4)
                            .map(|v| v.pos.distance(plot.center()))
                            .collect::<Vec<_>>(),
                    ),
                    _ => None,
                })
                .expect("radar mesh");
            if flat {
                assert!(radii.iter().all(|&r| r.abs() < 0.01));
            } else {
                assert!(radii.windows(2).all(|p| p[1] > p[0]), "{radii:?}");
            }
            let svg = sheetcore::chart_svg::render_chart_svg(&ch, 700., 440., DateSystem::D1900);
            let poly = svg
                .lines()
                .find(|l| l.contains("<polygon") && l.contains("fill-opacity="))
                .expect("radar polygon");
            let points = poly
                .split_once("points=\"")
                .unwrap()
                .1
                .split('"')
                .next()
                .unwrap()
                .split_whitespace()
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(points.len(), if flat { 1 } else { 4 });
        }
    });
}

#[test]
fn m5p2c_q_973_dash_dot_series_have_alternating_runs() {
    let _env = crate::test_env::TestEnv::new("qcglyph-dash");
    let ctx = egui::Context::default();
    let _ = ctx.run(Default::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            for dash in [LineDash::DashDot, LineDash::Dash, LineDash::Dot] {
                let mut canvas = ChartCanvas {
                    painter: ui.painter(),
                    shapes: vec![],
                    font_scale: 1.,
                };
                canvas.dashed_polyline(
                    &[egui::pos2(0., 0.), egui::pos2(150., 0.)],
                    Stroke::new(1.0_f32, Color32::BLACK),
                    dash,
                );
                let lens = canvas
                    .shapes
                    .iter()
                    .filter_map(|shape| match shape {
                        egui::Shape::LineSegment { points: p, .. } => Some(p[0].distance(p[1])),
                        egui::Shape::Path(path) => Some(path.points[0].distance(*path.points.last().unwrap())),
                        _ => None,
                    })
                    .take(9)
                    .collect::<Vec<_>>();
                assert!(lens.len() >= 5, "{dash:?} {lens:?}");
                if matches!(dash, LineDash::DashDot) {
                    assert!(
                        lens[0] > lens[1] * 1.5 && (lens[0] - lens[2]).abs() < 0.1,
                        "{lens:?}"
                    );
                } else {
                    assert!((lens[0] - lens[1]).abs() < 0.1);
                }
            }
        });
    });
}
