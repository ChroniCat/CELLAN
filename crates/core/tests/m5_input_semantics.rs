use sheetcore::{
    Cell, InputOrigin, Sheet, Value, Workbook,
    formula::{is_cached_spill_error, recalc_all_force},
    tx::{CellWrite, TxIntent, WorkbookTx},
    undo::{self, Action, COW_BATCH_THRESHOLD, UndoStack},
};

fn num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn formula(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

fn bold_style(wb: &mut Workbook) -> u16 {
    let mut st = wb.styles.get(0).clone();
    st.bold = true;
    wb.styles.intern(st)
}

fn italic_style(wb: &mut Workbook) -> u16 {
    let mut st = wb.styles.get(0).clone();
    st.italic = true;
    wb.styles.intern(st)
}

fn make_spill_workbook(declared_dynamic: bool, manual_calc: bool) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set_with_dynamic_declaration(0, 0, formula("=SEQUENCE(3)"), declared_dynamic);
    recalc_all_force(&mut wb);
    wb.calc_manual = manual_calc;
    assert_eq!(wb.sheets[0].value(0, 0), Value::Number(1.0));
    assert_eq!(wb.sheets[0].value(1, 0), Value::Number(2.0));
    assert_eq!(wb.sheets[0].value(2, 0), Value::Number(3.0));
    assert_eq!(
        wb.sheets[0].input_state(0, 0).declared_dynamic,
        declared_dynamic
    );
    assert!(wb.sheets[0].input_state(1, 0).is_spill_tail());
    assert!(wb.sheets[0].input_state(2, 0).is_spill_tail());
    wb
}

/// 捕获指定坐标集合上的规范语义快照，用于验证 S0→S1→S2≡S0→S3≡S1 及多历史引擎严格等价。
#[derive(Clone, Debug, PartialEq)]
struct CellSemantics {
    origin: InputOrigin,
    authored_input: Option<Cell>,
    declared_dynamic: bool,
    display_value: Value,
    style: u16,
}

fn snapshot_semantics(sh: &Sheet, coords: &[(u32, u32)]) -> Vec<CellSemantics> {
    coords
        .iter()
        .map(|&(r, c)| {
            let state = sh.input_state(r, c);
            // 唯一事实源不变量：`authored_input` 恒等于 `input_state().input`。
            assert_eq!(
                sh.authored_input(r, c).as_deref(),
                state.input.as_deref(),
                "authored_input must stay identical to input_state at ({r},{c})"
            );
            CellSemantics {
                origin: state.origin,
                authored_input: state.input.map(|v| v.into_owned()),
                declared_dynamic: state.declared_dynamic,
                display_value: sh.value(r, c),
                style: sh.style_of(r, c),
            }
        })
        .collect()
}

fn make_action(label: &str, deltas: Vec<undo::CellDelta>, focus: (usize, u32, u32)) -> Action {
    Action {
        label: label.into(),
        deltas,
        focus,
        snap_before: None,
        snap_after: None,
        by_site: 0,
        shapes: None,
        pictures: None,
        merges: None,
        refresh_sizes: None,
    }
}

#[test]
fn m5_audit_unordered_spill_overwrites_are_classified_once_by_both_constructors() {
    use sheetcore::tx::{TxCommit, TxDelta};
    let wb = make_spill_workbook(true, false);
    let deltas: Vec<_> = [2, 1].into_iter().map(|row| undo::CellDelta {
        sheet: 0, row, col: 0, before: num((row + 1) as f64), after: num((row + 1) as f64),
        before_style: 0, after_style: 0, dynamic: None,
    }).collect();
    let keys = vec![(0, 2, 0), (0, 1, 0), (0, 1, 0)];
    let mut commit = TxCommit::from_cell_batch(
        "覆盖", (0, 2, 0), deltas, vec![(0, wb.sheet(0).identity)], Vec::new(), keys.clone(), false,
    );
    let check = |c: &TxCommit| {
        assert_eq!(c.collab_sync.overwritten_spills, [(0, 1, 0), (0, 2, 0)]);
        assert_eq!(c.collab_sync.cells, [(0, 2, 0), (0, 1, 0)]);
        assert!(c.collab_sync.wire_invariants_hold());
        assert!(c.changes.data.iter().all(|d| d.overwrote_spill));
    };
    check(&commit);
    let TxDelta::CellBatch { overwritten_spills, .. } = &mut commit.delta else { panic!() };
    *overwritten_spills = keys;
    check(&TxCommit::from_delta("覆盖", commit.focus, commit.delta, commit.effects, 0));
}

#[test]
fn m5_audit_paste_widths_replay_atomically_with_cells_and_meta() {
    use sheetcore::sync::SheetMetaKind;

    let mut wb = Workbook::new_blank();
    let default = wb.sheets[0].cols.default_size();
    wb.sheets[0].cols.set(1, 172.0);
    let before = wb.sheets[0].clone();
    wb.sheets[0].set(0, 0, num(2.0));
    wb.sheets[0].set(0, 1, num(3.0));
    wb.sheets[0].cols.set(0, 140.0);
    wb.sheets[0].cols.set(1, default);
    let mut history = UndoStack::new();
    history.push_cow_batch("paste", 0, &before, &wb.sheets[0], (0, 0, 0));
    let id = history.top_undo_id().unwrap();
    let widths = vec![(0, None, Some(140.0)), (1, Some(172.0), None)];
    assert!(!history.attach_column_widths(id + 1, 0, widths.clone()));
    assert!(!history.attach_column_widths(id, 1, widths.clone()));
    assert!(history.attach_column_widths(id, 0, widths.clone()));
    assert!(!history.attach_column_widths(id, 0, widths));

    // The pristine-store fast path must not bypass a protected cell.
    assert!(history.undo_workbook(&mut wb, |_, _, c, _| c != 1).is_none());
    assert_eq!(history.top_undo_id(), Some(id));
    assert!(history.take_meta_sync().is_empty());
    assert_eq!(wb.sheets[0].value(0, 0), Value::Number(2.0));
    assert_eq!(wb.sheets[0].cols.size(0), 140.0);
    wb.sheets[0].cols.set(1, 193.0);
    assert!(history.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(3.0));
    assert_eq!(wb.sheets[0].cols.size(1), 193.0);
    wb.sheets[0].cols.set(1, default);

    let undone = history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(undone.skipped, 0);
    assert_eq!(history.top_redo_id(), Some(id));
    assert!(wb.sheets[0].input_state(0, 0).is_empty());
    assert_eq!(wb.sheets[0].cols.size(0), default);
    assert_eq!(wb.sheets[0].cols.size(1), 172.0);
    assert!(matches!(history.take_meta_sync().as_slice(),
        [(0, SheetMetaKind::ColWidths(items))] if items == &vec![(0, default), (1, 172.0)]));

    wb.sheets[0].set(0, 1, num(42.0));
    assert!(history.redo_workbook(&mut wb, |_, _, _, _| true).is_none());
    assert!(history.take_meta_sync().is_empty());
    assert_eq!(wb.sheets[0].cols.size(0), default);
    assert!(wb.sheets[0].input_state(0, 0).is_empty());
    wb.sheets[0].remove(0, 1);
    let redone = history.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(redone.skipped, 0);
    assert_eq!(wb.sheets[0].value(0, 0), Value::Number(2.0));
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(3.0));
    assert_eq!(wb.sheets[0].cols.size(0), 140.0);
    assert_eq!(wb.sheets[0].cols.size(1), default);
    assert!(matches!(history.take_meta_sync().as_slice(),
        [(0, SheetMetaKind::ColWidths(items))] if items == &vec![(0, 140.0), (1, default)]));
}

#[test]
fn m5_audit_redo_rejects_new_spill_matching_a_prior_literal() {
    for tx in [false, true] {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(1, 0, num(2.0));
        let mut history = UndoStack::new();
        if tx {
            let batch = TxIntent::from_cell_batch(0, vec![CellWrite::cell(1, 0, num(77.0))]);
            history.push_tx(WorkbookTx::execute(&mut wb, batch, (0, 1, 0)).unwrap());
        } else {
            let before = undo::capture(&wb.sheets[0], 0, &[(1, 0)]);
            wb.sheets[0].set(1, 0, num(77.0));
            history.push(make_action(
                "edit",
                undo::finish(before, &wb.sheets[0]),
                (0, 1, 0),
            ));
        }
        assert_eq!(
            history
                .undo_workbook(&mut wb, |_, _, _, _| true)
                .unwrap()
                .skipped,
            0
        );
        wb.sheets[0].remove(1, 0);
        wb.sheets[0].set(0, 0, formula("=SEQUENCE(3)"));
        recalc_all_force(&mut wb);
        assert!(wb.sheets[0].input_state(1, 0).is_spill_tail());
        let applied = history.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(applied.skipped, 1, "tx={tx}");
        assert!(wb.sheets[0].input_state(1, 0).is_spill_tail());
    }
}

#[test]
fn m5_audit_cow_keeps_recalculated_tails_derived_after_unrelated_edit() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 1, num(1.0));
    wb.sheets[0].set(0, 0, formula("=SEQUENCE(3,1,B1)"));
    recalc_all_force(&mut wb);
    let before = wb.sheets[0].clone();
    wb.sheets[0].set(0, 1, num(5.0));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(1, 0), Value::Number(6.0));
    let mut history = UndoStack::new();
    history.push_cow_batch("source", 0, &before, &wb.sheets[0], (0, 0, 1));
    wb.sheets[0].set(0, 2, num(42.0));
    for redo in [false, true] {
        let applied = if redo {
            history.redo_workbook(&mut wb, |_, _, _, _| true)
        } else {
            history.undo_workbook(&mut wb, |_, _, _, _| true)
        }
        .unwrap();
        assert_eq!(applied.skipped, 0);
        assert!(!applied.touched.contains(&(0, 1, 0)));
        assert!(wb.sheets[0].input_state(1, 0).is_spill_tail());
        recalc_all_force(&mut wb);
        assert_eq!(
            wb.sheets[0].value(1, 0),
            Value::Number(if redo { 6.0 } else { 2.0 })
        );
        assert_eq!(wb.sheets[0].value(0, 2), Value::Number(42.0));
    }
}

#[test]
fn m5_audit_cow_undo_restores_styled_blocker_after_recalc() {
    let mut wb = make_spill_workbook(true, false);
    let bold = bold_style(&mut wb);
    wb.sheets[0].set_style(1, 0, bold);
    wb.sheets[0].set(1, 0, num(77.0));
    recalc_all_force(&mut wb);
    let before = wb.sheets[0].clone();
    wb.sheets[0].remove(1, 0);
    recalc_all_force(&mut wb);
    assert!(wb.sheets[0].input_state(1, 0).is_spill_tail());
    assert_eq!(wb.sheets[0].style_of(1, 0), bold);
    let mut history = UndoStack::new();
    history.push_cow_batch("unblock", 0, &before, &wb.sheets[0], (0, 1, 0));
    wb.sheets[0].set(0, 2, num(42.0));
    let applied = history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(applied.skipped, 0);
    assert_eq!(
        wb.sheets[0].authored_input(1, 0).as_deref(),
        Some(&num(77.0))
    );
    assert_eq!(wb.sheets[0].style_of(1, 0), bold);
    assert_eq!(wb.sheets[0].value(0, 2), Value::Number(42.0));
}

