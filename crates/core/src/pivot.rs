//! 数据透视表共享基础定义：聚合函数（[`Agg`]）、字段分组（[`GroupBy`]）与日期/区间分组辅助函数。
//!
//! 实际计算与渲染已统一收敛至 [`crate::pivot_engine`]，OOXML 写出收敛至
//! [`crate::pivot_parts2::build_model_wb`] + [`crate::pivot_xml::attach_model_for_session_wb`]。

use crate::model::Value;

#[path = "pivot_members.rs"]
mod members;
pub use members::{MemberSelection, fold_case, member_caption, member_date, member_is_selected, member_key, member_matches, member_number, typed_member_key};
pub(crate) use members::{legacy_ambiguous, legacy_number_key, member_class, typed_member_value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Agg {
    Sum,
    Count,
    Avg,
    Max,
    Min,
    /// 仅统计数值单元格个数（Excel: 数值计数 / countNums）
    CountNums,
    /// 非重复值个数（Excel: 非重复计数）
    DistinctCount,
    /// 乘积（Excel: product）
    Product,
    /// 样本标准差（Excel: stdDev）
    StdDev,
    /// 总体标准差（Excel: stdDevp）
    StdDevP,
    /// 样本方差（Excel: var）
    Var,
    /// 总体方差（Excel: varp）
    VarP,
    /// 中位数（进阶分析）
    Median,
}

impl Agg {
    /// Aggregations supported by a conventional worksheet-backed PivotTable.
    pub const NATIVE: &'static [Agg] = &[
        Agg::Sum, Agg::Count, Agg::Avg, Agg::Max, Agg::Min, Agg::Product,
        Agg::CountNums, Agg::StdDev, Agg::StdDevP, Agg::Var, Agg::VarP,
    ];

    pub fn is_native(self) -> bool {
        self.ooxml_subtotal().is_some()
    }

    pub const ALL: &'static [Agg] = &[
        Agg::Sum,
        Agg::Count,
        Agg::Avg,
        Agg::Max,
        Agg::Min,
        Agg::CountNums,
        Agg::DistinctCount,
        Agg::Median,
        Agg::Product,
        Agg::StdDev,
        Agg::StdDevP,
        Agg::Var,
        Agg::VarP,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Agg::Sum => "求和",
            Agg::Count => "计数",
            Agg::Avg => "平均值",
            Agg::Max => "最大值",
            Agg::Min => "最小值",
            Agg::CountNums => "数值计数",
            Agg::DistinctCount => "非重复计数",
            Agg::Product => "乘积",
            Agg::StdDev => "标准差",
            Agg::StdDevP => "总体标准差",
            Agg::Var => "方差",
            Agg::VarP => "总体方差",
            Agg::Median => "中位数",
        }
    }

    /// Return the OOXML subtotal only when it represents this aggregation exactly.
    pub fn ooxml_subtotal(self) -> Option<&'static str> {
        match self {
            Agg::Sum => Some("sum"),
            Agg::Count => Some("count"),
            Agg::Avg => Some("average"),
            Agg::Max => Some("max"),
            Agg::Min => Some("min"),
            Agg::CountNums => Some("countNums"),
            Agg::DistinctCount => None,
            Agg::Product => Some("product"),
            Agg::StdDev => Some("stdDev"),
            Agg::StdDevP => Some("stdDevp"),
            Agg::Var => Some("var"),
            Agg::VarP => Some("varp"),
            Agg::Median => None,
        }
    }

    pub fn from_ooxml_subtotal(s: Option<&str>) -> Self {
        match s.unwrap_or("sum") {
            "count" => Agg::Count,
            "average" => Agg::Avg,
            "max" => Agg::Max,
            "min" => Agg::Min,
            "countNums" => Agg::CountNums,
            "product" => Agg::Product,
            "stdDev" => Agg::StdDev,
            "stdDevp" => Agg::StdDevP,
            "var" => Agg::Var,
            "varp" => Agg::VarP,
            _ => Agg::Sum,
        }
    }

    pub fn is_count_like(self) -> bool {
        matches!(self, Agg::Count | Agg::CountNums | Agg::DistinctCount)
    }
}

