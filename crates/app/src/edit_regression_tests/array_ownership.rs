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
