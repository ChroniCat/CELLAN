use super::*;
use crate::DvAlertChoice;
use sheetcore::{
    dv::{DataValidation, DvKind, DvOp, DvStyle},
    protection::SheetProtection,
    sort_filter::Filter,
};

pub(super) mod styles;
mod targets;

#[cfg(test)]
fn grouped(env: &TestEnv) -> (egui::Context, Box<SheetApp>) {
    let (ctx, mut a) = pair(env);
    select_all_sheets(&mut a, &ctx);
    assert_eq!(a.interaction.selected_sheets.len(), 2);
    (ctx, a)
}

#[cfg(test)]
fn table(env: &TestEnv) -> Box<SheetApp> {
    let (_, mut a) = grouped(env);
    for si in 0..2 {
        let s = a.wb.fixture_sheet_mut(si);
        for (r, c, text) in [
            (0, 0, "Value"),
            (0, 1, "Visibility"),
            (1, 1, "Hidden"),
            (2, 1, "Show"),
        ] {
            s.set(
                r,
                c,
                Cell {
                    value: Value::Text(text.into()),
                    formula: None,
                },
            );
        }
        s.set(1, 0, number(1.));
        s.set(2, 0, number(2.));
    }
    a.sel = (1, 0);
    a.sel_end = a.sel;
    a
}

#[cfg(test)]
pub(super) fn limit(s: &mut Sheet, style: DvStyle) {
    s.dv.push(DataValidation {
        ranges: vec![(1, 0, 1, 0)],
        kind: DvKind::Whole,
        op: DvOp::Between,
        f1: "1".into(),
        f2: "10".into(),
        show_error: true,
        error_style: style,
        ..Default::default()
    });
    s.dv_dirty = true;
}

#[cfg(test)]
pub(super) fn check_amounts(w: &Workbook, a: f64, b: f64) {
    for (si, value) in [a, b].into_iter().enumerate() {
        assert_eq!(w.sheet(si).value(1, 0), Value::Number(value), "sheet {si}");
        assert!(w.sheet(si).formula_of(1, 0).is_none());
        assert_eq!(w.sheet(si).value(2, 0), Value::Number(2.));
    }
}

#[cfg(test)]
pub(super) fn input(a: &mut SheetApp, text: &str) -> bool {
    a.begin_edit(Some(text.into()));
    assert_eq!(a.editing.as_ref().map(|ed| ed.buf.as_str()), Some(text));
    a.commit_edit(None)
}

#[cfg(test)]
fn expect_preserved(a: &SheetApp) {
    assert_eq!(a.editing.as_ref().map(|ed| ed.buf.as_str()), Some("88"));
    assert_eq!(a.sel, (1, 0));
    check_amounts(&a.wb, 1., 1.);
    assert_eq!(a.undo.depth(), (0, 0));
}

#[test]
fn grouped_enter_checks_each_stop_and_preserves_draft_before_any_change() {
    let env = fixture("m2-grp-dv-stop");
    let _lang = env.chinese_controls();
    for guard in ["first", "second", "protected"] {
        let mut a = table(&env);
        match guard {
            "protected" => {
                a.wb.fixture_sheet_mut(1).protection = Some(SheetProtection {
                    sheet: true,
                    ..Default::default()
                })
            }
            _ => limit(
                a.wb.fixture_sheet_mut(usize::from(guard == "second")),
                DvStyle::Stop,
            ),
        }
        let before = (a.doc_gen, a.wb.dirty);
        assert!(!input(&mut a, "88"), "{guard} {}", a.status);
        expect_preserved(&a);
        assert_eq!((a.doc_gen, a.wb.dirty), before);
        if guard == "second" {
            assert!(
                a.status.contains("Report") && a.status.contains("A2"),
                "{}",
                a.status
            );
            let disk = reopen(&env, "rejected.xlsx", &a.wb);
            check_amounts(&disk, 1., 1.);
            assert_eq!(disk.sheet(1).dv.len(), 1);
        }
    }
    let mut a = table(&env);
    limit(a.wb.fixture_sheet_mut(1), DvStyle::Stop);
    assert!(input(&mut a, "4"), "{}", a.status);
    check_amounts(&a.wb, 4., 4.);
    assert_eq!(a.undo.depth(), (1, 0));
    a.do_undo(false);
    check_amounts(&a.wb, 1., 1.);
    a.do_undo(true);
    check_amounts(&a.wb, 4., 4.);
    let saved = reopen(&env, "valid.xlsx", &a.wb);
    check_amounts(&saved, 4., 4.);
    assert_eq!(saved.sheet(1).dv[0].error_style, DvStyle::Stop);
}

