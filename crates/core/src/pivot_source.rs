//! The source records and settings a pivot table is really calculated from.
//!
//! Calculation, drill-down, item counts and file export all start here, so they agree on four
//! rules that Excel applies before grouping: letter case does not separate items, a timeline
//! follows its date range instead of the dates that existed when it was set, automatic numeric
//! ranges follow the data, and calculated items are records of their own that count in totals.

use crate::formula::ErrKind;
use crate::model::{Cell, DateSystem, Sheet, Value};
use crate::pivot::{Agg, GroupBy, fold_case, member_caption, member_is_selected, member_key};
use crate::pivot_engine::{FieldSortMode, PivotTableModel, PivotTableOptions, SourceMembers, source_field_names, source_member_key};
use crate::pivot_multi::{CalcItemAst, eval_item_formula, native_item_formula, parse_item_formula};
use crate::sort_filter::{FxHashMap, FxHashSet};
use crate::store::{ColSlab, PAGE_ROWS};
use crate::style::StyleTable;
use std::borrow::Cow;

type Range = (u32, u32, u32, u32);

/// A cell, row or column format can turn the same serial into a different
/// pivot member. Keep only local versions, without pinning old style tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceFormats {
    display: u64,
    table: u64,
    count: usize,
    dates: DateSystem,
}

impl SourceFormats {
    pub fn capture(sheet: &Sheet, styles: &StyleTable, dates: DateSystem) -> Self {
        Self {
            display: sheet.display_style_revision(),
            table: styles.snapshot_id(),
            count: styles.len(),
            dates,
        }
    }

    pub fn matches(self, sheet: &Sheet, styles: &StyleTable, dates: DateSystem) -> bool {
        self.display == sheet.display_style_revision()
            && self.dates == dates
            && styles.contains_prefix(self.table, self.count)
    }
}

pub(crate) struct EffectivePivot<'a> {
    pub sheet: Cow<'a, Sheet>,
    pub model: PivotTableModel,
    /// Members that are calculated items. They sort after ordinary items.
    pub calc_members: Vec<String>,
    /// The same items in calculation order, for the file format.
    pub calc_items: Vec<BoundItem>,
}

/// A calculated item in the form Excel stores.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BoundItem {
    pub col: u32,
    pub name: String,
    pub formula: String,
}

/// Brings saved settings that describe a rule up to date with the source: columns follow their
/// headers, timelines and year filters pick up new dates, automatic ranges grow. Call before a
/// refresh so that the stored report, its dialogs and its file agree with the calculation.
pub fn settle(sheet: &Sheet, styles: &StyleTable, model: &mut PivotTableModel) -> bool {
    let mut changed = follow_columns(sheet, model);
    changed |= follow_selections(sheet, Some(styles), model);
    changed |= follow_number_ranges(sheet, model);
    changed | merge_page_slicers(model)
}

/// Calculated items that become native ones when the report is saved.
pub(crate) fn bound_items(sheet: &Sheet, styles: &StyleTable, model: &PivotTableModel) -> Vec<BoundItem> {
    if model.options.calc_items.is_empty() {
        return Vec::new();
    }
    effective(sheet, Some(styles), model).map(|real| real.calc_items).unwrap_or_default()
}

/// Moves fields to the columns that now carry their headers. A header that was only renamed
/// keeps its column, and a field whose column was replaced by another known one is dropped.
fn follow_columns(sheet: &Sheet, model: &mut PivotTableModel) -> bool {
    let first = model.spec.source.1;
    let names: Vec<String> = source_field_names(sheet, model.spec.source);
    let known = std::mem::replace(&mut model.options.source_fields, names.clone());
    if known.is_empty() || known == names {
        return false;
    }
    let position = |list: &[String], name: &str| list.iter().position(|n| fold_case(n) == fold_case(name));
    let target = |old: usize| match position(&names, &known[old]) {
        Some(new) => Some(new),
        None => names.get(old).filter(|name| position(&known, name).is_none()).map(|_| old),
    };
    if (0..known.len()).all(|old| target(old) == Some(old)) {
        return false;
    }
    let map = |col: u32| {
        let old = col.checked_sub(first)? as usize;
        if old >= known.len() { return Some(col) }
        target(old).map(|new| first + new as u32)
    };
    let source = model.spec.source;
    model.remap_source_columns_between(source, source, &map);
    true
}

/// `None` when the sheet and model can be used as they are.
pub(crate) fn effective<'a>(
    sheet: &'a Sheet,
    styles: Option<&StyleTable>,
    model: &PivotTableModel,
) -> Option<EffectivePivot<'a>> {
    let mut out = EffectivePivot { sheet: Cow::Borrowed(sheet), model: model.clone_for_compute(), calc_members: Vec::new(), calc_items: Vec::new() };
    let mut changed = prepare_rules(sheet, styles, &mut out.model);
    changed |= normalize_case(&mut out.sheet, &mut out.model, &mut Cow::Borrowed(&[]));
    if !model.options.calc_items.is_empty() {
        let fallback = StyleTable::default();
        changed |= add_calculated_items(&mut out, styles.unwrap_or(&fallback));
    }
    changed.then_some(out)
}

fn prepare_rules(sheet: &Sheet, styles: Option<&StyleTable>, model: &mut PivotTableModel) -> bool {
    let mut changed = follow_selections(sheet, styles, model);
    changed |= follow_number_ranges(sheet, model);
    changed |= merge_page_slicers(model);
    changed | show_empty_axes(model)
}

/// A page-specific date selection or calculated record can require separate
/// evaluation. A spelling change can always share one source and field map.
pub(crate) fn partition_source<'a>(
    sheet: &'a Sheet,
    styles: Option<&StyleTable>,
    model: &PivotTableModel,
    pages: &mut Cow<'_, [PivotTableModel]>,
) -> Option<(Cow<'a, Sheet>, PivotTableModel)> {
    let mut base = model.clone_for_compute();
    if prepare_rules(sheet, styles, &mut base) || !base.options.calc_items.is_empty() {
        return None;
    }
    let mut source = Cow::Borrowed(sheet);
    normalize_case(&mut source, &mut base, pages);
    Some((source, base))
}

fn normalize_case(
    sheet: &mut Cow<'_, Sheet>,
    model: &mut PivotTableModel,
    pages: &mut Cow<'_, [PivotTableModel]>,
) -> bool {
    let source = model.spec.source;
    let mut changed = false;
    for col in member_columns(model) {
        if let Some(variants) = case_variants(sheet, source, col) {
            unify_case(sheet.to_mut(), source, col, &variants);
            let key = |text: &str| member_key(&Value::text(text), &GroupBy::None);
            let names = variants.iter().map(|(from, to)| (key(from), key(to))).collect();
            rename_members(model, col, &names);
            for page in pages.to_mut() {
                rename_members(page, col, &names);
            }
            changed = true;
        }
    }
    changed
}

/// The used part of a source given as whole columns: from its header to the last filled row,
/// stopping above any of the `reports` placed in the same columns.
pub fn whole_column_source(sheet: &Sheet, source: Range, reports: &[Range]) -> Range {
    let (r1, c1, _, c2) = source;
    let limit = reports.iter()
        .filter(|r| r.0 > r1 && r.1 <= c2 && r.3 >= c1)
        .map(|r| r.0 - 1)
        .min()
        .unwrap_or(crate::sync::MAX_ROWS - 1);
    let last = crate::pivot_parts2::trim_trailing_empty_rows(sheet, r1, c1, limit, c2);
    (r1, c1, last.max(r1.saturating_add(1)).min(crate::sync::MAX_ROWS - 1), c2)
}

