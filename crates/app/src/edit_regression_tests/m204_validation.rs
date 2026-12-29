#![cfg(test)] // TEST-ONLY, loaded by its existing test parent.
use crate::test_env::FixtureSheets as _;
// Child of edit_regression_tests.rs. Synthesized from cascade_actions, qvgrpind,
// editor_budget, qckeyfill, qvpcellind and the current DV regression fixtures.
use super::*;
use crate::test_env::TestEnv;
use sheetcore::{
    dv::{DataValidation, DvKind, DvStyle},
    xlsx,
};

fn cascade(row: u32) -> Box<SheetApp> {
    let mut a = app();
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    a.wb.names = vec![
        ("North".into(), None, "'List'!$G$1".into()),
        ("South".into(), None, "'List'!$G$2".into()),
        ("Town".into(), None, "'List'!$G$3".into()),
    ];
    a.wb.names_dirty = true;
    let s = a.wb.fixture_sheet_mut(0);
    s.name = "List".into();
    s.dv = vec![
        DataValidation {
            ranges: vec![(row, 0, row, 0)],
            kind: DvKind::List,
            f1: "\"North,South\"".into(),
            ..Default::default()
        },
        DataValidation {
            ranges: vec![(row, 1, row, 1)],
            kind: DvKind::List,
            f1: format!("=INDIRECT(A{})", row + 1),
            cascade_clear: true,
            ..Default::default()
        },
    ];
    s.dv_dirty = true;
    for (r, v) in ["Town", "Lake", "Road"].into_iter().enumerate() {
        s.set(r as u32, 6, text(v));
    }
    s.set(row, 0, text("North"));
    s.set(row, 1, text("Town"));
    a.sel = (row, 0);
    a.sel_end = a.sel;
    assert_eq!(a.dv_items(row, 1), ["Town"]);
    a
}

// #488. Only the last occupied cell in the selection is a cascade parent.
#[test]
fn clear_checks_the_only_parent_after_four_thousand_unrelated_records() {
    let env = TestEnv::new("m204-parent");
    env.sc("SC_AUTO_SHARE", "0");
    for row in [4095, 4096] {
        let mut a = cascade(row);
        for i in 0..row {
            a.wb.fixture_sheet_mut(0).set(i, 0, number(23.));
        }
        a.sel = (0, 0);
        a.sel_end = (row, 0);
        a.ribbon_action("ClearValues", &egui::Context::default());
        let read = |w: &Workbook| {
            [
                w.sheet(0).value(0, 0),
                w.sheet(0).value(row, 0),
                w.sheet(0).value(row, 1),
            ]
        };
        let cleared = [Value::Empty, Value::Empty, Value::Empty];
        assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
        assert_eq!(read(&a.wb), cleared);
        let path = env.path(&format!("cascade-{row}.xlsx"));
        xlsx::save_atomic(&path, &a.wb).unwrap();
        env.retain_xlsx(
            &format!("04-{}", path.file_stem().unwrap().to_str().unwrap()),
            &path,
        );
        assert_eq!(read(&xlsx::load(&path).unwrap()), cleared);
        a.do_undo(false);
        assert_eq!(
            read(&a.wb),
            [
                Value::Number(23.),
                Value::text("North"),
                Value::text("Town")
            ]
        );
        a.do_undo(true);
        assert_eq!(read(&a.wb), cleared);
    }
}

