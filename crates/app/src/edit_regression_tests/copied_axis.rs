//! #348 and #560. Real copy/cut and header action, no platform clipboard.
use super::*;
use crate::test_env::TestEnv;
use sheetcore::{
    CellRef, Sheet, Value, Workbook,
    formula::recalc_all_force,
    style::CellStyle,
    sync::{MAX_COLS, MAX_ROWS},
    xlsx,
};

#[cfg(test)]
fn book() -> Box<SheetApp> {
    let mut a = app();
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.app.prefs.backup_enabled = false;
    a.doc.collab.auto_share = false;
    a.wb.sheets.push(Sheet::new("Target"));
    a
}

#[cfg(test)]
fn select(a: &mut SheetApp, col: bool, first: u32, last: u32) {
    a.sel = if col { (0, first) } else { (first, 0) };
    a.sel_end = if col {
        (MAX_ROWS - 1, last)
    } else {
        (last, MAX_COLS - 1)
    };
    a.doc.view.extra_sel.clear();
}

#[cfg(test)]
fn insert(a: &mut SheetApp, ctx: &egui::Context, col: bool, row_or_col: u32) {
    assert!(a.head_clip_insert_kind(col).is_some(), "{}", a.status);
    select(a, col, row_or_col, row_or_col);
    a.ctx_menu_run(
        if col {
            CtxAct::InsertCopiedCols
        } else {
            CtxAct::InsertCopiedRows
        },
        row_or_col as usize,
        ctx,
    );
}

#[cfg(test)]
fn disk(env: &TestEnv, a: &SheetApp, key: &str) -> Workbook {
    let file = env.path(&format!("{key}.xlsx"));
    xlsx::save_atomic(&file, &a.wb).unwrap();
    let w = xlsx::load(&file).unwrap();
    env.retain_xlsx(key, &file);
    w
}

#[cfg(test)]
fn horizontal(sh: &Sheet, r: u32) {
    assert!(sh.formula_of(r, 0).is_some());
    for c in 0..3 {
        assert_eq!(sh.value(r, c), Value::Number(f64::from(c + 1)));
        assert_eq!(sh.input_state(r, c).is_spill_tail(), c != 0);
        assert_eq!(sh.authored_input(r, c).is_some(), c == 0);
    }
    assert_eq!(sh.value(r, 3), Value::Number(2.));
    assert!(!sh.input_state(r, 3).is_spill_tail());
    assert!(sh.authored_input(r, 3).is_some());
}

#[test]
fn copies_horizontal_result_before_or_after_source_and_keeps_literal_348() {
    use crate::test_env::FixtureSheets as _;
    let env = TestEnv::new("axis-copy-horizontal-348");
    let ctx = egui::Context::default();
    // Original report: 2 -> 5. Insert before and on row 2 too, to distinguish
    // source physical coordinates from its already-shifted destination.
    for (at, manual, declared) in [(4, false, false), (0, true, true), (1, false, true)] {
        let mut a = book();
        let sh = a.wb.fixture_sheet_mut(0);
        sh.set_with_dynamic_declaration(1, 0, formula("=SEQUENCE(1,3)"), declared);
        sh.set(1, 3, number(2.));
        sh.set(1, 4, formula("=D2+1"));
        recalc_all_force(&mut a.wb);
        a.wb.calc_manual = manual;
        select(&mut a, false, 1, 1);
        a.clip_copy(false, &ctx);
        insert(&mut a, &ctx, false, at);
        let original = if at <= 1 { 2 } else { 1 };
        let check = |w: &Workbook| {
            let sh = w.sheet(0);
            horizontal(sh, at);
            horizontal(sh, original);
            assert_eq!(sh.value(at, 4), Value::Number(3.));
            assert_eq!(
                sh.formula_of(at, 4),
                Some(format!("=D{}+1", at + 1).as_str())
            );
            if declared {
                assert!(sh.is_declared_dynamic_formula(at, 0));
            }
        };
        assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
        check(&a.wb);
        assert!(a.apply_undo(false));
        horizontal(a.wb.sheet(0), 1);
        assert!(
            a.wb.sheet(0)
                .value(if at == 1 { 2 } else { at }, 1)
                .is_empty()
        );
        assert!(a.apply_undo(true));
        check(&a.wb);
        let mut saved = disk(&env, &a, &format!("axis348-row-{at}"));
        check(&saved);
        recalc_all_force(&mut saved);
        check(&saved);
        saved.fixture_sheet_mut(0).set(at, 0, number(17.));
        recalc_all_force(&mut saved);
        assert!(saved.sheet(0).value(at, 1).is_empty());
        assert!(saved.sheet(0).value(at, 2).is_empty());
        assert_eq!(saved.sheet(0).value(at, 3), Value::Number(2.));
        horizontal(saved.sheet(0), original);
    }
}

