#![cfg(test)]
use super::*;

#[test]
fn m5p2b_341_cf_only_and_mixed_pastes_charge_both_snapshots_and_trim() {
    for mixed in [false, true] {
        let mut sh = crate::Sheet::new("Ledger");
        sh.cf.dxfs.push(Default::default());
        for row in 0..128 {
            sh.cf.blocks.push(crate::cf::CfBlock {
                ranges: vec![(row, 1, row, 1)],
                rules: vec![crate::cf::CfRule {
                    kind: crate::cf::CfKind::Expr {
                        formula: format!("=A{}>0", row + 1),
                        dxf: 0,
                    },
                    stop: false,
                    priority: row + 1,
                }],
                pivot: false,
            });
        }
        let mut history = UndoStack::new();
        let mut last_cost = 0;
        for i in 0..3 {
            let mut next = sh.clone();
            next.cf.blocks[i].rules[0].stop = true;
            if mixed {
                next.set(
                    0,
                    1,
                    crate::Cell {
                        value: crate::Value::Number(4. + i as f64),
                        formula: None,
                    },
                );
            }
            let batch = PreparedCowBatch::from_sheets_with_col_widths(
                "粘贴",
                0,
                &sh,
                &next,
                (0, 0, 1),
                0,
                vec![],
            )
            .unwrap();
            let (old, new) = batch.action.cf.as_ref().unwrap();
            let retained = estimate_cf_sheet_bytes(old) + estimate_cf_sheet_bytes(new);
            last_cost = batch.payload_bytes();
            eprintln!("mixed={mixed} retained={retained} billed={last_cost}");
            assert!(
                retained > 0 && last_cost >= retained,
                "mixed={mixed} retained={retained} billed={last_cost}"
            );
            history.push_prepared_cow_batch(batch);
            sh = next;
        }
        assert_eq!(history.done.len(), 3);
        history.trim_history(last_cost);
        assert_eq!(history.done.len(), 1);
        assert_eq!(history.total_payload_bytes(), last_cost);
    }
}

thread_local! { static SLOTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
pub(super) fn count_slots(n: usize) -> usize {
    SLOTS.with(|v| v.set(v.get() + n));
    n
}

#[test]
fn m5p2b_389_precompression_scales_with_hit_pages_in_both_orders() {
    let text = |s: &str| crate::Cell {
        value: crate::Value::text(s),
        formula: None,
    };
    let rows = COW_BATCH_THRESHOLD as u32 / 4;
    for by_column in [false, true] {
        for last in [rows, crate::sync::MAX_ROWS - 1] {
            let mut wb = crate::Workbook::new_blank();
            let mut deltas = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for (row, col) in (0..rows)
                .flat_map(|r| (0..4).map(move |c| (r, c)))
                .chain([(last, 0)])
            {
                seen.insert((row / crate::store::PAGE_ROWS, col));
                wb.sheets[0].set(row, col, text("old"));
                deltas.push(CellDelta {
                    sheet: 0,
                    row,
                    col,
                    before: text("old"),
                    after: text("new"),
                    before_style: 0,
                    after_style: 0,
                    dynamic: None,
                });
            }
            if by_column {
                deltas.sort_unstable_by_key(|d| (d.col, d.row));
            }
            let mut prepared = Action {
                label: "全部替换".into(),
                deltas,
                focus: (0, 0, 0),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                shapes: None,
                pictures: None,
                merges: None,
                refresh_sizes: None,
            }
            .prepare();
            SLOTS.with(|v| v.set(0));
            prepared.precompress_replacement_with_before(&wb);
            let slots = SLOTS.with(|v| v.get());
            let pc = prepared.2.as_ref().expect("expected compressed history");
            assert_eq!(pc.cow.cell_mask.len(), COW_BATCH_THRESHOLD + 1);
            assert!(pc.cow.cell_mask.iter().any(|p| (p.row, p.col) == (last, 0)));
            eprintln!(
                "by_column={by_column} last={last} slots={slots} hit_pages={}",
                seen.len()
            );
            assert!(
                (last != rows || slots > 0) && slots <= seen.len() * 4,
                "by_column={by_column} last={last} slots={slots} hit_pages={}",
                seen.len()
            );

            let mut live = wb.clone();
            for d in &prepared.0.deltas {
                live.sheets[0].set(d.row, d.col, d.after.clone());
            }
            let gap = (rows + crate::sync::MAX_ROWS) / 2;
            live.sheets[0].set(gap, 0, text("gap"));
            let mut history = UndoStack::new();
            history.push_prepared_replacement_with_notes(prepared, &wb, None);
            for redo in [false, true] {
                SLOTS.with(|v| v.set(0));
                let result = if redo {
                    history.redo_workbook(&mut live, |_, _, _, _| true)
                } else {
                    history.undo_workbook(&mut live, |_, _, _, _| true)
                }
                .unwrap();
                assert_eq!(result.skipped, 0);
                let restored = crate::Value::text(if redo { "new" } else { "old" });
                assert_eq!(live.sheet(0).value(last, 0), restored);
                assert_eq!(live.sheet(0).value(0, 3), restored);
                assert_eq!(live.sheet(0).value(gap, 0), crate::Value::text("gap"));
                let replay = SLOTS.with(|v| v.get());
                assert!(replay <= seen.len() * 2, "replay slots={replay}");
            }
        }
    }
}