#[test]
fn grouped_warning_acknowledgement_does_not_override_another_sheets_stop() {
    let env = fixture("m2-grp-dv-warning");
    for has_stop in [false, true] {
        let mut a = table(&env);
        limit(a.wb.fixture_sheet_mut(0), DvStyle::Warning);
        if has_stop {
            limit(a.wb.fixture_sheet_mut(1), DvStyle::Stop);
        }
        let before = (a.doc_gen, a.wb.dirty);
        assert!(!input(&mut a, "88"));
        check_amounts(&a.wb, 1., 1.);
        assert_eq!(a.undo.depth(), (0, 0));
        // 若先找到停止规则，不强制先弹警告。单一警告必须能明确确认。
        if a.editor.dv_alert.is_some() {
            a.resolve_dv_alert(DvAlertChoice::Primary);
        } else {
            assert!(has_stop);
        }
        if has_stop {
            expect_preserved(&a);
            assert_eq!((a.doc_gen, a.wb.dirty), before);
        } else {
            check_amounts(&a.wb, 88., 88.);
            assert_eq!(a.undo.depth(), (1, 0));
            a.do_undo(false);
            check_amounts(&a.wb, 1., 1.);
        }
    }
}

#[test]
fn grouped_input_respects_secondary_filter_without_treating_manual_hide_as_filter() {
    let env = fixture("m2-grp-filter");
    for mode in ["filtered", "filtered_with_stop", "manual", "visible"] {
        let mut a = table(&env);
        let filtered = mode.starts_with("filtered");
        let s = a.wb.fixture_sheet_mut(1);
        if filtered {
            let mut f = Filter::new(0, 0, 2, 1);
            f.allows
                .insert(1, std::iter::once("Show".to_owned()).collect());
            s.hidden_rows = f.hidden_rows(s).into();
            s.filter = Some(f);
            s.filter_dirty = true;
            assert!(s.hidden_rows.contains(&1) && !s.hidden_rows.contains(&2));
            if mode == "filtered_with_stop" {
                limit(s, DvStyle::Stop);
            }
        } else if mode == "manual" {
            s.hidden_rows_user.insert(1);
        }
        // 按已筛选的可见区计算。不可见的 A2 不参与写入，也不触发该格的停止规则。
        assert!(input(&mut a, "88"), "{mode} {}", a.status);
        let other = if filtered { 1. } else { 88. };
        check_amounts(&a.wb, 88., other);
        assert_eq!(a.undo.depth(), (1, 0));
        let disk = reopen(&env, &format!("{mode}.xlsx"), &a.wb);
        check_amounts(&disk, 88., other);
        if filtered {
            assert!(disk.sheet(1).hidden_rows.contains(&1));
        }
        a.do_undo(false);
        check_amounts(&a.wb, 1., 1.);
        assert_eq!(a.undo.depth(), (0, 1));
    }
}

#[test]
fn secondary_warning_is_not_an_approval_of_a_later_stop_for_the_same_cell() {
    let env = fixture("m2-grp-warning-target");
    for replace_rule in [false, true] {
        let mut a = table(&env);
        limit(a.wb.fixture_sheet_mut(1), DvStyle::Warning);
        assert!(!input(&mut a, "88"), "{}", a.status);
        check_amounts(&a.wb, 1., 1.);
        let pending = a.editor.dv_alert.as_ref().expect("secondary warning");
        assert_eq!((pending.r, pending.c, pending.buf.as_str()), (1, 0, "88"));
        if replace_rule {
            // 模拟应答前规则更新，目标坐标、两格内容、组和文档 UID 均未换。
            a.wb.fixture_sheet_mut(1).dv[0].error_style = DvStyle::Stop;
        }
        let before = (a.doc_gen, a.wb.dirty, a.undo.depth());
        a.resolve_dv_alert(DvAlertChoice::Primary);
        if replace_rule {
            assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), before);
            check_amounts(&a.wb, 1., 1.);
            let draft = a
                .editing
                .as_ref()
                .map(|x| x.buf.as_str())
                .or_else(|| a.editor.dv_alert.as_ref().map(|x| x.buf.as_str()));
            assert_eq!(draft, Some("88"), "{}", a.status);
        } else {
            assert!(a.editor.dv_alert.is_none());
            check_amounts(&a.wb, 88., 88.);
            assert_eq!(a.undo.depth(), (1, 0));
            a.do_undo(false);
            check_amounts(&a.wb, 1., 1.);
        }
    }
}

