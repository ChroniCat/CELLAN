#![cfg(test)]
use super::*;
use crate::{
    Cell, Value, Workbook,
    structural::{Structural, apply_structural_wb},
    undo::{UndoStack, estimate_dv_slice_bytes, snapshot_structure},
};

#[test]
fn m5p2b_382_validation_metadata_survives_pending_settlement_and_eviction() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(3.),
            formula: None,
        },
    );
    for row in 0..128 {
        wb.sheets[0].dv.push(crate::dv::DataValidation {
            ranges: vec![(row, 1, row, 1)],
            prompt_msg: format!("{}-{row}", "x".repeat(200)),
            show_prompt: true,
            ..Default::default()
        });
    }
    let mut stack = UndoStack::new();
    let mut last_cost = 0;
    for i in 0..3 {
        let op = Structural::InsertRows { at: 0, n: 1 };
        let before = snapshot_structure(&wb, 0, &op);
        apply_structural_wb(&mut wb, 0, &op);
        let after = before.capture_after(&wb);
        let mut snaps = Snapshots {
            before: before.clone(),
            after: after.clone(),
        };
        let initial = snaps.pending_lower_bound();
        let settled = snaps.compact();
        let retained = estimate_dv_slice_bytes(&snaps.before.target.dv)
            + estimate_dv_slice_bytes(&snaps.after.target.dv);
        assert_eq!(snaps.after.target.dv.len(), 128);
        eprintln!("pending={initial} settled={settled} metadata={retained}");
        assert!(
            retained > 0 && initial >= retained && settled >= retained,
            "pending={initial} settled={settled} metadata={retained}"
        );
        let mut h = crate::tx::StructureHistory::record(before, after);
        last_cost = h.settle(true).unwrap_or(h.initial_bytes);
        assert!(last_cost >= retained);
        let old_total = stack.total_payload_bytes();
        stack.push_tx_delta("插入".into(), (0, 0, 0), crate::tx::TxDelta::Structure(h));
        assert_eq!(stack.total_payload_bytes(), old_total + last_cost);
        assert_eq!(wb.sheets[0].dv[0].ranges[0].0, i + 1);
    }
    stack.trim_history(last_cost);
    assert_eq!(stack.done.len(), 1);
    assert_eq!(stack.total_payload_bytes(), last_cost);
}
