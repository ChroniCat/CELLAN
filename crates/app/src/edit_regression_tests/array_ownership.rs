use super::*;
use crate::test_env::TestEnv;
use sheetcore::{CellRef, Workbook, formula::recalc_all_force, xlsx};

#[cfg(test)]
fn ready() -> Box<SheetApp> {
    let mut a = app();
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.doc.collab.auto_share = false;
    a.app.autosave = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.local_history = false;
    a.app.prefs.backup_enabled = false;
    a
}

#[cfg(test)]
fn three(w: &Workbook, c: u32) -> [Value; 3] {
    [1, 2, 3].map(|r| w.sheet(0).value(r, c))
}

#[cfg(test)]
fn fixed() -> Box<SheetApp> {
    let mut a = ready();
    let s = a.wb.sheet_mut(0);
    s.set(0, 0, number(47.));
    for row in 1..=3 {
        s.set(row, 3, number(row as f64));
        s.set(row, 4, number(46. + row as f64));
    }
    a.sel = (1, 0);
    a.sel_end = (3, 0);
    a.begin_edit_at(Some("=$D$2:$D$4*2".into()), EditSpot::Grid);
    a.editor.cse_pending = true;
    assert!(a.commit_edit(None));
    recalc_all_force(&mut a.wb);
    assert_eq!(three(&a.wb, 0), [2., 4., 6.].map(Value::Number));
    assert_eq!(a.wb.sheet(0).arrays, [(CellRef::new(1, 0), (1, 0, 3, 0))]);
    a.sel = (1, 0);
    a.sel_end = (3, 0);
    a.wb.dirty = false;
    a
}

#[test]
fn deleting_a_slice_of_a_fixed_array_is_atomic_for_rows_and_columns() {
    let env = TestEnv::new("fixed-array-delete");
    env.sc("SC_AUTO_SHARE", "0");
    for cols in [false, true] {
        for ranges in [
            vec![(1, 1)],
            vec![(2, 2)],
            vec![(3, 3)],
            vec![(1, 1), (6, 6)],
            vec![(1, 3)],
        ] {
            let mut a = ready();
            let rect = if cols { (1, 1, 1, 3) } else { (1, 1, 3, 1) };
            let s = a.wb.sheet_mut(0);
            s.set(
                1,
                1,
                formula(if cols {
                    "=SEQUENCE(1,3)"
                } else {
                    "=SEQUENCE(3)"
                }),
            );
            s.arrays.push((CellRef::new(1, 1), rect));
            s.set(12, 12, number(71.));
            recalc_all_force(&mut a.wb);
            let check = |w: &Workbook| {
                assert_eq!(w.sheet(0).arrays, [(CellRef::new(1, 1), rect)]);
                assert_eq!(w.sheet(0).value(12, 12), Value::Number(71.));
                for i in 1..=3 {
                    let (r, c) = if cols { (1, i) } else { (i, 1) };
                    assert_eq!(w.sheet(0).value(r, c), Value::Number(i as f64));
                }
            };
            check(&a.wb);
            a.wb.dirty = false;
            let old = (
                a.undo.depth(),
                a.doc_gen,
                a.wb.sheet(0).coordinate_revision(),
            );
            crate::structural_ops::delete_axis_intervals(&mut *a, cols, ranges.clone());
            if ranges == [(1, 3)] {
                assert!(a.wb.sheet(0).arrays.is_empty(), "{}", a.status);
                assert_eq!(a.undo.depth().0, old.0.0 + 1);
                a.do_undo_now(false);
                recalc_all_force(&mut a.wb);
                check(&a.wb);
                a.do_undo_now(true);
                assert!(a.wb.sheet(0).arrays.is_empty());
            } else {
                check(&a.wb);
                assert_eq!(
                    (
                        a.undo.depth(),
                        a.doc_gen,
                        a.wb.sheet(0).coordinate_revision()
                    ),
                    old
                );
                assert!(!a.wb.dirty);
            }
        }
    }
}

