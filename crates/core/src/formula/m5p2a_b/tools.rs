#![cfg(test)]

use super::*;
use crate::{
    model::DateSystem::D1900,
    sort_filter::{DynamicFilter, Filter},
};

#[test]
fn m5p2a_434_average_filter_does_not_keep_equal_values_or_drop_cent_differences() {
    for (values, below, above) in [
        (vec![0.1; 3], vec![], vec![]),
        (vec![0.1, 0.2, 0.3], vec![1], vec![3]),
        (vec![1e308; 2], vec![], vec![]),
        (vec![1e12 - 0.01, 1e12, 1e12 + 0.01], vec![1], vec![3]),
    ] {
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(0, 0, text("金额"));
        for (i, &v) in values.iter().enumerate() {
            wb.sheet_mut(0).set(i as u32 + 1, 0, num(v));
        }
        let n = values.len() as u32;
        for (kind, want) in [
            (DynamicFilter::BelowAverage, below),
            (DynamicFilter::AboveAverage, above),
        ] {
            let mut filter = Filter::new(0, 0, n, 0);
            filter.dynamic_filters.insert(0, kind);
            let hidden = filter.hidden_row_intervals_in_workbook(&wb, 0);
            let visible = (1..=n).filter(|i| !hidden.contains(i)).collect::<Vec<_>>();
            assert_eq!(visible, want, "{values:?}");
        }
    }
}

#[test]
fn m5p2a_1458_by_header_aggregation_rejects_overflow_but_keeps_finite_means() {
    use crate::{merge_tables::*, sheet_split::SplitControl};
    let run = |x: f64, y: f64, func, grand| {
        let mut w = Workbook::new_blank();
        let sh = w.sheet_mut(0);
        sh.set(0, 0, text("编号"));
        sh.set(0, 1, text("金额"));
        for (r, s, v) in [(1, "A", x), (2, if grand { "B" } else { "A" }, y)] {
            sh.set(r, 0, text(s));
            sh.set(r, 1, num(v));
        }
        let opts = MergeOptions {
            mode: MergeMode::AggregateByKey,
            header_mode: HeaderMode::ManualRow(1),
            include_source_cols: false,
            sheet_name_prefix: false,
            include_grand_total: grand,
            target: MergeTarget::NewWorkbook,
            agg_key_columns: vec!["编号".into()],
            agg_value_columns: vec![AggregateColumnSpec {
                header_key: "金额".into(),
                title: "金额".into(),
                func,
            }],
            ..Default::default()
        };
        let src = MergeSource {
            book_label: "x.xlsx".into(),
            book_stem: "x".into(),
            book: &w,
            sheet_index: 0,
            is_current_book: false,
        };
        execute_sources(&[src], D1900, &opts, &SplitControl::default())
            .map(|r| build_detached_workbook(r, D1900, "合并".into()))
    };
    for grand in [false, true] {
        for (x, y, want) in [
            (9.1e307, 9.1e307, 9.1e307),
            (1e308, -1e308, 0.),
            (100., 200., 150.),
        ] {
            let mut w = run(x, y, AggregateFunc::Average, grand).unwrap();
            assert_eq!(
                w.sheet(0).value(if grand { 3 } else { 1 }, 1),
                Value::Number(want)
            );
            recalc_all_force(&mut w);
            assert_eq!(
                w.sheet(0).value(if grand { 3 } else { 1 }, 1),
                Value::Number(want)
            );
        }
        assert!(run(9.1e307, 9.1e307, AggregateFunc::Sum, grand).is_err());
    }
}

#[test]
fn m5p2a_1326_r_squared_for_a_flat_trend_is_independent_of_units() {
    use crate::{
        chart_engine::compute_trendline,
        chart_svg::render_chart_svg,
        charts::{Chart, ChartKind, Series, Trendline, TrendlineKind},
    };
    for scale in [1., 1e-9] {
        let vals = vec![scale, 2. * scale, scale];
        let tl = Trendline {
            kind: TrendlineKind::Linear,
            show_equation: true,
            show_r2: true,
            ..Default::default()
        };
        let fit = compute_trendline(&[(1., scale), (2., 2. * scale), (3., scale)], &tl).unwrap();
        assert_eq!(fit.r_squared, Some(0.), "scale {scale}");
        let chart = Chart {
            kind: ChartKind::Line,
            series: vec![Series {
                vals,
                trendlines: vec![tl],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(render_chart_svg(&chart, 640., 400., D1900).contains("R² = 0.0000"));
    }
}

#[test]
fn m5p2a_1353_small_series_keep_their_season_and_explain_only_the_fitted_variation() {
    for scale in [1., 1e-11] {
        let values: Vec<_> = (0..32)
            .map(|i| if i % 2 == 0 { 10. * scale } else { 20. * scale })
            .collect();
        for season in [None, Some(1), Some(2)] {
            let fit = crate::forecast::ets(&values, 1, season, 0.95).unwrap();
            assert_eq!(fit.season_len, season.unwrap_or(2), "scale {scale}");
            let ss = values
                .iter()
                .zip(&fit.fitted)
                .map(|(y, f)| ((y - f) / scale).powi(2))
                .sum::<f64>();
            let r2 = (1. - ss / (32. * 25.)).clamp(-1., 1.);
            assert!((fit.r2 - r2).abs() < 1e-10, "{} vs {r2}", fit.r2);
        }
    }
}
