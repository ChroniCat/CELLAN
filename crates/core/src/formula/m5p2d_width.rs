#![cfg(test)]

use crate::{
    Value, Workbook,
    formula::{self, FValue},
    xlsx,
};

#[test]
fn m5p2d_40_cell_width_uses_referenced_axis_in_live_snapshot_and_saved_file() {
    let mut w = Workbook::new_blank();
    w.sheets.push(crate::model::Sheet::new("Data"));
    for (i, px) in [24., 72., 135., 195., 325., 195.].into_iter().enumerate() {
        w.sheet_mut(1).cols.set(i as u32, px);
    }
    w.sheet_mut(1).hidden_cols.insert(5);
    // Width breakpoints and selected wider columns measured on a read-only
    // Excel 16 sheet using the standard OOXML digit width.
    let mut expected = vec![2., 8., 16., 23., 39., 0., 8.];
    for (range, width) in [
        (6..=11, 0.),
        (12..=21, 1.),
        (22..=29, 2.),
        (30..=37, 3.),
        (38..=45, 4.),
        (46..=52, 5.),
        (62..=69, 7.),
        (70..=77, 8.),
        (78..=83, 9.),
        (96..=96, 11.),
        (100..=100, 11.),
        (124..=124, 14.),
        (138..=138, 16.),
        (198..=198, 24.),
        (233..=233, 28.),
        (300..=300, 36.),
        (410..=410, 50.),
    ] {
        for px in range {
            w.sheet_mut(1).cols.set(expected.len() as u32, px as f32);
            expected.push(width);
        }
    }
    for i in 0..expected.len() as u32 {
        let fx = format!("=CELL(\"width\",Data!{}1)", crate::model::col_label(i));
        formula::set_formula(w.sheet_mut(0), i, 8, &fx, FValue::Empty);
    }
    let verify = |w: &mut Workbook| {
        formula::recalc_all_force(w);
        for (i, &width) in expected.iter().enumerate() {
            assert_eq!(
                w.sheet(0).value(i as u32, 8),
                Value::Number(width),
                "column {i}"
            );
        }
    };
    verify(&mut w);
    let mut snap = w.clone_for_validation(0);
    w.sheet_mut(1).cols.set(0, 195.);
    formula::recalc_all_force(&mut w);
    assert_eq!(w.sheet(0).value(0, 8), Value::Number(23.));
    verify(&mut snap);
    w.sheet_mut(1).cols.set(0, 24.);
    verify(&mut w);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("width.xlsx");
    xlsx::save_atomic(&file, &w).unwrap();
    let mut copy = xlsx::load(&file).unwrap();
    verify(&mut copy);
}
