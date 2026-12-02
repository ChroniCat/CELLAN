use sheetcore::Workbook;
use sheetcore::formula::{ErrKind, FValue, eval_formula};

#[test]
fn partial_interval_clusters_need_chronological_support_for_the_selected_step() {
    let workbook = Workbook::new_blank();
    // Excel 2021 build 20326: the same four measured gaps in different orders.
    for (times, expected) in [
        ("0,10000,20721,31823,43723", FValue::Number(10000.0)),
        ("0,11900,21900,33002,43723", FValue::Error(ErrKind::Num)),
    ] {
        let expression = format!("FORECAST.ETS.STAT({{0,1,2,3,4}},{{{times}}},8,0)");
        assert_eq!(eval_formula(&workbook, 0, &expression), expected);
    }
}

#[test]
fn a_virtual_interval_cannot_break_a_split_with_one_extra_measurement() {
    let workbook = Workbook::new_blank();
    // Five gaps, with two measurements in the same lower bin. No measured
    // interval has majority support. Excel 2021 rejects the intervening bin.
    let f = "FORECAST.ETS.STAT({0,1,2,3,4,5},{0,10000,25649,41378,60076,80076},8,0)";
    assert_eq!(eval_formula(&workbook, 0, f), FValue::Error(ErrKind::Num));
}