#[test]
fn m5_audit_cow_blank_style_change_conflicts_with_new_input() {
    let mut wb = Workbook::new_blank();
    let bold = bold_style(&mut wb);
    let before = wb.sheets[0].clone();
    wb.sheets[0].set_style(1, 0, bold);
    let mut history = UndoStack::new();
    history.push_cow_batch("format", 0, &before, &wb.sheets[0], (0, 1, 0));
    wb.sheets[0].set(1, 0, num(77.0));
    let applied = history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(applied.skipped, 1);
    assert_eq!(wb.sheets[0].style_of(1, 0), bold);
    assert_eq!(wb.sheets[0].value(1, 0), Value::Number(77.0));
}

#[test]
fn m5_audit_cow_rejects_style_conflict_without_intervening_recalc() {
    let mut wb = make_spill_workbook(true, true);
    let bold = bold_style(&mut wb);
    let before = wb.sheets[0].clone();
    wb.sheets[0].set(1, 0, num(77.0));
    let mut history = UndoStack::new();
    history.push_cow_batch("overwrite", 0, &before, &wb.sheets[0], (0, 1, 0));
    assert_eq!(
        history
            .undo_workbook(&mut wb, |_, _, _, _| true)
            .unwrap()
            .skipped,
        0
    );
    assert!(wb.sheets[0].input_state(1, 0).is_spill_tail());
    wb.sheets[0].set_style(1, 0, bold);
    let applied = history.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(applied.skipped, 1);
    assert!(wb.sheets[0].input_state(1, 0).is_spill_tail());
    assert_eq!(wb.sheets[0].style_of(1, 0), bold);
}

/// 1) 覆盖 `InputOrigin` / `CellInputState` 全部变体、同显示值不同归属单次判清，以及 `style_of` 生效样式优先级。
#[test]
fn input_state_distinguishes_all_origins_and_same_display_value_ownership() {
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        // A1: 普通动态数组公式 (=SEQUENCE(3)) -> A2 为 SpillTail(2.0)
        sh.set(0, 0, formula("=SEQUENCE(3)"));
        // B1: 显式动态数组公式 (=SEQUENCE(3)) -> B2 为 SpillTail(2.0)
        sh.set_with_dynamic_declaration(0, 1, formula("=SEQUENCE(3)"), true);
        // C2: 同显示值 2.0 的用户输入字面量
        sh.set(1, 2, num(2.0));
        // D2: 同显示值 2.0 的普通公式
        sh.set(1, 3, formula("=2"));
        // E2: 空白格
    }
    recalc_all_force(&mut wb);

    let sh = &wb.sheets[0];

    // 所有 4 个对比格显示值均为 2.0，但 input_state 一次即可完全判清归属。
    assert_eq!(sh.value(1, 0), Value::Number(2.0));
    assert_eq!(sh.value(1, 1), Value::Number(2.0));
    assert_eq!(sh.value(1, 2), Value::Number(2.0));
    assert_eq!(sh.value(1, 3), Value::Number(2.0));

    // 1. Empty
    let empty = sh.input_state(1, 4);
    assert_eq!(empty.origin, InputOrigin::Empty);
    assert!(empty.is_empty());
    assert!(!empty.is_authored());
    assert!(!empty.is_spill_tail());
    assert!(!empty.is_literal());
    assert!(!empty.is_formula());
    assert!(!empty.is_declared_dynamic());
    assert!(empty.input.is_none());
    assert!(sh.authored_input(1, 4).is_none());
    assert!(empty.same_authored_input(&Cell::default()));
    assert!(!empty.same_authored_input(&num(2.0)));

    // 2. SpillTail (普通动态数组与显式动态数组尾格)
    for col in [0u32, 1u32] {
        let tail = sh.input_state(1, col);
        assert_eq!(tail.origin, InputOrigin::SpillTail);
        assert!(tail.is_spill_tail());
        assert!(!tail.is_authored());
        assert!(!tail.is_empty());
        assert!(!tail.is_literal());
        assert!(!tail.is_formula());
        assert!(!tail.is_declared_dynamic());
        assert!(tail.input.is_none());
        assert!(sh.authored_input(1, col).is_none());
        assert!(tail.same_authored_input(&Cell::default()));
        assert!(!tail.same_authored_input(&num(2.0)));
    }

    // 3. Literal(2.0)
    let lit = sh.input_state(1, 2);
    assert_eq!(lit.origin, InputOrigin::Literal);
    assert!(lit.is_authored());
    assert!(lit.is_literal());
    assert!(!lit.is_spill_tail());
    assert!(!lit.is_empty());
    assert!(!lit.is_formula());
    assert!(!lit.is_declared_dynamic());
    assert_eq!(lit.input.as_deref(), Some(&num(2.0)));
    assert_eq!(sh.authored_input(1, 2).as_deref(), Some(&num(2.0)));
    assert!(lit.same_authored_input(&num(2.0)));
    assert!(!lit.same_authored_input(&Cell::default()));

    // 4. Ordinary Formula("=2") vs Implicit Dynamic Anchor vs Declared Dynamic Anchor
    let ordinary_f = sh.input_state(1, 3);
    assert_eq!(ordinary_f.origin, InputOrigin::Formula);
    assert!(ordinary_f.is_authored());
    assert!(ordinary_f.is_formula());
    assert!(!ordinary_f.is_declared_dynamic());
    assert_eq!(
        ordinary_f.input.as_deref().and_then(|c| c.formula.as_deref()),
        Some("=2")
    );
    assert!(ordinary_f.same_authored_input(&formula("=2")));
    assert!(!ordinary_f.same_authored_input(&num(2.0)));

    let implicit_anchor = sh.input_state(0, 0);
    assert_eq!(implicit_anchor.origin, InputOrigin::Formula);
    assert!(!implicit_anchor.is_declared_dynamic());

    let declared_anchor = sh.input_state(0, 1);
    assert_eq!(declared_anchor.origin, InputOrigin::Formula);
    assert!(declared_anchor.is_declared_dynamic());

    // 5. 同显示值覆盖后归属即刻切换：SpillTail(2.0) -> Literal(2.0)
    wb.sheets[0].set(1, 0, num(2.0));
    let overwritten = wb.sheets[0].input_state(1, 0);
    assert_eq!(overwritten.origin, InputOrigin::Literal);
    assert!(overwritten.is_authored());
    assert!(!overwritten.is_spill_tail());
    assert_eq!(overwritten.input.as_deref(), Some(&num(2.0)));

    // 6. 生效样式优先级校验：显式单元格样式 > 行样式 > 列样式 > 默认 0
    let col_st = bold_style(&mut wb);
    let row_st = italic_style(&mut wb);
    let mut cell_style = wb.styles.get(0).clone();
    cell_style.underline = true;
    let explicit_st = wb.styles.intern(cell_style);
    let sh = &mut wb.sheets[0];
    sh.set_col_style(5, col_st);
    assert_eq!(sh.style_of(10, 5), col_st);
    assert_eq!(sh.explicit_style_of(10, 5), None);
    sh.set_row_style(10, row_st);
    assert_eq!(sh.style_of(10, 5), row_st);
    assert_eq!(sh.explicit_style_of(10, 5), None);
    sh.set_style(10, 5, explicit_st);
    assert_eq!(sh.style_of(10, 5), explicit_st);
    assert_eq!(sh.explicit_style_of(10, 5), Some(explicit_st));
}

