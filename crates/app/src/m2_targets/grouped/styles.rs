use super::*;
use crate::border_brush::{BorderBrush, BorderHit};
use sheetcore::style::{Border, CellStyle};

#[cfg(test)]
pub(in crate::m2_targets) fn percent(w: &Workbook, si: usize, r: u32, c: u32) -> bool {
    w.styles.get(w.sheet(si).style_of(r, c)).format == "0%"
}

#[cfg(test)]
pub(in crate::m2_targets) fn axis_result(w: &Workbook, kind: &str, applied: bool) {
    for si in 0..2 {
        assert_eq!(w.sheet(si).value(7, 3), Value::Number(0.5));
        assert_eq!(percent(w, si, 7, 3), applied, "{kind}, sheet {si}");
        if applied {
            assert_eq!(w.display_cell(si, 7, 3), "50%");
        }
        assert_eq!(percent(w, si, 500_000, 3), applied && kind == "col");
        assert_eq!(percent(w, si, 7, 10_000), applied && kind == "row");
        assert!(!percent(w, si, 6, 2));
        // 整轴默认样式要能覆盖远端空白格，不能物化整列或整行。
        assert!(w.sheet(si).styles.len() < 16, "{kind}, sheet {si}");
    }
}

#[test]
fn grouped_percent_formats_row_column_and_cell_in_one_undo_step() {
    let env = fixture("m2-grp-axis");
    for kind in ["cell", "col", "row"] {
        let (ctx, mut a) = grouped(&env);
        for si in 0..2 {
            a.wb.fixture_sheet_mut(si).set(7, 3, number(0.5));
        }
        (a.sel, a.sel_end) = match kind {
            "row" => ((7, 0), (7, 16_383)),
            "col" => ((0, 3), (1_048_575, 3)),
            _ => ((7, 3), (7, 3)),
        };
        a.ribbon_action("PercentStyle", &ctx);
        axis_result(&a.wb, kind, true);
        assert_eq!(a.undo.depth(), (1, 0));
        a.do_undo(false);
        assert_eq!(a.undo.depth(), (0, 1));
        axis_result(&a.wb, kind, false);
        a.do_undo(true);
        axis_result(&a.wb, kind, true);
        axis_result(
            &reopen(&env, &format!("axis-{kind}.xlsx"), &a.wb),
            kind,
            true,
        );
    }
}

#[test]
fn grouped_percent_respects_secondary_permission_and_visible_ranges() {
    let env = fixture("m2-grp-axis-extra");
    for denied in [true, false] {
        let (ctx, mut a) = grouped(&env);
        for si in 0..2 {
            for r in 6..=8 {
                a.wb.fixture_sheet_mut(si).set(r, 3, number(0.5));
            }
        }
        a.sel = (0, 3);
        a.sel_end = (1_048_575, 3);
        if denied {
            a.wb.fixture_sheet_mut(1).protection = Some(SheetProtection {
                sheet: true,
                ..Default::default()
            });
        } else {
            a.wb.fixture_sheet_mut(1).hidden_rows.insert(7);
        }
        let stamp = (a.doc_gen, a.wb.dirty);
        a.ribbon_action("PercentStyle", &ctx);
        for r in 6..=8 {
            assert_eq!(percent(&a.wb, 0, r, 3), !denied);
            assert_eq!(percent(&a.wb, 1, r, 3), !denied && r != 7);
        }
        if denied {
            assert_eq!((a.doc_gen, a.wb.dirty), stamp);
            assert_eq!(a.undo.depth(), (0, 0));
        } else {
            assert_eq!(a.undo.depth(), (1, 0));
            a.do_undo(false);
            axis_result(&a.wb, "col", false);
        }
    }
}

// 固定 500050 个目标，种子仅写 3 个金额，避免把建表成本混入路径。
#[cfg(test)]
fn large_result(w: &Workbook, applied: bool, secondary: bool) {
    for (si, expected) in [
        (0, if applied { 500_050 } else { 0 }),
        (1, if secondary { 3_500 } else { 0 }),
    ] {
        let count = w
            .sheet(si)
            .styles
            .iter()
            .filter(|&(_, &sid)| w.styles.get(sid).format == "0%")
            .count();
        assert_eq!(count, expected, "actual percent cells on sheet {si}");
    }
    for r in [0, 9_999, 10_000] {
        assert_eq!(w.sheet(0).value(r, 49), Value::Number(0.25));
        assert_eq!(percent(w, 0, r, 49), applied, "row {r}");
        if applied {
            assert_eq!(w.display_cell(0, r, 49), "25%");
        }
    }
    for c in 0..50 {
        assert_eq!(percent(w, 0, 10_000, c), applied, "last row, col {c}");
        assert_eq!(percent(w, 1, 0, c), secondary);
        assert_eq!(percent(w, 1, 69, c), secondary);
        assert!(!percent(w, 1, 70, c));
        assert!(!percent(w, 1, 10_000, c));
    }
    assert!(!percent(w, 0, 10_001, 49));
    assert!(!percent(w, 0, 10_000, 50));
}