/// "Show items with no data on rows / columns" sets the option of every field on that axis.
fn show_empty_axes(model: &mut PivotTableModel) -> bool {
    let options = &mut model.options;
    let mut changed = false;
    for (all, exts) in [(options.show_empty_rows, &mut options.row_ext), (options.show_empty_cols, &mut options.col_ext)] {
        for ext in exts.iter_mut().filter(|ext| all && !ext.show_all_items) {
            ext.show_all_items = true;
            changed = true;
        }
    }
    changed
}

/// The sheet with one spelling per item in `col`, as the pivot table lists them.
pub fn canonical_source(sheet: &Sheet, source: Range, col: u32) -> Cow<'_, Sheet> {
    let mut out = Cow::Borrowed(sheet);
    if let Some(variants) = case_variants(sheet, source, col) {
        unify_case(out.to_mut(), source, col, &variants);
    }
    out
}

/// `canonical_source` for every field the report lists items of.
pub(crate) fn canonical_fields<'a>(sheet: &'a Sheet, model: &PivotTableModel) -> Cow<'a, Sheet> {
    let mut out = Cow::Borrowed(sheet);
    for col in member_columns(model) {
        if let Some(variants) = case_variants(sheet, model.spec.source, col) {
            unify_case(out.to_mut(), model.spec.source, col, &variants);
        }
    }
    out
}

fn member_columns(model: &PivotTableModel) -> std::collections::BTreeSet<u32> {
    let (_, c1, _, c2) = model.spec.source;
    model.spec.rows.iter().chain(&model.spec.cols).map(|f| f.col)
        .chain(model.spec.filters.iter().map(|f| f.col))
        .chain(model.options.slicer_filters.keys().copied())
        .filter(|col| (c1..=c2).contains(col))
        .collect()
}

fn data_rows(sheet: &Sheet, source: Range) -> Option<(u32, u32)> {
    let last = sheet.used_bounds()?.2.min(source.2);
    let first = source.0.checked_add(1)?;
    (first <= last).then_some((first, last))
}

fn has_upper(text: &str) -> bool {
    text.chars().any(|c| {
        if c.is_ascii() { c.is_ascii_uppercase() } else { !('\u{2e80}'..'\u{a000}').contains(&c) && matches!(fold_case(c.encode_utf8(&mut [0; 4])), Cow::Owned(_)) }
    })
}

/// Later spellings of an item mapped to the first one in the column. Usually there are none, so
/// the column is first checked for capital letters without hashing anything.
fn case_variants(sheet: &Sheet, source: Range, col: u32) -> Option<FxHashMap<Box<str>, Box<str>>> {
    let (first, last) = data_rows(sheet, source)?;
    let visit = |see: &mut dyn FnMut(&str) -> bool| {
        for (page, cells) in sheet.cells().iter_pages_in(first / PAGE_ROWS, last / PAGE_ROWS) {
            let Some(slab) = cells.cols.get(col) else { continue };
            let base = page * PAGE_ROWS;
            let rows = first.max(base)..=last.min(base + PAGE_ROWS - 1);
            match slab.as_ref() {
                ColSlab::Numbers(_) => {}
                ColSlab::Values(values) if values.dict_text().is_some() => {
                    let (codes, dict) = values.dict_text().unwrap_or_default();
                    let mut met = [false; 256];
                    for row in rows {
                        let Some(&code) = codes.get((row - base) as usize) else { break };
                        if !std::mem::replace(&mut met[usize::from(code)], true)
                            && let Some(Value::Text(text)) = dict.get(usize::from(code))
                            && !see(text)
                        {
                            return;
                        }
                    }
                }
                _ => {
                    for row in rows {
                        if let Value::Text(text) = sheet.value_ref(row, col).as_ref() && !see(text) {
                            return;
                        }
                    }
                }
            }
        }
    };
    let mut capitals = false;
    visit(&mut |text| {
        capitals = has_upper(text);
        !capitals
    });
    if !capitals {
        return None;
    }
    let mut seen: FxHashSet<Box<str>> = FxHashSet::default();
    let mut first_spelling: FxHashMap<Box<str>, Box<str>> = FxHashMap::default();
    let mut variants: FxHashMap<Box<str>, Box<str>> = FxHashMap::default();
    visit(&mut |text| {
        if !seen.contains(text) {
            seen.insert(text.into());
            match first_spelling.entry(fold_case(text).into()) {
                std::collections::hash_map::Entry::Vacant(slot) => { slot.insert(text.into()); }
                std::collections::hash_map::Entry::Occupied(slot) => { variants.insert(text.into(), slot.get().clone()); }
            }
        }
        true
    });
    (!variants.is_empty()).then_some(variants)
}

fn unify_case(sheet: &mut Sheet, source: Range, col: u32, variants: &FxHashMap<Box<str>, Box<str>>) {
    let Some((first, last)) = data_rows(sheet, source) else { return };
    sheet.loading = true;
    for row in first..=last {
        let spelling = match sheet.value_ref(row, col).as_ref() {
            Value::Text(text) => variants.get(text.as_ref()).cloned(),
            _ => None,
        };
        if let Some(text) = spelling {
            sheet.set(row, col, Cell { value: Value::text(text.as_ref()), formula: None });
        }
    }
}

/// Points saved selections, captions and orders at the spelling the report now uses.
fn rename_members(model: &mut PivotTableModel, col: u32, names: &FxHashMap<String, String>) {
    let rename = |name: &mut String| if let Some(to) = names.get(name) { name.clone_from(to) };
    // Both spellings may be listed. For exclusions one of them is enough to hide the item.
    let rename_all = |list: &mut Vec<String>| {
        list.iter_mut().for_each(rename);
        let mut seen = std::collections::HashSet::new();
        list.retain(|name| seen.insert(name.clone()));
    };
    for filter in model.spec.filters.iter_mut().filter(|f| f.col == col) {
        rename_all(&mut filter.keep);
    }
    if let Some(keep) = model.options.slicer_filters.get_mut(&col) {
        rename_all(keep);
    }
    for (base_col, item) in model.spec.values.iter_mut().filter_map(|v| v.base.as_mut()) {
        if *base_col == col {
            rename(item);
        }
    }
    let options = &mut model.options;
    for (axis, exts, collapsed) in [
        (&mut model.spec.rows, &mut options.row_ext, &mut options.collapsed_rows),
        (&mut model.spec.cols, &mut options.col_ext, &mut options.collapsed_cols),
    ] {
        for (depth, field) in axis.iter_mut().enumerate().filter(|(_, f)| f.col == col) {
            if let GroupBy::Manual(groups) = &mut field.group {
                let mut merged = groups.as_ref().clone();
                for (from, to) in names {
                    if let Some(group) = merged.remove(from) {
                        merged.entry(to.clone()).or_insert(group);
                    }
                }
                *groups = std::sync::Arc::new(merged);
            }
            if field.group != GroupBy::None {
                continue;
            }
            if let Some(ext) = exts.get_mut(depth) {
                rename_all(&mut ext.hidden_items);
                rename_all(&mut ext.manual_order);
                rename_all(&mut ext.collapsed_items);
                for (from, to) in names {
                    if let Some(caption) = ext.item_captions.remove(from) {
                        ext.item_captions.entry(to.clone()).or_insert(caption);
                    }
                }
            }
            collapsed.iter_mut().filter_map(|path| path.get_mut(depth)).for_each(rename);
        }
    }
}