// #413. A protected but unchanged middle cell must not act as a blank parent.
#[test]
fn cascade_propagates_only_the_writes_that_will_commit() {
    let env = TestEnv::new("m204-skip");
    env.sc("SC_AUTO_SHARE", "0");
    for delete in [true, false] {
        for locked in [true, false] {
            let mut a = cascade(0);
            let writable = a.wb.styles.intern(sheetcore::style::CellStyle {
                locked: false,
                ..Default::default()
            });
            let s = a.wb.fixture_sheet_mut(0);
            s.dv.push(DataValidation {
                ranges: vec![(0, 2, 0, 2)],
                kind: DvKind::List,
                f1: "=INDIRECT(B1)".into(),
                cascade_clear: true,
                ..Default::default()
            });
            s.set(0, 2, text("Road"));
            s.set_style(0, 0, writable);
            s.set_style(0, 2, writable);
            if !locked {
                s.set_style(0, 1, writable);
            }
            s.protection = Some(sheetcore::protection::SheetProtection {
                sheet: true,
                ..Default::default()
            });
            assert_eq!(a.dv_items(0, 2), ["Road"]);
            if delete {
                a.clear_values();
            } else {
                assert!(a.dv_apply_choice(0, 0, "South", false));
            }
            let line = |w: &Workbook| [0, 1, 2].map(|c| w.sheet(0).value(0, c));
            assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
            let next = [
                if delete {
                    Value::Empty
                } else {
                    Value::text("South")
                },
                if locked {
                    Value::text("Town")
                } else {
                    Value::Empty
                },
                if locked {
                    Value::text("Road")
                } else {
                    Value::Empty
                },
            ];
            assert_eq!(line(&a.wb), next);
            crate::edit_regression_tests::m204_probe_file(
                &env,
                &a.wb,
                &format!("carry-{locked}-{delete}"),
            );
            a.do_undo(false);
            assert_eq!(line(&a.wb), ["North", "Town", "Road"].map(Value::text));
            a.do_undo(true);
            assert_eq!(line(&a.wb), next);
        }
    }
}

// #414. Compute the new formula result independently after reopening so a stale
// formula cache cannot pass this test. A literal with the same initial text is invalid.
#[test]
fn cascade_distinguishes_a_recalculable_child_from_a_stale_literal() {
    let env = TestEnv::new("m204-calc");
    env.sc("SC_AUTO_SHARE", "0");
    for manual in [false, true] {
        for use_formula in [true, false] {
            let mut a = cascade(0);
            let expr = r#"=IF(A1="North","Town","Lake")"#;
            if use_formula {
                a.wb.fixture_sheet_mut(0).set(0, 1, formula(expr));
            }
            sheetcore::formula::recalc_all_force(&mut a.wb);
            a.doc.calc.manual_calc = manual;
            a.wb.calc_manual = manual;
            assert_eq!(a.wb.sheet(0).value(0, 1), Value::text("Town"));
            assert!(a.dv_apply_choice(0, 0, "South", false), "{}", a.status);
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::text("South"));
            assert_eq!(a.wb.sheet(0).formula_of(0, 1), use_formula.then_some(expr));
            assert_eq!((a.doc.calc.manual_calc, a.wb.calc_manual), (manual, manual));
            assert_eq!(a.undo.depth(), (1, 0));
            let path = env.path(&format!("formula-{manual}-{use_formula}.xlsx"));
            xlsx::save_atomic(&path, &a.wb).unwrap();
            env.retain_xlsx(
                &format!("04-{}", path.file_stem().unwrap().to_str().unwrap()),
                &path,
            );
            let mut disk = xlsx::load(&path).unwrap();
            sheetcore::formula::recalc_all_force(&mut disk);
            assert_eq!(disk.sheet(0).formula_of(0, 1).is_some(), use_formula);
            assert_eq!(
                disk.sheet(0).value(0, 1),
                if use_formula {
                    Value::text("Lake")
                } else {
                    Value::Empty
                }
            );
            a.do_undo(false);
            assert_eq!(a.wb.sheet(0).formula_of(0, 1), use_formula.then_some(expr));
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::text("North"));
        }
    }
}

