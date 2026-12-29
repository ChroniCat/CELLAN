use super::{CellShift, CellShiftPatch};
use crate::{Cell, Sheet, Value, Workbook, cells::Shift, formula, xlsx};

fn shift() -> CellShift {
    CellShift::new((0, 0, 0, 0), Shift::Vertical, true)
}

fn accepted(w: &Workbook) -> CellShiftPatch {
    let p = CellShiftPatch::prepare(w, 0, shift()).unwrap();
    let bytes = serde_json::to_vec(&p).unwrap();
    let decoded: CellShiftPatch = serde_json::from_slice(&bytes).unwrap();
    assert!(decoded.wire_valid());
    decoded.canonical_forward(w).unwrap()
}

fn formula_at(w: &Workbook, si: usize, r: u32, c: u32) -> String {
    w.sheet(si)
        .formula_of(r, c)
        .unwrap()
        .trim_start_matches('=')
        .to_string()
}

fn check_manual(w: &Workbook, moved: bool, first: f64) {
    let top = u32::from(moved);
    for (i, amount) in [(0, first), (1, 3.)] {
        assert_eq!(formula_at(w, 0, top + i, 0), "1+2");
        assert_eq!(w.sheet(0).value(top + i, 0), Value::Number(amount));
    }
    assert_eq!(w.sheet(0).value(if moved { 0 } else { 2 }, 0), Value::Empty);
}

#[test]
fn manual_shift_moves_different_results_of_identical_formulas_before_forced_recalc() {
    let dir = tempfile::tempdir().unwrap();
    for (manual, first) in [(true, 78.), (true, 3.), (false, 3.)] {
        let mut w = Workbook::new_blank();
        w.calc_manual = manual;
        for (r, n) in [(0, first), (1, 3.)] {
            w.sheet_mut(0).set(
                r,
                0,
                Cell {
                    value: Value::Number(n),
                    formula: Some("=1+2".into()),
                },
            );
        }
        let patch = accepted(&w);
        let mut direct = w.clone();
        assert!(shift().apply(&mut direct, 0));
        check_manual(&direct, true, first);
        for (index, forward) in [true, false, true].into_iter().enumerate() {
            assert!(patch.apply(&mut w, forward));
            formula::recalc_all(&mut w);
            check_manual(&w, forward, first);
            let file = dir
                .path()
                .join(format!("manual-{manual}-{first}-{index}.xlsx"));
            xlsx::save(&file, &w).unwrap();
            let mut disk = xlsx::load(&file).unwrap();
            assert_eq!(disk.calc_manual, manual);
            check_manual(&disk, forward, first);
            formula::recalc_all_force(&mut disk);
            check_manual(&disk, forward, 3.);
        }
    }
}

#[test]
fn manual_delete_restores_the_deleted_result_and_rejects_a_changed_formula() {
    let mut w = Workbook::new_blank();
    w.calc_manual = true;
    w.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(78.),
            formula: Some("=1+2".into()),
        },
    );
    let op = CellShift::new((0, 0, 0, 0), Shift::Vertical, false);
    let patch = CellShiftPatch::prepare(&w, 0, op)
        .unwrap()
        .canonical_forward(&w)
        .unwrap();
    assert!(patch.apply(&mut w, true));
    assert_eq!(w.sheet(0).value(0, 0), Value::Empty);
    assert!(patch.apply(&mut w, false));
    assert_eq!(w.sheet(0).value(0, 0), Value::Number(78.));
    assert_eq!(formula_at(&w, 0, 0, 0), "1+2");
    w.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(78.),
            formula: Some("=4+5".into()),
        },
    );
    assert!(!patch.apply(&mut w, true));
    assert_eq!(formula_at(&w, 0, 0, 0), "4+5");
}

fn dynamic_source() -> Workbook {
    let mut w = Workbook::new_blank();
    w.sheet_mut(0).name = "Data".into();
    w.sheets.push(Sheet::new("Other"));
    w.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Number(7.),
            formula: None,
        },
    );
    for (si, expr) in [(0, "=A1:A1*2"), (1, "=Data!A1:A1*2")] {
        let sh = w.sheet_mut(si);
        sh.set(
            0,
            3,
            Cell {
                value: Value::Empty,
                formula: Some(expr.into()),
            },
        );
        sh.set_dynamic_formula_declaration(0, 3, true);
        sh.set(
            0,
            4,
            Cell {
                value: Value::Empty,
                formula: Some(if si == 0 { "=A1*2" } else { "=Data!A1*2" }.into()),
            },
        );
    }
    formula::recalc_all_force(&mut w);
    w
}

#[test]
fn reference_rewrite_preserves_stationary_dynamic_declarations_on_both_sheets() {
    let dir = tempfile::tempdir().unwrap();
    let mut w = dynamic_source();
    let patch = accepted(&w);
    let mut direct = w.clone();
    assert!(shift().apply(&mut direct, 0));
    for (idx, forward) in [true, false, true].into_iter().enumerate() {
        assert!(patch.apply(&mut w, forward));
        // Inspect the flags before a spill calculation could reestablish them.
        for si in 0..2 {
            assert!(w.sheet(si).is_declared_dynamic_formula(0, 3));
            assert!(!w.sheet(si).is_declared_dynamic_formula(0, 4));
            let text = formula_at(&w, si, 0, 3);
            assert!(text.contains(if forward { "A2" } else { "A1" }), "{text}");
            if forward {
                assert_eq!(text, formula_at(&direct, si, 0, 3));
            }
        }
        formula::recalc_all_force(&mut w);
        let file = dir.path().join(format!("ref-{idx}.xlsx"));
        xlsx::save(&file, &w).unwrap();
        let disk = xlsx::load(&file).unwrap();
        for si in 0..2 {
            assert!(disk.sheet(si).is_declared_dynamic_formula(0, 3));
            assert!(!disk.sheet(si).is_declared_dynamic_formula(0, 4));
            assert_eq!(disk.sheet(si).value(0, 3), Value::Number(14.));
            assert_eq!(disk.sheet(si).value(0, 4), Value::Number(14.));
        }
    }
}