#[test]
fn fixed_move_and_clear_leave_the_source_free_for_stored_input_after_recalculation() {
    let env = TestEnv::new("fixed-array-move");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for manual in [false, true] {
        for op in ["move", "clear", "large"] {
            let mut a = fixed();
            a.wb.calc_manual = manual;
            a.doc.calc.manual_calc = manual;
            let depth = a.undo.depth().0;
            if op == "move" {
                assert!(a.move_selection_with_history(0, 2, true));
            } else {
                if op == "large" {
                    a.sel_end.0 = 20_001;
                }
                a.ribbon_action("ClearValues", &ctx);
            }
            let verify = |w: &Workbook| {
                if op == "move" {
                    assert_eq!(w.sheet(0).arrays, [(CellRef::new(1, 2), (1, 2, 3, 2))]);
                    assert_eq!(three(w, 2), [2., 4., 6.].map(Value::Number));
                } else {
                    assert!(w.sheet(0).arrays.is_empty(), "{op}");
                }
            };
            verify(&a.wb);
            assert_eq!(a.undo.depth().0, depth + 1);
            a.do_undo_now(false);
            recalc_all_force(&mut a.wb);
            assert_eq!(three(&a.wb, 0), [2., 4., 6.].map(Value::Number));
            assert_eq!(a.wb.sheet(0).arrays, [(CellRef::new(1, 0), (1, 0, 3, 0))]);
            a.do_undo_now(true);
            recalc_all_force(&mut a.wb);
            verify(&a.wb);
            if op == "move" {
                a.sel = (2, 2);
                a.sel_end = a.sel;
                a.ribbon_action("ClearValues", &ctx);
                assert_eq!(a.undo.depth().0, depth + 1);
                verify(&a.wb);
            }
            a.sel = (2, 0);
            a.sel_end = a.sel;
            a.begin_edit(Some("33".into()));
            assert!(a.commit_edit(None));
            let path = env.path(&format!("{manual}-{op}.xlsx"));
            for pass in 0..2 {
                if pass == 1 {
                    a.ribbon_action("CalculateNow", &ctx);
                    wait_open(&mut a);
                }
                assert_eq!(a.wb.sheet(0).value(2, 0), Value::Number(33.));
                let receipt = xlsx::save_atomic_with_receipt(&path, &a.wb).unwrap();
                receipt.adopt_document(&mut a.wb, &path, true);
                let reopened = xlsx::load(&path).unwrap();
                assert_eq!(reopened.sheet(0).value(2, 0), Value::Number(33.));
                verify(&reopened);
                env.retain_xlsx(&format!("525-{op}-{manual}-{pass}"), &path);
            }
        }
    }
}

#[test]
fn paste_and_fill_retire_a_replaced_fixed_array_with_its_undo_entry() {
    let env = TestEnv::new("fixed-array-replace");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for op in ["paste", "values", "text", "fill", "large"] {
        let mut a = fixed();
        let before = a.undo.depth().0;
        match op {
            "paste" | "values" => {
                a.sel = (1, 4);
                a.sel_end = (3, 4);
                a.clip_copy(false, &ctx);
                a.sel = (1, 0);
                a.sel_end = a.sel;
                a.clip_paste(op == "values", a.clipboard.clip_stamp.clone());
            }
            "text" => a.clip_paste(false, Some("47\n48\n49".into())),
            _ => {
                a.sel = (0, 0);
                if op == "large" {
                    a.sel_end.0 = 17000;
                }
                a.fill_cmd(true);
            }
        }
        let verify = |w: &Workbook| {
            let values = if matches!(op, "fill" | "large") {
                [47.; 3]
            } else {
                [47., 48., 49.]
            };
            assert_eq!(three(w, 0), values.map(Value::Number), "{op}");
            assert!(w.sheet(0).arrays.is_empty());
            if op == "large" {
                assert_eq!(w.sheet(0).value(17000, 0), Value::Number(47.));
            }
        };
        assert_eq!(a.undo.depth().0, before + 1, "{op} {}", a.status);
        recalc_all_force(&mut a.wb);
        verify(&a.wb);
        a.do_undo_now(false);
        assert_eq!(a.undo.depth().0, before, "{op} {}", a.status);
        recalc_all_force(&mut a.wb);
        assert_eq!(a.wb.sheet(0).arrays, [(CellRef::new(1, 0), (1, 0, 3, 0))]);
        assert_eq!(three(&a.wb, 0), [2., 4., 6.].map(Value::Number));
        a.do_undo_now(true);
        recalc_all_force(&mut a.wb);
        verify(&a.wb);
        let path = env.path(&format!("{op}.xlsx"));
        xlsx::save_atomic(&path, &a.wb).unwrap();
        verify(&xlsx::load(&path).unwrap());
        env.retain_xlsx(&format!("604-{op}"), &path);
    }
}

