//! Plan visible rows and expand/collapse buttons from sorted worksheet PivotTable members.
use std::{collections::HashSet, ops::Range};

use crate::capacity::checked_total;
use crate::pivot::{Agg, legacy_ambiguous, member_is_selected, member_matches};
use crate::pivot_engine::{
    AxisFieldExt, PivotCapacityError, PivotRowKind, PivotTableModel, ReportLayout, SubtotalMode,
    SubtotalPos, expanded_axis_size,
};

#[derive(Clone)]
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

#[derive(Default)]
pub(super) struct AxisLayout {
    pub rows: Vec<ReportRow>,
    pub buttons: Vec<GroupButton>,
    pub visible: usize,
}

#[cfg(test)]
thread_local! {
    // Number of counting passes and materializing passes, local to this computation thread.
    pub(super) static LAYOUT_PASSES: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// A prefix has at most as many groups as there are paths. Folding replaces at
/// least one detail with a single subtotal. When even that upper bound fits,
/// visit the axis just once. Otherwise count visible output before allocating
/// rows or buttons, using the very same grouping and folding decisions.
pub(super) fn axis_layout(
    paths: &[Vec<String>],
    model: &PivotTableModel,
    columns: bool,
    values_per_row: usize,
    limit: usize,
    admit: impl Fn(usize) -> Result<(), PivotCapacityError>,
) -> Result<AxisLayout, PivotCapacityError> {
    let opts = &model.options;
    let (fields, closed, layout) = if columns {
        (&opts.col_ext, &opts.collapsed_cols, ReportLayout::Tabular)
    } else {
        (&opts.row_ext, &opts.collapsed_rows, opts.report_layout)
    };
    let detail = values_per_row + usize::from(values_per_row > 1 && layout != ReportLayout::Tabular);
    let measure = |used, row: &ReportRow, aggs: Option<&[Agg]>| {
        let height = match row.kind {
            PivotRowKind::Detail => detail,
            PivotRowKind::Subtotal(_) => values_per_row,
            _ => 1,
        };
        checked_total(used, aggs.map_or(1, <[Agg]>::len), height, limit)
            .ok_or(PivotCapacityError::SheetBoundary)
    };
    let depth = paths.first().map_or(0, Vec::len);
    let counts = vec![paths.len(); depth];
    let upper_fits = expanded_axis_size(model, &counts, columns, values_per_row)
        .is_ok_and(|n| n <= limit && admit(n).is_ok());
    let mut output = AxisLayout::default();
    if !upper_fits {
        #[cfg(test)]
        LAYOUT_PASSES.with(|p| p.set((p.get().0 + 1, p.get().1)));
        visit_axis(paths, fields, closed, layout, opts.subtotal_pos, !columns, |entry| {
            if let Entry::Row(row, aggs) = entry {
                output.visible = measure(output.visible, &row, aggs)?;
            }
            Ok(())
        })?;
        admit(output.visible)?;
    }
    #[cfg(test)]
    LAYOUT_PASSES.with(|p| p.set((p.get().0, p.get().1 + 1)));
    visit_axis(paths, fields, closed, layout, opts.subtotal_pos, !columns, |entry| {
        match entry {
            Entry::Button { leaf, depth, collapsed } => {
                output.buttons.push(GroupButton { row: output.rows.len(), leaf, depth, collapsed });
            }
            Entry::Row(row, aggs) => {
                if upper_fits {
                    output.visible = measure(output.visible, &row, aggs)?;
                }
                if let Some(aggs) = aggs {
                    output.rows.extend(aggs.iter().map(|&agg| ReportRow {
                        subtotal_agg: Some(agg), ..row.clone()
                    }));
                } else {
                    output.rows.push(row);
                }
            }
        }
        Ok(())
    })?;
    Ok(output)
}

/// A visit yields one group button or one run of visible rows. Custom subtotals
/// stay a single run until we know that all of them fit.
enum Entry<'a> {
    Button { leaf: usize, depth: usize, collapsed: bool },
    Row(ReportRow, Option<&'a [Agg]>),
}

fn visit_axis(
    paths: &[Vec<String>],
    fields: &[AxisFieldExt],
    closed_paths: &[Vec<String>],
    layout: ReportLayout,
    subtotals: SubtotalPos,
    blank_lines: bool,
    mut emit: impl FnMut(Entry<'_>) -> Result<(), PivotCapacityError>,
) -> Result<(), PivotCapacityError> {
    enum Step {
        Visit(Range<usize>, usize),
        Finish(Range<usize>, usize, bool, bool),
    }
    let collapsed: HashSet<_> = closed_paths.iter().map(Vec::as_slice).collect();
    let modes: Vec<_> = fields.iter().map(AxisFieldExt::effective_subtotal_mode).collect();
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
                    emit(Entry::Row(ReportRow {
                        leaves,
                        depth,
                        kind: PivotRowKind::Detail,
                        trailing_total: false,
                        subtotal_agg: None,
                    }, None))?;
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
                let sub_mode = modes.get(depth).unwrap_or(&SubtotalMode::Auto);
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
                emit(Entry::Button { leaf: start, depth, collapsed: folded })?;
                if folded || layout != ReportLayout::Tabular {
                    let kind = if folded || subtotal && !bottom {
                        PivotRowKind::Subtotal(depth)
                    } else {
                        PivotRowKind::GroupHeader(depth)
                    };
                    emit(Entry::Row(ReportRow {
                        leaves: leaves.clone(),
                        depth,
                        kind,
                        trailing_total: false,
                        subtotal_agg: if folded {
                            custom_aggs.and_then(|v| v.first().copied())
                        } else {
                            None
                        },
                    }, None))?;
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
                    let sub_mode = modes.get(depth).unwrap_or(&SubtotalMode::Auto);
                    emit(Entry::Row(ReportRow {
                        leaves: leaves.clone(),
                        depth,
                        kind: PivotRowKind::Subtotal(depth),
                        trailing_total: true,
                        subtotal_agg: None,
                    }, sub_mode.custom_aggs()))?;
                }
                if blank {
                    emit(Entry::Row(ReportRow {
                        leaves,
                        depth,
                        kind: PivotRowKind::Blank,
                        trailing_total: false,
                        subtotal_agg: None,
                    }, None))?;
                }
            }
        }
    }
    Ok(())
}

/// Relative merge ranges keep the same geometry when a finished report is moved.
pub(super) fn label_merges(
    meta: &crate::pivot_engine::PivotGridMeta,
    layout: ReportLayout,
    rows: &[Vec<crate::Value>],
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
                            && !matches!(meta.row_kinds[r], PivotRowKind::Subtotal(d) if d <= depth)
                            && meta.row_kinds[r] != PivotRowKind::GrandTotal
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
        // Some layouts put the measure in its own column, others combine it
        // with the subtotal caption. Never merge across a populated label.
        let first_body = meta.row_kinds.len().saturating_sub(rows.len());
        let Some(line) = r.checked_sub(first_body).and_then(|i| rows.get(i)) else {
            continue;
        };
        let end = (depth + 1..labels).find(|&c| {
            !matches!(line.get(c as usize), None | Some(crate::Value::Empty))
        }).unwrap_or(labels);
        if depth + 1 < end {
            merges.push((r as u32, depth, r as u32, end - 1));
        }
    }
    merges
}

#[cfg(test)]
mod m5p2d_sync;
