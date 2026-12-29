#![cfg(test)] // TEST-ONLY, loaded by its existing test parent.
use super::*;
use crate::test_env::FixtureSheets as _;

#[test] // #431
fn confirming_the_exact_same_validation_is_not_a_write() {
    use sheetcore::dv::{DataValidation, DvKind, DvOp};
    let env = TestEnv::new("m2x04-same-validation");
    env.sc("SC_AUTO_SHARE", "0");
    for mode in ["same", "change", "none"] {
        let mut a = fresh(&egui::Context::default());
        select(&mut a, (0, 0, 0, 0));
        if mode != "none" {
            a.wb.fixture_sheet_mut(0).dv.push(DataValidation {
                ranges: vec![(0, 0, 0, 0)],
                kind: DvKind::Whole,
                op: DvOp::Greater,
                f1: "0".into(),
                ..Default::default()
            });
        }
        let original = a.wb.sheet(0).dv.clone();
        let before = state(&a);
        assert!(!a.wb.sheet(0).dv_dirty);
        a.open_dv_dialog();
        let mut edit = a.dialogs.data.dv_edit.take().unwrap();
        if mode == "change" {
            edit.f1 = "1".into();
        }
        let _ = a.replace_validation_rule((0, 0, 0, 0), (mode != "none").then_some(edit));
        if mode != "change" {
            assert_eq!(state(&a), before);
            assert!(!a.wb.sheet(0).dv_dirty);
        } else {
            assert!(a.wb.sheet(0).dv_dirty);
            assert_eq!(a.wb.sheet(0).dv[0].f1, "1");
            assert_eq!(a.undo.depth(), (1, 0));
            assert!(a.apply_undo(false));
        }
        assert_eq!(a.wb.sheet(0).dv, original);
    }
    // Identical bounds on the selected cell do not imply unchanged ordered
    // rules: a later overlapping rule survives outside the replacement.
    let mut a = fresh(&egui::Context::default());
    let first = DataValidation {
        ranges: vec![(0, 0, 0, 0)],
        kind: DvKind::Whole,
        op: DvOp::Greater,
        f1: "0".into(),
        ..Default::default()
    };
    let second = DataValidation {
        ranges: vec![(0, 0, 1, 0)],
        f1: "7".into(),
        ..first.clone()
    };
    let original = vec![first.clone(), second];
    a.wb.fixture_sheet_mut(0).dv = original.clone();
    assert_eq!(a.replace_validation_rule_checked((0, 0, 0, 0), Some(first.clone())), Ok(true));
    let rules = &a.wb.sheet(0).dv;
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0].ranges, vec![(1, 0, 1, 0)]);
    assert_eq!(rules[0].f1, "7");
    assert_eq!(rules[1], first);
    assert_eq!(a.undo.depth(), (1, 0));
    assert!(a.apply_undo(false));
    assert_eq!(a.wb.sheet(0).dv, original);
}

fn unlock(
    w: &mut Workbook,
    first: u32,
    n: u32,
    cols: std::ops::Range<u32>,
    by_column: bool,
    one_locked: bool,
) {
    let u = w.styles.intern(sheetcore::style::CellStyle {
        locked: false,
        ..Default::default()
    });
    let sh = w.fixture_sheet_mut(0);
    let tail = cols.end - 1;
    for c in cols {
        if by_column {
            sh.set_col_style(c, u);
        } else {
            for r in first..first + n {
                sh.set_style(r, c, u);
            }
        }
    }
    if one_locked {
        sh.set_style(first + n - 1, tail, 0);
    }
    let mut p = sheetcore::protection::SheetProtection::default();
    p.sheet = true;
    p.perms.insert_rows = true;
    p.perms.select_unlocked = true;
    sh.protection = Some(p);
    assert_eq!(
        w.styles
            .get(w.sheet(0).style_of(first + n - 1, tail))
            .locked,
        one_locked
    );
}