// #575. Validate the physical tail, irrespective of which end was active.
// Both formulas have one out-of-range item but only A2 has a rule.
#[test]
fn array_validation_uses_each_physical_result_in_both_selection_directions() {
    let env = TestEnv::new("m204-array");
    env.sc("SC_AUTO_SHARE", "0");
    for reverse in [false, true] {
        for valid in [true, false] {
            let mut a = app();
            let mut rule = dv_rule(DvStyle::Stop, true);
            rule.ranges = vec![(1, 0, 1, 0)];
            let s = a.wb.fixture_sheet_mut(0);
            s.set(0, 0, number(7.));
            s.set(1, 0, number(9.));
            s.dv = vec![rule];
            s.dv_dirty = true;
            a.sel = (u32::from(reverse), 0);
            a.sel_end = (u32::from(!reverse), 0);
            let expr = if valid { "={88;1}" } else { "={1;88}" };
            a.begin_edit(Some(expr.into()));
            let before = (a.undo.depth(), a.doc_gen, a.wb.dirty);
            a.editor.cse_pending = true;
            assert_eq!(a.commit_edit(None), valid, "{reverse} {expr} {}", a.status);
            assert!(!a.editor.cse_pending);
            let read = |w: &Workbook| [0, 1].map(|r| w.sheet(0).value(r, 0));
            if !valid {
                assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), before);
                assert!(a.wb.sheet(0).arrays.is_empty());
                assert_eq!(read(&a.wb), [7., 9.].map(Value::Number));
                continue;
            }
            assert_eq!(a.undo.depth(), (1, 0));
            assert_eq!(a.wb.sheet(0).arrays.len(), 1);
            let p = env.path(&format!("array-{reverse}.xlsx"));
            xlsx::save_atomic(&p, &a.wb).unwrap();
            env.retain_xlsx(
                &format!("04-{}", p.file_stem().unwrap().to_str().unwrap()),
                &p,
            );
            let mut disk = xlsx::load(&p).unwrap();
            sheetcore::formula::recalc_all_force(&mut disk);
            assert_eq!(read(&disk), [88., 1.].map(Value::Number));
            assert!(sheetcore::dv::find(&disk.sheet(0).dv, 1, 0).is_some());
            a.do_undo(false);
            assert_eq!(read(&a.wb), [7., 9.].map(Value::Number));
            assert!(a.wb.sheet(0).arrays.is_empty());
        }
    }
}

// #577. Blank permission must not authorize an unevaluated formula result.
// Never force the live sheet in this test.
#[test]
fn chained_fill_validation_never_substitutes_blank_for_pending_formula() {
    let env = TestEnv::new("m204-chain");
    env.sc("SC_AUTO_SHARE", "0");
    for manual in [true, false] {
        for blank in [true, false] {
            for start in [1., 9.] {
                let mut a = app();
                let mut rule = dv_rule(DvStyle::Stop, true);
                rule.ranges = vec![(1, 0, 2, 0)];
                rule.allow_blank = blank;
                let s = a.wb.fixture_sheet_mut(0);
                s.dv = vec![rule];
                for (i, v) in [start, 7., 9.].into_iter().enumerate() {
                    s.set(i as u32, 0, number(v));
                }
                a.doc.calc.manual_calc = manual;
                a.wb.calc_manual = manual;
                a.sel = (1, 0);
                a.sel_end = (2, 0);
                a.begin_edit(Some("=A1+1".into()));
                let old = (a.undo.depth(), a.doc_gen, a.wb.dirty);
                assert_eq!(
                    a.commit_edit_fill_selection(),
                    start == 1.,
                    "{manual} {blank} {start} {}",
                    a.status
                );
                assert_eq!((a.doc.calc.manual_calc, a.wb.calc_manual), (manual, manual));
                let read = |w: &Workbook| [1, 2].map(|r| w.sheet(0).value(r, 0));
                crate::edit_regression_tests::m204_probe_file(
                    &env,
                    &a.wb,
                    &format!("chain-{manual}-{blank}-{start}"),
                );
                if start == 9. {
                    assert_eq!(read(&a.wb), [7., 9.].map(Value::Number));
                    assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), old);
                    assert!(
                        [1, 2]
                            .iter()
                            .all(|&r| a.wb.sheet(0).formula_of(r, 0).is_none())
                    );
                } else {
                    assert_eq!(a.undo.depth(), (1, 0));
                    assert!(
                        [1, 2]
                            .iter()
                            .all(|&r| a.wb.sheet(0).formula_of(r, 0).is_some())
                    );
                    let mut verify = a.wb.clone();
                    sheetcore::formula::recalc_all_force(&mut verify);
                    assert_eq!(read(&verify), [2., 3.].map(Value::Number));
                    a.do_undo(false);
                    assert_eq!(read(&a.wb), [7., 9.].map(Value::Number));
                }
            }
        }
    }
}

