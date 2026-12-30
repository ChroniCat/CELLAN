use crate::{
    chart_svg::render_chart_svg,
    charts::{Chart, ChartKind, Series},
    model::{DateSystem, Workbook},
    print, xlsx,
};

fn annual(kind: ChartKind) -> Chart {
    let mut chart = Chart {
        kind,
        anchor: (0, 0, 18, 6),
        legend: false,
        series: vec![
            Series {
                name: "Y1".into(),
                vals: vec![90., 10.],
                cats: vec!["Red".into(), "Blue".into()],
                ..Default::default()
            },
            Series {
                name: "Y2".into(),
                vals: vec![20., 180.],
                cats: vec!["R2".into(), "B2".into()],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    chart.analytics.show_center_kpi = true;
    chart.analytics.center_kpi_title = "Sum".into();
    chart.style.hole_size = 60;
    chart
}
fn book(c: &Chart) -> Workbook {
    let mut w = Workbook::new_blank();
    w.sheets[0].page.print_area = Some((0, 0, 19, 7));
    w.sheets[0].charts.push(c.clone());
    w.sheets[0].charts_dirty = true;
    w
}
#[test]
fn m4_1260_both_rings_and_outer_total_reach_preview_and_pdf() {
    let mut c = annual(ChartKind::Doughnut);
    c.series[0].vals = vec![10., 20.];
    c.series[1].vals = vec![100., 200.];
    let dir = tempfile::tempdir().unwrap();
    for (a, b, total, count) in [
        (false, true, "30", 3),
        (true, false, "300", 3),
        (false, false, "300", 5),
    ] {
        c.series[0].hidden = a;
        c.series[1].hidden = b;
        let mut preview = print::Out::default();
        print::draw_chart_in_bounds(&c, (0., 0., 360., 180.), false, &mut preview);
        let w = book(&c);
        let file = dir.path().join("annual.pdf");
        let font = crate::pdf::Font::parse_static(include_bytes!(
            "../../../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf"
        ))
        .unwrap();
        print::export_pdf_pages_with_fonts(&w, 0, &file, font, None, None, None).unwrap();
        let pdf = crate::pdf_import::inspect_pdf(
            &std::fs::read(file).unwrap(),
            &Default::default(),
            &Default::default(),
        )
        .unwrap();
        assert!(
            pdf.preview_rows.iter().flatten().any(|v| v == total),
            "{:?}",
            pdf.preview_rows
        );
        assert!(preview.texts.iter().any(|t| t.text == total));
        assert_eq!(preview.polys.len(), count);
        assert_eq!(preview.stroke_polys.len(), usize::from(count == 5));
        if count == 5 {
            let radius = |k: usize| {
                let points = &preview.polys[k].0;
                (points[1].0 - points[0].0).hypot(points[1].1 - points[0].1)
            };
            assert!(radius(0) > radius(2));
        }
    }
}
#[test]
fn m4_1427_svg_legend_slices_and_total_use_visible_rings() {
    for kind in [ChartKind::Pie, ChartKind::Doughnut] {
        let mut c = annual(kind);
        c.legend = true;
        c.show_labels = true;
        c.series[0].hidden = true;
        let svg = render_chart_svg(&c, 960., 560., DateSystem::D1900);
        assert!(svg.contains(">R2<") && svg.contains(">B2<"));
        assert!(svg.contains(">20<") && svg.contains(">180<"), "{svg}");
        assert_eq!(svg.matches("<path ").count(), 2);
        assert_eq!(svg.contains(">200<"), kind == ChartKind::Doughnut);
        c.series[0].hidden = false;
        let svg = render_chart_svg(&c, 960., 560., DateSystem::D1900);
        assert_eq!(
            svg.matches("<path ").count(),
            if kind == ChartKind::Doughnut { 4 } else { 2 }
        );
        assert_eq!(svg.contains(">200<"), kind == ChartKind::Doughnut);
    }
}
#[test]
fn m4_1430_svg_secondary_bars_keep_their_own_zero() {
    let mut c = annual(ChartKind::Column);
    c.series[0].vals = vec![-2., 2., 1.];
    c.series[1].vals = vec![0., 10., 50.];
    c.series[1].secondary = true;
    c.y_axis.max = Some(10.);
    c.y2_axis.min = Some(0.);
    c.y2_axis.max = Some(100.);
    for min in [0., -10.] {
        c.y_axis.min = Some(min);
        c.sync_axis_compat();
        let svg = render_chart_svg(&c, 960., 560., DateSystem::D1900);
        let doc = roxmltree::Document::parse(&svg).unwrap();
        let heights: Vec<f32> = doc
            .descendants()
            .filter(|n| n.tag_name().name() == "rect" && n.attribute("fill") == Some("#0EA5E9"))
            .map(|n| n.attribute("height").unwrap().parse().unwrap())
            .collect();
        assert_eq!(heights.len(), 3);
        assert!(
            heights[0] <= 1. && heights[1] > 10. && (heights[2] - heights[1] * 5.).abs() < 0.4,
            "{heights:?}"
        );
    }
}
#[test]
fn m4_1400_filtered_pie_writes_visible_values_and_keeps_other_series() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = annual(ChartKind::Column);
    c.series[0].hidden = true;
    c.series[0].val_ref = "Sheet1!$B$2:$B$3".into();
    c.series[1].val_ref = "Sheet1!$C$2:$C$3".into();
    c.kind = ChartKind::Pie;
    c.sync_axis_compat();
    let mut w = book(&c);
    w.sheets[0].name = "Sheet1".into();
    for (i, s) in c.series.iter().enumerate() {
        for (j, &v) in s.vals.iter().enumerate() {
            w.sheets[0].set(
                j as u32 + 1,
                i as u32 + 1,
                crate::model::Cell {
                    value: crate::model::Value::Number(v),
                    formula: None,
                },
            );
        }
    }
    for n in 0..2 {
        let f = dir.path().join(format!("round{n}.xlsx"));
        xlsx::save(&f, &w).unwrap();
        let bytes = crate::fixups::read_part_file(&f, "xl/charts/chart1.xml").unwrap();
        let xml = std::str::from_utf8(&bytes).unwrap();
        let doc = roxmltree::Document::parse(xml).unwrap();
        let pie = doc
            .descendants()
            .find(|x| x.tag_name().name() == "pieChart")
            .unwrap();
        let ser: Vec<_> = pie
            .children()
            .filter(|x| x.tag_name().name() == "ser")
            .collect();
        assert_eq!(ser.len(), 1);
        assert!(
            ser[0]
                .descendants()
                .any(|x| x.tag_name().name() == "f" && x.text() == Some("Sheet1!$C$2:$C$3"))
        );
        w = xlsx::load(&f).unwrap();
        let saved = &w.sheets[0].charts[0].series;
        assert_eq!(saved.len(), 2);
        for (actual, expected) in saved.iter().zip(&c.series) {
            assert_eq!(actual.val_ref, expected.val_ref);
            assert_eq!(actual.vals, expected.vals);
            assert_eq!(actual.hidden, expected.hidden);
        }
    }
}
