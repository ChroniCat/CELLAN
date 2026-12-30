//! Items without records, for "show items with no data".
//!
//! Excel completes the report from the outside in. Below an item that has records, a field shows
//! its missing items only when the option is set for that field. An item without any record always
//! lists every item of the fields below it.

use crate::capacity::checked_total;
use crate::model::{Sheet, Value};
use crate::pivot::{GroupBy, typed_member_key};
use crate::pivot_engine::{
    AxisFieldExt, DistinctFieldItem, PIVOT_LAYOUT_BYTES, PivotCapacityError, distinct_field_items_with_styles,
};
use crate::pivot_multi::AxisField;
use crate::sort_filter::{FxHashMap, FxHashSet};
use crate::style::StyleTable;

type Range = (u32, u32, u32, u32);

/// Every item of each field of an axis, or `None` when no field asks for items without data.
pub(crate) fn axis_members(
    sheet: &Sheet,
    styles: Option<&StyleTable>,
    source: Range,
    fields: &[AxisField],
    exts: &[AxisFieldExt],
    columns: bool,
) -> Result<Option<Vec<Vec<DistinctFieldItem>>>, PivotCapacityError> {
    // 与 missing_paths 一致：排名或数值筛选层不补空，且截断从其上方开始的空分支。
    let exts = &exts[..exts.len().min(fields.len())];
    let start = exts.iter().rposition(|e| e.top_n.is_some() || e.value_filter.is_some()).map_or(0, |d| d + 1);
    let Some(first) = (start..exts.len()).find(|&d| exts[d].show_all_items) else {
        return Ok(None);
    };
    // 单层未过滤时所有区间都占一格。其他情况须在筛选、折叠后按实际可见布局核对。
    let axis_limit = (fields.len() == 1 && !exts[0].is_filtered())
        .then_some(if columns { crate::sync::MAX_COLS } else { crate::sync::MAX_ROWS });
    let mut generated_bytes = 0;
    let mut members = Vec::with_capacity(fields.len());
    for (depth, field) in fields.iter().enumerate() {
        let mut items = distinct_field_items_with_styles(sheet, styles, source, field.col, &field.group);
        if depth >= first {
            let keys = group_members(&field.group, &items, axis_limit, &mut generated_bytes)?;
            if !keys.is_empty() {
                let mut seen: FxHashSet<String> = items.iter().map(|item| item.key.clone()).collect();
                for key in keys {
                    if !seen.insert(key.clone()) {
                        continue;
                    }
                    let label = crate::pivot::member_caption(&key).into_owned();
                    items.push(DistinctFieldItem { key, label });
                }
            }
        }
        members.push(items);
    }
    Ok(Some(members))
}

/// Items a grouping defines whether or not a record falls into them: all twelve months, every
/// number range between the limits. Open-ended groups such as years only have what the data has.
fn group_members(
    group: &GroupBy,
    present: &[DistinctFieldItem],
    axis_limit: Option<u32>,
    generated_bytes: &mut usize,
) -> Result<Vec<String>, PivotCapacityError> {
    let dates = |steps: u32, step: f64, offset: f64, part: &GroupBy| -> Vec<String> {
        (0..steps).map(|i| typed_member_key(&Value::Number(45_292.0 + f64::from(i) * step + offset), part, true)).collect()
    };
    let mut ranges = |start: f64, end: f64, step: f64, date: bool| {
        use std::mem::size_of;
        let (start, end) = if date { (start.floor(), end.floor()) } else { (start, end) };
        if !(step.is_finite() && step > 0.0 && (start < end || date && start == end && start.is_finite())) {
            return Ok(Vec::new());
        }
        let width = (end - start) / step;
        let count = if date { width.floor() + 1.0 } else { width.ceil() };
        // 浮点取整可能多算末端一档。临界点交给去重后的实际布局判断。
        if axis_limit.is_some_and(|limit| count > f64::from(limit) + 1.0) {
            return Err(PivotCapacityError::SheetBoundary);
        }
        // 先核候选列表的工作量（分组项、可见键与键引用），不展开无法容纳的区间。
        let each = size_of::<DistinctFieldItem>() + size_of::<String>() + size_of::<&str>();
        *generated_bytes = checked_total(*generated_bytes, count as usize, each, PIVOT_LAYOUT_BYTES)
            .ok_or(PivotCapacityError::MemoryBudget)?;
        Ok((0..count as u32)
            .map(|i| (start + (f64::from(i) + 0.5) * step).min(end))
            .map(|n| typed_member_key(&Value::Number(if date { n.floor() } else { n }), group, date))
            .collect())
    };
    match group.part() {
        part @ (GroupBy::MonthOfYear | GroupBy::QuarterOfYear) => Ok(dates(366, 1.0, 0.0, part)),
        part @ GroupBy::Hours => Ok(dates(24, 1.0 / 24.0, 1e-4, part)),
        part @ GroupBy::Minutes => Ok(dates(60, 1.0 / 1_440.0, 1e-5, part)),
        part @ GroupBy::Seconds => Ok(dates(60, 1.0 / 86_400.0, 1e-6, part)),
        GroupBy::BoundedBucket { start, end, step, .. } => ranges(*start, *end, *step, false),
        GroupBy::DayInterval { start, end, step_days, .. } => ranges(*start, *end, f64::from(*step_days), true),
        GroupBy::Bucket(step) => {
            let starts = present.iter().filter_map(|item| match crate::pivot::bucket_sort_key(&item.key) {
                Some((1, start)) => Some(start),
                _ => None,
            });
            let (low, high) = starts.fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), n| (low.min(n), high.max(n)));
            ranges(low, high, *step, false)
        }
        _ => Ok(Vec::new()),
    }
}