// #1095. Actual Alt+Down and Enter frames, then forced calculation on the file copy.
#[test]
fn column_picker_honors_non_list_rule_with_a_dependent_total() {
    let env = TestEnv::new("m204-column");
    env.sc("SC_AUTO_SHARE", "0");
    for candidate in ["9", "99", "Units"] {
        let ctx = egui::Context::default();
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.prefs.name_onboarded = true;
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.doc.collab.auto_share = false;
        let s = a.wb.fixture_sheet_mut(0);
        s.set(0, 0, text(candidate));
        s.set(1, 0, number(4.));
        s.set(1, 1, formula("=SUM(A2)*10"));
        let mut rule = dv_rule(DvStyle::Stop, true);
        rule.ranges = vec![(1, 0, 1, 0)];
        s.dv = vec![rule];
        s.dv_dirty = true;
        a.recalc_all_and_deps_adaptive();
        a.sel = (1, 0);
        a.sel_end = a.sel;
        ui_frame(&mut a, &ctx, vec![]);
        assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(40.));
        let before = (a.undo.depth(), a.doc_gen, a.wb.dirty);
        ui_frame(&mut a, &ctx, vec![key_event_alt(egui::Key::ArrowDown)]);
        assert_eq!(a.interaction.dv_open, Some((1, 0)));
        ui_frame(&mut a, &ctx, vec![key_event(egui::Key::Enter, false)]);
        let want = if candidate == "9" { 9. } else { 4. };
        assert_eq!(
            a.wb.sheet(0).value(1, 0),
            Value::Number(want),
            "{candidate} {}",
            a.status
        );
        if candidate != "9" {
            assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), before);
        } else {
            assert_eq!(a.undo.depth(), (1, 0));
        }
        let dest = env.path(&format!("picked-{candidate}.xlsx"));
        xlsx::save_atomic(&dest, &a.wb).unwrap();
        env.retain_xlsx(
            &format!("04-{}", dest.file_stem().unwrap().to_str().unwrap()),
            &dest,
        );
        let mut disk = xlsx::load(&dest).unwrap();
        sheetcore::formula::recalc_all_force(&mut disk);
        assert_eq!(disk.sheet(0).value(1, 1), Value::Number(want * 10.));
        assert!(sheetcore::dv::find(&disk.sheet(0).dv, 1, 0).is_some());
    }
}