#[test]
fn secondary_stop_evaluates_the_candidate_formula_on_its_own_sheet() {
    let env = fixture("m2-grp-dv-formula");
    let _lang = env.chinese_controls();
    for second in [88., 5.] {
        let mut a = table(&env);
        a.wb.fixture_sheet_mut(0).set(1, 2, number(4.));
        a.wb.fixture_sheet_mut(1).set(1, 2, number(second));
        limit(a.wb.fixture_sheet_mut(1), DvStyle::Stop);
        let before = (a.doc_gen, a.wb.dirty, a.undo.depth());
        let ok = input(&mut a, "=C2");
        if second > 10. {
            assert!(!ok);
            assert!(
                a.status.contains("Report") && a.status.contains("A2"),
                "{}",
                a.status
            );
            assert_eq!(a.editing.as_ref().map(|x| x.buf.as_str()), Some("=C2"));
            assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), before);
            check_amounts(&a.wb, 1., 1.);
        } else {
            assert!(ok, "{}", a.status);
            let mut saved = reopen(&env, "by-sheet.xlsx", &a.wb);
            sheetcore::formula::recalc_all_force(&mut saved);
            for (si, n) in [4., second].into_iter().enumerate() {
                assert_eq!(saved.sheet(si).value(1, 0), Value::Number(n));
                assert_eq!(saved.sheet(si).formula_of(1, 0), Some("=C2"));
            }
            assert_eq!(a.undo.depth(), (1, 0));
            a.do_undo(false);
            check_amounts(&a.wb, 1., 1.);
        }
    }
}

#[test]
fn grouped_filtered_secondary_does_not_expand_a_table_on_primary() {
    let env = fixture("m2-grp-filter-table");
    for grouped_edit in [false, true] {
        let mut a = table(&env);
        let s = a.wb.fixture_sheet_mut(0);
        s.tables.push(sheetcore::table::Table {
            name: "Sales".into(),
            display: "Sales".into(),
            range: (0, 0, 3, 1),
            columns: vec!["Value".into(), "Visibility".into()],
            column_ids: vec![1, 2],
            header_row: true,
            ..Default::default()
        });
        s.remove(1, 1);
        s.remove(2, 1);
        s.set(3, 0, number(3.));
        let s = a.wb.fixture_sheet_mut(1);
        let mut filter = Filter::new(0, 0, 2, 1);
        filter
            .allows
            .insert(1, std::iter::once("Show".to_owned()).collect());
        s.hidden_rows = filter.hidden_rows(s).into();
        s.filter = Some(filter);
        assert!(s.hidden_rows.contains(&1));
        if !grouped_edit {
            a.interaction.selected_sheets.clear();
        }
        a.sel = (1, 1);
        a.sel_end = a.sel;
        assert!(input(&mut a, "=A2*2"), "{}", a.status);
        let check = |w: &Workbook| {
            assert_eq!(w.sheet(1).value(1, 1), Value::Text("Hidden".into()));
            assert_eq!(w.sheet(0).formula_of(1, 1), Some("=A2*2"));
            assert_eq!(
                w.sheet(0).formula_of(2, 1),
                (!grouped_edit).then_some("=A3*2")
            );
            assert_eq!(
                w.sheet(0).formula_of(3, 1),
                (!grouped_edit).then_some("=A4*2")
            );
            assert_eq!(
                w.sheet(0).tables[0].calculated_columns.is_empty(),
                grouped_edit
            );
        };
        check(&a.wb);
        assert_eq!(a.undo.depth(), (1, 0));
        a.do_undo(false);
        for r in 1..=3 {
            assert!(a.wb.sheet(0).authored_input(r, 1).is_none());
        }
        a.do_undo(true);
        check(&a.wb);
    }
}

