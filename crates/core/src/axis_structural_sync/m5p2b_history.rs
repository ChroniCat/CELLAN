#![cfg(test)]
use super::*;
use crate::{
    Cell, Value, Workbook,
    structural::Structural,
    subtotal::{SubFn, SubtotalOpts},
};

thread_local! {
    pub(super) static SPANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static EXPECTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn m5p2b_664_axis_undo_merges_short_and_long_height_runs_once() {
    for n in [128u32, 256] {
        for head in [0, 100] {
            for tail in [false, true] {
                let mut wb = Workbook::new_blank();
                let sh = wb.sheet_mut(0);
                for row in 0..head {
                    sh.set_manual_row_height(row, 45.);
                }
                for row in head..head + n {
                    sh.set_manual_row_height(row, 36. + (row % 2) as f32);
                }
                if tail {
                    sh.set_manual_row_height(head + n + 2, 60.);
                }
                let original = sh.rows.spans().to_vec();
                let p = AxisStructuralPatch::prepare(
                    &wb,
                    0,
                    Structural::DeleteRows { at: 0, n: head + n },
                )
                .unwrap();
                assert!(p.wire_valid());
                assert!(p.apply(&mut wb, true));
                SPANS.with(|v| v.set(0));
                assert!(p.apply(&mut wb, false));
                let visits = SPANS.with(|v| v.replace(0));
                assert_eq!(wb.sheet(0).rows.spans(), original.as_slice());
                eprintln!("n={n} head={head} tail={tail} span_visits={visits}");
                assert!(
                    visits > 0 && visits <= 12 * (original.len() + 1),
                    "n={n} head={head} tail={tail} span_visits={visits}"
                );
            }
        }
    }
    // 同一路径也处理列宽，保留两侧未覆盖片段并让 None 恢复默认尺寸。
    let mut axis = Workbook::new_blank().sheet(0).cols.clone();
    let default = axis.default_size();
    axis.set_many((0..10).map(|i| (i, 120.)));
    assert!(apply_axis_span_diffs(
        &mut axis,
        &[(2, 3, Some(42.)), (4, 7, None)]
    ));
    assert_eq!(
        (axis.size(1), axis.size(2), axis.size(7), axis.size(8)),
        (120., 42., default, 120.)
    );
}

#[test]
fn m5p2b_686_subtotal_checks_each_expected_cell_once_and_rejects_other_writes() {
    let cell = |value| Cell {
        value,
        formula: None,
    };
    for groups in [64u32, 128] {
        let mut w = Workbook::new_blank();
        let s = w.sheet_mut(0);
        s.set(0, 0, cell(Value::text("Group")));
        s.set(0, 1, cell(Value::text("Amount")));
        for i in 1..=groups {
            s.set(i, 0, cell(Value::Number(i as f64)));
            s.set(i, 1, cell(Value::Number(30.)));
        }
        let p = SubtotalPatch::prepare(
            &w,
            &SubtotalIntent::Apply {
                sheet: 0,
                region: (0, 0, groups, 1),
                key_col: 0,
                value_cols: vec![1],
                func: SubFn::Sum,
                opts: SubtotalOpts::default(),
            },
        )
        .unwrap();
        assert!(p.wire_valid() && p.apply_committed(&mut w, true));
        let total = p.written_cells.len();
        assert!(total >= groups as usize);
        BUILDS.with(|v| v.set(0));
        assert!(p.written_cells.iter().all(|c| p.in_inserted_rows(0, c.row)));
        assert!(!p.in_inserted_rows(1, p.written_cells[0].row));
        assert!(!p.in_inserted_rows(0, 1));
        let lookup_builds = BUILDS.with(|v| v.replace(0));
        EXPECTED.with(|v| v.set(0));
        assert!(p.matches(&w, false));
        let visits = EXPECTED.with(|v| v.replace(0));
        let mut conflict = w.clone();
        conflict
            .sheet_mut(0)
            .set(p.written_cells[0].row, 7, cell(Value::Number(125.)));
        assert!(!p.matches(&conflict, false));
        assert!(p.apply_committed(&mut w, false));
        assert_eq!(w.sheet(0).value(groups, 1), Value::Number(30.));
        eprintln!("groups={groups} builds={lookup_builds} inspected={visits} writes={total}");
        assert!(
            lookup_builds <= 1 && visits > 0 && visits <= 2 * total,
            "groups={groups} builds={lookup_builds} inspected={visits} writes={total}"
        );
    }
}