#[test] // #634
fn what_if_array_admission_has_no_lock_cliff_at_4096_cells() {
    use std::time::{Duration, Instant};
    let env = TestEnv::new("m2x04-what-if");
    env.sc("SC_AUTO_SHARE", "0");
    for (n, col, lock) in [
        (4096, false, false),
        (4097, false, false),
        (4097, true, false),
        (4097, true, true),
        (5000, false, true),
        (5000, false, false),
        (5001, true, false),
    ] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        let sh = a.wb.fixture_sheet_mut(0);
        sh.set(0, 3, number(1.));
        sh.set(
            0,
            1,
            Cell {
                value: Value::Number(2.),
                formula: Some("=D1*2".into()),
            },
        );
        for j in 1..=n {
            sh.set(j, 0, number(f64::from(j)));
        }
        unlock(&mut a.wb, 1, n, 1..2, col, lock);
        select(&mut a, (0, 0, n, 1));
        let before = state(&a);
        let err = crate::small_dialogs::what_if_formula::data_table_run_with_ctx(
            &mut *a,
            Some(&ctx),
            None,
            Some((0, 3)),
        )
        .err();
        let deadline = Instant::now() + Duration::from_secs(90);
        while a.doc.calc.bg_data_table_rx.is_some() {
            assert!(Instant::now() < deadline);
            a.poll_async_ui_jobs();
            std::thread::sleep(Duration::from_millis(5));
        }
        let sh = a.wb.sheet(0);
        if lock || n > 5000 {
            assert!(err.is_some() || !a.dialogs.what_if.dtable_msg.is_empty());
            assert_eq!(state(&a), before);
            assert!(sh.arrays.is_empty());
            assert!((1..=n).all(|j| sh.value(j, 1) == Value::Empty));
        } else {
            assert!(err.is_none(), "{err:?}");
            assert_eq!(sh.arrays.len(), 1, "{n}/{col} {}", a.status);
            for j in 1..=n {
                assert_eq!(sh.value(j, 1), Value::Number(f64::from(2 * j)));
            }
            assert_eq!(a.undo.depth(), (1, 0));
            assert!(a.apply_undo(false));
            assert!(a.wb.sheet(0).arrays.is_empty());
            assert_eq!(a.wb.sheet(0).value(n, 1), Value::Empty);
        }
    }
}

#[test] // #687
fn subtotal_checks_effective_lock_on_both_sides_of_2048_rows() {
    use sheetcore::{
        axis_structural_sync::{SubtotalIntent, SubtotalPatch},
        subtotal::{SubFn, SubtotalOpts},
    };
    for n in [2048, 2049] {
        for col in [false, true] {
            for lock in [false, true] {
                let mut w = Workbook::new_blank();
                let sh = w.fixture_sheet_mut(0);
                sh.set(0, 0, text("group"));
                sh.set(0, 1, text("amount"));
                for r in 1..n {
                    sh.set(r, 0, number(1.));
                    sh.set(r, 1, number(30.));
                }
                unlock(&mut w, 0, n, 0..2, col, lock);
                let req = SubtotalIntent::Apply {
                    sheet: 0,
                    region: (0, 0, n - 1, 1),
                    key_col: 0,
                    value_cols: vec![1],
                    func: SubFn::Sum,
                    opts: SubtotalOpts::default(),
                };
                let patch = SubtotalPatch::prepare(&w, &req);
                assert_eq!(
                    patch.is_ok(),
                    !lock,
                    "n={n} col={col} lock={lock} {:?}",
                    patch.as_ref().err()
                );
                if let Ok(p) = patch {
                    assert!(!p.insert_positions.is_empty());
                    assert!(p.apply_committed(&mut w, true));
                    assert!(p.matches(&w, false));
                    assert!(p.apply_committed(&mut w, false));
                }
                assert_eq!(w.sheet(0).value(n - 1, 1), Value::Number(30.));
                assert_eq!(w.sheet(0).value(n, 1), Value::Empty);
            }
        }
    }
}