#[test]
fn cross_cut_restores_cached_owner_before_manual_recalc_and_one_undo_348() {
    use crate::test_env::FixtureSheets as _;
    let env = TestEnv::new("axis-cut-cross-348");
    let ctx = egui::Context::default();
    let mut a = book();
    let sh = a.wb.fixture_sheet_mut(0);
    sh.set_with_dynamic_declaration(1, 0, formula("=SEQUENCE(1,3)"), true);
    sh.set(1, 3, number(2.));
    sh.set_with_dynamic_declaration(1, 5, formula("=SEQUENCE(1,1,17)"), true);
    a.wb.fixture_sheet_mut(1).set(4, 0, number(71.));
    recalc_all_force(&mut a.wb);
    a.wb.calc_manual = true;
    select(&mut a, false, 1, 1);
    a.clip_copy(true, &ctx);
    a.switch_sheet_view(1);
    insert(&mut a, &ctx, false, 4);
    assert!(a.clipboard.clip.is_none(), "{}", a.status);
    let check = |w: &Workbook| {
        let (src, dst) = (w.sheet(0), w.sheet(1));
        for c in [0, 1, 2, 3, 5] {
            assert!(src.value(1, c).is_empty());
            assert!(!src.input_state(1, c).is_spill_tail());
        }
        assert!(!src.is_declared_dynamic_formula(1, 0));
        horizontal(dst, 4);
        assert!(dst.is_declared_dynamic_formula(4, 0));
        assert!(dst.is_declared_dynamic_formula(4, 5));
        assert_eq!(dst.value(4, 5), Value::Number(17.));
        assert_eq!(dst.value(5, 0), Value::Number(71.));
    };
    check(&a.wb);
    assert!(a.apply_undo(false));
    horizontal(a.wb.sheet(0), 1);
    assert!(a.wb.sheet(0).is_declared_dynamic_formula(1, 5));
    assert_eq!(a.wb.sheet(1).value(4, 0), Value::Number(71.));
    assert!(!a.wb.sheet(1).is_declared_dynamic_formula(4, 0));
    assert!(a.apply_undo(true));
    check(&a.wb);
    let mut saved = disk(&env, &a, "axis348-cut");
    check(&saved);
    recalc_all_force(&mut saved);
    check(&saved);
}