/// 2) 普通动态数组与 `declared_dynamic` 显式动态数组在单格同值/异值覆盖、批量清除、撤销、重做及保存重开的一致性（自动/手动双模式）。
#[test]
fn ordinary_and_declared_dynamic_arrays_overwrite_clear_undo_redo_and_save_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let coords = [(0, 0), (1, 0), (2, 0)];

    for declared_dynamic in [false, true] {
        for manual_calc in [false, true] {
            for (tag, overwrite_val) in [("same_value", 2.0), ("diff_value", 77.0)] {
                let mut wb = make_spill_workbook(declared_dynamic, manual_calc);
                let s0 = snapshot_semantics(&wb.sheets[0], &coords);

                let mut history = UndoStack::new();
                let tx = WorkbookTx::execute(
                    &mut wb,
                    TxIntent::from_cell_batch(0, vec![CellWrite::cell(1, 0, num(overwrite_val))]),
                    (0, 1, 0),
                )
                .unwrap();
                assert_eq!(tx.collab_sync.cells, vec![(0, 1, 0)]);
                assert_eq!(tx.collab_sync.overwritten_spills, vec![(0, 1, 0)]);
                history.push_tx(tx);
                if !manual_calc {
                    recalc_all_force(&mut wb);
                }

                // S1: 尾格已成为真实字面量输入
                let s1 = snapshot_semantics(&wb.sheets[0], &coords);
                assert_eq!(wb.sheets[0].input_state(1, 0).origin, InputOrigin::Literal);
                assert_eq!(
                    wb.sheets[0].authored_input(1, 0).as_deref(),
                    Some(&num(overwrite_val))
                );
                if !manual_calc {
                    assert!(is_cached_spill_error(&wb.sheets[0].value(0, 0)));
                }

                // 保存并重开 S1：即使在手动模式下也不得把已覆盖字面量重新标回 SpillTail
                let path_s1 = dir
                    .path()
                    .join(format!("s1_dyn{declared_dynamic}_man{manual_calc}_{tag}.xlsx"));
                sheetcore::xlsx::save_atomic(&path_s1, &wb).unwrap();
                let mut reopened_s1 = sheetcore::xlsx::load(&path_s1).unwrap();
                assert_eq!(reopened_s1.calc_manual, manual_calc);
                assert_eq!(
                    reopened_s1.sheets[0].input_state(1, 0).origin,
                    InputOrigin::Literal,
                    "reopened S1 lost Literal origin (dyn={declared_dynamic}, manual={manual_calc}, {tag})"
                );
                assert!(reopened_s1.sheets[0].input_state(0, 0).is_formula());
                if declared_dynamic {
                    assert!(reopened_s1.sheets[0].input_state(0, 0).is_declared_dynamic());
                }
                recalc_all_force(&mut reopened_s1);
                assert_eq!(reopened_s1.sheets[0].value(1, 0), Value::Number(overwrite_val));
                assert!(is_cached_spill_error(&reopened_s1.sheets[0].value(0, 0)));

                // Undo -> S2 ≡ S0
                let undone = history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
                assert_eq!(undone.skipped, 0);
                if !manual_calc {
                    recalc_all_force(&mut wb);
                }
                let s2 = snapshot_semantics(&wb.sheets[0], &coords);
                assert_eq!(
                    s2, s0,
                    "S2 (Undo) must equal S0 (dyn={declared_dynamic}, manual={manual_calc}, {tag})"
                );

                // 保存并重开 S2：重算后必须完全恢复溢出 1, 2, 3 且无残留阻塞字面量
                let path_s2 = dir
                    .path()
                    .join(format!("s2_dyn{declared_dynamic}_man{manual_calc}_{tag}.xlsx"));
                sheetcore::xlsx::save_atomic(&path_s2, &wb).unwrap();
                let mut reopened_s2 = sheetcore::xlsx::load(&path_s2).unwrap();
                recalc_all_force(&mut reopened_s2);
                assert_eq!(reopened_s2.sheets[0].value(0, 0), Value::Number(1.0));
                assert_eq!(reopened_s2.sheets[0].value(1, 0), Value::Number(2.0));
                assert_eq!(reopened_s2.sheets[0].value(2, 0), Value::Number(3.0));
                assert!(reopened_s2.sheets[0].input_state(0, 0).is_formula());
                assert!(reopened_s2.sheets[0].input_state(1, 0).is_spill_tail());
                assert!(reopened_s2.sheets[0].input_state(2, 0).is_spill_tail());
                if declared_dynamic {
                    assert!(reopened_s2.sheets[0].input_state(0, 0).is_declared_dynamic());
                }

                // Redo -> S3 ≡ S1
                let redone = history.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
                assert_eq!(redone.skipped, 0);
                if !manual_calc {
                    recalc_all_force(&mut wb);
                }
                let s3 = snapshot_semantics(&wb.sheets[0], &coords);
                assert_eq!(
                    s3, s1,
                    "S3 (Redo) must equal S1 (dyn={declared_dynamic}, manual={manual_calc}, {tag})"
                );
            }

            // 批量清除锚点 + 尾格（正序与逆序），校验 Undo/Redo 后与 S0/S1 严格一致
            for reverse in [false, true] {
                let mut wb = make_spill_workbook(declared_dynamic, manual_calc);
                let s0 = snapshot_semantics(&wb.sheets[0], &coords);
                let mut writes = vec![
                    CellWrite::cell(0, 0, Cell::default()),
                    CellWrite::cell(1, 0, Cell::default()),
                    CellWrite::cell(2, 0, Cell::default()),
                ];
                if reverse {
                    writes.reverse();
                }
                let mut history = UndoStack::new();
                let tx = WorkbookTx::execute(
                    &mut wb,
                    TxIntent::from_cell_batch(0, writes),
                    (0, 0, 0),
                )
                .unwrap();
                assert_eq!(tx.collab_sync.cells, vec![(0, 0, 0)]);
                history.push_tx(tx);
                recalc_all_force(&mut wb);
                let s1 = snapshot_semantics(&wb.sheets[0], &coords);
                for &(r, c) in &coords {
                    assert!(wb.sheets[0].input_state(r, c).is_empty());
                }

                let undone = history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
                assert_eq!(undone.skipped, 0);
                recalc_all_force(&mut wb);
                assert_eq!(
                    snapshot_semantics(&wb.sheets[0], &coords),
                    s0,
                    "batch clear Undo mismatch (dyn={declared_dynamic}, manual={manual_calc}, rev={reverse})"
                );

                let redone = history.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
                assert_eq!(redone.skipped, 0);
                recalc_all_force(&mut wb);
                assert_eq!(
                    snapshot_semantics(&wb.sheets[0], &coords),
                    s1,
                    "batch clear Redo mismatch (dyn={declared_dynamic}, manual={manual_calc}, rev={reverse})"
                );
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryMode {
    Tx,
    Cells,
    CowSnapshot,
    CowCompressedAction,
}

impl HistoryMode {
    const ALL: [Self; 4] = [
        Self::Tx,
        Self::Cells,
        Self::CowSnapshot,
        Self::CowCompressedAction,
    ];
}

/// 在同一初始工作簿上以指定历史引擎执行一次单元格编辑，并返回 `(S1, S2_undo, S3_redo)`（均执行重算以验证最终状态，并在手动模式下校验未重算前的输入归属）。
fn run_spill_edit_scenario(
    mode: HistoryMode,
    declared_dynamic: bool,
    manual_calc: bool,
    writes: &[(u32, u32, Cell)],
) -> (Vec<CellSemantics>, Vec<CellSemantics>, Vec<CellSemantics>, Vec<CellSemantics>) {
    let focus_coords = [(0, 0), (1, 0), (2, 0)];
    let mut wb = make_spill_workbook(declared_dynamic, manual_calc);
    let s0 = snapshot_semantics(&wb.sheets[0], &focus_coords);
    let mut history = UndoStack::new();

    match mode {
        HistoryMode::Tx => {
            let batch: Vec<CellWrite> = writes
                .iter()
                .map(|(r, c, cell)| CellWrite::cell(*r, *c, cell.clone()))
                .collect();
            let tx = WorkbookTx::execute(&mut wb, TxIntent::from_cell_batch(0, batch), (0, 0, 0))
                .unwrap();
            history.push_tx(tx);
        }
        HistoryMode::Cells => {
            let keys: Vec<(u32, u32)> = writes.iter().map(|&(r, c, _)| (r, c)).collect();
            let before = undo::capture(&wb.sheets[0], 0, &keys);
            for (r, c, cell) in writes {
                if cell.is_blank() && wb.sheets[0].input_state(*r, *c).is_spill_tail() {
                    continue;
                }
                wb.sheets[0].set(*r, *c, cell.clone());
            }
            let deltas = undo::finish(before, &wb.sheets[0]);
            history.push(make_action("cells", deltas, (0, 0, 0)));
        }
        HistoryMode::CowSnapshot => {
            let before = wb.sheets[0].clone();
            for (r, c, cell) in writes {
                if cell.is_blank() && wb.sheets[0].input_state(*r, *c).is_spill_tail() {
                    continue;
                }
                wb.sheets[0].set(*r, *c, cell.clone());
            }
            history.push_cow_batch("cow_snap", 0, &before, &wb.sheets[0], (0, 0, 0));
        }
        HistoryMode::CowCompressedAction => {
            // 追加 COW_BATCH_THRESHOLD + 1 个无关格编辑，强制走 `CowBatchAction::from_action` 压缩路径。
            let pad_count = COW_BATCH_THRESHOLD as u32 + 1;
            let mut keys: Vec<(u32, u32)> = writes.iter().map(|&(r, c, _)| (r, c)).collect();
            for r in 0..pad_count {
                keys.push((r, 5));
            }
            let before = undo::capture(&wb.sheets[0], 0, &keys);
            for (r, c, cell) in writes {
                if cell.is_blank() && wb.sheets[0].input_state(*r, *c).is_spill_tail() {
                    continue;
                }
                wb.sheets[0].set(*r, *c, cell.clone());
            }
            for r in 0..pad_count {
                wb.sheets[0].set(r, 5, num(r as f64 + 1.0));
            }
            let deltas = undo::finish(before, &wb.sheets[0]);
            assert!(
                deltas.len() > COW_BATCH_THRESHOLD,
                "must exceed COW_BATCH_THRESHOLD to exercise compressed Entry::CowBatch"
            );
            history.push(make_action("cow_action", deltas, (0, 0, 0)));
        }
    }

    if !manual_calc {
        recalc_all_force(&mut wb);
    }
    let s1_immediate = snapshot_semantics(&wb.sheets[0], &focus_coords);

    // Clone & recalc S1 BEFORE the first Undo so we have a true independent S1 oracle!
    let mut wb_s1_check = wb.clone();
    recalc_all_force(&mut wb_s1_check);
    let s1_recalced = snapshot_semantics(&wb_s1_check.sheets[0], &focus_coords);

    // 验证 S1 后的手动模式即时状态：所有被写入非空值的原尾格均已转为 authored，不再是 SpillTail。
    for (r, c, cell) in writes {
        if !cell.is_blank() {
            assert_eq!(
                wb.sheets[0].authored_input(*r, *c).as_deref(),
                Some(cell),
                "mode={mode:?} S1 authored_input mismatch at ({r},{c})"
            );
            assert!(!wb.sheets[0].input_state(*r, *c).is_spill_tail());
        }
    }

    // Undo (S2)
    let undone = history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(
        undone.skipped, 0,
        "mode={mode:?} dyn={declared_dynamic} manual={manual_calc} Undo skipped={}",
        undone.skipped
    );
    // 手动模式下 Undo 之后即便尚未重算，被覆盖尾格也绝不能残存为用户字面量输入！
    for &(r, c) in &[(1u32, 0u32), (2u32, 0u32)] {
        assert!(
            wb.sheets[0].authored_input(r, c).is_none(),
            "mode={mode:?} dyn={declared_dynamic} manual={manual_calc} tail ({r},{c}) leaked authored input after Undo"
        );
    }
    if !manual_calc {
        recalc_all_force(&mut wb);
    }
    let mut wb_s2_check = wb.clone();
    recalc_all_force(&mut wb_s2_check);
    let s2_recalced = snapshot_semantics(&wb_s2_check.sheets[0], &focus_coords);
    assert_eq!(
        s2_recalced, s0,
        "mode={mode:?} dyn={declared_dynamic} manual={manual_calc}: S2 (after recalc) must equal S0"
    );

    // Redo (S3)
    let redone = history.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(
        redone.skipped, 0,
        "mode={mode:?} dyn={declared_dynamic} manual={manual_calc} Redo skipped={}",
        redone.skipped
    );
    if !manual_calc {
        recalc_all_force(&mut wb);
    }
    let s3_immediate = snapshot_semantics(&wb.sheets[0], &focus_coords);

    let mut wb_s3_check = wb.clone();
    recalc_all_force(&mut wb_s3_check);
    let s3_recalced = snapshot_semantics(&wb_s3_check.sheets[0], &focus_coords);

    // 无论自动/手动模式，全部 4 种引擎在重算后均必须严格满足 S3 ≡ S1（对拍 Undo 前克隆的真实 S1）！
    assert_eq!(
        s3_recalced, s1_recalced,
        "mode={mode:?} dyn={declared_dynamic} manual={manual_calc}: S3 (after recalc) must equal pre-Undo S1 (after recalc)"
    );

    // 在自动模式下立即满足 S3 ≡ S1；在手动模式下对 CowSnapshot / Tx 立即满足 S3 ≡ S1，
    // 对 Cells / CowCompressedAction 在手动模式未重算前也校验 authored_input / declared_dynamic / style 与 S1 一致。
    if !manual_calc || matches!(mode, HistoryMode::Tx | HistoryMode::CowSnapshot) {
        assert_eq!(
            s3_immediate, s1_immediate,
            "mode={mode:?} dyn={declared_dynamic} manual={manual_calc}: immediate S3 must equal S1"
        );
    } else {
        for (idx, (s3c, s1c)) in s3_immediate.iter().zip(&s1_immediate).enumerate() {
            assert_eq!(
                s3c.authored_input, s1c.authored_input,
                "mode={mode:?} dyn={declared_dynamic} manual={manual_calc}: immediate S3 authored_input != S1 at coord[{idx}]"
            );
            assert_eq!(
                s3c.declared_dynamic, s1c.declared_dynamic,
                "mode={mode:?} dyn={declared_dynamic} manual={manual_calc}: immediate S3 declared_dynamic != S1 at coord[{idx}]"
            );
            assert_eq!(
                s3c.style, s1c.style,
                "mode={mode:?} dyn={declared_dynamic} manual={manual_calc}: immediate S3 style != S1 at coord[{idx}]"
            );
        }
    }
    (s0, s1_recalced, s2_recalced, s3_recalced)
}

/// 3) 普通历史（`Entry::Tx` / `Entry::Cells`）与压缩历史（`Entry::CowBatch` 快照 & `>16,384` 压缩动作）
/// 在同值覆盖尾格、异值覆盖尾格、清除动态数组锚点+尾格场景下（普通/显式动态 × 自动/手动计算）严格等价。
#[test]
fn ordinary_and_compressed_history_strict_equivalence_on_dynamic_spill_edits() {
    let scenarios: &[(&str, Vec<(u32, u32, Cell)>)] = &[
        ("same_value_tail_overwrite", vec![(1, 0, num(2.0))]),
        ("diff_value_tail_overwrite", vec![(1, 0, num(77.0))]),
        (
            "clear_anchor_and_tails",
            vec![
                (0, 0, Cell::default()),
                (1, 0, Cell::default()),
                (2, 0, Cell::default()),
            ],
        ),
    ];

    for &(name, ref writes) in scenarios {
        for declared_dynamic in [false, true] {
            for manual_calc in [false, true] {
                let (ref_s0, ref_s1, ref_s2, ref_s3) =
                    run_spill_edit_scenario(HistoryMode::Tx, declared_dynamic, manual_calc, writes);
                assert_eq!(ref_s2, ref_s0);
                assert_eq!(ref_s3, ref_s1);

                for mode in [
                    HistoryMode::Cells,
                    HistoryMode::CowSnapshot,
                    HistoryMode::CowCompressedAction,
                ] {
                    let (s0, s1, s2, s3) =
                        run_spill_edit_scenario(mode, declared_dynamic, manual_calc, writes);
                    assert_eq!(
                        s0, ref_s0,
                        "scenario={name} mode={mode:?} dyn={declared_dynamic} manual={manual_calc} S0 mismatch"
                    );
                    assert_eq!(
                        s1, ref_s1,
                        "scenario={name} mode={mode:?} dyn={declared_dynamic} manual={manual_calc} S1 mismatch vs Entry::Tx"
                    );
                    assert_eq!(
                        s2, ref_s2,
                        "scenario={name} mode={mode:?} dyn={declared_dynamic} manual={manual_calc} S2 (Undo) mismatch vs Entry::Tx"
                    );
                    assert_eq!(
                        s3, ref_s3,
                        "scenario={name} mode={mode:?} dyn={declared_dynamic} manual={manual_calc} S3 (Redo) mismatch vs Entry::Tx"
                    );
                }
            }
        }
    }
}

/// 4) 纯样式编辑落在溢出尾格时，4 种历史引擎均满足：
/// - 锚点改写重算后（尾格显示值变化但仍为 SpillTail），Undo/Redo 正常回放且守卫收到空白作者输入；
/// - 协作对端写入同显示值字面量后，4 种引擎均识别真实冲突并跳过（保留对端字面量与样式）。
#[test]
fn ordinary_and_compressed_history_equivalence_on_spill_pure_style_edits_and_conflicts() {
    for declared_dynamic in [false, true] {
        for mode in HistoryMode::ALL {
            let mut wb = make_spill_workbook(declared_dynamic, false);
            let bold = bold_style(&mut wb);
            let mut history = UndoStack::new();

            match mode {
                HistoryMode::Tx => {
                    let tx = WorkbookTx::execute(
                        &mut wb,
                        TxIntent::from_cell_batch(0, vec![CellWrite::style(2, 0, bold)]),
                        (0, 2, 0),
                    )
                    .unwrap();
                    assert!(tx.collab_sync.cells.is_empty());
                    assert_eq!(tx.collab_sync.styles.len(), 1);
                    history.push_tx(tx);
                }
                HistoryMode::Cells => {
                    let before = undo::capture(&wb.sheets[0], 0, &[(2, 0)]);
                    wb.sheets[0].set_style(2, 0, bold);
                    let deltas = undo::finish(before, &wb.sheets[0]);
                    assert_eq!(deltas.len(), 1);
                    history.push(make_action("style_cells", deltas, (0, 2, 0)));
                }
                HistoryMode::CowSnapshot => {
                    let before = wb.sheets[0].clone();
                    wb.sheets[0].set_style(2, 0, bold);
                    history.push_cow_batch("style_cow_snap", 0, &before, &wb.sheets[0], (0, 2, 0));
                }
                HistoryMode::CowCompressedAction => {
                    let pad_count = COW_BATCH_THRESHOLD as u32 + 1;
                    let mut keys = vec![(2u32, 0u32)];
                    for r in 0..pad_count {
                        keys.push((r, 6));
                    }
                    let before = undo::capture(&wb.sheets[0], 0, &keys);
                    wb.sheets[0].set_style(2, 0, bold);
                    for r in 0..pad_count {
                        wb.sheets[0].set_style(r, 6, bold);
                    }
                    let deltas = undo::finish(before, &wb.sheets[0]);
                    assert!(deltas.len() > COW_BATCH_THRESHOLD);
                    history.push(make_action("style_cow_action", deltas, (0, 2, 0)));
                }
            }

            // 锚点改写并重算：A3 从 SpillTail(3.0) 变为 SpillTail(10.0)
            wb.sheets[0].set_with_dynamic_declaration(
                0,
                0,
                formula("=SEQUENCE(3,1,8)"),
                declared_dynamic,
            );
            recalc_all_force(&mut wb);
            assert_eq!(wb.sheets[0].value(2, 0), Value::Number(10.0));
            assert!(wb.sheets[0].input_state(2, 0).is_spill_tail());

            // Undo/Redo 必须忽略派生值变化，且向 guard 传递空白作者输入
            let undone = history
                .undo_workbook(&mut wb, |_, r, c, cell| {
                    if (r, c) == (2, 0) {
                        cell.is_blank()
                    } else {
                        true
                    }
                })
                .unwrap();
            assert_eq!(
                undone.skipped, 0,
                "mode={mode:?} dyn={declared_dynamic}: style undo on recalculated spill tail must succeed"
            );
            assert_eq!(wb.sheets[0].style_of(2, 0), 0);
            assert_eq!(wb.sheets[0].value(2, 0), Value::Number(10.0));
            assert!(wb.sheets[0].input_state(2, 0).is_spill_tail());

            let redone = history
                .redo_workbook(&mut wb, |_, r, c, cell| {
                    if (r, c) == (2, 0) {
                        cell.is_blank()
                    } else {
                        true
                    }
                })
                .unwrap();
            assert_eq!(
                redone.skipped, 0,
                "mode={mode:?} dyn={declared_dynamic}: style redo on recalculated spill tail must succeed"
            );
            assert_eq!(wb.sheets[0].style_of(2, 0), bold);
            assert_eq!(wb.sheets[0].value(2, 0), Value::Number(10.0));
            assert!(wb.sheets[0].input_state(2, 0).is_spill_tail());

            // 模拟对端在 A3 写入同显示值字面量 3.0：4 种历史引擎必须一致识别真实冲突并跳过 A3
            wb.sheets[0].set(2, 0, num(3.0));
            assert_eq!(wb.sheets[0].input_state(2, 0).origin, InputOrigin::Literal);
            let conflict_undo = history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
            assert_eq!(
                conflict_undo.skipped, 1,
                "mode={mode:?} dyn={declared_dynamic}: peer literal overwrite on spill tail must conflict on style undo"
            );
            assert_eq!(wb.sheets[0].style_of(2, 0), bold);
            assert_eq!(wb.sheets[0].authored_input(2, 0).as_deref(), Some(&num(3.0)));
        }
    }
}

/// 5) 反向冲突判定：用户曾把尾格覆盖为同显示值字面量 `Literal(2.0)`，若对端已删除该字面量并重算再生为 `SpillTail(2.0)`，
/// 4 种历史引擎在 Undo 时均必须识别归属冲突（不得把 `SpillTail(2.0)` 误判为 `Literal(2.0)`）。
#[test]
fn undo_conflict_rejects_regenerated_spill_tail_when_expecting_authored_literal() {
    for mode in HistoryMode::ALL {
        let mut wb = make_spill_workbook(true, false);
        let mut history = UndoStack::new();

        match mode {
            HistoryMode::Tx => {
                let tx = WorkbookTx::execute(
                    &mut wb,
                    TxIntent::from_cell_batch(0, vec![CellWrite::cell(1, 0, num(2.0))]),
                    (0, 1, 0),
                )
                .unwrap();
                history.push_tx(tx);
            }
            HistoryMode::Cells => {
                let before = undo::capture(&wb.sheets[0], 0, &[(1, 0)]);
                wb.sheets[0].set(1, 0, num(2.0));
                let deltas = undo::finish(before, &wb.sheets[0]);
                history.push(make_action("overwrite", deltas, (0, 1, 0)));
            }
            HistoryMode::CowSnapshot => {
                let before = wb.sheets[0].clone();
                wb.sheets[0].set(1, 0, num(2.0));
                history.push_cow_batch("overwrite_cow", 0, &before, &wb.sheets[0], (0, 1, 0));
            }
            HistoryMode::CowCompressedAction => {
                let pad_count = COW_BATCH_THRESHOLD as u32 + 1;
                let mut keys = vec![(1u32, 0u32)];
                for r in 0..pad_count {
                    keys.push((r, 7));
                }
                let before = undo::capture(&wb.sheets[0], 0, &keys);
                wb.sheets[0].set(1, 0, num(2.0));
                for r in 0..pad_count {
                    wb.sheets[0].set(r, 7, num(r as f64 + 1.0));
                }
                let deltas = undo::finish(before, &wb.sheets[0]);
                assert!(deltas.len() > COW_BATCH_THRESHOLD);
                history.push(make_action("overwrite_big", deltas, (0, 1, 0)));
            }
        }
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].input_state(1, 0).origin, InputOrigin::Literal);

        // 对端清空了 A2 并重算：A2 显示值仍是 2.0，但归属已经回到 SpillTail(2.0)
        wb.sheets[0].remove(1, 0);
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(2.0));
        assert_eq!(wb.sheets[0].input_state(1, 0).origin, InputOrigin::SpillTail);

        let undone = history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(
            undone.skipped, 1,
            "mode={mode:?}: regenerated SpillTail(2.0) must NOT satisfy expected Literal(2.0) on Undo"
        );
        assert_eq!(wb.sheets[0].input_state(1, 0).origin, InputOrigin::SpillTail);
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(2.0));
    }
}

