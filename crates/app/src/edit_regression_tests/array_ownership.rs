use crate::test_env::FixtureSheets as _;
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
    let s = a.wb.fixture_sheet_mut(0);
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
            let s = a.wb.fixture_sheet_mut(0);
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
        a.wb.fixture_sheet_mut(0).set(2, 2, formula("=SEQUENCE(4,1,31)"));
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
    let sh = w.fixture_sheet_mut(0);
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
            a.wb.fixture_sheet_mut(0).set(height, 0, number(913.));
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
        let sh = a.wb.fixture_sheet_mut(0);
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
            let s = w.fixture_sheet_mut(0);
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

#[cfg(test)]
fn arithmetic_text_sample(w: &mut Workbook) {
    let style = w.styles.intern(sheetcore::style::CellStyle {
        format: "#,##0.00".into(),
        ..Default::default()
    });
    let s = w.fixture_sheet_mut(0);
    s.set(0, 1, text("备注"));
    s.set_style(0, 1, style);
    spill_precision_sample(w);
}

#[cfg(test)]
fn paste_text_over_tail(a: &mut SheetApp, include_format: bool, multi: bool) {
    let ctx = egui::Context::default();
    crate::clear_test_clipboard();
    a.sel = (0, 1);
    a.sel_end = a.sel;
    a.clip_copy(false, &ctx);
    assert!(a.clipboard.clip.is_some(), "{}", a.status);
    a.sel = (1, 2);
    a.sel_end = a.sel;
    if multi {
        a.doc.view.extra_sel = vec![(3, 6, 3, 6)]; // also format the empty G4
        a.doc.view.bump_extra_sel_rev();
    }
    a.dialogs.cell_sheet.ps_kind = if include_format { 6 } else { 1 };
    a.dialogs.cell_sheet.ps_op = 1; // Add: the operand is text, so there is no content edit.
    let stamp = a.clipboard.clip_stamp.clone();
    a.paste_special_apply_text(&ctx, stamp);
}

#[test]
fn arithmetic_text_paste_recalculates_a_display_precision_tail_only_when_format_changes() {
    let env = TestEnv::new("math-format-tail");
    env.sc("SC_AUTO_SHARE", "0");
    for (include_format, multi) in [(false, false), (true, false), (true, true)] {
        let mut a = ready();
        arithmetic_text_sample(&mut a.wb);
        a.wb.dirty = false;
        let before = (a.undo.depth(), a.doc_gen);
        check_spill_precision(&a.wb, false);
        paste_text_over_tail(&mut a, include_format, multi);
        if !include_format {
            finish_spill_recalc(&mut a);
            assert_eq!((a.undo.depth(), a.doc_gen), before);
            assert!(!a.wb.dirty, "{}", a.status);
            check_spill_precision(&a.wb, false);
            continue;
        }
        for (step, styled) in [true, false, true].into_iter().enumerate() {
            if step != 0 {
                assert!(a.apply_undo(styled), "{}", a.status);
            }
            // Only poll work already scheduled by the edit. Never inject F9 or force
            // calculation before inspecting the live result and its dependent.
            finish_spill_recalc(&mut a);
            assert_eq!(
                a.undo.depth().0,
                before.0.0 + usize::from(styled),
                "multi={multi}, step={step}: {}",
                a.status
            );
            let sh = a.wb.sheet(0);
            assert_eq!(
                a.wb.styles.get(sh.style_of(1, 2)).format == "#,##0.00",
                styled
            );
            assert_eq!(
                a.wb.styles.get(sh.style_of(3, 6)).format == "#,##0.00",
                multi && styled
            );
            assert!(sh.authored_input(3, 6).is_none());
            assert_eq!(sh.value(0, 1), Value::Text("备注".into()));
            check_spill_precision(&a.wb, styled);
        }
        let path = env.path(&format!("math-style-{multi}.xlsx"));
        xlsx::save_atomic(&path, &a.wb).unwrap();
        let mut w = xlsx::load(&path).unwrap();
        check_spill_precision(&w, true);
        recalc_all_force(&mut w);
        check_spill_precision(&w, true);
    }
}

#[test]
fn a_format_only_arithmetic_paste_recalculates_the_tail_on_both_peers() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    let env = TestEnv::new("math-format-room");
    env.sc("SC_AUTO_SHARE", "0");
    let (mut h, mut g) = sort_apps_with_baseline(&env, arithmetic_text_sample);
    for a in [&mut h, &mut g] {
        finish_spill_recalc(a);
        check_spill_precision(&a.wb, false);
    }
    let host_depth = h.undo.depth().0;
    paste_text_over_tail(&mut h, true, false);
    for (step, styled) in [true, false, true].into_iter().enumerate() {
        if step != 0 {
            assert!(h.apply_undo(styled), "{}", h.status);
        }
        // Check the sender before polling remote events. An incoming echo must
        // not be allowed to repair an unscheduled local computation.
        finish_spill_recalc(&mut h);
        assert_eq!(
            h.undo.depth().0,
            host_depth + usize::from(styled),
            "{}",
            h.status
        );
        check_spill_precision(&h.wb, styled);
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

#[cfg(test)]
fn add_clip_to_destinations(
    a: &mut SheetApp,
    last: u32,
    to: (u32, u32),
    kind: u8,
    other: Option<(u32, u32)>,
) {
    let ctx = egui::Context::default();
    crate::clear_test_clipboard();
    a.sel = (0, 1);
    a.sel_end = (last, 1);
    a.clip_copy(false, &ctx);
    assert!(a.clipboard.clip.is_some(), "{}", a.status);
    // A fresh pointer selection replaces the range retained after CSE entry.
    a.interaction.nav_rect = None;
    a.sel = to;
    a.sel_end = to;
    assert_eq!(a.sel_rect(), (to.0, to.1, to.0, to.1));
    if let Some((r, c)) = other {
        a.doc.view.extra_sel = vec![(r, c, r, c)];
        a.doc.view.bump_extra_sel_rev();
    }
    a.dialogs.cell_sheet.ps_kind = kind;
    a.dialogs.cell_sheet.ps_op = 1;
    let stamp = a.clipboard.clip_stamp.clone();
    a.paste_special_apply_text(&ctx, stamp);
}

#[cfg(test)]
fn formatted_memo_sample(w: &mut Workbook) {
    let fmt = w.styles.intern(sheetcore::style::CellStyle {
        format: "#,##0.00".into(),
        ..Default::default()
    });
    let s = w.fixture_sheet_mut(0);
    s.set(0, 1, text("备注"));
    s.set_style(0, 1, fmt);
}

// Force the COW history path via a copied validation rule. No content seed.
// A direct Action-only fix does not reach this commit.
#[test]
fn arithmetic_format_with_dv_recalculates_spill_and_preserves_manual_results() {
    use sheetcore::dv::{DataValidation, DvKind, find};
    let env = TestEnv::new("arith-dv-precision");
    env.sc("SC_AUTO_SHARE", "0");
    for manual in [false, true] {
        let mut a = ready();
        formatted_memo_sample(&mut a.wb);
        a.wb.fixture_sheet_mut(0).dv.push(DataValidation {
            ranges: vec![(0, 1, 0, 1)],
            kind: DvKind::List,
            f1: r#""备注,合计""#.into(),
            ..Default::default()
        });
        spill_precision_sample(&mut a.wb);
        if manual {
            a.ribbon_action("CalcManual", &egui::Context::default());
        }
        check_spill_precision(&a.wb, false);
        let depth = a.undo.depth().0;
        add_clip_to_destinations(&mut a, 0, (1, 2), 0, None);
        for (i, pasted) in [true, false, true].into_iter().enumerate() {
            if i != 0 {
                assert!(a.apply_undo(pasted), "{}", a.status);
            }
            if !manual {
                finish_spill_recalc(&mut a);
            }
            assert_eq!(a.undo.depth().0, depth + usize::from(pasted));
            let sh = a.wb.sheet(0);
            assert_eq!(
                find(&sh.dv, 1, 2).is_some(),
                pasted,
                "the test must use the DV path"
            );
            assert!(find(&sh.dv, 0, 1).is_some());
            assert_eq!(
                a.wb.styles.get(sh.style_of(1, 2)).format == "#,##0.00",
                pasted
            );
            assert!(sh.input_state(1, 2).is_spill_tail());
            if manual {
                assert!(a.wb.calc_manual && a.doc.calc.manual_calc);
                if pasted {
                    assert!(a.wb.calc_pending);
                }
                let Value::Number(x) = sh.value(0, 3) else {
                    panic!()
                };
                assert!(
                    (x - 200. / 3.).abs() < 1e-10,
                    "editing must not calculate D1 in manual mode"
                );
            } else {
                check_spill_precision(&a.wb, pasted);
            }
        }
        let mut after_f9 = a.wb.clone();
        recalc_all_force(&mut after_f9);
        check_spill_precision(&after_f9, true);
    }
}

// Full recalculation normalizes genuine literals. Undo must compare with the
// post-normalization input and restore the pre-edit literal, including style.
#[test]
fn arithmetic_displayed_precision_stores_the_normalized_literal_in_history() {
    let env = TestEnv::new("arith-literal-precision");
    env.sc("SC_AUTO_SHARE", "0");
    for (manual, other) in [
        (false, None),
        (true, None),
        (false, Some((4, 6))),
        (true, Some((4, 6))),
    ] {
        let mut a = ready();
        formatted_memo_sample(&mut a.wb);
        a.wb.precision_as_displayed = true;
        a.wb.fixture_sheet_mut(0).set(1, 2, number(1.236));
        a.wb.fixture_sheet_mut(0).set(0, 3, formula("=C2*100"));
        recalc_all_force(&mut a.wb);
        if manual {
            a.ribbon_action("CalcManual", &egui::Context::default());
        }
        let depth = a.undo.depth().0;
        add_clip_to_destinations(&mut a, 0, (1, 2), 6, other);
        for (i, pasted) in [true, false, true].into_iter().enumerate() {
            if i != 0 {
                assert!(a.apply_undo(pasted), "{manual}/{i}: {}", a.status);
            }
            if !manual {
                finish_spill_recalc(&mut a);
            }
            assert_eq!(a.undo.depth().0, depth + usize::from(pasted));
            let sh = a.wb.sheet(0);
            assert_eq!(
                a.wb.styles.get(sh.style_of(1, 2)).format == "#,##0.00",
                pasted
            );
            assert_eq!(
                sh.value(1, 2),
                Value::Number(if pasted { 1.24 } else { 1.236 })
            );
            let Value::Number(d) = sh.value(0, 3) else {
                panic!()
            };
            let expected = if pasted && !manual { 124. } else { 123.6 };
            assert!((d - expected).abs() < 1e-10, "{manual}/{i}: D1={d}");
        }
    }
}

// One text operand, two targets. A3 is only a tail of A2:A4. It may have
// its number format changed but not its content. The numeric control must refuse.
#[test]
fn multi_arithmetic_validates_content_only_for_actual_operands() {
    let env = TestEnv::new("arith-cse-multi");
    env.sc("SC_AUTO_SHARE", "0");
    for numeric in [true, false] {
        let mut a = fixed();
        formatted_memo_sample(&mut a.wb);
        if numeric {
            a.wb.fixture_sheet_mut(0).set(0, 1, number(1.));
        }
        let depth = a.undo.depth().0;
        add_clip_to_destinations(&mut a, 0, (2, 0), 6, Some((3, 6)));
        finish_spill_recalc(&mut a);
        assert_eq!(
            a.undo.depth().0,
            depth + usize::from(!numeric),
            "{}",
            a.status
        );
        let sh = a.wb.sheet(0);
        assert_eq!(three(&a.wb, 0), [2., 4., 6.].map(Value::Number));
        assert!(sh.input_state(2, 0).is_spill_tail());
        assert_eq!(sh.arrays, [(CellRef::new(1, 0), (1, 0, 3, 0))]);
        assert!(sh.authored_input(3, 6).is_none());
        for (r, c) in [(2, 0), (3, 6)] {
            assert_eq!(
                a.wb.styles.get(sh.style_of(r, c)).format == "#,##0.00",
                !numeric
            );
        }
        if !numeric {
            assert!(a.apply_undo(false), "{}", a.status);
            assert_eq!(a.wb.sheet(0).style_of(2, 0), 0);
            assert_eq!(a.wb.sheet(0).style_of(3, 6), 0);
        }
    }
}

// Applying an unchanged effective format cannot silently pin a row-inherited
// style on an untouched blank cell. No visual or historical delta exists.
#[test]
fn arithmetic_skipped_blank_with_same_format_keeps_row_inheritance() {
    let env = TestEnv::new("arith-inherited-blank");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = ready();
    formatted_memo_sample(&mut a.wb);
    let fmt = a.wb.sheet(0).style_of(0, 1);
    a.wb.fixture_sheet_mut(0).set_row_style(1, fmt);
    assert_eq!(a.wb.sheet(0).explicit_style_of(1, 2), None);
    let state = (a.doc_gen, a.undo.depth(), a.wb.dirty);
    add_clip_to_destinations(&mut a, 0, (1, 2), 6, None);
    assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), state);
    assert_eq!(a.wb.sheet(0).explicit_style_of(1, 2), None);
    assert!(a.wb.sheet(0).authored_input(1, 2).is_none());
}

