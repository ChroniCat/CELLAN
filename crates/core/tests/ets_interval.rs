use sheetcore::formula::{eval_formula, ErrKind, FValue};
use sheetcore::Workbook;

#[test]
fn irregular_intervals_preserve_bin_centers_and_chronological_order() {
    let wb = Workbook::new_blank();
    for (timeline, expected) in [
        ("0,94,194,301", FValue::Number(100.5)),
        ("0,100,207,301", FValue::Number(100.5)),
        ("0,90,190,301", FValue::Number(90.0)),
        ("0,100,190,301", FValue::Error(ErrKind::Num)),
        ("0,89,189,299", FValue::Error(ErrKind::Num)),
        ("400,500,600,710", FValue::Number(100.0)),
    ] {
        let f = format!("FORECAST.ETS.STAT({{1,2,3,4}},{{{timeline}}},8,0)");
        assert_eq!(eval_formula(&wb, 0, &f), expected, "{timeline}");
    }
}

#[test]
fn fractional_historical_forecasts_follow_the_forward_seasonal_segment() {
    let wb = Workbook::new_blank();
    let values = "{1,3,3,5,9,11,11,13,17,19,19,21,25,27,27,29,33,35,35,37}";
    let times = "{100,110,120,130,140,150,160,170,180,190,200,210,220,230,240,250,260,270,280,290}";
    for (target, expected) in [(265.0, 35.0), (282.5, 34.0), (287.5, 36.0), (292.5, 38.0)] {
        let f = format!("FORECAST.ETS({target},{values},{times},4)");
        let x = eval_formula(&wb, 0, &f).to_number().unwrap();
        assert!((x - expected).abs() < 1e-10, "{target}: {x}");
    }
}

#[test]
fn distinguish_accumulated_jitter_from_an_empty_sampling_position() {
    let wb = Workbook::new_blank();
    let f = "FORECAST.ETS(187.4,{3,5,7,9,11,13},{0,22,50,72,100,122},0)";
    let forecast = eval_formula(&wb, 0, f).to_number().unwrap();
    assert!((forecast - 17.74601927457315).abs() < 1e-10);
    let t = "{0,24,50,74,100,124,150,174,200,224,250,274,300,324,350}";
    let y = "{3,5,7,9,11,13,15,17,19,21,23,25,27,29,31}";
    let f = format!("FORECAST.ETS(415.4,{y},{t},0)");
    let forecast = eval_formula(&wb, 0, &f).to_number().unwrap();
    assert!((forecast - 36.45).abs() < 1e-10);
}