#[test]
fn grouped_enter_rejects_a_secondary_fixed_array_tail_before_changing_primary() {
    use sheetcore::{CellRef, formula::recalc_all_force};
    let env = fixture("m2-grouped-array-tail");
    let _lang = env.chinese_controls();
    for (si, filtered) in [(1, false), (1, true), (0, false)] {
        let mut a = table(&env);
        let s = a.wb.fixture_sheet_mut(si);
        s.set(0, 3, number(11.));
        s.set(1, 3, number(12.));
        s.set(1, 0, Cell::default());
        s.set(0, 0, Cell { formula: Some("=$D$1:$D$2*2".into()), value: Value::Empty });
        s.arrays.push((CellRef::new(0, 0), (0, 0, 1, 0)));
        if filtered {
            let mut f = Filter::new(0, 1, 2, 1);
            f.allows.insert(1, std::iter::once("Show".to_owned()).collect());
            s.hidden_rows = f.hidden_rows(s).into();
            s.filter = Some(f);
            s.filter_dirty = true;
            assert!(s.hidden_rows.contains(&1));
        }
        recalc_all_force(&mut a.wb);
        let check = |w: &Workbook, primary| {
            let s = w.sheet(si);
            assert_eq!(w.sheet(1 - si).value(1, 0), Value::Number(primary));
            assert_eq!(s.arrays, [(CellRef::new(0, 0), (0, 0, 1, 0))]);
            assert_eq!(s.formula_of(0, 0), Some("=$D$1:$D$2*2"));
            assert_eq!(s.value(1, 0), Value::Number(24.));
            assert!(s.input_state(1, 0).is_spill_tail());
            assert!(s.authored_input(1, 0).is_none());
        };
        check(&a.wb, 1.);
        let mark = (a.doc_gen, a.wb.dirty, a.undo.depth());
        let ok = input(&mut a, "8");
        if filtered {
            assert!(ok, "{}", a.status);
            assert_eq!(a.undo.depth(), (1, 0));
            check(&a.wb, 8.);
            a.do_undo(false);
            assert_eq!(a.undo.depth(), (0, 1));
        } else {
            assert!(!ok, "{}", a.status);
            assert!(a.status.contains("数组"), "{}", a.status);
            if si == 1 {
                assert!(a.status.contains(&format!("{}!A2", a.wb.sheet(si).name)), "{}", a.status);
            }
            assert_eq!(a.editing.as_ref().map(|e| e.buf.as_str()), Some("8"));
            assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), mark);
        }
        check(&a.wb, 1.);
    }
}

#[test]
fn grouped_stop_formula_sees_both_pending_inputs_in_either_direction() {
    let env = fixture("m2-group-cross-dv");
    for manual in [false, true] {
        for (constraint, pass) in [
            ("=Data!$A$2<10", false),
            ("=Data!$A$2>=10", true),
            ("=Data!$A$2=Report!$A$2", true),
            ("=Data!$A$2=1", false),
        ] {
            let mut a = table(&env);
            a.wb.calc_manual = manual;
            a.doc.calc.manual_calc = manual;
            let s = a.wb.fixture_sheet_mut(1);
            s.dv = vec![DataValidation {
                ranges: vec![(1, 0, 1, 0)],
                kind: DvKind::Custom,
                f1: constraint.into(),
                show_error: true,
                error_style: DvStyle::Stop,
                ..Default::default()
            }];
            s.dv_dirty = true;
            let prior = (a.doc_gen, a.wb.dirty, a.undo.depth());
            let accepted = input(&mut a, "88");
            assert_eq!(
                accepted, pass,
                "manual={manual} {constraint} status={}",
                a.status
            );
            assert_eq!((a.doc.calc.manual_calc, a.wb.calc_manual), (manual, manual));
            if pass {
                check_amounts(&a.wb, 88., 88.);
                assert_eq!(a.undo.depth(), (1, 0));
                a.do_undo(false);
                check_amounts(&a.wb, 1., 1.);
                a.do_undo(true);
                check_amounts(&a.wb, 88., 88.);
            } else {
                expect_preserved(&a);
                assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), prior);
                assert!(
                    a.status.contains("Report") && a.status.contains("A2"),
                    "{}",
                    a.status
                );
            }
        }
    }
}