// The second numeric cell commits a real edit. C1 was neither written nor
// reformatted. Check the local overlay even before waiting for an incoming echo.
#[test]
fn arithmetic_mixed_batch_never_stamps_the_skipped_blank_in_a_room() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    let env = TestEnv::new("arith-no-owner");
    env.sc("SC_AUTO_SHARE", "0");
    let (mut h, mut g) = sort_apps_with_baseline(&env, |w| {
        let sh = w.fixture_sheet_mut(0);
        sh.set(0, 1, text("备注"));
        sh.set(1, 1, number(2.));
        sh.set(1, 2, number(10.));
    });
    let untouched = |a: &SheetApp| {
        assert!(a.wb.sheet(0).authored_input(0, 2).is_none());
        assert_eq!(a.wb.sheet(0).explicit_style_of(0, 2), None);
        assert!(
            a.doc
                .collab
                .peer
                .as_ref()
                .unwrap()
                .cells
                .get_overlay(&(0, 0, 2))
                .is_none()
        );
    };
    untouched(&h);
    add_clip_to_destinations(&mut h, 1, (0, 2), 6, None);
    assert_eq!(
        h.wb.sheet(0).value(1, 2),
        Value::Number(12.),
        "{}",
        h.status
    );
    untouched(&h);
    until(&mut h, &mut g, |_, g| {
        g.wb.sheet(0).value(1, 2) == Value::Number(12.)
    });
    untouched(&g);
}

