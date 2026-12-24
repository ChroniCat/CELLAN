//! Grouped axes reference cache fields, not worksheet column numbers. WPS may
//! group a source cache field in place or point a derived field at the source.
use crate::{
    model::{DateSystem, Sheet, Value, Workbook},
    pivot::{GroupBy, bucket_count, bucket_edge, bucket_index, member_caption, member_is_selected, member_key},
    pivot_engine::PivotTableModel,
    pivot_multi::AxisField,
    pivot_parts2::esc,
};
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

pub(crate) struct Level {
    pub base: usize,
    pub mode: GroupBy,
    pub items: Vec<String>,
    indices: HashMap<String, usize>,
    members: Vec<Vec<String>>,
    definition: String,
    name: String,
    dates: bool,
}

fn key(value: &Value, group: &GroupBy) -> String {
    member_key(value, group)
}

fn mode_name(mode: &GroupBy) -> &'static str {
    match mode {
        GroupBy::Year => "years",
        GroupBy::Quarter => "quarters",
        GroupBy::Month => "months",
        GroupBy::Week => "weeks",
        GroupBy::Day => "days",
        GroupBy::Hours => "hours",
        GroupBy::Minutes => "minutes",
        GroupBy::Seconds => "seconds",
        GroupBy::DayInterval { .. } => "dayInterval",
        GroupBy::Bucket(_) => "range",
        GroupBy::None => "",
        GroupBy::QuarterOfYear => "quarterOfYear",
        GroupBy::MonthOfYear => "monthOfYear",
        GroupBy::BoundedBucket { .. } => "bounded",
        GroupBy::Manual(_) => "manual",
        GroupBy::DateBounds { part, .. } => mode_name(part),
    }
}

/// Excel lists the derived fields of one date column from the finest to the coarsest part.
fn coarseness(mode: &GroupBy) -> u8 {
    match mode.part() {
        GroupBy::Seconds => 0,
        GroupBy::Minutes => 1,
        GroupBy::Hours => 2,
        GroupBy::Day | GroupBy::DayInterval { .. } => 3,
        GroupBy::Week => 4,
        GroupBy::Month | GroupBy::MonthOfYear => 5,
        GroupBy::Quarter | GroupBy::QuarterOfYear => 6,
        GroupBy::Year => 7,
        _ => 8,
    }
}