fn iso_day(value: &Value, sys: DateSystem) -> Option<String> {
    let (y, m, d) = crate::formula::with_date_system(sys, || crate::pivot::parse_date_ymd(value))?;
    Some(format!("{y:04}-{m:02}-{d:02}"))
}

/// Which number formats show a date.
#[derive(Clone, Copy)]
pub(crate) enum DateFormats<'a> {
    Table(&'a StyleTable),
    /// Remembered from the last calculation, when no style table is at hand.
    Known(Option<&'a crate::pivot_field_filter::date::DateStyles>),
}

impl DateFormats<'_> {
    fn contains(&self, id: u16) -> bool {
        match self {
            Self::Table(styles) => crate::style::is_calendar_format(&styles.get(id).format),
            Self::Known(dates) => dates.is_some_and(|d| d.contains(id)),
        }
    }
}

/// The different values of a source column in order of first appearance. The flag tells a
/// number in a date format from the same number in another one.
type ColumnValues = std::rc::Rc<Vec<(Value, bool)>>;

/// Everything `column_values` reads, without keeping a sheet alive.
#[derive(Clone, PartialEq)]
struct ColumnKey {
    sheet: u64,
    cells: crate::store::CellVersion,
    cell_styles: crate::store::CellVersion,
    row_styles: crate::layout::AxisStyles,
    col_style: u16,
    style_table: u64,
    rows: (u32, u32),
    col: u32,
}

/// Columns kept per thread. Reports connected to one slicer read the same one in turn.
const REMEMBERED_COLUMNS: usize = 4;
/// A column with more different values than this is read again instead of being kept.
const REMEMBERED_VALUES: usize = 50_000;

thread_local! {
    static COLUMNS: std::cell::RefCell<Vec<(ColumnKey, ColumnValues)>> = const { std::cell::RefCell::new(Vec::new()) };
    #[cfg(test)]
    static COLUMN_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(test)]
    static FORMATS_CHECKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn column_values(sheet: &Sheet, formats: DateFormats<'_>, rows: (u32, u32), col: u32) -> ColumnValues {
    let key = match formats {
        DateFormats::Table(styles) => ColumnKey {
            sheet: sheet.identity,
            cells: sheet.cell_version().clone(),
            cell_styles: sheet.styles.version().clone(),
            row_styles: sheet.row_styles.clone(),
            col_style: sheet.col_styles.get(&col).copied().unwrap_or(0),
            style_table: styles.snapshot_id(),
            rows,
            col,
        },
        DateFormats::Known(_) => return std::rc::Rc::new(read_column_values(sheet, formats, rows, col)),
    };
    let known = COLUMNS.with_borrow_mut(|kept| {
        let at = kept.iter().position(|(k, _)| *k == key)?;
        let hit = kept.remove(at);
        let values = hit.1.clone();
        kept.push(hit);
        Some(values)
    });
    if let Some(values) = known {
        return values;
    }
    let values = std::rc::Rc::new(read_column_values(sheet, formats, rows, col));
    if values.len() <= REMEMBERED_VALUES {
        COLUMNS.with_borrow_mut(|kept| {
            // An older state of the same column is never asked for again.
            kept.retain(|(k, _)| (k.sheet, k.col) != (key.sheet, key.col));
            if kept.len() >= REMEMBERED_COLUMNS {
                kept.remove(0);
            }
            kept.push((key, values.clone()));
        });
    }
    values
}

fn read_column_values(sheet: &Sheet, formats: DateFormats<'_>, (first, last): (u32, u32), col: u32) -> Vec<(Value, bool)> {
    #[cfg(test)]
    COLUMN_READS.with(|n| n.set(n.get() + 1));
    let mut out = Vec::new();
    let mut calendar: FxHashMap<u16, bool> = FxHashMap::default();
    let mut in_date_format = |id: u16| *calendar.entry(id).or_insert_with(|| {
        #[cfg(test)]
        FORMATS_CHECKED.with(|n| n.set(n.get() + 1));
        formats.contains(id)
    });
    let mut numbers: FxHashSet<(u64, bool)> = FxHashSet::default();
    let mut texts: FxHashSet<Box<str>> = FxHashSet::default();
    // Empty, the two logical values and one per error.
    let mut others: Vec<Value> = Vec::new();
    let mut previous = None;
    for page in first / PAGE_ROWS..=last / PAGE_ROWS {
        let base = page * PAGE_ROWS;
        let (from, to) = (first.max(base), last.min(base + (PAGE_ROWS - 1)));
        // Without formats of their own the rows of a page share the column's.
        let shared = (!sheet.styles.has_any_in_col_range(from, to, col)
            && !sheet.row_styles.intersects_range(from, to))
            .then(|| in_date_format(sheet.style_of(from, col)));
        for row in from..=to {
            let value = sheet.value_ref(row, col);
            match value.as_ref() {
                Value::Number(n) => {
                    let date = shared.unwrap_or_else(|| in_date_format(sheet.style_of(row, col)));
                    let seen = (n.to_bits(), date);
                    // Records are often in date order.
                    if previous == Some(seen) {
                        continue;
                    }
                    previous = Some(seen);
                    if numbers.insert(seen) {
                        out.push((value.into_owned(), date));
                    }
                }
                Value::Text(text) => {
                    if !texts.contains(text.as_ref()) {
                        texts.insert(text.as_ref().into());
                        out.push((value.into_owned(), false));
                    }
                }
                other => {
                    if !others.contains(other) {
                        others.push(other.clone());
                        out.push((value.into_owned(), false));
                    }
                }
            }
        }
    }
    out
}

/// Source members of a date field inside an inclusive range of ISO dates. A range without any
/// record still selects something, since an empty selection means "no filter".
pub(crate) fn timeline_members(
    sheet: &Sheet,
    formats: DateFormats<'_>,
    source: Range,
    col: u32,
    (from, to): (&str, &str),
    sys: DateSystem,
) -> Vec<String> {
    let day = |text: &str| text.trim().get(..10).unwrap_or(text.trim()).to_owned();
    let (from, to) = (day(from), day(to));
    let mut members = std::collections::BTreeSet::new();
    if let Some(rows) = data_rows(sheet, source) {
        let mut dated = false;
        let mut plain = std::collections::BTreeSet::new();
        for (value, calendar) in column_values(sheet, formats, rows, col).iter() {
            let date = match value {
                Value::Number(n) => *calendar && crate::formula::serial_to_date_in(sys, *n).is_some(),
                Value::Text(_) => false,
                _ => continue,
            };
            dated |= date;
            if iso_day(value, sys).is_some_and(|d| d >= from && d <= to) {
                let key = crate::pivot::typed_member_key(value, &GroupBy::None, date);
                if date { members.insert(key); } else { plain.insert(key); }
            }
        }
        // Without real date cells the field holds dates typed as text or bare serials.
        if !dated {
            members = plain;
        }
    }
    if members.is_empty() {
        let serial = crate::clipboard_xmlss::iso_to_serial(sys, &from).map_or(0.0, |(serial, _)| serial);
        members.insert(crate::pivot::typed_member_key(&Value::Number(serial), &GroupBy::None, true));
    }
    members.into_iter().collect()
}

