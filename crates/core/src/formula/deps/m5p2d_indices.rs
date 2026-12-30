#![cfg(test)]

use super::Deps;
use crate::{
    Cell, Value, Workbook,
    formula::{self, FValue},
};

fn n(x: f64) -> Cell {
    Cell {
        value: Value::Number(x),
        formula: None,
    }
}

#[test]
fn m5p2d_155_local_spill_refresh_reclaims_slots_without_losing_watches() {
    let mut w = Workbook::new_blank();
    w.sheet_mut(0).set(0, 0, n(2.));
    formula::set_formula(w.sheet_mut(0), 0, 1, "=SEQUENCE(A1)", FValue::Empty);
    formula::recalc_all_force(&mut w);
    let mut d = Deps::build_after_recalc(&w);
    let baseline = d.slots.len();
    let mut peak = baseline;
    for i in 1..=8192 {
        w.sheet_mut(0).set(0, 0, n((2 + i % 2) as f64));
        assert!(!d.cell_needs_update(&w, (0, 0, 0)));
        formula::recalc_dirty(&mut w, &d, &[(0, 0, 0)]);
        assert_eq!(
            w.sheet(0).value(2, 1),
            if i % 2 == 0 {
                Value::Empty
            } else {
                Value::Number(3.)
            }
        );
        d.refresh_spill_watch(&w, (0, 0, 1));
        peak = peak.max(d.slots.len());
        if i % 4096 <= 1 {
            assert_eq!(d.spill_watches.len(), 1);
            assert!(d.edit_closure(&[(0, 1, 1)]).contains(&(0, 0, 1)));
            assert_eq!(
                d.edit_closure(&[(0, 2, 1)]).contains(&(0, 0, 1)),
                i % 2 == 1
            );
            assert!(d.edit_closure(&[(0, 0, 0)]).contains(&(0, 0, 1)));
        }
    }
    assert!(
        peak <= baseline + 4096 && d.tombstones < 4096,
        "slots={} peak={peak} baseline={baseline} dead={}",
        d.slots.len(),
        d.tombstones
    );
    w.sheet_mut(0).set(2, 1, n(99.));
    w.sheet_mut(0).set(0, 0, n(3.));
    formula::recalc_dirty(&mut w, &d, &[(0, 0, 0), (0, 2, 1)]);
    d.refresh_spill_watch(&w, (0, 0, 1));
    assert!(formula::is_cached_spill_error(&w.sheet(0).value(0, 1)));
    assert_eq!(w.sheet(0).value(2, 1), Value::Number(99.));
    assert!(d.edit_closure(&[(0, 2, 1)]).contains(&(0, 0, 1)));
    w.sheet_mut(0).clear_cells_rect(2, 1, 2, 1);
    formula::recalc_dirty(&mut w, &d, &[(0, 2, 1)]);
    d.refresh_spill_watch(&w, (0, 0, 1));
    assert_eq!(w.sheet(0).value(2, 1), Value::Number(3.));
    assert_eq!(d.spill_watches.len(), 1);
}

#[test]
fn m5p2d_156_lookup_index_float_roundoff_cannot_hide_the_actual_source() {
    for dir in ["V", "H"] {
        let coord = |i| if dir == "V" { (0, i) } else { (i, 0) };
        let pos = if dir == "V" { "COLUMN(B1)" } else { "ROW(A2)" };
        for idx in [
            "2",
            pos,
            "1E16+1-1E16+2",
            "(1E16+1-1E16)+2",
            "4503599627370496+4503599627370496+1-4503599627370496-4503599627370496+2",
        ] {
            let mut w = Workbook::new_blank();
            for i in 0..6u32 {
                let (r, c) = coord(i);
                w.sheet_mut(0)
                    .set(r, c, n(if i == 0 { 1. } else { 10. * i as f64 }));
            }
            let formula = format!("={dir}LOOKUP(1,A1:F6,{idx},FALSE)");
            formula::set_formula(w.sheet_mut(0), 1, 7, &formula, FValue::Empty);
            formula::recalc_all_force(&mut w);
            assert_eq!(w.sheet(0).value(1, 7), Value::Number(10.), "{formula}");
            let d = Deps::build_after_recalc(&w);
            let (r, c) = coord(1);
            let scheduled = d.edit_closure(&[(0, r, c)]).contains(&(0, 1, 7));
            w.sheet_mut(0).set(r, c, n(777.));
            formula::recalc_dirty(&mut w, &d, &[(0, r, c)]);
            let dirty = w.sheet(0).value(1, 7);
            formula::recalc_all_force(&mut w);
            assert_eq!(w.sheet(0).value(1, 7), Value::Number(777.), "{formula}");
            assert_eq!(
                dirty,
                w.sheet(0).value(1, 7),
                "{formula} scheduled={scheduled}"
            );
            assert!(scheduled, "{formula}");
        }
    }
}