#[test]
fn large_clear_without_the_anchor_leaves_derived_values_and_history_intact() {
    let env = TestEnv::new("spill-clear-tail");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for n in [1_u32, 16_384, 16_385, 20_000, 1_048_573] {
        let mut a = ready();
        a.wb.sheet_mut(0).set(2, 2, formula("=SEQUENCE(4,1,31)"));
        recalc_all_force(&mut a.wb);
        a.wb.calc_manual = true;
        a.doc.calc.manual_calc = true;
        a.wb.dirty = false;
        a.sel = (3, 2);
        a.sel_end = (n + 2, 2);
        let check = |s: &sheetcore::Sheet| {
            for r in 2..=5 {
                assert_eq!(s.value(r, 2), Value::Number(29. + r as f64));
                assert_eq!(s.input_state(r, 2).is_spill_tail(), r != 2);
            }
        };
        check(a.wb.sheet(0));
        let state = (
            a.undo.depth(),
            a.doc_gen,
            a.wb.sheet(0).cell_version().clone(),
        );
        a.ribbon_action("ClearValues", &ctx);
        check(a.wb.sheet(0));
        assert_eq!(
            (
                a.undo.depth(),
                a.doc_gen,
                a.wb.sheet(0).cell_version().clone()
            ),
            state
        );
        assert!(!a.wb.dirty);
        let path = env.path(&format!("tail-{n}.xlsx"));
        xlsx::save_atomic(&path, &a.wb).unwrap();
        let mut b = xlsx::load(&path).unwrap();
        check(b.sheet(0));
        recalc_all_force(&mut b);
        check(b.sheet(0));
    }
}

#[cfg(test)]
fn spill_precision_sample(w: &mut Workbook) {
    w.precision_as_displayed = true;
    let sh = w.sheet_mut(0);
    sh.set_with_dynamic_declaration(0, 2, formula("=SEQUENCE(2)/3"), true);
    sh.set(0, 3, formula("=C2*100"));
    recalc_all_force(w);
}

#[cfg(test)]
fn check_spill_precision(w: &Workbook, styled: bool) {
    let sh = w.sheet(0);
    let value = if styled { 0.67 } else { 2.0 / 3.0 };
    assert!(sh.authored_input(1, 2).is_none() && sh.input_state(1, 2).is_spill_tail());
    assert_eq!(w.styles.get(sh.style_of(1, 2)).format == "#,##0.00", styled);
    for (r, c, x) in [(0, 2, 1.0 / 3.0), (1, 2, value), (0, 3, value * 100.0)] {
        let Value::Number(v) = sh.value(r, c) else {
            panic!("({r},{c}) {:?}", sh.value(r, c))
        };
        assert!((v - x).abs() < 1e-10, "({r},{c}) {v} != {x}");
    }
}

#[cfg(test)]
fn finish_spill_recalc(a: &mut SheetApp) {
    let ctx = egui::Context::default();
    crate::audit_history_tests::wait(
        a,
        "溢出重算",
        |app| app.tasks.recalc_pending(),
        |app| {
            app.poll_silent_recalc();
            app.start_silent_recalc(&ctx);
        },
    );
}