impl Level {
    fn cache_field(&self) -> String {
        let mut out = format!(
            r#"<cacheField name="{}" databaseField="0" numFmtId="0"><fieldGroup base="{}">{}<groupItems count="{}">"#,
            esc(&self.name),
            self.base,
            self.definition,
            self.items.len()
        );
        for label in &self.items {
            let _ = write!(out, r#"<s v="{}"/>"#, esc(&member_caption(label)));
        }
        let step = match self.mode {
            GroupBy::Bucket(w) => format!(r#" step="{w}""#),
            GroupBy::BoundedBucket {
                start,
                end,
                step,
                auto_start,
                auto_end,
            } => {
                format!(
                    r#" start="{start}" end="{end}" step="{step}" autoStart="{}" autoEnd="{}""#,
                    u8::from(auto_start),
                    u8::from(auto_end)
                )
            }
            GroupBy::DayInterval {
                start,
                end,
                step_days,
                auto_start,
                auto_end,
            } => {
                format!(
                    r#" start="{start}" end="{end}" step="{step_days}" autoStart="{}" autoEnd="{}""#,
                    u8::from(auto_start),
                    u8::from(auto_end)
                )
            }
            GroupBy::DateBounds { start, end, .. } => {
                let mut limits = String::new();
                for (name, edge) in [("start", start), ("end", end)] {
                    if let Some(serial) = edge {
                        let _ = write!(limits, r#" {name}="{serial}""#);
                    }
                }
                limits
            }
            _ => String::new(),
        };
        let _ = write!(
            out,
            r#"</groupItems></fieldGroup><extLst><ext uri="{{FC6CB148-2B0C-445C-9CA5-AE440A4C1753}}"><cl:grouping xmlns:cl="{}" mode="{}"{step}/></ext></extLst></cacheField>"#,
            crate::pivot_parts2::REFRESH_POLICY_NS,
            mode_name(&self.mode)
        );
        out
    }

    pub fn item_index(&self, key: &str) -> Option<usize> {
        self.indices.get(key).copied()
    }
    pub fn hidden(&self, index: usize, hidden: &HashSet<&str>) -> bool {
        self.members.get(index).is_some_and(|keys| {
            !keys.is_empty() && keys.iter().all(|key| member_is_selected(key, hidden))
        })
    }
}

pub(crate) struct Groups {
    source_count: usize,
    pub levels: Vec<Level>,
    // WPS removes discrete fields which group no two source items at refresh.
    // A singleton partition is the original axis with native custom item captions.
    aliases: std::collections::BTreeMap<usize, usize>,
}

impl Groups {
    pub fn new(
        wb: &Workbook,
        sheet: &Sheet,
        model: &PivotTableModel,
        peers: &[&PivotTableModel],
        shared: &[crate::pivot_parts2::cache_items::CacheItems],
        names: &[String],
    ) -> Self {
        let mut all_models: Vec<&PivotTableModel> = Vec::with_capacity(peers.len() + 1);
        all_models.push(model);
        for &peer in peers {
            if all_models.iter().all(|m| m.id != peer.id) {
                all_models.push(peer);
            }
        }
        let host_key = crate::pivot_parts2::cache_share_key(model, wb);
        for p in &wb.pivots {
            if p.shares_cache(model)
                && all_models.iter().all(|m| m.id != p.id)
                && crate::pivot_parts2::cache_share_key(p, wb) == host_key
                && crate::pivot_parts2::can_share_cache(model, p, wb)
            {
                all_models.push(p);
            }
        }
        let mut requests: Vec<(u32, GroupBy, bool)> = Vec::new();
        for &report in &all_models {
            for (axis, extras) in [
                (&report.spec.rows, &report.options.row_ext),
                (&report.spec.cols, &report.options.col_ext),
            ] {
                for (i, field) in axis
                    .iter()
                    .enumerate()
                    .filter(|(_, f)| f.group != GroupBy::None)
                {
                    if field.col < model.spec.source.1 || field.col > model.spec.source.3 {
                        continue;
                    }
                    // A standalone year-month key and an individual month filter can distinguish
                    // January in successive years. The native "months" range groups both together.
                    let calendar_part = axis
                        .iter()
                        .any(|f| f.col == field.col && *f.group.part() == GroupBy::Year)
                        && extras.get(i).is_none_or(|e| e.hidden_items.is_empty());
                    if let Some(entry) = requests
                        .iter_mut()
                        .find(|(c, g, _)| *c == field.col && *g == field.group)
                    {
                        entry.2 &= calendar_part;
                    } else {
                        requests.push((field.col, field.group.clone(), calendar_part));
                    }
                }
            }
        }
        requests.sort_by(|(a, x, _), (b, y, _)| {
            a.cmp(b).then_with(|| coarseness(x).cmp(&coarseness(y))).then_with(|| x.label().cmp(&y.label()))
        });
        let mut used: HashSet<_> = names.iter().map(|s| s.to_lowercase()).collect();
        used.extend(
            all_models
                .iter()
                .flat_map(|report| report.options.calc_fields.iter())
                .map(|(s, _)| s.to_lowercase()),
        );
        let mut style_date_cache: crate::sort_filter::FxHashMap<u16, bool> = Default::default();
        let mut col_dates_cache: crate::sort_filter::FxHashMap<u32, bool> = Default::default();
        let levels: Vec<Level> = crate::formula::with_date_system(wb.date_system, || {
            requests
                .into_iter()
                .map(|(col, mode, calendar_part)| {
                    let (r1, c1, r2, _) = model.spec.source;
                    let base = (col - c1) as usize;
                    let dates = *col_dates_cache.entry(col).or_insert_with(|| {
                        sheet
                            .iter_rect_views((r1 + 1, col, r2, col))
                            .all(|(pos, cell)| {
                                if !matches!(cell.value().as_ref(), Value::Number(_)) {
                                    return false;
                                }
                                let sid = sheet.style_of(pos.row, col);
                                *style_date_cache.entry(sid).or_insert_with(|| {
                                    crate::style::is_date_format(&wb.styles.get(sid).format)
                                })
                            })
                    });
                    let base_name = format!("{}（{}）", names[base], mode.label());
                    let mut name = base_name.clone();
                    let mut number = 2;
                    while !used.insert(name.to_lowercase()) {
                        name = format!("{base_name}{number}");
                        number += 1;
                    }
                    let mut level = make_level(
                        base,
                        &mode,
                        &shared[base].values,
                        &shared[base].member_keys,
                        dates,
                        calendar_part,
                        wb.date_system,
                    );
                    level.name = name;
                    level
                })
                .collect()
        });
        let mut aliases = std::collections::BTreeMap::new();
        for report in &all_models {
            for field in report.spec.rows.iter().chain(&report.spec.cols) {
                if field.group == GroupBy::None {
                    continue;
                }
                let Some(base) = field
                    .col
                    .checked_sub(model.spec.source.1)
                    .map(|i| i as usize)
                else {
                    continue;
                };
                if base >= shared.len() || aliases.contains_key(&base) {
                    continue;
                }
                let used_raw_by_any_peer = all_models.iter().any(|peer| {
                    peer.spec
                        .rows
                        .iter()
                        .chain(&peer.spec.cols)
                        .any(|f| f.col == field.col && f.group == GroupBy::None)
                        || peer.spec.filters.iter().any(|f| f.col == field.col)
                });
                if used_raw_by_any_peer {
                    continue;
                }
                if let Some(i) = levels.iter().position(|g| {
                    g.base == base
                        && g.mode == field.group
                        && g.definition.starts_with("<discretePr")
                        && !g.items.is_empty()
                        && g.items.len() == shared[base].values.len()
                }) {
                    aliases.insert(base, i);
                }
            }
        }
        Self {
            source_count: names.len(),
            levels,
            aliases,
        }
    }

    pub fn field_index(&self, field: &AxisField, first_col: u32) -> Option<usize> {
        let base = field.col.checked_sub(first_col)? as usize;
        if base >= self.source_count {
            return None;
        }
        if self
            .aliases
            .get(&base)
            .is_some_and(|&i| self.levels[i].mode == field.group)
        {
            return Some(base);
        }
        self.levels
            .iter()
            .position(|g| g.base == base && g.mode == field.group)
            .map(|i| self.source_count + i)
            .or(Some(base))
    }
    pub fn at(&self, index: usize) -> Option<&Level> {
        self.levels.get(
            self.aliases
                .get(&index)
                .copied()
                .or_else(|| index.checked_sub(self.source_count))?,
        )
    }
    pub fn aliased(&self, index: usize) -> bool {
        self.aliases.contains_key(&index)
    }
    pub fn alias_extension(&self) -> String {
        if self.aliases.is_empty() {
            return String::new();
        }
        let mut out = format!(
            r#"<ext uri="{{E3EE27BD-D15B-4CF8-AD4A-BBF19F9AC860}}"><cl:axisAliases xmlns:cl="{}">"#,
            crate::pivot_parts2::REFRESH_POLICY_NS
        );
        for (base, i) in &self.aliases {
            let _ = write!(
                out,
                r#"<cl:axis field="{base}" groupedField="{}"/>"#,
                self.source_count + i
            );
        }
        out.push_str("</cl:axisAliases></ext>");
        out
    }
    pub fn base_group(&self, base: usize) -> Option<usize> {
        self.levels
            .iter()
            .rposition(|g| g.base == base)
            .map(|i| self.source_count + i)
    }
    pub fn date_items(&self, base: usize) -> bool {
        self.levels.iter().any(|g| g.base == base && g.dates)
    }
    pub fn write_fields(&self, out: &mut String) {
        for level in &self.levels {
            out.push_str(&level.cache_field());
        }
    }
}

fn make_level(
    base: usize,
    group: &GroupBy,
    raw: &[Value],
    raw_keys: &[String],
    typed_dates: bool,
    calendar_part: bool,
    sys: DateSystem,
) -> Level {
    let mut level = Level {
        base,
        mode: group.clone(),
        items: Vec::new(),
        indices: HashMap::new(),
        members: Vec::new(),
        definition: String::new(),
        name: String::new(),
        dates: false,
    };
    let nums: Option<Vec<f64>> = raw
        .iter()
        .map(|v| match v {
            Value::Number(n) if n.is_finite() => Some(*n),
            _ => None,
        })
        .collect();
    let mut native = false;
    if let Some(numbers) = nums.as_ref().filter(|v| !v.is_empty()) {
        level.dates = typed_dates
            && !matches!(group, GroupBy::Bucket(_) | GroupBy::BoundedBucket { .. })
            && numbers
                .iter()
                .all(|&n| crate::formula::serial_to_date_in(sys, n).is_some());
        let lo = numbers.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = numbers.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        if let GroupBy::Bucket(width) | GroupBy::BoundedBucket { step: width, .. } = group
            && width.is_finite()
            && *width > 0.0
        {
            // Excel closes the last interval at the end value. A plain step has no end, so it is
            // written with an end past the data to keep a boundary value in its own interval.
            let (start, end, auto_start, auto_end) = match group {
                GroupBy::BoundedBucket { start, end, auto_start, auto_end, .. } => (
                    if *auto_start && lo < *start {
                        bucket_edge(*start, *width, bucket_index(lo, group))
                    } else {
                        *start
                    },
                    if *auto_end { hi.max(*end) } else { *end },
                    u8::from(*auto_start),
                    u8::from(*auto_end),
                ),
                _ => (
                    bucket_edge(0.0, *width, bucket_index(lo, group)),
                    bucket_edge(0.0, *width, bucket_index(hi, group) + 1.0),
                    0,
                    0,
                ),
            };
            let count = bucket_count(start, end, *width);
            if (1.0..=65_536.0).contains(&count) {
                let count = count as usize;
                level.items.push(format!("<{start}"));
                for i in 0..count {
                    let edge = |i: usize| bucket_edge(start, *width, i as f64);
                    level.items.push(format!("{}~{}", edge(i), edge(i + 1)));
                }
                level.items.push(format!(">{end}"));
                level.definition = format!(
                    r#"<rangePr autoStart="{auto_start}" autoEnd="{auto_end}" startNum="{start}" endNum="{end}" groupInterval="{width}"/>"#
                );
                let first = crate::pivot::bucket_index(start, &GroupBy::Bucket(*width));
                for (v, &n) in raw.iter().zip(numbers) {
                    let idx = if n < start {
                        0
                    } else if n > end {
                        count + 1
                    } else {
                        let index = match group {
                            GroupBy::BoundedBucket { start: anchor, .. } if start < *anchor => {
                                bucket_index(n, group) - bucket_index(start, group)
                            }
                            GroupBy::Bucket(_) => bucket_index(n, group) - first,
                            _ => bucket_index(n, group),
                        };
                        (index.max(0.0) as usize).min(count - 1) + 1
                    };
                    level.indices.insert(key(v, group), idx);
                }
                native = true;
            }
        } else if typed_dates
            && matches!(
                group.part(),
                GroupBy::Year
                    | GroupBy::Month
                    | GroupBy::Quarter
                    | GroupBy::MonthOfYear
                    | GroupBy::QuarterOfYear
            )
            && let (from, to) = match group {
                GroupBy::DateBounds { start, end, .. } => (*start, *end),
                _ => (None, None),
            }
            && let (lo, hi) = (from.unwrap_or(lo), to.unwrap_or(hi))
            && let (Some((first_year, _, _)), Some((last_year, _, _)), Some(start), Some(end)) = (
                crate::formula::serial_to_date_in(sys, lo),
                crate::formula::serial_to_date_in(sys, hi),
                crate::clipboard_xmlss::serial_to_iso(sys, lo),
                crate::clipboard_xmlss::serial_to_iso(sys, hi),
            )
            && (matches!(
                group.part(),
                GroupBy::Year | GroupBy::MonthOfYear | GroupBy::QuarterOfYear
            ) || first_year == last_year
                || calendar_part)
        {
            level.dates = true;
            level.items.push(format!("<{}", &start[..10]));
            match group.part() {
                GroupBy::Year => level
                    .items
                    .extend((first_year..=last_year).map(|y| y.to_string())),
                GroupBy::Month | GroupBy::MonthOfYear => {
                    level.items.extend((1..=12).map(|m| format!("{m}月")))
                }
                _ => level.items.extend((1..=4).map(|q| format!("第{q}季度"))),
            }
            level.items.push(format!(">{}", &end[..10]));
            let range_mode = match group.part() {
                GroupBy::MonthOfYear => "months",
                GroupBy::QuarterOfYear => "quarters",
                _ => mode_name(group),
            };
            let limits = match (from, to) {
                (None, None) => "",
                (Some(_), None) => r#" autoStart="0""#,
                (None, Some(_)) => r#" autoEnd="0""#,
                (Some(_), Some(_)) => r#" autoStart="0" autoEnd="0""#,
            };
            let last = level.items.len() - 1;
            level.definition = format!(
                r#"<rangePr{limits} groupBy="{range_mode}" startDate="{start}" endDate="{end}" groupInterval="1"/>"#
            );
            for (v, &serial) in raw.iter().zip(numbers) {
                if let Some((year, month, _)) = crate::formula::serial_to_date_in(sys, serial) {
                    let index = match group.part() {
                        _ if serial < lo => 0,
                        _ if serial > hi => last,
                        GroupBy::Year => (year - first_year + 1) as usize,
                        GroupBy::Month | GroupBy::MonthOfYear => month as usize,
                        _ => month.div_ceil(3) as usize,
                    };
                    level.indices.insert(key(v, group), index);
                }
            }
            native = true;
        }
    }
    if !native {
        let mut map = String::new();
        for (v, raw_key) in raw.iter().zip(raw_keys) {
            let label = crate::pivot::typed_member_key(v, group, crate::pivot::member_date(raw_key).is_some());
            let index = *level.indices.entry(label.clone()).or_insert_with(|| {
                level.items.push(label);
                level.items.len() - 1
            });
            let _ = write!(map, r#"<x v="{index}"/>"#);
        }
        level.definition = format!(r#"<discretePr count="{}">{map}</discretePr>"#, raw.len());
    }
    level.members.resize_with(level.items.len(), Vec::new);
    for (k, &i) in &level.indices {
        if let Some(keys) = level.members.get_mut(i) {
            keys.push(k.clone());
        }
    }
    level
}

#[derive(Clone, Debug)]
pub(crate) struct ParsedLevel {
    pub base: usize,
    pub mode: GroupBy,
    pub keys: Vec<Vec<String>>,
}

pub(crate) fn captioned_axes(
    document: &roxmltree::Document<'_>,
    fields: &[(String, Vec<String>, Option<String>)],
) -> HashMap<usize, ParsedLevel> {
    let mut out = HashMap::new();
    let Some(pivots) = child(document.root_element(), "pivotFields") else {
        return out;
    };
    for (index, pf) in pivots
        .children()
        .filter(|n| n.has_tag_name("pivotField"))
        .enumerate()
    {
        let Some(items) = child(pf, "items") else {
            continue;
        };
        let Some((_, shared, _)) = fields.get(index) else {
            continue;
        };
        let captions: std::collections::BTreeMap<String, String> = items
            .children()
            .filter_map(|item| {
                let custom = item.attribute("n")?;
                let key = shared.get(item.attribute("x")?.parse::<usize>().ok()?)?;
                (custom != member_caption(key)).then(|| (key.clone(), custom.to_owned()))
            })
            .collect();
        if !captions.is_empty() {
            let keys = shared
                .iter()
                .map(|key| {
                    vec![
                        captions
                            .get(key)
                            .cloned()
                            .unwrap_or_else(|| member_caption(key).into_owned()),
                    ]
                })
                .collect();
            out.insert(
                index,
                ParsedLevel {
                    base: index,
                    mode: GroupBy::Manual(std::sync::Arc::new(captions)),
                    keys,
                },
            );
        }
    }
    out
}

fn child<'a, 'i>(n: roxmltree::Node<'a, 'i>, name: &str) -> Option<roxmltree::Node<'a, 'i>> {
    n.children().find(|n| n.has_tag_name(name))
}

fn number(n: roxmltree::Node<'_, '_>, attr: &str) -> Option<f64> {
    n.attribute(attr)?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
}

/// Restores the "starting at / ending at" limits of a calendar grouping. Excel marks an explicit
/// edge with `autoStart="0"` or `autoEnd="0"`; discrete levels keep it in CELLAN's extension.
fn with_date_limits(
    mode: GroupBy,
    extension: Option<roxmltree::Node<'_, '_>>,
    range: Option<roxmltree::Node<'_, '_>>,
    sys: DateSystem,
) -> GroupBy {
    if !matches!(
        mode,
        GroupBy::Year | GroupBy::Quarter | GroupBy::Month | GroupBy::QuarterOfYear | GroupBy::MonthOfYear
            | GroupBy::Week | GroupBy::Day | GroupBy::Hours | GroupBy::Minutes | GroupBy::Seconds
    ) {
        return mode;
    }
    let edge = |auto: &str, date: &str, name: &str| {
        extension.and_then(|e| number(e, name)).or_else(|| {
            let range = range.filter(|r| matches!(r.attribute(auto), Some("0" | "false")))?;
            crate::clipboard_xmlss::iso_to_serial(sys, range.attribute(date)?).map(|(serial, _)| serial)
        })
    };
    let (start, end) = (edge("autoStart", "startDate", "start"), edge("autoEnd", "endDate", "end"));
    if start.is_none() && end.is_none() {
        return mode;
    }
    GroupBy::DateBounds { part: Box::new(mode), start, end }
}

pub(crate) fn parse_levels(xml: &[u8], sys: DateSystem) -> HashMap<usize, ParsedLevel> {
    let mut result = HashMap::new();
    if !xml.windows(10).any(|s| s == b"fieldGroup") {
        return result;
    }
    let Some(doc) = std::str::from_utf8(xml)
        .ok()
        .and_then(|s| roxmltree::Document::parse(s).ok())
    else {
        return result;
    };
    let Some(fields) = child(doc.root_element(), "cacheFields") else {
        return result;
    };
    let fields: Vec<_> = fields
        .children()
        .filter(|n| n.has_tag_name("cacheField"))
        .collect();
    for (i, &field) in fields.iter().enumerate() {
        let Some(group) = child(field, "fieldGroup") else {
            continue;
        };
        let Some(base) = group
            .attribute("base")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&b| b < fields.len())
        else {
            continue;
        };
        let Some(items) = child(group, "groupItems") else {
            continue;
        };
        let labels: Vec<_> = items
            .children()
            .filter(roxmltree::Node::is_element)
            .map(|n| n.attribute("v").map_or_else(|| "(空白)".to_owned(), |v| crate::xlsx::decode_xstring(v).into_owned()))
            .collect();
        let Some(shared) = child(fields[base], "sharedItems") else {
            continue;
        };
        let raw: Vec<(Value, bool)> = shared
            .children()
            .filter(roxmltree::Node::is_element)
            .map(|n| {
                let tag = n.tag_name().name();
                let val = n.attribute("v").unwrap_or("");
                let parsed = crate::pivot_parts2::cache_items::parse_cache_value(tag, val, sys)
                    .unwrap_or_else(|| Value::text(val));
                (parsed, tag == "d")
            })
            .collect();
        let discrete: Option<Vec<usize>> = child(group, "discretePr").map(|d| {
            d.children()
                .filter(|n| n.has_tag_name("x"))
                .map(|n| {
                    n.attribute("v")
                        .unwrap_or("0")
                        .parse()
                        .unwrap_or(usize::MAX)
                })
                .collect()
        });
        let range = child(group, "rangePr");
        let extension = field
            .descendants()
            .find(|n| n.has_tag_name((crate::pivot_parts2::REFRESH_POLICY_NS, "grouping")));
        let mode = extension
            .and_then(|e| match e.attribute("mode")? {
                "years" => Some(GroupBy::Year),
                "quarters" => Some(GroupBy::Quarter),
                "months" => Some(GroupBy::Month),
                "weeks" => Some(GroupBy::Week),
                "days" => Some(GroupBy::Day),
                "hours" => Some(GroupBy::Hours),
                "minutes" => Some(GroupBy::Minutes),
                "seconds" => Some(GroupBy::Seconds),
                "dayInterval" => Some(GroupBy::DayInterval {
                    start: number(e, "start")?,
                    end: number(e, "end")?,
                    step_days: (number(e, "step")?.round().max(1.0)) as u32,
                    auto_start: matches!(e.attribute("autoStart"), Some("1" | "true")),
                    auto_end: matches!(e.attribute("autoEnd"), Some("1" | "true")),
                }),
                "range" => Some(GroupBy::Bucket(number(e, "step")?)),
                "monthOfYear" => Some(GroupBy::MonthOfYear),
                "quarterOfYear" => Some(GroupBy::QuarterOfYear),
                "bounded" => Some(GroupBy::BoundedBucket {
                    start: number(e, "start")?,
                    end: number(e, "end")?,
                    step: number(e, "step")?,
                    auto_start: matches!(e.attribute("autoStart"), Some("1" | "true")),
                    auto_end: matches!(e.attribute("autoEnd"), Some("1" | "true")),
                }),
                _ => None,
            })
            .or_else(|| {
                range.and_then(|r| match r.attribute("groupBy").unwrap_or("range") {
                    "years" => Some(GroupBy::Year),
                    "months" => Some(GroupBy::MonthOfYear),
                    "quarters" => Some(GroupBy::QuarterOfYear),
                    "hours" => Some(GroupBy::Hours),
                    "minutes" => Some(GroupBy::Minutes),
                    "seconds" => Some(GroupBy::Seconds),
                    "days" => {
                        let interval = number(r, "groupInterval").unwrap_or(1.0);
                        if (interval - 1.0).abs() < 1e-9 {
                            Some(GroupBy::Day)
                        } else if interval > 1.0 {
                            let start = r
                                .attribute("startDate")
                                .and_then(|s| crate::clipboard_xmlss::iso_to_serial(sys, s))
                                .map(|(s, _)| s)?;
                            let end = r
                                .attribute("endDate")
                                .and_then(|s| crate::clipboard_xmlss::iso_to_serial(sys, s))
                                .map(|(s, _)| s)?;
                            Some(GroupBy::DayInterval {
                                start,
                                end,
                                step_days: interval.round().max(1.0) as u32,
                                auto_start: !matches!(r.attribute("autoStart"), Some("0" | "false")),
                                auto_end: !matches!(r.attribute("autoEnd"), Some("0" | "false")),
                            })
                        } else {
                            None
                        }
                    }
                    "range" => Some(GroupBy::BoundedBucket {
                        start: number(r, "startNum")?,
                        end: number(r, "endNum")?,
                        step: number(r, "groupInterval").unwrap_or(1.0),
                        auto_start: !matches!(r.attribute("autoStart"), Some("0" | "false")),
                        auto_end: !matches!(r.attribute("autoEnd"), Some("0" | "false")),
                    }),
                    _ => None,
                })
            })
            .or_else(|| {
                let map = discrete.as_ref()?;
                let pairs = raw
                    .iter()
                    .zip(map)
                    .filter_map(|((v, is_date), &idx)| {
                        Some((
                            crate::pivot::typed_member_key(v, &GroupBy::None, *is_date),
                            labels.get(idx)?.clone(),
                        ))
                    })
                    .collect();
                Some(GroupBy::Manual(std::sync::Arc::new(pairs)))
            });
        let Some(mode) = mode else { continue };
        let mode = with_date_limits(mode, extension, range, sys);
        let mut keys = vec![Vec::new(); labels.len()];
        for (k, (v, is_date)) in raw.iter().enumerate() {
            let idx = discrete
                .as_ref()
                .and_then(|m| m.get(k).copied())
                .or_else(|| {
                    let Value::Number(value) = v else { return None };
                    let range = range?;
                    match range.attribute("groupBy").unwrap_or("range") {
                        "range" => {
                            let start = number(range, "startNum")?;
                            let end = number(range, "endNum")?;
                            let step = number(range, "groupInterval").unwrap_or(1.0);
                            if step <= 0.0 {
                                return None;
                            }
                            Some(if *value < start {
                                0
                            } else if *value > end {
                                labels.len().saturating_sub(1)
                            } else {
                                let range = GroupBy::BoundedBucket { start, end, step, auto_start: false, auto_end: false };
                                (bucket_index(*value, &range).max(0.0) as usize).saturating_add(1)
                            })
                        }
                        part => {
                            let (year, month, day) = crate::formula::serial_to_date_in(sys, *value)?;
                            let (start, (first_year, _, _)) =
                                crate::clipboard_xmlss::iso_to_serial(
                                    sys,
                                    range.attribute("startDate")?,
                                )?;
                            if let GroupBy::DateBounds { start, end, .. } = &mode {
                                match crate::pivot::date_bounds_side(v, *start, *end)? {
                                    std::cmp::Ordering::Less => return Some(0),
                                    std::cmp::Ordering::Greater => return labels.len().checked_sub(1),
                                    std::cmp::Ordering::Equal => {}
                                }
                            }
                            Some(match part {
                                "months" => month as usize,
                                "quarters" => month.div_ceil(3) as usize,
                                "years" => (year - first_year + 1).max(0) as usize,
                                "days" => {
                                    let interval = number(range, "groupInterval").unwrap_or(1.0).max(1.0);
                                    if interval <= 1.0 && labels.len() == 368 {
                                        // One item per calendar day of a leap year.
                                        let jan1 = crate::formula::functions::days_from_civil(2000, 1, 1);
                                        (crate::formula::functions::days_from_civil(2000, month, day) - jan1 + 1) as usize
                                    } else if *value < start {
                                        0
                                    } else {
                                        (((*value - start) / interval).floor() as usize).saturating_add(1)
                                    }
                                }
                                "hours" => crate::pivot::parse_datetime_hms(v).map(|(h, _, _)| h as usize + 1)?,
                                "minutes" => crate::pivot::parse_datetime_hms(v).map(|(_, m, _)| m as usize + 1)?,
                                "seconds" => crate::pivot::parse_datetime_hms(v).map(|(_, _, s)| s as usize + 1)?,
                                _ => return None,
                            })
                        }
                    }
                });
            if let Some(bucket) = idx.and_then(|idx| keys.get_mut(idx)) {
                let member = crate::pivot::typed_member_key(v, &mode, *is_date);
                if !bucket.contains(&member) {
                    bucket.push(member);
                }
            }
        }
        result.insert(i, ParsedLevel { base, mode, keys });
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::Cell,
        pivot::Agg,
        pivot_engine::{DrillFilter, compute_table, drill_down_row_indices, write_table_styled},
        pivot_multi::{PivotSpec2, ValueField},
        xlsx,
    };

    #[test]
    fn pivot_groups_round_trip_axes_items_drilldown_and_hidden_date_members() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets.push(Sheet::new("Report"));
        let date_style = wb.styles.intern(crate::style::CellStyle {
            format: "yyyy/mm/dd".into(),
            ..Default::default()
        });
        let src = &mut wb.sheets[0];
        for (col, header) in ["Date", "Band", "Units", "TextDate"]
            .into_iter()
            .enumerate()
        {
            src.set(
                0,
                col as u32,
                Cell {
                    value: Value::text(header),
                    formula: None,
                },
            );
        }
        for (i, (date, band, units, text_date)) in [
            (45292., 1., 10., "2024-01-01"),
            (45323., 12., 20., "2024-02-01"),
            (45658., 24., 30., "2025-01-01"),
            (45689., 42., 40., "2025-02-01"),
        ]
        .into_iter()
        .enumerate()
        {
            for (c, value) in [
                Value::Number(date),
                Value::Number(band),
                Value::Number(units),
                Value::text(text_date),
            ]
            .into_iter()
            .enumerate()
            {
                src.set(
                    i as u32 + 1,
                    c as u32,
                    Cell {
                        value,
                        formula: None,
                    },
                );
            }
            src.set_style(i as u32 + 1, 0, date_style);
        }
        let tmp = tempfile::tempdir().unwrap();
        for (suffix, col, mode, hidden) in [
            ("native", 0, GroupBy::Month, vec![]),
            (
                "partial-month",
                0,
                GroupBy::Month,
                vec!["2025-02".to_owned()],
            ),
            ("text", 3, GroupBy::Week, vec![]),
        ] {
            let mut pivot = PivotTableModel::new(
                "Sales".into(),
                "Data".into(),
                Some(wb.sheets[0].identity),
                1,
                (2, 0),
                PivotSpec2 {
                    source: (0, 0, 4, 3),
                    rows: vec![
                        AxisField {
                            col,
                            group: GroupBy::Year,
                        },
                        AxisField { col, group: mode },
                    ],
                    cols: vec![AxisField {
                        col: 1,
                        group: GroupBy::Bucket(10.),
                    }],
                    values: vec![ValueField {
                        col: 2,
                        agg: Agg::Sum,
                        label: None,
                        show_as: Default::default(),
                        base: None,
                    }],
                    filters: vec![],
                    layout: Default::default(),
                },
            );
            pivot.options.row_ext[1].hidden_items = hidden;
            let expected = compute_table(&wb.sheets[0], &pivot);
            pivot.rect = write_table_styled(
                &mut wb.sheets[1],
                &mut wb.styles,
                pivot.anchor,
                &expected,
                &pivot,
            );
            pivot.last_meta = expected.meta.clone();
            wb.pivots = vec![pivot.clone()];
            let file = tmp.path().join(format!("{suffix}.xlsx"));
            xlsx::save(&file, &wb).unwrap();
            let reopened = xlsx::load(&file).unwrap();
            let actual = &reopened.pivots[0];
            assert_eq!(actual.spec.rows, pivot.spec.rows);
            assert_eq!(actual.spec.cols, pivot.spec.cols);
            assert_eq!(
                actual.options.row_ext[1].hidden_items,
                pivot.options.row_ext[1].hidden_items
            );
            assert_eq!(
                compute_table(&reopened.sheets[0], actual).grid,
                expected.grid
            );
            let text = key(
                &reopened.sheets[0].value(2, col),
                &actual.spec.rows[1].group,
            );
            let drill = DrillFilter {
                row_path: vec!["2024".into(), text],
                col_path: vec!["10~20".into()],
                is_grand_row: false,
                is_grand_col: false,
                label: String::new(),
            };
            assert_eq!(
                drill_down_row_indices(&reopened.sheets[0], actual, &drill),
                [2]
            );
        }
    }

    #[test]
    fn pivot_groups_preserve_typed_cache_records_and_growing_numeric_bins() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets.push(Sheet::new("Report"));
        let source = &mut wb.sheets[0];
        source.set(
            0,
            0,
            Cell {
                value: Value::text("Mixed"),
                formula: None,
            },
        );
        source.set(
            0,
            1,
            Cell {
                value: Value::text("Value"),
                formula: None,
            },
        );
        let values = [
            Value::Number(1.),
            Value::text("1"),
            Value::text("TRUE"),
            Value::Bool(true),
            Value::Empty,
            Value::text("(空白)"),
            Value::Error(crate::formula::ErrKind::Div0),
        ];
        for (i, v) in values.iter().enumerate() {
            let r = i as u32 + 1;
            source.set(
                r,
                0,
                Cell {
                    value: v.clone(),
                    formula: None,
                },
            );
            source.set(
                r,
                1,
                Cell {
                    value: v.clone(),
                    formula: None,
                },
            );
        }
        let p = PivotTableModel::new(
            "Mixed report".into(),
            "Data".into(),
            Some(source.identity),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, values.len() as u32, 1),
                rows: vec![AxisField {
                    col: 0,
                    group: GroupBy::None,
                }],
                cols: vec![],
                filters: vec![],
                layout: Default::default(),
                values: vec![ValueField {
                    col: 1,
                    agg: Agg::Count,
                    label: None,
                    show_as: Default::default(),
                    base: None,
                }],
            },
        );
        let (cache, records, _) =
            crate::pivot_parts2::build_model_wb(&wb, &p, 1, "MixedReport", "CELLAN").unwrap();
        let xml = roxmltree::Document::parse(&cache).unwrap();
        for items in xml.descendants().filter(|n| n.has_tag_name("sharedItems")) {
            assert_eq!(items.attribute("containsMixedTypes"), Some("1"));
            assert_eq!(items.attribute("containsBlank"), Some("1"));
            let actual: Vec<_> = items
                .children()
                .filter(|n| n.is_element())
                .map(|n| (n.tag_name().name(), n.attribute("v")))
                .collect();
            assert_eq!(
                actual,
                [
                    ("n", Some("1")),
                    ("s", Some("1")),
                    ("s", Some("TRUE")),
                    ("b", Some("1")),
                    ("m", None),
                    ("s", Some("(空白)")),
                    ("e", Some("#DIV/0!"))
                ]
            );
        }
        let rows = roxmltree::Document::parse(&records).unwrap();
        for (i, row) in rows
            .descendants()
            .filter(|n| n.has_tag_name("r"))
            .enumerate()
        {
            let expected = i.to_string();
            assert!(
                row.children()
                    .all(|v| v.has_tag_name("x") && v.attribute("v") == Some(expected.as_str()))
            );
        }

        let numeric_one = member_key(&Value::Number(1.), &GroupBy::None);
        let text_one = member_key(&Value::text("1"), &GroupBy::None);
        assert_ne!(numeric_one, text_one);
        let tmp = tempfile::tempdir().unwrap();
        let round_trip = |wb: &mut Workbook, mut model: PivotTableModel, name: &str| {
            let computed = compute_table(&wb.sheets[0], &model);
            model.rect = write_table_styled(
                &mut wb.sheets[1],
                &mut wb.styles,
                model.anchor,
                &computed,
                &model,
            );
            model.last_meta = computed.meta;
            wb.pivots = vec![model];
            let path = tmp.path().join(name);
            xlsx::save(&path, wb).unwrap();
            xlsx::load(&path).unwrap()
        };
        let mut axis = p.clone();
        axis.options.row_ext[0].hidden_items = vec![text_one.clone()];
        let reopened = round_trip(&mut wb, axis, "hidden.xlsx");
        let axis = &reopened.pivots[0];
        assert_eq!(axis.options.row_ext[0].hidden_items, [text_one.clone()]);
        let drill = DrillFilter {
            row_path: vec![numeric_one.clone()],
            col_path: Vec::new(),
            is_grand_row: false,
            is_grand_col: true,
            label: String::new(),
        };
        assert_eq!(
            drill_down_row_indices(&reopened.sheets[0], axis, &drill),
            [1]
        );

        for (keep, mut expected) in [
            (vec![text_one.clone()], vec![text_one.clone()]),
            (vec!["1".to_owned()], vec![numeric_one, text_one]),
        ] {
            let mut page = p.clone();
            page.spec.rows.clear();
            page.spec
                .filters
                .push(crate::pivot_multi::FilterField { col: 0, keep });
            page.ensure_ext_synced();
            let reopened = round_trip(&mut wb, page, "page.xlsx");
            let mut actual = reopened.pivots[0].spec.filters[0].keep.clone();
            actual.sort();
            expected.sort();
            assert_eq!(actual, expected);
        }

        let doc = r#"<pivotCacheDefinition><cacheFields><cacheField name="Band"><sharedItems><n v="14"/><n v="22"/></sharedItems><fieldGroup base="0"><rangePr autoStart="0" startNum="4" endNum="22" groupInterval="10"/><groupItems><s v="before"/><s v="4-13"/><s v="14-22"/><s v="after"/></groupItems></fieldGroup></cacheField></cacheFields></pivotCacheDefinition>"#;
        let parsed = parse_levels(doc.as_bytes(), Default::default());
        assert_eq!(key(&Value::Number(45.), &parsed[&0].mode), "44~54");
        assert_eq!(key(&Value::Number(3.), &parsed[&0].mode), "<4");
    }