/// 6) 压缩 `Entry::CowBatch`（`>16,384` Action 与 Snapshot）与 `Entry::Cells` 在带非零样式的溢出尾格覆盖/重做与样式冲突上的等价性。
#[test]
fn compressed_history_preserves_styled_spill_tail_redo_and_style_conflict_parity() {
    for mode in HistoryMode::ALL {
        // 6a. 非零样式（bold）尾格被覆盖 -> Undo -> 重算再生 -> Redo 必须成功
        let mut wb = make_spill_workbook(true, false);
        let bold = bold_style(&mut wb);
        let italic = italic_style(&mut wb);
        wb.sheets[0].set_style(1, 0, bold);

        let mut history = UndoStack::new();
        match mode {
            HistoryMode::Cells => {
                let before = undo::capture(&wb.sheets[0], 0, &[(1, 0)]);
                wb.sheets[0].set(1, 0, num(77.0));
                let deltas = undo::finish(before, &wb.sheets[0]);
                history.push(make_action("overwrite_styled", deltas, (0, 1, 0)));
            }
            HistoryMode::CowSnapshot => {
                let before = wb.sheets[0].clone();
                wb.sheets[0].set(1, 0, num(77.0));
                history.push_cow_batch("overwrite_styled_cow", 0, &before, &wb.sheets[0], (0, 1, 0));
            }
            HistoryMode::CowCompressedAction => {
                let pad_count = COW_BATCH_THRESHOLD as u32 + 1;
                let mut keys = vec![(1u32, 0u32)];
                for r in 0..pad_count {
                    keys.push((r, 8));
                }
                let before = undo::capture(&wb.sheets[0], 0, &keys);
                wb.sheets[0].set(1, 0, num(77.0));
                for r in 0..pad_count {
                    wb.sheets[0].set(r, 8, num(r as f64 + 1.0));
                }
                let deltas = undo::finish(before, &wb.sheets[0]);
                assert!(deltas.len() > COW_BATCH_THRESHOLD);
                history.push(make_action("overwrite_styled_big", deltas, (0, 1, 0)));
            }
            HistoryMode::Tx => {
                let batch = TxIntent::from_cell_batch(0, vec![CellWrite::cell(1, 0, num(77.0))]);
                history.push_tx(WorkbookTx::execute(&mut wb, batch, (0, 1, 0)).unwrap());
            }
        }

        let undone = history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(undone.skipped, 0);
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].input_state(1, 0).origin, InputOrigin::SpillTail);
        assert_eq!(wb.sheets[0].style_of(1, 0), bold);

        let redone = history.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(
            redone.skipped, 0,
            "mode={mode:?}: styled spill tail redo must succeed when style still matches"
        );
        assert_eq!(wb.sheets[0].input_state(1, 0).origin, InputOrigin::Literal);
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(77.0));

        // 6b. Undo 后若对端把该尾格样式改为 italic，再次 Redo 必须一致跳过（保护对端格式修改）
        let undone2 = history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(undone2.skipped, 0);
        recalc_all_force(&mut wb);
        wb.sheets[0].set_style(1, 0, italic);
        let redone2 = history.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(
            redone2.skipped, 1,
            "mode={mode:?}: peer style change on regenerated spill tail must conflict on redo"
        );
        assert_eq!(wb.sheets[0].input_state(1, 0).origin, InputOrigin::SpillTail);
        assert_eq!(wb.sheets[0].style_of(1, 0), italic);
    }
}