/// 行/列字段的分组方式
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum GroupBy {
    None,
    /// 日期按年（yyyy）
    Year,
    /// 日期按季度（yyyy-Q1..Q4）
    Quarter,
    /// 日期按月（yyyy-mm）
    Month,
    /// 日期按周（ISO yyyy-Www）
    Week,
    /// 日期按日（yyyy-mm-dd）
    Day,
    /// 时间按小时（00..23时）
    Hours,
    /// 时间按分钟（00..59分）
    Minutes,
    /// 时间按秒（00..59秒）
    Seconds,
    /// 日期按指定天数间隔分档（如每 7 天一档，支持自定义起止日期）
    DayInterval {
        start: f64,
        end: f64,
        step_days: u32,
        auto_start: bool,
        auto_end: bool,
    },
    /// 数值按区间（桶宽）
    Bucket(f64),
    /// 原生月份和季度组合可跨年合并同一月份或季度。
    MonthOfYear,
    QuarterOfYear,
    /// 外部报表可指定不与零点对齐的数值分档起点和截止值。
    BoundedBucket { start: f64, end: f64, step: f64, auto_start: bool, auto_end: bool },
    Manual(std::sync::Arc<std::collections::BTreeMap<String, String>>),
    /// A calendar part limited to an explicit "starting at / ending at" range. Dates outside it
    /// fall into one `<start` or `>end` item, as in Excel.
    DateBounds { part: Box<GroupBy>, start: Option<f64>, end: Option<f64> },
}

impl Default for GroupBy {
    fn default() -> Self {
        GroupBy::None
    }
}

impl GroupBy {
    /// The calendar part or grouping mode without its optional date limits.
    pub fn part(&self) -> &GroupBy {
        if let GroupBy::DateBounds { part, .. } = self { part } else { self }
    }

    pub fn label(&self) -> String {
        match self {
            GroupBy::None => "不分组".into(),
            GroupBy::Year => "按年".into(),
            GroupBy::Quarter => "按季".into(),
            GroupBy::Month => "按月".into(),
            GroupBy::Week => "按周".into(),
            GroupBy::Day => "按日".into(),
            GroupBy::Hours => "按小时".into(),
            GroupBy::Minutes => "按分".into(),
            GroupBy::Seconds => "按秒".into(),
            GroupBy::DayInterval { step_days, .. } => format!("每 {step_days} 天"),
            GroupBy::Bucket(n) => format!("每 {n} 一档"),
            GroupBy::MonthOfYear => "按月份".into(),
            GroupBy::QuarterOfYear => "按季度".into(),
            GroupBy::BoundedBucket { start, end, step, .. } => format!("{start} 至 {end}，每 {step} 一档"),
            GroupBy::Manual(_) => "手动组合".into(),
            GroupBy::DateBounds { part, start, end } => {
                let day = |edge: &Option<f64>| edge.map_or_else(|| "自动".to_owned(), day_label);
                format!("{}，{} 至 {}", part.label(), day(start), day(end))
            }
        }
    }
}

