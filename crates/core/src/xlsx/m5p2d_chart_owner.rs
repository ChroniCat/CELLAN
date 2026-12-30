#![cfg(test)]

use super::*;
use crate::{
    Cell, Value,
    charts::{ChartKind, ChartUid},
};
#[test]
fn m5p2d_627_chart_owner_is_the_same_before_and_after_receipt_adoption() {
    for delete_original in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owner.xlsx");
        let mut live = Workbook::new_blank();
        let sh = &mut live.sheets[0];
        sh.set(
            0,
            1,
            Cell {
                value: Value::text("Amount"),
                formula: None,
            },
        );
        sh.set(
            1,
            0,
            Cell {
                value: Value::text("May"),
                formula: None,
            },
        );
        sh.set(
            1,
            1,
            Cell {
                value: Value::Number(3.),
                formula: None,
            },
        );
        let original = crate::chart_write::chart_from_selection(
            sh,
            &sh.name,
            (0, 0, 1, 1),
            "Y",
            ChartKind::Column,
        );
        let mut copy = original.clone();
        copy.uid = ChartUid::next();
        copy.title = "copy".into();
        sh.charts.push(original);
        sh.charts_dirty = true;
        let snapshot = live.clone();
        let (receipt, _) = save_snapshot_with_receipt(&path, snapshot).unwrap();
        let on_disk = load(&path).unwrap().sheet(0).charts[0].part.clone();
        assert!(!on_disk.is_empty());
        let sh = &mut live.sheets[0];
        if delete_original {
            sh.charts.clear();
        }
        sh.charts.insert(0, copy);
        let first = receipt.ooxml_chart_save_receipt(&live);
        receipt.adopt_document(&mut live, &path, true);
        let after = receipt.ooxml_chart_save_receipt(&live);
        assert!(live.sheet(0).charts[0].part.is_empty());
        assert!(live.dirty && live.sheet(0).charts_dirty);
        for out in [first, after] {
            if delete_original {
                assert!(out.is_none());
                assert!(
                    live.sheet(0)
                        .deleted_charts
                        .iter()
                        .any(|(_, p)| p == &on_disk)
                );
            } else {
                let receipt = out.unwrap();
                assert_eq!(receipt.assigned_parts.len(), 1);
                assert_eq!(receipt.assigned_parts[0].1, 1);
                assert_eq!(receipt.assigned_parts[0].2, on_disk);
                assert_eq!(live.sheet(0).charts[1].part, on_disk);
            }
        }
        let (next, _) = save_snapshot_with_receipt(&path, live.clone()).unwrap();
        next.adopt_document(&mut live, &path, true);
        let reopened = load(&path).unwrap();
        assert_eq!(
            reopened.sheet(0).charts.len(),
            if delete_original { 1 } else { 2 }
        );
        assert_eq!(reopened.sheet(0).charts[0].title, "copy");
        if !delete_original {
            assert_eq!(reopened.sheet(0).charts[1].part, on_disk);
            assert_ne!(reopened.sheet(0).charts[0].part, on_disk);
        }
    }
}