#[test]
fn filtered_rows_map_intact_footprint_but_never_rebind_partial_values_348() {
    use crate::test_env::FixtureSheets as _;
    let env = TestEnv::new("axis-filter-348");
    let ctx = egui::Context::default();
    for partial in [false, true] {
        let mut a = book();
        let sh = a.wb.fixture_sheet_mut(0);
        sh.set(0, 0, number(81.));
        sh.set(2, 0, formula("=SEQUENCE(3,1,10)"));
        sh.set(5, 0, number(99.));
        sh.hidden_rows.insert(if partial { 3 } else { 1 });
        a.wb.fixture_sheet_mut(1).set(4, 0, number(73.));
        recalc_all_force(&mut a.wb);
        select(&mut a, false, 0, 5);
        a.clip_copy(false, &ctx);
        a.switch_sheet_view(1);
        insert(&mut a, &ctx, false, 4);
        assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
        if partial {
            assert!(a.status.contains("不完整"));
        }
        let check = |w: &Workbook| {
            let sh = w.sheet(1);
            assert_eq!(sh.value(4, 0), Value::Number(81.));
            assert_eq!(sh.value(8, 0), Value::Number(99.));
            assert_eq!(sh.value(9, 0), Value::Number(73.));
            if partial {
                assert!(sh.value(5, 0).is_empty());
                assert_eq!(sh.value(6, 0), Value::Number(10.));
                assert_eq!(sh.value(7, 0), Value::Number(12.));
                assert!(sh.formula_of(6, 0).is_none());
                assert!(!sh.input_state(7, 0).is_spill_tail());
            } else {
                assert!(sh.formula_of(5, 0).is_some());
                for i in 0..3 {
                    assert_eq!(sh.value(5 + i, 0), Value::Number(f64::from(10 + i)));
                    assert_eq!(sh.input_state(5 + i, 0).is_spill_tail(), i != 0);
                }
            }
            assert_eq!(w.sheet(0).value(3, 0), Value::Number(11.));
        };
        check(&a.wb);
        let mut w = disk(&env, &a, &format!("axis348-filter-{partial}"));
        recalc_all_force(&mut w);
        check(&w);
    }
}

#[test]
fn cross_cut_rejects_partial_or_retyped_tails_without_touching_either_sheet_348() {
    use crate::test_env::FixtureSheets as _;
    let _env = TestEnv::new("axis-cut-stale-348");
    let ctx = egui::Context::default();
    for mode in ["anchor", "tail", "same-number", "cse"] {
        let mut a = book();
        let sh = a.wb.fixture_sheet_mut(0);
        if mode == "cse" {
            for c in 0..3 {
                sh.set(0, c, number(f64::from(c + 1)));
            }
            sh.set(1, 0, formula("=A1:C1*2"));
            sh.arrays.push((CellRef::new(1, 0), (1, 0, 1, 2)));
        } else {
            sh.set(
                1,
                0,
                formula(if mode == "same-number" {
                    "=SEQUENCE(1,3)"
                } else {
                    "=SEQUENCE(3)"
                }),
            );
        }
        a.wb.fixture_sheet_mut(1).set(4, 0, number(17.));
        recalc_all_force(&mut a.wb);
        let r = if mode == "tail" { 2 } else { 1 };
        select(&mut a, false, r, r);
        a.clip_copy(true, &ctx);
        if mode == "same-number" {
            assert!(a.wb.sheet(0).input_state(1, 1).is_spill_tail());
            a.wb.fixture_sheet_mut(0).set(1, 1, number(2.));
            assert!(!a.wb.sheet(0).input_state(1, 1).is_spill_tail());
        }
        a.switch_sheet_view(1);
        let before = (a.undo.depth(), a.wb.dirty, a.doc_gen);
        insert(&mut a, &ctx, false, 4);
        assert_eq!((a.undo.depth(), a.wb.dirty, a.doc_gen), before, "{mode}");
        assert!(a.clipboard.clip.is_some(), "{mode}");
        assert!(a.wb.sheet(0).formula_of(1, 0).is_some(), "{mode}");
        assert_eq!(a.wb.sheet(1).value(4, 0), Value::Number(17.));
        assert!(a.wb.sheet(1).value(5, 0).is_empty());
    }
}