// #43. Format changes affect displayed precision, never ownership.
#[test]
fn displayed_precision_recomputes_each_spill_result_without_authoring_a_literal() {
    use sheetcore::formula::{deps::Deps, recalc_dirty};
    let dir = tempfile::tempdir().unwrap();
    for declared in [false, true] {
        for incremental in [false, true] {
            let path = dir
                .path()
                .join(format!("spill-precision-{declared}-{incremental}.xlsx"));
            let mut w = Workbook::new_blank();
            w.precision_as_displayed = true;
            let id = w.styles.intern(sheetcore::style::CellStyle {
                format: "0.00".into(),
                ..Default::default()
            });
            let s = w.sheet_mut(0);
            s.set_with_dynamic_declaration(0, 0, formula("=SEQUENCE(2)/3"), declared);
            s.set(0, 1, formula("=A2*100"));
            s.set(0, 2, num(2. / 3.));
            recalc_all_force(&mut w);
            let verify = |wb: &Workbook, expected: f64| {
                let sh = wb.sheet(0);
                assert!(sh.input_state(1, 0).is_spill_tail());
                assert!(sh.authored_input(1, 0).is_none());
                for (r, c, n) in [(0, 0, 1. / 3.), (1, 0, expected), (0, 1, expected * 100.)] {
                    let Value::Number(v) = sh.value(r, c) else {
                        panic!("cell {r} {c} {:?}", sh.value(r, c))
                    };
                    assert!((v - n).abs() < 1e-10, "expected {n}, got {v}");
                }
            };
            verify(&w, 2. / 3.);
            let deps = Deps::build(&w);
            let mut history = UndoStack::new();
            let tx = WorkbookTx::execute(
                &mut w,
                TxIntent::from_cell_batch(0, vec![CellWrite::style(1, 0, id)]),
                (0, 1, 0),
            )
            .unwrap();
            assert!(tx.collab_sync.cells.is_empty());
            assert!(tx.collab_sync.overwritten_spills.is_empty());
            history.push_tx(tx);
            if incremental {
                recalc_dirty(&mut w, &deps, &[(0, 1, 0)]);
            } else {
                recalc_all_force(&mut w);
            }
            verify(&w, 0.67);
            sheetcore::xlsx::save_atomic(&path, &w).unwrap();
            let mut reopened = sheetcore::xlsx::load(&path).unwrap();
            recalc_all_force(&mut reopened);
            verify(&reopened, 0.67);
            assert_eq!(
                history
                    .undo_workbook(&mut w, |_, _, _, _| true)
                    .unwrap()
                    .skipped,
                0
            );
            recalc_all_force(&mut w);
            verify(&w, 2. / 3.);
            assert_eq!(
                history
                    .redo_workbook(&mut w, |_, _, _, _| true)
                    .unwrap()
                    .skipped,
                0
            );
            recalc_all_force(&mut w);
            verify(&w, 0.67);
            w.sheet_mut(0).set(1, 0, num(0.67));
            w.sheet_mut(0).set_style(0, 2, id);
            recalc_all_force(&mut w);
            assert_eq!(w.sheet(0).value(0, 2), Value::Number(0.67));
            assert!(is_cached_spill_error(&w.sheet(0).value(0, 0)));
            assert_eq!(w.sheet(0).input_state(1, 0).origin, InputOrigin::Literal);
        }
    }
}

// #493. Preserve only protected rows, including at 64-bit word and page edges.
#[test]
fn sparse_clear_protects_the_derived_mask_without_hiding_authored_cells() {
    let mut w = Workbook::new_blank();
    let sh = w.sheet_mut(0);
    sh.set(0, 0, formula("=SEQUENCE(520)"));
    for i in 0..520 {
        sh.set(i, 1, num(i as f64 + 1.));
    }
    recalc_all_force(&mut w);
    let sh = w.sheet_mut(0);
    assert!(sh.input_state(519, 0).is_spill_tail());
    let old = sh.cell_version().clone();
    assert_eq!(sh.clear_inputs_in_rects(&[(519, 0, 1, 0)]), 0);
    assert_eq!(sh.cell_version(), &old);
    for i in (0..520).filter(|&i| i == 63 || i == 192 || (256..=319).contains(&i) || i == 511) {
        sh.set(i, 0, num(-5.));
    }
    assert_eq!(sh.clear_inputs_in_rects(&[(256, 1, 511, 0), (75, 0, 1, 0), (170, 0, 400, 0)]), 256 + 67);
    for i in 1..520 {
        let cleared = i == 63 || i == 192 || (256..=319).contains(&i) || i == 511;
        assert_eq!(sh.input_state(i, 0).is_spill_tail(), !cleared, "row {i}");
        assert_eq!(sh.value(i, 0), if cleared { Value::Empty } else { Value::Number(i as f64 + 1.) });
        assert_eq!(sh.value(i, 1), if (256..=511).contains(&i) { Value::Empty } else { Value::Number(i as f64 + 1.) });
    }
    sh.set(1, 0, num(45.));
    assert_eq!(sh.clear_inputs_in_rects(&[(2, 0, 33, 0), (0, 0, 0, 0)]), 1);
    assert_eq!(sh.value(1, 0), Value::Number(45.));
    assert!(sh.spilled.is_empty() && sh.spill_shapes.is_empty());
    assert_eq!(sh.len(), 520 - 256 + 1);
    assert_eq!(sh.formula_count(), 0);
}

#[test]
fn a_retiring_array_without_its_formula_cannot_reclassify_written_values_as_cached_results() {
    use sheetcore::CellRef;
    for warm in [false, true] {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.set(0, 2, formula("=SEQUENCE(2)"));
        sh.arrays.push((CellRef::new(0, 2), (0, 2, 1, 2)));
        if warm {
            recalc_all_force(&mut wb);
            assert!(wb.sheet(0).input_state(1, 2).is_spill_tail());
        }
        // Gen 6 delivers cell inputs before the separate array registry update.
        wb.sheet_mut(0).set(0, 2, num(7.));
        wb.sheet_mut(0).set(1, 2, num(8.));
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(1, 2), Value::Number(8.), "warm={warm}");
        assert!(!wb.sheet(0).input_state(1, 2).is_spill_tail());
        let plan = undo::ArrayEdit::plan_overwrite(0, wb.sheet(0), &[], &[(0, 2, 1, 2)])
            .unwrap().unwrap();
        plan.install(wb.sheet_mut(0));
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(1, 2), Value::Number(8.));
    }
}

#[test]
fn a_fixed_array_plan_counts_holes_moves_and_untouched_arrays_independently() {
    use sheetcore::{CellRef, undo::ArrayEdit};
    let mut w = Workbook::new_blank();
    let sh = w.sheet_mut(0);
    let fixed = (CellRef::new(0, 0), (0, 0, 2, 0));
    let other = (CellRef::new(7, 4), (7, 4, 8, 4));
    sh.arrays = vec![fixed, other];
    sh.set(0, 0, formula("=SEQUENCE(3)"));
    sh.set(7, 4, formula("=SEQUENCE(2)"));
    recalc_all_force(&mut w);
    let sh = w.sheet_mut(0);
    assert!(ArrayEdit::plan_overwrite(0, sh, &[(0, 0)], &[(2, 0, 2, 0)]).is_err());
    assert!(ArrayEdit::plan_move(0, sh, (0, 0, 1, 0), (1, 0, 2, 0)).is_err());
    assert!(ArrayEdit::plan_move(0, sh, fixed.1, (5, 4, 7, 4)).is_err());
    let edit = ArrayEdit::plan_move(0, sh, fixed.1, (1, 0, 3, 0)).unwrap().unwrap();
    assert_eq!(edit.after, [(CellRef::new(1, 0), (1, 0, 3, 0)), other]);
    let edit = ArrayEdit::plan_overwrite(0, sh, &[(1, 0)], &[(0, 0, 0, 0), (2, 0, 2, 0)]).unwrap().unwrap();
    sh.set(0, 0, num(1.));
    sh.set(2, 0, num(3.));
    edit.install(sh);
    assert_eq!(sh.arrays, [other]);
    assert_eq!(sh.value(1, 0), Value::Empty);
    assert_eq!(sh.value(2, 0), Value::Number(3.));
    assert!(sh.input_state(2, 0).is_literal());
    assert!(!sh.spill_shapes.contains_key(&fixed.0));
    assert_eq!(sh.value(8, 4), Value::Number(2.));
    assert!(sh.input_state(8, 4).is_spill_tail());
}

// #365 / #464. Native image metadata must follow the exact accepted delta,
// even if another edit keeps the error text or the history becomes compact.
#[test]
fn native_cell_bindings_replay_only_for_the_accepted_cell_deltas() {
    use sheetcore::{CellRef, formula::ErrKind};
    let error = || Cell { value: Value::Error(ErrKind::Value), formula: None };
    for count in [2, COW_BATCH_THRESHOLD as u32 + 1] {
        for replacement in ["error", "image", "same-on-redo", "clean"] {
            let mut w = Workbook::new_blank();
            let mut h = UndoStack::new();
            let sh = w.sheet_mut(0);
            let k = CellRef::new(0, 0);
            let next = CellRef::new(1, 0);
            let mut writes = Vec::new();
            for row in 0..count {
                sh.set(row, 0, error());
                if row < 2 {
                    sh.rich_vm.insert(CellRef::new(row, 0), 10 + row);
                }
                writes.push(CellWrite::cell(row, 0, Cell::default()));
            }
            let tx = WorkbookTx::execute(
                &mut w, TxIntent::from_cell_batch(0, writes), (0, 0, 0),
            ).unwrap();
            h.push_tx(tx);
            let sh = w.sheet_mut(0);
            assert!(sh.rich_vm.is_empty());
            let skip = matches!(replacement, "error" | "image");
            if skip {
                sh.set(0, 0, error());
                assert!(sh.rich_vm.is_empty());
                if replacement == "image" { sh.rich_vm.insert(k, 99); }
            }
            let undo = h.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
            assert_eq!(undo.skipped, usize::from(skip), "{count} {replacement}");
            let sh = w.sheet_mut(0);
            assert_eq!(sh.rich_vm.get(&next), Some(&11));
            let expected = match replacement { "image" => Some(99), "error" => None, _ => Some(10) };
            assert_eq!(sh.rich_vm.get(&k).copied(), expected);
            if replacement == "same-on-redo" {
                sh.rich_vm.insert(k, 98);
            }
            let redo = h.redo_workbook(&mut w, |_, _, _, _| true).unwrap();
            assert_eq!(redo.skipped, usize::from(replacement == "same-on-redo"), "{count} {replacement}");
            let sh = w.sheet(0);
            assert!(!sh.rich_vm.contains_key(&next));
            assert_eq!(sh.value(1, 0), Value::Empty);
            assert_eq!(sh.rich_vm.get(&k).copied(),
                match replacement { "image" => Some(99), "same-on-redo" => Some(98), _ => None });
            assert_eq!(sh.value(0, 0), if replacement == "clean" { Value::Empty } else { error().value });
        }
    }
}

