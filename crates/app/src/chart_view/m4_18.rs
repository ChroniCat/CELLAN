#![cfg(test)]

use super::*;
use egui::Shape;
use sheetcore::charts::{ErrorBar, ErrorBarDir, ErrorBarKind};

const PLAN: [u8; 3] = [175, 5, 51];
const ACTUAL: [u8; 3] = [5, 175, 51];
fn series(color: [u8; 3], vals: Vec<f64>) -> Series {
    Series {
        color: Some(color),
        marker: MarkerStyle::None,
        vals,
        ..Series::default()
    }
}
fn frame(name: &str, mut f: impl FnMut(&egui::Painter)) {
    let _env = crate::test_env::TestEnv::new(name);
    let ctx = egui::Context::default();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        f(&ctx.layer_painter(egui::LayerId::background()))
    });
}
fn chart(kind: ChartKind, vals: Vec<f64>) -> Chart {
    Chart {
        kind,
        legend: false,
        series: vec![series(ACTUAL, vals)],
        y_axis: AxisConfig {
            min: Some(0.),
            max: Some(100.),
            ..Default::default()
        },
        ..Default::default()
    }
}
fn render(p: &egui::Painter, c: &Chart, w: f32, h: f32) -> (Rect, Vec<Shape>) {
    let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
    let plot = compute_chart_layout_in(Some(p), rect, c, DateSystem::D1900).plot;
    (
        plot,
        build_chart_shapes_for_surface(p, rect, c, DateSystem::D1900, false),
    )
}
fn paths(shapes: &[Shape]) -> Vec<&[Pos2]> {
    shapes
        .iter()
        .filter_map(|s| {
            if let Shape::Path(t) = s {
                Some(t.points.as_slice())
            } else {
                None
            }
        })
        .collect()
}
fn close(a: f32, b: f32) {
    assert!((a - b).abs() < 0.001, "{a} expected {b}");
}
#[test]
fn m4_1514_dense_line_and_area_keep_the_axis_projection() {
    frame("dense-axis", |p| {
        for kind in [ChartKind::Line, ChartKind::Area] {
            for n in [496, 497, 1001] {
                let mut vals = vec![10.; n];
                vals[0] = 1.;
                vals[n - 1] = 100.;
                for (reverse, log, mid) in
                    [(false, false, 0.1), (true, false, 0.9), (false, true, 0.5)]
                {
                    let mut c = chart(kind, vals.clone());
                    c.y_axis.reverse = reverse;
                    if log {
                        c.y_axis.min = Some(1.);
                        c.y_axis.log_base = Some(10.);
                    }
                    for w in [840., 320.] {
                        let (plot, s) = render(p, &c, w, 350.);
                        if w == 320. {
                            assert_eq!(plot.width(), 248.);
                        }
                        let a = paths(&s)[0];
                        let y = |pos: Pos2| (plot.max.y - pos.y) / plot.height();
                        close(y(a[a.len() / 2]), mid);
                        close(
                            y(a[0]),
                            if log {
                                0.
                            } else if reverse {
                                0.99
                            } else {
                                0.01
                            },
                        );
                        close(y(*a.last().unwrap()), if reverse { 0. } else { 1. });
                    }
                }
            }
        }
    })
}
#[test]
fn m4_1515_gap_zero_and_span_survive_single_and_whole_empty_buckets() {
    frame("dense-gap", |p| {
        for (n, hole) in [(496, 1), (497, 1), (1000, 260), (1001, 400)] {
            let mut vals = vec![10.; n];
            vals[(n - hole) / 2..(n - hole) / 2 + hole].fill(f64::NAN);
            for policy in [BlankPolicy::Gap, BlankPolicy::Zero, BlankPolicy::Span] {
                let mut c = chart(ChartKind::Line, vals.clone());
                c.style.blank_policy = policy;
                for w in [840., 320.] {
                    let (plot, s) = render(p, &c, w, 350.);
                    let lines = paths(&s);
                    assert_eq!(lines.len(), if policy == BlankPolicy::Gap { 2 } else { 1 });
                    let lowest = lines
                        .iter()
                        .flat_map(|a| a.iter())
                        .map(|pos| (plot.max.y - pos.y) / plot.height())
                        .fold(1., f32::min);
                    close(lowest, if policy == BlankPolicy::Zero { 0. } else { 0.1 });
                }
            }
        }
    })
}
fn end_of_plan(c: &Chart, plot: Rect, s: &[Shape]) -> f32 {
    let at = |pos: Pos2| {
        if c.kind.is_horizontal() {
            (pos.y - plot.min.y) / plot.height()
        } else {
            (pos.x - plot.min.x) / plot.width()
        }
    };
    if matches!(
        c.kind,
        ChartKind::Line | ChartKind::LineStacked | ChartKind::Area
    ) {
        return at(*paths(s).last().unwrap().last().unwrap());
    }
    let mut end = 0f32;
    for shape in s {
        match shape {
            Shape::Mesh(m) => {
                for v in &m.vertices {
                    if v.color == rgb(PLAN) {
                        end = end.max(at(v.pos));
                    }
                }
            }
            Shape::Rect(r) if r.fill == rgb(PLAN) => end = end.max(at(r.rect.max)),
            _ => {}
        }
    }
    end
}
#[test]
fn m4_1516_short_series_stops_at_its_last_date_after_zoom() {
    frame("dense-end", |p| {
        for kind in [
            ChartKind::Line,
            ChartKind::Area,
            ChartKind::LineStacked,
            ChartKind::Column,
            ChartKind::Bar,
            ChartKind::ColumnStacked,
            ChartKind::BarStacked,
        ] {
            let mut c = chart(kind, vec![10.; 1001]);
            c.series.push(series(PLAN, vec![40.; 751]));
            for hidden in [vec![], vec![0, 2, 701]] {
                c.hidden_categories = hidden;
                for zoom in [1., 0.45] {
                    let (plot, s) = render(p, &c, 840. * zoom, 840. * zoom);
                    if kind == ChartKind::Line {
                        let visible = c.effective_for_display();
                        let hit = |f| {
                            detect_plot_hover_focus(
                                plot,
                                &visible,
                                Pos2::new(
                                    plot.left() + f * plot.width(),
                                    plot.bottom() - 0.4 * plot.height(),
                                ),
                                None,
                                visible.content_hash(),
                            )
                        };
                        assert_eq!(hit(0.745), Some(HoverFocusTarget::Series(1)));
                        assert_eq!(hit(0.90), None);
                    }
                    let end = end_of_plan(&c, plot, &s);
                    assert!(
                        (0.743..=0.757).contains(&end),
                        "{kind:?} at {zoom} ended at {end}"
                    );
                }
            }
        }
    })
}
#[test]
fn m4_1521_filter_and_undo_can_leave_zero_or_one_point_in_a_bar_series() {
    frame("dense-filter", |p| {
        let mut app = crate::SheetApp::new_with_context(p.ctx(), None);
        app.workspace.has_open_workbook = true;
        for kind in [
            ChartKind::Column,
            ChartKind::Bar,
            ChartKind::ColumnStacked,
            ChartKind::BarStacked,
        ] {
            for n in [1, 2] {
                let mut c = chart(kind, vec![10.; 1001]);
                c.series.push(series(PLAN, vec![40.; n]));
                app.wb.sheets[0].charts = vec![c.clone()].into();
                let mut draft = crate::chart_ui::ChartFilterDraft::from_chart(&c);
                draft.hidden_categories = vec![0];
                assert!(app.apply_chart_filter_draft(0, &draft));
                let filtered = &app.wb.sheet(0).charts[0];
                assert_eq!(filtered.effective_for_display().series[1].vals.len(), n - 1);
                for size in [840., 320.] {
                    let (plot, s) = render(p, filtered, size, size);
                    let end = end_of_plan(filtered, plot, &s);
                    assert_eq!(end > 0., n > 1);
                    assert!(end < 0.015);
                }
                assert!(app.apply_undo(false));
                let restored = &app.wb.sheet(0).charts[0];
                assert!(restored.hidden_categories.is_empty());
                let (plot, s) = render(p, restored, 320., 320.);
                assert!((0.0001..0.015).contains(&end_of_plan(restored, plot, &s)));
            }
        }
    })
}
fn bars(shapes: &[Shape], color: [u8; 3]) -> Vec<Rect> {
    shapes
        .iter()
        .filter_map(|s| match s {
            Shape::Rect(r) if r.fill == rgb(color) => Some(r.rect),
            _ => None,
        })
        .collect()
}
#[test]
fn m4_1517_error_bars_use_their_column_center_and_stack_units() {
    frame("error-bar", |p| {
        for kind in [
            ChartKind::Column,
            ChartKind::ColumnStacked,
            ChartKind::ColumnStacked100,
        ] {
            for dir in [ErrorBarDir::Both, ErrorBarDir::Minus, ErrorBarDir::Plus] {
                let mut c = chart(kind, vec![30., 40.]);
                c.series.push(series(PLAN, vec![60., 60.]));
                c.y_axis.max = Some(if kind.is_percent_stacked() { 1. } else { 120. });
                for (i, color) in [[195, 5, 51], [75, 5, 201]].into_iter().enumerate() {
                    c.series[i].error_bars = Some(ErrorBar {
                        kind: ErrorBarKind::Percent(10.),
                        dir,
                        color: Some(color),
                        ..Default::default()
                    });
                }
                let (plot, s) = render(p, &c, 540., 340.);
                for (fill, color) in [(ACTUAL, [195, 5, 51]), (PLAN, [75, 5, 201])] {
                    let rects = bars(&s, fill);
                    let lines: Vec<_> = s
                        .iter()
                        .filter_map(|shape| match shape {
                            Shape::LineSegment { points, stroke }
                                if stroke.color == rgb(color) && points[0].x == points[1].x =>
                            {
                                Some(points)
                            }
                            _ => None,
                        })
                        .collect();
                    assert_eq!(lines.len(), 2);
                    assert_eq!(rects.len(), 2);
                    for (r, [a, b]) in rects.iter().zip(lines) {
                        close(a.x, r.center().x);
                        let d = r.height() * 0.1;
                        let hi = if matches!(dir, ErrorBarDir::Minus) {
                            r.top()
                        } else {
                            (r.top() - d).max(plot.top())
                        };
                        let lo = if matches!(dir, ErrorBarDir::Plus) {
                            r.top()
                        } else {
                            r.top() + d
                        };
                        close(a.y.min(b.y), hi);
                        close(a.y.max(b.y), lo);
                    }
                }
            }
        }
    })
}
#[test]
fn m4_1517_negative_stack_anchors_errors_at_the_lower_endpoint() {
    frame("negative-error-bar", |p| {
        let mut c = chart(ChartKind::ColumnStacked, vec![-30., 25.]);
        c.y_axis.min = Some(-100.);
        let mut plan = series(PLAN, vec![-60., -40.]);
        let color = [75, 5, 201];
        plan.error_bars = Some(ErrorBar {
            kind: ErrorBarKind::Percent(10.),
            color: Some(color),
            ..Default::default()
        });
        c.series.push(plan);
        let (_, s) = render(p, &c, 540., 340.);
        let rects = bars(&s, PLAN);
        let centers: Vec<_> = s
            .iter()
            .filter_map(|shape| match shape {
                Shape::LineSegment {
                    points: [a, b],
                    stroke,
                } if stroke.color == rgb(color) && a.x == b.x => Some((a.y + b.y) * 0.5),
                _ => None,
            })
            .collect();
        assert_eq!(centers.len(), 2);
        close(centers[0], rects[0].bottom());
        close(centers[1], rects[1].bottom());
    })
}
#[test]
fn m4_1525_histogram_reversal_preserves_frequencies_and_pareto() {
    frame("hist-reverse", |p| {
        let mut c = chart(ChartKind::Histogram, vec![1., 2., 7., 8., 9., 9., 9., 9.]);
        c.analytics.hist_bins = Some(3);
        c.y_axis.max = Some(6.);
        c.style.rounded_bars = true;
        c.show_labels = true;
        c.label_opts.position = "inEnd".into();
        for (pareto, counts) in [(false, [2., 0., 6.]), (true, [6., 2., 0.])] {
            c.analytics.show_pareto_line = pareto;
            for reverse in [false, true] {
                c.y_axis.reverse = reverse;
                let (plot, s) = render(p, &c, 540., 340.);
                let rects = bars(&s, ACTUAL);
                assert_eq!(rects.len(), 3);
                for (r, freq) in rects.iter().zip(counts) {
                    close(r.height() / plot.height(), freq / 6.);
                    if reverse {
                        close(r.top(), plot.top());
                    } else {
                        close(r.bottom(), plot.bottom());
                    }
                }
                // Check the nonzero interior bin, away from either axis limit.
                let two = rects[usize::from(pareto)];
                let corners = s
                    .iter()
                    .find_map(|shape| match shape {
                        Shape::Rect(r) if r.rect == two => Some(r.corner_radius),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!((corners.nw > 0, corners.sw > 0), (!reverse, reverse));
                let label = s
                    .iter()
                    .find_map(|shape| match shape {
                        Shape::Text(t) if t.galley.text() == "2" => {
                            let center = t.pos + t.galley.size() * 0.5;
                            two.contains(center).then_some(center)
                        }
                        _ => None,
                    })
                    .unwrap();
                let endpoint = if reverse { two.bottom() } else { two.top() };
                assert!((endpoint - label.y).abs() < two.height() * 0.25);
                if pareto {
                    let curve = paths(&s)[0];
                    close(curve.last().unwrap().y, plot.top());
                }
            }
        }
    })
}
#[test]
fn m4_1534_reversed_vertical_and_horizontal_labels_follow_projected_ends() {
    frame("bar-labels", |p| {
        for kind in [ChartKind::Column, ChartKind::Bar] {
            for reverse in [false, true] {
                for value in [53., -53.] {
                    for mode in ["outEnd", "inEnd", "inBase", "ctr"] {
                        let mut c = chart(kind, vec![value]);
                        c.y_axis.min = Some(-100.);
                        c.y_axis.reverse = reverse;
                        c.show_labels = true;
                        c.label_opts.position = mode.into();
                        let (_, s) = render(p, &c, 680., 500.);
                        let r = bars(&s, ACTUAL)[0];
                        let center = s
                            .iter()
                            .find_map(|shape| match shape {
                                Shape::Text(t) if t.galley.text() == value.to_string() => {
                                    Some(t.pos + t.galley.size() * 0.5)
                                }
                                _ => None,
                            })
                            .unwrap();
                        let f = if kind.is_horizontal() {
                            (center.x - r.left()) / r.width()
                        } else {
                            (r.bottom() - center.y) / r.height()
                        };
                        let projected = if (value > 0.) ^ reverse { f } else { 1. - f };
                        assert!(
                            match mode {
                                "outEnd" => projected > 1.,
                                "inEnd" => projected > 0.7 && projected < 1.,
                                "inBase" => projected > 0. && projected < 0.3,
                                _ => (projected - 0.5).abs() < 0.05,
                            },
                            "{kind:?} {reverse} {value} {mode}: {projected}"
                        );
                    }
                }
            }
        }
    })
}

#[test]
fn m4_1260_canvas_uses_last_visible_ring_and_does_not_draw_hidden_values() {
    frame("outer-ring", |p| {
        let mut c = chart(ChartKind::Doughnut, vec![10., 20.]);
        c.series.push(series(PLAN, vec![100., 200.]));
        c.analytics.show_center_kpi = true;
        c.style.hole_size = 60;
        for (a, b, expected) in [
            (false, false, Some("300")),
            (false, true, Some("30")),
            (true, false, Some("300")),
            (true, true, None),
        ] {
            c.series[0].hidden = a;
            c.series[1].hidden = b;
            let (_, shapes) = render(p, &c, 640., 420.);
            let result = shapes.iter().find_map(|shape| match shape {
                Shape::Text(t) if matches!(t.galley.text(), "300" | "30") => Some(t.galley.text()),
                _ => None,
            });
            assert_eq!(result, expected);
        }
    });
}

#[test]
fn m4_1517_dense_errors_anchor_to_the_peak_chosen_for_each_bucket() {
    frame("dense-error-anchors", |p| {
        let mut c = chart(ChartKind::Column, vec![25.; 1001]);
        let mut plan = series(
            PLAN,
            (0..751)
                .map(|i| if i % 2 == 0 { 20. } else { 60. })
                .collect(),
        );
        let color = [75, 5, 201];
        plan.error_bars = Some(ErrorBar {
            kind: ErrorBarKind::Percent(10.),
            color: Some(color),
            ..Default::default()
        });
        c.series.push(plan);
        let (plot, shapes) = render(p, &c, 320., 350.);
        let errors: Vec<_> = shapes
            .iter()
            .filter_map(|shape| match shape {
                Shape::LineSegment {
                    points: [a, b],
                    stroke,
                } if stroke.color == rgb(color) && a.x == b.x => {
                    Some(Pos2::new(a.x, (a.y + b.y) * 0.5))
                }
                _ => None,
            })
            .collect();
        let mesh = shapes
            .iter()
            .find_map(|shape| match shape {
                Shape::Mesh(m) if m.vertices.first().is_some_and(|v| v.color == rgb(PLAN)) => {
                    Some(m)
                }
                _ => None,
            })
            .unwrap();
        assert!(!errors.is_empty() && errors.len() <= plot.width().ceil() as usize);
        assert_eq!(mesh.vertices.len(), errors.len() * 4);
        for (quad, anchor) in mesh.vertices.chunks_exact(4).zip(errors) {
            let bounds = quad.iter().fold(Rect::NOTHING, |r, v| {
                r.union(Rect::from_min_max(v.pos, v.pos))
            });
            assert!(
                bounds.width() >= 0.999,
                "clustered bars must reach a pixel centre"
            );
            close(bounds.center().x, anchor.x);
            close(bounds.top(), anchor.y);
        }
    });
}
