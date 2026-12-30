#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1425_hidden_axes_suppress_all_associated_labels() {
    use crate::{
        charts::{Chart, ChartKind, Series},
        model::Workbook,
    };
    fn chart(k: ChartKind, s: Series) -> Chart {
        Chart {
            kind: k,
            title: "Start".into(),
            series: vec![s],
            ..Default::default()
        }
    }
    fn svg(ch: &Chart) -> String {
        render_chart_svg(ch, 960., 560., Workbook::new_blank().date_system)
    }
    let mut c = chart(
        ChartKind::Column,
        Series {
            cats: vec!["axRed".into(), "axBlue".into(), "axGreen".into()],
            vals: vec![-2., 2., 1.],
            ..Default::default()
        },
    );
    c.series.push(Series {
        secondary: true,
        vals: vec![0., 10., 50.],
        ..Default::default()
    });
    c.x_axis.title = "Xtest".into();
    c.y_axis.title = "Ytest".into();
    c.y2_axis.title = "Y2test".into();
    c.y_axis.min = Some(-10.);
    c.y_axis.max = Some(10.);
    c.y2_axis.min = Some(0.);
    c.y2_axis.max = Some(100.);
    c.sync_axis_compat();
    let visible = svg(&c);
    assert!(visible.contains("Xtest") && visible.contains("Ytest") && visible.contains("axRed"));
    for kind in [ChartKind::Column, ChartKind::Bar] {
        c.kind = kind;
        c.x_axis.hidden = true;
        c.y_axis.hidden = true;
        c.y2_axis.hidden = true;
        let s = svg(&c);
        for token in ["Xtest", "Ytest", "Y2test", "axRed", ">100<"] {
            assert!(!s.contains(token), "leaked {token} in {kind:?}");
        }
        c.y_axis.show_major_grid = false;
        let off = svg(&c);
        c.y_axis.show_major_grid = true;
        let on = svg(&c);
        assert!(on.matches("<line ").count() > off.matches("<line ").count());
    }
}

#[test]
fn m5p2c_q_1429_scatter_keeps_distant_cluster_in_both_orders() {
    use crate::{
        charts::{Chart, ChartKind, Series},
        model::Workbook,
    };
    fn chart(k: ChartKind, s: Series) -> Chart {
        Chart {
            kind: k,
            title: "Start".into(),
            series: vec![s],
            ..Default::default()
        }
    }
    fn svg(ch: &Chart) -> String {
        render_chart_svg(ch, 960., 560., Workbook::new_blank().date_system)
    }

    let mut results = vec![];
    for first in [true, false] {
        let mut data = (0..55)
            .flat_map(|i| (0..80).map(move |j| (j as f64, i as f64)))
            .collect::<Vec<_>>();
        data.push((200., 100.));
        if first {
            data.reverse();
        }
        let (xv, vals) = data.into_iter().unzip();
        let xml = svg(&chart(
            ChartKind::Scatter,
            Series {
                xv,
                vals,
                ..Default::default()
            },
        ));
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let mut points = doc
            .descendants()
            .filter(|n| n.tag_name().name() == "circle")
            .map(|el| {
                (
                    el.attribute("cx").unwrap().to_string(),
                    el.attribute("cy").unwrap().to_string(),
                )
            })
            .collect::<Vec<_>>();
        assert!(points.iter().any(|p| p.0.parse::<f64>().unwrap() > 660.));
        assert!(points.len() <= 4096);
        points.sort();
        results.push(points);
    }
    assert_eq!(results[0], results[1]);
}