#[test]
fn comma_style_keeps_a_display_precision_spill_reversible_through_save() {
    let env = TestEnv::new("spill-style-undo");
    env.sc("SC_AUTO_SHARE", "0");
    let p = env.path("precision.xlsx");
    let mut w = Workbook::new_blank();
    spill_precision_sample(&mut w);
    xlsx::save_atomic(&p, &w).unwrap();
    let mut a = crate::audit_history_tests::open(&p, "test");
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    finish_spill_recalc(&mut a);
    check_spill_precision(&a.wb, false);
    let depth = a.undo.depth().0;
    a.sel = (1, 2);
    a.sel_end = a.sel;
    a.ribbon_action("CommaStyle", &egui::Context::default());
    for (step, styled) in [true, false, true].into_iter().enumerate() {
        if step != 0 {
            assert!(a.apply_undo(styled), "{}", a.status);
        }
        finish_spill_recalc(&mut a);
        assert_eq!(a.undo.depth().0, depth + usize::from(styled));
        check_spill_precision(&a.wb, styled);
        crate::audit_history_tests::save(&mut a);
        assert!(!a.wb.dirty, "{}", a.status);
        let mut check = xlsx::load(&p).unwrap();
        check_spill_precision(&check, styled);
        recalc_all_force(&mut check);
        check_spill_precision(&check, styled);
    }
}

#[test]
fn display_precision_spill_style_sync_never_sends_a_replacement_constant() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    let env = TestEnv::new("spill-style-live");
    let (mut h, mut g) = sort_apps_with_baseline(&env, spill_precision_sample);
    for a in [&mut h, &mut g] {
        finish_spill_recalc(a);
        check_spill_precision(&a.wb, false);
    }
    h.sel = (1, 2);
    h.sel_end = h.sel;
    h.ribbon_action("CommaStyle", &egui::Context::default());
    for (step, styled) in [true, false, true].into_iter().enumerate() {
        if step != 0 {
            assert!(h.apply_undo(styled), "{}", h.status);
        }
        until(&mut h, &mut g, |_, peer| {
            let sh = peer.wb.sheet(0);
            (peer.wb.styles.get(sh.style_of(1, 2)).format == "#,##0.00") == styled
        });
        for a in [&mut h, &mut g] {
            finish_spill_recalc(a);
            check_spill_precision(&a.wb, styled);
        }
    }
}

#[test]
fn cut_moves_the_fixed_array_as_one_unit_inside_and_across_sheets() {
    let env = TestEnv::new("cut-array-ownership");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for manual in [false, true] {
        for dst in [0, 1] {
            let mut a = fixed();
            if a.wb.sheets.len() < 2 {
                a.wb.sheets.push(sheetcore::Sheet::new("Second"));
            }
            a.wb.calc_manual = manual;
            a.doc.calc.manual_calc = manual;
            let depth = a.undo.depth().0;
            a.clip_copy(true, &ctx);
            a.sheet_idx = dst;
            a.sel = (3, 2);
            a.sel_end = a.sel;
            a.clip_paste(false, a.clipboard.clip_stamp.clone());
            let check = |w: &Workbook| {
                if dst != 0 {
                    assert!(w.sheet(0).arrays.is_empty());
                }
                let s = w.sheet(dst);
                assert_eq!(s.arrays, [(CellRef::new(3, 2), (3, 2, 5, 2))]);
                assert_eq!(
                    [3, 4, 5].map(|r| s.value(r, 2)),
                    [2., 4., 6.].map(Value::Number)
                );
                assert!(s.input_state(4, 2).is_spill_tail());
                assert!(s.authored_input(4, 2).is_none());
            };
            assert_eq!(a.undo.depth().0, depth + 1, "{manual}/{dst}: {}", a.status);
            check(&a.wb);
            a.do_undo_now(false);
            recalc_all_force(&mut a.wb);
            assert_eq!(three(&a.wb, 0), [2., 4., 6.].map(Value::Number));
            assert_eq!(a.wb.sheet(0).arrays, [(CellRef::new(1, 0), (1, 0, 3, 0))]);
            assert!(a.wb.sheet(1).arrays.is_empty());
            a.do_undo_now(true);
            recalc_all_force(&mut a.wb);
            check(&a.wb);
            a.sheet_idx = 0;
            a.sel = (2, 0);
            a.sel_end = a.sel;
            a.begin_edit(Some("33".into()));
            assert!(a.commit_edit(None));
            recalc_all_force(&mut a.wb);
            assert_eq!(a.wb.sheet(0).value(2, 0), Value::Number(33.));
            let path = env.path(&format!("cut-{manual}-{dst}.xlsx"));
            xlsx::save_atomic(&path, &a.wb).unwrap();
            let mut reopened = xlsx::load(&path).unwrap();
            recalc_all_force(&mut reopened);
            assert_eq!(reopened.sheet(0).value(2, 0), Value::Number(33.));
            check(&reopened);
        }
    }
}