#[test]
fn grouped_axis_checks_the_specific_row_or_column_permission_before_touching_either_sheet() {
    let env = fixture("m2-grp-axis-access");
    for row in [false, true] {
        for allowed in [false, true] {
            let (ctx, mut a) = grouped(&env);
            for si in 0..2 {
                a.wb.fixture_sheet_mut(si).set(7, 3, number(0.5));
            }
            let mut p = SheetProtection {
                sheet: true,
                ..Default::default()
            };
            p.perms.format_cells = true;
            p.perms.format_rows = !row || allowed;
            p.perms.format_columns = row || allowed;
            a.wb.fixture_sheet_mut(1).protection = Some(p);
            (a.sel, a.sel_end) = if row {
                ((7, 0), (7, 16_383))
            } else {
                ((0, 3), (1_048_575, 3))
            };
            let stamp = (a.doc_gen, a.wb.dirty, a.undo.depth());
            a.ribbon_action("PercentStyle", &ctx);
            let kind = if row { "row" } else { "col" };
            axis_result(&a.wb, kind, allowed);
            if allowed {
                assert_eq!(a.undo.depth(), (1, 0));
                a.do_undo(false);
                axis_result(&a.wb, kind, false);
            } else {
                assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), stamp);
            }
        }
    }
}

#[test]
fn grouped_percent_projects_a_different_visible_subset_on_each_sheet() {
    let env = fixture("m2-grp-visible");
    let (ctx, mut a) = grouped(&env);
    for si in 0..2 {
        let s = a.wb.fixture_sheet_mut(si);
        for r in 0..=4 {
            s.set(r, 3, number(0.5));
            let value = match (r, si) {
                (0, _) => "Kind",
                (1, 0) | (2, 1) | (3, _) => "Hide",
                _ => "Show",
            };
            s.set(
                r,
                4,
                Cell {
                    value: Value::Text(value.into()),
                    formula: None,
                },
            );
        }
        let mut f = Filter::new(0, 3, 4, 4);
        f.allows
            .insert(4, std::iter::once("Show".to_owned()).collect());
        s.hidden_rows = f.hidden_rows(s).into();
        s.filter = Some(f);
        s.filter_dirty = true;
        s.hidden_rows_user.insert(4);
        assert!(s.hidden_rows.contains(&(1 + si as u32)));
        assert!(s.hidden_rows.contains(&3));
        assert!(!s.hidden_rows.contains(&4));
    }
    a.sel = (1, 3);
    a.sel_end = (4, 3);
    let check = |w: &Workbook, applied: bool| {
        for si in 0..2 {
            for r in 1..=4 {
                let hidden = r == (1 + si as u32) || r == 3;
                assert_eq!(
                    percent(w, si, r, 3),
                    applied && !hidden,
                    "sheet {si}, row {r}"
                );
                assert_eq!(w.sheet(si).value(r, 3), Value::Number(0.5));
                assert!(!percent(w, si, r, 4));
            }
            assert!(!percent(w, si, 0, 3));
        }
    };
    a.ribbon_action("PercentStyle", &ctx);
    check(&a.wb, true);
    assert_eq!(a.undo.depth(), (1, 0));
    a.do_undo(false);
    check(&a.wb, false);
    a.do_undo(true);
    check(&reopen(&env, "by-visible.xlsx", &a.wb), true);
}