/// 尝试从单元格值解析 `(年, 月, 日)`（兼容 Excel 日期序列号与常见中英文日期文本）。
pub fn parse_date_ymd(v: &Value) -> Option<(i32, u32, u32)> {
    match v {
        Value::Number(serial) => {
            if !serial.is_finite() {
                return None;
            }
            let minimum = if crate::formula::current_date_system().is_1904() { 0.0 } else { 1.0 };
            // Snap values within 1e-5s of midnight forward to the next day so
            // `parse_date_ymd` and `parse_datetime_hms` stay consistent on day boundaries.
            let adj = if *serial >= 0.0 && serial.fract() * 86_400.0 + 1e-5 >= 86_400.0 {
                serial.floor() + 1.0
            } else {
                *serial
            };
            if adj >= minimum && adj < 2_958_466.0 {
                crate::formula::serial_to_date_pub(adj)
            } else {
                None
            }
        }
        Value::Text(t) => {
            let t = t.trim();
            if t.is_empty() {
                return None;
            }
            // 去掉尾部时间部分
            let date_part = t.split([' ', 'T']).next().unwrap_or(t);
            let mut it = date_part
                .split(['-', '/', '.', '年', '月', '日'])
                .filter(|s| !s.is_empty());
            let y = it.next().and_then(|s| s.parse::<i32>().ok())?;
            let m = it.next().and_then(|s| s.parse::<u32>().ok())?;
            // "2025-03" is the first of that month. "2025-03-待定" names no day at all.
            let d = it.next().map_or(Some(1), |s| s.parse::<u32>().ok())?;
            if (1900..=2999).contains(&y) && (1..=12).contains(&m) && (1..=days_in_month(y, m)).contains(&d) {
                Some((y, m, d))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// February 1900 keeps the 29th that Excel gives it.
fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        2 if y == 1900 || (y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn iso_week(y: i32, m: u32, d: u32) -> (i32, u32) {
    let cur = days_from_civil(y, m, d);
    // 1970-01-01 was Thursday (ISO weekday = 4, 1=Mon..7=Sun)
    let wd = (cur + 3).rem_euclid(7) + 1;
    let thu = cur + (4 - wd);
    // Find civil year of that Thursday
    let z = thu + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let tm = if mp < 10 { mp + 3 } else { mp - 9 };
    let iso_y = (yoe as i64 + era * 400 + if tm <= 2 { 1 } else { 0 }) as i32;
    let jan4 = days_from_civil(iso_y, 1, 4);
    let jan4_wd = (jan4 + 3).rem_euclid(7) + 1;
    let week1_mon = jan4 - (jan4_wd - 1);
    let w = ((cur - week1_mon).div_euclid(7) + 1).clamp(1, 53) as u32;
    (iso_y, w)
}

/// 尝试从单元格值解析 `(时, 分, 秒)`（兼容 Excel 日期时间小数部分与 `HH:MM[:SS]` 文本）。
pub fn parse_datetime_hms(v: &Value) -> Option<(u32, u32, u32)> {
    match v {
        Value::Number(serial) if serial.is_finite() && *serial >= 0.0 => {
            let frac = serial.fract().abs();
            // Floor with a tiny epsilon (1e-5s) so binary rounding of exact timestamps
            // like `45292 + 1/24` snaps to `01:00:00`, while genuine sub-second times
            // like `23:59:59.9` stay `23:59:59` instead of wrapping to `00:00:00`.
            let total_secs = (frac * 86_400.0 + 1e-5).floor() as u32 % 86_400;
            Some((total_secs / 3600, (total_secs % 3600) / 60, total_secs % 60))
        }
        Value::Text(t) => {
            let t = t.trim();
            let time_part = t
                .split([' ', 'T'])
                .find(|seg| seg.contains(':'))
                .unwrap_or(t);
            let mut it = time_part.split(':');
            let h = it.next()?.trim().parse::<u32>().ok()?;
            let m = it.next()?.trim().parse::<u32>().ok()?;
            let s = match it.next() {
                Some(s) => s.split('.').next().unwrap_or(s).trim().parse::<u32>().ok()?,
                None => 0,
            };
            if h < 24 && m < 60 && s < 60 {
                Some((h, m, s))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Position of a date label relative to the limits of its grouping: `<2026-01-01` comes before
/// every period and `>2026-07-01` after, whatever the periods are called.
pub fn date_limit_rank(raw: &str) -> u8 {
    let text = member_caption(raw);
    let outside = |rest: &str| rest.len() == 10 && parse_date_ymd(&Value::text(rest)).is_some();
    match text.as_bytes().first() {
        Some(b'<') if outside(&text[1..]) => 0,
        Some(b'>') if outside(&text[1..]) => 2,
        _ => 1,
    }
}

/// 为数值区间 / 天数区间分组标签提取精确数值排序键：
/// `<start` -> `(0, start)`，`a~b` -> `(1, a)`，`>end` -> `(2, end)`。
pub fn bucket_sort_key(raw: &str) -> Option<(u8, f64)> {
    let s = member_caption(raw);
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('<') {
        if let Ok(n) = rest.trim().parse::<f64>()
            && n.is_finite()
        {
            return Some((0, n));
        }
        if let Some((y, m, d)) = parse_date_ymd(&Value::text(rest.trim())) {
            return Some((0, days_from_civil(y, m, d) as f64));
        }
        return None;
    }
    if let Some(rest) = s.strip_prefix('>') {
        if let Ok(n) = rest.trim().parse::<f64>()
            && n.is_finite()
        {
            return Some((2, n));
        }
        if let Some((y, m, d)) = parse_date_ymd(&Value::text(rest.trim())) {
            return Some((2, days_from_civil(y, m, d) as f64));
        }
        return None;
    }
    let (lhs, rhs) = s.split_once('~')?;
    if let (Ok(a), Ok(b)) = (lhs.trim().parse::<f64>(), rhs.trim().parse::<f64>())
        && a.is_finite()
        && b.is_finite()
    {
        return Some((1, a));
    }
    if let (Some((y1, m1, d1)), Some((y2, m2, d2))) = (
        parse_date_ymd(&Value::text(lhs.trim())),
        parse_date_ymd(&Value::text(rhs.trim())),
    ) {
        let _ = (y2, m2, d2);
        return Some((1, days_from_civil(y1, m1, d1) as f64));
    }
    None
}

fn day_label(serial: f64) -> String {
    crate::formula::serial_to_date_pub(serial)
        .map(|(y, m, d)| format!("{y:04}-{m:02}-{d:02}"))
        .unwrap_or_else(|| serial.to_string())
}

/// Position of a date relative to an explicit grouping range; `None` when it is not a date.
pub(crate) fn date_bounds_side(v: &Value, start: Option<f64>, end: Option<f64>) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let serial = match v {
        Value::Number(n) if parse_date_ymd(v).is_some() => *n,
        _ => {
            let (y, m, d) = parse_date_ymd(v)?;
            crate::formula::date_to_serial_in(crate::formula::current_date_system(), y, m, d)?
        }
    };
    Some(if start.is_some_and(|s| serial < s) {
        Less
    } else if end.is_some_and(|e| serial > e) {
        Greater
    } else {
        Equal
    })
}

/// 把行/列字段的原始值按分组方式变成标签
pub fn group_key(v: &Value, g: &GroupBy) -> String {
    match g {
        GroupBy::DateBounds { part, start, end } => match date_bounds_side(v, *start, *end) {
            Some(std::cmp::Ordering::Less) => format!("<{}", day_label(start.unwrap_or_default())),
            Some(std::cmp::Ordering::Greater) => format!(">{}", day_label(end.unwrap_or_default())),
            _ => group_key(v, part),
        },
        GroupBy::None => v.display(),
        GroupBy::Hours | GroupBy::Minutes | GroupBy::Seconds => {
            let Some((h, m, s)) = parse_datetime_hms(v) else {
                return v.display();
            };
            match g {
                GroupBy::Hours => format!("{h:02}时"),
                GroupBy::Minutes => format!("{m:02}分"),
                GroupBy::Seconds => format!("{s:02}秒"),
                _ => unreachable!(),
            }
        }
        GroupBy::DayInterval {
            start,
            end,
            step_days,
            auto_start,
            auto_end,
        } => {
            if !start.is_finite() || !end.is_finite() {
                return v.display();
            }
            let step = (*step_days).max(1) as f64;
            let serial = match v {
                Value::Number(n) if parse_date_ymd(v).is_some() => {
                    if n.fract() * 86_400.0 + 1e-5 >= 86_400.0 {
                        n.floor() + 1.0
                    } else {
                        n.floor()
                    }
                }
                _ => match parse_date_ymd(v) {
                    Some((y, m, d)) => match crate::formula::date_to_serial_in(
                        crate::formula::current_date_system(),
                        y,
                        m,
                        d,
                    ) {
                        Some(s) => s,
                        None => return v.display(),
                    },
                    None => return v.display(),
                },
            };
            let fmt_day = |s: f64| -> String {
                crate::formula::serial_to_date_pub(s)
                    .map(|(y, m, d)| format!("{y:04}-{m:02}-{d:02}"))
                    .unwrap_or_else(|| format!("{s}"))
            };
            let s0 = start.floor();
            let s1 = end.floor();
            if !auto_start && serial < s0 {
                return format!("<{}", fmt_day(s0));
            }
            if !auto_end && serial > s1 {
                return format!(">{}", fmt_day(s1));
            }
            let b = s0 + ((serial - s0) / step).floor() * step;
            let b_end = b + step - 1.0;
            format!("{}~{}", fmt_day(b), fmt_day(b_end))
        }
        GroupBy::Year | GroupBy::Quarter | GroupBy::Month | GroupBy::Week | GroupBy::Day
        | GroupBy::MonthOfYear | GroupBy::QuarterOfYear => {
            let Some((y, m, d)) = parse_date_ymd(v) else {
                return v.display();
            };
            match g {
                GroupBy::Year => format!("{y}"),
                GroupBy::Quarter => format!("{y}-Q{}", (m - 1) / 3 + 1),
                GroupBy::Month => format!("{y}-{m:02}"),
                GroupBy::MonthOfYear => format!("{m:02}月"),
                GroupBy::QuarterOfYear => format!("第{}季度", m.div_ceil(3)),
                GroupBy::Week => {
                    let (iy, w) = iso_week(y, m, d);
                    format!("{iy}-W{w:02}")
                }
                GroupBy::Day => format!("{y}-{m:02}-{d:02}"),
                _ => unreachable!(),
            }
        }
        GroupBy::Manual(items) => {
            let raw = v.display();
            let lookup = if raw.is_empty() { "(空白)" } else { &raw };
            items.get(&member_key(v, &GroupBy::None)).or_else(|| items.get(lookup)).cloned().unwrap_or(raw)
        }
        GroupBy::Bucket(w) | GroupBy::BoundedBucket { step: w, .. } => {
            if !w.is_finite() || *w <= 0.0 {
                return v.display();
            }
            let Value::Number(n) = *v else {
                return v.display();
            };
            if !n.is_finite() {
                return v.display();
            }
            if let GroupBy::BoundedBucket { start, end, auto_start, auto_end, .. } = g {
                if !auto_start && n < *start { return format!("<{start}") }
                if !auto_end && n > *end { return format!(">{end}") }
            }
            let origin = bucket_origin(g);
            let b = bucket_edge(origin, *w, bucket_index(n, g));
            if !b.is_finite() {
                return v.display();
            }
            format!("{b}~{}", bucket_edge(origin, *w, bucket_index(n, g) + 1.0))
        }
    }
}

fn bucket_origin(group: &GroupBy) -> f64 {
    if let GroupBy::BoundedBucket { start, .. } = group { *start } else { 0.0 }
}

/// Zero-based interval holding `n`. A value within rounding error of an edge sits exactly
/// on it, so 0.3 with a 0.1 step starts the fourth interval. Excel closes the last
/// interval at the end of the range instead of opening a new one for the end value itself.
pub(crate) fn bucket_index(n: f64, group: &GroupBy) -> f64 {
    let (GroupBy::Bucket(width) | GroupBy::BoundedBucket { step: width, .. }) = group else {
        return 0.0;
    };
    let origin = bucket_origin(group);
    let index = intervals(origin, n, *width);
    match group {
        GroupBy::BoundedBucket { start, end, .. } if n == *end && n > *start && index.fract() == 0.0 => index - 1.0,
        _ => index.floor(),
    }
}

/// Widths between `from` and `to`, whole when they are apart by nothing but binary rounding.
/// That rounding follows the size of the two numbers, not how many intervals lie between them.
fn intervals(from: f64, to: f64, width: f64) -> f64 {
    let quotient = (to - from) / width;
    let rounding = 4.0 * f64::EPSILON * from.abs().max(to.abs()) / width;
    let nearest = quotient.round();
    if (quotient - nearest).abs() <= rounding.clamp(1e-9, 0.01) { nearest } else { quotient }
}

/// Interval edge without the binary noise of `0.1 * 3`.
pub(crate) fn bucket_edge(origin: f64, width: f64, index: f64) -> f64 {
    let edge = origin + index * width;
    format!("{edge:.14e}").parse().map_or(edge, |v: f64| if v == 0.0 { 0.0 } else { v })
}

/// Number of intervals Excel lists between `start` and `end`.
pub(crate) fn bucket_count(start: f64, end: f64, width: f64) -> f64 {
    intervals(start, end, width).ceil().max(1.0)
}

/// Excel 值字段标题的前缀
pub fn agg_prefix(agg: Agg) -> &'static str {
    match agg {
        Agg::Sum => "求和项",
        Agg::Count => "计数项",
        Agg::Avg => "平均值项",
        Agg::Max => "最大值项",
        Agg::Min => "最小值项",
        Agg::CountNums => "数值计数项",
        Agg::DistinctCount => "非重复计数项",
        Agg::Product => "乘积项",
        Agg::StdDev => "标准差项",
        Agg::StdDevP => "总体标准差项",
        Agg::Var => "方差项",
        Agg::VarP => "总体方差项",
        Agg::Median => "中位数项",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_key_formats_dates_and_buckets() {
        let d = Value::Text("2024-02-15".into());
        assert_eq!(group_key(&d, &GroupBy::Year), "2024");
        assert_eq!(group_key(&d, &GroupBy::Quarter), "2024-Q1");
        assert_eq!(group_key(&d, &GroupBy::Month), "2024-02");
        assert_eq!(group_key(&d, &GroupBy::Day), "2024-02-15");
        assert_eq!(group_key(&d, &GroupBy::Week), "2024-W07");

        assert_eq!(group_key(&Value::Number(42.0), &GroupBy::Bucket(50.0)), "0~50");
        assert_eq!(group_key(&Value::Number(120.0), &GroupBy::Bucket(50.0)), "100~150");
    }

    #[test]
    fn agg_ooxml_subtotal_roundtrip() {
        for agg in [
            Agg::Sum,
            Agg::Count,
            Agg::Avg,
            Agg::Max,
            Agg::Min,
            Agg::CountNums,
            Agg::Product,
            Agg::StdDev,
            Agg::StdDevP,
            Agg::Var,
            Agg::VarP,
        ] {
            assert_eq!(Agg::from_ooxml_subtotal(agg.ooxml_subtotal()), agg);
        }
    }
}