// Empty keep means "all". A reserved, non-numeric date key cannot be
// produced by any source cell (literal prefixed text is escaped).
pub(crate) const NO_MEMBER: &str = "\u{e000}pt:d!";

/// A timeline keeps the dates in its range and a year filter the dates in its years, including
/// dates entered after they were set.
fn follow_selections(sheet: &Sheet, styles: Option<&StyleTable>, model: &mut PivotTableModel) -> bool {
    let sys = crate::formula::current_date_system();
    let source = model.spec.source;
    let mut changed = false;
    let groups = std::mem::take(&mut model.options.page_groups);
    for (&col, (group, labels)) in &groups {
        let Some(filter) = model.spec.filters.iter_mut().find(|f| f.col == col) else { continue };
        let Some(rows) = data_rows(sheet, source).filter(|_| !filter.keep.is_empty()) else { continue };
        let formats = date_formats(styles, model.last_meta.date_styles.as_ref());
        let mut keep = std::collections::BTreeSet::new();
        let mut met: FxHashSet<String> = FxHashSet::default();
        let predicates: Vec<_> = std::iter::once((group, labels))
            .chain(model.options.additional_page_groups.get(&col).into_iter().flatten().map(|(mode, keys)| (mode, keys)))
            .map(|(group, keys)| (group, keys.iter().map(String::as_str).collect::<FxHashSet<_>>())).collect();
        for (value, calendar) in column_values(sheet, formats, rows, col).iter() {
            let date = matches!(value, Value::Number(n)
                if *calendar && crate::formula::serial_to_date_in(sys, *n).is_some());
            let key = crate::pivot::typed_member_key(value, &GroupBy::None, date);
            // Of the values that make up one item, the first decides its group.
            if met.insert(key.clone()) && predicates.iter().all(|(group, keys)|
                keys.contains(member_key(value, group).as_str())) {
                keep.insert(key);
            }
        }
        let saved: std::collections::BTreeSet<&String> = filter.keep.iter().collect();
        if keep.is_empty() { keep.insert(NO_MEMBER.into()); }
        if !keep.iter().eq(saved) {
            filter.keep = keep.into_iter().collect();
            changed = true;
        }
    }
    model.options.page_groups = groups;
    let ranges: Vec<_> = model.options.slicers.iter().filter(|s| s.timeline)
        .filter_map(|s| Some((s.col, s.timeline_range.clone()?))).collect();
    for (col, (from, to)) in ranges {
        if !(source.1..=source.3).contains(&col) {
            continue;
        }
        let page = model.spec.filters.iter().position(|f| f.col == col);
        let keep = match page {
            Some(i) => &model.spec.filters[i].keep,
            None => model.options.slicer_filters.get(&col).map_or(&[][..], |keep| keep),
        };
        // Cleared or replaced by another selection since the range was chosen.
        let inside = |key: &String| {
            let value = crate::pivot::member_number(key).map_or_else(|| Value::text(member_caption(key).as_ref()), Value::Number);
            iso_day(&value, sys).is_some_and(|d| {
                d.as_str() >= from.get(..10).unwrap_or(&from) && d.as_str() <= to.get(..10).unwrap_or(&to)
            })
        };
        if keep.is_empty() || !keep.iter().all(inside) {
            continue;
        }
        let formats = date_formats(styles, model.last_meta.date_styles.as_ref());
        let members = timeline_members(sheet, formats, source, col, (&from, &to), sys);
        let saved: FxHashSet<&str> = keep.iter().map(String::as_str).collect();
        if members.len() == keep.len() && members.iter().all(|m| saved.contains(m.as_str())) {
            continue;
        }
        changed = true;
        match page {
            Some(i) => model.spec.filters[i].keep = members,
            None => { model.options.slicer_filters.insert(col, members); }
        }
    }
    changed
}

fn date_formats<'a>(
    styles: Option<&'a StyleTable>, known: Option<&'a crate::pivot_field_filter::date::DateStyles>,
) -> DateFormats<'a> {
    styles.map_or(DateFormats::Known(known), DateFormats::Table)
}

/// "Automatic" start and end of a numeric grouping mean the smallest and largest value.
fn follow_number_ranges(sheet: &Sheet, model: &mut PivotTableModel) -> bool {
    let source = model.spec.source;
    let mut changed = false;
    for field in model.spec.rows.iter_mut().chain(&mut model.spec.cols) {
        let GroupBy::BoundedBucket { start, end, auto_start, auto_end, .. } = &mut field.group else { continue };
        if !*auto_start && !*auto_end {
            continue;
        }
        let Some((first, last)) = data_rows(sheet, source) else { continue };
        let (mut low, mut high) = (*start, *end);
        for (_, cell) in sheet.iter_rect_views((first, field.col, last, field.col)) {
            if let Value::Number(n) = cell.value().as_ref() && n.is_finite() {
                low = low.min(*n);
                high = high.max(*n);
            }
        }
        if *auto_start && low < *start {
            *start = low;
            changed = true;
        }
        if *auto_end && high > *end {
            *end = high;
            changed = true;
        }
    }
    changed
}

/// A field in the filter area shares its selection with a slicer for the same field.
fn merge_page_slicers(model: &mut PivotTableModel) -> bool {
    let mut changed = false;
    for filter in &mut model.spec.filters {
        if let Some(keep) = model.options.slicer_filters.remove(&filter.col) {
            changed = true;
            if filter.keep.is_empty() {
                filter.keep = keep;
            }
        }
    }
    changed
}

/// The selection a slicer shows for a field: the page filter when there is one.
fn picked(model: &PivotTableModel, col: u32) -> &[String] {
    model.spec.filters.iter().find(|f| f.col == col).map(|f| f.keep.as_slice())
        .or_else(|| model.options.slicer_filters.get(&col).map(Vec::as_slice))
        .unwrap_or(&[])
}