// 辅表上限按所有可见附表的实际目标累加。主表只剩第一格可见，
// 可以单独排除把离线主表也计入 20 万的错误实现。
#[test]
fn grouped_offline_extra_budget_uses_the_sum_of_visible_secondaries_and_accepts_exactly_200000() {
    let env = fixture("m2-grp-extra-limit");
    let _lang = env.chinese_controls();
    for excess in [true, false] {
        let (ctx, mut a) = pair(&env);
        a.wb.sheets.push(Sheet::new("Third"));
        select_all_sheets(&mut a, &ctx);
        a.wb.fixture_sheet_mut(0).hidden_rows.insert_range(1, 100_000);
        a.wb.fixture_sheet_mut(1).hidden_rows.insert(100_000);
        if !excess {
            a.wb.fixture_sheet_mut(2).hidden_rows.insert(100_000);
        }
        a.sel = (0, 0);
        a.sel_end = (100_000, 0);
        for si in 0..3 {
            for row in [0, 99_999, 100_000] {
                a.wb.fixture_sheet_mut(si).set(row, 0, number(0.25));
            }
        }
        let stamp = (a.doc_gen, a.wb.dirty, a.undo.depth());
        let check = |w: &Workbook, applied: bool| {
            for si in 0..3 {
                assert_eq!(percent(w, si, 0, 0), applied);
                assert_eq!(percent(w, si, 99_999, 0), applied && si != 0);
                assert!(!percent(w, si, 100_000, 0));
                assert!(!percent(w, si, 0, 1));
                assert_eq!(w.sheet(si).value(99_999, 0), Value::Number(0.25));
            }
        };
        a.ribbon_action("PercentStyle", &ctx);
        if excess {
            assert!(a.status.contains("20 万"), "{}", a.status);
            assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), stamp);
            check(&a.wb, false);
        } else {
            assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
            check(&a.wb, true);
            a.do_undo(false);
            check(&a.wb, false);
            assert_eq!(a.undo.depth(), (0, 1));
        }
    }
}

#[cfg(test)]
fn large_selection(env: &TestEnv, group: bool, filter: bool) -> (egui::Context, Box<SheetApp>) {
    let (ctx, mut a) = pair(env);
    if group {
        select_all_sheets(&mut a, &ctx);
    }
    if filter {
        a.wb.fixture_sheet_mut(1).hidden_rows.insert_range(70, 10_000);
    }
    for r in [0, 9_999, 10_000] {
        a.wb.fixture_sheet_mut(0).set(r, 49, number(0.25));
    }
    a.sel = (0, 0);
    a.sel_end = (10_000, 49);
    (ctx, a)
}

#[test]
fn grouped_full_secondary_rejects_before_the_primary_style_batch_starts() {
    let env = fixture("m2-grp-all-exceed");
    let _lang = env.chinese_controls();
    let (ctx, mut a) = large_selection(&env, true, false);
    let stamp = (a.doc_gen, a.wb.dirty, a.undo.depth());
    a.ribbon_action("PercentStyle", &ctx);
    assert!(a.status.contains("20 万"), "{}", a.status);
    assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), stamp);
    large_result(&a.wb, false, false);
    for si in 0..2 {
        assert_eq!(a.wb.sheet(si).styles.len(), 0);
    }
}

#[test]
fn grouped_percent_keeps_all_final_fifty_cells_over_the_dense_key_limit_after_reopen() {
    let env = fixture("m2-grp-late-fifty");
    for group in [true, false] {
        let (ctx, mut a) = large_selection(&env, group, group);
        a.ribbon_action("PercentStyle", &ctx);
        large_result(&a.wb, true, group);
        assert_eq!(a.undo.depth(), (1, 0));
        if group {
            let disk = reopen(&env, "style-500050.xlsx", &a.wb);
            large_result(&disk, true, true);
        }
        a.do_undo(false);
        large_result(&a.wb, false, false);
        assert_eq!(a.undo.depth(), (0, 1));
        if group {
            a.do_undo(true);
            large_result(&a.wb, true, true);
            assert_eq!(a.undo.depth(), (1, 0));
        }
    }
}

#[cfg(test)]
pub(in crate::m2_targets) fn line_style(w: &Workbook, sheet: usize, col: u32, side: usize) -> u8 {
    w.styles.get(w.sheet(sheet).style_of(0, col)).border[side].style
}

#[cfg(test)]
pub(in crate::m2_targets) fn borders(w: &Workbook, matching: bool, erased: bool) {
    for si in 0..2 {
        assert_eq!(line_style(w, si, 0, 1), if erased { 0 } else { 2 });
        let left = if !erased && (si == 1 || matching) {
            2
        } else {
            0
        };
        assert_eq!(line_style(w, si, 1, 0), left, "B1 left, sheet {si}");
        assert_eq!(line_style(w, si, 1, 3), 1, "unrelated bottom edge");
        assert_eq!(w.sheet(si).value(0, 1), Value::Number(8.));
    }
}