    #[test]
    fn pivot_groups_read_wps_in_place_months_and_derived_year_field() {
        // The WPS cache keeps months on the physical Date field and appends years as a derived field.
        let doc = r#"<pivotCacheDefinition><cacheFields><cacheField name="Date"><sharedItems><d v="2024-01-01T00:00:00"/><d v="2025-01-01T00:00:00"/></sharedItems><fieldGroup base="0"><rangePr groupBy="months" startDate="2024-01-01" endDate="2025-01-01"/><groupItems><s v="before"/><s v="Jan"/><s v="after"/></groupItems></fieldGroup></cacheField><cacheField name="年(Date)" databaseField="0"><fieldGroup base="0"><rangePr groupBy="years" startDate="2024-01-01" endDate="2025-01-01"/><groupItems><s v="before"/><s v="2024"/><s v="2025"/><s v="after"/></groupItems></fieldGroup></cacheField></cacheFields></pivotCacheDefinition>"#;
        let groups = parse_levels(doc.as_bytes(), Default::default());
        assert_eq!(groups[&0].mode, GroupBy::MonthOfYear);
        assert_eq!(groups[&0].keys[1], ["01月"]);
        assert_eq!(groups[&1].mode, GroupBy::Year);
        assert_eq!(groups[&1].base, 0);
        assert_eq!(groups[&1].keys[2], ["2025"]);
    }