// Input comes through full egui frames. No OS clipboard or physical input.
#[cfg(test)]
mod real_cse {
    use super::*;
    use egui::{Context, Event as E, Key as K, Modifiers as M, PointerButton, Pos2};
    use std::path::Path;
    // Only real UI input, selection and file commands after preparing the small XLSX.
    fn frame(a: &mut SheetApp, ctx: &Context, events: Vec<E>) {
        let modifiers = events
            .iter()
            .find_map(|e| match e {
                E::Key { modifiers, .. } | E::PointerButton { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default();
        let mut frame = eframe::Frame::_new_kittest();
        let _ = ctx.run(
            egui::RawInput {
                modifiers,
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(1560., 860.),
                )),
                ..Default::default()
            },
            |ctx| eframe::App::update(a, ctx, &mut frame),
        );
    }
    fn settle(a: &mut SheetApp, ctx: &Context) {
        for _ in 0..3 {
            frame(a, ctx, vec![]);
        }
    }
    fn press(a: &mut SheetApp, ctx: &Context, key: K, modifiers: M) -> (bool, bool) {
        let key_event = |pressed| E::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers,
        };
        frame(a, ctx, vec![key_event(true)]);
        let busy = a.tasks.busy || a.tasks.open_rx.is_some();
        let saving = a.has_pending_save();
        frame(a, ctx, vec![key_event(false)]);
        frame(a, ctx, vec![]);
        (saving, busy)
    }
    fn grid_select(a: &mut SheetApp, ctx: &Context, start: u32, reverse: bool) {
        let active = start + u32::from(reverse);
        let other = start + u32::from(!reverse);
        let pos = a.interaction.last_pane
            + egui::vec2(HEAD_W + 15., HEAD_H + a.wb.sheet(0).rows.pos(active) + 8.);
        frame(a, ctx, vec![E::PointerMoved(pos)]);
        for pressed in [true, false] {
            frame(
                a,
                ctx,
                vec![
                    E::PointerMoved(pos),
                    E::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: M::NONE,
                    },
                ],
            );
        }
        press(
            a,
            ctx,
            if reverse { K::ArrowUp } else { K::ArrowDown },
            M::SHIFT,
        );
        assert_eq!((a.sel, a.sel_end), ((active, 0), (other, 0)));
    }
    fn open(ctx: &Context, p: &Path) -> Box<SheetApp> {
        let mut a = SheetApp::new_with_context(ctx, None);
        a.app.my_name = "测试员".into();
        a.app.prefs.user_name = "测试员".into();
        a.app.prefs.name_onboarded = true;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        a.open_path(p.to_path_buf());
        crate::audit_history_tests::wait(
            &mut a,
            "open",
            |a| a.tasks.open_rx.is_some() || a.tasks.open_aux_rx.is_some() || a.tasks.busy,
            |a| a.poll_open(),
        );
        settle(&mut a, ctx);
        assert_eq!(a.wb.path.as_deref(), Some(p));
        a
    }
    #[test]
    fn cse_ctrl_shift_enter_reopens_the_array_or_keeps_the_draft_and_file() {
        let env = TestEnv::new("m204-cse-key");
        env.sc("SC_AUTO_SHARE", "0");
        for (key, manual, reverse, expr, accepted) in [
            ("valid", false, true, "={88;1}", true),
            ("reject", false, false, "={1;88}", false),
            ("reverse", true, true, "={1;88}", false),
            ("manual", true, false, "={88;1}", true),
            ("range", false, false, "=$C$1:$C$2", false),
        ] {
            let mut w = Workbook::new_blank();
            let mut tail = dv_rule(DvStyle::Stop, true);
            tail.ranges = vec![(1, 0, 1, 0)];
            let sh = w.fixture_sheet_mut(0);
            for (r, c, n) in [(0, 0, 7.), (1, 0, 9.), (0, 2, 1.), (1, 2, 88.)] {
                sh.set(r, c, number(n));
            }
            sh.set(0, 4, formula("=SUM(A1:A2)"));
            sh.dv.push(tail);
            sh.dv_dirty = true;
            sheetcore::formula::recalc_all_force(&mut w);
            w.calc_manual = manual;
            let path = env.path(&format!("cse-{key}.xlsx"));
            xlsx::save_atomic(&path, &w).unwrap();
            drop(w);
            let bytes = std::fs::read(&path).unwrap();
            let ctx = Context::default();
            crate::install_fonts(&ctx);
            let mut a = open(&ctx, &path);
            assert!(!a.wb.dirty);
            assert_eq!((a.wb.calc_manual, a.doc.calc.manual_calc), (manual, manual));
            assert_eq!(a.wb.sheets[0].value(0, 4), Value::Number(16.));
            assert_eq!(a.wb.sheets[0].dv[0].ranges, vec![(1, 0, 1, 0)]);
            grid_select(&mut a, &ctx, 0, reverse);
            for ch in expr.chars() {
                frame(&mut a, &ctx, vec![E::Text(ch.to_string())]);
            }
            settle(&mut a, &ctx);
            assert_eq!(a.editing.as_ref().map(|ed| ed.buf.as_str()), Some(expr));
            let stamp =
                |a: &SheetApp| (a.doc_gen, a.undo.depth(), a.undo.top_undo_id(), a.wb.dirty);
            let prior = stamp(&a);
            let ctrl = M::CTRL | M::COMMAND;
            press(&mut a, &ctx, K::Enter, ctrl | M::SHIFT);
            settle(&mut a, &ctx);
            assert!(!a.editor.cse_pending);
            let cells = |w: &Workbook| [0, 1].map(|r| w.sheets[0].value(r, 0));
            let orig = [7., 9.].map(Value::Number);
            if !accepted {
                assert_eq!(stamp(&a), prior, "{key}: {}", a.status);
                assert!(a.editor.dv_alert.is_none());
                let ed = a
                    .editing
                    .as_ref()
                    .expect("a Stop keeps the entered expression");
                assert_eq!(ed.buf, expr);
                assert!(ed.dv_error.is_some());
                assert!(a.wb.sheets[0].arrays.is_empty());
                assert_eq!(cells(&a.wb), orig);
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
                continue;
            }
            assert!(a.editing.is_none(), "{key}: {}", a.status);
            assert_eq!(a.undo.depth(), (prior.1.0 + 1, 0));
            assert_eq!(a.wb.sheets[0].arrays.len(), 1);
            assert_eq!(a.wb.sheets[0].arrays[0].1, (0, 0, 1, 0));
            press(&mut a, &ctx, K::S, ctrl);
            crate::audit_history_tests::wait(
                &mut a,
                "Ctrl+S",
                |a| a.has_pending_save(),
                |a| a.poll_save(),
            );
            settle(&mut a, &ctx);
            assert!(!a.wb.dirty);
            assert_ne!(std::fs::read(&path).unwrap(), bytes);
            let mut disk = xlsx::load(&path).unwrap();
            assert_eq!(disk.sheets[0].arrays.len(), 1);
            assert_eq!(disk.sheets[0].arrays[0].1, (0, 0, 1, 0));
            assert_eq!(disk.sheets[0].dv[0].ranges, vec![(1, 0, 1, 0)]);
            assert_eq!(disk.sheets[0].formula_of(0, 0), Some(expr));
            sheetcore::formula::recalc_all_force(&mut disk);
            assert_eq!(cells(&disk), [88., 1.].map(Value::Number));
            assert_eq!(disk.sheets[0].value(0, 4), Value::Number(89.));
            env.retain_xlsx(&format!("04-key575-{key}"), &path);
            press(&mut a, &ctx, K::Z, ctrl);
            settle(&mut a, &ctx);
            assert!(a.wb.sheets[0].arrays.is_empty());
            assert_eq!(cells(&a.wb), orig);
            press(&mut a, &ctx, K::Y, ctrl);
            settle(&mut a, &ctx);
            assert_eq!(a.wb.sheets[0].arrays.len(), 1);
            assert_eq!(a.wb.sheets[0].formula_of(0, 0), Some(expr));
        }
    }
}