#[test]
fn same_sheet_cut_keeps_original_permutation_and_in_range_is_noop_348() {
    use crate::test_env::FixtureSheets as _;
    let _env = TestEnv::new("axis-move-348");
    let ctx = egui::Context::default();
    let mut a = book();
    let sh = a.wb.fixture_sheet_mut(0);
    sh.set(1, 0, formula("=SEQUENCE(1,3)"));
    sh.set(1, 3, number(2.));
    sh.set(2, 0, number(91.));
    recalc_all_force(&mut a.wb);
    select(&mut a, false, 1, 1);
    a.clip_copy(true, &ctx);
    let before = (a.undo.depth(), a.wb.dirty, a.doc_gen);
    for at in [1, 2] {
        insert(&mut a, &ctx, false, at);
        assert_eq!((a.undo.depth(), a.wb.dirty, a.doc_gen), before);
        assert!(a.clipboard.clip.is_some());
        horizontal(a.wb.sheet(0), 1);
    }
    // Drop before 5, removing original row 2 means final row 4, not row 5.
    insert(&mut a, &ctx, false, 4);
    assert!(a.clipboard.clip.is_none(), "{}", a.status);
    horizontal(a.wb.sheet(0), 3);
    assert_eq!(a.wb.sheet(0).value(1, 0), Value::Number(91.));
    assert!(a.apply_undo(false));
    horizontal(a.wb.sheet(0), 1);
    assert_eq!(a.wb.sheet(0).value(2, 0), Value::Number(91.));
}

#[test]
fn intact_cse_copy_is_registered_once_and_full_column_array_guard_stays_348() {
    use crate::test_env::FixtureSheets as _;
    let _env = TestEnv::new("axis-copy-cse-348");
    let ctx = egui::Context::default();
    let mut a = book();
    let sh = a.wb.fixture_sheet_mut(0);
    for c in 0..3 {
        sh.set(0, c, number(f64::from(c + 1)));
    }
    sh.set(1, 0, formula("=$A$1:$C$1*2"));
    sh.arrays.push((CellRef::new(1, 0), (1, 0, 1, 2)));
    recalc_all_force(&mut a.wb);
    assert!(a.wb.sheet(0).input_state(1, 2).is_spill_tail());
    select(&mut a, true, 0, 0);
    a.clip_copy(false, &ctx);
    assert!(a.head_clip_insert_kind(true).is_none());
    select(&mut a, false, 1, 1);
    a.clip_copy(false, &ctx);
    insert(&mut a, &ctx, false, 4);
    let check = |s: &Sheet| {
        assert_eq!(s.arrays.len(), 2);
        for r in [1, 4] {
            assert!(s.arrays.contains(&(CellRef::new(r, 0), (r, 0, r, 2))));
            assert!(s.input_state(r, 2).is_spill_tail());
            assert_eq!(s.value(r, 2), Value::Number(6.));
        }
    };
    check(a.wb.sheet(0));
    assert!(a.apply_undo(false));
    assert_eq!(a.wb.sheet(0).arrays.len(), 1);
    assert!(a.apply_undo(true));
    check(a.wb.sheet(0));
}

#[cfg(test)]
fn style_fixture(col: bool, w: &mut Workbook) {
    use crate::test_env::FixtureSheets as _;
    let pct = w.styles.intern(CellStyle {
        format: "0%".into(),
        ..Default::default()
    });
    let two = w.styles.intern(CellStyle {
        format: "0.00".into(),
        ..Default::default()
    });
    let at = |j| if col { (j, 1) } else { (1, j) };
    let sh = w.fixture_sheet_mut(0);
    if col {
        sh.set_col_style(1, pct);
    } else {
        sh.set_row_style(1, pct);
    }
    let (r, c) = at(0);
    sh.set(r, c, number(20.));
    sh.set_style(r, c, 0);
    let (r, c) = at(1);
    sh.set(r, c, number(0.32));
    let (r, c) = at(5);
    sh.set_style(r, c, two);
    let (r, c) = at(7);
    sh.set_style(r, c, 0);
    // Format-only neighbor outside the axis being cut.
    if col {
        sh.set_style(5, 2, two);
    } else {
        sh.set_style(2, 5, two);
    }
}