#[test]
fn array_history_preserves_manual_results_and_unrelated_owners_across_compression() {
    use sheetcore::CellRef;
    // A and C are different owners. C remains live, and E is another dynamic
    // owner, so "there are still spill_shapes" cannot decide whether A owns A2.
    let watch = [
        (0, 0),
        (1, 0),
        (2, 0),
        (0, 2),
        (1, 2),
        (2, 2),
        (0, 4),
        (1, 4),
        (2, 4),
    ];
    for (fixed, manual, count, reverse) in [
        (true, true, 3, false),
        (false, true, 3, false),
        (false, false, 3, true),
        (true, true, COW_BATCH_THRESHOLD, false),
        (true, true, COW_BATCH_THRESHOLD + 1, false),
        (false, false, COW_BATCH_THRESHOLD + 1, false),
    ] {
        let mut w = Workbook::new_blank();
        let style = bold_style(&mut w);
        let s = w.sheet_mut(0);
        for r in 0..3 {
            s.set(r, 3, num(f64::from(r + 1)));
        }
        if fixed {
            s.set(0, 0, formula("=$D$1:$D$3*2"));
            s.arrays.push((CellRef::new(0, 0), (0, 0, 2, 0)));
        } else {
            s.set_with_dynamic_declaration(0, 0, formula("=SEQUENCE(3)"), true);
        }
        s.set(0, 2, formula("=$D$1:$D$3*10"));
        s.arrays.push((CellRef::new(0, 2), (0, 2, 2, 2)));
        s.set(0, 4, formula("=SEQUENCE(3,1,20)"));
        s.set_style(1, 0, style);
        recalc_all_force(&mut w);
        w.calc_manual = manual;
        let before = snapshot_semantics(w.sheet(0), &watch);
        let arrays = w.sheet(0).arrays.clone();
        for c in [0, 2, 4] {
            assert!(w.sheet(0).input_state(1, c).is_spill_tail());
        }
        let mut writes: Vec<_> = (0..3).map(|r| CellWrite::cell(r, 0, num(97.))).collect();
        if reverse {
            writes.reverse();
        }
        writes.extend((0..(count - 3) as u32).map(|r| CellWrite::cell(r, 8, num(71.))));
        let mut h = UndoStack::new();
        let tx =
            WorkbookTx::execute(&mut w, TxIntent::from_cell_batch(0, writes), (0, 0, 0)).unwrap();
        assert_ne!(h.push_tx(tx), 0);
        assert_eq!(
            h.top_cow_batch_recalc_keys(count).is_some(),
            count > COW_BATCH_THRESHOLD
        );
        if !manual {
            recalc_all_force(&mut w);
        }
        let after = snapshot_semantics(w.sheet(0), &watch);
        let remaining = [(CellRef::new(0, 2), (0, 2, 2, 2))];
        assert_eq!(w.sheet(0).arrays, remaining);
        assert_eq!(after[3..], before[3..]);
        for r in 0..3 {
            assert_eq!(w.sheet(0).value(r, 0), Value::Number(97.));
            assert!(w.sheet(0).input_state(r, 0).is_literal());
        }
        let result = h.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
        assert_eq!(result.skipped, 0);
        assert_eq!(h.depth(), (0, 1));
        if !manual {
            recalc_all_force(&mut w);
        }
        assert_eq!(w.sheet(0).arrays.len(), arrays.len());
        assert!(arrays.iter().all(|a| w.sheet(0).arrays.contains(a)));
        assert_eq!(
            snapshot_semantics(w.sheet(0), &watch),
            before,
            "undo fixed={fixed} manual={manual} count={count}"
        );
        assert_eq!(w.sheet(0).value(0, 8), Value::Empty);
        let result = h.redo_workbook(&mut w, |_, _, _, _| true).unwrap();
        assert_eq!(
            result.skipped, 0,
            "redo fixed={fixed} manual={manual} count={count}"
        );
        assert_eq!(h.depth(), (1, 0));
        if !manual {
            recalc_all_force(&mut w);
        }
        assert_eq!(snapshot_semantics(w.sheet(0), &watch), after);
        assert_eq!(w.sheet(0).arrays, remaining);
        if count > 3 {
            assert_eq!(w.sheet(0).value((count - 4) as u32, 8), Value::Number(71.));
        }
    }
}

#[test]
fn array_history_checks_the_whole_dynamic_group_before_redo_mutates_its_anchor() {
    let coords = [(0, 0), (1, 0), (2, 0)];
    for declared in [false, true] {
        for conflict in ["none", "same-number", "reject-tail"] {
            let mut w = make_spill_workbook(declared, false);
            let mut h = UndoStack::new();
            let writes = (0..3).map(|r| CellWrite::cell(r, 0, num(97.))).collect();
            h.push_tx(
                WorkbookTx::execute(&mut w, TxIntent::from_cell_batch(0, writes), (0, 0, 0))
                    .unwrap(),
            );
            assert_eq!(
                h.undo_workbook(&mut w, |_, _, _, _| true).unwrap().skipped,
                0
            );
            recalc_all_force(&mut w);
            assert!(w.sheet(0).input_state(1, 0).is_spill_tail());
            if conflict == "same-number" {
                // Another write already owns A2. No recalc or second local undo record.
                w.sheet_mut(0).set(1, 0, num(2.));
                assert!(w.sheet(0).input_state(1, 0).is_literal());
            }
            let prior = snapshot_semantics(w.sheet(0), &coords);
            let entry = h.top_redo_id().unwrap();
            let result = h.redo_workbook(&mut w, |_,r,c,_| conflict != "reject-tail" || (r,c) != (2,0));
            if conflict != "none" {
                assert!(
                    result
                        .as_ref()
                        .is_none_or(|r| r.skipped != 0 && r.touched.is_empty())
                );
                assert_eq!(snapshot_semantics(w.sheet(0), &coords), prior);
                assert_eq!(h.depth(), (0, 1));
                assert_eq!(h.top_redo_id(), Some(entry));
            } else {
                assert_eq!(result.unwrap().skipped, 0);
                assert_eq!(h.depth(), (1, 0));
                for r in 0..3 {
                    assert!(w.sheet(0).input_state(r, 0).is_literal());
                    assert_eq!(w.sheet(0).value(r, 0), Value::Number(97.));
                }
            }
        }
    }
}

#[test]
fn undo_of_one_fixed_array_does_not_rewind_a_recomputed_neighbor() {
    use sheetcore::CellRef;
    let mut w = Workbook::new_blank();
    let s = w.sheet_mut(0);
    s.set(0, 0, formula("=SEQUENCE(3)"));
    s.set(0, 2, formula("=SEQUENCE(3)*$F$1"));
    s.set(0, 5, num(10.));
    for c in [0, 2] {
        s.arrays.push((CellRef::new(0, c), (0, c, 2, c)));
    }
    recalc_all_force(&mut w);
    assert_eq!(w.sheet(0).value(2, 2), Value::Number(30.));
    w.calc_manual = true;
    let mut h = UndoStack::new();
    let writes = (0..3).map(|r| CellWrite::cell(r, 0, num(97.))).collect();
    h.push_tx(
        WorkbookTx::execute(&mut w, TxIntent::from_cell_batch(0, writes), (0, 0, 0)).unwrap(),
    );
    // Independent update to F1 followed by an explicit F9 before invoking Undo.
    // This intentionally simulates the state, not a second client.
    w.sheet_mut(0).set(0, 5, num(20.));
    recalc_all_force(&mut w);
    assert_eq!(w.sheet(0).value(2, 2), Value::Number(60.));
    let watch = [(0, 2), (1, 2), (2, 2), (0, 5)];
    let current = snapshot_semantics(w.sheet(0), &watch);
    for redo in [false, true] {
        let r = if redo {
            h.redo_workbook(&mut w, |_, _, _, _| true)
        } else {
            h.undo_workbook(&mut w, |_, _, _, _| true)
        }
        .unwrap();
        assert_eq!(r.skipped, 0);
        assert_eq!(snapshot_semantics(w.sheet(0), &watch), current);
        assert_eq!(
            [0, 1, 2].map(|row| w.sheet(0).value(row, 0)),
            (if redo { [97.; 3] } else { [1., 2., 3.] }).map(Value::Number)
        );
        assert_eq!(w.sheet(0).input_state(1, 0).is_spill_tail(), !redo);
        assert!(w.calc_manual);
    }
}