#[test]
fn grouped_stop_and_history_agree_on_the_literal_after_display_precision() {
    let env = fixture("m2-grp-post-round");
    for manual in [false, true] {
        for (precision, stop, allow) in [
            (true, true, false),
            (true, false, true),
            (false, true, true),
        ] {
            let mut a = table(&env);
            a.wb.precision_as_displayed = precision;
            let sid = a.wb.styles.intern(sheetcore::style::CellStyle {
                format: "0".into(),
                ..Default::default()
            });
            let s = a.wb.fixture_sheet_mut(1);
            s.set(1, 0, number(10.));
            s.set_style(1, 0, sid);
            s.set(
                0,
                2,
                Cell {
                    value: Value::Empty,
                    formula: Some("=A2*10".into()),
                },
            );
            if stop {
                s.dv.push(DataValidation {
                    kind: DvKind::Decimal,
                    op: DvOp::Greater,
                    f1: "9".into(),
                    ranges: vec![(1, 0, 1, 0)],
                    show_error: true,
                    error_style: DvStyle::Stop,
                    ..Default::default()
                });
            }
            sheetcore::formula::recalc_all_force(&mut a.wb);
            a.recalc_all_and_deps_adaptive();
            a.wb.calc_manual = manual;
            a.doc.calc.manual_calc = manual;
            let stamp = (a.doc_gen, a.wb.dirty, a.undo.depth());
            let ok = input(&mut a, "9.24");
            assert_eq!(ok, allow, "{manual} {precision} {stop} {}", a.status);
            if !ok {
                check_amounts(&a.wb, 1., 10.);
                assert_eq!(stamp, (a.doc_gen, a.wb.dirty, a.undo.depth()));
                assert_eq!(a.editing.as_ref().map(|ed| ed.buf.as_str()), Some("9.24"));
                continue;
            }
            let b = if precision { 9. } else { 9.24 };
            check_amounts(&a.wb, 9.24, b);
            if manual {
                assert_eq!(a.wb.sheet(1).value(0, 2), Value::Number(100.));
            }
            let mut snap = a.wb.clone();
            sheetcore::formula::recalc_all_force(&mut snap);
            check_amounts(&snap, 9.24, b);
            let Value::Number(v) = snap.sheet(1).value(0, 2) else {
                panic!()
            };
            assert!((v - b * 10.).abs() < 1e-9);
            a.do_undo(false);
            check_amounts(&a.wb, 1., 10.);
            assert_eq!(a.undo.depth(), (0, 1));
            a.do_undo(true);
            check_amounts(&a.wb, 9.24, b);
        }
    }
}

#[test]
fn grouped_stop_rechecks_the_only_visible_member_with_displayed_precision() {
    let env = fixture("m2-filtered-precision");
    for grouped in [true, false] {
        let mut a = table(&env);
        if grouped {
            let s = a.wb.fixture_sheet_mut(1);
            let mut f = Filter::new(0, 0, 2, 1);
            f.allows
                .insert(1, std::iter::once("Show".to_owned()).collect());
            s.hidden_rows = f.hidden_rows(s).into();
            s.filter = Some(f);
            s.filter_dirty = true;
            assert!(s.hidden_rows.contains(&1));
        } else {
            a.interaction.selected_sheets.clear();
        }
        a.wb.precision_as_displayed = true;
        let sid = a.wb.styles.intern(sheetcore::style::CellStyle {
            format: "0".into(),
            ..Default::default()
        });
        let s = a.wb.fixture_sheet_mut(0);
        s.set_style(1, 0, sid);
        s.set(1, 0, number(10.));
        s.dv.push(DataValidation {
            ranges: vec![(1, 0, 1, 0)],
            kind: DvKind::Decimal,
            op: DvOp::Greater,
            f1: "9".into(),
            show_error: true,
            error_style: DvStyle::Stop,
            ..Default::default()
        });
        let prior = (a.doc_gen, a.wb.dirty, a.undo.depth());
        assert!(!input(&mut a, "9.24"), "grouped={grouped} {}", a.status);
        check_amounts(&a.wb, 10., 1.);
        assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), prior);
        assert_eq!(a.editing.as_ref().map(|ed| ed.buf.as_str()), Some("9.24"));
        a.editing.as_mut().unwrap().buf = "10.75".into();
        assert!(a.commit_edit(None), "{}", a.status);
        check_amounts(&a.wb, 11., 1.);
        a.do_undo(false);
        check_amounts(&a.wb, 10., 1.);
    }
}