#[cfg(test)]
fn style_checks(w: &Workbook, si: usize, col: bool, axis: u32) {
    let at = |j| if col { (j, axis) } else { (axis, j) };
    let sh = w.sheet(si);
    let (r, c) = at(0);
    assert_eq!(sh.value(r, c), Value::Number(20.));
    assert_eq!(w.display_cell(si, r, c), "20");
    let explicit = sh
        .explicit_style_of(r, c)
        .expect("General overrides the axis");
    assert!(
        w.styles.get(explicit).format.is_empty()
            || sheetcore::style::is_general_format_code(&w.styles.get(explicit).format)
    );
    let (r, c) = at(1);
    assert_eq!(w.display_cell(si, r, c), "32%");
    let (r, c) = at(5);
    assert!(sh.value(r, c).is_empty());
    let sid = sh.explicit_style_of(r, c).unwrap();
    assert_eq!(w.styles.get(sid).format, "0.00");
    let (r, c) = at(7);
    let explicit = sh
        .explicit_style_of(r, c)
        .expect("General overrides the axis");
    assert!(
        w.styles.get(explicit).format.is_empty()
            || sheetcore::style::is_general_format_code(&w.styles.get(explicit).format)
    );
}

#[test]
fn copied_and_cut_rows_and_copied_columns_keep_general_and_empty_styles_560() {
    let env = TestEnv::new("axis-style-560");
    let ctx = egui::Context::default();
    for (col, cut) in [(false, true), (false, false), (true, false)] {
        let mut a = book();
        style_fixture(col, &mut a.wb);
        style_checks(&a.wb, 0, col, 1);
        select(&mut a, col, 1, 1);
        a.clip_copy(cut, &ctx);
        a.switch_sheet_view(1);
        insert(&mut a, &ctx, col, 4);
        assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
        let check = |w: &Workbook| {
            style_checks(w, 1, col, 4);
            if cut {
                let sh = w.sheet(0);
                assert!(!sh.row_styles.contains_key(&1));
                for c in [0, 1, 5, 7] {
                    assert!(sh.value(1, c).is_empty());
                    assert_eq!(sh.explicit_style_of(1, c), None);
                }
            } else {
                style_checks(w, 0, col, 1);
            }
            let (r, c) = if col { (5, 2) } else { (2, 5) };
            assert!(w.sheet(0).explicit_style_of(r, c).is_some());
        };
        check(&a.wb);
        assert_eq!(
            a.wb.sheet(1)
                .explicit_style_of(if col { 1 } else { 4 }, if col { 4 } else { 1 }),
            None
        );
        assert!(a.apply_undo(false));
        style_checks(&a.wb, 0, col, 1);
        assert!(
            a.wb.sheet(1)
                .value(if col { 0 } else { 4 }, if col { 4 } else { 0 })
                .is_empty()
        );
        assert!(a.apply_undo(true));
        check(&a.wb);
        let w = disk(&env, &a, &format!("axis560-col-{col}-cut-{cut}"));
        check(&w);
    }
}

#[test]
fn filtered_cut_clears_only_selected_style_runs_and_rejects_late_style_change_560() {
    use crate::test_env::FixtureSheets as _;
    let _env = TestEnv::new("axis-cut-filtered-560");
    let ctx = egui::Context::default();
    for stale in [false, true] {
        let mut a = book();
        style_fixture(false, &mut a.wb);
        let sh = a.wb.fixture_sheet_mut(0);
        let fmt = sh.explicit_style_of(1, 5).unwrap();
        sh.hidden_rows.insert(2);
        sh.set(2, 0, number(99.));
        sh.set_style(3, 5, fmt); // Selected, format-only, beyond used_bounds.
        select(&mut a, false, 1, 3);
        a.clip_copy(true, &ctx);
        if stale {
            a.wb.fixture_sheet_mut(0).set_style(3, 5, 0);
        }
        a.switch_sheet_view(1);
        let before = (a.undo.depth(), a.doc_gen, a.wb.dirty);
        insert(&mut a, &ctx, false, 4);
        if stale {
            assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), before);
            assert!(a.clipboard.clip.is_some());
            assert!(a.wb.sheet(1).value(4, 0).is_empty());
            style_checks(&a.wb, 0, false, 1);
        } else {
            assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
            style_checks(&a.wb, 1, false, 4);
            assert_eq!(a.wb.sheet(1).explicit_style_of(5, 5), Some(fmt));
            assert_eq!(a.wb.sheet(0).explicit_style_of(3, 5), None);
            assert!(a.apply_undo(false));
            assert_eq!(a.wb.sheet(0).explicit_style_of(3, 5), Some(fmt));
        }
        let sh = a.wb.sheet(0);
        assert_eq!(sh.value(2, 0), Value::Number(99.));
        assert_eq!(sh.explicit_style_of(2, 5), Some(fmt));
    }
}