#[test]
fn office_paste_checks_placed_cells_instead_of_claiming_the_ragged_holes() {
    use crate::office_clipboard::{OfficeBlock, OfficeCell};
    let env = TestEnv::new("html-array-ownership");
    env.sc("SC_AUTO_SHARE", "0");
    let cell = |text: &str| OfficeCell {
        text: text.into(),
        kind: 1,
        colspan: 1,
        rowspan: 1,
        ..Default::default()
    };
    for hole in [true, false] {
        let mut a = fixed();
        let depth = a.undo.depth();
        a.sel_end = a.sel;
        let block = OfficeBlock {
            rows: vec![
                vec![cell("A")],
                if hole { vec![] } else { vec![cell("B")] },
                vec![cell("C")],
            ],
        };
        assert!(a.paste_office_block(&block));
        recalc_all_force(&mut a.wb);
        if hole {
            assert_eq!(a.undo.depth(), depth);
        } else {
            assert_eq!(a.undo.depth().0, depth.0 + 1, "{}", a.status);
            assert!(a.wb.sheet(0).arrays.is_empty());
            assert_eq!(
                three(&a.wb, 0),
                ["A", "B", "C"].map(|s| Value::Text(s.into()))
            );
            a.do_undo_now(false);
            recalc_all_force(&mut a.wb);
        }
        assert_eq!(a.wb.sheet(0).arrays, [(CellRef::new(1, 0), (1, 0, 3, 0))]);
        assert_eq!(three(&a.wb, 0), [2., 4., 6.].map(Value::Number));
    }
}

#[test]
fn cut_paste_values_retires_the_source_without_attaching_an_array_to_numbers() {
    let env = TestEnv::new("cut-array-values");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for dst in [0, 1] {
        let mut a = fixed();
        if a.wb.sheets.len() < 2 {
            a.wb.sheets.push(sheetcore::Sheet::new("Second"));
        }
        a.clip_copy(true, &ctx);
        a.sheet_idx = dst;
        a.sel = (3, 2);
        a.sel_end = a.sel;
        a.clip_paste(true, a.clipboard.clip_stamp.clone());
        let check = |w: &Workbook| {
            assert!(w.sheet(0).arrays.is_empty() && w.sheet(dst).arrays.is_empty());
            assert_eq!(three(w, 0), [Value::Empty, Value::Empty, Value::Empty]);
            let s = w.sheet(dst);
            for (r, expected) in [(3, 2.), (4, 4.), (5, 6.)] {
                assert_eq!(s.authored_input(r, 2).as_deref(), Some(&number(expected)));
                assert!(!s.input_state(r, 2).is_spill_tail());
            }
        };
        recalc_all_force(&mut a.wb);
        check(&a.wb);
        a.do_undo_now(false);
        recalc_all_force(&mut a.wb);
        assert_eq!(a.wb.sheet(0).arrays, [(CellRef::new(1, 0), (1, 0, 3, 0))]);
        assert_eq!(three(&a.wb, 0), [2., 4., 6.].map(Value::Number));
        a.do_undo_now(true);
        recalc_all_force(&mut a.wb);
        check(&a.wb);
        let path = env.path(&format!("cut-values-{dst}.xlsx"));
        xlsx::save_atomic(&path, &a.wb).unwrap();
        check(&xlsx::load(&path).unwrap());
    }
}

