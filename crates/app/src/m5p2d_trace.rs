#![cfg(test)]

use super::*;
use crate::test_env::TestEnv;
use sheetcore::{
    Cell, Value,
    formula::{self, deps::Deps},
};

fn base(ctx: &egui::Context) -> Box<SheetApp> {
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    a
}
fn fx(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}
fn num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}
fn select(a: &mut SheetApp, at: (u32, u32)) {
    a.sel = at;
    a.sel_end = at;
    a.doc.view.extra_sel.clear();
    a.interaction.nav_rect = None;
}

#[test]
fn m5p2d_1628_current_row_table_precedents_and_dependents_use_formula_address() {
    let _e = TestEnv::new("m5p2d-1628");
    let ctx = egui::Context::default();
    for formula in ["=T[@金额]*2", "=C6*2"] {
        let mut a = base(&ctx);
        let sh = a.wb.sheet_mut(0);
        sh.tables.push(sheetcore::table::Table {
            name: "T".into(),
            display: "T".into(),
            header_row: true,
            range: (3, 2, 8, 3),
            columns: vec!["金额".into(), "合计".into()],
            column_ids: vec![1, 2],
            ..Default::default()
        });
        sh.set(
            3,
            2,
            Cell {
                value: Value::text("金额"),
                formula: None,
            },
        );
        sh.set(
            3,
            3,
            Cell {
                value: Value::text("合计"),
                formula: None,
            },
        );
        sh.set(5, 2, num(3.));
        sh.set(5, 3, fx(formula));
        formula::recalc_all_force(&mut a.wb);
        assert_eq!(a.wb.sheet(0).value(5, 3), Value::Number(6.));
        select(&mut a, (5, 3));
        a.trace_precedents();
        assert!(
            a.doc
                .analysis
                .trace_arrows
                .contains(&((5, 2, 5, 2), (5, 3)))
        );
        select(&mut a, (5, 2));
        a.trace_dependents();
        assert!(
            a.doc
                .analysis
                .trace_arrows
                .contains(&((5, 2, 5, 2), (5, 3)))
        );
        a.set_deps(Deps::build_after_recalc(&a.wb).into());
        for all in [false, true] {
            select(&mut a, (5, 3));
            a.jump_precedents_or_dependents(true, all);
            assert_eq!(a.sel, (5, 2));
            a.jump_precedents_or_dependents(false, all);
            assert_eq!(a.sel, (5, 3));
        }
    }
}

#[test]
fn m5p2d_1629_dependents_wait_for_queued_fill_before_using_index() {
    let _e = TestEnv::new("m5p2d-1629");
    let ctx = egui::Context::default();
    let mut a = base(&ctx);
    for r in 0..12000 {
        a.wb.sheet_mut(0).set(r, 0, num((r + 1) as f64));
        a.wb.sheet_mut(0).set(r, 1, fx(&format!("=A{}*2", r + 1)));
    }
    a.wb.sheet_mut(0).set(0, 2, fx("=A1*3"));
    formula::recalc_all_force(&mut a.wb);
    a.set_deps(Deps::build_after_recalc(&a.wb).into());
    let frozen = a.doc.calc.deps.clone();
    select(&mut a, (0, 2));
    a.sel_end = (4500, 2);
    a.fill_down();
    assert!(a.wb.sheet(0).formula_of(1, 2).is_some());
    assert!(!a.doc.calc.pending_dep_updates.is_empty());
    select(&mut a, (1, 0));
    a.jump_precedents_or_dependents(false, false);
    assert_eq!(a.sel_rects(), vec![(1, 0, 1, 0)]);
    assert!(a.status.contains("稍后再试"), "{}", a.status);
    drop(frozen);
    crate::audit_history_tests::wait(
        &mut a,
        "追踪依赖",
        |a| a.tasks.recalc_pending() || a.doc.calc.bg_recalc_rx.is_some(),
        |a| {
            a.poll_silent_recalc();
            a.start_silent_recalc(&ctx);
        },
    );
    select(&mut a, (1, 0));
    a.jump_precedents_or_dependents(false, false);
    for col in [1, 2] {
        assert!(
            a.sel_rects()
                .iter()
                .any(|&(r1, c1, r2, c2)| (r1..=r2).contains(&1) && (c1..=c2).contains(&col))
        );
    }
}

#[test]
fn m5p2d_1631_recursive_precedents_follow_sparse_tail_past_old_area_limits() {
    let _e = TestEnv::new("m5p2d-1631");
    let ctx = egui::Context::default();
    for (n, indirect) in [
        (256, false),
        (257, false),
        (64, true),
        (65, true),
        (1_048_576, true),
    ] {
        let mut a = base(&ctx);
        let sh = a.wb.sheet_mut(0);
        let sum = fx(&format!("=SUM(B1:B{n})"));
        if indirect {
            sh.set(0, 0, fx("=D1"));
            sh.set(0, 3, sum);
        } else {
            sh.set(0, 0, sum);
        }
        sh.set(n - 1, 1, fx("=C1"));
        sh.set(0, 2, num(7.));
        select(&mut a, (0, 0));
        a.jump_precedents_or_dependents(true, false);
        assert!(!a.sel_rects().contains(&(0, 2, 0, 2)));
        select(&mut a, (0, 0));
        a.jump_precedents_or_dependents(true, true);
        assert!(
            a.sel_rects().contains(&(0, 2, 0, 2)),
            "{n} {indirect} {:?}",
            a.sel_rects()
        );
    }
    let mut a = base(&ctx);
    let sh = a.wb.sheet_mut(0);
    sh.set(0, 0, fx("=SUM(B1:B70000)"));
    for r in 0..70000 {
        sh.set(r, 1, num(1.));
    }
    sh.set(69999, 1, fx("=C1"));
    select(&mut a, (0, 0));
    a.jump_precedents_or_dependents(true, true);
    assert!(
        a.status
            .contains(crate::structural_ops::PARTIAL_SELECTION_MSG)
    );
}

#[test]
fn m5p2d_1637_cross_sheet_trace_keeps_explicit_blank_address_outside_used_bounds() {
    let _e = TestEnv::new("m5p2d-1637");
    let ctx = egui::Context::default();
    for loc in [None, Some((0, 0)), Some((99, 25))] {
        let mut a = base(&ctx);
        a.wb.sheets.push(sheetcore::Sheet::new("Source"));
        if let Some((r, c)) = loc {
            a.wb.sheet_mut(1).set(r, c, num(8.));
        }
        a.wb.sheet_mut(0).set(1, 1, fx("=Source!Z100"));
        select(&mut a, (1, 1));
        a.trace_precedents();
        assert_eq!(
            a.doc.analysis.cross_sheet_traces,
            vec![((1, 1), vec![(1, 99, 25, 99, 25)])]
        );
        a.jump_precedents_or_dependents(true, false);
        assert_eq!(a.sheet_idx, 1);
        assert_eq!(a.sel, (99, 25));
    }
}
