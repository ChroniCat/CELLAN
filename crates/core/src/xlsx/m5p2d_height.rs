#![cfg(test)]

use crate::{Cell, Value, Workbook, sync::MAX_ROWS, xlsx};

fn part(path: &std::path::Path) -> String {
    String::from_utf8(crate::patch::stage_read_part(path, "xl/worksheets/sheet1.xml").unwrap())
        .unwrap()
}

#[test]
fn m5p2d_270_whole_axis_height_uses_the_header_and_clears_only_prior_height_overrides() {
    let d = tempfile::tempdir().unwrap();
    for kind in ["plain", "custom", "missing", "fresh"] {
        let path = d.path().join(format!("{kind}.xlsx"));
        let mut w = Workbook::new_blank();
        w.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(3.),
                formula: None,
            },
        );
        if kind == "custom" {
            w.sheets[0].rows.set(1, 32.);
            w.sheets[0].layout_dirty = true;
        }
        if kind != "fresh" {
            xlsx::save_atomic(&path, &w).unwrap();
            let mut xml = part(&path);
            let start = xml.find("<sheetFormatPr").unwrap();
            let end = start + xml[start..].find("/>").unwrap() + 2;
            let tag = if kind == "missing" {
                ""
            } else {
                r#"<sheetFormatPr xmlns:ext="urn:keep" ext:defaultRowHeight="77" defaultColWidth="14" defaultRowHeight="15"></sheetFormatPr>"#
            };
            xml.replace_range(start..end, tag);
            crate::patch::append_entry(&path, "xl/worksheets/sheet1.xml", xml.as_bytes()).unwrap();
            w = xlsx::load(&path).unwrap();
        }
        let prior = w.sheet(0).rows.default_size();
        w.sheets[0].rows.set_runs(&[(0, MAX_ROWS - 1, Some(40.))]);
        w.sheets[0].layout_dirty = true;
        w.dirty = true;
        let receipt = xlsx::save_atomic_with_receipt(&path, &w).unwrap();
        receipt.adopt_document(&mut w, &path, true);
        let restored = xlsx::load(&path).unwrap();
        for row in [0, 1, MAX_ROWS / 2, MAX_ROWS - 1] {
            assert!(
                (restored.sheet(0).rows.size(row) - 40.).abs() < 0.1,
                "{kind} {row}"
            );
        }
        let xml = part(&path);
        assert!(
            xml.matches("<row ").count() <= 3,
            "whole axis must not be expanded"
        );
        assert!(xml.contains("defaultRowHeight=\"30.00\""));
        if matches!(kind, "plain" | "custom") {
            assert!(xml.contains("ext:defaultRowHeight=\"77\""));
            assert!(xml.contains("defaultColWidth=\"14\""));
        }
        assert_eq!(restored.sheet(0).value(0, 0), Value::Number(3.));
        if kind != "fresh" {
            w.sheets[0].rows.set_runs(&[(0, MAX_ROWS - 1, None)]);
            w.sheets[0].layout_dirty = true;
            w.dirty = true;
            xlsx::save_atomic(&path, &w).unwrap();
            let reset = xlsx::load(&path).unwrap();
            assert!((reset.sheet(0).rows.size(MAX_ROWS - 1) - prior).abs() < 0.1);
        }
    }
}
