#![cfg(test)]
use super::{Out, draw_chart_in_bounds, draw_sparkline};
use crate::{
    Cell, Sheet, Value, Workbook,
    chart_engine::{build_smart_chart, compute_box_whisker, switch_row_column, waterfall_bars},
    chart_svg::render_chart_svg,
    chart_write::{chart_xml_for_test, refresh_series_from_refs},
    charts::{
        BlankPolicy, Chart, ChartKind, ChartNameSource, MarkerStyle, Series, Trendline,
        TrendlineKind, parse_chart, refresh_chart_from_sheets,
    },
    model::DateSystem,
    sparkline::{self, SparkKind, Sparkline},
    xlsx,
};
const SYS: DateSystem = DateSystem::D1900;
fn set(sh: &mut Sheet, r: u32, c: u32, v: Value) {
    sh.set(
        r,
        c,
        Cell {
            value: v,
            formula: None,
        },
    );
}
fn num(sh: &mut Sheet, r: u32, c: u32, v: f64) {
    set(sh, r, c, Value::Number(v));
}
fn chart(kind: ChartKind, vals: Vec<f64>) -> Chart {
    Chart {
        kind,
        anchor: (0, 0, 18, 6),
        legend: false,
        series: vec![Series {
            vals,
            color: Some([190, 11, 43]),
            ..Default::default()
        }],
        ..Default::default()
    }
}
fn project(c: &Chart) -> Out {
    let mut out = Out::default();
    draw_chart_in_bounds(c, (0., 0., 420., 280.), false, &mut out);
    out
}
fn svg(c: &Chart) -> String {
    render_chart_svg(c, 420., 280., SYS)
}
fn cache(c: &Chart) -> Chart {
    parse_chart(&chart_xml_for_test(c)).unwrap()
}
fn reopen(w: &Workbook) -> Workbook {
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("chart.xlsx");
    xlsx::save(&f, w).unwrap();
    xlsx::load(&f).unwrap()
}
fn source() -> Workbook {
    let mut w = Workbook::new_blank();
    let sh = &mut w.sheets[0];
    sh.name = "Data".into();
    for (r, a) in ["Date", "A", "B", "C"].into_iter().enumerate() {
        set(sh, r as u32, 0, Value::Text(a.into()));
    }
    for c in 1..=4 {
        set(sh, 0, c, Value::Text(format!("Y{c}").into()));
        for r in 1..=3 {
            num(sh, r, c, 300. * r as f64 * c as f64);
        }
    }
    w
}
fn build(w: &Workbook, rect: (u32, u32, u32, u32)) -> Chart {
    build_smart_chart(
        &w.sheets[0],
        "Data",
        rect,
        "series",
        ChartKind::Column,
        false,
        None,
        SYS,
    )
}
#[test]
fn m4x1332_inferred_cross_sheet_and_skipped_columns_do_not_rebind() {
    let mut w = source();
    let mut other = Sheet::new("Other");
    num(&mut other, 1, 1, 1032.);
    num(&mut w.sheets[0], 1, 1, 999999.);
    w.sheets.push(other);
    for mut ch in [build(&w, (0, 0, 2, 1)), build(&w, (0, 0, 2, 3))] {
        ch.source_range.clear();
        ch.hidden_categories = vec![1];
        if ch.series.len() == 1 {
            ch.series[0].val_ref = "Other!B2:B3".into();
            refresh_chart_from_sheets(&mut ch, &w.sheets, 0, None, SYS);
            assert_eq!(ch.series[0].vals[0], 1032.);
        } else {
            ch.series.remove(1);
        }
        let before = ch.clone();
        assert!(!switch_row_column(&mut ch, &w.sheets, 0, None, SYS));
        assert_eq!(ch, before);
    }
}
#[test]
fn m4x1539_stale_explicit_rectangle_cannot_overwrite_an_edited_reference() {
    let mut w = source();
    let mut ch = build(&w, (0, 0, 2, 1));
    let mut contiguous = ch.clone();
    assert!(switch_row_column(&mut contiguous, &w.sheets, 0, None, SYS));
    assert!(switch_row_column(&mut contiguous, &w.sheets, 0, None, SYS));
    assert_eq!(contiguous.series[0].vals, [300., 600.]);
    ch.series[0].val_ref = "Data!E2:E3".into();
    ch.hidden_categories = vec![0];
    num(&mut w.sheets[0], 1, 4, 12.);
    num(&mut w.sheets[0], 2, 4, 24.);
    refresh_chart_from_sheets(&mut ch, &w.sheets, 0, None, SYS);
    let before = ch.clone();
    assert!(!switch_row_column(&mut ch, &w.sheets, 0, None, SYS));
    assert_eq!(ch, before);
    w.sheets[0].charts.push(ch);
    w.sheets[0].charts_dirty = true;
    let saved = reopen(&w);
    assert_eq!(saved.sheets[0].charts[0].series[0].vals, [12., 24.]);
}
#[test]
fn m4x1220_cross_sheet_xy_and_size_share_physical_row_mask() {
    let mut w = source();
    let mut other = Sheet::new("Amounts");
    for i in 0..3 {
        num(&mut w.sheets[0], i, 5, (i + 1) as f64 * 11.);
        num(&mut other, i, 0, (i + 1) as f64 * 100.);
        num(&mut w.sheets[0], i, 6, (i + 1) as f64);
    }
    other.hidden_rows.insert(1);
    w.sheets.push(other);
    for kind in [ChartKind::Scatter, ChartKind::Bubble] {
        let mut ch = chart(kind, vec![]);
        ch.style.plot_vis_only = true;
        let se = &mut ch.series[0];
        se.cat_ref = "Data!F1:F3".into();
        se.val_ref = "Amounts!A1:A3".into();
        if kind == ChartKind::Bubble {
            se.size_ref = "Data!G1:G3".into();
        }
        refresh_chart_from_sheets(&mut ch, &w.sheets, 0, None, SYS);
        assert_eq!(ch.series[0].xv, [11., 33.]);
        assert_eq!(ch.series[0].vals, [100., 300.]);
        refresh_series_from_refs(&w, "Data", &mut ch).unwrap();
        let reopened = cache(&ch);
        assert_eq!(reopened.series[0].xv, [11., 33.]);
        assert_eq!(reopened.series[0].vals, [100., 300.]);
        if kind == ChartKind::Bubble {
            assert_eq!(reopened.series[0].sizes, [1., 3.]);
        }
        ch.style.plot_vis_only = false;
        refresh_chart_from_sheets(&mut ch, &w.sheets, 0, None, SYS);
        assert_eq!(ch.series[0].xv, [11., 22., 33.]);
    }
}
#[test]
fn m4x1315_chart_filter_keeps_source_index_across_hide_and_restore() {
    let mut w = source();
    for i in [1, 2] {
        let mut ch = build(&w, (0, 0, 3, 1));
        ch.hidden_categories = vec![i];
        ch.style.plot_vis_only = true;
        ch.series[0].point_colors = vec![(2, [1, 2, 3])];
        w.sheets[0].hidden_rows_user.insert(1);
        refresh_chart_from_sheets(&mut ch, &w.sheets, 0, None, SYS);
        let d = ch.effective_for_display();
        assert_eq!(d.series[0].vals, [if i == 1 { 900. } else { 600. }]);
        if i == 1 {
            assert_eq!(d.series[0].point_colors, [(0, [1, 2, 3])]);
        }
        assert_eq!(ch.hidden_categories, [i]);
        assert_eq!(ch.category_count(), 3);
        w.sheets[0].hidden_rows_user.clear();
        refresh_chart_from_sheets(&mut ch, &w.sheets, 0, None, SYS);
        assert_eq!(
            ch.effective_for_display().series[0].vals,
            [300., if i == 1 { 900. } else { 600. }]
        );
    }
}
#[test]
fn m4x1328_title_rewrite_keeps_nan_slot_and_original_point_style() {
    let mut w = source();
    for (r, x) in [12., 99., 155.].into_iter().enumerate() {
        num(&mut w.sheets[0], r as u32, 5, x);
    }
    num(&mut w.sheets[0], 0, 6, 10.);
    num(&mut w.sheets[0], 2, 6, 40.);
    let mut c = build_smart_chart(
        &w.sheets[0],
        "Data",
        (0, 5, 2, 6),
        "new title",
        ChartKind::Scatter,
        false,
        None,
        SYS,
    );
    c.hidden_categories = vec![2];
    c.series[0].point_colors = vec![(2, [1, 2, 3])];
    assert_eq!(c.series[0].vals.len(), 3);
    refresh_series_from_refs(&w, "Data", &mut c).unwrap();
    let xml = chart_xml_for_test(&c);
    let ys = xml
        .split("<c:yVal>")
        .nth(1)
        .unwrap()
        .split("</c:yVal>")
        .next()
        .unwrap();
    assert!(
        ys.contains("ptCount val=\"3\"")
            && ys.contains("pt idx=\"2\"")
            && !ys.contains("pt idx=\"1\""),
        "{ys}"
    );
    let first = parse_chart(&xml).unwrap();
    let display = first.effective_for_display();
    assert_eq!(display.series[0].vals.len(), 2);
    assert!(display.series[0].vals[1].is_nan());
    assert!(display.series[0].point_colors.is_empty());
}
#[test]
fn m4x1221_live_series_beyond_two_hundred_thousand_refreshes_both_ends() {
    for n in [200_000, 200_001] {
        let mut w = source();
        num(&mut w.sheets[0], 1, 2, 375.75);
        num(&mut w.sheets[0], n, 2, 999.);
        let mut ch = chart(ChartKind::Line, vec![167.25]);
        ch.series[0].val_ref = format!("Data!C2:C{}", n + 1);
        refresh_chart_from_sheets(&mut ch, &w.sheets, 0, None, SYS);
        assert_eq!(ch.series[0].vals.len(), n as usize);
        assert_eq!(ch.series[0].vals[0], 375.75);
        num(&mut w.sheets[0], n, 2, 777.);
        refresh_series_from_refs(&w, "Data", &mut ch).unwrap();
        let saved = cache(&ch);
        assert_eq!(saved.series[0].vals[0], 375.75);
        assert_eq!(saved.series[0].vals.last(), Some(&777.));
    }
}
#[test]
fn m4x1318_hidden_category_ranges_survive_six_digit_counts() {
    for n in [100001, 100002] {
        let mut ch = chart(ChartKind::Line, vec![f64::NAN; n]);
        ch.series[0].vals[0] = 7.;
        ch.series[0].vals[n - 1] = 99.;
        ch.hidden_categories = (1..n).collect();
        let saved = cache(&ch);
        assert_eq!(saved.hidden_categories.len(), n - 1);
        assert_eq!(saved.effective_for_display().series[0].vals, [7.]);
    }
}
#[test]
fn m4x1334_wizard_uses_full_selection_or_rejects_before_building() {
    let mut w = source();
    for n in [50000, 50001] {
        num(&mut w.sheets[0], n, 1, 999.);
        let ch = build(&w, (0, 0, n, 1));
        assert_eq!(ch.series[0].vals.len(), n as usize);
        assert_eq!(ch.series[0].vals.last(), Some(&999.));
        assert!(ch.source_range.ends_with(&(n + 1).to_string()));
    }
    for c in [255, 256] {
        num(&mut w.sheets[0], 1, c, 888.);
        let ch = build(&w, (0, 0, 1, c));
        assert_eq!(ch.series.len(), c as usize);
        assert_eq!(ch.series.last().unwrap().vals, [888.]);
    }
    assert!(build(&w, (0, 0, 1048575, 16383)).series.is_empty());
}
#[test]
fn m4x1319_ordinal_labels_preserve_waterfall_totals_and_box_groups() {
    let mut ch = chart(ChartKind::Waterfall, vec![100., 20., 120.]);
    ch.series[0].cats = vec!["Start".into(), "Change".into(), "Total".into()];
    ch.cat_name_mode = ChartNameSource::None;
    let eff = ch.effective_for_display();
    let b = waterfall_bars(&eff.series[0], &[], &[]);
    assert_eq!(
        (b[2].y_start, b[2].y_end, b[2].label.as_str()),
        (0., 120., "3")
    );
    ch.hidden_categories = vec![1];
    let filtered = ch.effective_for_display();
    assert_eq!(filtered.series[0].cats, ["1", "3"]);
    let last = waterfall_bars(&filtered.series[0], &[], &[]).pop().unwrap();
    assert_eq!((last.y_start, last.y_end, last.label.as_str()), (0., 120., "3"));
    ch.hidden_categories.clear();
    ch.kind = ChartKind::BoxWhisker;
    ch.series[0].cats = vec!["A".into(), "A".into(), "B".into(), "B".into()];
    ch.series[0].vals = vec![1., 3., 10., 12.];
    let grouped = ch.effective_for_display();
    assert_eq!(grouped.series[0].cats, ["1", "2", "3", "4"]);
    assert!(crate::chart_engine::box_whisker_is_category_grouped(&grouped));
    let boxes = compute_box_whisker(&grouped);
    assert_eq!(
        boxes.iter().map(|b| b.median).collect::<Vec<_>>(),
        [2., 11.]
    );
    assert_eq!(boxes[1].label, "2");
}
#[test]
fn m4x1335_explicit_delta_wins_over_automatic_total_after_save() {
    let mut ch = chart(ChartKind::Waterfall, vec![100., 20., 5.]);
    ch.series[0].cats = vec!["Start".into(), "Change".into(), "净调整".into()];
    assert_eq!(waterfall_bars(&ch.series[0], &[], &[])[2].y_start, 0.);
    ch.analytics.waterfall_deltas = vec![2];
    let saved = cache(&ch);
    let b = waterfall_bars(
        &saved.series[0],
        &saved.analytics.waterfall_totals,
        &saved.analytics.waterfall_deltas,
    );
    assert_eq!((b[2].y_start, b[2].y_end), (120., 125.));
    assert_eq!(waterfall_bars(&ch.series[0], &[2], &[])[2].y_start, 0.);
}

