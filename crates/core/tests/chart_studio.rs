use sheetcore::chart_engine::{
    analyze_selection, build_smart_chart, chart_has_visible_data_labels, chart_label_capabilities,
    clear_all_data_labels, compose_data_label, compute_box_whisker, compute_error_bar_deltas,
    compute_funnel, compute_histogram, compute_treemap, compute_trendline, compute_waterfall,
    effective_label_position, enable_default_data_labels, pie_labels_use_callout,
    switch_row_column,
};
use sheetcore::chart_svg::render_chart_svg;
use sheetcore::chart_write::chart_xml_for_test;
use sheetcore::charts::{
    parse_chart, refresh_chart_from_sheets, AxisConfig, BlankPolicy, Chart, ChartKind,
    ChartThemeId, ErrorBar, ErrorBarDir, ErrorBarKind, LineDash, MarkerStyle, RefLineAxis,
    RefLineMode, ReferenceLine, Series, Trendline, TrendlineKind,
};
use sheetcore::model::{Cell, DateSystem, Sheet, Value, Workbook};
use sheetcore::print::{page_ops, paginate};
use sheetcore::undo::{ChartUndoEdit, UndoStack};
use sheetcore::xlsx;

fn num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn txt(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn sample_series() -> Vec<Series> {
    vec![
        Series {
            name: "营收".into(),
            cats: vec!["1月".into(), "2月".into(), "3月".into(), "4月".into(), "5月".into()],
            vals: vec![120.0, 155.0, 142.0, 188.0, 220.0],
            xv: vec![1.0, 2.0, 3.0, 4.0, 5.0],
            sizes: vec![10.0, 18.0, 15.0, 26.0, 35.0],
            name_ref: "Sheet1!$B$1".into(),
            cat_ref: "Sheet1!$A$2:$A$6".into(),
            val_ref: "Sheet1!$B$2:$B$6".into(),
            size_ref: "Sheet1!$C$2:$C$6".into(),
            color: Some([37, 99, 235]),
            smooth: true,
            marker: MarkerStyle::Diamond,
            line_width: 2.5,
            dash: LineDash::Solid,
            trendlines: vec![Trendline {
                kind: TrendlineKind::Linear,
                forward: 2.0,
                backward: 0.0,
                show_equation: true,
                show_r2: true,
                color: Some([220, 76, 62]),
                dash: LineDash::Dash,
                ..Default::default()
            }],
            error_bars: Some(ErrorBar {
                kind: ErrorBarKind::Percent(8.0),
                dir: ErrorBarDir::Both,
                color: None,
            }),
            ..Default::default()
        },
        Series {
            name: "毛利率".into(),
            cats: vec!["1月".into(), "2月".into(), "3月".into(), "4月".into(), "5月".into()],
            vals: vec![0.24, 0.27, 0.26, 0.31, 0.34],
            xv: vec![1.0, 2.0, 3.0, 4.0, 5.0],
            name_ref: "Sheet1!$C$1".into(),
            cat_ref: "Sheet1!$A$2:$A$6".into(),
            val_ref: "Sheet1!$C$2:$C$6".into(),
            kind: Some(ChartKind::Line),
            secondary: true,
            ..Default::default()
        },
    ]
}

#[test]
fn all_22_chart_kinds_ooxml_write_and_parse_roundtrip() {
    for &kind in ChartKind::all_creatable() {
        let mut ch = Chart {
            kind,
            title: format!("测试-{}", kind.label()),
            subtitle: "2026 Q1 经营复盘".into(),
            series: sample_series(),
            legend: true,
            legend_pos: "b".into(),
            anchor: (2, 3, 18, 12),
            show_labels: true,
            source_range: "Sheet1!$A$1:$C$6".into(),
            ..Default::default()
        };
        ch.style.theme = ChartThemeId::Financial;
        ch.style.rounded_bars = true;
        ch.style.hole_size = 62;
        ch.style.first_slice_ang = 45;
        ch.style.pie_explosion = 8;
        ch.style.blank_policy = BlankPolicy::Span;
        ch.y_axis = AxisConfig {
            title: "金额(万元)".into(),
            min: Some(0.0),
            max: Some(300.0),
            major_unit: Some(50.0),
            log_base: Some(10.0),
            reverse: true,
            num_fmt: "¥#,##0".into(),
            show_major_grid: true,
            show_minor_grid: true,
            hidden: false,
            ..AxisConfig::default()
        };
        ch.sync_axis_compat();
        ch.ref_lines.push(ReferenceLine {
            label: "目标线".into(),
            axis: RefLineAxis::YPrimary,
            mode: RefLineMode::Fixed(180.0),
            color: [16, 185, 129],
            dash: LineDash::Dash,
        });
        ch.ref_lines.push(ReferenceLine {
            label: "安全带".into(),
            axis: RefLineAxis::YPrimary,
            mode: RefLineMode::Band {
                low: 130.0,
                high: 210.0,
            },
            color: [59, 130, 246],
            dash: LineDash::Solid,
        });
        ch.analytics.highlight_extrema = true;
        ch.analytics.show_growth_badge = true;
        ch.analytics.show_summary_bar = true;
        ch.analytics.show_pareto_line = true;
        ch.analytics.hist_bins = Some(6);
        ch.analytics.waterfall_totals = vec![4];
        ch.analytics.show_center_kpi = true;
        ch.analytics.center_kpi_title = "总营收".into();

        let xml = chart_xml_for_test(&ch);
        // 核对 <c:min> 与 <c:max> 为独立的合法 OOXML 元素（修复旧版 malformed XML 缺陷）
        if kind.is_cartesian() {
            assert!(
                xml.contains(r#"<c:min val="0"/>"#) && xml.contains(r#"<c:max val="300"/>"#),
                "{kind:?}: scaling min/max must be separate valid elements"
            );
            assert!(
                !xml.contains(r#"min val="0" max"#),
                "{kind:?}: must not emit malformed combined min/max tag"
            );
        }

        let parsed = parse_chart(&xml).unwrap_or_else(|| panic!("parse_chart failed for {kind:?}"));
        assert_eq!(parsed.kind, kind, "kind mismatch after XML roundtrip");
        assert_eq!(parsed.title, ch.title);
        assert_eq!(parsed.subtitle, ch.subtitle);
        assert_eq!(parsed.style.theme, ChartThemeId::Financial);
        assert_eq!(parsed.style.blank_policy, BlankPolicy::Span);
        assert_eq!(parsed.source_range, ch.source_range);
        assert_eq!(parsed.analytics.highlight_extrema, true);
        assert_eq!(parsed.analytics.show_growth_badge, true);
        assert_eq!(parsed.analytics.show_summary_bar, true);
        assert_eq!(parsed.analytics.hist_bins, Some(6));
        assert_eq!(parsed.analytics.waterfall_totals, vec![4]);
        assert_eq!(parsed.ref_lines.len(), 2);
        assert!(!parsed.series.is_empty());
        if !matches!(kind, ChartKind::Pie | ChartKind::Doughnut | ChartKind::Radar) {
            assert_eq!(parsed.series[0].trendlines.len(), 1, "{kind:?} trendline");
            assert!(parsed.series[0].error_bars.is_some(), "{kind:?} error_bars");
        } else if kind == ChartKind::Radar {
            assert!(
                parsed.series[0].trendlines.is_empty(),
                "Radar must not emit ECMA-376 illegal trendline"
            );
            assert!(
                parsed.series[0].error_bars.is_none(),
                "Radar must not emit ECMA-376 illegal errBars"
            );
        }
        if kind.is_cartesian() {
            let eff_y = parsed.effective_y_axis();
            assert_eq!(eff_y.min, Some(0.0));
            assert_eq!(eff_y.max, Some(300.0));
            assert_eq!(eff_y.log_base, Some(10.0));
            assert!(eff_y.reverse);
        }
    }
}

#[test]
fn blank_workbook_multi_sheet_chart_insert_edit_delete_save_reload_roundtrip() {
    let dir = std::env::temp_dir().join(format!(
        "cellan_chart_studio_rt_{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("fresh_charts.xlsx");
    let _ = std::fs::remove_file(&path);

    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("利润桥"));

    // Sheet1 销售数据 + 组合图
    {
        let sh0 = &mut wb.sheets[0];
        sh0.set(0, 0, txt("月份"));
        sh0.set(0, 1, txt("销售额"));
        sh0.set(0, 2, txt("增长率"));
        for (i, (m, v, r)) in [
            ("1月", 1000.0, 0.10),
            ("2月", 1450.0, 0.14),
            ("3月", 1800.0, 0.19),
            ("4月", 2150.0, 0.22),
        ]
        .iter()
        .enumerate()
        {
            let rr = (i + 1) as u32;
            sh0.set(rr, 0, txt(m));
            sh0.set(rr, 1, num(*v));
            sh0.set(rr, 2, num(*r));
        }
        let mut ch0 = build_smart_chart(
            sh0,
            &sh0.name,
            (0, 0, 4, 2),
            "月度经营双轴图",
            ChartKind::Combo,
            false,
            None,
            DateSystem::D1900,
        );
        ch0.anchor = (1, 5, 16, 13);
        ch0.placement = sheetcore::charts::ChartPlacement::CellFit;
        ch0.style.theme = ChartThemeId::DarkBi;
        ch0.ref_lines.push(ReferenceLine::default());
        sh0.charts.push(ch0);
        sh0.charts_dirty = true;
    }

    // Sheet2 财务瀑布图
    {
        let sh1 = &mut wb.sheets[1];
        sh1.set(0, 0, txt("科目"));
        sh1.set(0, 1, txt("金额"));
        for (i, (k, v)) in [
            ("期初", 500.0),
            ("主营收入", 320.0),
            ("成本支出", -180.0),
            ("费用", -90.0),
            ("期末合计", 550.0),
        ]
        .iter()
        .enumerate()
        {
            let rr = (i + 1) as u32;
            sh1.set(rr, 0, txt(k));
            sh1.set(rr, 1, num(*v));
        }
        let mut wf = build_smart_chart(
            sh1,
            &sh1.name,
            (0, 0, 5, 1),
            "利润瀑布图",
            ChartKind::Waterfall,
            false,
            None,
            DateSystem::D1900,
        );
        wf.anchor = (2, 4, 15, 11);
        wf.placement = sheetcore::charts::ChartPlacement::CellFit;
        sh1.charts.push(wf);
        sh1.charts_dirty = true;
    }

    // 1) 未保存的全新工作簿直接保存 → 两张表图表均落地
    xlsx::save(&path, &wb).expect("save fresh workbook with charts");
    let mut loaded = xlsx::load(&path).expect("reload workbook with charts");
    assert_eq!(loaded.sheets[0].charts.len(), 1);
    assert_eq!(loaded.sheets[1].charts.len(), 1);
    assert_eq!(loaded.sheets[0].charts[0].kind, ChartKind::Combo);
    assert_eq!(loaded.sheets[0].charts[0].style.theme, ChartThemeId::DarkBi);
    assert_eq!(loaded.sheets[0].charts[0].anchor, (1, 5, 16, 13));
    assert_eq!(loaded.sheets[0].charts[0].ref_lines.len(), 1);
    assert_eq!(loaded.sheets[1].charts[0].kind, ChartKind::Waterfall);
    assert_eq!(loaded.sheets[1].charts[0].anchor, (2, 4, 15, 11));

    // 2) 编辑 Sheet1 图表标题并删除 Sheet2 图表 → 二次保存并验证
    loaded.sheets[0].charts[0].title = "月度经营双轴图-修订版".into();
    loaded.sheets[0].charts[0].content_dirty = true;
    loaded.sheets[0].charts_dirty = true;

    let removed = loaded.sheets[1].charts.remove(0);
    assert!(!removed.part.is_empty() && !removed.drawing.is_empty());
    loaded.sheets[1]
        .deleted_charts
        .push((removed.drawing, removed.part));
    loaded.sheets[1].charts_dirty = true;

    xlsx::save(&path, &loaded).expect("resave after chart edit and delete");
    let loaded2 = xlsx::load(&path).expect("reload after edit and delete");
    assert_eq!(loaded2.sheets[0].charts.len(), 1);
    assert_eq!(loaded2.sheets[0].charts[0].title, "月度经营双轴图-修订版");
    assert!(loaded2.sheets[1].charts.is_empty(), "deleted chart must be gone");

    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
}

#[test]
fn chart_undo_edit_preserves_prior_cell_undo_history() {
    let mut wb = Workbook::new_blank();
    let mut undo = UndoStack::default();

    // 先做一次单元格编辑
    let sh_before = wb.sheets[0].clone();
    wb.sheets[0].set(0, 0, num(42.0));
    undo.push_cow_batch("输入数值", 0, &sh_before, &wb.sheets[0], (0, 0, 0));

    // 再插入图表
    let before = wb.sheets[0].charts.clone();
    let del_before = wb.sheets[0].deleted_charts.clone();
    wb.sheets[0].charts.push(Chart {
        kind: ChartKind::Waterfall,
        title: "损益桥".into(),
        ..Default::default()
    });
    undo.push_chart_edit(
        "插入财务瀑布图",
        (0, 0, 0),
        ChartUndoEdit {
            sheet: 0,
            charts_before: before,
            charts_after: wb.sheets[0].charts.clone(),
            deleted_before: del_before,
            deleted_after: wb.sheets[0].deleted_charts.clone(),
        },
    );

    // 撤销图表插入
    assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert!(wb.sheets[0].charts.is_empty());
    assert_eq!(wb.sheets[0].value(0, 0), Value::Number(42.0));

    // 之前单元格的历史仍然完好可撤销！
    assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheets[0].value(0, 0), Value::Empty);

    // 依次重做回来
    assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheets[0].value(0, 0), Value::Number(42.0));
    assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheets[0].charts.len(), 1);
    assert_eq!(wb.sheets[0].charts[0].kind, ChartKind::Waterfall);
}

#[test]
fn analytics_solvers_trendlines_error_bars_and_special_layouts_are_accurate() {
    // 1. Linear OLS: y = 2x + 3
    let pts: Vec<(f64, f64)> = (1..=6).map(|x| (x as f64, 2.0 * x as f64 + 3.0)).collect();
    let tl = Trendline {
        kind: TrendlineKind::Linear,
        forward: 2.0,
        show_equation: true,
        show_r2: true,
        ..Default::default()
    };
    let ct = compute_trendline(&pts, &tl).expect("linear fit");
    assert!((ct.r_squared.unwrap() - 1.0).abs() < 1e-9);
    let last_pt = ct.points.last().unwrap();
    assert!((last_pt.0 - 8.0).abs() < 1e-6);
    assert!((last_pt.1 - 19.0).abs() < 1e-6);

    // 2. Quadratic Polynomial: y = x^2 - 2x + 5
    let qpts: Vec<(f64, f64)> = (1..=7)
        .map(|x| {
            let xf = x as f64;
            (xf, xf * xf - 2.0 * xf + 5.0)
        })
        .collect();
    let qtl = Trendline {
        kind: TrendlineKind::Polynomial(2),
        ..Default::default()
    };
    let qct = compute_trendline(&qpts, &qtl).expect("poly2 fit");
    assert!((qct.r_squared.unwrap() - 1.0).abs() < 1e-6);

    // 3. Exponential, Log, Power, MovingAverage
    for kind in [
        TrendlineKind::Exponential,
        TrendlineKind::Logarithmic,
        TrendlineKind::Power,
        TrendlineKind::MovingAverage(2),
    ] {
        let res = compute_trendline(&pts, &Trendline { kind, ..Default::default() });
        assert!(res.is_some(), "trendline {kind:?} should succeed");
    }

    // 4. Error bars
    let vals = vec![10.0, 20.0, 30.0, 40.0];
    let fixed = compute_error_bar_deltas(
        &vals,
        &ErrorBar {
            kind: ErrorBarKind::Fixed(3.0),
            ..Default::default()
        },
    );
    assert_eq!(fixed, vec![3.0; 4]);
    let pct = compute_error_bar_deltas(
        &vals,
        &ErrorBar {
            kind: ErrorBarKind::Percent(10.0),
            ..Default::default()
        },
    );
    assert!((pct[1] - 2.0).abs() < 1e-9);

    // 5. Waterfall + Funnel + Treemap + Histogram + BoxWhisker
    let wf_s = Series {
        cats: vec!["期初".into(), "收入".into(), "费用".into(), "期末合计".into()],
        vals: vec![100.0, 60.0, -35.0, 125.0],
        ..Default::default()
    };
    let bars = compute_waterfall(&wf_s, &[]);
    assert_eq!(bars.len(), 4);
    assert!((bars[2].y_end - 125.0).abs() < 1e-9);

    let fn_s = Series {
        cats: vec!["曝光".into(), "点击".into(), "加购".into(), "成交".into()],
        vals: vec![1000.0, 400.0, 100.0, 50.0],
        ..Default::default()
    };
    let stages = compute_funnel(&fn_s);
    assert_eq!(stages.len(), 4);
    assert!((stages[1].step_conv.unwrap() - 0.4).abs() < 1e-9);
    assert!((stages[3].total_conv.unwrap() - 0.05).abs() < 1e-9);

    let tiles = compute_treemap(&fn_s, 0.0, 0.0, 400.0, 200.0);
    assert_eq!(tiles.len(), 4);
    let area: f32 = tiles.iter().map(|t| t.w * t.h).sum();
    assert!((area - 80_000.0).abs() < 50.0);

    let hist_s = Series {
        vals: (0..40).map(|i| (i % 10) as f64 * 5.0 + 1.0).collect(),
        ..Default::default()
    };
    let bins = compute_histogram(&hist_s, Some(5), true);
    assert_eq!(bins.len(), 5);
    assert!((bins.last().unwrap().cum_pct - 1.0).abs() < 1e-6);

    let bw_chart = Chart {
        kind: ChartKind::BoxWhisker,
        series: vec![Series {
            name: "延迟(ms)".into(),
            vals: vec![10.0, 12.0, 13.0, 14.0, 15.0, 16.0, 18.0, 120.0],
            ..Default::default()
        }],
        ..Default::default()
    };
    let boxes = compute_box_whisker(&bw_chart);
    assert_eq!(boxes.len(), 1);
    assert_eq!(boxes[0].outliers, vec![120.0], "120.0 must be detected as Tukey outlier");
}

#[test]
fn smart_advisor_switch_row_col_and_plot_vis_only_refresh() {
    let mut sh = Sheet::new("数据");
    sh.set(0, 0, txt("阶段"));
    sh.set(0, 1, txt("人数"));
    for (r, (k, v)) in [
        ("访问", 10000.0),
        ("注册", 3200.0),
        ("试算", 900.0),
        ("付费", 240.0),
    ]
    .iter()
    .enumerate()
    {
        sh.set((r + 1) as u32, 0, txt(k));
        sh.set((r + 1) as u32, 1, num(*v));
    }
    let (prof, recs) = analyze_selection(&sh, (0, 0, 4, 1), None, DateSystem::D1900);
    assert!(prof.monotonic_decreasing);
    assert!(recs.iter().any(|r| r.kind == ChartKind::Funnel));

    // 行列互换
    let mut ch = build_smart_chart(
        &sh,
        "数据",
        (0, 0, 4, 1),
        "转化分析",
        ChartKind::Column,
        false,
        None,
        DateSystem::D1900,
    );
    assert_eq!(ch.series.len(), 1);
    assert_eq!(ch.series[0].vals.len(), 4);
    assert!(switch_row_column(&mut ch, &[sh.clone()], 0, None, DateSystem::D1900));
    assert!(ch.style.switch_row_col);
    assert_eq!(ch.series.len(), 4);

    // 切回按列并验证 plot_vis_only 过滤筛选隐藏行
    assert!(switch_row_column(&mut ch, &[sh.clone()], 0, None, DateSystem::D1900));
    assert!(!ch.style.switch_row_col);
    sh.hidden_rows.insert(2); // 隐藏 "注册" 行
    ch.style.plot_vis_only = true;
    refresh_chart_from_sheets(&mut ch, &[sh.clone()], 0, None, DateSystem::D1900);
    assert_eq!(ch.series[0].vals.len(), 3, "hidden row should be filtered out");
    assert!(!ch.series[0].cats.contains(&"注册".to_string()));
}

#[test]
fn svg_export_and_pdf_print_support_all_advanced_chart_kinds() {
    for kind in [
        ChartKind::Column,
        ChartKind::ColumnStacked100,
        ChartKind::Bar,
        ChartKind::Line,
        ChartKind::Area,
        ChartKind::Combo,
        ChartKind::Waterfall,
        ChartKind::Funnel,
        ChartKind::Treemap,
        ChartKind::Histogram,
        ChartKind::BoxWhisker,
        ChartKind::Pie,
        ChartKind::Doughnut,
        ChartKind::Scatter,
        ChartKind::Bubble,
        ChartKind::Radar,
    ] {
        let mut ch = Chart {
            kind,
            title: format!("SVG-{}", kind.label()),
            subtitle: "自动导出验证".into(),
            series: sample_series(),
            legend: true,
            anchor: (0, 0, 12, 8),
            show_labels: true,
            ..Default::default()
        };
        ch.style.theme = if kind == ChartKind::Waterfall {
            ChartThemeId::DarkBi
        } else {
            ChartThemeId::CellanModern
        };
        ch.analytics.show_summary_bar = true;
        ch.analytics.show_center_kpi = true;
        ch.ref_lines.push(ReferenceLine::default());

        let svg = render_chart_svg(&ch, 800.0, 480.0, DateSystem::D1900);
        assert!(svg.starts_with("<?xml ") && svg.contains("<svg "), "{kind:?} svg header");
        assert!(svg.trim_end().ends_with("</svg>"), "{kind:?} svg footer");
        assert!(svg.contains(&ch.title), "{kind:?} svg title");

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, txt("x"));
        wb.sheets[0].charts.push(ch);
        let layout = paginate(&wb.sheets[0], &wb.sheets[0].page);
        let ops = page_ops(&wb, 0, &layout, 0);
        assert!(
            !ops.rects.is_empty() || !ops.lines.is_empty() || !ops.polys.is_empty() || !ops.texts.is_empty(),
            "{kind:?} PDF page_ops should emit drawing ops"
        );
    }
}

