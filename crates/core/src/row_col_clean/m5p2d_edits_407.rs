#![cfg(test)]
use super::*;

#[test]
fn m5p2d_407_all_blank_rows_keep_notes_and_thread_replies() {
    let mut wb = crate::Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    for r in [0, 4] {
        sh.set(r, 0, crate::wps_data::text_cell("value"));
    }
    sh.notes.insert(
        crate::CellRef::new(1, 7),
        crate::notes::Note {
            r: 1,
            c: 7,
            text: "plain".into(),
            author: "QC".into(),
        },
    );
    let tc = crate::notes::ThreadedComment {
        r: 2,
        c: 1,
        resolved: false,
        entries: ["金额待核对", "已收到"]
            .into_iter()
            .map(|msg| crate::notes::ThreadEntry {
                id: crate::notes::new_ooxml_guid(),
                author: "QC".into(),
                timestamp: "2026-12-01T10:00:00Z".into(),
                text: msg.into(),
            })
            .collect(),
    };
    sh.notes
        .insert(crate::CellRef::new(2, 1), tc.summary_note());
    sh.threads.insert(crate::CellRef::new(2, 1), tc);
    let req = DeleteRequest {
        row_range: (0, 4),
        col_range: (0, 1),
        header_row: None,
        skip_header: false,
        condition: DeleteCondition::AllBlank,
        invert: false,
        visible_only: false,
    };
    let plan = plan_delete_rows(&wb, 0, &req, &|| false).unwrap();
    assert_eq!(plan.intervals, vec![(3, 3)]);
    crate::structural::delete_row_intervals_wb(&mut wb, 0, &plan.intervals);
    let sh = &wb.sheets[0];
    assert_eq!(sh.notes.len(), 2);
    assert_eq!(
        sh.threads
            .get(&crate::CellRef::new(2, 1))
            .unwrap()
            .entries
            .len(),
        2
    );
}