#[test]
fn cse_validates_horizontal_dependent_rules_and_keeps_sparse_bounds() {
    let env = TestEnv::new("m204-cse-horizontal");
    env.sc("SC_AUTO_SHARE", "0");
    for manual in [false, true] {
        for valid in [false, true] {
            let mut a = app();
            a.wb.calc_manual = manual;
            a.doc.calc.manual_calc = manual;
            let mut rule = dv_rule(DvStyle::Stop, true);
            rule.ranges = vec![(0, 0, 0, 0)];
            rule.kind = DvKind::Custom;
            rule.f1 = "=B1=2".into();
            rule.f2.clear();
            let sh = a.wb.fixture_sheet_mut(0);
            sh.dv = vec![rule];
            sh.set(0, 0, number(7.));
            // The pre-edit B1 predicts exactly the wrong decision.
            sh.set(0, 1, number(if valid { 9. } else { 2. }));
            a.sel = (0, 1);
            a.sel_end = (0, 0);
            let draft = if valid { "={88,2}" } else { "={88,9}" };
            a.begin_edit(Some(draft.into()));
            let stamp = (a.doc_gen, a.undo.depth(), a.wb.dirty);
            a.editor.cse_pending = true;
            assert_eq!(a.commit_edit(None), valid, "manual={manual} {}", a.status);
            if valid {
                assert_eq!(a.wb.sheets[0].arrays[0].1, (0, 0, 0, 1));
                let mut recalculated = a.wb.clone();
                sheetcore::formula::recalc_all_force(&mut recalculated);
                assert_eq!(recalculated.sheets[0].value(0, 1), Value::Number(2.));
                assert!(a.apply_undo(false));
                assert!(a.wb.sheets[0].arrays.is_empty());
                assert_eq!(a.wb.sheets[0].value(0, 1), Value::Number(9.));
            } else {
                assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), stamp);
                assert!(a.wb.sheets[0].arrays.is_empty());
                assert_eq!(a.wb.sheets[0].value(0, 1), Value::Number(2.));
                assert_eq!(a.editing.as_ref().map(|ed| ed.buf.as_str()), Some(draft));
            }
        }
    }
    // A single sparse rule beyond the dense key limit may observe a scalar
    // broadcast. Never fill the intervening half-million live preview cells.
    let last = sheetcore::undo::MAX_DENSE_RECT_KEYS as u32;
    for (draft, valid) in [("=88", false), ("=2", true)] {
        let mut a = app();
        a.doc.calc.manual_calc = true;
        a.wb.calc_manual = true;
        let mut rule = dv_rule(DvStyle::Stop, true);
        rule.ranges = vec![(last, 0, last, 0)];
        let sh = a.wb.fixture_sheet_mut(0);
        sh.set(last, 0, number(3.));
        sh.dv = vec![rule];
        a.sel = (0, 0);
        a.sel_end = (last, 0);
        a.begin_edit(Some(draft.into()));
        a.editor.cse_pending = true;
        assert_eq!(a.commit_edit(None), valid, "{}", a.status);
        assert_eq!(a.undo.depth(), (valid as usize, 0));
        assert!(a.wb.sheets[0].len() < 5);
        if valid {
            assert!(a.apply_undo(false));
        }
        assert_eq!(a.wb.sheets[0].value(last, 0), Value::Number(3.));
        assert!(a.wb.sheets[0].arrays.is_empty());
    }
}

