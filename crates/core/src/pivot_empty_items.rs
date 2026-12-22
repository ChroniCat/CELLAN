//! Items without records, for "show items with no data".
//!
//! Excel completes the report from the outside in. Below an item that has records, a field shows
//! its missing items only when the option is set for that field. An item without any record always
//! lists every item of the fields below it.

use crate::model::{Sheet, Value};
use crate::pivot::{GroupBy, typed_member_key};
use crate::pivot_engine::{AxisFieldExt, DistinctFieldItem, distinct_field_items_with_styles};
use crate::pivot_multi::AxisField;
use crate::sort_filter::{FxHashMap, FxHashSet};
use crate::style::StyleTable;

type Range = (u32, u32, u32, u32);

/// Buckets of a very fine grouping are not worth listing one by one.
const MAX_GROUP_ITEMS: usize = 10_000;

/// Every item of each field of an axis, or `None` when no field asks for items without data.
pub(crate) fn axis_members(
    sheet: &Sheet,
    styles: Option<&StyleTable>,
    source: Range,
    fields: &[AxisField],
    exts: &[AxisFieldExt],
) -> Option<Vec<Vec<DistinctFieldItem>>> {
    exts.iter().take(fields.len()).any(|e| e.show_all_items).then(|| {
        fields.iter().map(|field| {
            let mut items = distinct_field_items_with_styles(sheet, styles, source, field.col, &field.group);
            let known: FxHashSet<String> = items.iter().map(|item| item.key.clone()).collect();
            let mut added = FxHashSet::default();
            for key in group_members(&field.group, &items) {
                if !known.contains(&key) && added.insert(key.clone()) {
                    let label = crate::pivot::member_caption(&key).into_owned();
                    items.push(DistinctFieldItem { key, label });
                }
            }
            items
        }).collect()
    })
}

/// Items a grouping defines whether or not a record falls into them: all twelve months, every
/// number range between the limits. Open-ended groups such as years only have what the data has.
fn group_members(group: &GroupBy, present: &[DistinctFieldItem]) -> Vec<String> {
    let dates = |steps: u32, step: f64, offset: f64, part: &GroupBy| -> Vec<String> {
        (0..steps).map(|i| typed_member_key(&Value::Number(45_292.0 + f64::from(i) * step + offset), part, true)).collect()
    };
    let ranges = |start: f64, end: f64, step: f64, date: bool| -> Vec<String> {
        let count = ((end - start) / step).ceil();
        if !(count.is_finite() && step > 0.0 && (1.0..=MAX_GROUP_ITEMS as f64).contains(&count)) {
            return Vec::new();
        }
        (0..count as u32)
            .map(|i| (start + (f64::from(i) + 0.5) * step).min(end))
            .map(|n| typed_member_key(&Value::Number(if date { n.floor() } else { n }), group, date))
            .collect()
    };
    match group.part() {
        part @ (GroupBy::MonthOfYear | GroupBy::QuarterOfYear) => dates(366, 1.0, 0.0, part),
        part @ GroupBy::Hours => dates(24, 1.0 / 24.0, 1e-4, part),
        part @ GroupBy::Minutes => dates(60, 1.0 / 1_440.0, 1e-5, part),
        part @ GroupBy::Seconds => dates(60, 1.0 / 86_400.0, 1e-6, part),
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
        _ => Vec::new(),
    }
}

/// Paths to add so that the axis shows the items without records. `items` lists the items a
/// field may show, outermost field first; it is empty for a field that drops empty items anyway.
pub(crate) fn missing_paths<'a>(
    existing: impl Iterator<Item = &'a [String]>,
    show: &[bool],
    items: &[Vec<&str>],
    limit: usize,
) -> Vec<Vec<String>> {
    let depth = show.len();
    let mut known: Vec<FxHashSet<&[String]>> = vec![FxHashSet::default(); depth + 1];
    known[0].insert(&[]);
    for path in existing {
        for (level, set) in known.iter_mut().enumerate().skip(1) {
            set.insert(&path[..level]);
        }
    }
    let mut out = Vec::new();
    for level in (0..depth).filter(|&level| show[level]) {
        for parent in &known[level] {
            for item in &items[level] {
                let mut path = parent.to_vec();
                path.push((*item).to_owned());
                if !known[level + 1].contains(path.as_slice()) {
                    expand(path, items, limit, &mut out);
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
    out
}

fn expand(path: Vec<String>, items: &[Vec<&str>], limit: usize, out: &mut Vec<Vec<String>>) {
    if out.len() >= limit {
        return;
    }
    let Some(list) = items.get(path.len()) else {
        out.push(path);
        return;
    };
    for item in list {
        let mut next = path.clone();
        next.push((*item).to_owned());
        expand(next, items, limit, out);
    }
}