#[cfg(test)]
pub(in crate::m2_targets) fn seed_edges(w: &mut Workbook, matching: bool) {
    let edge = Border {
        style: 2,
        color: [10, 20, 30],
    };
    for si in 0..2 {
        let mut left = CellStyle::default();
        left.border[1] = edge;
        let mut right = CellStyle::default();
        right.border[3] = Border {
            style: 1,
            color: [20, 30, 40],
        };
        if si == 1 || matching {
            right.border[0] = edge;
        }
        let l = w.styles.intern(left);
        let r = w.styles.intern(right);
        let s = w.fixture_sheet_mut(si);
        s.set_style(0, 0, l);
        s.set_style(0, 1, r);
        s.set(0, 1, number(8.));
    }
}

#[test]
fn grouped_eraser_checks_only_the_sheet_that_actually_has_the_opposing_line() {
    let env = fixture("m2-grp-neighbor-lease");
    let _lang = env.chinese_controls();
    for locked_sheet in [0, 1] {
        let (_, mut a) = grouped(&env);
        seed_edges(&mut a.wb, false);
        let now = a.lock_now();
        a.doc
            .collab
            .locks
            .request(locked_sheet, 0, 1, 91, "Member", now);
        assert_eq!(
            a.lock_holder_on(locked_sheet, 0, 1).as_deref(),
            Some("Member")
        );
        let before = (a.doc_gen, a.wb.dirty, a.undo.depth());
        let hit = BorderHit {
            row: 0,
            col: 0,
            side: Some(1),
        };
        a.paint_border_drag(hit, hit, BorderBrush::Erase);
        if locked_sheet == 1 {
            // 只有第二张表 B1 带对向边，拒绝必须发生在任一表写入之前。
            assert!(
                a.status.contains("Member") && a.status.contains("B1"),
                "{}",
                a.status
            );
            borders(&a.wb, false, false);
            assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), before);
            a.doc.collab.locks.release(locked_sheet, 0, 1, 91);
            a.paint_border_drag(hit, hit, BorderBrush::Erase);
        }
        borders(&a.wb, false, true);
        assert_eq!(a.undo.depth(), (1, 0));
        a.do_undo(false);
        borders(&a.wb, false, false);
    }
}

#[test]
fn grouped_erase_resolves_the_opposing_edge_independently_for_each_sheet() {
    let env = fixture("m2-grp-erase");
    for (matching, denied) in [(false, false), (true, false), (false, true)] {
        let (_, mut a) = grouped(&env);
        seed_edges(&mut a.wb, matching);
        if denied {
            a.wb.fixture_sheet_mut(1).protection = Some(SheetProtection {
                sheet: true,
                ..Default::default()
            });
        }
        a.sel = (3, 4);
        a.sel_end = (4, 5);
        a.doc.view.extra_sel.push((7, 7, 8, 8));
        let selection = (a.sel, a.sel_end, a.doc.view.extra_sel.clone());
        let stamp = (a.doc_gen, a.wb.dirty);
        borders(&a.wb, matching, false);
        let hit = BorderHit {
            row: 0,
            col: 0,
            side: Some(1),
        };
        a.paint_border_drag(hit, hit, BorderBrush::Erase);
        assert_eq!((a.sel, a.sel_end, a.doc.view.extra_sel.clone()), selection);
        if denied {
            borders(&a.wb, matching, false);
            assert_eq!((a.doc_gen, a.wb.dirty), stamp);
            assert_eq!(a.undo.depth(), (0, 0));
            continue;
        }
        borders(&a.wb, matching, true);
        assert_eq!(a.undo.depth(), (1, 0));
        a.do_undo(false);
        borders(&a.wb, matching, false);
        a.do_undo(true);
        borders(
            &reopen(&env, &format!("erase-{matching}.xlsx"), &a.wb),
            matching,
            true,
        );
    }
}

#[test]
fn grouped_percent_replays_normalized_literals_without_rounding_their_neighbors() {
    let env = fixture("m2-grp-percent-history");
    for (kind, formulas) in [("col", true), ("row", false), ("cell", true), ("cell", false)] {
        let (ctx, mut a) = grouped(&env);
        a.wb.precision_as_displayed = true;
        for (si, raw) in [(0, 0.126), (1, 0.2356)] {
            let sh = a.wb.fixture_sheet_mut(si);
            sh.set(7, 3, number(raw));
            sh.set(6, 2, number(0.1444));
            if formulas {
                sh.set(3, 4, Cell { formula: Some("=D8*100".into()), value: Value::Empty });
            }
        }
        sheetcore::formula::recalc_all_force(&mut a.wb);
        (a.sel, a.sel_end) = match kind {
            "row" => ((7, 0), (7, 16_383)),
            "col" => ((0, 3), (1_048_575, 3)),
            _ => ((7, 3), (7, 3)),
        };
        a.ribbon_action("PercentStyle", &ctx);
        for (step, applied) in [true, false, true].into_iter().enumerate() {
            if step != 0 {
                a.do_undo(applied);
            }
            assert_eq!(a.undo.depth(), if applied { (1,0) } else { (0,1) });
            for (si, raw, rounded) in [(0, 0.126, 0.13), (1, 0.2356, 0.24)] {
                let s = a.wb.sheet(si);
                let expected = if applied { rounded } else { raw };
                assert_eq!(s.value(7, 3), Value::Number(expected), "{kind} {formulas} {si} {step}");
                assert_eq!(s.value(6, 2), Value::Number(0.1444));
                assert_eq!(percent(&a.wb, si, 7, 3), applied);
                if formulas {
                    let Value::Number(actual) = s.value(3, 4) else { panic!() };
                    assert!((actual - expected * 100.).abs() < 1e-10);
                }
            }
        }
    }
}