/// A slicer and the item list of the same field are two views of one selection. After an edit
/// the side that was not touched follows the one that was, so the two never contradict each
/// other. Date ranges behind a selection are dropped once the selection is chosen by hand.
pub fn settle_selection(sheet: &Sheet, styles: &StyleTable, before: &PivotTableModel, after: &mut PivotTableModel) -> bool {
    let source = after.spec.source;
    if before.source_sheet != after.source_sheet || before.spec.source != source {
        return false;
    }
    after.ensure_ext_synced();
    let cols: std::collections::BTreeSet<u32> = after.options.slicers.iter().map(|s| s.col)
        .chain(after.options.slicer_filters.keys().copied())
        .chain(before.options.slicer_filters.keys().copied())
        .chain(after.options.page_groups.keys().copied())
        .filter(|col| (source.1..=source.3).contains(col))
        .collect();
    let mut changed = false;
    for col in cols {
        let hidden = |model: &PivotTableModel| -> Option<Vec<String>> {
            model.spec.rows.iter().zip(&model.options.row_ext)
                .chain(model.spec.cols.iter().zip(&model.options.col_ext))
                .find(|(field, _)| field.col == col && field.group == GroupBy::None)
                .map(|(_, ext)| ext.hidden_items.clone())
        };
        let (old_hidden, new_hidden) = (hidden(before), hidden(after));
        let old_pick = picked(before, col).to_vec();
        let list_changed = new_hidden.clone().unwrap_or_default() != old_hidden.unwrap_or_default();
        let pick_changed = picked(after, col) != old_pick;
        let on_page = after.spec.filters.iter().any(|f| f.col == col);
        if let Some(new_hidden) = new_hidden.filter(|_| !on_page && (list_changed || pick_changed)) {
            let items = std::cell::OnceCell::new();
            let members = |exclude: bool, list: &[String]| -> Vec<String> {
                let set: std::collections::HashSet<&str> = list.iter().map(String::as_str).collect();
                items.get_or_init(|| crate::pivot_engine::distinct_field_items_with_styles(
                    sheet, Some(styles), source, col, &GroupBy::None,
                )).iter().filter(|item| member_is_selected(&item.key, &set) != exclude).map(|item| item.key.clone()).collect()
            };
            if list_changed {
                let visible = if new_hidden.is_empty() { Vec::new() } else { members(true, &new_hidden) };
                if visible.is_empty() {
                    after.options.slicer_filters.remove(&col);
                } else if !old_pick.is_empty() && members(false, &old_pick) == visible {
                    after.options.slicer_filters.insert(col, old_pick.clone());
                } else {
                    after.options.slicer_filters.insert(col, visible);
                }
            } else {
                let keep = picked(after, col).to_vec();
                let list = if keep.is_empty() { Vec::new() } else { members(true, &keep) };
                let options = &mut after.options;
                for (_, ext) in after.spec.rows.iter().zip(&mut options.row_ext)
                    .chain(after.spec.cols.iter().zip(&mut options.col_ext))
                    .filter(|(field, _)| field.col == col && field.group == GroupBy::None)
                {
                    ext.hidden_items.clone_from(&list);
                }
            }
            changed = true;
        }
        let mut now = picked(after, col).to_vec();
        let mut then = old_pick;
        now.sort_unstable();
        then.sort_unstable();
        if now == then {
            continue;
        }
        for slicer in after.options.slicers.iter_mut().filter(|s| s.timeline && s.col == col && s.timeline_range.is_some()) {
            if before.options.slicers.iter().any(|s| s.id == slicer.id && s.timeline_range == slicer.timeline_range) {
                slicer.timeline_range = None;
                changed = true;
            }
        }
        if after.options.page_groups.get(&col).is_some_and(|rule| before.options.page_groups.get(&col) == Some(rule)) {
            after.options.page_groups.remove(&col);
            after.options.additional_page_groups.remove(&col);
            changed = true;
        }
    }
    changed
}

struct KeepFilter<'a> {
    members: SourceMembers<'a>,
    col: u32,
    keep: FxHashSet<&'a str>,
    allowed: Vec<bool>,
}

/// One calculated item bound to the field it extends.
struct CalcItem {
    name: String,
    col: u32,
    ast: CalcItemAst,
    refs: Vec<String>,
}

/// Turns calculated items into source records: one per combination of the other fields, holding
/// the formula result for every value field. Totals then include them exactly as in Excel.
/// Items that do not fit this model stay in `calc_items` and are appended as a plain row.
fn add_calculated_items(out: &mut EffectivePivot<'_>, styles: &StyleTable) -> bool {
    let spec = &out.model.spec;
    if spec.values.is_empty() || spec.values.iter().any(|v| v.agg != Agg::Sum) {
        return false;
    }
    let mut order: Vec<usize> = (0..out.model.options.calc_items.len()).collect();
    let solve_order = |i: usize| {
        let name = &out.model.options.calc_items[i].0;
        out.model.options.solve_order.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map_or(i32::MAX, |(_, o)| *o)
    };
    order.sort_by_key(|&i| (solve_order(i), i));
    let mut done = Vec::new();
    for i in order {
        let (name, formula) = out.model.options.calc_items[i].clone();
        if let Some(item) = bind_item(out, styles, &name, &formula)
            && append_records(out, styles, &item)
        {
            out.calc_members.push(member_key(&Value::text(item.name.as_str()), &GroupBy::None));
            let names = source_field_names(&out.sheet, out.model.spec.source);
            let field = crate::pivot_engine::native_name(&names[(item.col - out.model.spec.source.1) as usize]);
            let formula = native_item_formula(&item.ast, 0, &|i| {
                format!("{field}[{}]", crate::pivot_engine::native_name(&member_caption(&item.refs[i])))
            });
            out.calc_items.push(BoundItem { col: item.col, name: item.name, formula });
            done.push(i);
        }
    }
    done.sort_unstable();
    for i in done.iter().rev() {
        out.model.options.calc_items.remove(*i);
    }
    !done.is_empty()
}

fn bind_item(out: &EffectivePivot<'_>, styles: &StyleTable, name: &str, formula: &str) -> Option<CalcItem> {
    let name = name.trim();
    let spec = &out.model.spec;
    let source = spec.source;
    let (first, last) = data_rows(&out.sheet, source)?;
    if name.is_empty() {
        return None;
    }
    let headers = source_field_names(&out.sheet, source);
    let folded_name = fold_case(name);
    for field in spec.rows.iter().chain(&spec.cols) {
        let col = field.col;
        let used = spec.rows.iter().chain(&spec.cols).filter(|f| f.col == col).count()
            + spec.filters.iter().filter(|f| f.col == col).count()
            + spec.values.iter().filter(|v| v.col == col).count();
        if field.group != GroupBy::None || used != 1 || !(source.1..=source.3).contains(&col) {
            continue;
        }
        let mut members: FxHashMap<String, String> = FxHashMap::default();
        let mut ids = SourceMembers::new(&out.sheet, styles, col, &GroupBy::None);
        let mut known = 0;
        for row in first..=last {
            if ids.id(row) == known {
                known += 1;
                let key = source_member_key(&out.sheet, styles, row, col, &GroupBy::None);
                members.entry(fold_case(&member_caption(&key)).into_owned()).or_insert(key);
            }
        }
        if members.contains_key(folded_name.as_ref()) {
            continue;
        }
        let field_name = headers.get((col - source.1) as usize)?;
        let refs = std::cell::RefCell::new(Vec::<String>::new());
        let find = |owner: Option<&str>, item: &str| {
            if owner.is_some_and(|owner| fold_case(owner.trim()) != fold_case(field_name.trim())) {
                return None;
            }
            let key = members.get(fold_case(item.trim()).as_ref())?;
            let mut refs = refs.borrow_mut();
            Some(refs.iter().position(|k| k == key).unwrap_or_else(|| {
                refs.push(key.clone());
                refs.len() - 1
            }))
        };
        if let Some(ast) = parse_item_formula(formula, &find) {
            let refs = refs.into_inner();
            if !refs.is_empty() {
                return Some(CalcItem { name: name.to_owned(), col, ast, refs });
            }
        }
    }
    None
}

#[derive(Clone, Copy, Default)]
enum Total {
    #[default]
    Missing,
    Sum(f64),
    Failed(ErrKind),
}