/// Paths to add so that the axis shows the items without records. `items` lists the items a
/// field may show, outermost field first; it is empty for a field that drops empty items anyway.
pub(crate) fn missing_paths<'a>(
    existing: impl Iterator<Item = &'a [String]>,
    show: &[bool],
    items: &[Vec<&str>],
    admit: impl FnOnce(&[usize], usize) -> Result<(), PivotCapacityError>,
) -> Result<Vec<Vec<String>>, PivotCapacityError> {
    let depth = show.len();
    let mut known: Vec<FxHashSet<&[String]>> = vec![FxHashSet::default(); depth + 1];
    known[0].insert(&[]);
    for path in existing {
        for (level, set) in known.iter_mut().enumerate().skip(1) {
            set.insert(&path[..level]);
        }
    }
    // A missing branch begins at its first absent key. Its descendants are disjoint from
    // every other such branch. Count them up front, without enumerating the cross product.
    let mut counts: Vec<_> = known.iter().skip(1).map(|set| set.len()).collect();
    let start = items.iter().rposition(Vec::is_empty).map_or(0, |last| last + 1);
    let mut levels = Vec::new();
    for level in (start..depth).filter(|&level| show[level] && !known[level].is_empty()) {
        let keys: FxHashSet<_> = items[level].iter().copied().collect();
        let present = known[level + 1].iter().filter(|path| keys.contains(path[level].as_str())).count();
        let possible = checked_total(0, known[level].len(), items[level].len(), usize::MAX)
            .ok_or(PivotCapacityError::SheetBoundary)?;
        let mut added = possible - present;
        if added == 0 {
            continue;
        }
        levels.push(level);
        for d in level..depth {
            if d > level {
                added = checked_total(0, added, items[d].len(), usize::MAX)
                    .ok_or(PivotCapacityError::SheetBoundary)?;
            }
            counts[d] = counts[d].checked_add(added).ok_or(PivotCapacityError::SheetBoundary)?;
        }
    }
    let missing = counts.last().map_or(0, |&n| n - known[depth].len());
    admit(&counts, missing)?;
    if missing == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(missing);
    for level in levels {
        for parent in &known[level] {
            for item in &items[level] {
                let mut path = parent.to_vec();
                path.push((*item).to_owned());
                if !known[level + 1].contains(path.as_slice()) {
                    expand(path, items, missing, &mut out)?;
                }
            }
        }
    }
    // The sets above have no useful order. Follow the item lists instead.
    let rank: Vec<FxHashMap<&str, usize>> = items.iter()
        .map(|list| list.iter().enumerate().map(|(i, item)| (*item, i)).collect()).collect();
    out.sort_by_cached_key(|path| {
        path.iter().zip(&rank).map(|(item, rank)| rank.get(item.as_str()).copied().unwrap_or(usize::MAX)).collect::<Vec<_>>()
    });
    Ok(out)
}

fn expand(
    path: Vec<String>,
    items: &[Vec<&str>],
    limit: usize,
    out: &mut Vec<Vec<String>>,
) -> Result<(), PivotCapacityError> {
    if out.len() >= limit {
        return Err(PivotCapacityError::SheetBoundary);
    }
    let Some(list) = items.get(path.len()) else {
        out.push(path);
        return Ok(());
    };
    for item in list {
        let mut next = path.clone();
        next.push((*item).to_owned());
        expand(next, items, limit, out)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_ancestor_and_descendant_paths_share_one_checked_budget() {
        let existing = [
            vec!["A".to_owned(), "M".to_owned(), "1".to_owned()],
            vec!["B".to_owned(), "N".to_owned(), "2".to_owned()],
        ];
        let fields = [vec!["A", "B"], vec!["M", "N"], vec!["1", "2"]];
        let complete = |limit| missing_paths(
            existing.iter().map(Vec::as_slice),
            &[false, true, true],
            &fields,
            |sizes, added| {
                assert_eq!(sizes, &[2, 4, 8]);
                assert_eq!(added, 6);
                checked_total(2, added, 1, limit).map(|_| ()).ok_or(PivotCapacityError::SheetBoundary)
            },
        );
        assert_eq!(complete(7), Err(PivotCapacityError::SheetBoundary));
        let paths = complete(8).unwrap();
        assert_eq!(paths.len(), 6);
        assert_eq!(paths[0], ["A", "M", "2"]);
        assert_eq!(paths[5], ["B", "N", "1"]);
        let mut out = Vec::new();
        assert_eq!(expand(vec!["A".to_owned()], &fields, 1, &mut out), Err(PivotCapacityError::SheetBoundary));
        assert_eq!(out.len(), 1);
        let filtered = [vec!["A", "B"], vec!["M", "N"], vec![]];
        let empty = missing_paths(existing.iter().map(Vec::as_slice), &[true; 3], &filtered, |sizes, added| {
            assert_eq!(sizes, &[2, 2, 2]);
            assert_eq!(added, 0);
            Ok(())
        }).unwrap();
        assert!(empty.is_empty());
    }
}

#[cfg(test)]
mod m5p2d_sync;