#[test] // #1072
fn historical_scenario_cannot_replace_a_current_pivot_detail() {
    use sheetcore::{
        pivot::Agg,
        pivot_engine::PivotTableModel,
        pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField},
    };
    let env = TestEnv::new("m2x04-scenario");
    env.sc("SC_AUTO_SHARE", "0");
    for pivot in [false, true] {
        let mut a = fresh(&egui::Context::default());
        let sh = a.wb.fixture_sheet_mut(0);
        sh.set(6, 1, number(99.));
        let old = sheetcore::scenarios::capture(sh, "saved", "", (6, 1, 6, 1)).unwrap();
        sh.scenarios.push(old);
        sh.remove(6, 1);
        sh.set(0, 0, text("item"));
        sh.set(0, 1, text("amount"));
        sh.set(1, 0, text("A"));
        sh.set(1, 1, number(10.));
        sh.set(2, 0, text("B"));
        sh.set(2, 1, number(5.));
        let mut total = 0;
        if pivot {
            let m = PivotTableModel::new(
                "PT1".into(),
                sh.name.clone(),
                Some(sh.identity),
                0,
                (5, 0),
                PivotSpec2 {
                    source: (0, 0, 2, 1),
                    rows: vec![AxisField::plain(0)],
                    cols: vec![],
                    values: vec![ValueField {
                        col: 1,
                        agg: Agg::Sum,
                        label: None,
                        show_as: ShowAs::Normal,
                        base: None,
                    }],
                    filters: vec![],
                    layout: PivotLayout::default(),
                },
            );
            let id = m.id;
            a.wb.pivots.push(m);
            a.recompute_pivot_by_id(id, "prepare", false);
            total = a.wb.pivots[0].rect.2;
            assert_eq!(a.wb.sheet(0).value(total, 1), Value::Number(15.));
        } else {
            sh.set(6, 1, number(10.));
        }
        select(&mut a, (6, 1, 6, 1));
        assert_eq!(a.wb.sheet(0).value(6, 1), Value::Number(10.));
        let before = state(&a);
        a.show_scenario(0);
        let check = |w: &Workbook| {
            assert_eq!(
                w.sheet(0).value(6, 1),
                Value::Number(if pivot { 10. } else { 99. })
            );
            if pivot {
                assert_eq!(w.sheet(0).value(total, 1), Value::Number(15.));
            }
        };
        check(&a.wb);
        check(&reopened(&env, &format!("scenario-{pivot}.xlsx"), &a));
        if pivot {
            assert_eq!(state(&a), before);
        } else {
            assert!(a.apply_undo(false));
            assert_eq!(a.wb.sheet(0).value(6, 1), Value::Number(10.));
        }
    }
}

// Exercise actual row capacity on both sides of the header + predictions boundary.
#[test] // #1110
fn forecast_reserves_the_header_and_all_requested_predictions_before_inserting() {
    let env = TestEnv::new("m2x04-forecast");
    env.sc("SC_AUTO_SHARE", "0");
    for n in [MAX_ROWS - 7, MAX_ROWS - 6] {
        let mut a = fresh(&egui::Context::default());
        let sh = a.wb.fixture_sheet_mut(0);
        for r in 0..n {
            sh.set(r, 0, number(10. + f64::from(r)));
        }
        let before = state(&a);
        let sheets = a.wb.sheets.len();
        let outcome = a.forecast_run_opts("A1:A1048576", 6, 2, 95);
        if n + 7 > MAX_ROWS {
            assert!(outcome.is_err());
            assert_eq!(a.wb.sheets.len(), sheets);
            assert_eq!(state(&a), before);
        } else {
            outcome.unwrap();
            assert_eq!(a.wb.sheets.len(), sheets + 1);
            let result = a.wb.sheets.last().unwrap();
            assert_eq!(
                (n + 1..MAX_ROWS)
                    .filter(|&r| matches!(result.value(r, 3), Value::Number(_)))
                    .count(),
                6
            );
            assert_eq!(
                result.value(MAX_ROWS - 1, 0),
                Value::Number(f64::from(MAX_ROWS - 1))
            );
            assert_eq!(a.undo.depth(), (1, 0));
            assert!(a.apply_undo(false));
            assert_eq!(a.wb.sheets.len(), sheets);
        }
        assert_eq!(
            a.wb.sheet(0).value(n - 1, 0),
            Value::Number(9. + f64::from(n))
        );
    }
}
