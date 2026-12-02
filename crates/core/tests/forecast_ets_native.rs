use sheetcore::{formula, Workbook};

fn value(expr: &str) -> f64 {
    formula::eval_formula(&Workbook::new_blank(), 0, expr).to_number().unwrap()
}

fn close(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-8 * expected.abs().max(1.0), "{actual} vs {expected}");
}

#[test]
fn grouping_completion_and_short_series_use_the_same_timeline() {
    for (aggregate, result) in [(1, 32.0), (2, 3.0), (3, 3.0), (4, 57.0), (5, 32.0), (6, 7.0), (7, 67.0)] {
        let formula = format!("=FORECAST.ETS(3,{{5,3,30}},{{2,1,2}},0,1,{aggregate})");
        close(value(&formula), result);
    }
    let missing = "{3,4,3,8,4},{1,4,5,6,7}";
    let regular = "{1,2,3,4,5,6,7}";
    for (completion, filled) in [(0, "{3,0,0,4,3,8,4}"), (1, "{3,3.33333333333333,3.66666666666667,4,3,8,4}")] {
        close(value(&format!("=FORECAST.ETS(8,{missing},0,{completion})")),
            value(&format!("=FORECAST.ETS(8,{filled},{regular},0)")));
    }
    close(value("=FORECAST.ETS(3,{3,5},{1,2},4)"), 7.0);
}

#[test]
fn additive_innovations_and_fractional_confidence_match_excel() {
    let input = "{0,0,1},{1,2,3}";
    let stat = |n| value(&format!("=FORECAST.ETS.STAT({input},{n},0)"));
    close(stat(1), 0.1);
    close(stat(2), 0.099);
    let ci = |t| value(&format!("=FORECAST.ETS.CONFINT({t},{input},0.95,0)"));
    close(ci(3.25), 0.5 * ci(4.0));
    close((ci(5.0) / ci(4.0)).powi(2), 1.0 + (stat(1) + stat(2)).powi(2));
    close(value(&format!("=FORECAST.ETS.CONFINT(4,{input},0,0)")), 0.0);
    assert_eq!(formula::eval_formula(&Workbook::new_blank(), 0,
        &format!("=FORECAST.ETS.CONFINT(3,{input},0.95,0)")).display(), "#NUM!");
}

#[test]
fn short_seasonal_histories_and_holdout_prediction_determine_the_fit() {
    let short = "{3,1,2,3},{1,2,3,4}";
    close(value(&format!("=FORECAST.ETS(5,{short},0)")), 2.9159100335714263);
    let seasonal = "{3,1,2,3,0,5,4,2},{1,2,3,4,5,6,7,8}";
    close(value(&format!("=FORECAST.ETS(9,{seasonal},4)")), 0.8973937092861903);
    close(value(&format!("=FORECAST.ETS.STAT({seasonal},3,4)")), 0.25);
    close(value(&format!("=FORECAST.ETS.CONFINT(10,{seasonal},0.95,4)")), 4.997210385879959);
    let values = (0..20).map(|i| (i * i).to_string()).collect::<Vec<_>>().join(",");
    let timeline = (1..=20).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let series = format!("{{{values}}},{{{timeline}}}");
    close(value(&format!("=FORECAST.ETS.STAT({series},2,0)")), 0.249);
    close(value(&format!("=FORECAST.ETS(21,{series},0)")), 389.5059355001049);
}

#[test]
fn an_unstable_local_trend_uses_the_last_observation_and_original_slope() {
    let short = "{0,0.91,-0.18},{1,2,3}";
    close(value(&format!("=FORECAST.ETS.STAT({short},2,0)")), 0.001);
    close(value(&format!("=FORECAST.ETS(4,{short},0)")), -0.27);
}

#[test]
fn calendar_forecasts_advance_whole_months_and_use_the_numeric_step_for_other_axes() {
    // January, February and March 2020 are 31 and 29 days apart.
    close(value("=FORECAST.ETS(43922,{3,5,7},{43831,43862,43891},0)"), 9.0);
    close(value("=FORECAST.ETS(46021,{3,5,7,9,11},{46000,46004,46008,46012,46017},0)"), 13.0);
}

#[test]
fn automatic_seasonality_requires_two_and_a_half_observed_cycles() {
    let values = "{1,7,7,13,9,13,3,16,21,19,25,25,31,27,31,21,34,39,37,43}";
    let times = "{100,110,120,130,140,150,160,170,180,190,200,210,220,230,240,250,260,270,280,290}";
    close(value(&format!("=FORECAST.ETS.SEASONALITY({values},{times})")), 0.0);
    close(value(&format!("=FORECAST.ETS(100,{values},{times},1)")), 2.141118212589546);
    close(value(&format!("=FORECAST.ETS.CONFINT(300,{values},{times},0.95,1)")), 8.661717125400553);
}