// A changed anchor can clear its former spill tail immediately. The text
// result was not an eligible numeric operand when the target was checked.
#[test]
fn arithmetic_never_reclassifies_a_skipped_tail_after_rewriting_the_anchor() {
    let env = TestEnv::new("arith-tail-input");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = ready();
    let s = a.wb.fixture_sheet_mut(0);
    s.set(0, 1, number(1.));
    s.set(1, 1, number(8.));
    s.set_with_dynamic_declaration(0, 2, formula(r#"=VSTACK(2,"memo")"#), true);
    recalc_all_force(&mut a.wb);
    assert_eq!(a.wb.sheet(0).value(1, 2), Value::text("memo"));
    assert!(a.wb.sheet(0).input_state(1, 2).is_spill_tail());
    add_clip_to_destinations(&mut a, 1, (0, 2), 1, None);
    finish_spill_recalc(&mut a);
    // A conservative refusal is also safe only if the entire edit is rejected.
    assert!(
        a.wb.sheet(0).authored_input(1, 2).is_none(),
        "an unchecked 8 was installed"
    );
    if a.undo.depth().0 == 0 {
        assert_eq!(a.wb.sheet(0).value(1, 2), Value::text("memo"));
        assert_eq!(a.wb.sheet(0).formula_of(0, 2), Some(r#"=VSTACK(2,"memo")"#));
    } else {
        assert_eq!(a.undo.depth(), (1, 0));
        assert!(a.apply_undo(false), "{}", a.status);
        finish_spill_recalc(&mut a);
        assert_eq!(a.wb.sheet(0).value(1, 2), Value::text("memo"));
        assert!(a.wb.sheet(0).input_state(1, 2).is_spill_tail());
    }
}

#[test]
fn arithmetic_preserves_the_dynamic_declaration_of_the_destination_formula() {
    let env = TestEnv::new("arith-keep-declaration");
    env.sc("SC_AUTO_SHARE", "0");
    for other in [None, Some((5, 5))] {
        let mut a = ready();
        let s = a.wb.fixture_sheet_mut(0);
        s.set(0, 1, number(2.));
        s.set_with_dynamic_declaration(0, 2, formula("=3"), true);
        recalc_all_force(&mut a.wb);
        add_clip_to_destinations(&mut a, 0, (0, 2), 1, other);
        for (i, changed) in [true, false, true].into_iter().enumerate() {
            if i > 0 {
                assert!(a.apply_undo(changed), "{}", a.status);
            }
            finish_spill_recalc(&mut a);
            let s = a.wb.sheet(0);
            assert_eq!(s.value(0, 2), Value::Number(if changed { 5. } else { 3. }));
            assert!(s.is_declared_dynamic_formula(0, 2), "{other:?} step {i}");
        }
    }
}

#[test]
fn numeric_arithmetic_uses_original_spill_operands_and_rejects_fixed_array_holes() {
    let env = TestEnv::new("arithmetic-spill-screen");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = ready();
    let s = a.wb.fixture_sheet_mut(0);
    s.set(0, 1, number(1.));
    s.set(1, 1, number(8.));
    s.set(0, 2, formula("=SEQUENCE(2)"));
    recalc_all_force(&mut a.wb);
    assert_eq!(a.wb.sheet(0).value(1, 2), Value::Number(2.));
    add_clip_to_destinations(&mut a, 1, (0, 2), 1, None);
    for (i, pasted) in [true, false, true].into_iter().enumerate() {
        if i != 0 {
            assert!(a.apply_undo(pasted), "{}", a.status);
        }
        finish_spill_recalc(&mut a);
        let sh = a.wb.sheet(0);
        assert_eq!(
            sh.value(1, 2),
            Value::Number(if pasted { 10. } else { 2. }),
            "step {i}"
        );
        assert_eq!(sh.authored_input(1, 2).is_some(), pasted);
    }
    for numeric in [false, true] {
        let mut a = fixed();
        let s = a.wb.fixture_sheet_mut(0);
        s.set(0, 1, number(1.));
        s.set(1, 1, if numeric { number(0.) } else { text("memo") });
        s.set(2, 1, number(3.));
        let depth = a.undo.depth().0;
        add_clip_to_destinations(&mut a, 2, (1, 0), 1, None);
        assert_eq!(
            a.undo.depth().0,
            depth + usize::from(numeric),
            "{}",
            a.status
        );
        if numeric {
            assert!(a.wb.sheet(0).arrays.is_empty());
            finish_spill_recalc(&mut a);
            assert_eq!(three(&a.wb, 0), [3., 4., 9.].map(Value::Number));
            assert!(
                a.apply_undo(false),
                "failed to undo fixed-array paste: {} {:?}",
                a.status,
                three(&a.wb, 0)
            );
            finish_spill_recalc(&mut a);
        }
        assert_eq!(three(&a.wb, 0), [2., 4., 6.].map(Value::Number));
        assert_eq!(a.wb.sheet(0).arrays, [(CellRef::new(1, 0), (1, 0, 3, 0))]);
        if numeric {
            assert!(a.apply_undo(true), "{}", a.status);
            finish_spill_recalc(&mut a);
            assert_eq!(three(&a.wb, 0), [3., 4., 9.].map(Value::Number));
            let path = env.path("arithmetic-array.xlsx");
            sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
            env.retain_xlsx("604-arithmetic", &path);
            let mut copy = sheetcore::xlsx::load(&path).unwrap();
            recalc_all_force(&mut copy);
            assert_eq!(three(&copy, 0), [3., 4., 9.].map(Value::Number));
            assert!(copy.sheet(0).arrays.is_empty());
        }
    }
}

#[test]
fn arithmetic_format_only_honors_format_permission_without_unlocking_content() {
    use sheetcore::protection::SheetProtection;
    let env = TestEnv::new("arithmetic-format-permission");
    env.sc("SC_AUTO_SHARE", "0");
    for other in [None, Some((4, 6))] {
        for (allowed, numeric) in [(true, false), (false, false), (true, true)] {
            let mut a = ready();
            formatted_memo_sample(&mut a.wb);
            let s = a.wb.fixture_sheet_mut(0);
            if numeric {
                s.set(0, 1, number(3.));
            }
            s.set(1, 2, number(12.));
            let mut guard = SheetProtection {
                sheet: true,
                ..Default::default()
            };
            guard.perms.format_cells = allowed;
            s.protection = Some(guard);
            let ok = allowed && !numeric;
            let depth = a.undo.depth();
            add_clip_to_destinations(&mut a, 0, (1, 2), 6, other);
            assert_eq!(
                a.undo.depth().0,
                depth.0 + usize::from(ok),
                "{other:?}/{allowed}/{numeric}: {}",
                a.status
            );
            let sh = a.wb.sheet(0);
            assert_eq!(sh.value(1, 2), Value::Number(12.));
            assert!(sh.authored_input(4, 6).is_none());
            let st = a.wb.styles.get(sh.style_of(1, 2));
            assert!(st.locked);
            assert_eq!(st.format == "#,##0.00", ok);
            if other.is_some() {
                let st = a.wb.styles.get(sh.style_of(4, 6));
                assert!(st.locked);
                assert_eq!(st.format == "#,##0.00", ok);
            }
        }
    }
}

#[cfg(test)]
fn fractional_operand_sample(w: &mut Workbook) {
    w.precision_as_displayed = true;
    let sid = w.styles.intern(sheetcore::style::CellStyle {
        format: "0.00".into(),
        ..Default::default()
    });
    let s = w.fixture_sheet_mut(0);
    s.set(0, 1, number(0.006));
    s.set(1, 2, number(1.23));
    s.set_style(1, 2, sid);
    s.set(0, 3, formula("=C2*100"));
    recalc_all_force(w);
}

#[test]
fn arithmetic_input_on_an_existing_fractional_format_preserves_manual_history() {
    let env = TestEnv::new("arith-edit-round");
    env.sc("SC_AUTO_SHARE", "0");
    for other in [None, Some((4, 6))] {
        for manual in [false, true] {
            let mut a = ready();
            fractional_operand_sample(&mut a.wb);
            a.recalc_all_and_deps_adaptive();
            if manual {
                a.ribbon_action("CalcManual", &egui::Context::default());
            }
            let depth = a.undo.depth().0;
            add_clip_to_destinations(&mut a, 0, (1, 2), 1, other);
            for (i, changed) in [true, false, true].into_iter().enumerate() {
                if i != 0 {
                    assert!(
                        a.apply_undo(changed),
                        "{manual}/{other:?} {i}: {}",
                        a.status
                    );
                }
                if !manual {
                    finish_spill_recalc(&mut a);
                }
                assert_eq!(a.undo.depth().0, depth + usize::from(changed));
                let s = a.wb.sheet(0);
                assert_eq!(
                    s.value(1, 2),
                    Value::Number(if changed { 1.24 } else { 1.23 }),
                    "{manual}/{other:?}/{i}"
                );
                assert_eq!(s.value(0, 1), Value::Number(0.006));
                let Value::Number(dep) = s.value(0, 3) else {
                    panic!("dependent")
                };
                let expected = if changed && !manual { 124. } else { 123. };
                assert!(
                    (dep - expected).abs() < 1e-10,
                    "{manual}/{other:?}/{i}: {dep}"
                );
                if other.is_some() {
                    assert_eq!(
                        s.value(4, 6),
                        if changed {
                            Value::Number(0.006)
                        } else {
                            Value::Empty
                        }
                    );
                }
            }
        }
    }
}

#[test]
fn arithmetic_format_and_list_paste_undo_matches_both_peer_values() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use sheetcore::dv::{DataValidation, DvKind};
    let env = TestEnv::new("arith-meta-room");
    env.sc("SC_AUTO_SHARE", "0");
    let (mut h, mut g) = sort_apps_with_baseline(&env, |w| {
        w.precision_as_displayed = true;
        formatted_memo_sample(w);
        let s = w.fixture_sheet_mut(0);
        s.set(1, 2, number(1.236));
        s.set(0, 3, formula("=C2*100"));
        s.dv.push(DataValidation {
            ranges: vec![(0, 1, 0, 1)],
            kind: DvKind::List,
            f1: r#""备注,合计""#.into(),
            ..Default::default()
        });
        s.dv_dirty = true;
        recalc_all_force(w);
    });
    let depth = h.undo.depth().0;
    add_clip_to_destinations(&mut h, 0, (1, 2), 0, None);
    for (i, pasted) in [true, false, true].into_iter().enumerate() {
        if i != 0 {
            assert!(h.apply_undo(pasted), "{}", h.status);
        }
        until(&mut h, &mut g, |_, peer| {
            let s = peer.wb.sheet(0);
            (peer.wb.styles.get(s.style_of(1, 2)).format == "#,##0.00") == pasted
        });
        for a in [&mut h, &mut g] {
            finish_spill_recalc(a);
            let s = a.wb.sheet(0);
            assert_eq!(sheetcore::dv::find(&s.dv, 1, 2).is_some(), pasted);
            assert_eq!(
                s.value(1, 2),
                Value::Number(if pasted { 1.24 } else { 1.236 })
            );
        }
        assert_eq!(h.undo.depth().0, depth + usize::from(pasted));
    }
}

#[test]
fn arithmetic_replaces_both_what_if_table_results_and_restores_their_registration() {
    use sheetcore::tx::{TxIntent, WorkbookTx};
    let env = TestEnv::new("what-if-table-arithmetic");
    env.sc("SC_AUTO_SHARE", "0");
    for complete in [true, false] {
        let mut a = ready();
        let s = a.wb.fixture_sheet_mut(0);
        s.set(0, 0, number(5.)); // A1 is the scenario input, never the paste target.
        s.set(0, 1, number(1.));
        s.set(1, 1, if complete { number(2.) } else { text("skip") });
        s.set(0, 4, formula("=A1+100")); // E1 is the master formula.
        s.set(1, 3, number(10.));
        s.set(2, 3, number(20.));
        recalc_all_force(&mut a.wb);
        let out_rect = (1, 4, 2, 4);
        let table = "=TABLE(,A1)";
        let cells = sheetcore::formula::compute_data_table_snapshot(&a.wb, 0, out_rect, table);
        assert_eq!(cells.len(), 2);
        WorkbookTx::execute(
            &mut a.wb,
            TxIntent::DataTable {
                sheet: 0,
                out_rect,
                cells,
            },
            (0, 1, 4),
        )
        .expect("register real one-variable TABLE outputs");
        recalc_all_force(&mut a.wb);
        let check = |w: &Workbook, pasted: bool| {
            let sh = w.sheet(0);
            assert_eq!(sh.value(0, 0), Value::Number(5.));
            assert_eq!(sh.value(0, 4), Value::Number(105.));
            let want = if pasted { [111., 122.] } else { [110., 120.] };
            assert_eq!([1, 2].map(|r| sh.value(r, 4)), want.map(Value::Number));
            for r in [1, 2] {
                assert_eq!(sh.formula_of(r, 4), (!pasted).then_some(table));
            }
            if pasted {
                assert!(sh.arrays.is_empty());
            } else {
                assert_eq!(sh.arrays, [(CellRef::new(1, 4), out_rect)]);
            }
        };
        check(&a.wb, false);
        let depth = a.undo.depth();
        add_clip_to_destinations(&mut a, 1, (1, 4), 1, None);
        finish_spill_recalc(&mut a);
        if !complete {
            assert_eq!(a.undo.depth(), depth, "{}", a.status);
            check(&a.wb, false);
            continue;
        }
        assert_eq!(a.undo.depth().0, depth.0 + 1, "{}", a.status);
        check(&a.wb, true);
        for redo in [false, true] {
            assert!(a.apply_undo(redo), "redo={redo}: {}", a.status);
            finish_spill_recalc(&mut a);
            check(&a.wb, redo);
        }
        let path = env.path("after-table-arithmetic.xlsx");
        xlsx::save_atomic(&path, &a.wb).unwrap();
        env.retain_xlsx("604-table", &path);
        let mut disk = xlsx::load(&path).unwrap();
        check(&disk, true);
        recalc_all_force(&mut disk);
        check(&disk, true);
    }
}

#[test]
fn multi_arithmetic_retires_a_whole_fixed_array_with_its_other_targets() {
    let env = TestEnv::new("arithmetic-cse-both");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = fixed();
    let ctx = egui::Context::default();
    a.wb.fixture_sheet_mut(0).set(0, 1, number(1.));
    crate::clear_test_clipboard();
    a.interaction.nav_rect = None;
    a.sel = (0, 1);
    a.sel_end = a.sel;
    a.clip_copy(false, &ctx);
    assert!(a.clipboard.clip.is_some());
    a.sel = (1, 0);
    a.sel_end = (3, 0);
    a.doc.view.extra_sel = vec![(5, 6, 7, 6)];
    a.doc.view.bump_extra_sel_rev();
    a.dialogs.cell_sheet.ps_kind = 1;
    a.dialogs.cell_sheet.ps_op = 1;
    let stamp = a.clipboard.clip_stamp.clone();
    let depth = a.undo.depth().0;
    a.paste_special_apply_text(&ctx, stamp);
    for (i, paste) in [true, false, true].into_iter().enumerate() {
        if i != 0 {
            assert!(a.apply_undo(paste), "{i} {}", a.status);
        }
        finish_spill_recalc(&mut a);
        assert_eq!(a.undo.depth().0, depth + usize::from(paste), "{}", a.status);
        let sh = a.wb.sheet(0);
        let vals = if paste { [3., 5., 7.] } else { [2., 4., 6.] };
        assert_eq!(three(&a.wb, 0), vals.map(Value::Number), "{i}");
        if paste {
            assert!(sh.arrays.is_empty());
            assert!(sh.formula_of(1, 0).is_none());
        } else {
            assert_eq!(sh.arrays, [(CellRef::new(1, 0), (1, 0, 3, 0))]);
            assert!(sh.formula_of(1, 0).is_some());
        }
        for r in 5..=7 {
            assert_eq!(
                sh.value(r, 6),
                if paste {
                    Value::Number(1.)
                } else {
                    Value::Empty
                }
            );
        }
    }
    let path = env.path("after-multi-arithmetic.xlsx");
    xlsx::save_atomic(&path, &a.wb).unwrap();
    env.retain_xlsx("604-multi", &path);
    let mut copy = xlsx::load(&path).unwrap();
    recalc_all_force(&mut copy);
    assert_eq!(three(&copy, 0), [3., 5., 7.].map(Value::Number));
    assert!(copy.sheet(0).arrays.is_empty());
}

#[test]
fn manual_array_undo_keeps_the_other_owner_and_the_saved_cache_before_f9() {
    let env = TestEnv::new("array-history-361");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for manual in [true, false] {
        let mut a = fixed();
        a.sel = (1, 2);
        a.sel_end = (3, 2);
        a.begin_edit_at(Some("=$D$2:$D$4*10".into()), EditSpot::Grid);
        a.editor.cse_pending = true;
        assert!(a.commit_edit(None));
        a.wb.fixture_sheet_mut(0).set(1, 6, number(5.));
        a.wb.fixture_sheet_mut(0).set(1, 7, formula("=G2*2"));
        recalc_all_force(&mut a.wb);
        if manual {
            a.ribbon_action("CalcManual", &ctx);
            assert!(a.doc.calc.manual_calc && a.wb.calc_manual);
            a.sel = (1, 6);
            a.sel_end = a.sel;
            a.begin_edit_at(Some("9".into()), EditSpot::Grid);
            assert!(a.commit_edit(None));
            // This unrelated stale formula would expose a full recalc used to hide a lost cache.
            assert_eq!(a.wb.sheet(0).value(1, 7), Value::Number(10.));
        }
        let depth = a.undo.depth().0;
        let check = |w: &Workbook, covered: bool, live: bool, forced: bool| {
            let s = w.sheet(0);
            assert_eq!(w.calc_manual, manual);
            assert_eq!(
                s.value(1, 7),
                Value::Number(if manual && forced { 18. } else { 10. })
            );
            assert_eq!(three(w, 2), [10., 20., 30.].map(Value::Number));
            assert!(s.arrays.contains(&(CellRef::new(1, 2), (1, 2, 3, 2))));
            assert_eq!(
                s.arrays.contains(&(CellRef::new(1, 0), (1, 0, 3, 0))),
                !covered
            );
            assert_eq!(s.arrays.len(), if covered { 1 } else { 2 });
            assert_eq!(
                three(w, 0),
                (if covered { [97.; 3] } else { [2., 4., 6.] }).map(Value::Number)
            );
            for r in 2..=3 {
                if live || forced {
                    assert!(s.input_state(r, 2).is_spill_tail());
                    assert_eq!(s.input_state(r, 0).is_spill_tail(), !covered);
                }
                if covered {
                    assert!(s.input_state(r, 0).is_literal());
                }
            }
        };
        check(&a.wb, false, true, false);
        a.sel = (1, 0);
        a.sel_end = (3, 0);
        a.begin_edit_at(Some("97".into()), EditSpot::Grid);
        assert!(a.commit_edit_fill_selection());
        for (i, covered) in [true, false, true].into_iter().enumerate() {
            if i > 0 {
                assert!(a.apply_undo(covered), "{}", a.status);
            }
            if !manual {
                finish_spill_recalc(&mut a);
            }
            check(&a.wb, covered, true, false);
            assert_eq!(
                a.undo.depth(),
                (depth + usize::from(covered), usize::from(!covered))
            );
            let p = env.path(&format!("cse-{manual}-{i}.xlsx"));
            xlsx::save_atomic(&p, &a.wb).unwrap();
            env.retain_xlsx(&format!("fixed361-{manual}-{i}"), &p);
            let mut file = xlsx::load(&p).unwrap();
            check(&file, covered, false, false);
            recalc_all_force(&mut file);
            check(&file, covered, false, true);
        }
    }
}

#[test]
fn dynamic_array_redo_writes_every_selected_cell_in_both_orders() {
    let env = TestEnv::new("array-history-616");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for op in ["ctrl", "reverse", "visible", "manual"] {
        let mut a = ready();
        a.sel = (1, 0);
        a.sel_end = a.sel;
        a.begin_edit_at(Some("=SEQUENCE(3)".into()), EditSpot::Grid);
        assert!(a.commit_edit(None));
        recalc_all_force(&mut a.wb);
        if op == "manual" {
            a.ribbon_action("CalcManual", &ctx);
        }
        let depth = a.undo.depth().0;
        a.sel = (if op == "reverse" { 3 } else { 1 }, 0);
        a.sel_end = (if op == "reverse" { 1 } else { 3 }, 0);
        let expected = if op == "visible" {
            a.paste_values_visible_ext(Some("47\n48\n49".into()), None);
            [47., 48., 49.]
        } else {
            a.begin_edit_at(Some("97".into()), EditSpot::Grid);
            assert!(a.commit_edit_fill_selection());
            [97.; 3]
        }
        .map(Value::Number);
        for (i, covered) in [true, false, true].into_iter().enumerate() {
            if i > 0 {
                assert!(a.apply_undo(covered), "{op}: {}", a.status);
            }
            if op != "manual" {
                finish_spill_recalc(&mut a);
            }
            assert_eq!(
                a.undo.depth(),
                (depth + usize::from(covered), usize::from(!covered))
            );
            if !covered {
                assert_eq!(three(&a.wb, 0), [1., 2., 3.].map(Value::Number));
                assert!(a.wb.sheet(0).input_state(2, 0).is_spill_tail());
                continue;
            }
            assert_eq!(three(&a.wb, 0), expected, "{op}/{i}: {}", a.status);
            for r in 1..=3 {
                assert!(a.wb.sheet(0).input_state(r, 0).is_literal());
            }
        }
        let p = env.path(&format!("redo-{op}.xlsx"));
        xlsx::save_atomic(&p, &a.wb).unwrap();
        env.retain_xlsx(&format!("dynamic616-{op}"), &p);
        let mut file = xlsx::load(&p).unwrap();
        assert_eq!(three(&file, 0), expected);
        recalc_all_force(&mut file);
        assert_eq!(three(&file, 0), expected);
    }
}

#[test]
fn array_clipboard_distinguishes_intact_owners_from_results_and_values_only() {
    let env = TestEnv::new("array-copy-576");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for (legacy, op) in [
        (true, "copy"),
        (true, "special"),
        (true, "values"),
        (false, "copy"),
        (false, "cut"),
        (false, "special"),
        (false, "sparse"),
        (false, "head"),
        (false, "tail"),
        (false, "values"),
    ] {
        let mut a = if legacy { fixed() } else { ready() };
        if !legacy {
            a.sel = (1, 0);
            a.sel_end = a.sel;
            a.begin_edit_at(Some("=SEQUENCE(3)".into()), EditSpot::Grid);
            assert!(a.commit_edit(None));
            recalc_all_force(&mut a.wb);
        }
        let src = three(&a.wb, 0);
        let full = !matches!(op, "head" | "tail");
        // A pre-existing value in the destination must not survive if a derived
        // result should occupy that coordinate. Test the vacant case separately.
        if op == "copy" {
            a.wb.fixture_sheet_mut(0).set(2, 2, number(81.));
        }
        let old_dst = three(&a.wb, 2);
        let depth = a.undo.depth().0;
        a.sel = (if op == "tail" { 2 } else { 1 }, 0);
        a.sel_end = if full {
            (if op == "sparse" { 5001 } else { 3 }, 0)
        } else {
            a.sel
        };
        a.clip_copy(op == "cut", &ctx);
        a.sel = (1, 2);
        a.sel_end = a.sel;
        if op == "special" {
            a.dialogs.cell_sheet.ps_kind = 0;
            a.paste_special_apply_text(&ctx, a.clipboard.clip_stamp.clone());
        } else {
            a.clip_paste(op == "values", a.clipboard.clip_stamp.clone());
        }
        let check = |w: &Workbook, ownership| {
            let sh = w.sheet(0);
            assert_eq!(
                three(w, 0),
                if op == "cut" {
                    [Value::Empty, Value::Empty, Value::Empty]
                } else {
                    src.clone()
                }
            );
            if op == "tail" {
                assert_eq!(three(w, 2), [src[1].clone(), Value::Empty, Value::Empty]);
                assert!(sh.input_state(1, 2).is_literal());
            } else {
                assert_eq!(three(w, 2), src, "{legacy}/{op}");
                if op == "values" {
                    for r in 1..=3 {
                        assert!(sh.input_state(r, 2).is_literal());
                    }
                } else {
                    assert!(sh.formula_of(1, 2).is_some());
                    if legacy {
                        assert!(sh.arrays.contains(&(CellRef::new(1, 2), (1, 2, 3, 2))));
                    }
                    if ownership {
                        for r in 2..=3 {
                            assert!(sh.input_state(r, 2).is_spill_tail());
                            assert!(sh.authored_input(r, 2).is_none());
                        }
                    }
                }
            }
        };
        finish_spill_recalc(&mut a);
        assert_eq!(a.undo.depth().0, depth + 1, "{legacy}/{op}: {}", a.status);
        check(&a.wb, true);
        assert!(a.apply_undo(false), "{}", a.status);
        finish_spill_recalc(&mut a);
        assert_eq!(three(&a.wb, 0), src);
        assert_eq!(three(&a.wb, 2), old_dst);
        assert!(a.apply_undo(true), "{}", a.status);
        finish_spill_recalc(&mut a);
        check(&a.wb, true);
        let p = env.path(&format!("paste-{legacy}-{op}.xlsx"));
        xlsx::save_atomic(&p, &a.wb).unwrap();
        env.retain_xlsx(&format!("copy576-{legacy}-{op}"), &p);
        let mut file = xlsx::load(&p).unwrap();
        check(&file, false);
        recalc_all_force(&mut file);
        check(&file, true);
    }
}

#[test]
fn overlapping_fixed_array_cut_replays_cache_without_f9() {
    let env = TestEnv::new("manual-overlap-history");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for height in [4096_u32, 4097] {
        for values_only in [false, true] {
            let mut a = fixed();
            a.wb.fixture_sheet_mut(0).set(height, 0, number(913.));
            a.wb.fixture_sheet_mut(0).set(1, 6, number(5.));
            a.wb.fixture_sheet_mut(0).set(1, 7, formula("=G2*2"));
            recalc_all_force(&mut a.wb);
            a.ribbon_action("CalcManual", &ctx);
            assert!(a.doc.calc.manual_calc && a.wb.calc_manual);
            a.sel = (1, 6);
            a.sel_end = a.sel;
            a.begin_edit_at(Some("9".into()), EditSpot::Grid);
            assert!(a.commit_edit(None));
            assert_eq!(a.wb.sheet(0).value(1, 7), Value::Number(10.));
            a.sel = (1, 0);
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
            let check = |w: &Workbook, moved: bool, live: bool, forced: bool| {
                assert!(w.calc_manual);
                assert_eq!(
                    w.sheet(0).value(1, 7),
                    Value::Number(if forced { 18. } else { 10. })
                );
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
                    if live || forced {
                        assert_eq!(s.input_state(r, 0).is_spill_tail(), !literal && r != top);
                    }
                    if literal {
                        assert_eq!(s.authored_input(r, 0).as_deref(), Some(&number(result)));
                    } else if r != top && (live || forced) {
                        assert!(s.authored_input(r, 0).is_none());
                    }
                }
            };
            for (step, moved) in [true, false, true].into_iter().enumerate() {
                if step != 0 {
                    a.do_undo_now(moved);
                }
                assert!(a.doc.calc.manual_calc);
                assert_eq!(
                    a.undo.depth().0,
                    before + usize::from(moved),
                    "{height} rows, values_only={values_only}, step={step}: {}",
                    a.status
                );
                check(&a.wb, moved, true, false);
                let path = env.path(&format!("manual-move-{height}-{values_only}-{step}.xlsx"));
                xlsx::save_atomic(&path, &a.wb).unwrap();
                env.retain_xlsx(&format!("fixed576-{height}-{values_only}-{step}"), &path);
                let mut reopened = xlsx::load(&path).unwrap();
                check(&reopened, moved, false, false);
                recalc_all_force(&mut reopened);
                check(&reopened, moved, false, true);
            }
        }
    }
}

#[test]
fn manual_dynamic_cut_replays_source_ownership_without_a_fixed_array_declaration() {
    let env = TestEnv::new("manual-dynamic-cut");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for (height, declared) in [(3u32, false), (4096, true), (4097, false), (5001, true)] {
        let mut a = ready();
        a.wb.fixture_sheet_mut(0).set_with_dynamic_declaration(
            1,
            0,
            formula("=SEQUENCE(3)"),
            declared,
        );
        a.wb.fixture_sheet_mut(0).set(2, 2, number(81.));
        a.wb.fixture_sheet_mut(0).set(1, 6, number(5.));
        a.wb.fixture_sheet_mut(0).set(1, 7, formula("=G2*2"));
        recalc_all_force(&mut a.wb);
        a.ribbon_action("CalcManual", &ctx);
        a.sel = (1, 6);
        a.sel_end = a.sel;
        a.begin_edit_at(Some("9".into()), EditSpot::Grid);
        assert!(a.commit_edit(None));
        let check = |w: &Workbook, moved: bool, live: bool| {
            let sh = w.sheet(0);
            assert!(w.calc_manual);
            assert_eq!(sh.value(1, 7), Value::Number(10.));
            let owner = if moved { 2 } else { 0 };
            assert_eq!(three(w, owner), [1., 2., 3.].map(Value::Number));
            assert!(sh.formula_of(1, owner).is_some());
            assert!(sh.arrays.is_empty());
            if moved {
                assert_eq!(three(w, 0), [Value::Empty, Value::Empty, Value::Empty]);
            } else {
                assert_eq!(
                    three(w, 2),
                    [Value::Empty, Value::Number(81.), Value::Empty]
                );
            }
            if live {
                assert_eq!(sh.is_declared_dynamic_formula(1, owner), declared);
                for row in 2..=3 {
                    assert!(sh.input_state(row, owner).is_spill_tail());
                    assert!(sh.authored_input(row, owner).is_none());
                }
            }
        };
        check(&a.wb, false, true);
        a.sel = (1, 0);
        a.sel_end = (height, 0);
        a.clip_copy(true, &ctx);
        a.sel = (1, 2);
        a.sel_end = a.sel;
        let depth = a.undo.depth().0;
        a.clip_paste(false, a.clipboard.clip_stamp.clone());
        for (step, moved) in [true, false, true].into_iter().enumerate() {
            if step > 0 {
                a.do_undo_now(moved);
            }
            assert_eq!(
                a.undo.depth().0,
                depth + usize::from(moved),
                "h={height}, {step}: {}",
                a.status
            );
            check(&a.wb, moved, true);
            let p = env.path(&format!("dynamic-cut-{height}-{step}.xlsx"));
            xlsx::save_atomic(&p, &a.wb).unwrap();
            env.retain_xlsx(&format!("cut576-{height}-{step}"), &p);
            let mut file = xlsx::load(&p).unwrap();
            check(&file, moved, false);
            recalc_all_force(&mut file);
            assert_eq!(file.sheet(0).value(1, 7), Value::Number(18.));
            assert_eq!(
                three(&file, if moved { 2 } else { 0 }),
                [1., 2., 3.].map(Value::Number)
            );
        }
    }
}

#[test]
fn copied_groups_survive_source_edits_while_formulas_and_values_remain_distinct() {
    let env = TestEnv::new("copy-owner-provenance");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for legacy in [false, true] {
        for (height, kind) in [
            (3u32, 2u8),
            (3, 0),
            (4096, 0),
            (4097, 0),
            (16385, 0),
            (4097, 1),
        ] {
            let mut a = if legacy { fixed() } else { ready() };
            if !legacy {
                a.wb.fixture_sheet_mut(0).set_with_dynamic_declaration(
                    1,
                    0,
                    formula("=SEQUENCE(3)"),
                    true,
                );
            }
            a.wb.fixture_sheet_mut(0).set(2, 2, number(81.));
            let bold = a.wb.styles.intern(sheetcore::style::CellStyle {
                bold: true,
                ..Default::default()
            });
            a.wb.fixture_sheet_mut(0).set_style(2, 0, bold);
            if height > 3 {
                a.wb.fixture_sheet_mut(0).set(height, 0, number(913.));
            }
            recalc_all_force(&mut a.wb);
            let src = three(&a.wb, 0);
            assert!(a.wb.sheet(0).input_state(3, 0).is_spill_tail());
            assert!(a.apply_selection_span((1, 0), (height, 0), false));
            assert_eq!(a.sel_rect(), (1, 0, height, 0));
            a.clip_copy(false, &ctx);
            let clip = a.clipboard.clip.as_ref().unwrap();
            assert_eq!(clip.matrix_dimensions(), (height, 1));
            if height > 1024 {
                assert!(clip.deferred.is_some());
            }
            if !legacy {
                // This deliberately changes the live source only after copying.
                // A paste that now queries the live spill map must fail the test.
                a.wb.fixture_sheet_mut(0).set(1, 0, number(777.));
                assert!(!a.wb.sheet(0).input_state(3, 0).is_spill_tail());
            }
            let depth = a.undo.depth().0;
            a.sel = (1, 2);
            a.sel_end = a.sel;
            let stamp = a.clipboard.clip_stamp.clone();
            if kind == 2 {
                a.dialogs.cell_sheet.ps_kind = 2;
                a.paste_special_apply_text(&ctx, stamp);
            } else {
                a.clip_paste(kind == 1, stamp);
            }
            let check = |w: &Workbook, present: bool, ownership: bool| {
                let sh = w.sheet(0);
                if legacy {
                    assert_eq!(three(w, 0), src);
                } else {
                    assert_eq!(sh.value(1, 0), Value::Number(777.));
                }
                let array = sh.arrays.contains(&(CellRef::new(1, 2), (1, 2, 3, 2)));
                assert_eq!(array, present && legacy && kind != 1);
                assert_eq!(w.styles.get(sh.style_of(2, 2)).bold, present && kind == 0);
                if height > 3 {
                    assert_eq!(
                        sh.value(height, 2),
                        if present {
                            Value::Number(913.)
                        } else {
                            Value::Empty
                        }
                    );
                }
                if !present {
                    assert_eq!(
                        three(w, 2),
                        [Value::Empty, Value::Number(81.), Value::Empty]
                    );
                    return;
                }
                assert_eq!(
                    three(w, 2),
                    src,
                    "legacy={legacy} height={height} kind={kind}"
                );
                assert_eq!(sh.formula_of(1, 2).is_some(), kind != 1);
                if ownership {
                    assert_eq!(sh.is_declared_dynamic_formula(1, 2), !legacy && kind != 1);
                    for r in 2..=3 {
                        assert_eq!(sh.input_state(r, 2).is_spill_tail(), kind != 1);
                        assert_eq!(sh.authored_input(r, 2).is_some(), kind == 1);
                    }
                }
            };
            for (step, present) in [true, false, true].into_iter().enumerate() {
                if step > 0 {
                    a.do_undo_now(present);
                }
                finish_spill_recalc(&mut a);
                assert_eq!(
                    a.undo.depth().0,
                    depth + usize::from(present),
                    "{}",
                    a.status
                );
                check(&a.wb, present, true);
            }
            let p = env.path(&format!("projection-{legacy}-{height}-{kind}.xlsx"));
            xlsx::save_atomic(&p, &a.wb).unwrap();
            env.retain_xlsx(&format!("immutable576-{legacy}-{height}-{kind}"), &p);
            let mut loaded = xlsx::load(&p).unwrap();
            check(&loaded, true, false);
            recalc_all_force(&mut loaded);
            check(&loaded, true, true);
        }
    }
}

#[test]
fn complete_array_cannot_be_pasted_over_a_filtered_gap_but_plain_values_can() {
    let env = TestEnv::new("copy-owner-hidden-gap");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for cut in [false, true] {
        let mut a = fixed();
        a.wb.fixture_sheet_mut(0).set(10, 2, number(81.));
        a.wb.fixture_sheet_mut(0).hidden_rows.insert_range(10, 10);
        a.sel = (1, 0);
        a.sel_end = (3, 0);
        a.clip_copy(cut, &ctx);
        a.sel = (9, 2);
        a.sel_end = a.sel;
        let state = |a: &SheetApp| {
            let sh = a.wb.sheet(0);
            (
                a.doc_gen,
                a.undo.depth(),
                a.wb.dirty,
                sh.cell_version().clone(),
                sh.arrays.clone(),
            )
        };
        let old = state(&a);
        a.clip_paste(false, a.clipboard.clip_stamp.clone());
        assert_eq!(state(&a), old);
        assert_eq!(three(&a.wb, 0), [2., 4., 6.].map(Value::Number));
        assert!(a.clipboard.clip.is_some());
        assert_eq!(a.wb.sheet(0).value(10, 2), Value::Number(81.));
        assert_eq!(a.wb.sheet(0).value(9, 2), Value::Empty);
        if !cut {
            a.clip_paste(true, a.clipboard.clip_stamp.clone());
            let s = a.wb.sheet(0);
            assert_eq!(
                [9, 10, 11, 12].map(|r| s.value(r, 2)),
                [2., 81., 4., 6.].map(Value::Number)
            );
            for row in [9, 11, 12] {
                assert!(s.input_state(row, 2).is_literal());
            }
        }
    }
}

#[test]
fn tiling_an_intact_fixed_array_creates_independent_owners_only_inside_the_grid() {
    let env = TestEnv::new("copy-tiled-fixed");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = fixed();
    a.wb.fixture_sheet_mut(0).set(7, 7, number(81.));
    let depth = a.undo.depth().0;
    a.clip_copy(false, &ctx);
    a.sel = (1, 6);
    a.sel_end = (6, 7);
    a.clip_paste(false, a.clipboard.clip_stamp.clone());
    for (step, applied) in [true, false, true].into_iter().enumerate() {
        if step != 0 {
            a.do_undo_now(applied);
        }
        finish_spill_recalc(&mut a);
        let sh = a.wb.sheet(0);
        assert_eq!(
            a.undo.depth().0,
            depth + usize::from(applied),
            "{}",
            a.status
        );
        assert_eq!(sh.arrays.len(), if applied { 5 } else { 1 });
        for col in [6, 7] {
            for start in [1, 4] {
                assert_eq!(
                    sh.arrays
                        .contains(&(CellRef::new(start, col), (start, col, start + 2, col))),
                    applied
                );
                assert_eq!(sh.formula_of(start, col).is_some(), applied);
                for index in 0..3 {
                    let r = start + index;
                    assert_eq!(
                        sh.value(r, col),
                        if applied {
                            Value::Number(2. * f64::from(index + 1))
                        } else {
                            Value::Empty
                        }
                    );
                    assert_eq!(
                        sh.input_state(r, col).is_spill_tail(),
                        applied && index != 0
                    );
                }
            }
        }
        assert_eq!(sh.value(7, 7), Value::Number(81.));
        assert_eq!(three(&a.wb, 0), [2., 4., 6.].map(Value::Number));
    }
}

#[test]
fn paste_badge_reuses_original_owner_after_values_and_restores_a_displaced_group_for_formats() {
    let env = TestEnv::new("copy-array-paste-option");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for values_first in [true, false] {
        let mut a = fixed();
        a.wb.fixture_sheet_mut(0).set_with_dynamic_declaration(
            1,
            2,
            formula("=SEQUENCE(3,1,10,10)"),
            true,
        );
        recalc_all_force(&mut a.wb);
        a.sel = (1, 0);
        a.sel_end = (3, 0);
        a.clip_copy(false, &ctx);
        a.sel = (1, 2);
        a.sel_end = a.sel;
        a.clip_paste(values_first, a.clipboard.clip_stamp.clone());
        finish_spill_recalc(&mut a);
        assert!(a.editor.last_paste.is_some());
        let check = |a: &SheetApp, mode: u8| {
            let sh = a.wb.sheet(0);
            let input = matches!(mode, 0 | 2);
            assert_eq!(
                sh.arrays.contains(&(CellRef::new(1, 2), (1, 2, 3, 2))),
                input
            );
            assert!(sh.arrays.contains(&(CellRef::new(1, 0), (1, 0, 3, 0))));
            assert_eq!(
                three(&a.wb, 2),
                (if mode == 3 {
                    [10., 20., 30.]
                } else {
                    [2., 4., 6.]
                })
                .map(Value::Number)
            );
            assert_eq!(sh.is_declared_dynamic_formula(1, 2), mode == 3);
            assert_eq!(sh.formula_of(1, 2).is_some(), mode != 1);
            for r in 2..=3 {
                assert_eq!(sh.input_state(r, 2).is_spill_tail(), mode != 1);
                assert_eq!(sh.authored_input(r, 2).is_some(), mode == 1);
            }
        };
        check(&a, u8::from(values_first));
        let order = if values_first {
            [0, 1, 2, 3, 0]
        } else {
            [1, 0, 1, 3, 0]
        };
        for mode in order {
            let depth = a.undo.depth().0;
            a.reapply_last_paste(mode);
            finish_spill_recalc(&mut a);
            assert_eq!(a.undo.depth().0, depth + 1, "mode={mode}: {}", a.status);
            check(&a, mode);
        }
        a.do_undo_now(false);
        finish_spill_recalc(&mut a);
        check(&a, 3);
        a.do_undo_now(true);
        finish_spill_recalc(&mut a);
        check(&a, 0);
    }
}

#[test]
fn sparse_preflight_checks_fixed_arrays_without_expanding_the_whole_sheet() {
    let env = TestEnv::new("sparse-fixed");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = ready();
    let last_r = sheetcore::sync::MAX_ROWS - 1;
    let last_c = sheetcore::sync::MAX_COLS - 1;
    let original = (CellRef::new(2, 1), (4, 2, 2, 1));
    a.wb.fixture_sheet_mut(0).arrays.push(original);
    a.wb.dirty = false;
    let generation = a.doc_gen;
    for (rect, permitted) in [
        ((0, 0, last_r, 0), true),
        ((0, 0, last_r, 1), false),
        ((2, 1, 4, 2), true),
        ((4, 2, 4, 2), false),
        ((5, 0, last_r, last_c), true),
        ((0, 0, last_r, last_c), true),
    ] {
        assert_eq!(
            a.check_sparse_rect_preflight(0, rect, &[], "删除单元格"),
            permitted,
            "{rect:?}"
        );
        if !permitted {
            assert_eq!(a.status, "不能只修改数组公式的一部分，不能删除单元格");
        }
    }
    let now = a.lock_now();
    a.doc.collab.locks.request(0, 4, 2, 2, "Li", now);
    assert!(!a.check_sparse_rect_preflight(0, (4, 2, 4, 2), &[], "删除单元格"));
    assert_eq!(a.status, "Li 正在编辑 C5，不能删除单元格");
    assert_eq!(a.doc_gen, generation);
    assert_eq!(a.undo.depth(), (0, 0));
    assert!(!a.wb.dirty);
    assert_eq!(a.wb.sheet(0).arrays, [original]);
}

#[test]
fn cse_rejects_a_sliced_tail_and_keeps_the_edit_and_prior_registration() {
    let env = TestEnv::new("cse-sliced");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = fixed();
    let gen_before = a.doc_gen;
    let depth = a.undo.depth();
    assert!(a.apply_selection_span((3, 0), (5, 0), false));
    a.begin_edit_at(Some("=$D$2:$D$4*3".into()), EditSpot::Grid);
    assert_eq!(a.sel_rect(), (3, 0, 5, 0));
    a.editor.cse_pending = true;
    assert!(!a.commit_edit(None));
    assert_eq!(a.status, "不能只修改数组公式的一部分，不能写入数组公式");
    assert_eq!(a.editing.as_ref().unwrap().buf, "=$D$2:$D$4*3");
    assert_eq!(a.doc_gen, gen_before);
    assert_eq!(a.undo.depth(), depth);
    assert!(!a.wb.dirty);
    assert_eq!(three(&a.wb, 0), [2., 4., 6.].map(Value::Number));
    assert_eq!(a.wb.sheet(0).arrays, [(CellRef::new(1, 0), (1, 0, 3, 0))]);
}

// TEST-ONLY. Two identical CSE submissions before any calculation.
// Changing the expression, retiring a dynamic anchor or replacing a materialized
// manual result must still record a real transition.
#[test]
fn repeated_pending_cse_does_not_consume_the_next_real_undo() {
    let env = TestEnv::new("m2x04-pending-cse");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = ready();
    a.wb.calc_manual = true;
    a.doc.calc.manual_calc = true;
    let enter = |a: &mut SheetApp, expr: &str| {
        a.sel = (0, 0);
        a.sel_end = (1, 0);
        a.begin_edit_at(Some(expr.into()), EditSpot::Grid);
        a.editor.cse_pending = true;
        assert!(a.commit_edit(None), "{}", a.status);
        assert!(a.wb.calc_pending);
        let sh = a.wb.sheet(0);
        assert_eq!(sh.arrays, [(CellRef::new(0, 0), (0, 0, 1, 0))]);
        assert_eq!(sh.formula_of(0, 0), Some(expr));
        assert!(sh.authored_input(1, 0).is_none());
    };
    enter(&mut a, "=1+2");
    let expected = (a.undo.depth(), a.doc_gen);
    let pending = a.wb.sheet(0).value(0, 0);
    enter(&mut a, "=1+2");
    assert_eq!(a.wb.sheet(0).value(0, 0), pending);
    assert_eq!((a.undo.depth(), a.doc_gen), expected);
    enter(&mut a, "=1+3");
    assert_eq!(a.undo.depth(), (2, 0));
    a.do_undo_now(false);
    assert_eq!(a.wb.sheet(0).formula_of(0, 0), Some("=1+2"));
    a.do_undo_now(false);
    assert!(a.wb.sheet(0).arrays.is_empty());
    assert!(a.wb.sheet(0).authored_input(0, 0).is_none());
}

// TEST-ONLY. A2 is active on the second submission, but A1 owns the formula.
#[test]
fn reverse_pending_cse_keeps_storage_revisions_except_for_a_real_quote_change() {
    let env = TestEnv::new("m204-pending-reverse");
    env.sc("SC_AUTO_SHARE", "0");
    let enter = |a: &mut SheetApp, r: u32| {
        assert!(a.apply_selection_span((r, 0), (1 - r, 0), false));
        assert_eq!(a.sel, (r, 0));
        a.begin_edit_at(Some("=1+2".into()), EditSpot::Grid);
        a.editor.cse_pending = true;
        assert!(a.commit_edit(None), "{}", a.status);
        assert!(!a.editor.cse_pending && a.editing.is_none());
        assert_eq!(a.wb.sheet(0).arrays, [(CellRef::new(0, 0), (0, 0, 1, 0))]);
        assert_eq!(a.wb.sheet(0).formula_of(0, 0), Some("=1+2"));
        assert!(a.wb.sheet(0).input_state(1, 0).is_empty());
    };
    for quote in [true, false] {
        let mut a = ready();
        a.wb.calc_manual = true;
        a.doc.calc.manual_calc = true;
        if quote {
            let base = a.wb.styles.get(0).clone();
            let id = a.wb.styles.intern_with_quote(base, true);
            a.wb.fixture_sheet_mut(0).set_style(1, 0, id);
        }
        let quoted = |w: &Workbook| w.styles.quote_of(w.sheet(0).style_of(1, 0));
        enter(&mut a, 0);
        assert_eq!(quoted(&a.wb), quote);
        let stamp = |a: &SheetApp| {
            let s = a.wb.sheet(0);
            (s.cell_revision(), s.formula_revision(), s.display_style_revision(), a.undo.depth(), a.doc_gen)
        };
        let before = stamp(&a);
        enter(&mut a, 1);
        assert!(!quoted(&a.wb));
        if quote {
            assert_eq!(a.undo.depth(), (2, 0));
            assert!(a.apply_undo(false), "{}", a.status);
            assert!(quoted(&a.wb));
            assert_eq!(a.wb.sheet(0).formula_of(0, 0), Some("=1+2"));
            assert!(a.apply_undo(true), "{}", a.status);
            assert!(!quoted(&a.wb));
        } else {
            assert_eq!(stamp(&a), before, "do not clear and rewrite the pending input");
        }
    }
}

#[test]
fn manual_cse_same_anchor_text_must_distinguish_a_materialized_tail_before_f9() {
    let env = TestEnv::new("m204-cached-same-head");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = ready();
    a.wb.calc_manual = true;
    a.doc.calc.manual_calc = true;
    let expr = "=$D$1:$D$2";
    // The computed first value exactly equals the editor's placeholder text.
    // Only the second result and ownership distinguish this from a pending entry.
    a.wb.fixture_sheet_mut(0).set(0, 3, text(expr));
    a.wb.fixture_sheet_mut(0).set(1, 3, number(71.));
    let enter = |a: &mut SheetApp| {
        assert!(a.apply_selection_span((0, 0), (1, 0), false));
        a.begin_edit_at(Some(expr.into()), EditSpot::Grid);
        a.editor.cse_pending = true;
        assert!(a.commit_edit(None), "{}", a.status);
        assert!(a.wb.calc_manual && a.wb.calc_pending);
    };
    enter(&mut a);
    let draft = a.wb.sheet(0).get(0, 0).unwrap().into_owned();
    assert_eq!(draft.value, Value::text(expr));
    recalc_all_force(&mut a.wb);
    assert!(a.apply_selection_span((1, 3), (1, 3), false));
    a.begin_edit_at(Some("88".into()), EditSpot::Grid);
    assert!(a.commit_edit(None), "{}", a.status);
    assert!(a.wb.calc_pending);
    let check = |w: &Workbook, cached: Option<f64>| {
        let sh = w.sheet(0);
        assert_eq!(sh.arrays, [(CellRef::new(0, 0), (0, 0, 1, 0))]);
        assert_eq!(sh.get(0, 0).as_deref(), Some(&draft));
        assert_eq!(sh.value(1, 3), Value::Number(88.));
        assert_eq!(sh.value(1, 0), cached.map_or(Value::Empty, Value::Number));
        assert_eq!(sh.input_state(1, 0).is_spill_tail(), cached.is_some());
        // Fixed owners may keep their rectangle after clearing calculated tails.
        // Cache presence is determined above by the stored value and SpillTail.
        if cached.is_some() {
            assert_eq!(sh.formula_output_shape(CellRef::new(0, 0)), Some((2, 1)));
        }
    };
    check(&a.wb, Some(71.));
    let depth = a.undo.depth().0;
    enter(&mut a);
    check(&a.wb, None);
    assert_eq!(a.undo.depth(), (depth + 1, 0));
    let pending = (a.undo.depth(), a.doc_gen, a.wb.sheet(0).formula_revision());
    enter(&mut a);
    assert_eq!((a.undo.depth(), a.doc_gen, a.wb.sheet(0).formula_revision()), pending);
    check(&a.wb, None);
    assert!(a.apply_undo(false), "{}", a.status);
    check(&a.wb, Some(71.));
    assert!(a.apply_undo(true), "{}", a.status);
    check(&a.wb, None);
    recalc_all_force(&mut a.wb);
    check(&a.wb, Some(88.));
}

#[test]
fn cse_reregistration_replaces_all_enclosed_anchors_and_roundtrips_one_step() {
    let env = TestEnv::new("cse-full");
    env.sc("SC_AUTO_SHARE", "0");
    for manual in [false, true] {
        let mut a = ready();
        let adjacent = (CellRef::new(1, 1), (1, 1, 2, 1));
        let original = [
            (CellRef::new(1, 0), (1, 0, 2, 0)),
            adjacent,
            (CellRef::new(3, 0), (3, 0, 4, 0)),
        ];
        let after = [(CellRef::new(0, 0), (0, 0, 5, 0)), adjacent];
        let sh = a.wb.fixture_sheet_mut(0);
        for r in 0..6 {
            sh.set(r, 3, number((r + 1) as f64));
        }
        for ((anchor, rect), source) in
            original
                .into_iter()
                .zip(["=$D$2:$D$3*2", "=$D$2:$D$3*10", "=$D$4:$D$5*3"])
        {
            sh.arrays.push((anchor, rect));
            sh.set(anchor.row, anchor.col, formula(source));
        }
        recalc_all_force(&mut a.wb);
        a.wb.calc_manual = manual;
        a.doc.calc.manual_calc = manual;
        let check_old = |w: &Workbook| {
            assert_eq!(
                sheetcore::tx::canonical_legacy_arrays(&w.sheet(0).arrays),
                original
            );
            assert_eq!(
                [1, 2, 3, 4].map(|r| w.sheet(0).value(r, 0)),
                [4., 6., 12., 15.].map(Value::Number)
            );
            assert_eq!(w.sheet(0).value(2, 1), Value::Number(30.));
        };
        let check_new = |w: &Workbook, multiplier: f64| {
            assert_eq!(
                sheetcore::tx::canonical_legacy_arrays(&w.sheet(0).arrays),
                after
            );
            for r in 0..6 {
                assert_eq!(
                    w.sheet(0).value(r, 0),
                    Value::Number((r + 1) as f64 * multiplier)
                );
                if r > 0 {
                    assert!(w.sheet(0).authored_input(r, 0).is_none());
                }
            }
            assert_eq!(w.sheet(0).value(2, 1), Value::Number(30.));
        };
        check_old(&a.wb);
        for (pass, expr) in ["=$D$1:$D$6*4", "=$D$1:$D$6*5"].into_iter().enumerate() {
            a.sel = (0, 0);
            a.sel_end = (5, 0);
            a.begin_edit_at(Some(expr.into()), EditSpot::Grid);
            a.editor.cse_pending = true;
            assert!(a.commit_edit(None), "{}", a.status);
            assert_eq!(a.undo.depth(), (pass + 1, 0));
            assert_eq!(
                sheetcore::tx::canonical_legacy_arrays(&a.wb.sheet(0).arrays),
                after
            );
            recalc_all_force(&mut a.wb);
            check_new(&a.wb, 4. + pass as f64);
            assert!(a.apply_undo(false), "{}", a.status);
            recalc_all_force(&mut a.wb);
            if pass == 0 {
                check_old(&a.wb);
            } else {
                check_new(&a.wb, 4.);
            }
            assert!(a.apply_undo(true), "{}", a.status);
            recalc_all_force(&mut a.wb);
            check_new(&a.wb, 4. + pass as f64);
            let path = env.path(&format!("cse-{manual}-{pass}.xlsx"));
            xlsx::save_atomic(&path, &a.wb).unwrap();
            let mut reopened = xlsx::load(&path).unwrap();
            recalc_all_force(&mut reopened);
            check_new(&reopened, 4. + pass as f64);
            env.retain_xlsx(&format!("registration-{manual}-{pass}"), &path);
        }
    }
}

#[test]
fn cse_claims_a_dynamic_anchor_in_manual_mode_without_leaving_old_tails() {
    let env = TestEnv::new("fixed-after-dynamic");
    env.sc("SC_AUTO_SHARE", "0");
    for (id, new_formula) in ["=SEQUENCE(1,2)", "=SEQUENCE(3)"].into_iter().enumerate() {
        let mut a = ready();
        let origin = CellRef::new(1, 0);
        let old = Cell {
            value: Value::Empty,
            formula: Some("=SEQUENCE(3)".into()),
        };
        a.wb.fixture_sheet_mut(0)
            .set_with_dynamic_declaration(1, 0, old, true);
        a.wb.fixture_sheet_mut(0).set(4, 0, number(92.));
        recalc_all_force(&mut a.wb);
        assert_eq!(three(&a.wb, 0), [1., 2., 3.].map(Value::Number));
        assert!(a.wb.sheet(0).input_state(3, 0).is_spill_tail());
        a.wb.calc_manual = true;
        a.doc.calc.manual_calc = true;
        a.sel = (1, 0);
        a.sel_end = (1, 1);
        assert!(!a.wb.calc_pending);
        a.begin_edit_at(Some(new_formula.into()), EditSpot::Grid);
        a.editor.cse_pending = true;
        assert!(a.commit_edit(None), "{}", a.status);
        assert!(a.wb.calc_pending && a.wb.calc_pending_sheets.contains(&0));
        let inspect = |book: &Workbook| {
            let s = book.sheet(0);
            assert_eq!(s.arrays, [(origin, (1, 0, 1, 1))]);
            assert!(!s.is_declared_dynamic_formula(1, 0));
            for r in 2..=3 {
                assert!(s.value(r, 0).is_empty());
                assert!(!s.input_state(r, 0).is_spill_tail());
            }
            assert_eq!(s.value(4, 0), Value::Number(92.));
            assert_ne!(s.spill_shapes.get(&origin), Some(&(3, 1)));
        };
        inspect(&a.wb);
        let key = format!("fixed-takes-anchor-{id}");
        let p = env.path(&format!("{key}.xlsx"));
        xlsx::save_atomic(&p, &a.wb).unwrap();
        let mut disk = xlsx::load(&p).unwrap();
        inspect(&disk);
        recalc_all_force(&mut disk);
        inspect(&disk);
        env.retain_xlsx(&key, &p);
        a.do_undo_now(false);
        assert!(a.wb.sheet(0).arrays.is_empty());
        assert_eq!(three(&a.wb, 0), [1., 2., 3.].map(Value::Number));
        a.do_undo_now(true);
        inspect(&a.wb);
    }
}

#[test]
fn manual_copy_keeps_a_one_cell_or_pending_fixed_array_inside_its_declared_bounds() {
    let env = TestEnv::new("pending-fixed-copy");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for (end, calc_first) in [(2, false), (2, true), (4, false)] {
        let mut a = ready();
        a.doc.calc.manual_calc = true;
        a.wb.calc_manual = true;
        let s = a.wb.fixture_sheet_mut(0);
        s.set(2, 0, formula("=SEQUENCE(4)"));
        s.arrays.push((CellRef::new(2, 0), (2, 0, end, 0)));
        if calc_first {
            recalc_all_force(&mut a.wb);
        }
        let new_area = (CellRef::new(2, 3), (2, 3, end, 3));
        a.sel = (2, 0);
        a.sel_end = (end, 0);
        a.clip_copy(false, &ctx);
        a.sel = (2, 3);
        a.sel_end = a.sel;
        a.clip_paste(false, a.clipboard.clip_stamp.clone());
        assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
        assert!(
            a.wb.sheet(0).arrays.contains(&new_area),
            "end {end}, calc {calc_first}"
        );
        for step in 0..3 {
            if step > 0 {
                a.do_undo_now(step == 2);
            }
            recalc_all_force(&mut a.wb);
            let sh = a.wb.sheet(0);
            assert_eq!(sh.arrays.contains(&new_area), step != 1);
            assert_eq!(
                sh.value(2, 3),
                if step == 1 {
                    Value::Empty
                } else {
                    Value::Number(1.)
                }
            );
            assert_eq!(sh.value(end + 1, 3), Value::Empty);
            assert!(!sh.input_state(end + 1, 3).is_spill_tail());
            assert_eq!(sh.value(2, 0), Value::Number(1.));
        }
        let key = format!("pending-{end}-{calc_first}");
        let path = env.path(&format!("{key}.xlsx"));
        xlsx::save_atomic(&path, &a.wb).unwrap();
        let mut reopened = xlsx::load(&path).unwrap();
        recalc_all_force(&mut reopened);
        assert!(reopened.sheet(0).arrays.contains(&new_area));
        assert_eq!(reopened.sheet(0).value(end + 1, 3), Value::Empty);
        env.retain_xlsx(&key, &path);
    }
}

#[test]
fn multi_copy_restores_each_array_owner_or_explicit_values_across_history() {
    let env = TestEnv::new("array-copy-multi-576");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for legacy in [true, false] {
        for (op, other, manual) in [
            ("copy", 1, false),   // Grid: A2:A4 -> C2:C4 + G2:G4
            ("special", 5, true), // Blocks: A2:A4 -> C2:C4 + G6:G8
            ("values", 1, false),
        ] {
            crate::clear_test_clipboard();
            let mut a = if legacy { fixed() } else { ready() };
            if !legacy {
                a.sel = (1, 0);
                a.sel_end = a.sel;
                a.begin_edit_at(Some("=SEQUENCE(3)".into()), EditSpot::Grid);
                assert!(a.commit_edit(None));
                recalc_all_force(&mut a.wb);
            }
            a.wb.fixture_sheet_mut(0).set(2, 2, number(81.));
            if manual {
                a.ribbon_action("CalcManual", &ctx);
                assert!(a.doc.calc.manual_calc && a.wb.calc_manual);
            }
            let src = three(&a.wb, 0);
            assert_eq!(
                src,
                if legacy { [2., 4., 6.] } else { [1., 2., 3.] }.map(Value::Number)
            );
            let depth = a.undo.depth().0;
            a.interaction.nav_rect = None;
            a.sel = (1, 0);
            a.sel_end = (3, 0);
            a.clip_copy(false, &ctx);
            a.sel = (1, 2);
            a.sel_end = (3, 2);
            a.doc.view.extra_sel = vec![(other, 6, other + 2, 6)];
            a.doc.view.bump_extra_sel_rev();
            let stamp = a.clipboard.clip_stamp.clone();
            if op == "special" {
                a.dialogs.cell_sheet.ps_kind = 0;
                a.paste_special_apply_text(&ctx, stamp);
            } else {
                a.clip_paste(op == "values", stamp);
            }
            let check = |w: &Workbook, pasted: bool, live: bool| {
                assert_eq!(three(w, 0), src);
                let sh = w.sheet(0);
                for (top, col) in [(1, 2), (other, 6)] {
                    let owner = pasted && op != "values";
                    assert_eq!(
                        sh.arrays.contains(&(CellRef::new(top, col), (top, col, top + 2, col))),
                        owner && legacy,
                        "{legacy}/{op}/{top}/{col}"
                    );
                    assert_eq!(sh.formula_of(top, col).is_some(), owner);
                    for offset in 0..3 {
                        let row = top + offset;
                        let want = if pasted {
                            src[offset as usize].clone()
                        } else if (row, col) == (2, 2) {
                            Value::Number(81.)
                        } else {
                            Value::Empty
                        };
                        assert_eq!(sh.value(row, col), want, "{legacy}/{op}/{row}/{col}");
                        if live {
                            let tail = offset != 0 && owner;
                            let state = sh.input_state(row, col);
                            assert_eq!(state.is_spill_tail(), tail, "{legacy}/{op}/{row}/{col}");
                            if tail {
                                assert!(sh.authored_input(row, col).is_none());
                            } else if pasted && !owner {
                                assert!(state.is_literal());
                            }
                        }
                    }
                }
            };
            for (i, pasted) in [true, false, true].into_iter().enumerate() {
                if i != 0 {
                    assert!(a.apply_undo(pasted), "{i} {}", a.status);
                }
                if !manual {
                    finish_spill_recalc(&mut a);
                }
                assert_eq!(
                    a.undo.depth().0,
                    depth + usize::from(pasted),
                    "{legacy}/{op}/{i}: {}",
                    a.status
                );
                check(&a.wb, pasted, true);
            }
            let path = env.path(&format!("multi-{legacy}-{op}.xlsx"));
            xlsx::save_atomic(&path, &a.wb).unwrap();
            let mut reopened = xlsx::load(&path).unwrap();
            check(&reopened, true, false);
            recalc_all_force(&mut reopened);
            check(&reopened, true, true);
        }
    }
}

#[test]
fn multi_copy_rejects_a_gap_inside_one_array_before_touching_any_block() {
    let env = TestEnv::new("array-copy-multi-gap-576");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for values in [false, true] {
        crate::clear_test_clipboard();
        let mut a = fixed();
        a.wb.fixture_sheet_mut(0).set(3, 2, number(79.));
        a.interaction.nav_rect = None;
        a.sel = (1, 0);
        a.sel_end = (3, 0);
        a.clip_copy(false, &ctx);
        let before = (a.doc_gen, a.undo.depth(), a.wb.dirty);
        // Compact grid of three visible cells, but no contiguous C2:C4.
        a.sel = (1, 2);
        a.sel_end = (2, 2);
        a.doc.view.extra_sel = vec![(5, 2, 5, 2)];
        a.doc.view.bump_extra_sel_rev();
        let stamp = a.clipboard.clip_stamp.clone();
        a.clip_paste(values, stamp);
        let sh = a.wb.sheet(0);
        assert_eq!(sh.value(3, 2), Value::Number(79.));
        assert_eq!(sh.arrays, [(CellRef::new(1, 0), (1, 0, 3, 0))]);
        if !values {
            assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), before);
            assert!(a.status.contains("数组"), "{}", a.status);
        }
        for (r, expected) in [(1, 2.), (2, 4.), (5, 6.)] {
            assert_eq!(sh.formula_of(r, 2), None);
            assert_eq!(sh.value(r, 2), if values { Value::Number(expected) } else { Value::Empty });
        }
    }
}

