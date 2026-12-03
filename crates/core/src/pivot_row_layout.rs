//! Plan visible rows and expand/collapse buttons from sorted worksheet PivotTable members.
use std::{collections::HashSet, ops::Range};

use crate::pivot::{Agg, legacy_ambiguous, member_is_selected, member_matches};
use crate::pivot_engine::{AxisFieldExt, PivotRowKind, ReportLayout, SubtotalMode, SubtotalPos};

pub(super) struct ReportRow {
    pub leaves: Range<usize>,
    pub depth: usize,
    pub kind: PivotRowKind,
    pub trailing_total: bool,
    pub subtotal_agg: Option<Agg>,
}

pub(super) struct GroupButton {
    pub row: usize,
    pub leaf: usize,
    pub depth: usize,
    pub collapsed: bool,
}

pub(super) fn axis_layout(
    paths: &[Vec<String>],
    fields: &[AxisFieldExt],
    closed_paths: &[Vec<String>],
    layout: ReportLayout,
    subtotals: SubtotalPos,
    blank_lines: bool,
) -> (Vec<ReportRow>, Vec<GroupButton>) {
    enum Step {
        Visit(Range<usize>, usize),
        Finish(Range<usize>, usize, bool, bool),
    }
    let mut rows = Vec::new();
    let mut buttons = Vec::new();
    let collapsed: HashSet<_> = closed_paths.iter().map(Vec::as_slice).collect();
    let closed_items: Vec<HashSet<&str>> = fields
        .iter()
        .map(|f| f.collapsed_items.iter().map(String::as_str).collect())
        .collect();
    let old: Vec<_> = collapsed
        .iter()
        .filter(|p| p.iter().any(|k| legacy_ambiguous(k)))
        .collect();
    let mut stack = vec![Step::Visit(0..paths.len(), 0)];
    while let Some(step) = stack.pop() {
        match step {
            Step::Visit(range, depth) if !range.is_empty() => {
                let start = range.start;
                let path = &paths[start];
                let key = &path[depth];
                let end = start + paths[range.clone()].partition_point(|p| p[depth] == *key);
                if end < range.end {
                    stack.push(Step::Visit(end..range.end, depth));
                }
                let leaves = start..end;
                if depth + 1 == path.len() {
                    rows.push(ReportRow {
                        leaves,
                        depth,
                        kind: PivotRowKind::Detail,
                        trailing_total: false,
                        subtotal_agg: None,
                    });
                    continue;
                }
                let prefix = &path[..=depth];
                let folded = closed_items
                    .get(depth)
                    .is_some_and(|set| member_is_selected(key, set))
                    || collapsed.contains(prefix)
                    || old.iter().any(|p| {
                        p.len() == prefix.len()
                            && prefix
                                .iter()
                                .zip(p.iter())
                                .all(|(member, saved)| member_matches(member, saved))
                    });
                let ext = fields.get(depth);
                let sub_mode = ext
                    .map(AxisFieldExt::effective_subtotal_mode)
                    .unwrap_or(SubtotalMode::Auto);
                let custom_aggs = if subtotals != SubtotalPos::Off {
                    sub_mode.custom_aggs()
                } else {
                    None
                };
                let subtotal = subtotals != SubtotalPos::Off && sub_mode.is_enabled();
                let bottom = subtotal
                    && (custom_aggs.is_some()
                        || layout == ReportLayout::Tabular
                        || subtotals == SubtotalPos::Bottom);
                let blank = blank_lines && ext.is_some_and(|e| e.blank_line);
                buttons.push(GroupButton {
                    row: rows.len(),
                    leaf: start,
                    depth,
                    collapsed: folded,
                });
                if folded || layout != ReportLayout::Tabular {
                    let kind = if folded || subtotal && !bottom {
                        PivotRowKind::Subtotal(depth)
                    } else {
                        PivotRowKind::GroupHeader(depth)
                    };
                    rows.push(ReportRow {
                        leaves: leaves.clone(),
                        depth,
                        kind,
                        trailing_total: false,
                        subtotal_agg: if folded {
                            custom_aggs.and_then(|v| v.first().copied())
                        } else {
                            None
                        },
                    });
                }
                if bottom && !folded || blank {
                    stack.push(Step::Finish(
                        leaves.clone(),
                        depth,
                        bottom && !folded,
                        blank,
                    ));
                }
                if !folded {
                    stack.push(Step::Visit(leaves, depth + 1));
                }
            }
            Step::Visit(_, _) => {}
            Step::Finish(leaves, depth, subtotal, blank) => {
                if subtotal {
                    let ext = fields.get(depth);
                    let sub_mode = ext
                        .map(AxisFieldExt::effective_subtotal_mode)
                        .unwrap_or(SubtotalMode::Auto);
                    if let Some(aggs) = sub_mode.custom_aggs() {
                        for &agg in aggs {
                            rows.push(ReportRow {
                                leaves: leaves.clone(),
                                depth,
                                kind: PivotRowKind::Subtotal(depth),
                                trailing_total: true,
                                subtotal_agg: Some(agg),
                            });
                        }
                    } else {
                        rows.push(ReportRow {
                            leaves: leaves.clone(),
                            depth,
                            kind: PivotRowKind::Subtotal(depth),
                            trailing_total: true,
                            subtotal_agg: None,
                        });
                    }
                }
                if blank {
                    rows.push(ReportRow {
                        leaves,
                        depth,
                        kind: PivotRowKind::Blank,
                        trailing_total: false,
                        subtotal_agg: None,
                    });
                }
            }
        }
    }
    (rows, buttons)
}

/// Relative merge ranges keep the same geometry when a finished report is moved.
pub(super) fn label_merges(
    meta: &crate::pivot_engine::PivotGridMeta,
    layout: ReportLayout,
) -> Vec<(u32, u32, u32, u32)> {
    if layout == ReportLayout::Compact {
        return Vec::new();
    }
    let mut merges = Vec::new();
    let labels = meta.row_label_cols;
    if layout == ReportLayout::Tabular {
        for depth in 0..labels.saturating_sub(1) as usize {
            let mut start = 0;
            let mut active: Option<&[String]> = None;
            for r in 0..=meta.row_kinds.len() {
                let has_row_val = meta.row_value_idx.get(r).copied().flatten().is_some();
                let prefix = meta
                    .row_paths_by_grid_row
                    .get(r)
                    .and_then(Option::as_deref)
                    .filter(|p| {
                        (p.len() + usize::from(has_row_val)) > depth + 1
                            && p.len() > depth
                            && meta.row_kinds[r] != PivotRowKind::Blank
                    })
                    .map(|p| &p[..=depth]);
                if prefix != active {
                    if active.is_some() && r > start + 1 {
                        merges.push((start as u32, depth as u32, r as u32 - 1, depth as u32));
                    }
                    start = r;
                    active = prefix;
                }
            }
        }
    }
    for (r, kind) in meta.row_kinds.iter().enumerate() {
        let depth = match kind {
            PivotRowKind::Subtotal(d) => *d as u32,
            PivotRowKind::GrandTotal => 0,
            _ => continue,
        };
        if depth + 1 < labels {
            merges.push((r as u32, depth, r as u32, labels - 1));
        }
    }
    merges
}
