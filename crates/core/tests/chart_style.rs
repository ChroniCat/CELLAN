//! D3：图表的颜色 / 坐标轴标题 / Y 轴范围能写出去、也能读回来

use sheetcore::charts::{Chart, ChartKind, Series};

fn sample() -> Chart {
    Chart {
        kind: ChartKind::Column,
        title: "销量".into(),
        series: vec![
            Series {
                name: "一季".into(),
                cats: vec!["甲".into(), "乙".into()],
                vals: vec![1.0, 2.0],
                name_ref: "Sheet1!$B$1".into(),
                cat_ref: "Sheet1!$A$2:$A$3".into(),
                val_ref: "Sheet1!$B$2:$B$3".into(),
                color: Some([0xE0, 0x4A, 0x2F]),
                ..Series::default()
            },
            Series {
                name: "二季".into(),
                cats: vec!["甲".into(), "乙".into()],
                vals: vec![3.0, 4.0],
                name_ref: "Sheet1!$C$1".into(),
                cat_ref: "Sheet1!$A$2:$A$3".into(),
                val_ref: "Sheet1!$C$2:$C$3".into(),
                color: Some([0x2E, 0x86, 0xC1]),
                ..Series::default()
            },
        ],
        legend: true,
        anchor: (0, 0, 8, 6),
        legend_pos: "r".into(),
        axis_x: "月份".into(),
        axis_y: "件数".into(),
        y_fmt: "0.0".into(),
        y_min: Some(0.0),
        y_max: Some(100.0),
        ..Chart::default()
    }
}

#[test]
fn chart_xml_carries_color_and_axes() {
    let xml = sheetcore::chart_write::chart_xml_for_test(&sample());
    assert!(xml.contains("E04A2F"), "系列颜色没写进去:\n{xml}");
    assert!(xml.contains("2E86C1"), "第二个系列颜色没写进去");
    assert!(xml.contains("月份"), "X 轴标题没写进去");
    assert!(xml.contains("件数"), "Y 轴标题没写进去");
    assert!(xml.contains("<c:min val=\"0\"/>"));
    assert!(xml.contains("max val=\"100\""), "Y 轴上限没写进去");
}

#[test]
fn parse_reads_back_color_and_axes() {
    let xml = sheetcore::chart_write::chart_xml_for_test(&sample());
    let ch = sheetcore::charts::parse_chart(&xml).expect("解析失败");
    assert_eq!(ch.series.len(), 2);
    assert_eq!(ch.series[0].color, Some([0xE0, 0x4A, 0x2F]), "颜色没读回来");
    assert_eq!(ch.series[1].color, Some([0x2E, 0x86, 0xC1]));
    assert_eq!(ch.axis_x, "月份");
    assert_eq!(ch.axis_y, "件数");
    assert_eq!(ch.y_min, Some(0.0));
    assert_eq!(ch.y_max, Some(100.0));
}

#[test]
fn first_secondary_scatter_series_preserves_unique_axes_and_series_ids() {
    let mut ch = sample();
    ch.kind = ChartKind::Combo;
    let mut extra = ch.series[0].clone();
    extra.name = "third".into();
    ch.series.push(extra);
    for i in [0, 2] {
        ch.series[i].secondary = true;
        ch.series[i].kind = Some(ChartKind::Scatter);
        ch.series[i].xv = vec![2., 8.];
    }
    let xml = sheetcore::chart_write::chart_xml_for_test(&ch);
    for tag in ["<c:catAx><c:axId val=\"1\"/>", "<c:valAx><c:axId val=\"2\"/>",
                "<c:valAx><c:axId val=\"3\"/>", "<c:valAx><c:axId val=\"4\"/>"] {
        assert_eq!(xml.matches(tag).count(), 1, "{tag}");
    }
    for i in 0..3 {
        assert_eq!(xml.matches(&format!("<c:idx val=\"{i}\"/>")).count(), 1);
    }
    let parsed = sheetcore::charts::parse_chart(&xml).unwrap();
    assert_eq!(parsed.kind, ChartKind::Combo);
    assert_eq!(parsed.series.iter().map(|s| s.secondary).collect::<Vec<_>>(), [true, false, true]);
    assert_eq!(parsed.series[0].kind, Some(ChartKind::Scatter));
    assert_eq!(parsed.series[2].name, "third");
    let mut scatter = sample();
    scatter.kind = ChartKind::Scatter;
    scatter.series[0].secondary = true;
    let xml = sheetcore::chart_write::chart_xml_for_test(&scatter);
    assert_eq!(xml.matches("<c:scatterChart>").count(), 2);
    assert!(!xml.contains("<c:barChart>"));
}