#[test]
fn complete_spill_replay_checks_changed_anchor_shape_declaration_and_other_inputs() {
    use sheetcore::CellRef;
    let a1 = CellRef::new(0, 0);
    let watch = [(0, 0), (1, 0), (2, 0), (0, 3), (0, 8)];
    for n in [4_usize, COW_BATCH_THRESHOLD + 1] {
        for conflict in ["anchor", "shape", "declaration", "tail", "other"] {
            let mut w = Workbook::new_blank();
            let s = w.sheet_mut(0);
            s.set(0, 3, num(3.));
            s.set(0, 0, formula("=SEQUENCE(D1)"));
            recalc_all_force(&mut w);
            w.calc_manual = true;
            let mut h = UndoStack::new();
            let mut writes = vec![
                CellWrite::cell(0, 0, num(97.)),
                // Literal and cache have identical numbers. Both must still
                // switch ownership, even after the anchor clears its tails.
                CellWrite::cell(1, 0, num(2.)),
                CellWrite::cell(2, 0, num(3.)),
            ];
            writes.extend((0..(n - 3) as u32).map(|r| CellWrite::cell(r, 8, num(71.))));
            let intent = TxIntent::from_cell_batch(0, writes);
            let tx = WorkbookTx::execute(&mut w, intent, (0, 0, 0)).unwrap();
            assert_eq!(tx.collab_sync.overwritten_spills, [(0, 1, 0), (0, 2, 0)]);
            assert!(tx.collab_sync.wire_invariants_hold());
            let entry = h.push_tx(tx);
            assert_ne!(entry, 0);
            assert_eq!(
                h.top_cow_batch_recalc_keys(n).is_some(),
                n > COW_BATCH_THRESHOLD
            );
            assert_eq!(
                h.undo_workbook(&mut w, |_, _, _, _| true).unwrap().skipped,
                0
            );
            assert_eq!(w.sheet(0).spill_shapes.get(&a1), Some(&(3, 1)));
            for r in 1..3 {
                assert!(w.sheet(0).input_state(r, 0).is_spill_tail());
            }
            match conflict {
                "anchor" => {
                    w.sheet_mut(0).set(0, 0, formula("=SEQUENCE(3,1,20)"));
                    recalc_all_force(&mut w);
                }
                "shape" => {
                    w.sheet_mut(0).set(0, 3, num(2.));
                    recalc_all_force(&mut w);
                    assert_eq!(w.sheet(0).spill_shapes.get(&a1), Some(&(2, 1)));
                }
                "declaration" => {
                    w.sheet_mut(0).set_dynamic_formula_declaration(0, 0, true);
                    assert!(w.sheet(0).input_state(0, 0).declared_dynamic);
                }
                "tail" => w.sheet_mut(0).set(1, 0, num(2.)),
                "other" => w.sheet_mut(0).set(0, 8, num(39.)),
                _ => unreachable!(),
            }
            let before = snapshot_semantics(w.sheet(0), &watch);
            let shape = w.sheet(0).spill_shapes.get(&a1).copied();
            let result = h.redo_workbook(&mut w, |_, _, _, _| true);
            if conflict == "other" {
                assert_eq!(result.unwrap().skipped, 1);
                assert_eq!(w.sheet(0).value(0, 8), Value::Number(39.));
                assert_eq!(w.sheet(0).value(0, 0), Value::Number(97.));
                for r in 1..3 {
                    assert!(w.sheet(0).input_state(r, 0).is_literal());
                    assert_eq!(w.sheet(0).value(r, 0), Value::Number(f64::from(r + 1)));
                }
                assert_eq!(w.sheet(0).spill_shapes.get(&a1), None);
                assert_eq!(h.depth(), (1, 0));
            } else {
                assert!(
                    result
                        .as_ref()
                        .is_none_or(|r| r.skipped > 0 && r.touched.is_empty())
                );
                assert_eq!(
                    snapshot_semantics(w.sheet(0), &watch),
                    before,
                    "{n}/{conflict}"
                );
                assert_eq!(w.sheet(0).spill_shapes.get(&a1).copied(), shape);
                assert_eq!(h.top_redo_id(), Some(entry));
                assert_eq!(h.depth(), (0, 1));
            }
            assert!(w.calc_manual);
        }
    }
}

#[test]
fn spill_group_denial_does_not_publish_an_earlier_sheet_or_consume_the_entry() {
    use sheetcore::tx::CellBatchIntent;
    for pad in [0_usize, COW_BATCH_THRESHOLD] {
        for deny_redo in [false, true] {
            let mut w = Workbook::new_blank();
            w.sheets.push(Sheet::new("Owner"));
            w.sheet_mut(1).set(0, 0, formula("=SEQUENCE(3)"));
            recalc_all_force(&mut w);
            w.calc_manual = true;
            let owner =
                CellBatchIntent::new(1, (0..3).map(|r| CellWrite::cell(r, 0, num(97.))).collect());
            let other = CellBatchIntent::new(
                0,
                (0..=(pad as u32))
                    .map(|r| CellWrite::cell(r, 8, num(71.)))
                    .collect(),
            );
            // Undo visits sheets in reverse, Redo visits them forwards.
            let batches = if deny_redo {
                vec![other, owner]
            } else {
                vec![owner, other]
            };
            let tx =
                WorkbookTx::execute_cell_batches(&mut w, batches, "two sheets".into(), (1, 0, 0))
                    .unwrap();
            assert_eq!(tx.collab_sync.overwritten_spills, [(1, 1, 0), (1, 2, 0)]);
            let mut h = UndoStack::new();
            let id = h.push_tx(tx);
            assert_eq!(h.top_cow_batch_recalc_keys(pad + 4).is_some(), pad > 0);
            if deny_redo {
                assert_eq!(
                    h.undo_workbook(&mut w, |_, _, _, _| true).unwrap().skipped,
                    0
                );
                recalc_all_force(&mut w);
            }
            let sheet0 = snapshot_semantics(w.sheet(0), &[(0, 8), (pad as u32, 8)]);
            let sheet1 = snapshot_semantics(w.sheet(1), &[(0, 0), (1, 0), (2, 0)]);
            let depth = h.depth();
            let reject = |si: usize, r: u32, c: u32, _: &Cell| (si, r, c) != (1, 2, 0);
            let refused = if deny_redo {
                h.redo_workbook(&mut w, reject)
            } else {
                h.undo_workbook(&mut w, reject)
            };
            assert!(
                refused
                    .as_ref()
                    .is_none_or(|r| r.skipped > 0 && r.touched.is_empty())
            );
            assert_eq!(h.depth(), depth);
            assert_eq!(
                if deny_redo {
                    h.top_redo_id()
                } else {
                    h.top_undo_id()
                },
                Some(id)
            );
            assert_eq!(
                snapshot_semantics(w.sheet(0), &[(0, 8), (pad as u32, 8)]),
                sheet0
            );
            assert_eq!(
                snapshot_semantics(w.sheet(1), &[(0, 0), (1, 0), (2, 0)]),
                sheet1
            );
            let mut seen = [0usize; 3];
            let mut accept = |si: usize, r: u32, _: u32, _: &Cell| {
                if si == 1 {
                    seen[r as usize] += 1;
                }
                true
            };
            let accepted = if deny_redo {
                h.redo_workbook(&mut w, &mut accept)
            } else {
                h.undo_workbook(&mut w, &mut accept)
            }
            .unwrap();
            assert_eq!(accepted.skipped, 0);
            assert_eq!(
                seen, [1; 3],
                "a preview must not re-enter the owner's guard"
            );
            assert_eq!(
                w.sheet(0).value(0, 8),
                if deny_redo {
                    Value::Number(71.)
                } else {
                    Value::Empty
                }
            );
            assert_eq!(
                [0, 1, 2].map(|r| w.sheet(1).value(r, 0)),
                (if deny_redo { [97.; 3] } else { [1., 2., 3.] }).map(Value::Number)
            );
            assert_eq!(w.sheet(1).input_state(1, 0).is_spill_tail(), !deny_redo);
        }
    }
}

#[test]
fn overlapping_array_snapshots_restore_shared_tails_only_when_the_owner_moved() {
    use sheetcore::CellRef;
    let watch = [(0, 0), (1, 0), (2, 0), (3, 0)];
    for fixed in [false, true] {
        for (source, target) in [(0u32, 1u32), (1, 0)] {
            for (expr, diverged) in [
                ("=SEQUENCE(3)", false),
                ("=SEQUENCE(3)", true),
                ("=SEQUENCE(3)*0+5", true),
            ] {
                let mut w = Workbook::new_blank();
                let bold = bold_style(&mut w);
                let s = w.sheet_mut(0);
                s.set(source, 0, formula(expr));
                if fixed {
                    s.arrays
                        .push((CellRef::new(source, 0), (source, 0, source + 2, 0)));
                }
                s.set_style(2, 0, bold);
                s.set(0, 2, formula("=SEQUENCE(3,1,F1)"));
                s.set(0, 5, num(11.));
                recalc_all_force(&mut w);
                let old = w.sheet(0).clone();
                let initial = snapshot_semantics(&old, &watch);
                let edit = undo::ArrayEdit::plan_move(
                    0,
                    &old,
                    (source, 0, source + 2, 0),
                    (target, 0, target + 2, 0),
                )
                .unwrap();
                assert_eq!(edit.is_some(), fixed);
                if let Some(edit) = edit {
                    edit.install(w.sheet_mut(0));
                }
                w.sheet_mut(0).set(source, 0, Cell::default());
                w.sheet_mut(0).set(target, 0, formula(expr));
                recalc_all_force(&mut w);
                let moved = snapshot_semantics(w.sheet(0), &watch);
                for s in [&old, w.sheet(0)] {
                    assert!(s.input_state(2, 0).is_spill_tail());
                    assert_eq!(s.style_of(2, 0), bold);
                }
                let mut h = UndoStack::new();
                h.push_cow_batch("move snapshot", 0, &old, w.sheet(0), (0, source, 0));
                let id = h.top_undo_id().unwrap();
                let mask = h.top_cow_batch_recalc_keys(8).unwrap();
                // A3 is a generated value on both sides, but now has a different owner.
                assert!(mask.contains(&(0, 2, 0)), "{source}->{target}, {expr}");
                assert!(!mask.iter().any(|&(_, _, col)| col == 2));
                w.calc_manual = true;
                if diverged {
                    // Force selective replay. Preserving the current C tails proves
                    // that undo is not just substituting the entire old sheet.
                    w.sheet_mut(0).set(0, 5, num(33.));
                    recalc_all_force(&mut w);
                }
                let independent = snapshot_semantics(w.sheet(0), &[(0, 2), (1, 2), (2, 2), (0, 5)]);
                let denied = h.undo_workbook(&mut w, |_, r, c, _| (r, c) != (2, 0));
                assert!(
                    denied
                        .as_ref()
                        .is_none_or(|a| a.skipped > 0 && a.touched.is_empty())
                );
                assert_eq!(h.top_undo_id(), Some(id));
                assert_eq!(snapshot_semantics(w.sheet(0), &watch), moved);
                for redo in [false, true] {
                    let outcome = if redo {
                        h.redo_workbook(&mut w, |_, _, _, _| true)
                    } else {
                        h.undo_workbook(&mut w, |_, _, _, _| true)
                    }
                    .unwrap();
                    assert_eq!(outcome.skipped, 0);
                    let anchor = if redo { target } else { source };
                    let s = w.sheet(0);
                    assert_eq!(s.spill_shapes.get(&CellRef::new(anchor, 0)), Some(&(3, 1)));
                    assert!(!s.spill_shapes.contains_key(&CellRef::new(1 - anchor, 0)));
                    assert_eq!(
                        s.arrays
                            .contains(&(CellRef::new(anchor, 0), (anchor, 0, anchor + 2, 0))),
                        fixed
                    );
                    assert_eq!(s.arrays.len(), usize::from(fixed));
                    assert_eq!(
                        &snapshot_semantics(s, &watch),
                        if redo { &moved } else { &initial },
                        "fixed={fixed}, from={source}, redo={redo}, slow={diverged}"
                    );
                    assert_eq!(
                        snapshot_semantics(s, &[(0, 2), (1, 2), (2, 2), (0, 5)]),
                        independent
                    );
                    assert!(w.calc_manual); // No forced recalc after either replay.
                }
            }
        }
    }
}

