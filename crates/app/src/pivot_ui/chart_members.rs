//! The cells the chart actually represents, in displayed order. A rolled-up
//! branch contributes its total in place of its leaves.
use super::{PivotGridMeta, PivotRowKind, PivotTableModel};
use std::collections::{HashMap, HashSet};

pub(super) const LIMIT_MESSAGE: &str =
    "透视图最多支持 50,000 个类别和 256 个系列，请先筛选或汇总数据。";

pub(super) struct Axes {
    pub rows: Vec<(usize, u32)>,
    pub cols: Vec<(usize, u32)>,
}

impl Axes {
    pub fn new(meta: &PivotGridMeta, model: &PivotTableModel) -> Result<Self, &'static str> {
        let mut rows = Vec::new();
        let mut cols = Vec::new();
        let (r, c, end, right) = if meta.rect == (0, 0, 0, 0) {
            model.rect
        } else {
            meta.rect
        };
        let folded: HashSet<_> = model
            .options
            .collapsed_rows
            .iter()
            .map(Vec::as_slice)
            .chain(
                meta.collapse_buttons
                    .iter()
                    .filter(|b| b.collapsed && b.is_row)
                    .map(|b| b.path.as_slice()),
            )
            .collect();
        let is_folded = |i: usize| {
            meta.row_paths_by_grid_row
                .get(i)
                .and_then(Option::as_deref)
                .is_some_and(|path| {
                    folded.contains(path)
                        || path.last().is_some_and(|key| {
                            model
                                .options
                                .row_ext
                                .get(path.len() - 1)
                                .is_some_and(|field| {
                                    field
                                        .collapsed_items
                                        .iter()
                                        .any(|saved| sheetcore::pivot::member_matches(key, saved))
                                })
                        })
                })
        };
        for (i, kind) in meta.row_kinds.iter().enumerate() {
            if i > end.saturating_sub(r) as usize {
                break;
            }
            if matches!(kind, PivotRowKind::Detail | PivotRowKind::CalcItem)
                || matches!(kind, PivotRowKind::Subtotal(_)) && is_folded(i)
            {
                if rows.len() == 50_000 {
                    return Err(LIMIT_MESSAGE);
                }
                rows.push((i, r + i as u32));
            }
        }
        if rows.is_empty() {
            // Older imports can have only subtotal rows and no collapse buttons.
            for (i, kind) in meta.row_kinds.iter().enumerate() {
                if i > end.saturating_sub(r) as usize {
                    break;
                }
                if matches!(kind, PivotRowKind::Subtotal(_)) {
                    if rows.len() == 50_000 {
                        return Err(LIMIT_MESSAGE);
                    }
                    rows.push((i, r + i as u32));
                }
            }
        }
        let first = meta.row_label_cols.max(1) as usize;
        for allow_totals in [false, true] {
            for i in first..=right.saturating_sub(c) as usize {
                if meta.col_is_grand_total.get(i) == Some(&true) {
                    continue;
                }
                if !allow_totals
                    && meta.col_is_subtotal.get(i) == Some(&true)
                    && !meta
                        .collapse_buttons
                        .iter()
                        .any(|b| !b.is_row && b.collapsed && b.col == c + i as u32)
                {
                    continue;
                }
                if cols.len() == 256 {
                    return Err(LIMIT_MESSAGE);
                }
                cols.push((i, c + i as u32));
            }
            if !cols.is_empty() {
                break;
            }
        }
        Ok(Self { rows, cols })
    }
}

#[derive(Eq, PartialEq, Hash)]
struct Key<'a> {
    path: &'a [String],
    measure: Option<(u32, usize)>,
}

fn keys<'a>(model: &'a PivotTableModel, axes: &Axes, row: bool) -> Vec<Key<'a>> {
    let m = &model.last_meta;
    let (points, paths, measures) = if row {
        (&axes.rows, &m.row_paths_by_grid_row, &m.row_value_idx)
    } else {
        (&axes.cols, &m.col_paths_by_grid_col, &m.col_value_idx)
    };
    points
        .iter()
        .map(|&(i, _)| {
            let path = paths.get(i).and_then(Option::as_deref).unwrap_or_default();
            let measure = measures.get(i).copied().flatten().map(|vi| {
                model
                    .spec
                    .values
                    .get(vi)
                    .map_or((u32::MAX, vi), |v| (v.col, v.agg as usize))
            });
            Key { path, measure }
        })
        .collect()
}

/// Return a match only if the complete path has one occurrence on both sides.
/// Duplicated captions and equal data values never imply identity.
fn matches(old: Vec<Key<'_>>, new: Vec<Key<'_>>) -> Vec<Option<usize>> {
    let mut map = HashMap::with_capacity(old.len());
    for (i, key) in old.into_iter().enumerate() {
        map.entry(key)
            .and_modify(|slot| *slot = None)
            .or_insert(Some(i));
    }
    let mut seen = HashSet::with_capacity(new.len());
    let mut ambiguous = HashSet::new();
    for key in &new {
        if !seen.insert(key) {
            ambiguous.insert(key);
        }
    }
    new.iter()
        .map(|key| {
            if ambiguous.contains(key) {
                None
            } else {
                map.get(key).copied().flatten()
            }
        })
        .collect()
}

pub(super) struct Remap {
    pub series: Vec<Option<usize>>,
    pub categories: Vec<Option<usize>>,
}
impl Remap {
    pub fn new(old: &PivotTableModel, new: &PivotTableModel) -> Option<Self> {
        let prev = Axes::new(&old.last_meta, old).ok()?;
        let next = Axes::new(&new.last_meta, new).ok()?;
        if old.last_meta.stale_grid {
            return None;
        }
        let series = if old.spec.cols == new.spec.cols {
            matches(keys(old, &prev, false), keys(new, &next, false))
        } else {
            vec![None; next.cols.len()]
        };
        let categories = if old.spec.rows == new.spec.rows {
            matches(keys(old, &prev, true), keys(new, &next, true))
        } else {
            vec![None; next.rows.len()]
        };
        Some(Self { series, categories })
    }

    pub fn hidden(&self, old: &[usize]) -> Vec<usize> {
        if old.is_empty() {
            return Vec::new();
        }
        let hidden: HashSet<_> = old.iter().copied().collect();
        self.categories
            .iter()
            .enumerate()
            .filter_map(|(i, key)| {
                key.is_some_and(|previous| hidden.contains(&previous))
                    .then_some(i)
            })
            .collect()
    }
}
