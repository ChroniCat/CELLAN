#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_1247_subtotal_merges_respect_measures() {
    use crate::m5p2d_sync::*;
    use crate::pivot_engine::*;
    for (label, layout, sub) in [
        ("outline", ReportLayout::Outline, SubtotalPos::Top),
        ("tabular", ReportLayout::Tabular, SubtotalPos::Bottom),
    ] {
        for (axis, merged) in [
            (ValuesAxis::Col, false),
            (ValuesAxis::Row, false),
            (ValuesAxis::Row, true),
        ] {
            let mut w = grid();
            let mut p = model(&w, "ByStore", &[0, 1], &[], &[2, 3]);
            let o = &mut p.options;
            o.report_layout = layout;
            o.subtotal_pos = sub;
            o.values_axis = axis;
            o.merge_labels = merged;
            o.show_data_bars = true;
            o.highlight_outliers = true;
            o.row_ext[0].show_subtotal = true;
            add(&mut w, p);
            let q = &w.pivots[0];
            let m = &q.last_meta;
            if merged {
                let ranges = &m.label_merges;
                assert!(!ranges.is_empty());
                for (i, &(r, c, rr, cc)) in ranges.iter().enumerate() {
                    assert!(
                        ranges[(i + 1)..]
                            .iter()
                            .all(|&(a, b, x, y)| r > x || c > y || a > rr || b > cc),
                        "{ranges:?}"
                    );
                }
                let z = reload(&w, Some(&format!("1247-{label}")));
                for book in [&w, &z] {
                    for (r, kind) in m.row_kinds.iter().enumerate() {
                        if matches!(kind, PivotRowKind::Subtotal(_)) {
                            let row = r as u32;
                            let c = if label == "outline" {
                                m.row_label_cols - 1
                            } else {
                                0
                            };
                            let caption = book.display_cell(1, row, c);
                            let expected = if m.row_value_idx[r] == Some(0) {
                                "Sales"
                            } else {
                                "Units"
                            };
                            assert!(caption.contains(expected), "{label} row {row}: {caption}");
                            let merge = book.sheet(1).merge_at(row, c);
                            if label == "outline" {
                                assert!(merge.is_none());
                            } else {
                                assert_eq!(merge, Some((row, 0, row, 2)));
                            }
                        }
                    }
                    if label == "tabular" {
                        assert!(book.sheet(1).merge_at(1, 0).is_some_and(|(r, _, end, _)| end > r));
                    }
                }
            }
        }
    }
}