    #[test]
    fn wave3_groups_new_caches_date_style_checks_and_groups_dates() {
        use crate::pivot::Agg;
        use crate::pivot_engine::PivotTableModel;
        use crate::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
        use crate::style::CellStyle;

        let mut wb = Workbook::new_blank();
        let date_sid = wb.styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let num_sid = wb.styles.intern(CellStyle {
            format: "#,##0.00".into(),
            ..Default::default()
        });
        let mut date_items = crate::pivot_parts2::cache_items::CacheItems::default();
        let mut amt_items = crate::pivot_parts2::cache_items::CacheItems::default();
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Date".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Amount".into()), formula: None });
            // 2024-01-15 = 45306, 2024-06-15 = 45458, 2025-03-10 = 45726
            let serials = [45306.0, 45458.0, 45726.0];
            for r in 1..=300u32 {
                let d = serials[(r as usize) % serials.len()];
                let dv = Value::Number(d);
                let av = Value::Number((r as f64) * 10.0);
                date_items.insert(&dv, true);
                amt_items.insert(&av, false);
                sh.set(r, 0, Cell { value: dv, formula: None });
                sh.set_style(r, 0, date_sid);
                sh.set(r, 1, Cell { value: av, formula: None });
                sh.set_style(r, 1, num_sid);
            }
        }
        let spec = PivotSpec2 {
            source: (0, 0, 300, 1),
            rows: vec![
                AxisField { col: 0, group: GroupBy::Year },
                AxisField { col: 0, group: GroupBy::Quarter },
            ],
            cols: vec![],
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let model = PivotTableModel::new("DateGrp".into(), wb.sheets[0].name.clone(), None, 0, (0, 0), spec);
        wb.pivots = vec![model.clone()];
        let names = vec!["Date".to_string(), "Amount".to_string()];
        let shared = vec![date_items, amt_items];
        let groups = Groups::new(&wb, &wb.sheets[0], &model, &[&model], &shared, &names);
        assert!(groups.date_items(0), "Date column must be recognized as typed date via cached style check");
        assert!(!groups.date_items(1), "Numeric currency column must not be treated as date");
        assert_eq!(groups.levels.len(), 2);
    }

    #[test]
    fn pivot_m16_shared_cache_skips_alias_when_peer_uses_base_ungrouped_or_in_filters() {
        use crate::pivot::Agg;
        use crate::pivot_engine::PivotTableModel;
        use crate::pivot_multi::{AxisField, FilterField, PivotLayout, PivotSpec2, ShowAs, ValueField};

        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Region".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Sales".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("A".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("B".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(20.0), formula: None });
        }
        wb.sheets.push(Sheet::new("Report"));

        // Singleton discrete manual partition (2 source items -> 2 groups) triggers aliasing on a solo pivot.
        let manual = GroupBy::Manual(std::sync::Arc::new(std::collections::BTreeMap::from([
            ("A".into(), "G1".into()),
            ("B".into(), "G2".into()),
        ])));
        let make_model = |name: &str, rows: Vec<AxisField>, cols: Vec<AxisField>, filters: Vec<FilterField>| {
            let mut m = PivotTableModel::new(
                name.into(),
                wb.sheets[0].name.clone(),
                Some(wb.sheets[0].identity),
                1,
                (0, 0),
                PivotSpec2 {
                    source: (0, 0, 2, 1),
                    rows,
                    cols,
                    filters,
                    values: vec![ValueField {
                        col: 1,
                        agg: Agg::Sum,
                        label: None,
                        show_as: ShowAs::Normal,
                        base: None,
                    }],
                    layout: PivotLayout::default(),
                },
            );
            m.ensure_ext_synced();
            m
        };

        let host = make_model(
            "Host",
            vec![AxisField { col: 0, group: manual.clone() }],
            vec![],
            vec![],
        );

        // Baseline: solo host DOES alias base 0.
        let solo_cache = crate::pivot_parts2::build_shared_cache(&wb, &host, &[&host]).unwrap();
        let solo_table = crate::pivot_parts2::build_table_xml_from_cache(
            &wb, &host, &solo_cache, 1, "Host", &[],
        ).unwrap();
        assert!(solo_table.contains("axisAliases"), "solo singleton partition should alias base: {solo_table}");

        // Case A: Peer places col 0 ungrouped on cols alongside the manual group on rows.
        let peer_ungrouped = make_model(
            "PeerUngrouped",
            vec![AxisField { col: 0, group: manual.clone() }],
            vec![AxisField { col: 0, group: GroupBy::None }],
            vec![],
        );
        let shared_a =
            crate::pivot_parts2::build_shared_cache(&wb, &host, &[&host, &peer_ungrouped]).unwrap();
        let host_xml_a = crate::pivot_parts2::build_table_xml_from_cache(
            &wb, &host, &shared_a, 1, "Host", &[],
        ).unwrap();
        let peer_xml_a = crate::pivot_parts2::build_table_xml_from_cache(
            &wb, &peer_ungrouped, &shared_a, 1, "PeerUngrouped", &[],
        ).unwrap();
        assert!(!host_xml_a.contains("axisAliases"), "must skip alias when peer uses base ungrouped: {host_xml_a}");
        assert!(host_xml_a.contains(r#"<rowFields count="1"><field x="2"/></rowFields>"#), "{host_xml_a}");
        assert!(peer_xml_a.contains(r#"<colFields count="1"><field x="0"/></colFields>"#), "{peer_xml_a}");

        // Case B: Peer places col 0 in spec.filters.
        let peer_filtered = make_model(
            "PeerFilter",
            vec![AxisField { col: 0, group: manual }],
            vec![],
            vec![FilterField { col: 0, keep: vec!["A".into()] }],
        );
        let shared_b =
            crate::pivot_parts2::build_shared_cache(&wb, &host, &[&host, &peer_filtered]).unwrap();
        let peer_xml_b = crate::pivot_parts2::build_table_xml_from_cache(
            &wb, &peer_filtered, &shared_b, 1, "PeerFilter", &[],
        ).unwrap();
        assert!(!peer_xml_b.contains("axisAliases"), "must skip alias when peer uses base in filters: {peer_xml_b}");
        assert!(peer_xml_b.contains(r#"<rowFields count="1"><field x="2"/></rowFields>"#), "{peer_xml_b}");
        assert!(peer_xml_b.contains(r#"<pageFields count="1"><pageField fld="0""#), "{peer_xml_b}");
    }
}