#[test]
fn cse_warning_rechecks_the_stored_owner_result_and_rule() {
    let env = TestEnv::new("m204-cse-warning-target");
    env.sc("SC_AUTO_SHARE", "0");
    for action in ["same", "changed-source", "changed-tail-rule", "second"] {
        let mut a = app();
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        let mut rule = dv_rule(DvStyle::Warning, true);
        rule.ranges = vec![(1, 0, 1, 0)];
        let sh = a.wb.fixture_sheet_mut(0);
        sh.set(0, 0, number(7.));
        sh.set(1, 0, number(9.));
        sh.set(0, 2, number(1.));
        sh.set(1, 2, number(88.));
        sh.dv = vec![rule];
        a.sel = (0, 0);
        a.sel_end = (1, 0);
        a.begin_edit(Some("=$C$1:$C$2".into()));
        a.editor.cse_pending = true;
        assert!(!a.commit_edit(None));
        assert!(a.editor.dv_alert.is_some());
        assert!(!a.editor.cse_pending);
        assert_eq!(a.undo.depth(), (0, 0));
        // Synthetic late updates isolate confirmation from keyboard delivery.
        if action == "changed-source" {
            a.wb.fixture_sheet_mut(0).set(1, 2, number(89.));
        } else if action == "changed-tail-rule" {
            a.wb.fixture_sheet_mut(0).dv[0].error_style = DvStyle::Stop;
        }
        let before = (a.doc_gen, a.undo.depth(), a.wb.dirty);
        a.resolve_dv_alert(if action == "second" {
            DvAlertChoice::Secondary
        } else {
            DvAlertChoice::Primary
        });
        assert!(!a.editor.cse_pending);
        if action == "same" {
            assert_eq!(a.undo.depth(), (1, 0));
            assert_eq!(a.wb.sheets[0].arrays[0].1, (0, 0, 1, 0));
            assert_eq!(a.wb.sheets[0].formula_of(0, 0), Some("=$C$1:$C$2"));
            continue;
        }
        assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), before);
        assert!(a.wb.sheets[0].arrays.is_empty());
        assert_eq!(a.wb.sheets[0].value(1, 0), Value::Number(9.));
        if action == "second" {
            assert_eq!(
                a.editing.as_ref().map(|e| e.buf.as_str()),
                Some("=$C$1:$C$2")
            );
        } else {
            assert!(
                a.editor
                    .dv_alert
                    .as_ref()
                    .is_some_and(|v| v.target.as_ref().is_some_and(|t| t.moved))
            );
            a.resolve_dv_alert(DvAlertChoice::Cancel);
            assert!(a.editor.dv_alert.is_none());
        }
    }
}