#[test]
fn multi_copy_late_note_does_not_detach_cse_ownership_on_slow_history() {
    use sheetcore::notes::Note;
    use sheetcore::sync::SheetMetaKind;
    let env = TestEnv::new("array-note-576-598");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for slow in [false, true] {
        crate::clear_test_clipboard();
        let mut a = fixed();
        a.ribbon_action("CalcManual", &ctx);
        assert!(a.doc.calc.manual_calc && a.wb.calc_manual);
        let note = |c, text: &str| Note { r: 1, c, author: "A".into(), text: text.into() };
        let src = CellRef::new(1, 0);
        let c2 = CellRef::new(1, 2);
        let g2 = CellRef::new(1, 6);
        a.wb.fixture_sheet_mut(0).notes.insert(src, note(0, "copied"));
        a.interaction.nav_rect = None;
        a.sel = (1, 0);
        a.sel_end = (3, 0);
        a.clip_copy(false, &ctx);
        a.sel = (1, 2);
        a.sel_end = (3, 2);
        a.doc.view.extra_sel = vec![(1, 6, 3, 6)];
        a.doc.view.bump_extra_sel_rev();
        let depth = a.undo.depth().0;
        a.clip_paste(false, a.clipboard.clip_stamp.clone());
        assert_eq!(a.undo.depth(), (depth + 1, 0), "{}", a.status);
        assert_eq!(a.wb.sheet(0).notes.get(&c2), Some(&note(2, "copied")));
        assert_eq!(a.wb.sheet(0).notes.get(&g2), Some(&note(6, "copied")));

        // Simulate a later metadata delivery, without adding an unrelated undo entry.
        // Only the second iteration invalidates the whole-store swap by changing J9.
        let sh = a.wb.fixture_sheet_mut(0);
        sh.notes.insert(c2, note(2, "later"));
        if slow {
            sh.set(8, 9, number(91.));
        }
        let check = |book: &Workbook, copied: bool| {
            let sh = book.sheet(0);
            assert_eq!(sh.notes.get(&src), Some(&note(0, "copied")));
            assert_eq!(sh.notes.get(&c2), Some(&note(2, "later")));
            assert_eq!(sh.notes.get(&g2).cloned(), copied.then(|| note(6, "copied")));
            assert_eq!(sh.value(8, 9), if slow { Value::Number(91.) } else { Value::Empty });
            for col in [0, 2, 6] {
                let owned = col == 0 || copied;
                assert_eq!(sh.formula_of(1, col).is_some(), owned);
                assert_eq!(sh.input_state(2, col).is_spill_tail(), owned);
                assert_eq!(sh.input_state(3, col).is_spill_tail(), owned);
                assert_eq!(three(book, col), if owned {
                    [2., 4., 6.].map(Value::Number)
                } else {
                    [Value::Empty, Value::Empty, Value::Empty]
                });
                assert_eq!(
                    sh.arrays.contains(&(CellRef::new(1, col), (1, col, 3, col))),
                    owned,
                    "CSE must follow the accepted cells: slow={slow} copied={copied} col={col}",
                );
            }
        };
        check(&a.wb, true);
        // A refusal on a real destination still blocks both areas before any note CAS.
        let app = &mut *a;
        let mut denied = false;
        assert!(app.undo.undo_workbook(&mut app.wb, |_, r, c, _| {
            if (r, c) == (1, 6) {
                denied = true;
                false
            } else {
                true
            }
        }).is_none());
        assert!(denied);
        assert_eq!(app.undo.depth(), (depth + 1, 0));
        assert!(app.undo.take_meta_sync().is_empty());
        check(&app.wb, true);
        for (i, redo) in [false, true, false].into_iter().enumerate() {
            let applied = if redo {
                app.undo.redo_workbook(&mut app.wb, |_, _, _, _| true)
            } else {
                app.undo.undo_workbook(&mut app.wb, |_, _, _, _| true)
            }.expect("accepted array replay");
            assert_eq!(applied.skipped, usize::from(i == 0));
            check(&app.wb, redo);
            let sync = app.undo.take_meta_sync();
            assert!(sync.iter().any(|(si, kind)| *si == 0 && matches!(kind,
                SheetMetaKind::LegacyArrays { before, after }
                    if (before.len(), after.len()) == if redo { (1, 3) } else { (3, 1) }
            )));
            assert!(!sync.iter().any(|(_, kind)| matches!(kind,
                SheetMetaKind::Note { row: 1, col: 2, .. }
            )));
        }
    }
}