fn append_records(out: &mut EffectivePivot<'_>, styles: &StyleTable, item: &CalcItem) -> bool {
    let sheet = out.sheet.as_ref();
    let spec = &out.model.spec;
    let source = spec.source;
    let Some((first, last)) = data_rows(sheet, source) else { return false };
    let mut filters: Vec<KeepFilter<'_>> = spec.filters.iter().map(|f| (f.col, &f.keep))
        .chain(out.model.options.slicer_filters.iter().map(|(col, keep)| (*col, keep)))
        .filter(|(col, keep)| !keep.is_empty() && *col != item.col)
        .map(|(col, keep)| KeepFilter {
            members: SourceMembers::new(sheet, styles, col, &GroupBy::None),
            col,
            keep: keep.iter().map(String::as_str).collect(),
            allowed: Vec::new(),
        })
        .collect();
    let mut axes: Vec<SourceMembers<'_>> = spec.rows.iter().chain(&spec.cols).filter(|f| f.col != item.col)
        .map(|f| SourceMembers::new(sheet, styles, f.col, &f.group)).collect();
    let fixed: FxHashSet<u32> = spec.rows.iter().chain(&spec.cols).map(|f| f.col)
        .chain(filters.iter().map(|f| f.col)).chain(spec.filters.iter().map(|f| f.col)).collect();
    let measures: Vec<u32> = (source.1..=source.3).filter(|col| !fixed.contains(col)).collect();
    if spec.values.iter().any(|v| !measures.contains(&v.col)) {
        return false;
    }
    let mut targets = SourceMembers::new(sheet, styles, item.col, &GroupBy::None);
    let mut target_refs: Vec<Option<usize>> = Vec::new();
    let mut slots: FxHashMap<Box<[u32]>, usize> = FxHashMap::default();
    let mut groups: Vec<(u32, Vec<Total>)> = Vec::new();
    'rows: for row in first..=last {
        let target = targets.id(row) as usize;
        if target == target_refs.len() {
            let key = source_member_key(sheet, styles, row, item.col, &GroupBy::None);
            target_refs.push(item.refs.iter().position(|r| *r == key));
        }
        let Some(reference) = target_refs[target] else { continue };
        for filter in &mut filters {
            let id = filter.members.id(row) as usize;
            if id == filter.allowed.len() {
                let key = source_member_key(sheet, styles, row, filter.col, &GroupBy::None);
                filter.allowed.push(member_is_selected(&key, &filter.keep));
            }
            if !filter.allowed[id] {
                continue 'rows;
            }
        }
        let path: Box<[u32]> = axes.iter_mut().map(|axis| axis.id(row)).collect();
        let slot = *slots.entry(path).or_insert_with(|| {
            groups.push((row, vec![Total::Missing; item.refs.len() * measures.len()]));
            groups.len() - 1
        });
        for (i, &col) in measures.iter().enumerate() {
            let total = &mut groups[slot].1[reference * measures.len() + i];
            match (sheet.value_ref(row, col).as_ref(), *total) {
                (Value::Error(e), Total::Missing | Total::Sum(_)) => *total = Total::Failed(*e),
                (Value::Number(n), Total::Missing) => *total = Total::Sum(*n),
                (Value::Number(n), Total::Sum(sum)) => *total = Total::Sum(sum + n),
                _ => {}
            }
        }
    }
    let Some(end) = source.2.checked_add(groups.len() as u32).filter(|end| *end < crate::sync::MAX_ROWS) else {
        return false;
    };
    let records: Vec<Vec<Value>> = groups.iter().map(|(template, totals)| {
        (source.1..=source.3).map(|col| {
            if col == item.col {
                return Value::text(item.name.as_str());
            }
            let Some(i) = measures.iter().position(|m| *m == col) else {
                return sheet.value_ref(*template, col).into_owned();
            };
            let total = |reference: usize| totals[reference * measures.len() + i];
            if (0..item.refs.len()).all(|r| matches!(total(r), Total::Missing)) {
                return Value::Empty;
            }
            match eval_item_formula(&item.ast, &|reference| match total(reference) {
                Total::Missing => Ok(0.0),
                Total::Sum(sum) => Ok(sum),
                Total::Failed(e) => Err(e),
            }) {
                Ok(n) if n.is_finite() => Value::Number(n),
                Ok(_) => Value::Error(ErrKind::Num),
                Err(e) => Value::Error(e),
            }
        }).collect()
    }).collect();
    let templates: Vec<u32> = groups.into_iter().map(|(row, _)| row).collect();
    let target = out.sheet.to_mut();
    target.loading = true;
    for ((record, template), row) in records.into_iter().zip(templates).zip(source.2 + 1..) {
        for (value, col) in record.into_iter().zip(source.1..) {
            target.set(row, col, Cell { value, formula: None });
            let style = target.style_of(template, col);
            if target.style_of(row, col) != style {
                target.set_style(row, col, style);
            }
        }
    }
    out.model.spec.source.2 = end;
    true
}

impl PivotTableOptions {
    /// Follows a change of the value field list. `lookup` maps an old position among value and
    /// calculated fields to the new one; settings that used a removed field are dropped.
    pub fn remap_value_indices(&mut self, lookup: impl Fn(usize) -> Option<usize>) {
        for ext in self.row_ext.iter_mut().chain(&mut self.col_ext) {
            ext.sort = match ext.sort {
                FieldSortMode::ValueAsc(i) => lookup(i).map_or(FieldSortMode::Source, FieldSortMode::ValueAsc),
                FieldSortMode::ValueDesc(i) => lookup(i).map_or(FieldSortMode::Source, FieldSortMode::ValueDesc),
                other => other,
            };
            ext.top_n = ext.top_n.and_then(|mut filter| {
                filter.value_idx = lookup(filter.value_idx)?;
                Some(filter)
            });
            ext.value_filter = ext.value_filter.take().and_then(|(old, rule)| lookup(old).map(|new| (new, rule)));
        }
    }

    /// Removes a calculated field and everything that ranked by it.
    pub fn remove_calc_field(&mut self, index: usize, value_fields: usize) -> (String, String) {
        let removed = self.calc_fields.remove(index);
        let position = value_fields + index;
        self.remap_value_indices(|old| match old.cmp(&position) {
            std::cmp::Ordering::Less => Some(old),
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(old - 1),
        });
        removed
    }
}

impl PivotTableModel {
    /// Whether `self` and `other` can safely share one PivotCache (and therefore a single
    /// slicer/timeline cache) in OOXML.
    pub fn can_share_slicer_cache(&self, other: &Self, wb: &crate::model::Workbook) -> bool {
        crate::pivot_parts2::cache_share_key(self, wb)
            == crate::pivot_parts2::cache_share_key(other, wb)
            && crate::pivot_parts2::could_share_cache(self, other, wb)
    }

    /// Moves every reference to a source column. Fields whose column is gone (`None`) are
    /// dropped together with the settings that depend on them. Returns whether anything changed.
    pub fn remap_source_columns(&mut self, map: &dyn Fn(u32) -> Option<u32>) -> bool {
        let old_src = self.spec.source;
        let mut min_new: Option<u32> = None;
        let mut max_new: Option<u32> = None;
        for col in old_src.1..=old_src.3 {
            if let Some(nc) = map(col) {
                min_new = Some(min_new.map_or(nc, |m| m.min(nc)));
                max_new = Some(max_new.map_or(nc, |m| m.max(nc)));
            }
        }
        if let (Some(lo), Some(hi)) = (min_new, max_new) {
            self.remap_source_columns_between(old_src, (old_src.0, lo, old_src.2, hi), map)
        } else {
            let mut changed = self.remap_source_columns_core(map).0;
            for preserved in [
                &mut self.preserved_formats_xml,
                &mut self.preserved_cf_xml,
                &mut self.preserved_chart_formats_xml,
            ] {
                if preserved.take().is_some() {
                    changed = true;
                }
            }
            changed
        }
    }