#[test]
fn overlapping_fixed_array_cut_agrees_across_the_sparse_boundary() {
    let env = TestEnv::new("cut-fixed-overlap");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for height in [4096_u32, 4097] {
        for values_only in [false, true] {
            let mut a = fixed();
            a.wb.sheet_mut(0).set(height, 0, number(913.));
            a.interaction.nav_rect = None;
            a.sel_end = (height, 0); // A2:A4097 or A2:A4098
            assert_eq!(a.sel_rect(), (1, 0, height, 0));
            let before = a.undo.depth().0;
            a.clip_copy(true, &ctx);
            let clip = a.clipboard.clip.as_ref().expect("internal cut");
            assert!(clip.cut);
            assert_eq!(clip.matrix_dimensions(), (height, 1));
            a.sel = (2, 0); // A3 overlaps the old tail but the entire array is moving.
            a.sel_end = a.sel;
            a.clip_paste(values_only, a.clipboard.clip_stamp.clone());
            let check = |w: &Workbook, moved: bool| {
                let s = w.sheet(0);
                let top = if moved { 2 } else { 1 };
                let literal = moved && values_only;
                assert_eq!(s.value(0, 0), Value::Number(47.));
                assert_eq!(s.value(if moved { 1 } else { 4 }, 0), Value::Empty);
                assert_eq!(s.value(height + u32::from(moved), 0), Value::Number(913.));
                assert_eq!(s.value(height + u32::from(!moved), 0), Value::Empty);
                if literal {
                    assert!(s.arrays.is_empty());
                } else {
                    assert_eq!(s.arrays, [(CellRef::new(top, 0), (top, 0, top + 2, 0))]);
                    assert!(s.formula_of(top, 0).is_some());
                }
                for (r, result) in [(top, 2.), (top + 1, 4.), (top + 2, 6.)] {
                    assert_eq!(s.value(r, 0), Value::Number(result));
                    assert_eq!(s.input_state(r, 0).is_spill_tail(), !literal && r != top);
                    if literal {
                        assert_eq!(s.authored_input(r, 0).as_deref(), Some(&number(result)));
                    } else if r != top {
                        assert!(s.authored_input(r, 0).is_none());
                    }
                }
            };
            for (step, moved) in [true, false, true].into_iter().enumerate() {
                if step != 0 {
                    a.do_undo_now(moved);
                }
                finish_spill_recalc(&mut a);
                assert_eq!(
                    a.undo.depth().0,
                    before + usize::from(moved),
                    "{height} rows, values_only={values_only}, step={step}: {}",
                    a.status
                );
                check(&a.wb, moved);
            }
            let path = env.path(&format!("overlap-{height}-{values_only}.xlsx"));
            xlsx::save_atomic(&path, &a.wb).unwrap();
            let mut reopened = xlsx::load(&path).unwrap();
            recalc_all_force(&mut reopened);
            check(&reopened, true);
        }
    }
}

