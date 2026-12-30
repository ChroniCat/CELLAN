//! Native PivotTable date predicates, evaluated against the workbook calendar.
use crate::{
    formula::{date_to_serial_in, serial_to_date_in},
    model::{DateSystem, Value},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DateUnit {
    Day,
    Week,
    Month,
    Quarter,
    Year,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DateFilterKind {
    Equal,
    NotEqual,
    Before,
    OnOrBefore,
    After,
    OnOrAfter,
    Between,
    NotBetween,
    Relative(DateUnit, i8),
    YearToDate,
    InMonth(u8),
    InQuarter(u8),
}
use DateFilterKind as K;
use DateUnit as U;

pub const CHOICES: &[(DateFilterKind, &str, &str)] = &[
    (K::Equal, "等于", "dateEqual"),
    (K::NotEqual, "不等于", "dateNotEqual"),
    (K::Before, "早于", "dateOlderThan"),
    (K::OnOrBefore, "早于或等于", "dateOlderThanOrEqual"),
    (K::After, "晚于", "dateNewerThan"),
    (K::OnOrAfter, "晚于或等于", "dateNewerThanOrEqual"),
    (K::Between, "介于", "dateBetween"),
    (K::NotBetween, "不介于", "dateNotBetween"),
    (K::Relative(U::Day, -1), "昨天", "yesterday"),
    (K::Relative(U::Day, 0), "今天", "today"),
    (K::Relative(U::Day, 1), "明天", "tomorrow"),
    (K::Relative(U::Week, -1), "上周", "lastWeek"),
    (K::Relative(U::Week, 0), "本周", "thisWeek"),
    (K::Relative(U::Week, 1), "下周", "nextWeek"),
    (K::Relative(U::Month, -1), "上月", "lastMonth"),
    (K::Relative(U::Month, 0), "本月", "thisMonth"),
    (K::Relative(U::Month, 1), "下月", "nextMonth"),
    (K::Relative(U::Quarter, -1), "上季度", "lastQuarter"),
    (K::Relative(U::Quarter, 0), "本季度", "thisQuarter"),
    (K::Relative(U::Quarter, 1), "下季度", "nextQuarter"),
    (K::Relative(U::Year, -1), "去年", "lastYear"),
    (K::Relative(U::Year, 0), "今年", "thisYear"),
    (K::Relative(U::Year, 1), "明年", "nextYear"),
    (K::YearToDate, "年初至今", "yearToDate"),
    (K::InQuarter(1), "每年第一季度", "Q1"),
    (K::InQuarter(2), "每年第二季度", "Q2"),
    (K::InQuarter(3), "每年第三季度", "Q3"),
    (K::InQuarter(4), "每年第四季度", "Q4"),
    (K::InMonth(1), "每年1月", "M1"),
    (K::InMonth(2), "每年2月", "M2"),
    (K::InMonth(3), "每年3月", "M3"),
    (K::InMonth(4), "每年4月", "M4"),
    (K::InMonth(5), "每年5月", "M5"),
    (K::InMonth(6), "每年6月", "M6"),
    (K::InMonth(7), "每年7月", "M7"),
    (K::InMonth(8), "每年8月", "M8"),
    (K::InMonth(9), "每年9月", "M9"),
    (K::InMonth(10), "每年10月", "M10"),
    (K::InMonth(11), "每年11月", "M11"),
    (K::InMonth(12), "每年12月", "M12"),
];

pub fn choice_label(kind: DateFilterKind, en: bool) -> &'static str {
    if !en {
        return CHOICES
            .iter()
            .find(|e| e.0 == kind)
            .map_or("", |e| e.1);
    }
    match kind {
        K::Equal => "Equals",
        K::NotEqual => "Does Not Equal",
        K::Before => "Before",
        K::OnOrBefore => "On or Before",
        K::After => "After",
        K::OnOrAfter => "On or After",
        K::Between => "Between",
        K::NotBetween => "Not Between",
        K::Relative(U::Day, -1) => "Yesterday",
        K::Relative(U::Day, 0) => "Today",
        K::Relative(U::Day, 1) => "Tomorrow",
        K::Relative(U::Week, -1) => "Last Week",
        K::Relative(U::Week, 0) => "This Week",
        K::Relative(U::Week, 1) => "Next Week",
        K::Relative(U::Month, -1) => "Last Month",
        K::Relative(U::Month, 0) => "This Month",
        K::Relative(U::Month, 1) => "Next Month",
        K::Relative(U::Quarter, -1) => "Last Quarter",
        K::Relative(U::Quarter, 0) => "This Quarter",
        K::Relative(U::Quarter, 1) => "Next Quarter",
        K::Relative(U::Year, -1) => "Last Year",
        K::Relative(U::Year, 0) => "This Year",
        K::Relative(U::Year, 1) => "Next Year",
        K::YearToDate => "Year to Date",
        K::InQuarter(1) => "Quarter 1",
        K::InQuarter(2) => "Quarter 2",
        K::InQuarter(3) => "Quarter 3",
        K::InQuarter(4) => "Quarter 4",
        K::InMonth(1) => "January",
        K::InMonth(2) => "February",
        K::InMonth(3) => "March",
        K::InMonth(4) => "April",
        K::InMonth(5) => "May",
        K::InMonth(6) => "June",
        K::InMonth(7) => "July",
        K::InMonth(8) => "August",
        K::InMonth(9) => "September",
        K::InMonth(10) => "October",
        K::InMonth(11) => "November",
        K::InMonth(12) => "December",
        _ => "",
    }
}

impl DateFilterKind {
    pub fn operands(self) -> usize {
        match self {
            K::Between | K::NotBetween => 2,
            K::Equal | K::NotEqual | K::Before | K::OnOrBefore | K::After | K::OnOrAfter => 1,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DateFilter {
    pub kind: DateFilterKind,
    pub first: Option<f64>,
    pub last: Option<f64>,
}

/// WPS treats a date-formatted serial and the same general-format number as different source types.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DateStyles(Vec<bool>);

impl DateStyles {
    pub(crate) fn new(styles: &crate::style::StyleTable) -> Self {
        Self(
            (0..styles.len())
                .map(|i| crate::style::is_calendar_format(&styles.get(i as u16).format))
                .collect(),
        )
    }

    pub(crate) fn contains(&self, style: u16) -> bool {
        self.0.get(usize::from(style)).copied().unwrap_or(false)
    }

    pub(crate) fn has_dates(&self) -> bool {
        self.0.contains(&true)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum PreparedDate {
    Fixed(DateFilterKind, f64, f64),
    Window(f64, f64),
    Month(u8),
    Quarter(u8),
}

impl PreparedDate {
    #[inline]
    pub(crate) fn matches(self, value: &Value, sys: DateSystem) -> bool {
        let Value::Number(n) = *value else {
            return false;
        };
        match self {
            Self::Window(start, end) => {
                n >= start && n < end && serial_to_date_in(sys, n).is_some()
            }
            Self::Fixed(op, a, b) => {
                let cmp = match op {
                    K::Equal => n == a,
                    K::NotEqual => n != a,
                    K::Before => n < a,
                    K::OnOrBefore => n <= a,
                    K::After => n > a,
                    K::OnOrAfter => n >= a,
                    K::Between => (a..=b).contains(&n),
                    K::NotBetween => !(a..=b).contains(&n),
                    _ => false,
                };
                cmp && serial_to_date_in(sys, n).is_some()
            }
            Self::Month(month) => {
                serial_to_date_in(sys, n).is_some_and(|(_, m, _)| m == u32::from(month))
            }
            Self::Quarter(q) => {
                serial_to_date_in(sys, n).is_some_and(|(_, m, _)| (m - 1) / 3 + 1 == u32::from(q))
            }
        }
    }
}

pub fn today(sys: DateSystem) -> f64 {
    crate::formula::functions::EvalCtx::for_workbook(sys)
        .now_serial()
        .floor()
}

/// Every day in this interval would have produced the saved relative-filter bounds.
/// Loaders use their intersection to recover the cached report before the next refresh.
pub(crate) fn cached_reference(
    node: roxmltree::Node<'_, '_>,
    kind: DateFilterKind,
    sys: DateSystem,
) -> Option<(f64, f64)> {
    let dyn_f = node
        .descendants()
        .find(|n| n.has_tag_name("dynamicFilter"))?;
    let start = dyn_f.attribute("val")?.parse::<f64>().ok()?;
    let end = dyn_f.attribute("maxVal")?.parse::<f64>().ok()?;
    if !start.is_finite() || !end.is_finite() || end <= start {
        return None;
    }
    if kind == K::YearToDate {
        return Some((end - 1., end));
    }
    let K::Relative(unit, offset) = kind else {
        return None;
    };
    let inverse = DateFilter {
        kind: K::Relative(unit, -offset),
        first: None,
        last: None,
    };
    match inverse.prepare(sys, start)? {
        PreparedDate::Window(a, b) => Some((a, b)),
        _ => None,
    }
}

impl DateFilter {
    /// Prepare the same calendar predicate once for an entire list of pivot date captions.
    pub fn serial_matcher(self, sys: DateSystem, reference: f64) -> impl Fn(f64) -> bool {
        let filter = self.prepare(sys, reference);
        move |serial| filter.is_some_and(|test| test.matches(&Value::Number(serial), sys))
    }

    pub(crate) fn prepare(self, sys: DateSystem, reference: f64) -> Option<PreparedDate> {
        match self.kind {
            K::InMonth(m) if (1..=12).contains(&m) => Some(PreparedDate::Month(m)),
            K::InQuarter(q) if (1..=4).contains(&q) => Some(PreparedDate::Quarter(q)),
            K::Relative(unit, offset) if (-1..=1).contains(&offset) => {
                let offset = i32::from(offset);
                let reference = reference.floor();
                let (y, m, _) = serial_to_date_in(sys, reference)?;
                let (lo, hi) = match unit {
                    U::Day => (
                        reference + f64::from(offset),
                        reference + f64::from(offset + 1),
                    ),
                    U::Week => {
                        // WPS starts its native relative-week filters on Sunday.
                        let sunday = date_to_serial_in(sys, 1970, 1, 4)?;
                        let start =
                            reference - (reference - sunday).rem_euclid(7.) + f64::from(offset * 7);
                        (start, start + 7.)
                    }
                    U::Month | U::Quarter | U::Year => {
                        let step = match unit {
                            U::Month => 1,
                            U::Quarter => 3,
                            _ => 12,
                        };
                        let current = y * 12 + (m as i32 - 1) / step * step;
                        let start = current + offset * step;
                        let first = |month: i32| {
                            date_to_serial_in(
                                sys,
                                month.div_euclid(12),
                                (month.rem_euclid(12) + 1) as u32,
                                1,
                            )
                        };
                        (first(start)?, first(start + step)?)
                    }
                };
                Some(PreparedDate::Window(lo, hi))
            }
            K::YearToDate => {
                let (year, _, _) = serial_to_date_in(sys, reference)?;
                Some(PreparedDate::Window(
                    date_to_serial_in(sys, year, 1, 1)?,
                    reference.floor() + 1.,
                ))
            }
            op if op.operands() > 0 => {
                let a = self.first?;
                serial_to_date_in(sys, a)?;
                let b = if op.operands() == 2 {
                    let b = self.last?;
                    serial_to_date_in(sys, b)?;
                    if a > b {
                        return None;
                    }
                    b
                } else {
                    a
                };
                Some(PreparedDate::Fixed(op, a, b))
            }
            _ => None,
        }
    }
}

pub(crate) fn read_filter(node: roxmltree::Node<'_, '_>, sys: DateSystem) -> Option<DateFilter> {
    let kind = CHOICES
        .iter()
        .find(|e| Some(e.2) == node.attribute("type"))?
        .0;
    let mut values = node
        .descendants()
        .filter(|n| n.has_tag_name("customFilter") || n.has_tag_name("filter"))
        .filter_map(|n| n.attribute("val"))
        .filter_map(|v| v.parse::<f64>().ok().or_else(|| parse_input(sys, v)));
    let pred = DateFilter {
        kind,
        first: (kind.operands() > 0).then(|| values.next()).flatten(),
        last: (kind.operands() == 2).then(|| values.next()).flatten(),
    };
    if kind.operands() > 0 {
        pred.prepare(sys, 0.)?;
    }
    Some(pred)
}

pub(crate) fn write_filter(
    field: usize,
    id: usize,
    date: DateFilter,
    sys: DateSystem,
    reference: f64,
) -> Option<String> {
    let (_, _, kind) = CHOICES.iter().find(|entry| entry.0 == date.kind)?;
    let prepared = date.prepare(sys, reference)?;
    let child = match prepared {
        PreparedDate::Window(a, b) => {
            format!(r#"<dynamicFilter type="{kind}" val="{a}" maxVal="{b}"/>"#)
        }
        PreparedDate::Month(_) | PreparedDate::Quarter(_) => {
            format!(r#"<dynamicFilter type="{kind}"/>"#)
        }
        PreparedDate::Fixed(op, a, b) => {
            let (and, cmp, last) = match op {
                K::Equal => ("", "equal", None),
                K::NotEqual => ("", "notEqual", None),
                K::Before => ("", "lessThan", None),
                K::OnOrBefore => ("", "lessThanOrEqual", None),
                K::After => ("", "greaterThan", None),
                K::OnOrAfter => ("", "greaterThanOrEqual", None),
                K::Between => (r#" and="1""#, "greaterThanOrEqual", Some("lessThanOrEqual")),
                K::NotBetween => ("", "lessThan", Some("greaterThan")),
                _ => return None,
            };
            let second = last.map_or_else(String::new, |op| {
                format!(r#"<customFilter operator="{op}" val="{b}"/>"#)
            });
            format!(
                r#"<customFilters{and}><customFilter operator="{cmp}" val="{a}"/>{second}</customFilters>"#
            )
        }
    };
    Some(format!(
        r#"<filter evalOrder="-1" fld="{field}" id="{id}" type="{kind}"><autoFilter ref="A1"><filterColumn colId="0">{child}</filterColumn></autoFilter></filter>"#
    ))
}

/// The date range a timeline applies to its source column `col`. Excel reads it from a filter in
/// the report, not from the timeline, and drops the selection at refresh without it.
pub(crate) fn timeline_filter(
    model: &crate::pivot_engine::PivotTableModel,
    col: u32,
    members: &[String],
    sys: DateSystem,
) -> Option<DateFilter> {
    let axes = model.spec.rows.iter().zip(&model.options.row_ext).chain(model.spec.cols.iter().zip(&model.options.col_ext));
    if axes.into_iter().any(|(field, ext)| field.col == col && ext.date_filter.is_some())
        || !model.options.slicer_filters.contains_key(&col)
        || !members.iter().any(|key| crate::pivot::member_date(key).is_some())
    {
        return None;
    }
    let slicer = model.options.slicers.iter().find(|s| s.timeline && s.col == col)?;
    between(slicer.timeline_range.as_ref()?, sys)
}

pub(crate) fn between((from, to): &(String, String), sys: DateSystem) -> Option<DateFilter> {
    let day = |text: &str| parse_input(sys, text.trim().get(..10).unwrap_or(text.trim()));
    let filter = DateFilter { kind: K::Between, first: Some(day(from)?), last: Some(day(to)?) };
    filter.prepare(sys, 0.).map(|_| filter)
}

/// A timeline's range covers its last day up to midnight, unlike a plain date filter.
pub(crate) fn write_timeline_filter(field: usize, id: usize, date: DateFilter, sys: DateSystem) -> Option<String> {
    const WHOLE_DAY: &str = r#"</autoFilter><extLst><ext uri="{0605FD5F-26C8-4aeb-8148-2DB25E43C511}" xmlns:x15="http://schemas.microsoft.com/office/spreadsheetml/2010/11/main"><x15:pivotFilter useWholeDay="1"/></ext></extLst></filter>"#;
    write_filter(field, id, date, sys, 0.).map(|xml| xml.replace("</autoFilter></filter>", WHOLE_DAY))
}

pub fn parse_input(sys: DateSystem, s: &str) -> Option<f64> {
    let s = s.trim().replace('/', "-");
    let (date, time) = s.split_once(['T', ' ']).unwrap_or((&s, ""));
    if date.split('-').count() != 3 || time.split(':').count() > 3 {
        return None;
    }
    let (n, (y, _, _)) = crate::clipboard_xmlss::iso_to_serial(sys, &s)?;
    (n >= 0. && (1900..=9999).contains(&y)).then_some(n)
}
pub fn format_input(sys: DateSystem, serial: f64) -> String {
    crate::clipboard_xmlss::serial_to_iso(sys, serial)
        .map(|s| {
            if let Some(day) = s.strip_suffix("T00:00:00.000") {
                day.to_owned()
            } else {
                s.trim_end_matches('0')
                    .trim_end_matches('.')
                    .replace('T', " ")
            }
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_native_date_filters_match_wps_with_one_reference_day_in_both_calendars() {
        let dates = [
            "2025-01-01",
            "2025-12-01",
            "2026-09-30",
            "2026-10-01",
            "2026-11-01",
            "2026-11-28",
            "2026-11-29",
            "2026-11-30",
            "2026-12-01",
            "2026-12-02",
            "2026-12-02 13:30",
            "2026-12-03",
            "2026-12-06",
            "2026-12-07",
            "2027-01-01",
            "2027-02-02",
        ];
        // Totals from WPS 12.0.29690 on 2026-12-02. The record at 13:30 is included by
        // Today and excluded by dateEqual midnight and by the inclusive midnight upper endpoint.
        let expected = [
            10, 126, 45, 55, 81, 91, 27, 109, 9, 21, 12, 6, 57, 27, 26, 69, 15, 3, 99, 31, 3, 102,
            31, 63, 32, 0, 3, 101, 16, 16, 0, 0, 0, 0, 0, 0, 3, 4, 26, 71,
        ];
        assert_eq!(CHOICES.len(), expected.len());
        for sys in [DateSystem::D1900, DateSystem::D1904] {
            let day = parse_input(sys, "2026-12-02").unwrap();
            for (&(kind, _, native), sum) in CHOICES.iter().zip(expected) {
                let n = kind.operands();
                let predicate = DateFilter {
                    kind,
                    first: (n > 0).then_some(if n == 2 { day - 2. } else { day }),
                    last: (n == 2).then_some(day),
                };
                let xml = write_filter(1, 4, predicate, sys, day).unwrap();
                let dom = roxmltree::Document::parse(&xml).unwrap();
                let read = read_filter(dom.root_element(), sys).unwrap();
                assert_eq!(read, predicate);
                let prepared = read.prepare(sys, day).unwrap();
                let total: usize = dates
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| {
                        prepared.matches(&Value::Number(parse_input(sys, s).unwrap()), sys)
                    })
                    .map(|(i, _)| i + 1)
                    .sum();
                assert_eq!(total, sum, "{native} {sys:?}");
            }
            let prev = DateFilter {
                kind: K::Relative(U::Month, -1),
                first: None,
                last: None,
            };
            let anchor = parse_input(sys, "2024-03-01").unwrap();
            let leap = parse_input(sys, "2024-02-29 23:59").unwrap();
            assert!(
                prev.prepare(sys, anchor)
                    .unwrap()
                    .matches(&Value::Number(leap), sys)
            );
            assert!(
                !prev
                    .prepare(sys, anchor)
                    .unwrap()
                    .matches(&Value::Number(anchor), sys)
            );
            assert!(parse_input(sys, "2023-02-29").is_none());
        }
    }
}