    /// Like [`Self::remap_source_columns`], using explicit pre-/post-transform source rectangles
    /// so relative cache-field indices in preserved `<formats>` / `<conditionalFormats>` /
    /// `<chartFormats>` fragments are accurately remapped or dropped.
    pub fn remap_source_columns_between(
        &mut self,
        old_source: (u32, u32, u32, u32),
        new_source: (u32, u32, u32, u32),
        map: &dyn Fn(u32) -> Option<u32>,
    ) -> bool {
        let (mut changed, kept_values) = self.remap_source_columns_core(map);
        if self.preserved_formats_xml.is_none()
            && self.preserved_cf_xml.is_none()
            && self.preserved_chart_formats_xml.is_none()
        {
            return changed;
        }
        let old_c1 = old_source.1;
        let old_n_fields = (old_source.3.saturating_sub(old_source.1) + 1) as usize;
        let new_c1 = new_source.1;
        let new_n_fields = (new_source.3.saturating_sub(new_source.1) + 1) as usize;
        let field_map = |old_f: usize| -> Option<usize> {
            let old_col = old_c1.checked_add(u32::try_from(old_f).ok()?)?;
            let new_col = map(old_col)?;
            let new_f = new_col.checked_sub(new_c1)? as usize;
            (new_f < new_n_fields).then_some(new_f)
        };
        let schema_changed = old_n_fields != new_n_fields
            || (0..old_n_fields).any(|old_f| field_map(old_f) != Some(old_f));
        let values_dropped = kept_values.contains(&false);
        if !schema_changed && !values_dropped {
            return changed;
        }
        let val_remap = |old: usize| -> Option<usize> {
            match kept_values.get(old) {
                Some(false) => None,
                _ => Some(old - kept_values.iter().take(old).filter(|k| !**k).count()),
            }
        };
        let val_map_opt: Option<&dyn Fn(usize) -> Option<usize>> =
            values_dropped.then_some(&val_remap as &dyn Fn(usize) -> Option<usize>);
        for (slot, container_tag, child_tag) in [
            (&mut self.preserved_formats_xml, "formats", "format"),
            (
                &mut self.preserved_cf_xml,
                "conditionalFormats",
                "conditionalFormat",
            ),
            (
                &mut self.preserved_chart_formats_xml,
                "chartFormats",
                "chartFormat",
            ),
        ] {
            if let Some(raw) = slot.as_deref() {
                let updated = crate::pivot_parts2::remap_preserved_xml_fragment(
                    raw,
                    container_tag,
                    child_tag,
                    old_n_fields,
                    schema_changed,
                    &field_map,
                    val_map_opt,
                );
                if updated.as_deref() != Some(raw) {
                    *slot = updated;
                    changed = true;
                }
            }
        }
        changed
    }

    fn remap_source_columns_core(&mut self, map: &dyn Fn(u32) -> Option<u32>) -> (bool, Vec<bool>) {
        self.ensure_ext_synced();
        let mut changed = false;
        let mut follow = |col: &mut u32| match map(*col) {
            Some(new) => {
                changed |= new != *col;
                *col = new;
                true
            }
            None => {
                changed = true;
                false
            }
        };
        let options = &mut self.options;
        for (axis, exts, collapsed) in [
            (&mut self.spec.rows, &mut options.row_ext, &mut options.collapsed_rows),
            (&mut self.spec.cols, &mut options.col_ext, &mut options.collapsed_cols),
        ] {
            let kept: Vec<bool> = axis.iter_mut().map(|field| follow(&mut field.col)).collect();
            if let Some(first) = kept.iter().position(|keep| !keep) {
                // Collapsed paths list one member per level; deeper ones no longer match.
                collapsed.retain(|path| path.len() <= first);
            }
            let mut flags = kept.iter();
            axis.retain(|_| flags.next().copied().unwrap_or(true));
            let mut flags = kept.iter();
            exts.retain(|_| flags.next().copied().unwrap_or(true));
        }
        let kept: Vec<bool> = self.spec.values.iter_mut().map(|value| {
            let keep = follow(&mut value.col);
            if value.base.as_mut().is_some_and(|(col, _)| !follow(col)) {
                value.base = None;
            }
            keep
        }).collect();
        if kept.contains(&false) {
            let mut flags = kept.iter();
            self.spec.values.retain(|_| flags.next().copied().unwrap_or(true));
            let mut flags = kept.iter();
            options.val_ext.retain(|_| flags.next().copied().unwrap_or(true));
            options.remap_value_indices(|old| match kept.get(old) {
                Some(false) => None,
                _ => Some(old - kept.iter().take(old).filter(|keep| !**keep).count()),
            });
        }
        options.page_multiple = options.page_multiple.iter().filter_map(|&col| map(col)).collect();
        self.spec.filters.retain_mut(|filter| follow(&mut filter.col));
        options.slicers.retain_mut(|slicer| follow(&mut slicer.col));
        for (mut col, keep) in std::mem::take(&mut options.slicer_filters) {
            if follow(&mut col) {
                options.slicer_filters.insert(col, keep);
            }
        }
        for (mut col, rule) in std::mem::take(&mut options.page_groups) {
            if follow(&mut col) {
                options.page_groups.insert(col, rule);
            }
        }
        for (mut col, rules) in std::mem::take(&mut options.additional_page_groups) {
            if follow(&mut col) {
                options.additional_page_groups.insert(col, rules);
            }
        }
        (changed, kept)
    }
}

/// Why a calculated item would not appear in the report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CalcItemProblem {
    Syntax,
    Capacity(crate::pivot_engine::PivotCapacityError),
    /// The formula names something that is no item of a row or column field.
    UnknownItem(String),
    /// The field already has an item with this name.
    NameTaken,
    /// The formula combines items of different fields.
    SeveralFields,
    /// The field is grouped or placed more than once.
    FieldNotUsable,
    /// Items of this field can only be combined when every value is a sum.
    NeedsSum,
}