#[test]
fn filtered_cut_ignores_an_entire_hidden_array_but_rejects_an_exposed_slice() {
    let env = TestEnv::new("cut-fixed-filter");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for visible in [Some(1_u32), Some(2), None] {
        let mut a = fixed();
        let sh = a.wb.sheet_mut(0);
        sh.set(4, 0, number(81.));
        sh.hidden_rows.insert_range(1, 3);
        if let Some(r) = visible {
            sh.hidden_rows.remove(&r);
        }
        a.sel = (0, 0);
        a.sel_end = (4, 0);
        a.clip_copy(true, &ctx);
        let clip = a.clipboard.clip.as_ref().expect("filtered cut");
        assert!(clip.cut);
        let expected = visible.map_or_else(|| vec![0, 4], |r| vec![0, r, 4]);
        assert_eq!(clip.source_rows.as_deref(), Some(expected.as_slice()));
        a.sel = (9, 5);
        a.sel_end = a.sel;
        let state = |a: &SheetApp| {
            (
                a.undo.depth(),
                a.doc_gen,
                a.wb.dirty,
                a.wb.sheet(0).cell_version().clone(),
            )
        };
        let before = state(&a);
        a.clip_paste(false, a.clipboard.clip_stamp.clone());
        let check = |w: &Workbook, moved: bool| {
            let sh = w.sheet(0);
            assert_eq!(sh.arrays, [(CellRef::new(1, 0), (1, 0, 3, 0))]);
            assert_eq!(three(w, 0), [2., 4., 6.].map(Value::Number));
            assert!(sh.formula_of(1, 0).is_some());
            assert!(sh.input_state(2, 0).is_spill_tail());
            assert!(sh.authored_input(2, 0).is_none());
            for (source, dest, amount) in [(0, 9, 47.), (4, 10, 81.)] {
                let value = Value::Number(amount);
                assert_eq!(
                    sh.value(source, 0),
                    if moved { Value::Empty } else { value.clone() }
                );
                assert_eq!(sh.value(dest, 5), if moved { value } else { Value::Empty });
            }
            assert_eq!(sh.value(11, 5), Value::Empty);
        };
        if visible.is_some() {
            assert_eq!(state(&a), before, "{}", a.status);
            check(&a.wb, false);
            continue;
        }
        for (step, moved) in [true, false, true].into_iter().enumerate() {
            if step != 0 {
                a.do_undo_now(moved);
            }
            finish_spill_recalc(&mut a);
            assert_eq!(
                a.undo.depth().0,
                before.0.0 + usize::from(moved),
                "{}",
                a.status
            );
            check(&a.wb, moved);
        }
    }
}

#[test]
fn fixed_array_axis_room_refuses_slices_and_commits_a_whole_delete_on_both_peers() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    let env = TestEnv::new("fixed-delete-room");
    env.sc("SC_AUTO_SHARE", "0");
    for cols in [false, true] {
        let rect = if cols { (4, 4, 4, 6) } else { (4, 4, 6, 4) };
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |w| {
            let s = w.sheet_mut(0);
            s.set(
                4,
                4,
                formula(if cols {
                    "=SEQUENCE(1,3)"
                } else {
                    "=SEQUENCE(3)"
                }),
            );
            s.arrays.push((CellRef::new(4, 4), rect));
            s.set(12, 12, number(71.));
            recalc_all_force(w);
        });
        for a in [&mut host, &mut guest] {
            a.workspace.show_start = false;
            a.workspace.has_open_workbook = true;
            a.app.autosave = false;
            a.app.prefs.autorecover = false;
        }
        let intact = |a: &SheetApp| {
            let s = a.wb.sheet(0);
            assert_eq!(s.arrays, [(CellRef::new(4, 4), rect)]);
            assert_eq!(s.value(12, 12), Value::Number(71.));
            assert!(s.formula_of(4, 4).is_some());
        };
        let state = |a: &SheetApp| (a.undo.depth(), a.wb.sheet(0).coordinate_revision());
        let before = (state(&host), state(&guest));
        for intervals in [
            vec![(4, 4)],
            vec![(5, 5)],
            vec![(6, 6)],
            vec![(4, 4), (8, 9)],
        ] {
            crate::structural_ops::delete_axis_intervals(&mut *host, cols, intervals);
            host.poll_net();
            guest.poll_net();
            assert_eq!(before, (state(&host), state(&guest)));
            intact(&host);
            intact(&guest);
        }
        let deleted = |a: &SheetApp| {
            let s = a.wb.sheet(0);
            s.arrays.is_empty()
                && s.value(if cols { 12 } else { 9 }, if cols { 9 } else { 12 })
                    == Value::Number(71.)
        };
        crate::structural_ops::delete_axis_intervals(&mut *host, cols, vec![(4, 6)]);
        until(&mut host, &mut guest, |h, g| deleted(h) && deleted(g));
        assert_eq!(host.undo.depth().0, before.0.0.0 + 1);
        assert!(host.apply_undo(false), "{}", host.status);
        until(&mut host, &mut guest, |_, g| {
            !g.wb.sheet(0).arrays.is_empty()
        });
        intact(&host);
        intact(&guest);
        assert!(host.apply_undo(true), "{}", host.status);
        until(&mut host, &mut guest, |h, g| deleted(h) && deleted(g));
    }
}
