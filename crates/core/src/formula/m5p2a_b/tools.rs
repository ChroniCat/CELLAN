use super::*;
use crate::{
    model::DateSystem::D1900,
    sort_filter::{DynamicFilter, Filter},
};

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