/// Checks the calculated item `name` of a model that already contains it.
pub fn calculated_item_problem(sheet: &Sheet, styles: &StyleTable, model: &PivotTableModel, name: &str) -> Option<CalcItemProblem> {
    let same = |other: &str| fold_case(other.trim()) == fold_case(name.trim());
    let real = effective(sheet, Some(styles), model);
    let (sheet, open) = real.as_ref().map_or((sheet, model), |real| (real.sheet.as_ref(), &real.model));
    let (_, formula) = open.options.calc_items.iter().find(|(other, _)| same(other))?;
    let used = std::cell::RefCell::new(Vec::<(Option<String>, String)>::new());
    let note = |owner: Option<&str>, item: &str| {
        // The parser also asks about numbers. They are only items when a field has them.
        used.borrow_mut().push((owner.map(str::to_owned), item.trim().to_owned()));
        item.trim().trim_end_matches('%').parse::<f64>().is_err().then_some(0)
    };
    if crate::pivot_multi::parse_item_formula(formula, &note).is_none() {
        return Some(CalcItemProblem::Syntax);
    }
    let used: Vec<_> = used.into_inner().into_iter()
        .filter(|(owner, item)| owner.is_some() || item.trim_end_matches('%').parse::<f64>().is_err()).collect();
    let headers = source_field_names(sheet, model.spec.source);
    let fields: Vec<(&crate::pivot_multi::AxisField, FxHashSet<String>)> = open.spec.rows.iter().chain(&open.spec.cols).map(|field| {
        let items = crate::pivot_engine::distinct_field_items_with_styles(sheet, Some(styles), open.spec.source, field.col, &field.group);
        (field, items.iter().map(|item| fold_case(&member_caption(&item.key)).into_owned()).collect())
    }).collect();
    let owners = |(owner, item): &(Option<String>, String)| -> Vec<usize> {
        (0..fields.len()).filter(|&i| {
            let header = headers.get(fields[i].0.col.saturating_sub(model.spec.source.1) as usize);
            owner.as_ref().is_none_or(|owner| header.is_some_and(|h| fold_case(h.trim()) == fold_case(owner.trim())))
                && (fields[i].1.contains(fold_case(item).as_ref())
                    || open.options.calc_items.iter().any(|(other, _)| !same(other) && fold_case(other.trim()) == fold_case(item)))
        }).collect()
    };
    if let Some((_, item)) = used.iter().find(|item| owners(item).is_empty()) {
        return Some(CalcItemProblem::UnknownItem(item.clone()));
    }
    let common = (0..fields.len()).find(|i| used.iter().all(|item| owners(item).contains(i)));
    let Some(field) = common else { return Some(CalcItemProblem::SeveralFields) };
    if !used.is_empty() && fields[field].1.contains(fold_case(name.trim()).as_ref()) {
        return Some(CalcItemProblem::NameTaken);
    }
    // Without records of its own the item can still be a line below the outermost row field.
    let shown = crate::pivot_engine::compute_table_with_styles(sheet, styles, open);
    if let Err(reason) = shown.check_capacity() {
        return Some(CalcItemProblem::Capacity(reason));
    }
    let shown = shown.grid.rows.iter().zip(&shown.row_kinds_data).any(|(line, kind)| {
        *kind == crate::pivot_engine::PivotRowKind::CalcItem && line.first().is_some_and(|label| same(&label.display()))
    });
    if shown {
        return None;
    }
    let spec = &open.spec;
    let sums_only = !spec.values.is_empty() && spec.values.iter().all(|v| v.agg == Agg::Sum);
    Some(if !used.is_empty() && !sums_only && fields[field].0.group == GroupBy::None {
        CalcItemProblem::NeedsSum
    } else {
        CalcItemProblem::FieldNotUsable
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CellRef, Workbook};
    use crate::style::CellStyle;

    /// The scan every release up to 2.18 made: each row on its own.
    fn members_row_by_row(sheet: &Sheet, styles: &StyleTable, source: Range, col: u32, (from, to): (&str, &str), sys: DateSystem) -> Vec<String> {
        let (mut members, mut plain) = (std::collections::BTreeSet::new(), std::collections::BTreeSet::new());
        let mut dated = false;
        if let Some((first, last)) = data_rows(sheet, source) {
            for row in first..=last {
                let value = sheet.value_ref(row, col);
                let date = matches!(value.as_ref(), Value::Number(n)
                    if crate::style::is_calendar_format(&styles.get(sheet.style_of(row, col)).format)
                        && crate::formula::serial_to_date_in(sys, *n).is_some());
                dated |= date;
                if !matches!(value.as_ref(), Value::Number(_) | Value::Text(_)) { continue }
                if iso_day(value.as_ref(), sys).is_some_and(|d| d.as_str() >= from && d.as_str() <= to) {
                    let key = crate::pivot::typed_member_key(value.as_ref(), &GroupBy::None, date);
                    if date { members.insert(key); } else { plain.insert(key); }
                }
            }
        }
        (if dated { members } else { plain }).into_iter().collect()
    }

    #[test]
    fn perf_stalls_timeline_members_match_a_row_by_row_scan() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut roll = move |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 33) as u32 % n
        };
        let mut found = 0;
        for round in 0..300 {
            let mut wb = Workbook::new_blank();
            let formats: Vec<u16> = ["", "yyyy-mm-dd", "m月d日", "0.00", "h:mm"].iter()
                .map(|f| wb.styles.intern(CellStyle { format: (*f).into(), ..Default::default() })).collect();
            let sheet = wb.sheet_mut(0);
            if roll(2) == 0 { sheet.col_styles.insert(1, formats[roll(5) as usize]); }
            for _ in 0..roll(4) { sheet.row_styles.insert(roll(600), formats[roll(5) as usize]); }
            for _ in 0..roll(3) * 200 { sheet.styles.insert(CellRef::new(roll(600), 1), formats[roll(5) as usize]); }
            for row in 0..600 {
                let value = match roll(if round % 3 == 0 { 9 } else { 2 }) {
                    0 | 1 => Value::Number(f64::from(45_000 + roll(40))),
                    2 => Value::Number(45_000.5),
                    3 => Value::text(format!("2023-03-{:02}", 1 + roll(28))),
                    4 => Value::text("不是日期"),
                    5 => Value::Bool(true),
                    6 => Value::Error(ErrKind::Na),
                    7 => Value::Number(-3.0),
                    _ => continue,
                };
                sheet.set(row, 1, Cell { value, formula: None });
            }
            let (source, range) = ((0, 0, 700, 2), ("2023-03-20", "2023-04-05"));
            for sys in [DateSystem::D1900, DateSystem::D1904] {
                let want = members_row_by_row(wb.sheet(0), &wb.styles, source, 1, range, sys);
                let got = timeline_members(wb.sheet(0), DateFormats::Table(&wb.styles), source, 1, range, sys);
                if want.is_empty() {
                    assert_eq!(got.len(), 1, "an empty range still selects one date, round {round}");
                } else {
                    found += 1;
                    assert_eq!(got, want, "round {round}");
                }
            }
        }
        assert!(found > 100);
    }

    #[test]
    fn perf_stalls_connected_timelines_read_a_column_once_and_notice_changes() {
        let mut wb = Workbook::new_blank();
        let day = wb.styles.intern(CellStyle { format: "yyyy-mm-dd".into(), ..Default::default() });
        let sheet = wb.sheet_mut(0);
        for row in 1..=5_000 {
            sheet.set(row, 0, Cell { value: Value::Number(f64::from(45_000 + row % 30)), formula: None });
            sheet.set_style(row, 0, day);
        }
        let read = |wb: &Workbook| timeline_members(
            wb.sheet(0), DateFormats::Table(&wb.styles), (0, 0, 6_000, 0), 0, ("2023-01-01", "2023-12-31"), DateSystem::D1900,
        );
        COLUMN_READS.with(|n| n.set(0));
        FORMATS_CHECKED.with(|n| n.set(0));
        let first = read(&wb);
        assert_eq!(first.len(), 30);
        for _ in 0..5 { assert_eq!(read(&wb), first); }
        assert_eq!(COLUMN_READS.with(std::cell::Cell::get), 1);
        assert_eq!(FORMATS_CHECKED.with(std::cell::Cell::get), 1, "one format is looked at once, not once per row");

        // A new date, another format and a redefined format must each be seen.
        wb.sheet_mut(0).set(5_001, 0, Cell { value: Value::Number(45_040.0), formula: None });
        wb.sheet_mut(0).set_style(5_001, 0, day);
        assert_eq!(read(&wb).len(), 31);
        let plain = wb.styles.intern(CellStyle { format: "0".into(), ..Default::default() });
        wb.sheet_mut(0).set_style(5_001, 0, plain);
        assert_eq!(read(&wb).len(), 30);
        wb.sheet_mut(0).set_style_rect(1, 0, 5_001, 0, 0);
        wb.sheet_mut(0).row_styles.insert(7, day);
        assert_eq!(read(&wb).len(), 1);
        wb.sheet_mut(0).row_styles.insert(8, day);
        assert_eq!(read(&wb).len(), 2);
    }
}
