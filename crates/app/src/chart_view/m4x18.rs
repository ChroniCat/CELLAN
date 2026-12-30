#![cfg(test)]
use super::*;
use crate::test_env::TestEnv;
use egui::Shape;
const SYS: DateSystem = DateSystem::D1900;
fn chart(kind: ChartKind, vals: Vec<f64>) -> Chart {
    Chart {
        kind,
        legend: false,
        series: vec![Series {
            name: "Rate".into(),
            vals,
            color: Some([190, 11, 43]),
            ..Default::default()
        }],
        ..Default::default()
    }
}
fn frame(name: &str, mut test: impl FnMut(&egui::Painter)) {
    let _env = TestEnv::new(name);
    let ctx = egui::Context::default();
    let _ = ctx.run(Default::default(), |ctx| {
        test(&ctx.layer_painter(egui::LayerId::background()))
    });
}
fn rect(w: f32, h: f32) -> Rect {
    Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))
}
fn tooltip(
    p: &egui::Painter,
    c: &Chart,
    plot: Rect,
    point: Pos2,
    focused: Option<usize>,
) -> Vec<String> {
    let layer = egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::new((
            "tip",
            c.content_hash(),
            focused,
            point.x.to_bits(),
            point.y.to_bits(),
        )),
    );
    let painter = p.ctx().layer_painter(layer);
    paint_hover_tooltip(
        &painter,
        plot.expand(30.),
        plot,
        c,
        point,
        &effective_chart_theme_on(c, false),
        SYS,
        c.content_hash(),
        focused,
        None,
    );
    p.ctx().graphics(|g| {
        g.get(layer)
            .map(|l| {
                l.all_entries()
                    .filter_map(|entry| {
                        if let Shape::Text(t) = &entry.shape {
                            Some(t.galley.text().to_owned())
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    })
}
#[test]
fn m4x1529_exploded_outer_edge_hits_and_center_gap_stays_empty() {
    let _env = TestEnv::new("pie-edge");
    for size in [120., 600.] {
        for callout in [false, true] {
            let plot = rect(size, size);
            let mut c = chart(ChartKind::Pie, vec![70., 30.]);
            c.show_labels = callout;
            c.label_opts.position = "outEnd".into();
            let angle = std::f32::consts::PI * 0.2;
            let unit = Vec2::angled(angle);
            let r = PieGeometry::new(&c, plot, 1).radius;
            let outer = plot.center() + unit * (r * 1.08);
            assert!(pie_hit(&c, plot, outer).is_none());
            assert_eq!(
                pie_hit(&c, plot, plot.center() + unit * (r * 0.9))
                    .unwrap()
                    .1,
                0
            );
            c.style.pie_explosion = 35;
            assert_eq!(pie_hit(&c, plot, outer).unwrap().1, 0);
            assert!(pie_hit(&c, plot, plot.center()).is_none());
        }
    }
}
#[test]
fn m4x1530_dense_pie_hit_uses_drawn_angles_not_source_order() {
    let _env = TestEnv::new("dense-pie");
    let plot = rect(420., 420.);
    for (count, small) in [(359, 0.5), (360, 0.5), (900, 1.)] {
        for largest in [0, count] {
            let mut vals = vec![small; count];
            vals.insert(largest, 900.);
            let c = chart(ChartKind::Pie, vals);
            let hit = |frac: f32| {
                pie_hit(
                    &c,
                    plot,
                    plot.center() + Vec2::angled((frac - 0.25) * std::f32::consts::TAU) * 100.,
                )
            };
            let first = hit(0.05).unwrap().1;
            if count == 359 && largest > 0 {
                assert_ne!(first, largest);
            } else {
                assert_eq!(first, largest);
            }
            if count >= 360 {
                assert!(hit(0.95).is_none());
            } else {
                assert!(hit(0.95).is_some());
            }
        }
    }
}
#[test]
fn m4x1535_doughnut_focus_and_tooltip_use_the_ring_under_the_pointer() {
    frame("pie-ring", |p| {
        let mut c = chart(ChartKind::Doughnut, vec![70., 30.]);
        c.style.hole_size = 40;
        c.analytics.show_center_kpi = true;
        c.series[0].cats = vec!["A".into(), "B".into()];
        c.series.push(Series {
            vals: vec![20., 180.],
            name: "Sales".into(),
            cats: vec!["A".into(), "Outer".into()],
            ..Default::default()
        });
        let plot = rect(420., 420.);
        let g = PieGeometry::new(&c, plot, 2);
        let point = |r: f32| plot.center() + Vec2::new(r * g.radius, 0.);
        assert!(pie_hit(&c, plot, plot.center()).is_none());
        assert!(pie_hit(&c, plot, point(0.699)).is_none());
        assert_eq!(pie_hit(&c, plot, point(0.55)).unwrap().1, 0);
        let (series, index, total, layer) = pie_hit(&c, plot, point(0.85)).unwrap();
        assert_eq!((series, index, total), (1, 1, 200.));
        assert_eq!(
            detect_plot_hover_focus(plot, &c, point(0.85), None, c.content_hash()),
            Some(HoverFocusTarget::PieSlice(layer))
        );
        let text = tooltip(p, &c, plot, point(0.85), None).join(" ");
        assert!(
            text.contains("180") && text.contains("90") && text.contains("Outer"),
            "{text}"
        );
        c.series[1].hidden = true;
        assert_eq!(pie_hit(&c, plot, point(0.85)).unwrap().0, 0);
    });
}
#[test]
fn m4x1536_scatter_grid_and_slow_hits_ignore_outliers_even_before_true_endpoints() {
    frame("xy-clip", |p| {
        for kind in [ChartKind::Scatter, ChartKind::Bubble] {
            for n in [512, 513, 2000, 2001] {
                for reverse in [true, false] {
                    let mut c = chart(kind, vec![50.; n]);
                    c.x_axis = AxisConfig {
                        min: Some(0.),
                        max: Some(100.),
                        reverse,
                        ..Default::default()
                    };
                    c.y_axis = AxisConfig {
                        min: Some(0.),
                        max: Some(100.),
                        ..Default::default()
                    };
                    c.series[0].xv = vec![16.; n];
                    c.series[0].xv[0] = 162.;
                    let card = rect(480., 300.);
                    let layout = compute_chart_layout_in(Some(p), card, &c, SYS);
                    let pt = Pos2::new(
                        if reverse {
                            layout.plot.left()
                        } else {
                            layout.plot.right()
                        },
                        layout.plot.center().y,
                    );
                    assert!(scatter_hit(&layout, &c, pt).is_none());
                    let shapes = build_chart_shapes_for_surface(p, card, &c, SYS, false);
                    assert!(!shapes.iter().any(
                        |s| matches!(s,Shape::Circle(circle) if circle.center.distance(pt)<1.)
                    ));
                    c.series[0].xv[1] = 100.;
                    for _ in 0..2 {
                        let hit = scatter_hit(&layout, &c, pt).unwrap();
                        assert_eq!(hit.x, 100.);
                        c.series[0].xv.swap(0, 1);
                    }
                    c.x_axis.max = None;
                    let scale = compute_axis_scale(16., 162., &c.x_axis, false, 6);
                    assert!(scale.contains(162.));
                }
            }
        }
    });
}
#[test]
fn m4x1532_radar_peak_label_and_tooltip_share_source_index_per_series() {
    frame("radar-peak", |p| {
        for n in [360, 361, 720] {
            let mut c = chart(ChartKind::Radar, vec![1.; n]);
            let spoke = if n == 361 { 359 } else { 0 };
            let start = spoke * n / 360;
            let end = (spoke + 1) * n / 360 - 1;
            c.series[0].cats = (0..n).map(|i| format!("Axis{i}")).collect();
            let mut second = c.series[0].clone();
            second.name = "Second".into();
            second.vals[start] = 110.;
            c.series[0].vals[end] = 150.;
            c.series.push(second);
            assert_eq!(radar_peak(&c.series[0], n, spoke), Some((end, 150.)));
            assert_eq!(radar_peak(&c.series[1], n, spoke), Some((start, 110.)));
            let plot = rect(500., 500.);
            let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * spoke as f32 / 360.;
            let point = plot.center() + Vec2::angled(a) * (500. * 0.37);
            assert_eq!(
                detect_plot_hover_focus(plot, &c, point, None, c.content_hash()),
                Some(HoverFocusTarget::Series(0))
            );
            let text = tooltip(p, &c, plot, point, Some(0)).join(" ");
            assert!(
                text.contains("150")
                    && text.contains("110")
                    && text.contains(&format!("Axis{end}"))
                    && text.contains(&format!("Axis{start}")),
                "{text}"
            );
        }
    });
}
#[test]
fn m4x1538_step_focus_uses_horizontal_and_vertical_legs_not_diagonal() {
    frame("step-focus", |p| {
        let mut c = chart(ChartKind::Line, vec![10., 90.]);
        c.series[0].stepped = true;
        c.series.push(Series {
            name: "Actual".into(),
            vals: vec![50., 50.],
            ..Default::default()
        });
        c.y_axis = AxisConfig {
            min: Some(0.),
            max: Some(100.),
            ..Default::default()
        };
        let plot = rect(400., 300.);
        let hit = |c: &Chart, x, y| {
            detect_plot_hover_focus(plot, c, Pos2::new(x, y), None, c.content_hash())
        };
        assert_eq!(hit(&c, 200., 150.), Some(HoverFocusTarget::Series(1)));
        assert_eq!(hit(&c, 200., 270.), Some(HoverFocusTarget::Series(0)));
        assert_eq!(hit(&c, 301., 75.), Some(HoverFocusTarget::Series(0)));
        let text = tooltip(p, &c, plot, plot.center(), Some(1));
        assert!(
            text.iter().position(|s| s.contains("Actual")).unwrap()
                < text.iter().position(|s| s.contains("Rate")).unwrap()
        );
        c.series[0].stepped = false;
        assert_eq!(hit(&c, 200., 150.), Some(HoverFocusTarget::Series(0)));
    });
}
#[test]
fn m4x1520_extreme_badges_use_raw_units_and_actual_column_centers() {
    frame("bar-badges", |p| {
        let mut c = chart(ChartKind::ColumnStacked100, vec![30., 40.]);
        c.series.push(Series {
            vals: vec![60., 60.],
            ..Default::default()
        });
        c.analytics.highlight_extrema = true;
        let card = rect(460., 300.);
        let plot = compute_chart_layout_in(Some(p), card, &c, SYS).plot;
        let shapes = build_chart_shapes_for_surface(p, card, &c, SYS, false);
        assert!(shapes.iter().any(|s|matches!(s,Shape::Text(t) if t.galley.text().contains(": 30")&&!t.galley.text().contains('%'))));
        assert!(shapes.iter().any(|s|matches!(s,Shape::Circle(t) if (t.radius-4.5).abs()<0.01&&(t.center.y-(plot.max.y-plot.height()/3.)).abs()<2.)));
        c.kind = ChartKind::Column;
        c.series[0].secondary = true;
        c.y_axis.num_fmt = "0%".into();
        c.y2_axis.num_fmt = "0.00".into();
        let shapes = build_chart_shapes_for_surface(p, card, &c, SYS, false);
        assert!(
            shapes
                .iter()
                .any(|s| matches!(s,Shape::Text(t) if t.galley.text().contains(": 30.00")))
        );
        assert!(shapes.iter().any(|s|matches!(s,Shape::Circle(t) if (t.radius-4.5).abs()<0.01&&t.center.x<plot.left()+plot.width()*0.24)));
    });
}
#[test]
fn m4x1542_secondary_auto_format_stays_independent_in_unfocused_tooltip() {
    frame("y2-tooltip", |p| {
        let mut c = chart(ChartKind::Combo, vec![0.25, 0.5]);
        c.series.push(Series {
            name: "Sales".into(),
            secondary: true,
            vals: vec![30., 40.],
            ..Default::default()
        });
        let plot = rect(400., 300.);
        for main in ["0%", "$0"] {
            for sub in ["", "0.00"] {
                c.y_axis.num_fmt = main.into();
                c.y2_axis.num_fmt = sub.into();
                for focused in [None, Some(1)] {
                    let rows = tooltip(p, &c, plot, Pos2::new(100., 100.), focused);
                    let sales = rows.iter().find(|s| s.contains("Sales")).unwrap();
                    assert!(
                        sales.contains(if sub.is_empty() { "30" } else { "30.00" })
                            && !sales.contains('%')
                            && !sales.contains('$'),
                        "{sales}"
                    );
                }
            }
        }
    });
}
#[test]
fn m4x1522_final_font_controls_title_and_legend_hit_bounds() {
    frame("legend-scale", |p| {
        let mut c = chart(ChartKind::Column, vec![10., 20.]);
        c.title = "Quarterly performance of international operations, regional forecast".into();
        c.legend = true;
        c.legend_pos = "b".into();
        c.series[0].name = "West Europe".into();
        c.series.push(Series {
            name: "North Africa".into(),
            vals: vec![20., 30.],
            ..Default::default()
        });
        for scale in [100, 115, 130] {
            for width in [360., 480., 600.] {
                c.style.font_scale_pct = scale;
                let card = rect(width, 300.);
                let layout = compute_chart_layout_in(Some(p), card, &c, SYS);
                let shapes = build_chart_shapes_for_surface(p, card, &c, SYS, false);
                let text_rect = |start: &str| {
                    shapes
                        .iter()
                        .find_map(|s| {
                            if let Shape::Text(t) = s
                                && t.galley.text().starts_with(start)
                            {
                                Some(Rect::from_min_size(t.pos, t.galley.size()))
                            } else {
                                None
                            }
                        })
                        .unwrap()
                };
                let title = text_rect("Quarterly");
                assert!(title.left() >= card.left() && title.right() <= card.right());
                let label = text_rect("West Europe");
                let tail = Pos2::new(label.right() - 1., label.center().y);
                assert!(layout.legend_items[0].rect.contains(tail));
                assert!(!layout.legend_items[1].rect.contains(tail));
                let out = paint_chart_interactive_overlay(
                    p,
                    card,
                    &c,
                    Some(tail),
                    Some(tail),
                    None,
                    false,
                    SYS,
                );
                assert_eq!(out.toggled_legend_series, Some(0));
            }
        }
    });
}
