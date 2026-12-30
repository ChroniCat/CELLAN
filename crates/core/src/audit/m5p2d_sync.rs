#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_400_retired_sheet_name_does_not_reclaim_authorship() {
    fn author(s: &str) -> AuditAuthor {
        AuditAuthor {
            display_name: s.into(),
            ..Default::default()
        }
    }
    fn log() -> AuditLog {
        AuditLog {
            version: AUDIT_FORMAT_VERSION,
            doc_id: "view-test".into(),
            created_ts_ms: 1,
            created_by_idx: 0,
            max_embedded_bytes: DEFAULT_MAX_EMBEDDED_BYTES,
            max_detailed_commits: DEFAULT_MAX_DETAILED_COMMITS,
            author_dict: vec![author("甲"), author("乙")],
            sheet_dict: vec!["Ledger".into(), "HQ".into()],
            live_sheet_slots: vec![("Ledger".into(), 0), ("HQ".into(), 1)],
            rollups: vec![],
            commits: vec![],
            blame: vec![],
            strict_tamper_alert: false,
            last_compacted: None,
            unarchived: vec![],
            staged_steps: vec![],
            compact_cache: Default::default(),
        }
    }
    fn event(seq: u64, who: u16, total: u32, cells: Vec<AuditCellChange>) -> Arc<AuditCommit> {
        Arc::new(AuditCommit {
            seq,
            ts_ms: seq,
            prev_hash: String::new(),
            state_hash: String::new(),
            external_gap_hash: None,
            committer_idx: who,
            action: "修改".into(),
            cells,
            total_cell_changes: total,
            overflow_digest: String::new(),
            bulk_ops: vec![],
            co_signers: vec![],
            strict_alert: false,
            commit_hash: String::new(),
            sig_hex: String::new(),
        })
    }
    fn ch(row: u32, sheet_idx: u16, author_idx: u16) -> AuditCellChange {
        AuditCellChange {
            row,
            sheet_idx,
            col: 0,
            before: AuditSnap::Empty,
            after: AuditSnap::Num(f64::from(row + 1)),
            author_idx,
        }
    }
    let mut l = log();
    l.commits.push(event(2, 0, 1, vec![ch(299, 0, 0)]));
    l.blame.push(BlameRecord {
        sheet_idx: 0,
        row: 299,
        col: 0,
        author_idx: 0,
        seq: 2,
        ts_ms: 2,
    });
    for remove in [false, true] {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Ledger".into();
        wb.sheets[0].audit_sheet_idx = Some(0);
        wb.sheets[0].set(
            299,
            0,
            Cell {
                value: Value::Number(300.),
                formula: None,
            },
        );
        wb.sheets.push(Sheet::new("HQ"));
        wb.sheets[1].audit_sheet_idx = Some(1);
        if remove {
            assert!(crate::sheet_ops::delete_sheet(&mut wb, 0));
        } else {
            wb.sheets[0].name = "Prior".into();
        }
        let idx = wb.sheets.len();
        assert!(crate::sheet_ops::insert_sheet(&mut wb, idx, Sheet::new("Ledger")));
        let s = wb.sheet(idx);
        assert!(s.audit_sheet_idx.is_none());
        let owner = l
            .lookup_blame_for_sheet(&wb, s, 299, 0)
            .map(|hit| hit.author.display_name.clone());
        assert_eq!(
            owner, None,
            "remove={remove}, new sheet must not inherit old A300"
        );
        assert!(l.resolve_sheet_slot_in_wb(&wb, s).is_none());
        if !remove {
            assert_eq!(
                l.lookup_blame_for_sheet(&wb, wb.sheet(0), 299, 0)
                    .unwrap()
                    .author
                    .display_name,
                "甲"
            );
        }
    }
}