#[test]
fn grouped_formula_stop_uses_fresh_precedents_without_settling_manual_caches() {
    let env = fixture("m2-grouped-formula-manual");
    for second in [5., 88.] {
        for stale in [false, true] {
            let mut a = table(&env);
            let cached = if second == 5. { 88. } else { 5. };
            for (si, n) in [(0, 4.), (1, second)] {
                let s = a.wb.fixture_sheet_mut(si);
                s.set(1, 3, number(n - 1.));
                let precedent = if stale {
                    Cell { value: Value::Number(cached), formula: Some("=D2+1".into()) }
                } else {
                    number(n)
                };
                s.set(1, 2, precedent);
            }
            limit(a.wb.fixture_sheet_mut(1), DvStyle::Stop);
            a.wb.calc_manual = true;
            a.doc.calc.manual_calc = true;
            a.wb.calc_pending = stale;
            let before = (a.doc_gen, a.wb.dirty, a.undo.depth());
            let ok = input(&mut a, "=C2");
            assert_eq!(ok, second == 5., "{second}/{stale} {}", a.status);
            assert!(a.wb.calc_manual && a.doc.calc.manual_calc);
            if stale {
                assert_eq!(a.wb.sheet(1).value(1, 2), Value::Number(cached));
                assert!(a.wb.calc_pending);
            }
            if ok {
                let mut check = a.wb.clone();
                sheetcore::formula::recalc_all_force(&mut check);
                for (si, n) in [(0, 4.), (1, second)] {
                    assert_eq!(check.sheet(si).formula_of(1, 0), Some("=C2"));
                    assert_eq!(check.sheet(si).value(1, 0), Value::Number(n));
                }
                a.do_undo(false);
            } else {
                assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), before);
                assert_eq!(a.editing.as_ref().map(|ed| ed.buf.as_str()), Some("=C2"));
            }
            check_amounts(&a.wb, 1., 1.);
        }
    }
}

#[test]
fn grouped_formula_stop_evaluates_the_cross_sheet_predecessor_after_both_inputs() {
    let env = fixture("m2-grp-stop-chain");
    for manual in [false, true] {
        for (before, after, accept) in [(1., 88., false), (88., 5., true)] {
            let mut a = table(&env);
            assert_eq!(a.wb.sheet(0).name, "Data");
            a.wb.fixture_sheet_mut(0).set(1, 0, number(before));
            a.wb.fixture_sheet_mut(0).set(1, 2, number(after));
            a.wb.fixture_sheet_mut(1).set(1, 2, Cell {
                value: Value::Empty,
                formula: Some("=Data!A2".into()),
            });
            limit(a.wb.fixture_sheet_mut(1), DvStyle::Stop);
            sheetcore::formula::recalc_all_force(&mut a.wb);
            a.recalc_all_and_deps_adaptive();
            assert_eq!(a.wb.sheet(1).value(1, 2), Value::Number(before));
            a.wb.calc_manual = manual;
            a.doc.calc.manual_calc = manual;
            let old = (a.doc_gen, a.wb.dirty, a.undo.depth());
            assert_eq!(input(&mut a, "=C2"), accept, "{manual}, {before} -> {after}, {}", a.status);
            assert_eq!((a.wb.calc_manual, a.doc.calc.manual_calc), (manual, manual));
            if accept {
                assert_eq!(a.undo.depth(), (1, 0));
                let mut w = reopen(&env, &format!("chain-{manual}.xlsx"), &a.wb);
                sheetcore::formula::recalc_all_force(&mut w);
                for si in 0..2 {
                    assert_eq!(w.sheet(si).formula_of(1, 0), Some("=C2"));
                    assert_eq!(w.sheet(si).value(1, 0), Value::Number(after));
                }
                a.do_undo(false);
            } else {
                assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), old);
                assert_eq!(a.wb.sheet(1).value(1, 2), Value::Number(before));
                assert_eq!(a.editing.as_ref().map(|e| e.buf.as_str()), Some("=C2"));
            }
            check_amounts(&a.wb, before, 1.);
            assert_eq!(a.wb.sheet(1).formula_of(1, 2), Some("=Data!A2"));
        }
    }
}