#[test]
fn all_22_chart_kinds_label_capabilities_svg_and_print_reflect_every_option() {
    let make_chart = |kind: ChartKind| -> Chart {
        Chart {
            kind,
            title: format!("标签测试-{}", kind.label()),
            series: vec![
                Series {
                    name: "营收".into(),
                    cats: vec!["Q1".into(), "Q2".into(), "Q3".into(), "Q4".into()],
                    vals: vec![120.0, 180.0, 150.0, 210.0],
                    xv: vec![10.0, 25.0, 40.0, 55.0],
                    sizes: vec![12.0, 24.0, 18.0, 32.0],
                    ..Default::default()
                },
                Series {
                    name: "利润".into(),
                    cats: vec!["Q1".into(), "Q2".into(), "Q3".into(), "Q4".into()],
                    vals: vec![40.0, 65.0, 52.0, 88.0],
                    xv: vec![12.0, 28.0, 44.0, 60.0],
                    sizes: vec![8.0, 16.0, 14.0, 22.0],
                    kind: (kind == ChartKind::Combo).then_some(ChartKind::Line),
                    secondary: kind == ChartKind::Combo,
                    ..Default::default()
                },
            ],
            legend: false,
            legend_pos: "b".into(),
            anchor: (0, 0, 14, 9),
            ..Default::default()
        }
    };

    // 1. 空图表与 Unknown 图表不应声明可用数据标签能力
    let empty_col = Chart { kind: ChartKind::Column, ..Default::default() };
    let empty_caps = chart_label_capabilities(&empty_col);
    assert!(!empty_caps.supports_legend);
    assert!(!empty_caps.supports_value && !empty_caps.supports_category && !empty_caps.supports_series);
    assert!(empty_caps.allowed_positions.is_empty());

    let unknown_ch = make_chart(ChartKind::Unknown);
    assert!(chart_label_capabilities(&unknown_ch).allowed_positions.is_empty());

    // 2. 箱线图按系列分箱 vs 按重复分类分箱的类别能力区分
    let bw_series = make_chart(ChartKind::BoxWhisker);
    let bw_series_caps = chart_label_capabilities(&bw_series);
    assert!(!bw_series_caps.supports_category);
    assert!(bw_series_caps.supports_series);

    let bw_cat = Chart {
        kind: ChartKind::BoxWhisker,
        series: vec![Series {
            name: "耗时".into(),
            cats: vec!["A组".into(), "A组".into(), "B组".into(), "B组".into()],
            vals: vec![10.0, 14.0, 22.0, 30.0],
            ..Default::default()
        }],
        ..Default::default()
    };
    let bw_cat_caps = chart_label_capabilities(&bw_cat);
    assert!(bw_cat_caps.supports_category);
    assert!(bw_cat_caps.supports_series);

    // 3. 饼图外侧牵引 vs 扇区内部的引导线能力联动
    let mut pie = make_chart(ChartKind::Pie);
    assert!(!pie_labels_use_callout(&pie));
    enable_default_data_labels(&mut pie);
    assert!(pie_labels_use_callout(&pie));
    pie.label_opts.position = "ctr".into();
    assert!(!pie_labels_use_callout(&pie));
    pie.label_opts.position = "outEnd".into();
    assert!(pie_labels_use_callout(&pie));

    // 4. 遍历全部 22 种可创建图型：校验能力矩阵、SVG 每个开关及位置切换均产生真实变化
    for &kind in ChartKind::all_creatable() {
        let mut base = make_chart(kind);
        clear_all_data_labels(&mut base);
        let caps = chart_label_capabilities(&base);
        assert!(caps.supports_legend, "{kind:?} should support legend");
        assert!(!chart_has_visible_data_labels(&base), "{kind:?} baseline should have no labels");
        assert!(
            caps.allowed_positions.contains(&effective_label_position(kind, "")),
            "{kind:?} effective default position must be in allowed_positions"
        );

        let svg_base = render_chart_svg(&base, 720.0, 420.0, DateSystem::D1900);

        // 图例开关与方位切换
        let mut with_leg = base.clone();
        with_leg.legend = true;
        with_leg.legend_pos = "b".into();
        let svg_leg_b = render_chart_svg(&with_leg, 720.0, 420.0, DateSystem::D1900);
        assert_ne!(svg_leg_b, svg_base, "{kind:?} enabling legend must change SVG");
        with_leg.legend_pos = "t".into();
        let svg_leg_t = render_chart_svg(&with_leg, 720.0, 420.0, DateSystem::D1900);
        with_leg.legend_pos = "r".into();
        let svg_leg_r = render_chart_svg(&with_leg, 720.0, 420.0, DateSystem::D1900);
        assert_ne!(svg_leg_b, svg_leg_t, "{kind:?} legend pos b vs t");
        assert_ne!(svg_leg_b, svg_leg_r, "{kind:?} legend pos b vs r");

        // 逐个勾选受支持的数据标签内容
        if caps.supports_value {
            let mut ch = base.clone();
            ch.show_labels = true;
            assert!(chart_has_visible_data_labels(&ch));
            let svg = render_chart_svg(&ch, 720.0, 420.0, DateSystem::D1900);
            assert_ne!(svg, svg_base, "{kind:?} show_labels must change SVG");
        }
        if caps.supports_category {
            let mut ch = base.clone();
            ch.label_opts.show_cat = true;
            assert!(chart_has_visible_data_labels(&ch));
            let svg = render_chart_svg(&ch, 720.0, 420.0, DateSystem::D1900);
            assert_ne!(svg, svg_base, "{kind:?} show_cat must change SVG");
        }
        if caps.supports_series {
            let mut ch = base.clone();
            ch.label_opts.show_ser = true;
            assert!(chart_has_visible_data_labels(&ch));
            let svg = render_chart_svg(&ch, 720.0, 420.0, DateSystem::D1900);
            assert_ne!(svg, svg_base, "{kind:?} show_ser must change SVG");
        }
        if caps.supports_percent {
            let mut ch = base.clone();
            ch.label_opts.show_pct = true;
            assert!(chart_has_visible_data_labels(&ch));
            let svg = render_chart_svg(&ch, 720.0, 420.0, DateSystem::D1900);
            assert_ne!(svg, svg_base, "{kind:?} show_pct must change SVG");
        }
        if caps.supports_leader_lines {
            let mut ch = base.clone();
            ch.label_opts.show_pct = true;
            ch.label_opts.position = "outEnd".into();
            ch.label_opts.leader_lines = false;
            let svg_no_lead = render_chart_svg(&ch, 720.0, 420.0, DateSystem::D1900);
            ch.label_opts.leader_lines = true;
            let svg_lead = render_chart_svg(&ch, 720.0, 420.0, DateSystem::D1900);
            assert_ne!(svg_no_lead, svg_lead, "{kind:?} leader_lines toggle must change SVG");
        }

        // 所有允许的标签位置在 SVG 中必须两两不同
        let mut pos_svgs = Vec::new();
        for &pos in caps.allowed_positions {
            let mut ch = base.clone();
            ch.show_labels = true;
            ch.label_opts.position = pos.into();
            let svg = render_chart_svg(&ch, 720.0, 420.0, DateSystem::D1900);
            pos_svgs.push((pos, svg));
        }
        for i in 0..pos_svgs.len() {
            for j in (i + 1)..pos_svgs.len() {
                assert_ne!(
                    pos_svgs[i].1, pos_svgs[j].1,
                    "{kind:?} SVG label position '{}' vs '{}' must differ",
                    pos_svgs[i].0, pos_svgs[j].0
                );
            }
        }
    }

    // 5. 100% 堆积图数值标签应显示原始数值而非乘以 100 的百分比；PDF 打印亦遵守标签开关
    for kind in [ChartKind::ColumnStacked100, ChartKind::AreaStacked100] {
        let mut ch = make_chart(kind);
        clear_all_data_labels(&mut ch);
        ch.show_labels = true;
        let svg = render_chart_svg(&ch, 720.0, 420.0, DateSystem::D1900);
        assert!(svg.contains(">120<"), "{kind:?} should render raw value 120 in SVG");
        assert!(!svg.contains("12000%"), "{kind:?} must not format raw value as 12000%");
    }

    for kind in [
        ChartKind::Pie,
        ChartKind::Funnel,
        ChartKind::Treemap,
        ChartKind::Scatter,
        ChartKind::Radar,
        ChartKind::BoxWhisker,
        ChartKind::ColumnStacked100,
    ] {
        let mut off = make_chart(kind);
        clear_all_data_labels(&mut off);
        let mut on = off.clone();
        on.show_labels = true;
        on.label_opts.show_ser = true;

        let mut wb_off = Workbook::new_blank();
        wb_off.sheets[0].set(0, 0, txt("x"));
        wb_off.sheets[0].charts.push(off);
        let ops_off = page_ops(&wb_off, 0, &paginate(&wb_off.sheets[0], &wb_off.sheets[0].page), 0);

        let mut wb_on = Workbook::new_blank();
        wb_on.sheets[0].set(0, 0, txt("x"));
        wb_on.sheets[0].charts.push(on);
        let ops_on = page_ops(&wb_on, 0, &paginate(&wb_on.sheets[0], &wb_on.sheets[0].page), 0);

        assert!(
            ops_on.texts.len() > ops_off.texts.len(),
            "{kind:?} PDF print should emit more text ops when labels enabled ({} vs {})",
            ops_on.texts.len(),
            ops_off.texts.len()
        );
    }

    // compose_data_label 顺序与裁剪契约
    let mut ch = make_chart(ChartKind::ColumnStacked);
    ch.show_labels = true;
    ch.label_opts.show_ser = true;
    ch.label_opts.show_cat = true;
    ch.label_opts.show_pct = true;
    let caps = chart_label_capabilities(&ch);
    assert_eq!(
        compose_data_label(&ch, caps, Some("营收"), Some("Q1"), Some("120"), Some("75%"), " · "),
        "营收 · Q1 · 120 · 75%"
    );
}
