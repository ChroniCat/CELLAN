#![cfg(test)]
use super::*;

#[test]
fn m5p2b_758_slim_history_charges_axis_and_automatic_height_intervals() {
    use sheetcore::workbook_slim::{execute_slim, slim_undo_payload_bytes};
    let _env = TestEnv::new("slim-axis-retained");
    let mut smaller = None;
    for n in [100u32, 4096] {
        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                formula: None,
                value: Value::Number(1.),
            },
        );
        wb.sheets[0]
            .rows
            .set_many((0..n).map(|i| (i + 80, 31. + (i % 2) as f32 * 3.)));
        let analysis = analyze_workbook_with_disk(&wb);
        let plan =
            build_apply_plan_sync(&wb, &analysis, &SlimOptions::default(), None, None).unwrap();
        let commit = execute_slim(&mut wb, plan.intent, "瘦身".into(), (0, 0, 0)).unwrap();
        let sheetcore::tx::TxDelta::WorkbookSlim(mut payload) = commit.delta else {
            unreachable!()
        };
        let (old, new) = payload.sheets[0].rows.as_ref().unwrap();
        assert_eq!(old.spans().len(), n as usize);
        assert!(new.spans().is_empty());
        let retained = std::mem::size_of_val(old.spans());
        let billed = slim_undo_payload_bytes(&payload);
        eprintln!("n={n} retained={retained} billed={billed}");
        assert!(
            billed >= retained,
            "n={n} old_spans={retained} billed={billed}"
        );
        if let Some(small) = smaller {
            assert!(billed > small);
        }
        smaller = Some(billed);

        // Exercise the estimator independently with shared and unrelated metadata.
        let shared = payload.sheets[0].rows.clone();
        payload.sheets[0].cols = shared;
        assert_eq!(slim_undo_payload_bytes(&payload), billed);
        let auto = sheetcore::layout::HiddenIndices::from_intervals((0..n).map(|i| (i * 2, i * 2)));
        let extra = std::mem::size_of_val(auto.intervals());
        payload.sheets[0].auto_row_heights = Some((auto, Default::default()));
        assert!(slim_undo_payload_bytes(&payload) >= billed + extra);
    }
}
