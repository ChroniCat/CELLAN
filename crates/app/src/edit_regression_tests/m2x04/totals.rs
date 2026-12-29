#![cfg(test)] // TEST-ONLY, loaded by its existing test parent.
use super::*;
use crate::ctx_menu_ops::{HeadStatFunc, HeadStatTarget};
use crate::test_env::FixtureSheets as _;

fn sum_fixture(cmd: &str) {
    let env = TestEnv::new(&format!("m2x04-{cmd}"));
    env.sc("SC_AUTO_SHARE", "0");
    for horizontal in [false, true] {
        for block in [false, true] {
            for filtered in [false, true] {
                if filtered && (cmd != "auto" || horizontal) {
                    continue;
                }
                let ctx = egui::Context::default();
                let mut a = fresh(&ctx);
                let at = |n| if horizontal { (0, n) } else { (n, 0) };
                let sh = a.wb.fixture_sheet_mut(0);
                sh.set(0, 0, number(10.));
                let (r, c) = at(1);
                sh.set(r, c, number(20.));
                let (r, c) = at(if filtered { 3 } else { 2 });
                if filtered {
                    sh.hidden_rows.insert(2);
                }
                if block || cmd == "head" {
                    sh.set(r, c, number(99.));
                }
                if cmd == "head" && block {
                    if horizontal {
                        sh.hidden_cols.insert(2);
                    } else {
                        sh.hidden_rows_user.insert(2);
                    }
                }
                let before = state(&a);
                if cmd == "head" {
                    let target = if horizontal {
                        select(&mut a, (0, 0, 0, MAX_COLS - 1));
                        HeadStatTarget::AppendRowSummaryRight
                    } else {
                        select(&mut a, (0, 0, MAX_ROWS - 1, 0));
                        HeadStatTarget::AppendColSummaryBelow
                    };
                    a.ctx_menu_run(CtxAct::HeadStatFormula(target, HeadStatFunc::Sum), 1, &ctx);
                } else {
                    let (er, ec) = at(1);
                    select(&mut a, (0, 0, er, ec));
                    a.auto_sum();
                }
                // Conservative policy: occupied target waits or rejects, no implicit overwrite.
                let verify = |w: &Workbook| {
                    let s = w.sheet(0);
                    if block || cmd == "head" {
                        assert_eq!(s.value(r, c), Value::Number(99.));
                        assert!(s.formula_of(r, c).is_none());
                    }
                    if !block {
                        let (rr, cc) = if cmd == "head" { at(3) } else { (r, c) };
                        assert!(s.formula_of(rr, cc).is_some());
                        assert_eq!(
                            s.value(rr, cc),
                            Value::Number(if cmd == "head" { 129. } else { 30. })
                        );
                    }
                };
                verify(&a.wb);
                verify(&reopened(
                    &env,
                    &format!("sum-{cmd}-{horizontal}-{block}-{filtered}.xlsx"),
                    &a,
                ));
                if block {
                    assert_eq!(state(&a), before);
                } else {
                    assert_eq!(a.undo.depth(), (1, 0));
                    assert!(a.apply_undo(false));
                    let (rr, cc) = if cmd == "head" { at(3) } else { (r, c) };
                    assert_eq!(a.wb.sheet(0).value(rr, cc), Value::Empty);
                }
            }
        }
    }
}

#[test] // #967
fn autosum_preflights_the_final_destination_even_after_a_filtered_gap() {
    sum_fixture("auto");
}

#[test] // #968
fn append_summary_cannot_replace_a_hidden_nonempty_coordinate() {
    sum_fixture("head");
}

#[test] // #388
fn table_total_toggle_checks_the_entire_physical_result_row() {
    use sheetcore::{
        formula::recalc_all_force,
        table_sync::TableIntent as T,
        tx::{TxIntent, WorkbookTx},
    };
    let env = TestEnv::new("m2x04-table");
    env.sc("SC_AUTO_SHARE", "0");
    for mode in ["free", "label", "formula", "both"] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        let sh = a.wb.fixture_sheet_mut(0);
        sh.set(0, 0, text("Item"));
        sh.set(0, 1, text("Amount"));
        for r in 1..=3 {
            sh.set(r, 0, number(r as f64));
            sh.set(r, 1, number(f64::from(r * 100)));
        }
        let label = matches!(mode, "label" | "both");
        let expr = matches!(mode, "formula" | "both");
        if label {
            sh.set(4, 0, text("separate"));
        }
        if expr {
            sh.set(4, 1, formula("=700+88"));
        }
        WorkbookTx::execute(
            &mut a.wb,
            TxIntent::from_table(T::MakeTable {
                sheet: 0,
                range: (0, 0, 3, 1),
                style_name: None,
                paint_cells: false,
            }),
            (0, 0, 0),
        )
        .unwrap();
        recalc_all_force(&mut a.wb);
        select(&mut a, (1, 1, 1, 1));
        let before = state(&a);
        a.ribbon_action("ToggleTotals", &ctx);
        if mode == "free" {
            assert!(a.wb.sheet(0).tables[0].totals_row);
            a.ribbon_action("ToggleTotals", &ctx);
            assert!(!a.wb.sheet(0).tables[0].totals_row);
            assert!(a.apply_undo(false));
            assert!(a.wb.sheet(0).tables[0].totals_row);
            assert!(a.apply_undo(false));
        } else {
            assert_eq!(state(&a), before);
        }
        let check = |w: &Workbook| {
            assert!(!w.sheet(0).tables[0].totals_row);
            if label {
                assert_eq!(w.sheet(0).value(4, 0), Value::text("separate"));
            }
            if expr {
                assert_eq!(
                    w.sheet(0).formula_of(4, 1).unwrap().trim_start_matches('='),
                    "700+88"
                );
                assert_eq!(w.sheet(0).value(4, 1), Value::Number(788.));
            }
        };
        check(&a.wb);
        check(&reopened(&env, &format!("table-{mode}.xlsx"), &a));
    }
}