#[test]
fn grouped_precision_keeps_tail_ownership_across_manual_and_late_calculation() {
    use crate::open_formula_tests::recalc_receipts::{
        finish_calculation, wait_step, wait_without_delivering,
    };
    let env = fixture("m2-grp-spill-recalc");
    for (manual, delayed) in [(false, false), (false, true), (true, false)] {
        let (ctx, mut a) = grouped(&env);
        a.wb.precision_as_displayed = true;
        a.wb.fixture_sheet_mut(0).set_with_dynamic_declaration(
            6,
            3,
            Cell {
                value: Value::Empty,
                formula: Some("=SEQUENCE(2)/3".into()),
            },
            true,
        );
        a.wb.fixture_sheet_mut(1).set(7, 3, number(0.2356));
        for si in 0..2 {
            a.wb.fixture_sheet_mut(si).set(
                3,
                4,
                Cell {
                    value: Value::Empty,
                    formula: Some("=D8*100".into()),
                },
            );
        }
        a.recalc_all_and_deps_adaptive();
        finish_calculation(&mut a, &ctx);
        let check = |w: &Workbook, styled: bool, fresh: bool| {
            for (si, raw, rounded) in [(0, 2. / 3., 0.67), (1, 0.2356, 0.24)] {
                let sh = w.sheet(si);
                assert_eq!(percent(w, si, 7, 3), styled);
                let expected = if styled { rounded } else { raw };
                if si == 0 {
                    assert!(sh.input_state(7, 3).is_spill_tail());
                    assert!(sh.authored_input(7, 3).is_none());
                    assert!(sh.formula_of(6, 3).is_some());
                } else {
                    assert!(sh.input_state(7, 3).is_literal());
                }
                if fresh || si == 1 {
                    let Value::Number(v) = sh.value(7, 3) else {
                        panic!("bad D8")
                    };
                    assert!((v - expected).abs() < 1e-10, "{si} {styled} {v}");
                }
                if fresh {
                    let Value::Number(v) = sh.value(3, 4) else {
                        panic!("bad E4")
                    };
                    assert!((v - expected * 100.).abs() < 1e-9, "{si} {styled} {v}");
                }
            }
        };
        check(&a.wb, false, true);
        a.doc.calc.manual_calc = manual;
        a.wb.calc_manual = manual;
        let old = delayed.then(|| {
            a.request_silent_bg_recalc();
            let t = std::time::Instant::now();
            while a.doc.calc.bg_recalc_rx.is_none() {
                a.start_silent_recalc(&ctx);
                wait_step(t);
            }
            let captured = wait_without_delivering(a.doc.calc.bg_recalc_rx.as_mut().unwrap());
            check(&captured.1.3.workbook, false, true);
            captured
        });
        a.sel = (7, 3);
        a.sel_end = a.sel;
        a.ribbon_action("PercentStyle", &ctx);
        if let Some((sender, receipt)) = old {
            // Cancellation may have removed the old receiver. If still present the late result must be rejected.
            let sent = sender.send(receipt).is_ok();
            if sent {
                assert!(a.doc.calc.bg_recalc_rx.is_some());
            }
        }
        for (step, styled) in [true, false, true].into_iter().enumerate() {
            if step != 0 {
                a.do_undo(styled);
            }
            if !manual {
                finish_calculation(&mut a, &ctx);
            }
            assert_eq!((a.doc.calc.manual_calc, a.wb.calc_manual), (manual, manual));
            assert_eq!(a.undo.depth(), if styled { (1, 0) } else { (0, 1) });
            check(&a.wb, styled, !manual);
            let mut copy = a.wb.clone();
            sheetcore::formula::recalc_all_force(&mut copy);
            check(&copy, styled, true);
        }
    }
}