#[test]
fn projected_formula_paste_clears_existing_tail_blockers_and_values_only_stays_literal() {
    use sheetcore::tx::{PasteCellWrite, PasteRichWrite, SheetPasteIntent};
    for declared in [false, true] {
        for values_only in [false, true] {
            let mut w = make_spill_workbook(declared, false);
            w.sheet_mut(0).set(1, 2, num(81.));
            let coords = [(0, 2), (1, 2), (2, 2)];
            let old = snapshot_semantics(w.sheet(0), &coords);
            let mut paste = SheetPasteIntent::new(0);
            for r in 0..3 {
                // This is a contract on the INPUT to WorkbookTx. The application
                // must have classified this as a whole-group formula paste.
                let cell = if values_only {
                    num(f64::from(r + 1))
                } else {
                    w.sheet(0)
                        .authored_input(r, 0)
                        .map(|v| v.into_owned())
                        .unwrap_or_default()
                };
                paste.writes.push(PasteCellWrite {
                    row: r,
                    col: 2,
                    cell: Some(cell),
                    dynamic: (!values_only && declared && r == 0).then_some(true),
                    style: None,
                    rich: PasteRichWrite::Clear,
                });
            }
            let tx = WorkbookTx::execute(&mut w, TxIntent::SheetPaste(Box::new(paste)), (0, 0, 2))
                .unwrap();
            let mut h = UndoStack::new();
            assert_ne!(h.push_tx(tx), 0);
            for step in [0, 1, 2] {
                if step == 1 {
                    assert_eq!(
                        h.undo_workbook(&mut w, |_, _, _, _| true).unwrap().skipped,
                        0
                    );
                } else if step == 2 {
                    assert_eq!(
                        h.redo_workbook(&mut w, |_, _, _, _| true).unwrap().skipped,
                        0
                    );
                }
                recalc_all_force(&mut w);
                let s = w.sheet(0);
                if step == 1 {
                    assert_eq!(snapshot_semantics(s, &coords), old);
                } else {
                    assert_eq!(s.formula_of(0, 2).is_some(), !values_only);
                    assert_eq!(
                        s.input_state(0, 2).declared_dynamic,
                        !values_only && declared
                    );
                    for r in 0..3 {
                        assert_eq!(s.value(r, 2), Value::Number(f64::from(r + 1)));
                        assert_eq!(s.input_state(r, 2).is_spill_tail(), !values_only && r > 0);
                        if values_only {
                            assert!(s.input_state(r, 2).is_literal());
                        }
                    }
                }
                assert!(s.input_state(1, 0).is_spill_tail());
                assert_eq!(s.value(1, 0), Value::Number(2.));
            }
        }
    }
}

#[test]
fn clipboard_spill_geometry_uses_copy_time_ownership_and_preserves_value_modes() {
    use sheetcore::{
        CellRef,
        transfer::{CellTransferPlan, CellTransferPolicy, CopiedSpills, SourceAxis,
            TransferOpKind::{CutMove, PasteAll, PasteValues, PasteFormats}},
    };
    let mut w = make_spill_workbook(false, true);
    let source = (0, 0, 2, 0);
    let plan = |op| CellTransferPlan::for_rect_transfer(
        CellTransferPolicy::for_op(op), 0, source, (1,2),
    ).unwrap();
    let original = CopiedSpills::capture(w.sheet(0), source, |_,_| true);
    let hidden = CopiedSpills::capture(w.sheet(0), source, |_,_| false);
    let single = CopiedSpills::capture(w.sheet(0), (1,0,1,0), |_,_| true);
    w.sheet_mut(0).set(1, 0, num(2.));
    assert!(w.sheet(0).input_state(1, 0).is_literal());
    let blocked = CopiedSpills::capture(w.sheet(0), source, |_, _| true);
    for clip in [&hidden, &single, &blocked] {
        assert!(
            clip.aligned_tail_clears(&plan(PasteAll))
                .unwrap()
                .is_empty()
        );
    }
    for op in [PasteAll, CutMove] {
        let targets = original.aligned_tail_clears(&plan(op)).unwrap();
        assert_eq!(targets.len(), 2);
        assert!(!targets.contains(&CellRef::new(1, 2)));
        assert!(targets.contains(&CellRef::new(2, 2)));
        assert!(targets.contains(&CellRef::new(3, 2)));
    }
    for op in [PasteValues, PasteFormats] {
        assert!(original.aligned_tail_clears(&plan(op)).unwrap().is_empty());
    }
    let mut gap = CellTransferPlan::for_rect_transfer(
        CellTransferPolicy::for_op(PasteAll),
        0,
        (0, 0, 1, 0),
        (1, 2),
    )
    .unwrap();
    gap.src_rows = SourceAxis::Explicit(vec![0, 2]);
    assert!(original.aligned_tail_clears(&gap).is_none());
    let mut rotated = plan(PasteAll);
    rotated.transpose = true;
    assert!(original.aligned_tail_clears(&rotated).is_none());
}

#[test]
fn paste_owner_replay_rejects_a_new_equal_literal_and_a_guarded_missing_delta() {
    use sheetcore::{
        CellRef,
        transfer::{CellTransferPlan, CellTransferPolicy, CopiedSpills, TransferOpKind},
    };
    let target = [(0, 2), (1, 2), (2, 2)];
    for fixed in [false, true] {
        let mut wb = make_spill_workbook(!fixed, true);
        if fixed {
            wb.sheet_mut(0)
                .arrays
                .push((CellRef::new(0, 0), (0, 0, 2, 0)));
            recalc_all_force(&mut wb);
        }
        wb.sheet_mut(0).set(1, 2, num(81.));
        let old = snapshot_semantics(wb.sheet(0), &target);
        let clip = CopiedSpills::capture(wb.sheet(0), (0, 0, 2, 0), |_, _| true);
        let plan = CellTransferPlan::for_rect_transfer(
            CellTransferPolicy::for_op(TransferOpKind::PasteAll),
            0,
            (0, 0, 2, 0),
            (0, 2),
        )
        .unwrap();
        let landed = clip.aligned(&plan).unwrap();
        assert!(!landed.is_empty());
        let mut edit = undo::ArrayEdit::plan_overwrite(0, wb.sheet(0), &target, &[]).unwrap();
        landed
            .add_copied_arrays(0, wb.sheet(0), &mut edit, false)
            .unwrap();
        assert_eq!(edit.is_some(), fixed);
        let before = vec![(0, undo::capture(wb.sheet(0), 0, &target))];
        let previous = undo::PasteResults::capture(&wb, &before);
        for &(row, col) in &target {
            let cell = wb.sheet(0).get(row, 0).unwrap().into_owned();
            wb.sheet_mut(0).set_with_dynamic_declaration(row, col, cell, !fixed && row == 0);
        }
        if let Some(array) = &edit { array.install(wb.sheet_mut(0)); }
        landed.bind_written_results(wb.sheet_mut(0));
        let pasted = snapshot_semantics(wb.sheet(0), &target);
        assert_eq!(pasted[1].display_value, Value::Number(2.));
        assert!(pasted[1].authored_input.is_none() && pasted[2].authored_input.is_none());
        let mut refs = undo::MoveReferences::default();
        refs.record_arrays(edit);
        refs.record_paste_results(previous, undo::PasteResults::capture(&wb, &before));
        let delta = undo::finish(before.into_iter().next().unwrap().1, wb.sheet(0));
        assert!(
            delta
                .iter()
                .any(|d| d.row == 1 && d.before == num(81.) && d.after.is_blank())
        );
        assert!(!delta.iter().any(|d| d.row == 2)); // generated on one side, empty on the other
        let mut stack = UndoStack::new();
        stack.push_with_move_references(make_action("paste owner", delta, (0, 0, 2)), None, refs);
        let id = stack.top_undo_id().unwrap();
        assert!(
            stack
                .undo_workbook(&mut wb, |_, r, c, _| (r, c) != (2, 2))
                .is_none()
        );
        assert_eq!(stack.top_undo_id(), Some(id));
        assert_eq!(snapshot_semantics(wb.sheet(0), &target), pasted);
        assert_eq!(
            stack
                .undo_workbook(&mut wb, |_, _, _, _| true)
                .unwrap()
                .skipped,
            0
        );
        assert_eq!(snapshot_semantics(wb.sheet(0), &target), old);
        let depth = stack.depth();
        wb.sheet_mut(0).set(2, 2, num(3.));
        assert!(stack.redo_workbook(&mut wb, |_, _, _, _| true).is_none());
        assert_eq!(stack.depth(), depth);
        assert_eq!(wb.sheet(0).value(1, 2), Value::Number(81.));
        assert!(wb.sheet(0).input_state(2, 2).is_literal());
        wb.sheet_mut(0).set(2, 2, Cell::default());
        assert_eq!(
            stack
                .redo_workbook(&mut wb, |_, _, _, _| true)
                .unwrap()
                .skipped,
            0
        );
        assert_eq!(snapshot_semantics(wb.sheet(0), &target), pasted);
        assert_eq!(wb.sheet(0).arrays.len(), if fixed { 2 } else { 0 });
    }
}

#[test]
fn tiled_fixed_copy_checks_the_final_shared_declaration_count_before_writing() {
    use sheetcore::{
        CellRef,
        transfer::{
            CellTransferPlan, CellTransferPolicy, CopiedSpills, MappedRows, TransferOpKind,
        },
    };
    let mut w = make_spill_workbook(false, false);
    w.sheet_mut(0)
        .arrays
        .push((CellRef::new(0, 0), (0, 0, 2, 0)));
    recalc_all_force(&mut w);
    let sh = w.sheet(0);
    let copied = CopiedSpills::capture(sh, (0, 0, 2, 0), |_, _| true);
    let mut plan = CellTransferPlan::for_rect_transfer(
        CellTransferPolicy::for_op(TransferOpKind::PasteAll),
        0,
        (0, 0, 2, 0),
        (0, 2),
    )
    .unwrap();
    for (n, shared, allowed) in [
        (9_999u32, true, true),
        (10_000, true, false),
        (10_000, false, true),
    ] {
        plan.repeat_rows = n;
        plan.dst_rows = MappedRows::contiguous(0, n * 3).unwrap();
        let groups = copied.aligned(&plan).unwrap();
        let mut edit = None;
        let outcome = groups.add_copied_arrays(0, sh, &mut edit, shared);
        assert_eq!(outcome.is_ok(), allowed);
        if allowed {
            let prepared = edit.unwrap();
            assert_eq!(prepared.after.len(), 1 + n as usize);
            assert!(
                prepared
                    .after
                    .contains(&(CellRef::new(3 * n - 3, 2), (3 * n - 3, 2, 3 * n - 1, 2)))
            );
        }
        assert_eq!(sh.arrays.len(), 1);
        assert_eq!(sh.value(0, 2), Value::Empty);
    }
}

#[test]
fn sparse_array_veto_matches_region_coverage_for_reverse_and_full_sheet_gestures() {
    use sheetcore::transfer::{RegionCoverage, region_coverage};
    use sheetcore::tx::partially_covers_legacy_array;
    use sheetcore::sync::{MAX_ROWS, MAX_COLS};
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    let last = (MAX_ROWS - 1, MAX_COLS - 1);
    assert!(!partially_covers_legacy_array(sh, (last.0, last.1, 0, 0)));
    let targets = [(2, 3, 4, 6), (5, 3, last.0, 3), (0, last.1, 0, last.1)];
    sh.arrays = targets.iter().map(|&rect| (sheetcore::CellRef::new(rect.0, rect.1), rect)).collect();
    for (rect, want) in [
        ((0, 0, 1, 6), false), ((2, 3, 4, 6), false), ((4, 6, 4, 6), true),
        ((2, 3, 5, 6), true), ((2, 3, last.0, 6), false), ((last.0, 3, last.0, 3), true),
        ((0, 0, last.0, last.1), false),
    ] {
        let (r, c, y, x) = rect;
        for gesture in [rect, (y, x, r, c), (r, x, y, c), (y, c, r, x)] {
            assert_eq!(partially_covers_legacy_array(sh, gesture), want, "{gesture:?}");
            assert_eq!(region_coverage(&targets, &[], &[gesture]).contains(&RegionCoverage::Partial), want);
            assert_eq!(region_coverage(&targets, &[], &[gesture, rect]).contains(&RegionCoverage::Partial), want);
        }
    }
}