#[test]
fn full_column_cut_still_rejected_without_adding_history_560() {
    let _env = TestEnv::new("axis-cut-whole-col-560");
    let ctx = egui::Context::default();
    let mut a = book();
    style_fixture(true, &mut a.wb);
    select(&mut a, true, 1, 1);
    let before = (a.undo.depth(), a.wb.dirty, a.doc_gen);
    a.clip_copy(true, &ctx);
    assert!(a.head_clip_insert_kind(true).is_none());
    assert_eq!((a.undo.depth(), a.wb.dirty, a.doc_gen), before);
    style_checks(&a.wb, 0, true, 1);
}

#[test]
fn eager_disjoint_rows_use_the_copied_styles_and_physical_formula_offsets_560() {
    use crate::test_env::FixtureSheets as _;
    let _env = TestEnv::new("axis-eager-560");
    let ctx = egui::Context::default();
    let mut a = book();
    style_fixture(false, &mut a.wb);
    let sh = a.wb.fixture_sheet_mut(0);
    sh.set(7, 0, formula("=SEQUENCE(1,3)"));
    sh.set(7, 3, number(2.));
    sh.set(7, 4, formula("=D8+1"));
    recalc_all_force(&mut a.wb);
    select(&mut a, false, 1, 1);
    a.doc.view.extra_sel.push((7, 0, 7, MAX_COLS - 1));
    a.clip_copy(false, &ctx);
    assert!(
        a.clipboard
            .clip
            .as_ref()
            .is_some_and(|c| c.deferred.is_none())
    );
    // A copy retains the defaults from copy time. A cut would instead refuse.
    let s = a.wb.fixture_sheet_mut(0);
    s.set_row_style(1, 0);
    s.set(7, 0, number(77.));
    a.switch_sheet_view(1);
    insert(&mut a, &ctx, false, 4);
    style_checks(&a.wb, 1, false, 4);
    assert_eq!(a.wb.sheet(1).explicit_style_of(4, 1), None);
    assert_eq!(a.wb.sheet(1).explicit_style_of(4, 900), None);
    horizontal(a.wb.sheet(1), 5);
    assert_eq!(a.wb.sheet(1).formula_of(5, 4), Some("=D6+1"));
    assert_eq!(a.wb.sheet(1).value(5, 4), Value::Number(3.));
    assert_eq!(a.wb.sheet(0).value(7, 0), Value::Number(77.));
    assert!(a.apply_undo(false));
    assert!(a.wb.sheet(1).value(5, 0).is_empty());
    assert_eq!(a.wb.sheet(0).value(7, 0), Value::Number(77.));
}