// #575. Uses the actual alert resolver. Physical keyboard input is separate.
#[test]
fn array_warning_only_resumes_the_array_and_cannot_mask_a_later_stop() {
    let env = TestEnv::new("m2x04-cse-alert");
    env.sc("SC_AUTO_SHARE", "0");
    for mode in ["cancel", "accept", "later-stop"] {
        let mut a = app();
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        let mut first = dv_rule(DvStyle::Warning, true);
        first.ranges = vec![(0, 0, 0, 0)];
        let mut last = dv_rule(DvStyle::Stop, true);
        last.ranges = vec![(1, 0, 1, 0)];
        let sh = a.wb.fixture_sheet_mut(0);
        sh.dv = vec![first, last];
        sh.dv_dirty = true;
        sh.set(0, 0, number(7.));
        sh.set(1, 0, number(9.));
        let before = (a.undo.depth(), a.doc_gen, a.wb.dirty);
        a.sel = (1, 0);
        a.sel_end = (0, 0);
        let expr = if mode == "later-stop" {
            "={88;99}"
        } else {
            "={88;2}"
        };
        a.begin_edit(Some(expr.into()));
        a.editor.cse_pending = true;
        assert!(!a.commit_edit(None));
        let cells = |w: &Workbook| [0, 1].map(|r| w.sheet(0).value(r, 0));
        assert_eq!(cells(&a.wb), [7., 9.].map(Value::Number));
        assert!(a.wb.sheet(0).arrays.is_empty());
        assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), before);
        assert!(!a.editor.cse_pending);
        if mode == "later-stop" {
            assert!(a.editor.dv_alert.is_none());
            assert!(
                a.editing
                    .as_ref()
                    .is_some_and(|e| e.buf == expr && e.dv_error.is_some())
            );
            assert!(a.status.contains("A2"), "{}", a.status);
            continue;
        }
        assert!(
            a.editor
                .dv_alert
                .as_ref()
                .is_some_and(|w| w.msg.contains("A1"))
        );
        if mode == "cancel" {
            a.resolve_dv_alert(DvAlertChoice::Cancel);
            assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), before);
            assert!(a.wb.sheet(0).arrays.is_empty());
            assert_eq!(cells(&a.wb), [7., 9.].map(Value::Number));
        } else {
            a.resolve_dv_alert(DvAlertChoice::Primary);
            assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
            assert_eq!(a.wb.sheet(0).arrays.len(), 1);
            assert_eq!(a.wb.sheet(0).arrays[0].1, (0, 0, 1, 0));
            assert!(a.wb.sheet(0).formula_of(0, 0).is_some());
            let path = env.path("warning-accepted.xlsx");
            sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
            let mut back = sheetcore::xlsx::load(&path).unwrap();
            sheetcore::formula::recalc_all_force(&mut back);
            assert_eq!(cells(&back), [88., 2.].map(Value::Number));
            assert_eq!(back.sheet(0).arrays[0].1, (0, 0, 1, 0));
            assert!(a.apply_undo(false));
            assert_eq!(cells(&a.wb), [7., 9.].map(Value::Number));
        }
    }
}