fn spark(w: &Workbook, sp: &Sparkline) -> Out {
    let mut out = Out::default();
    draw_sparkline(w, 0, sp, 0., 0., 240., 60., false, &mut out);
    out
}
fn win(rows: u32, cols: u32) -> Sparkline {
    Sparkline {
        kind: SparkKind::WinLoss,
        rect: (0, 0, rows - 1, cols - 1),
        r: 0,
        c: cols + 1,
        ..Default::default()
    }
}
fn matrix(rows: u32, cols: u32) -> Workbook {
    let mut w = Workbook::new_blank();
    for r in 0..rows {
        for c in 0..cols {
            num(&mut w.sheets[0], r, c, 1.);
        }
    }
    num(&mut w.sheets[0], rows - 1, cols - 1, -1.);
    w
}
#[test]
fn m4x1271_pdf_retains_last_loss_at_513_and_514() {
    for n in [513, 514] {
        let w = matrix(n, 1);
        let out = spark(&w, &win(n, 1));
        assert_eq!(out.rects.len(), n as usize);
        assert_eq!(out.rects.last().unwrap().4, [217, 63, 56]);
    }
}
#[test]
fn m4x1498_logical_win_loss_matches_numeric() {
    let mut w = Workbook::new_blank();
    let sp = win(4, 1);
    for (r, b) in [true, false, true, true].into_iter().enumerate() {
        set(&mut w.sheets[0], r as u32, 0, Value::Bool(b));
    }
    let logical = spark(&w, &sp);
    assert_eq!(logical.rects.len(), 3);
    for (r, n) in [1., 0., 1., 1.].into_iter().enumerate() {
        num(&mut w.sheets[0], r as u32, 0, n);
    }
    assert_eq!(logical.rects, spark(&w, &sp).rects);
}
#[test]
fn m4x1499_broken_external_source_never_uses_own_sheet() {
    let mut w = matrix(3, 1);
    let mut sp = win(3, 1);
    assert_eq!(spark(&w, &sp).rects.len(), 3);
    let mut src = Sheet::new("Other");
    num(&mut src, 0, 0, -1.);
    w.sheets.push(src);
    sp.source_sheet = Some("Other".into());
    assert_eq!(spark(&w, &sp).rects.len(), 1);
    w.sheets.pop();
    assert!(spark(&w, &sp).rects.is_empty());
    sp.source_sheet = Some(String::new());
    w.sheets[0].sparklines.push(sp);
    w.sheets[0].sparklines_dirty = true;
    let saved = reopen(&w);
    let broken = &saved.sheets[0].sparklines[0];
    assert!(spark(&saved, broken).rects.is_empty());
}
#[test]
fn m4x1500_spark_sampling_keeps_endpoints_and_internal_extrema() {
    for (r, c) in [(4096, 1), (4097, 1), (5000, 1), (2, 256), (2, 257)] {
        let mut w = matrix(r, c);
        num(&mut w.sheets[0], 0, 0, 7.);
        num(&mut w.sheets[0], r / 2, 0, -100.);
        let sp = win(r, c);
        let vals = sparkline::values(&w, 0, &sp);
        assert!(vals.len() <= 4096);
        assert_eq!(vals[0], Some(7.));
        assert!(vals.contains(&Some(-100.)));
        assert_eq!(vals.last(), Some(&Some(-1.)));
        assert_eq!(spark(&w, &sp).rects.last().unwrap().4, [217, 63, 56]);
    }
}
#[test]
fn m4x1704_two_dimensional_sparklines_use_row_major_order() {
    for (r, c) in [(2, 3), (3, 2), (3, 3), (1, 6)] {
        let w = matrix(r, c);
        let out = spark(&w, &win(r, c));
        assert_eq!(out.rects.len(), (r * c) as usize);
        assert_eq!(out.rects.last().unwrap().4, [217, 63, 56]);
    }
}
fn line(policy: BlankPolicy) -> Chart {
    let mut c = chart(ChartKind::Line, vec![5., f64::NAN, 8., 3.]);
    c.style.blank_policy = policy;
    c.series[0].marker = MarkerStyle::Circle;
    c
}
#[test]
fn m4x1262_pdf_line_gap_zero_span_keep_distinct_segments_after_save() {
    for (policy, len) in [
        (BlankPolicy::Gap, 2),
        (BlankPolicy::Zero, 4),
        (BlankPolicy::Span, 3),
    ] {
        let mut c = line(policy);
        let mut w = Workbook::new_blank();
        w.sheets[0].charts.push(c.clone());
        w.sheets[0].charts_dirty = true;
        let saved = reopen(&w);
        c = saved.sheets[0].charts[0].clone();
        let out = project(&c);
        let poly = out.stroke_polys.iter().find(|p| p.width == 1.5).unwrap();
        assert_eq!(poly.pts.len(), len, "{policy:?}");
        if len == 4 {
            assert!(poly.pts[1].1 < poly.pts[0].1);
        }
    }
}
#[test]
fn m4x1426_svg_segments_markers_and_steps_follow_blank_policy() {
    for (policy, len, markers) in [
        (BlankPolicy::Gap, 2, 3),
        (BlankPolicy::Zero, 4, 4),
        (BlankPolicy::Span, 3, 3),
    ] {
        let mut c = line(policy);
        for stepped in [false, true] {
            c.series[0].stepped = stepped;
            let output = svg(&c);
            let doc = roxmltree::Document::parse(&output).unwrap();
            let pts = doc
                .descendants()
                .find(|n| n.has_tag_name("polyline"))
                .unwrap()
                .attribute("points")
                .unwrap();
            assert_eq!(
                pts.split_whitespace().count(),
                if stepped { 2 * len - 1 } else { len }
            );
            assert_eq!(output.matches("<circle ").count(), markers);
            if policy == BlankPolicy::Zero {
                let ys: Vec<f32> = pts.split_whitespace()
                    .map(|point| point.split_once(',').unwrap().1.parse().unwrap())
                    .collect();
                // SVG y grows downwards. The inserted zero must be below 3.
                assert!(ys[if stepped { 2 } else { 1 }] > *ys.last().unwrap(), "{pts}");
            }
        }
        c.series[0].marker = MarkerStyle::None;
        assert!(!svg(&c).contains("<circle "));
    }
}
#[test]
fn m4x1269_pdf_out_of_range_markers_and_labels_are_clipped() {
    for kind in [ChartKind::Scatter, ChartKind::Bubble] {
        let mut c = chart(kind, vec![451., 21., 452.]);
        c.series[0].xv = vec![-4., 5., 14.];
        c.x_axis.min = Some(0.);
        c.x_axis.max = Some(10.);
        c.show_labels = true;
        let out = project(&c);
        assert!(
            !out.texts
                .iter()
                .any(|t| t.text.contains("451") || t.text.contains("452"))
        );
        let markers = out.rects.iter().filter(|r| r.4 == [190, 11, 43]).count()
            + out.polys.iter().filter(|p| p.1 == [190, 11, 43]).count();
        assert_eq!(markers, 1);
        c.series[0].xv = vec![0., 5., 10.];
        let all = project(&c);
        if kind == ChartKind::Scatter {
            assert!(all.rects.iter().filter(|r| r.4 == [190, 11, 43])
                .all(|r| r.2 == 4. && r.3 == 4.));
        }
        assert_eq!(
            all.rects.iter().filter(|r| r.4 == [190, 11, 43]).count()
                + all.polys.iter().filter(|p| p.1 == [190, 11, 43]).count(),
            3
        );
        c.series[0].xv.clear();
        c.x_axis.min = Some(1.5);
        c.x_axis.max = Some(2.5);
        let implicit = project(&c);
        assert_eq!(
            implicit.rects.iter().filter(|r| r.4 == [190, 11, 43]).count()
                + implicit.polys.iter().filter(|p| p.1 == [190, 11, 43]).count(),
            1
        );
        c.x_axis.min = None;
        c.x_axis.max = None;
        c.series.push(Series {
            xv: vec![11., 22., 33.],
            vals: vec![4., 5., 6.],
            color: Some([15, 127, 97]),
            ..Default::default()
        });
        let mixed = project(&c);
        for color in [[190, 11, 43], [15, 127, 97]] {
            assert_eq!(
                mixed.rects.iter().filter(|r| r.4 == color).count()
                    + mixed.polys.iter().filter(|p| p.1 == color).count(),
                3
            );
        }
    }
}
#[test]
fn m4x1277_pdf_regression_passes_through_real_nonuniform_x_points() {
    for xs in [[1., 2., 10.], [5., 6., 7.]] {
        let mut c = chart(ChartKind::Scatter, xs.iter().map(|x| x * 2.).collect());
        c.series[0].xv = xs.to_vec();
        c.series[0].trendlines.push(Trendline::default());
        c.x_axis.min = Some(0.);
        c.x_axis.max = Some(12.);
        let out = project(&c);
        let path = &out
            .stroke_polys
            .iter()
            .find(|p| p.dash == [3.5, 2.])
            .unwrap()
            .pts;
        let a = path[0];
        let b = *path.last().unwrap();
        let mut count = 0;
        for r in out.rects.iter().filter(|r| r.4 == [190, 11, 43]) {
            let x = r.0 + r.2 * 0.5;
            let y = r.1 + r.3 * 0.5;
            assert!((y - a.1 - (b.1 - a.1) * (x - a.0) / (b.0 - a.0)).abs() < 1.1);
            count += 1;
        }
        assert_eq!(count, 3);
    }
}
#[test]
fn m4x1322_first_category_contributes_to_log_and_power_fits() {
    for kind in [TrendlineKind::Logarithmic, TrendlineKind::Power] {
        let mut c = chart(ChartKind::Line, vec![5., 10.]);
        c.series[0].trendlines.push(Trendline {
            kind,
            show_equation: true,
            show_r2: true,
            ..Default::default()
        });
        let original = svg(&c);
        assert!(original.contains("R² = 1.0000"));
        assert!(project(&c).stroke_polys.iter().any(|p| p.dash == [3.5, 2.]));
        c.series[0].vals[0] = 7.;
        let changed = svg(&c);
        assert_ne!(original.split("R²").next(), changed.split("R²").next());
        c.kind = ChartKind::Scatter;
        c.series[0].xv = vec![0., 2.];
        assert!(!svg(&c).contains("R² ="));
    }
}
#[test]
fn m4x1428_svg_scatter_secondary_scale_and_regression_change_projection() {
    let mut c = chart(ChartKind::Scatter, vec![1., 2., 3.]);
    c.series[0].xv = vec![1., 2., 3.];
    let mut b = c.series[0].clone();
    b.vals = vec![1000., 2000., 3000.];
    c.series.push(b);
    let coords = |c: &Chart| {
        let text = svg(c);
        let doc = roxmltree::Document::parse(&text).unwrap();
        doc.descendants()
            .filter(|n| n.has_tag_name("circle"))
            .map(|n| n.attribute("cy").unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let flat = coords(&c);
    c.series[1].secondary = true;
    let split = coords(&c);
    assert_ne!(flat, split);
    assert_eq!(&split[..3], &split[3..]);
    c.series[1].trendlines.push(Trendline {
        show_equation: true,
        show_r2: true,
        ..Default::default()
    });
    let output = svg(&c);
    assert!(output.contains("R² = 1.0000") && output.contains("<polyline "));
}

#[test]
fn m4x1262_export_pdf_gap_zero_span_and_reopened_chart_use_the_same_points() {
    let tmp = tempfile::Builder::new().prefix("m4x18-").tempdir().unwrap();
    let mut pdfs = Vec::new();
    for (policy, name) in [
        (BlankPolicy::Gap, "gap"),
        (BlankPolicy::Zero, "zero"),
        (BlankPolicy::Span, "span"),
    ] {
        let mut c = line(policy);
        c.series[0].name = "Amount".into();
        c.series[0].cat_ref = "Data!$A$1:$A$4".into();
        c.series[0].val_ref = "Data!$B$1:$B$4".into();
        let mut w = Workbook::new_blank();
        let sh = &mut w.sheets[0];
        sh.name = "Data".into();
        sh.page.print_area = Some((0, 0, 19, 7));
        for (i, v) in c.series[0].vals.clone().into_iter().enumerate() {
            let label = format!("Q{}", i + 1);
            c.series[0].cats.push(label.clone());
            set(sh, i as u32, 0, Value::Text(label.into()));
            if v.is_finite() {
                num(sh, i as u32, 1, v);
            }
        }
        sh.charts.push(c);
        sh.charts_dirty = true;
        let path = tmp.path().join(format!("{name}.xlsx"));
        xlsx::save(&path, &w).unwrap();
        let saved = xlsx::load(&path).unwrap();
        let chart = &saved.sheets[0].charts[0];
        assert_eq!(chart.style.blank_policy, policy);
        std::fs::write(tmp.path().join(format!("{name}.svg")), svg(chart)).unwrap();
        let font = crate::pdf::Font::parse_static(include_bytes!(
            "../../../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf"
        ))
        .unwrap();
        let pdf = tmp.path().join(format!("{name}.pdf"));
        super::export_pdf_pages_with_fonts(&saved, 0, &pdf, font, None, None, None).unwrap();
        let bytes = std::fs::read(pdf).unwrap();
        assert!(bytes.starts_with(b"%PDF-"));
        assert!(!pdfs.contains(&bytes));
        pdfs.push(bytes);
    }
    let mut w = source();
    let mut ch = build(&w, (0, 0, 2, 1));
    num(&mut w.sheets[0], 1, 4, 12.);
    num(&mut w.sheets[0], 2, 4, 24.);
    ch.series[0].val_ref = "Data!$E$2:$E$3".into();
    refresh_series_from_refs(&w, "Data", &mut ch).unwrap();
    assert!(!switch_row_column(&mut ch, &w.sheets, 0, None, SYS));
    w.sheets[0].charts.push(ch);
    w.sheets[0].charts_dirty = true;
    xlsx::save(&tmp.path().join("switch.xlsx"), &w).unwrap();
    if std::env::var_os("CELLAN_KEEP_CHART_FIXTURES").is_some() {
        let _ = tmp.keep();
    }
}

#[test]
fn m4x1335_explicit_delta_follows_its_source_across_structural_edits() {
    use crate::structural::{Structural, apply_structural_wb};
    let mut w = source();
    set(&mut w.sheets[0], 3, 0, Value::Text("净调整".into()));
    num(&mut w.sheets[0], 3, 1, 5.);
    let mut ch = build_smart_chart(
        &w.sheets[0],
        "Data",
        (0, 0, 3, 1),
        "demo",
        ChartKind::Waterfall,
        false,
        None,
        SYS,
    );
    ch.analytics.waterfall_deltas = vec![2];
    w.sheets[0].charts.push(ch);
    w.sheets[0].charts_dirty = true;
    let mut w = reopen(&w);
    for (edit, index) in [
        (Structural::InsertRows { at: 2, n: 1 }, 3),
        (Structural::DeleteRows { at: 2, n: 1 }, 2),
    ] {
        apply_structural_wb(&mut w, 0, &edit);
        let mut ch = w.sheets[0].charts[0].clone();
        refresh_chart_from_sheets(&mut ch, &w.sheets, 0, None, SYS);
        assert_eq!(ch.analytics.waterfall_deltas, [index]);
        let effective = ch.effective_for_display();
        let bars = waterfall_bars(
            &effective.series[0],
            &effective.analytics.waterfall_totals,
            &effective.analytics.waterfall_deltas,
        );
        let last = bars.last().unwrap();
        assert_eq!(last.label, "净调整");
        assert_eq!((last.y_start, last.y_end), (900., 905.));
    }
}
#[test]
fn m4x1220_only_hidden_bubble_size_retains_paired_xy_in_saved_workbook() {
    let mut w = source();
    let mut sizes = Sheet::new("Size");
    for r in 0..3 {
        num(&mut w.sheets[0], r, 5, 11. * (r + 1) as f64);
        num(&mut w.sheets[0], r, 6, 100. * (r + 1) as f64);
        num(&mut sizes, r, 0, 31. + r as f64);
    }
    sizes.hidden_rows_user.insert(1);
    w.sheets.push(sizes);
    let mut ch = chart(ChartKind::Bubble, vec![]);
    ch.style.plot_vis_only = true;
    let s = &mut ch.series[0];
    s.cat_ref = "Data!F1:F3".into();
    s.val_ref = "Data!G1:G3".into();
    s.size_ref = "Size!A1:A3".into();
    refresh_chart_from_sheets(&mut ch, &w.sheets, 0, None, SYS);
    w.sheets[0].charts.push(ch);
    w.sheets[0].charts_dirty = true;
    let saved = reopen(&w);
    for book in [&w, &saved] {
        let series = &book.sheets[0].charts[0].series[0];
        assert_eq!(series.xv, [11., 33.]);
        assert_eq!(series.vals, [100., 300.]);
        assert_eq!(series.sizes, [31., 33.]);
    }
    // Native in-place cache patching must also restore X/Y when only the
    // Size sheet was edited and no hidden row remains anywhere.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("unhide.xlsx");
    xlsx::save(&path, &w).unwrap();
    let part = saved.sheets[0].charts[0].part.clone();
    let read_part = || {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let mut xml = String::new();
        std::io::Read::read_to_string(&mut zip.by_name(&part).unwrap(), &mut xml).unwrap();
        xml
    };
    let extension = r#"<c:ser xmlns:vendor="urn:m4x18" vendor:keep="yes">"#;
    let original = read_part().replacen("<c:ser>", extension, 1);
    assert!(original.contains(extension));
    crate::patch::append_entry(&path, &part, original.as_bytes()).unwrap();
    let mut book = xlsx::load(&path).unwrap();
    let mut edited = book.sheets[0].charts[0].clone();
    assert_eq!(edited.series[0].source_hidden, [1]);
    edited.title = "Edited title".into();
    crate::chart_write::replace_edited_chart(
        &path, &book, "Data", &edited, &[], &Default::default(),
    ).unwrap();
    let titled = read_part();
    assert!(titled.contains(extension) && titled.contains("Edited title"));
    book.sheets[1].hidden_rows_user.clear();
    book.sheets[1].hidden_rows.clear();
    let chart = &book.sheets[0].charts[0];
    crate::chart_write::patch_existing_chart_in_place(
        &path, &book, "Data", chart, false, false, true, &["Size"],
    ).unwrap();
    let xml = read_part();
    assert!(xml.contains(extension));
    let raw = parse_chart(&xml).unwrap();
    assert_eq!(raw.series[0].xv, [11., 22., 33.]);
    assert_eq!(raw.series[0].vals, [100., 200., 300.]);
    assert_eq!(raw.series[0].sizes, [31., 32., 33.]);
}