#[test]
fn retyped_tail_already_in_clipboard_never_becomes_a_generated_input_348() {
    use crate::test_env::FixtureSheets as _;
    let _env = TestEnv::new("axis-prechanged-348");
    let ctx = egui::Context::default();
    let mut a = book();
    a.wb.fixture_sheet_mut(0)
        .set(1, 0, formula("=SEQUENCE(1,3)"));
    recalc_all_force(&mut a.wb);
    a.wb.calc_manual = true;
    a.wb.fixture_sheet_mut(0).set(1, 1, number(2.));
    assert!(!a.wb.sheet(0).input_state(1, 1).is_spill_tail());
    // The old rectangle still exists, but the overwritten literal is not cache.
    assert!(a.wb.sheet(0).spill_shapes.contains_key(&CellRef::new(1, 0)));
    select(&mut a, false, 1, 1);
    a.clip_copy(false, &ctx);
    a.switch_sheet_view(1);
    let before = (a.undo.depth(), a.wb.dirty, a.doc_gen);
    insert(&mut a, &ctx, false, 4);
    assert_eq!((a.undo.depth(), a.wb.dirty, a.doc_gen), before);
    assert!(a.clipboard.clip.is_some());
    assert!(a.wb.sheet(1).value(4, 0).is_empty());
    assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(2.));
    assert!(!a.wb.sheet(0).input_state(1, 1).is_spill_tail());
}

#[test]
fn existing_xlsx_cross_cut_drops_only_source_cell_and_axis_overrides_560() {
    let env = TestEnv::new("axis-template-560");
    let ctx = egui::Context::default();
    let mut a = book();
    style_fixture(false, &mut a.wb);
    let path = env.path("template.xlsx");
    xlsx::save_atomic(&path, &a.wb).unwrap();
    a.wb = xlsx::load(&path).unwrap();
    style_checks(&a.wb, 0, false, 1);
    select(&mut a, false, 1, 1);
    a.clip_copy(true, &ctx);
    a.switch_sheet_view(1);
    insert(&mut a, &ctx, false, 4);
    assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
    xlsx::save_atomic(&path, &a.wb).unwrap();
    let saved = xlsx::load(&path).unwrap();
    env.retain_xlsx("axis560-original", &path);
    let old = saved.sheet(0);
    assert!(!old.row_styles.contains_key(&1));
    for c in [0, 1, 5, 7] {
        assert!(old.value(1, c).is_empty());
        assert_eq!(old.explicit_style_of(1, c), None);
    }
    assert!(old.explicit_style_of(2, 5).is_some());
    style_checks(&saved, 1, false, 4);
}

#[test]
fn inserting_a_values_only_row_599_cannot_read_a_later_source_style_or_note() {
    use crate::test_env::FixtureSheets as _;
    let env = TestEnv::new("axis-value-599");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = book();
    let percent = a.wb.styles.intern(CellStyle {
        format: "0%".into(),
        ..Default::default()
    });
    a.wb.fixture_sheet_mut(0).set(1, 0, number(2.));
    a.wb.fixture_sheet_mut(1).set(4, 0, number(79.));
    select(&mut a, false, 1, 1);
    a.ribbon_action("CopyValuesText", &ctx);
    let sh = a.wb.fixture_sheet_mut(0);
    sh.set_row_style(1, percent);
    sh.set(1, 0, number(8.));
    sh.notes.insert(
        CellRef::new(1, 0),
        sheetcore::notes::Note {
            r: 1,
            c: 0,
            text: "late".into(),
            author: "me".into(),
        },
    );
    a.switch_sheet_view(1);
    insert(&mut a, &ctx, false, 4);
    let check = |w: &Workbook| {
        let s = w.sheet(1);
        assert_eq!(s.value(4, 0), Value::Number(2.));
        assert_eq!(s.style_of(4, 0), 0);
        assert!(!s.notes.contains_key(&CellRef::new(4, 0)));
        assert_eq!(s.value(5, 0), Value::Number(79.));
        assert_eq!(w.sheet(0).value(1, 0), Value::Number(8.));
        assert_eq!(w.sheet(0).style_of(1, 0), percent);
    };
    assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
    check(&a.wb);
    assert!(a.apply_undo(false));
    assert_eq!(a.wb.sheet(1).value(4, 0), Value::Number(79.));
    assert!(a.apply_undo(true));
    check(&a.wb);
    check(&disk(&env, &a, "insert-values-599"));
}
