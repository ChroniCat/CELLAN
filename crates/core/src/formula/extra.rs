//! 第二批函数：统计分布、工程、高级财务、数据库、杂项。
//! 由 `functions::call` 在未命中时转入，命中返回 Some。

use super::dist;
mod bessel;
mod binomial_inverse;
mod regression;
mod regex;
use super::functions::{
    arg, current_date_system, date_to_serial_in, first_numbers, int_arg, num,
    numbers, opt_num, r, range_dims, range_get, serial_to_date_in, text,
};
use super::{Arg, ErrKind, FValue};
use crate::model::DateSystem;
use std::sync::Arc;

fn regex_option(args: &[Arg], i: usize) -> Result<i64, ErrKind> {
    match args.get(i) {
        Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, i),
        _ => Ok(0),
    }
}

fn regex_case_insensitive(args: &[Arg], i: usize) -> Result<bool, ErrKind> {
    match args.get(i) {
        Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => {
            let v = num(args, i)?;
            if !v.is_finite() || v < 0.0 || v >= 2.0 {
                return Err(ErrKind::Value);
            }
            Ok(v.trunc() as i64 == 1)
        }
        _ => Ok(false),
    }
}

fn regex_return_mode(args: &[Arg], i: usize) -> Result<i64, ErrKind> {
    match args.get(i) {
        Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => {
            let v = num(args, i)?;
            if !v.is_finite() || v < 0.0 || v >= 3.0 {
                return Err(ErrKind::Value);
            }
            Ok(v.trunc() as i64)
        }
        _ => Ok(0),
    }
}

/// Validate and parse optional day-count `basis` in `0..=4`, rejecting `< 0.0`
/// before truncation and preventing `i64 -> i32` wrap-around.
fn basis_arg(args: &[Arg], i: usize, atp: bool) -> Result<i32, ErrKind> {
    let raw = match args.get(i) {
        Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => {
            if atp { atp_num(args, i)? } else { num(args, i)? }
        }
        _ => 0.0,
    };
    if !raw.is_finite() || raw < 0.0 || raw.trunc() > 4.0 {
        return Err(ErrKind::Num);
    }
    Ok(raw.trunc() as i32)
}

fn ifs_ranges_and_criteria<'a>(
    args: &'a [Arg],
) -> Result<(&'a [FValue], Vec<&'a [FValue]>, Vec<&'a Arg>), ErrKind> {
    let target_arg = args.first().ok_or(ErrKind::Value)?;
    if let Arg::Val(FValue::Error(e)) = target_arg {
        return Err(*e);
    }
    let rest = &args[1..];
    if rest.is_empty() || !rest.len().is_multiple_of(2) {
        return Err(ErrKind::Value);
    }
    let shape = range_dims(target_arg);
    let mut ranges = Vec::with_capacity(rest.len() / 2);
    let mut crit_args = Vec::with_capacity(rest.len() / 2);
    for pair in rest.chunks_exact(2) {
        if let Arg::Val(FValue::Error(e)) = &pair[0] {
            return Err(*e);
        }
        if range_dims(&pair[0]) != shape {
            return Err(ErrKind::Value);
        }
        ranges.push(pair[0].slice());
        crit_args.push(&pair[1]);
    }
    Ok((target_arg.slice(), ranges, crit_args))
}

fn arg_ref(args: &[Arg], i: usize) -> &FValue {
    match args.get(i) {
        Some(Arg::Val(v)) => v,
        Some(Arg::Range { values, .. }) => values.first().unwrap_or(&FValue::Empty),
        None => &FValue::Empty,
    }
}

fn value_text_cow(v: &FValue) -> Result<std::borrow::Cow<'_, str>, ErrKind> {
    match v {
        FValue::Text(s) => Ok(std::borrow::Cow::Borrowed(s.as_ref())),
        FValue::Empty => Ok(std::borrow::Cow::Borrowed("")),
        FValue::Bool(b) => Ok(std::borrow::Cow::Borrowed(if *b { "TRUE" } else { "FALSE" })),
        FValue::Error(e) => Err(*e),
        other => other.to_text().map(std::borrow::Cow::Owned),
    }
}

fn text_cow(args: &[Arg], i: usize) -> Result<std::borrow::Cow<'_, str>, ErrKind> {
    value_text_cow(arg_ref(args, i))
}

/// 双参数分布的统一入口：Excel 的 cumulative 是第三个参数
fn cum(args: &[Arg], i: usize) -> Result<bool, ErrKind> {
    match args.get(i) {
        None => Ok(true),
        Some(a) => match a.first() {
            FValue::Empty => Ok(false),
            v => v.to_bool(),
        },
    }
}

fn check_p(p: f64) -> Result<f64, ErrKind> {
    if !(0.0..=1.0).contains(&p) {
        Err(ErrKind::Num)
    } else {
        Ok(p)
    }
}

fn check_p_open(p: f64) -> Result<f64, ErrKind> {
    if p > 0.0 && p < 1.0 {
        Ok(p)
    } else {
        Err(ErrKind::Num)
    }
}

fn strict_num(v: &FValue) -> Result<f64, ErrKind> {
    match v {
        FValue::Number(n) if n.is_finite() => Ok(*n),
        FValue::Error(e) => Err(*e),
        _ => Err(ErrKind::Value),
    }
}

fn ols_num(v: &FValue) -> Result<f64, ErrKind> {
    match v {
        FValue::Number(n) if n.is_finite() => Ok(*n),
        _ => Err(ErrKind::Value),
    }
}

fn is_scalar_empty(a: &Arg) -> bool {
    match a {
        Arg::Val(FValue::Empty) => true,
        Arg::Range { values, rows, cols } => {
            *rows == 1 && *cols == 1 && matches!(values.first(), Some(FValue::Empty))
        }
        _ => false,
    }
}

fn scalar_error(a: &Arg) -> Option<ErrKind> {
    match a {
        Arg::Val(FValue::Error(e)) => Some(*e),
        Arg::Range { values, rows, cols } if *rows == 1 && *cols == 1 => {
            if let Some(FValue::Error(e)) = values.first() {
                Some(*e)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// 成对提取两个区域/数组中同位置均为 `FValue::Number` 的数值对。
/// 单格错误立即传播，单格空白返回 `#VALUE!`，长度不等返回 `#N/A`，任一侧为空白/文本/布尔则跳过该对。
pub(super) fn paired_numbers(a: &Arg, b: &Arg) -> Result<(Vec<f64>, Vec<f64>), ErrKind> {
    for arg in [a, b] {
        if let Some(e) = scalar_error(arg) {
            return Err(e);
        }
        if is_scalar_empty(arg) {
            return Err(ErrKind::Value);
        }
    }
    let sa = a.slice();
    let sb = b.slice();
    if sa.len() != sb.len() {
        return Err(ErrKind::Na);
    }
    let mut xs = Vec::with_capacity(sa.len());
    let mut ys = Vec::with_capacity(sb.len());
    for (va, vb) in sa.iter().zip(sb.iter()) {
        if let FValue::Error(e) = va {
            return Err(*e);
        }
        if let FValue::Error(e) = vb {
            return Err(*e);
        }
        if let (FValue::Number(na), FValue::Number(nb)) = (va, vb) {
            xs.push(*na);
            ys.push(*nb);
        }
    }
    Ok((xs, ys))
}

/// 将单参数统计查询（如 PERCENTILE.EXC / QUARTILE.EXC / FORECAST）沿数组参数提升。
fn lift_single_arg(
    a: &Arg,
    f: impl Fn(&FValue) -> Result<FValue, ErrKind>,
) -> Result<FValue, ErrKind> {
    let (rows, cols) = range_dims(a);
    if rows <= 1 && cols <= 1 {
        return f(&a.first());
    }
    let total = super::checked_array_len(rows, cols, super::MAX_ARRAY_CELLS)?;
    let slice = a.slice();
    let mut out = Vec::with_capacity(total);
    for idx in 0..total {
        let v = slice.get(idx).unwrap_or(&FValue::Empty);
        out.push(f(v).unwrap_or_else(FValue::Error));
    }
    Ok(FValue::Array(Arc::new(super::value::Array::new(rows, cols, out))))
}

/// 沿任意数量标量/数组参数按 Excel `#N/A` 补齐广播规则进行元素级提升。
fn lift_broadcast_args(
    args: &[&Arg],
    f: impl Fn(&[&FValue]) -> Result<FValue, ErrKind>,
) -> Result<FValue, ErrKind> {
    let mut rows = 1usize;
    let mut cols = 1usize;
    let mut is_array = false;
    let dims: Vec<(usize, usize)> = args
        .iter()
        .map(|a| {
            let (r, c) = range_dims(a);
            if r > 1 || c > 1 {
                is_array = true;
                rows = rows.max(r);
                cols = cols.max(c);
            }
            (r, c)
        })
        .collect();
    if !is_array {
        let vals: Vec<FValue> = args.iter().map(|a| a.first()).collect();
        let refs: Vec<&FValue> = vals.iter().collect();
        return f(&refs);
    }
    let total = super::checked_array_len(rows, cols, super::MAX_ARRAY_CELLS)?;
    let slices: Vec<&[FValue]> = args.iter().map(|a| a.slice()).collect();
    let na = FValue::Error(ErrKind::Na);
    let mut out = Vec::with_capacity(total);
    let mut refs: Vec<&FValue> = Vec::with_capacity(args.len());
    for rr in 0..rows {
        for cc in 0..cols {
            refs.clear();
            let mut oob = false;
            for (i, &(ar, ac)) in dims.iter().enumerate() {
                let ri = if ar <= 1 { 0 } else { rr };
                let ci = if ac <= 1 { 0 } else { cc };
                if ri >= ar || ci >= ac {
                    oob = true;
                    break;
                }
                let idx = ri * ac.max(1) + ci;
                refs.push(slices[i].get(idx).unwrap_or(&FValue::Empty));
            }
            if oob {
                out.push(na.clone());
            } else {
                out.push(f(&refs).unwrap_or_else(FValue::Error));
            }
        }
    }
    Ok(FValue::Array(Arc::new(super::value::Array::new(rows, cols, out))))
}

fn collect_a_numbers(args: &[Arg]) -> Result<Vec<f64>, ErrKind> {
    let mut nums = Vec::new();
    for a in args {
        match a {
            Arg::Range { values, .. } => {
                for v in values.iter() {
                    match v {
                        FValue::Error(e) => return Err(*e),
                        FValue::Empty => {}
                        FValue::Number(n) => nums.push(*n),
                        FValue::Bool(b) => nums.push(if *b { 1.0 } else { 0.0 }),
                        FValue::Text(_) => nums.push(0.0),
                        FValue::Lambda(_) => return Err(ErrKind::Value),
                        FValue::Array(_) => {}
                    }
                }
            }
            Arg::Val(FValue::Array(arr)) => {
                for v in arr.data.iter() {
                    match v {
                        FValue::Error(e) => return Err(*e),
                        FValue::Empty => {}
                        FValue::Number(n) => nums.push(*n),
                        FValue::Bool(b) => nums.push(if *b { 1.0 } else { 0.0 }),
                        FValue::Text(_) => nums.push(0.0),
                        FValue::Lambda(_) => return Err(ErrKind::Value),
                        FValue::Array(_) => {}
                    }
                }
            }
            Arg::Val(v) => match v {
                FValue::Error(e) => return Err(*e),
                FValue::Empty => nums.push(0.0),
                FValue::Number(n) => nums.push(*n),
                FValue::Bool(b) => nums.push(if *b { 1.0 } else { 0.0 }),
                FValue::Text(_) => nums.push(v.to_number()?),
                FValue::Lambda(_) => return Err(ErrKind::Value),
                FValue::Array(_) => unreachable!(),
            },
        }
    }
    Ok(nums)
}

pub(super) fn stdevpa(args: &[Arg]) -> Result<FValue, ErrKind> {
    let nums = collect_a_numbers(args)?;
    Ok(FValue::number(super::functions::std_dev(&nums, false)?))
}

pub(super) fn varpa(args: &[Arg]) -> Result<FValue, ErrKind> {
    let nums = collect_a_numbers(args)?;
    let sd = super::functions::std_dev(&nums, false)?;
    Ok(FValue::number(sd * sd))
}

pub(super) fn munit(args: &[Arg]) -> Result<FValue, ErrKind> {
    let dim = int_arg(args, 0)?;
    if dim <= 0 {
        return Err(ErrKind::Value);
    }
    let n = dim as usize;
    let total = super::checked_array_len(n, n, super::MAX_ARRAY_CELLS)?;
    let mut out = vec![FValue::Number(0.0); total];
    for i in 0..n {
        out[i * n + i] = FValue::Number(1.0);
    }
    Ok(FValue::Array(Arc::new(super::value::Array::new(n, n, out))))
}

/// 逐项累加（概率区间、VDB 逐期递推）的直接计算上限；更长的输入改用下面的有界算法。
const MAX_DIRECT_TERMS: f64 = 100_000.0;
/// `unimodal_range_mass` 的总步数上限，超出返回 #NUM!，保证单次求值有界。
const MAX_UNIMODAL_STEPS: usize = 5_000_000;
/// f64 能逐一表示的最大整数；超过后 `i + 1.0 == i`，逐项递推不再前进。
const MAX_EXACT_INT: f64 = 9_007_199_254_740_992.0;

/// 先增后减的离散分布在 `range` 内的概率。从峰值按相邻项之比向两侧递推，再以总质量归一，
/// 只走峰值附近的有效项，也不经过大参数下会丢精度的 `gamma_ln` 相减。
/// `up(i)` = 质量(i+1)/质量(i)，`down(i)` = 质量(i-1)/质量(i)。
fn unimodal_range_mass(
    support: (f64, f64),
    range: (f64, f64),
    mode: f64,
    up: impl Fn(f64) -> f64,
    down: impl Fn(f64) -> f64,
) -> Result<f64, ErrKind> {
    const NEGLIGIBLE: f64 = f64::EPSILON / 16.0;
    if support.1 > MAX_EXACT_INT {
        return Err(ErrKind::Num);
    }
    let peak = mode.floor().clamp(support.0, support.1);
    let inside = |i: f64| i >= range.0 && i <= range.1;
    let mut total = 1.0f64;
    let mut part = if inside(peak) { 1.0f64 } else { 0.0 };
    let mut steps = 0usize;
    for upward in [true, false] {
        let mut i = peak;
        let mut mass = 1.0f64;
        while if upward { i < support.1 } else { i > support.0 } {
            mass *= if upward { up(i) } else { down(i) };
            i += if upward { 1.0 } else { -1.0 };
            total += mass;
            if inside(i) {
                part += mass;
            }
            let range_done = if upward { i >= range.1 } else { i <= range.0 };
            if mass == 0.0
                || (mass <= total * NEGLIGIBLE && (range_done || mass <= part * NEGLIGIBLE))
            {
                break;
            }
            steps += 1;
            if steps > MAX_UNIMODAL_STEPS {
                return Err(ErrKind::Num);
            }
        }
    }
    Ok(part / total)
}

/// 在整数 `[0, hi]` 上找第一个使单调条件成立的值；都不成立时返回 `hi`。
fn first_period(hi: f64, holds: impl Fn(f64) -> bool) -> f64 {
    if holds(0.0) {
        return 0.0;
    }
    let (mut lo, mut hi) = (0.0f64, hi);
    while hi - lo > 1.0 {
        let mid = ((lo + hi) / 2.0).floor();
        if mid <= lo || mid >= hi {
            break;
        }
        if holds(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi
}

/// 期数极多时的 VDB：余额递减段是等比数列，转直线后是常数，直接取两端累计折旧之差。
/// 要求 `0 < rate < 1`、`cost > salvage`。
fn vdb_closed_form(
    cost: f64,
    salvage: f64,
    life: f64,
    (start, end): (f64, f64),
    rate: f64,
    no_switch: bool,
) -> f64 {
    let decay = (-rate).ln_1p();
    let book = |p: f64| cost * (p * decay).exp();
    let last = (life.ceil() - 1.0).max(0.0);
    // 余额触及残值的那一期；转直线只可能发生在它之前（含当期）。
    let exhausted = first_period(last, |p| book(p) * (1.0 - rate) <= salvage);
    let switches = |p: f64| book(p) - salvage > book(p) * rate * (life - p);
    let switch = if no_switch { exhausted } else { first_period(exhausted, switches) };
    let switched = !no_switch && switches(switch);
    let declining = |t: f64| {
        let p = t.floor();
        let left = book(p).max(salvage);
        cost - left + (left * rate).min(left - salvage) * (t - p)
    };
    let accumulated = |t: f64| {
        if switched && t > switch {
            let left = book(switch).max(salvage);
            cost - left + (left - salvage) * ((t - switch) / (life - switch))
        } else {
            declining(t)
        }
    };
    accumulated(end) - accumulated(start)
}

fn binom_pmf_safe(k: f64, n: f64, p: f64) -> f64 {
    if p == 0.0 {
        return if k == 0.0 { 1.0 } else { 0.0 };
    }
    if p == 1.0 {
        return if k == n { 1.0 } else { 0.0 };
    }
    dist::binomial_mass(k, n, p)
}

/// Evaluate the short binomial tails directly. Working in log-odds form keeps
/// the endpoint mass representable for the small integer-trial recurrence.
fn binom_cdf(k: f64, n: f64, p: f64) -> f64 {
    if k >= n || p == 0.0 { return 1.0; }
    if p == 1.0 { return 0.0; }
    if k == 0.0 { return (n * (-p).ln_1p()).exp(); }
    // In the interior both beta shapes admit the Stirling expansion used by
    // binomial_beta_cdf. Summing rounded log masses here can put a symmetric
    // CDF below one half and moves its discrete inverse by a whole trial.
    if n > 256.0 || (k + 1.0 >= 8.0 && n - k >= 8.0) {
        return dist::binomial_beta_cdf(k, n, p);
    }
    let upper = k + 0.5 > n * p;
    let (last, log_p, log_q) = if upper {
        ((n - k - 1.0) as usize, (-p).ln_1p(), p.ln())
    } else {
        (k as usize, p.ln(), (-p).ln_1p())
    };
    let base = n * log_q;
    let log_odds = log_p - log_q;
    let mut log_choose = 0.0;
    let mut tail = base.exp();
    for j in 1..=last {
        let j = j as f64;
        log_choose += (n - j + 1.0).ln() - j.ln();
        tail += (log_choose + base + j * log_odds).exp();
    }
    if upper { 1.0 - tail } else { tail }.clamp(0.0, 1.0)
}

fn parse_en_month(tok: &str) -> Option<u32> {
    match tok.to_ascii_lowercase().as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

fn expand_two_digit_year(tok: &str, raw: i32) -> i32 {
    if tok.len() <= 2 {
        if raw < 30 { 2000 + raw } else { 1900 + raw }
    } else {
        raw
    }
}

fn validated_date_serial(sys: DateSystem, y: i32, m: u32, d: u32) -> Option<f64> {
    let min_year = if sys.is_1904() { 1904 } else { 1900 };
    if y < min_year || y > 9999 {
        return None;
    }
    let serial = date_to_serial_in(sys, y, m, d)?;
    if (!sys.is_1904() && serial < 1.0) || serial < 0.0 {
        return None;
    }
    Some(serial)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DateOrder {
    MonthDayYear,
    DayMonthYear,
    YearMonthDay,
}

fn local_date_order() -> DateOrder {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::{GetLocaleInfoEx, LOCALE_IDATE};
        let mut buf = [0u16; 2];
        // A null locale name selects the user's current Windows regional settings.
        if unsafe { GetLocaleInfoEx(std::ptr::null(), LOCALE_IDATE, buf.as_mut_ptr(), 2) } == 2 {
            match char::from_u32(u32::from(buf[0])) {
                Some('1') => return DateOrder::DayMonthYear,
                Some('2') => return DateOrder::YearMonthDay,
                _ => {}
            }
        }
    }
    DateOrder::MonthDayYear
}

fn local_year(sys: DateSystem) -> Option<i32> {
    let serial = super::functions::now_snapshot_in(sys)
        .unwrap_or_else(|| super::functions::now_serial_uncached_in(sys));
    serial_to_date_in(sys, serial).map(|(y, _, _)| y)
}

fn numeric_date(parts: &[&str], sys: DateSystem, order: DateOrder) -> Option<f64> {
    if parts.iter().any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let [first, second, tail @ ..] = parts else { return None };
    let a = first.parse::<u32>().ok()?;
    let b = second.parse::<u32>().ok()?;
    match tail {
        [] => {
            if a == 0 || b == 0 {
                return None;
            }
            let (m, d) = if order == DateOrder::DayMonthYear { (b, a) } else { (a, b) };
            if let Some(date) = validated_date_serial(sys, local_year(sys)?, m, d) {
                return Some(date);
            }
            // If not a month/day pair, Excel tries month/year, e.g. 02/2024.
            validated_date_serial(sys, expand_two_digit_year(second, i32::try_from(b).ok()?), a, 1)
        }
        [last] => {
            let c = last.parse::<u32>().ok()?;
            if first.len() == 4 || (order == DateOrder::YearMonthDay && last.len() <= 2) {
                return validated_date_serial(sys, expand_two_digit_year(first, i32::try_from(a).ok()?), b, c);
            }
            let (m, d) = if order == DateOrder::DayMonthYear { (b, a) } else { (a, b) };
            validated_date_serial(sys, expand_two_digit_year(last, i32::try_from(c).ok()?), m, d)
        }
        _ => None,
    }
}

fn parse_date_only(s: &str, sys: DateSystem) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Some((prefix, day)) = t.split_once('月') {
        let (year, month) = match prefix.split_once('年') {
            Some((year, month)) => (year.trim().parse::<i32>().ok()?, month),
            None if day.ends_with('日') => (local_year(sys)?, prefix),
            None => return None,
        };
        let m = month.trim().parse::<u32>().ok()?;
        let d = if day.is_empty() { 1 } else {
            day.strip_suffix('日').unwrap_or(day).trim().parse::<u32>().ok()?
        };
        return validated_date_serial(sys, year, m, d);
    }

    // 英文月份格式：15-Jan-2024 / Jan 15, 2024 / January 15 2024 / 2024-Jan-15
    if t.bytes().any(|b| b.is_ascii_alphabetic()) {
        let tokens: Vec<&str> = t
            .split(|c: char| c == '-' || c == '/' || c == ',' || c.is_ascii_whitespace())
            .filter(|p| !p.is_empty())
            .collect();
        if let [first, second] = tokens.as_slice() {
            let (month, n, month_first) = if let Some(m) = parse_en_month(first) {
                (m, *second, true)
            } else {
                (parse_en_month(second)?, *first, false)
            };
            if !n.bytes().all(|b| b.is_ascii_digit()) { return None; }
            let val = n.parse::<u32>().ok()?;
            if let Some(date) = validated_date_serial(sys, local_year(sys)?, month, val) {
                return Some(date);
            }
            return if month_first {
                validated_date_serial(sys, expand_two_digit_year(n, i32::try_from(val).ok()?), month, 1)
            } else { None };
        }
        if tokens.len() != 3 {
            return None;
        }
        let m0 = parse_en_month(tokens[0]);
        let m1 = parse_en_month(tokens[1]);
        let m2 = parse_en_month(tokens[2]);
        let (y, m, d) = match (m0, m1, m2) {
            (Some(m), None, None) => {
                // Mon DD, YYYY
                if !tokens[1].bytes().all(|b| b.is_ascii_digit())
                    || !tokens[2].bytes().all(|b| b.is_ascii_digit())
                {
                    return None;
                }
                let d = tokens[1].parse::<u32>().ok()?;
                let y = expand_two_digit_year(tokens[2], tokens[2].parse::<i32>().ok()?);
                (y, m, d)
            }
            (None, Some(m), None) => {
                if !tokens[0].bytes().all(|b| b.is_ascii_digit())
                    || !tokens[2].bytes().all(|b| b.is_ascii_digit())
                {
                    return None;
                }
                let a = tokens[0].parse::<i32>().ok()?;
                let c = tokens[2].parse::<i32>().ok()?;
                if tokens[0].len() == 4 || a > 31 {
                    // YYYY-Mon-DD
                    (a, m, u32::try_from(c).ok()?)
                } else {
                    // DD-Mon-YYYY
                    let y = expand_two_digit_year(tokens[2], c);
                    (y, m, u32::try_from(a).ok()?)
                }
            }
            _ => return None,
        };
        return validated_date_serial(sys, y, m, d);
    }

    // 纯数字分隔日期：YYYY-MM-DD / YYYY/MM/DD / M/D/YYYY / M-D-YYYY
    let sep = if t.contains('-') && !t.contains('/') {
        '-'
    } else if t.contains('/') && !t.contains('-') {
        '/'
    } else {
        return None;
    };
    let parts: Vec<&str> = t.split(sep).collect();
    numeric_date(&parts, sys, local_date_order())
}

fn parse_time_only(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let upper = t.to_ascii_uppercase();
    let (body, am, pm) = if let Some(b) = upper.strip_suffix("AM") {
        (b.trim_end(), true, false)
    } else if let Some(b) = upper.strip_suffix("PM") {
        (b.trim_end(), false, true)
    } else {
        (upper.as_str(), false, false)
    };
    if body.is_empty() || body.contains(|c: char| c.is_ascii_whitespace()) {
        return None;
    }
    let parts: Vec<&str> = body.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    if parts[0].is_empty()
        || !parts[0].bytes().all(|b| b.is_ascii_digit())
        || parts[1].is_empty()
        || !parts[1].bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut h = parts[0].parse::<u64>().ok()?;
    let m = parts[1].parse::<u64>().ok()?;
    if m >= 60 {
        return None;
    }
    if (am || pm) && h > 12 {
        return None;
    }
    let sec = if parts.len() == 3 {
        let sp = parts[2];
        if sp.is_empty()
            || !sp.bytes().next().is_some_and(|b| b.is_ascii_digit())
            || !sp.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        {
            return None;
        }
        let sv = sp.parse::<f64>().ok()?;
        if !sv.is_finite() || !(0.0..60.0).contains(&sv) {
            return None;
        }
        sv
    } else {
        0.0
    };
    if pm && h < 12 {
        h += 12;
    }
    if am && h == 12 {
        h = 0;
    }
    Some((h as f64 * 3600.0 + m as f64 * 60.0 + sec) / 86400.0)
}

fn parse_excel_datetime_parts(s: &str, date1904: bool) -> Option<(Option<f64>, Option<f64>)> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let sys = if date1904 { DateSystem::D1904 } else { DateSystem::D1900 };
    if let Some(d) = parse_date_only(t, sys) {
        return Some((Some(d), None));
    }
    if let Some(tm) = parse_time_only(t) {
        return Some((None, Some(tm)));
    }
    // 日期 + 时间组合：如 "2024-01-15 14:30:00"、"2024-01-15T14:30:00"、"Jan 15, 2024 2:30 PM"
    let colon_idx = t.find(':')?;
    let bytes = t.as_bytes();
    let mut h_start = colon_idx;
    while h_start > 0 && bytes[h_start - 1].is_ascii_digit() {
        h_start -= 1;
    }
    if h_start == 0 || h_start == colon_idx {
        return None;
    }
    let sep = bytes[h_start - 1];
    if sep != b' ' && sep != b'\t' && sep != b'T' && sep != b't' {
        return None;
    }
    let date_part = t[..h_start - 1].trim();
    let time_part = t[h_start..].trim();
    if date_part.is_empty() {
        return None;
    }
    let d = parse_date_only(date_part, sys)?;
    let tm = parse_time_only(time_part)?;
    Some((Some(d), Some(tm)))
}

/// 解析 Excel 日期/时间文本为序列号（供 `DATEVALUE`/`TIMEVALUE` 及 Wave 2 `functions.rs`/`value.rs` 复用）。
pub(crate) fn parse_excel_datetime_str(s: &str, date1904: bool) -> Option<f64> {
    match parse_excel_datetime_parts(s, date1904)? {
        (Some(d), Some(tm)) => Some(d + tm),
        (Some(d), None) => Some(d),
        (None, Some(tm)) => Some(tm),
        (None, None) => None,
    }
}

fn date_val(sys: DateSystem, v: &FValue) -> Result<f64, ErrKind> {
    match v {
        FValue::Text(s) => v
            .to_number()
            .or_else(|_| parse_excel_datetime_str(s, sys.is_1904()).ok_or(ErrKind::Value)),
        _ => v.to_number(),
    }
}

fn date_num(sys: DateSystem, args: &[Arg], i: usize) -> Result<f64, ErrKind> {
    date_val(sys, &arg(args, i))
}

fn atp_num(args: &[Arg], i: usize) -> Result<f64, ErrKind> {
    engineering_number(&arg(args, i))
}

fn atp_int_arg(args: &[Arg], i: usize) -> Result<i64, ErrKind> {
    Ok(atp_num(args, i)?.trunc() as i64)
}

fn atp_date_val(sys: DateSystem, v: &FValue) -> Result<f64, ErrKind> {
    match v {
        FValue::Bool(_) => Err(ErrKind::Value),
        _ => date_val(sys, v),
    }
}

fn atp_date_num(sys: DateSystem, args: &[Arg], i: usize) -> Result<f64, ErrKind> {
    atp_date_val(sys, &arg(args, i))
}

/// Keep the original positions until each amount has a matching date. Only
/// entirely blank pairs may be skipped. The second component is years from day 0.
fn dated_cash_flows(sys: DateSystem, amounts: &Arg, dates: &Arg) -> Result<Vec<(f64, f64)>, ErrKind> {
    let scalar_amount = matches!(amounts, Arg::Val(FValue::Text(_) | FValue::Bool(_)));
    let (amounts, dates) = (amounts.slice(), dates.slice());
    if amounts.len() != dates.len() {
        return Err(ErrKind::Num);
    }
    let mut out = Vec::new();
    let mut first_day = None;
    for (amount, date) in amounts.iter().zip(dates) {
        let cash = match (amount, date) {
            (FValue::Error(e), _) | (_, FValue::Error(e)) => return Err(*e),
            (FValue::Empty, FValue::Empty) => continue,
            (FValue::Number(n), _) => *n,
            _ if scalar_amount => amount.to_number()?,
            _ => return Err(ErrKind::Num),
        };
        let day = match date {
            FValue::Number(n) => *n,
            FValue::Text(s) => date
                .to_number()
                .or_else(|_| parse_excel_datetime_str(s, sys.is_1904()).ok_or(ErrKind::Value))?,
            _ => return Err(ErrKind::Num),
        }.floor();
        let start = *first_day.get_or_insert(day);
        if day < start {
            return Err(ErrKind::Num);
        }
        out.push((cash, (day - start) / 365.0));
    }
    if out.is_empty() {
        return Err(ErrKind::Num);
    }
    Ok(out)
}

fn days360_count(sys: DateSystem, start: f64, end: f64, european: bool) -> Result<i64, ErrKind> {
    let (y1, m1, d1) = serial_to_date_in(sys, start).ok_or(ErrKind::Num)?;
    let (y2, m2, d2) = serial_to_date_in(sys, end).ok_or(ErrKind::Num)?;
    let mut dd1 = d1 as i64;
    let mut dd2 = d2 as i64;
    if european {
        dd1 = dd1.min(30);
        dd2 = dd2.min(30);
    } else {
        let feb_end = |y: i32| if !sys.is_1904() && y == 1900 { 29 } else { days_in_month(y, 2) };
        let last_feb = |y: i32, m: u32, d: u32| m == 2 && d == feb_end(y);
        if last_feb(y1, m1, d1) {
            dd1 = 30;
            if last_feb(y2, m2, d2) {
                dd2 = 30;
            }
        } else if dd1 == 31 {
            dd1 = 30;
        }
        if dd2 == 31 && dd1 >= 30 {
            dd2 = 30;
        }
    }
    Ok((y2 as i64 - y1 as i64) * 360 + (m2 as i64 - m1 as i64) * 30 + (dd2 - dd1))
}

const MAX_BIT_OPERAND: u64 = (1 << 48) - 1;

fn bit_operand(n: f64) -> Result<u64, ErrKind> {
    if (0.0..=MAX_BIT_OPERAND as f64).contains(&n) && n.fract() == 0.0 {
        Ok(n as u64)
    } else {
        Err(ErrKind::Num)
    }
}

/// Text form of `v`, or `#VALUE!` when it would pass the 32,767-unit cell limit
/// (strict mode doubles quotes, so chained `VALUETOTEXT(..,1)` grows geometrically).
fn format_value_to_text_checked(v: &FValue, strict: bool) -> Result<String, ErrKind> {
    if let FValue::Array(a) = v {
        return format_value_to_text_checked(&a.get(0, 0), strict);
    }
    if let FValue::Text(s) = v {
        let quotes = if strict { s.bytes().filter(|&b| b == b'"').count() + 2 } else { 0 };
        let bytes = s.len().checked_add(quotes).ok_or(ErrKind::Value)?;
        if !crate::cell_text::within_cell_text_limit(bytes, || s.utf16_len() + quotes) {
            return Err(ErrKind::Value);
        }
    }
    Ok(format_value_to_text(v, strict))
}

fn format_value_to_text(v: &FValue, strict: bool) -> String {
    match v {
        FValue::Array(a) => format_value_to_text(&a.get(0, 0), strict),
        FValue::Empty => String::new(),
        FValue::Number(n) => crate::model::format_number(*n),
        FValue::Bool(b) => if *b { "TRUE".into() } else { "FALSE".into() },
        FValue::Error(e) => e.text().to_string(),
        FValue::Lambda(_) => "#CALC!".into(),
        FValue::Text(s) => {
            if strict {
                format!("\"{}\"", s.replace('"', "\"\""))
            } else {
                s.to_string()
            }
        }
    }
}


fn thai_group_under_million(n: u64) -> String {
    const DIGITS: [&str; 10] = [
        "", "หนึ่ง", "สอง", "สาม", "สี่", "ห้า", "หก", "เจ็ด", "แปด", "เก้า",
    ];
    const UNITS: [&str; 6] = ["", "สิบ", "ร้อย", "พัน", "หมื่น", "แสน"];
    let mut out = String::new();
    let mut div = 100_000u64;
    let mut has_higher = false;
    for pos in (0..6).rev() {
        let d = ((n / div) % 10) as usize;
        div /= 10;
        if d == 0 {
            continue;
        }
        if pos == 1 && d == 1 {
            out.push_str(UNITS[pos]);
        } else if pos == 1 && d == 2 {
            out.push_str("ยี่");
            out.push_str(UNITS[pos]);
        } else if pos == 0 && d == 1 && has_higher {
            out.push_str("เอ็ด");
        } else {
            out.push_str(DIGITS[d]);
            out.push_str(UNITS[pos]);
        }
        has_higher = true;
    }
    out
}

fn thai_integer(n: u128) -> String {
    if n == 0 {
        return "ศูนย์".into();
    }
    let mut groups = Vec::new();
    let mut v = n;
    while v > 0 {
        groups.push((v % 1_000_000) as u64);
        v /= 1_000_000;
    }
    let mut out = String::new();
    for (idx, &g) in groups.iter().enumerate().rev() {
        if g > 0 {
            out.push_str(&thai_group_under_million(g));
        }
        if idx > 0 && !out.is_empty() {
            out.push_str("ล้าน");
        }
    }
    out
}

pub(super) fn bahttext(args: &[Arg]) -> Result<FValue, ErrKind> {
    let n = num(args, 0)?;
    if !n.is_finite() || n.abs() >= 1e15 {
        return Err(ErrKind::Value);
    }
    let satang = super::functions::round_sig15(n.abs() * 100.0).round() as u128;
    if satang == 0 {
        return Ok(FValue::Text(crate::model::CellText::from_interned("ศูนย์บาทถ้วน")));
    }
    let baht = satang / 100;
    let frac = satang % 100;
    let mut out = String::new();
    if n < 0.0 {
        out.push_str("ลบ");
    }
    if baht > 0 {
        out.push_str(&thai_integer(baht));
        out.push_str("บาท");
        if frac == 0 {
            out.push_str("ถ้วน");
        } else {
            out.push_str(&thai_integer(frac));
            out.push_str("สตางค์");
        }
    } else {
        out.push_str(&thai_integer(frac));
        out.push_str("สตางค์");
    }
    Ok(FValue::Text(crate::model::CellText::from_interned_owned(out)))
}

pub fn call_extra(name: &str, args: &[Arg]) -> Option<FValue> {
    call_extra_in(current_date_system(), name, args)
}

pub(crate) fn call_extra_in(sys: DateSystem, name: &str, args: &[Arg]) -> Option<FValue> {
    let v = match name {
        // ============================ 统计分布
        "NORM.DIST" | "NORMDIST" => r(|| {
            let x = num(args, 0)?;
            let mean = num(args, 1)?;
            let sd = num(args, 2)?;
            if sd <= 0.0 {
                return Err(ErrKind::Num);
            }
            let z = (x - mean) / sd;
            Ok(FValue::number(if cum(args, 3)? {
                dist::norm_cdf(z)
            } else {
                dist::norm_pdf(z) / sd
            }))
        }),
        "NORM.S.DIST" | "NORMSDIST" => r(|| {
            let z = num(args, 0)?;
            Ok(FValue::number(if cum(args, 1)? {
                dist::norm_cdf(z)
            } else {
                dist::norm_pdf(z)
            }))
        }),
        "NORM.INV" | "NORMINV" => r(|| {
            let p = check_p_open(num(args, 0)?)?;
            let mean = num(args, 1)?;
            let sd = num(args, 2)?;
            if sd <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(mean + sd * dist::norm_inv(p)))
        }),
        "NORM.S.INV" | "NORMSINV" => r(|| {
            let p = check_p_open(num(args, 0)?)?;
            Ok(FValue::number(dist::norm_inv(p)))
        }),
        "LOGNORM.DIST" | "LOGNORMDIST" => r(|| {
            let x = num(args, 0)?;
            let mean = num(args, 1)?;
            let sd = num(args, 2)?;
            if x <= 0.0 || sd <= 0.0 {
                return Err(ErrKind::Num);
            }
            let z = (x.ln() - mean) / sd;
            Ok(FValue::number(if cum(args, 3)? {
                dist::norm_cdf(z)
            } else {
                dist::norm_pdf(z) / (x * sd)
            }))
        }),
        "LOGNORM.INV" | "LOGINV" => r(|| {
            let p = check_p_open(num(args, 0)?)?;
            let mean = num(args, 1)?;
            let sd = num(args, 2)?;
            if sd <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((mean + sd * dist::norm_inv(p)).exp()))
        }),
        "EXPON.DIST" | "EXPONDIST" => r(|| {
            let x = num(args, 0)?;
            let lambda = num(args, 1)?;
            if x < 0.0 || lambda <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(if cum(args, 2)? {
                1.0 - (-lambda * x).exp()
            } else {
                lambda * (-lambda * x).exp()
            }))
        }),
        "POISSON.DIST" | "POISSON" => r(|| {
            let x = num(args, 0)?.floor();
            let mean = num(args, 1)?;
            if x < 0.0 || mean < 0.0 {
                return Err(ErrKind::Num);
            }
            let cumulative = cum(args, 2)?;
            if mean == 0.0 {
                return Ok(FValue::number(if cumulative || x == 0.0 { 1.0 } else { 0.0 }));
            }
            Ok(FValue::number(if cumulative {
                dist::gamma_q(x + 1.0, mean)
            } else {
                (-mean + x * mean.ln() - dist::gamma_ln(x + 1.0)).exp()
            }))
        }),
        "BINOM.DIST" | "BINOMDIST" => r(|| {
            let k = num(args, 0)?.floor();
            let n = num(args, 1)?.floor();
            let p = check_p(num(args, 2)?)?;
            if k < 0.0 || n < 0.0 || k > n {
                return Err(ErrKind::Num);
            }
            let cumulative = cum(args, 3)?;
            if cumulative {
                Ok(FValue::number(binom_cdf(k, n, p)))
            } else if p == 1.0 && k == 0.0 && n > 0.0 {
                // Excel's single-outcome mass at this endpoint returns #NUM!.
                // BINOM.DIST.RANGE and the cumulative distribution both return zero.
                Err(ErrKind::Num)
            } else {
                Ok(FValue::number(binom_pmf_safe(k, n, p)))
            }
        }),
        "BINOM.INV" | "CRITBINOM" => r(|| {
            let n = num(args, 0)?.floor();
            let p = check_p_open(num(args, 1)?)?;
            let alpha = check_p_open(num(args, 2)?)?;
            if n < 0.0 {
                return Err(ErrKind::Num);
            }
            // Excel treats the zero-success endpoint strictly. Interior
            // quantiles use the inclusive comparison against their CDF.
            if n == 0.0 || binomial_inverse::reaches(0.0, n, p, alpha) {
                return Ok(FValue::number(0.0));
            }
            let (mut lo, mut hi) = (1.0, n);
            while lo < hi {
                let mid = (lo + (hi - lo) / 2.0).floor();
                if mid >= hi { break; }
                if binomial_inverse::reaches(mid, n, p, alpha) {
                    hi = mid;
                } else {
                    let next = mid + 1.0;
                    if next == mid { return Err(ErrKind::Num); }
                    lo = next;
                }
            }
            Ok(FValue::number(hi))
        }),
        "NEGBINOM.DIST" | "NEGBINOMDIST" => r(|| {
            let f = num(args, 0)?.floor();
            let s = num(args, 1)?.floor();
            let p = check_p_open(num(args, 2)?)?;
            if f < 0.0 || s < 1.0 {
                return Err(ErrKind::Num);
            }
            let ln_c = dist::gamma_ln(f + s) - dist::gamma_ln(f + 1.0) - dist::gamma_ln(s);
            let pmf = (ln_c + s * p.ln() + f * (1.0 - p).ln()).exp();
            Ok(FValue::number(if name == "NEGBINOM.DIST" && cum(args, 3)? {
                dist::ibeta(s, f + 1.0, p)
            } else {
                pmf
            }))
        }),
        "HYPGEOM.DIST" | "HYPGEOMDIST" => r(|| {
            let x = num(args, 0)?.floor();
            let n = num(args, 1)?.floor();
            let k = num(args, 2)?.floor();
            let big = num(args, 3)?.floor();
            let cumulative = if name == "HYPGEOMDIST" {
                false
            } else {
                cum(args, 4)?
            };
            if x < 0.0 || n < 0.0 || k < 0.0 || big <= 0.0 || n > big || k > big {
                return Err(ErrKind::Num);
            }
            let lo = (n + k - big).max(0.0);
            let hi = n.min(k);
            let ln_c = |a: f64, b: f64| {
                dist::gamma_ln(a + 1.0) - dist::gamma_ln(b + 1.0) - dist::gamma_ln(a - b + 1.0)
            };
            if !cumulative {
                if x < lo || x > hi {
                    return Ok(FValue::number(0.0));
                }
                let pmf = (ln_c(k, x) + ln_c(big - k, n - x) - ln_c(big, n)).exp();
                return Ok(FValue::number(pmf));
            }
            if x < lo {
                return Ok(FValue::number(0.0));
            }
            if x >= hi {
                return Ok(FValue::number(1.0));
            }
            if x > MAX_EXACT_INT {
                return Err(ErrKind::Num);
            }
            let pmf = |i: f64| (ln_c(k, i) + ln_c(big - k, n - i) - ln_c(big, n)).exp();
            if x - lo > MAX_DIRECT_TERMS {
                let rest = big - k - n;
                let mass = unimodal_range_mass(
                    (lo, hi),
                    (lo, x),
                    (n + 1.0) * ((k + 1.0) / (big + 2.0)),
                    |i| (k - i) / (i + 1.0) * ((n - i) / (rest + i + 1.0)),
                    |i| i / (k - i + 1.0) * ((rest + i) / (n - i + 1.0)),
                )?;
                return Ok(FValue::number(mass));
            }
            let mut s = 0.0;
            let mut i = x;
            while i >= lo {
                s += pmf(i);
                i -= 1.0;
            }
            Ok(FValue::number(s.min(1.0)))
        }),
        "GAMMA.DIST" | "GAMMADIST" => r(|| {
            let x = num(args, 0)?;
            let a = num(args, 1)?;
            let b = num(args, 2)?;
            if x < 0.0 || a <= 0.0 || b <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(if cum(args, 3)? {
                dist::gamma_p(a, x / b)
            } else {
                dist::gamma_pdf(x / b, a) / b
            }))
        }),
        "GAMMA.INV" | "GAMMAINV" => r(|| {
            let p = num(args, 0)?;
            let a = num(args, 1)?;
            let b = num(args, 2)?;
            if !(0.0..1.0).contains(&p) || a <= 0.0 || b <= 0.0 {
                return Err(ErrKind::Num);
            }
            if p == 0.0 {
                return Ok(FValue::number(0.0));
            }
            let hi = (a + 10.0 * a.sqrt() + 10.0).max(10.0);
            let x = if p > 0.5 {
                dist::invert_monotone(|t| dist::gamma_q(a, t), 1.0 - p, 0.0, hi, Some(0.0), None, false)
            } else {
                dist::invert_monotone(|t| dist::gamma_p(a, t), p, 0.0, hi, Some(0.0), None, true)
            };
            Ok(FValue::number(x * b))
        }),
        "GAMMALN" | "GAMMALN.PRECISE" => r(|| {
            let x = num(args, 0)?;
            if x <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(dist::gamma_ln(x)))
        }),
        "BETA.DIST" => r(|| {
            let x = num(args, 0)?;
            let a = num(args, 1)?;
            let b = num(args, 2)?;
            let cumulative = cum(args, 3)?;
            let lo = opt_num(args, 4, 0.0)?;
            let hi = opt_num(args, 5, 1.0)?;
            if a <= 0.0 || b <= 0.0 || lo >= hi || x < lo || x > hi {
                return Err(ErrKind::Num);
            }
            let z = (x - lo) / (hi - lo);
            Ok(FValue::number(if cumulative {
                dist::ibeta(a, b, z)
            } else {
                dist::beta_pdf(z, a, b) / (hi - lo)
            }))
        }),
        "BETADIST" => r(|| {
            let x = num(args, 0)?;
            let a = num(args, 1)?;
            let b = num(args, 2)?;
            let lo = opt_num(args, 3, 0.0)?;
            let hi = opt_num(args, 4, 1.0)?;
            if a <= 0.0 || b <= 0.0 || lo >= hi || x < lo || x > hi {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(dist::ibeta(a, b, (x - lo) / (hi - lo))))
        }),
        "BETA.INV" | "BETAINV" => r(|| {
            let p = check_p_open(num(args, 0)?)?;
            let a = num(args, 1)?;
            let b = num(args, 2)?;
            let lo = opt_num(args, 3, 0.0)?;
            let hi = opt_num(args, 4, 1.0)?;
            if a <= 0.0 || b <= 0.0 || lo >= hi {
                return Err(ErrKind::Num);
            }
            let z = dist::invert_monotone(|t| dist::ibeta(a, b, t), p, 0.0, 1.0, Some(0.0), Some(1.0), true);
            Ok(FValue::number(lo + z * (hi - lo)))
        }),
        "CHISQ.DIST" => r(|| {
            let x = num(args, 0)?;
            let df = num(args, 1)?.trunc();
            if x < 0.0 || df < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(if cum(args, 2)? {
                dist::chisq_cdf(x, df)
            } else {
                dist::chisq_pdf(x, df)
            }))
        }),
        "CHISQ.DIST.RT" | "CHIDIST" => r(|| {
            let x = num(args, 0)?;
            let df = num(args, 1)?.trunc();
            if x < 0.0 || df < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(dist::chisq_sf(x, df)))
        }),
        "CHISQ.INV" => r(|| {
            let p = num(args, 0)?;
            let df = num(args, 1)?.trunc();
            if !(0.0..1.0).contains(&p) || df < 1.0 {
                return Err(ErrKind::Num);
            }
            if p == 0.0 {
                return Ok(FValue::number(0.0));
            }
            let hi = df * 2.0 + 10.0;
            let x = if p > 0.5 {
                dist::invert_monotone(|t| dist::chisq_sf(t, df), 1.0 - p, 0.0, hi, Some(0.0), None, false)
            } else {
                dist::invert_monotone(|t| dist::chisq_cdf(t, df), p, 0.0, hi, Some(0.0), None, true)
            };
            Ok(FValue::number(x))
        }),
        "CHISQ.INV.RT" | "CHIINV" => r(|| {
            let p = num(args, 0)?;
            let df = num(args, 1)?.trunc();
            if p <= 0.0 || p > 1.0 || df < 1.0 {
                return Err(ErrKind::Num);
            }
            if p == 1.0 {
                return Ok(FValue::number(0.0));
            }
            let hi = df * 2.0 + 10.0;
            Ok(FValue::number(dist::invert_monotone(
                |t| dist::chisq_sf(t, df),
                p,
                0.0,
                hi,
                Some(0.0),
                None,
                false,
            )))
        }),
        "T.DIST" => r(|| {
            let t = num(args, 0)?;
            let df = num(args, 1)?.trunc();
            if df < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(if cum(args, 2)? {
                dist::t_cdf(t, df)
            } else {
                dist::t_pdf(t, df)
            }))
        }),
        "T.DIST.RT" => r(|| {
            let t = num(args, 0)?;
            let df = num(args, 1)?.trunc();
            if df < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(dist::t_sf(t, df)))
        }),
        "T.DIST.2T" => r(|| {
            let t = num(args, 0)?;
            let df = num(args, 1)?.trunc();
            if t < 0.0 || df < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(2.0 * dist::t_sf(t, df)))
        }),
        "T.INV" => r(|| {
            let p = check_p_open(num(args, 0)?)?;
            let df = num(args, 1)?.trunc();
            if df < 1.0 {
                return Err(ErrKind::Num);
            }
            if p == 0.5 {
                return Ok(FValue::number(0.0));
            }
            let (tail, sign) = if p > 0.5 { (1.0 - p, 1.0) } else { (p, -1.0) };
            let mag = dist::invert_monotone(|t| dist::t_sf(t, df), tail, 0.0, 10.0, Some(0.0), None, false);
            Ok(FValue::number(sign * mag))
        }),
        "T.INV.2T" | "TINV" => r(|| {
            let p = num(args, 0)?;
            let df = num(args, 1)?.trunc();
            if p <= 0.0 || p > 1.0 || df < 1.0 {
                return Err(ErrKind::Num);
            }
            if p == 1.0 {
                return Ok(FValue::number(0.0));
            }
            Ok(FValue::number(dist::invert_monotone(
                |t| dist::t_sf(t, df),
                p / 2.0,
                0.0,
                10.0,
                Some(0.0),
                None,
                false,
            )))
        }),
        "F.DIST" => r(|| {
            let x = num(args, 0)?;
            let d1 = num(args, 1)?.trunc();
            let d2 = num(args, 2)?.trunc();
            if x < 0.0 || d1 < 1.0 || d2 < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(if cum(args, 3)? {
                dist::f_cdf(x, d1, d2)
            } else {
                dist::f_pdf(x, d1, d2)
            }))
        }),
        "F.DIST.RT" | "FDIST" => r(|| {
            let x = num(args, 0)?;
            let d1 = num(args, 1)?.trunc();
            let d2 = num(args, 2)?.trunc();
            if x < 0.0 || d1 < 1.0 || d2 < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(dist::f_sf(x, d1, d2)))
        }),
        "F.INV" => r(|| {
            let p = num(args, 0)?;
            let d1 = num(args, 1)?.trunc();
            let d2 = num(args, 2)?.trunc();
            if !(0.0..1.0).contains(&p) || d1 < 1.0 || d2 < 1.0 {
                return Err(ErrKind::Num);
            }
            if p == 0.0 {
                return Ok(FValue::number(0.0));
            }
            let x = if p > 0.5 {
                dist::invert_monotone(|t| dist::f_sf(t, d1, d2), 1.0 - p, 0.0, 10.0, Some(0.0), None, false)
            } else {
                dist::invert_monotone(|t| dist::f_cdf(t, d1, d2), p, 0.0, 10.0, Some(0.0), None, true)
            };
            Ok(FValue::number(x))
        }),
        "F.INV.RT" | "FINV" => r(|| {
            let p = num(args, 0)?;
            let d1 = num(args, 1)?.trunc();
            let d2 = num(args, 2)?.trunc();
            if p <= 0.0 || p > 1.0 || d1 < 1.0 || d2 < 1.0 {
                return Err(ErrKind::Num);
            }
            if p == 1.0 {
                return Ok(FValue::number(0.0));
            }
            Ok(FValue::number(dist::invert_monotone(
                |t| dist::f_sf(t, d1, d2),
                p,
                0.0,
                10.0,
                Some(0.0),
                None,
                false,
            )))
        }),
        "WEIBULL.DIST" | "WEIBULL" => r(|| {
            let x = num(args, 0)?;
            let alpha = num(args, 1)?;
            let beta = num(args, 2)?;
            if x < 0.0 || alpha <= 0.0 || beta <= 0.0 {
                return Err(ErrKind::Num);
            }
            let z = (x / beta).powf(alpha);
            Ok(FValue::number(if cum(args, 3)? {
                1.0 - (-z).exp()
            } else {
                alpha / beta * (x / beta).powf(alpha - 1.0) * (-z).exp()
            }))
        }),
        "CONFIDENCE.NORM" | "CONFIDENCE" => r(|| {
            let alpha = check_p_open(num(args, 0)?)?;
            let sd = num(args, 1)?;
            let n = num(args, 2)?.trunc();
            if sd <= 0.0 || n < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(dist::norm_inv(1.0 - alpha / 2.0) * sd / n.sqrt()))
        }),
        "CONFIDENCE.T" => r(|| {
            let alpha = check_p_open(num(args, 0)?)?;
            let sd = num(args, 1)?;
            let n = num(args, 2)?.trunc();
            if sd <= 0.0 || n < 2.0 {
                return Err(ErrKind::Num);
            }
            let t = dist::invert_monotone(
                |t| dist::t_sf(t, n - 1.0),
                alpha / 2.0,
                0.0,
                10.0,
                Some(0.0),
                None,
                false,
            );
            Ok(FValue::number(t * sd / n.sqrt()))
        }),
        "STANDARDIZE" => r(|| {
            let x = num(args, 0)?;
            let mean = num(args, 1)?;
            let sd = num(args, 2)?;
            if sd <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((x - mean) / sd))
        }),
        "FISHER" => r(|| {
            let x = num(args, 0)?;
            if x <= -1.0 || x >= 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(0.5 * ((1.0 + x) / (1.0 - x)).ln()))
        }),
        "FISHERINV" => r(|| Ok(FValue::number(num(args, 0)?.tanh()))),
        "SKEW" | "SKEW.P" => r(|| {
            let v = numbers(args, 0)?;
            let n = v.len() as f64;
            if n < 3.0 && name == "SKEW" || n < 1.0 {
                return Err(ErrKind::Div0);
            }
            let m = v.iter().sum::<f64>() / n;
            let denom = if name == "SKEW" { n - 1.0 } else { n };
            let s = (v.iter().map(|x| (x - m).powi(2)).sum::<f64>() / denom).sqrt();
            if s == 0.0 {
                return Err(ErrKind::Div0);
            }
            let sum3 = v.iter().map(|x| ((x - m) / s).powi(3)).sum::<f64>();
            Ok(FValue::number(if name == "SKEW" {
                n / ((n - 1.0) * (n - 2.0)) * sum3
            } else {
                sum3 / n
            }))
        }),
        "KURT" => r(|| {
            let v = numbers(args, 0)?;
            let n = v.len() as f64;
            if n < 4.0 {
                return Err(ErrKind::Div0);
            }
            let m = v.iter().sum::<f64>() / n;
            let s = (v.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
            if s == 0.0 {
                return Err(ErrKind::Div0);
            }
            let sum4 = v.iter().map(|x| ((x - m) / s).powi(4)).sum::<f64>();
            Ok(FValue::number(
                n * (n + 1.0) / ((n - 1.0) * (n - 2.0) * (n - 3.0)) * sum4
                    - 3.0 * (n - 1.0).powi(2) / ((n - 2.0) * (n - 3.0)),
            ))
        }),
        "MINIFS" | "MAXIFS" => r(|| {
            let (target, ranges, crit_args) = ifs_ranges_and_criteria(args)?;
            lift_broadcast_args(&crit_args, |cvals| {
                for cv in cvals {
                    super::functions::check_legacy_key(cv)?;
                }
                let crits: Vec<super::functions::Crit> = cvals
                    .iter()
                    .map(|cv| super::functions::Crit::from_fvalue(cv))
                    .collect();
                let mut best: Option<f64> = None;
                for (i, v) in target.iter().enumerate() {
                    if !ranges
                        .iter()
                        .zip(&crits)
                        .all(|(rg, c)| rg.get(i).is_some_and(|x| c.matches(x)))
                    {
                        continue;
                    }
                    match v {
                        FValue::Error(e) => return Err(*e),
                        FValue::Number(n) => {
                            best = Some(match best {
                                None => *n,
                                Some(b) => {
                                    if name == "MINIFS" {
                                        b.min(*n)
                                    } else {
                                        b.max(*n)
                                    }
                                }
                            });
                        }
                        _ => {}
                    }
                }
                Ok(FValue::number(best.unwrap_or(0.0)))
            })
        }),
        "TRIMMEAN" => r(|| {
            let mut v = first_numbers(args)?;
            let p = num(args, 1)?;
            if !(0.0..1.0).contains(&p) || v.is_empty() {
                return Err(ErrKind::Num);
            }
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let drop_n = ((v.len() as f64 * p) / 2.0).floor() as usize;
            let slice = &v[drop_n..v.len() - drop_n];
            Ok(FValue::number(slice.iter().sum::<f64>() / slice.len() as f64))
        }),
        "Z.TEST" | "ZTEST" => r(|| {
            let v = first_numbers(args)?;
            let x = num(args, 1)?;
            let n = v.len() as f64;
            if v.is_empty() {
                return Err(ErrKind::Na);
            }
            let mean = v.iter().sum::<f64>() / n;
            let s = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => {
                    let sig = a.first().to_number()?;
                    if sig <= 0.0 {
                        return Err(ErrKind::Num);
                    }
                    sig
                }
                _ => super::functions::std_dev(&v, true)?,
            };
            if s == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number(dist::norm_cdf(-((mean - x) / (s / n.sqrt())))))
        }),

        // ============================ 工程
        "BIN2DEC" | "BIN2HEX" | "BIN2OCT" | "OCT2DEC" | "OCT2HEX" | "OCT2BIN" | "HEX2DEC"
        | "HEX2BIN" | "HEX2OCT" | "DEC2BIN" | "DEC2HEX" | "DEC2OCT" => {
            r(|| base_convert(name, args))
        }
        "BITAND" | "BITOR" | "BITXOR" => r(|| {
            let a = num(args, 0)?;
            let b = num(args, 1)?;
            let (a, b) = (bit_operand(a)?, bit_operand(b)?);
            let value = match name {
                "BITAND" => a & b,
                "BITOR" => a | b,
                _ => a ^ b,
            };
            Ok(FValue::Number(value as f64))
        }),
        "BITLSHIFT" | "BITRSHIFT" => r(|| {
            let a = num(args, 0)?;
            let shift = int_arg(args, 1)?;
            let a = bit_operand(a)?;
            // Both native engines short-circuit zero after coercing the shift.
            if a == 0 {
                return Ok(FValue::Number(0.0));
            }
            let count = shift.unsigned_abs();
            if count > 53 {
                return Err(ErrKind::Num);
            }
            let left = (name == "BITLSHIFT") == (shift >= 0);
            let value = if left {
                if a > MAX_BIT_OPERAND >> count {
                    return Err(ErrKind::Num);
                }
                a << count
            } else {
                a >> count
            };
            Ok(FValue::Number(value as f64))
        }),
        "DELTA" => r(|| {
            let a = num(args, 0)?;
            let b = opt_num(args, 1, 0.0)?;
            Ok(FValue::number(if a == b { 1.0 } else { 0.0 }))
        }),
        "GESTEP" => r(|| {
            let a = num(args, 0)?;
            let step = opt_num(args, 1, 0.0)?;
            Ok(FValue::number(if a >= step { 1.0 } else { 0.0 }))
        }),
        "ERF" | "ERF.PRECISE" => r(|| {
            let lo = atp_num(args, 0)?;
            Ok(FValue::number(match args.len() {
                0 | 1 => dist::erf(lo),
                _ => {
                    let hi = atp_num(args, 1)?;
                    dist::erf(hi) - dist::erf(lo)
                }
            }))
        }),
        "ERFC" | "ERFC.PRECISE" => r(|| Ok(FValue::number(dist::erfc(atp_num(args, 0)?)))),
        "COMPLEX" | "IMREAL" | "IMAGINARY" | "IMABS" | "IMARGUMENT" | "IMCONJUGATE" | "IMADD"
        | "IMSUB" | "IMMUL" | "IMDIV" | "IMPOWER" | "IMSQRT" | "IMEXP" | "IMLN" | "IMLOG10"
        | "IMLOG2" | "IMSIN" | "IMCOS" | "IMTAN" | "IMSUM" | "IMPRODUCT" => {
            r(|| complex_fn(name, args))
        }
        "BASE" => r(|| {
            let n = num(args, 0)?;
            let radix = int_arg(args, 1)?;
            let min_length = opt_num(args, 2, 0.0)?;
            if !(0.0..(1_u64 << 53) as f64).contains(&n) || !(2..=36).contains(&radix)
                || !(0.0..256.0).contains(&min_length)
            {
                return Err(ErrKind::Num);
            }
            let digits = to_radix(n as u64, radix as u32);
            Ok(FValue::Text(crate::model::CellText::from_interned_owned(format!(
                "{digits:0>width$}",
                width = min_length as usize
            ))))
        }),
        "DECIMAL" => r(|| {
            let s = text(args, 0)?;
            let radix = int_arg(args, 1)?;
            if !(2..=36).contains(&radix) {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(from_radix(&s, radix as u32)? as f64))
        }),

        // ============================ 高级财务
        "IRR" => r(|| {
            let flows = args.first().ok_or(ErrKind::Value)?.numbers().map_err(|_| ErrKind::Value)?;
            let guess = opt_num(args, 1, 0.1)?;
            let has_pos = flows.iter().any(|&v| v > 0.0);
            let has_neg = flows.iter().any(|&v| v < 0.0);
            if !has_pos || !has_neg {
                return Err(ErrKind::Num);
            }
            // Shifting all flows equally leaves IRR unchanged. Align the
            // residual check to the first payment for leading zero periods.
            let first = flows.iter().position(|&value| value != 0.0).ok_or(ErrKind::Num)?;
            let flows = &flows[first..];
            let scale = flows.iter().map(|v| v.abs()).fold(0.0f64, f64::max);
            if scale == 0.0 || !scale.is_finite() {
                return Err(ErrKind::Num);
            }
            let scaled: Vec<f64> = flows.iter().map(|v| v / scale).collect();
            let f = |rate: f64| -> f64 {
                scaled
                    .iter()
                    .enumerate()
                    .map(|(i, v)| v / (1.0 + rate).powi(i as i32))
                    .sum()
            };
            let df = |rate: f64| -> f64 {
                scaled
                    .iter()
                    .enumerate()
                    .skip(1)
                    .map(|(i, v)| -(i as f64) * v / (1.0 + rate).powi(i as i32 + 1))
                    .sum()
            };
            let mut rate = solve_financial_root(f, df, guess)?;
            // Check the residual in the original cash-flow units. At large
            // magnitudes the nearest representable rate can still miss zero.
            for _ in 0..20 {
                let residual: f64 = flows.iter().enumerate()
                    .map(|(i, value)| value / (1.0 + rate).powi(i as i32))
                    .sum();
                if residual.abs() <= 1e-4 {
                    return Ok(FValue::number(rate));
                }
                let next = rate - residual / (scale * df(rate));
                if next == rate || !next.is_finite() || next <= -1.0 {
                    break;
                }
                rate = next;
            }
            Err(ErrKind::Num)
        }),
        "MIRR" => r(|| {
            let flows = args.first().ok_or(ErrKind::Value)?.numbers()?;
            let fin = num(args, 1)?;
            let reinv = num(args, 2)?;
            let n = flows.len() as f64;
            if n < 2.0 || fin == -1.0 || reinv == -1.0 {
                return Err(ErrKind::Div0);
            }
            let mut pv_neg = 0.0;
            let mut fv_pos = 0.0;
            for (i, v) in flows.iter().enumerate() {
                if *v < 0.0 {
                    pv_neg += v / (1.0 + fin).powi(i as i32);
                } else {
                    fv_pos += v * (1.0 + reinv).powf(n - 1.0 - i as f64);
                }
            }
            if pv_neg == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number((-fv_pos / pv_neg).powf(1.0 / (n - 1.0)) - 1.0))
        }),
        "XNPV" => r(|| {
            let rate = atp_num(args, 0)?;
            let flows = dated_cash_flows(
                sys,
                args.get(1).ok_or(ErrKind::Value)?,
                args.get(2).ok_or(ErrKind::Value)?,
            )?;
            if rate <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(flows.iter().map(|&(cash, t)| cash / (1.0 + rate).powf(t)).sum()))
        }),
        "XIRR" => r(|| {
            let mut flows = dated_cash_flows(
                sys,
                args.first().ok_or(ErrKind::Value)?,
                args.get(1).ok_or(ErrKind::Value)?,
            )?;
            let guess = opt_num(args, 2, 0.1)?;
            let has_pos = flows.iter().any(|&(cash, _)| cash > 0.0);
            let has_neg = flows.iter().any(|&(cash, _)| cash < 0.0);
            if !has_pos || !has_neg {
                return Err(ErrKind::Num);
            }
            let scale = flows.iter().map(|(cash, _)| cash.abs()).fold(0.0f64, f64::max);
            if scale == 0.0 || !scale.is_finite() {
                return Err(ErrKind::Num);
            }
            // Payments of nothing do not change the rate. Count the years from the first real one.
            flows.retain(|&(cash, _)| cash != 0.0);
            let start = flows[0].1;
            let mut span = 0.0f64;
            for (cash, t) in &mut flows {
                *cash /= scale;
                *t -= start;
                span = span.max(*t);
            }
            // Net value and its slope as a share of all payments discounted to the same day. A
            // long term shrinks the net value itself to nothing at any high rate, the share stays.
            let share = |rate: f64, term: &dyn Fn(f64, f64) -> f64| -> f64 {
                let day = if rate < 0.0 { span } else { 0.0 };
                let (mut net, mut gross) = (0.0f64, 0.0f64);
                for &(cash, t) in &flows {
                    let factor = (1.0 + rate).powf(day - t);
                    net += term(cash, t) * factor;
                    gross += cash.abs() * factor;
                }
                net / gross
            };
            let f = |rate: f64| share(rate, &|cash, _| cash);
            let df = |rate: f64| share(rate, &|cash, t| -t * cash) / (1.0 + rate);
            solve_financial_root(f, df, guess).map(FValue::number)
        }),
        "RATE" => r(|| {
            let nper = num(args, 0)?;
            let pmt_v = num(args, 1)?;
            let pv = num(args, 2)?;
            let fv_ = opt_num(args, 3, 0.0)?;
            let t = if opt_num(args, 4, 0.0)? != 0.0 { 1.0 } else { 0.0 };
            let guess = opt_num(args, 5, 0.1)?;
            if nper <= 0.0 || !guess.is_finite() || guess <= -1.0 {
                return Err(ErrKind::Num);
            }
            let has_pos = pv > 0.0 || pmt_v > 0.0 || fv_ > 0.0;
            let has_neg = pv < 0.0 || pmt_v < 0.0 || fv_ < 0.0;
            if !has_pos || !has_neg {
                return Err(ErrKind::Num);
            }
            if pmt_v == 0.0 {
                if pv == 0.0 || fv_ == 0.0 || (-fv_ / pv) <= 0.0 {
                    return Err(ErrKind::Num);
                }
                return Ok(FValue::number((-fv_ / pv).powf(1.0 / nper) - 1.0));
            }
            let scale = pv.abs().max(pmt_v.abs()).max(fv_.abs());
            if scale == 0.0 {
                return Err(ErrKind::Num);
            }
            let (pv_s, pmt_s, fv_s) = (pv / scale, pmt_v / scale, fv_ / scale);
            let f = |rate: f64| -> f64 {
                if rate.abs() < 1e-12 {
                    return pv_s + pmt_s * nper + fv_s;
                }
                let growth = (nper * rate.ln_1p()).exp_m1();
                pv_s * (1.0 + growth) + pmt_s * (1.0 + rate * t) * growth / rate + fv_s
            };
            let f_scale = |rate: f64| -> f64 {
                if rate.abs() < 1e-12 {
                    return pv_s.abs() + pmt_s.abs() * nper + fv_s.abs();
                }
                let growth = (nper * rate.ln_1p()).exp_m1();
                pv_s.abs() * (1.0 + growth).abs()
                    + pmt_s.abs() * (1.0 + rate * t).abs() * (growth / rate).abs()
                    + fv_s.abs()
            };
            let valid_root = |root: f64| -> bool {
                if !root.is_finite() || root <= -1.0 {
                    return false;
                }
                let res = f(root).abs();
                let mag = f_scale(root);
                res.is_finite() && mag.is_finite() && mag > 0.0 && res <= 1e-6 * mag
            };
            let df = |rate: f64| -> f64 {
                if rate.abs() < 1e-12 {
                    return pv_s * nper + pmt_s * (nper * (nper - 1.0) / 2.0 + nper * t);
                }
                let growth = (nper * rate.ln_1p()).exp_m1();
                let dgrowth = nper * ((nper - 1.0) * rate.ln_1p()).exp();
                pv_s * dgrowth
                    + pmt_s * ((t * growth + (1.0 + rate * t) * dgrowth) * rate - (1.0 + rate * t) * growth)
                        / (rate * rate)
            };
            let mut x = guess;
            for _ in 0..100 {
                let fx = f(x);
                let dfx = df(x);
                if !fx.is_finite() || !dfx.is_finite() || dfx == 0.0 {
                    return Err(ErrKind::Num);
                }
                let next = x - fx / dfx;
                if !next.is_finite() || next <= -1.0 {
                    return Err(ErrKind::Num);
                }
                if (next - x).abs() < 1e-7 {
                    x = next;
                    for _ in 0..10 {
                        let fx2 = f(x);
                        let dfx2 = df(x);
                        if !fx2.is_finite() || !dfx2.is_finite() || dfx2 == 0.0 {
                            break;
                        }
                        let next2 = x - fx2 / dfx2;
                        if !next2.is_finite() || next2 <= -1.0 {
                            break;
                        }
                        if (next2 - x).abs() < 1e-14 * (1.0 + x.abs()) {
                            return if valid_root(next2) {
                                Ok(FValue::number(next2))
                            } else {
                                Err(ErrKind::Num)
                            };
                        }
                        x = next2;
                    }
                    return if valid_root(x) {
                        Ok(FValue::number(x))
                    } else {
                        Err(ErrKind::Num)
                    };
                }
                x = next;
            }
            Err(ErrKind::Num)
        }),
        "EFFECT" => r(|| {
            let nominal = atp_num(args, 0)?;
            let n_raw = atp_num(args, 1)?;
            if nominal <= 0.0 || n_raw < 1.0 {
                return Err(ErrKind::Num);
            }
            let n = n_raw.trunc();
            let eff = if n == 1.0 {
                nominal
            } else {
                (n * (nominal / n).ln_1p()).exp_m1()
            };
            Ok(FValue::number(eff))
        }),
        "NOMINAL" => r(|| {
            let effect = atp_num(args, 0)?;
            let n_raw = atp_num(args, 1)?;
            if effect <= 0.0 || n_raw < 1.0 {
                return Err(ErrKind::Num);
            }
            let n = n_raw.trunc();
            let nom = if n == 1.0 {
                effect
            } else {
                n * (effect.ln_1p() / n).exp_m1()
            };
            Ok(FValue::number(nom))
        }),
        "DDB" => r(|| {
            let cost = num(args, 0)?;
            let salvage = num(args, 1)?;
            let life = num(args, 2)?;
            let period = num(args, 3)?;
            let factor = opt_num(args, 4, 2.0)?;
            if cost < 0.0
                || salvage < 0.0
                || life <= 0.0
                || period <= 0.0
                || period > life
                || factor <= 0.0
            {
                return Err(ErrKind::Num);
            }
            if cost == 0.0 || cost <= salvage {
                return Ok(FValue::number(0.0));
            }
            let rate = factor / life;
            let dep = if rate >= 1.0 {
                if period <= 1.0 {
                    (cost - salvage).max(0.0)
                } else {
                    0.0
                }
            } else {
                let old_book = if period <= 1.0 {
                    cost
                } else {
                    cost * (1.0 - rate).powf(period - 1.0)
                };
                let new_book = cost * (1.0 - rate).powf(period);
                (old_book.max(salvage) - new_book.max(salvage)).max(0.0)
            };
            Ok(FValue::number(dep))
        }),
        "DB" => r(|| {
            let cost = num(args, 0)?;
            let salvage = num(args, 1)?;
            let life = num(args, 2)?;
            let period = num(args, 3)?;
            let month = opt_num(args, 4, 12.0)?.trunc();
            if cost < 0.0
                || salvage < 0.0
                || life <= 0.0
                || period < 1.0
                || month < 1.0
                || month > 12.0
            {
                return Err(ErrKind::Num);
            }
            // Keep these as whole-valued floats: a large life saturates an i64
            // conversion and adding the partial final period would overflow it.
            let p_target = period.trunc();
            let max_period = life.trunc() + if month < 12.0 { 1.0 } else { 0.0 };
            if p_target > max_period {
                return Err(ErrKind::Num);
            }
            if cost == 0.0 {
                return Ok(FValue::number(0.0));
            }
            let rate = (1.0 - (salvage / cost).powf(1.0 / life)).round_to(3);
            let first = cost * rate * month / 12.0;
            if p_target == 1.0 {
                return Ok(FValue::number(first));
            }
            // After the prorated first period, each full period multiplies
            // the remaining book value by (1 - rate). Skip them in one step.
            let book = (cost - first) * (1.0 - rate).powf(p_target - 2.0);
            let dep = if p_target > life {
                book * rate * (12.0 - month) / 12.0
            } else {
                book * rate
            };
            Ok(FValue::number(dep))
        }),
        "CUMIPMT" | "CUMPRINC" => r(|| {
            let rate = num(args, 0)?;
            let nper = num(args, 1)?;
            let pv = num(args, 2)?;
            let start = num(args, 3)?;
            let end = num(args, 4)?;
            let timing = num(args, 5)?;
            if rate <= 0.0 || nper <= 0.0 || pv <= 0.0 || start < 1.0
                || end < start || end > nper || !matches!(timing, 0.0 | 1.0)
            {
                return Err(ErrKind::Num);
            }
            let first = start.ceil();
            let last = end.floor();
            if last < first { return Ok(FValue::number(0.0)); }
            let count = last - first + 1.0;
            let log_rate = rate.ln_1p();
            let annuity = -(-nper * log_rate).exp_m1();
            let pay = -pv * rate / (annuity * (1.0 + timing * rate));
            // Principal repayments form a geometric series. A payment made at
            // inception consists entirely of principal; subsequent periods lag by one.
            let at_inception = timing == 1.0 && first == 1.0;
            let accruing = if at_inception { count - 1.0 } else { count };
            let principal = if accruing == 0.0 { 0.0 } else {
                pv * ((last - timing - nper) * log_rate).exp()
                    * (-accruing * log_rate).exp_m1() / annuity
            };
            Ok(FValue::number(if name == "CUMIPMT" {
                accruing * pay - principal
            } else if at_inception {
                pay + principal
            } else {
                principal
            }))
        }),
        "PDURATION" => r(|| {
            let rate = num(args, 0)?;
            let pv = num(args, 1)?;
            let fv_ = num(args, 2)?;
            if rate <= 0.0 || pv <= 0.0 || fv_ <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(((fv_ / pv).ln()) / ((1.0 + rate).ln())))
        }),
        "RRI" => r(|| {
            let nper = num(args, 0)?;
            let pv = num(args, 1)?;
            let fv_ = num(args, 2)?;
            if nper <= 0.0 || pv <= 0.0 || fv_ < 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((fv_ / pv).powf(1.0 / nper) - 1.0))
        }),
        "FVSCHEDULE" => r(|| {
            let principal = num(args, 0)?;
            let rates = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let mut v = principal;
            for r_ in rates {
                v *= 1.0 + r_;
            }
            Ok(FValue::number(v))
        }),
        "DOLLARDE" => r(|| {
            let frac = num(args, 0)?;
            let denom_raw = num(args, 1)?;
            if denom_raw < 0.0 {
                return Err(ErrKind::Num);
            }
            let denom = denom_raw.trunc();
            if denom == 0.0 {
                return Err(ErrKind::Div0);
            }
            let int_part = frac.trunc();
            let frac_part = frac - int_part;
            let base = 10f64.powf(denom.log10().ceil().max(1.0));
            Ok(FValue::number(int_part + frac_part * base / denom))
        }),
        "DOLLARFR" => r(|| {
            let dec = num(args, 0)?;
            let denom_raw = num(args, 1)?;
            if denom_raw < 0.0 {
                return Err(ErrKind::Num);
            }
            let denom = denom_raw.trunc();
            if denom == 0.0 {
                return Err(ErrKind::Div0);
            }
            let int_part = dec.trunc();
            let frac_part = dec - int_part;
            let base = 10f64.powf(denom.log10().ceil().max(1.0));
            Ok(FValue::number(int_part + frac_part * denom / base))
        }),

        // ============================ 数据库函数
        _ if is_database_function(name) => r(|| database_fn(name, args)),

        // ============================ 杂项数学 / 文本
        "CEILING.PRECISE" | "ISO.CEILING" => r(|| {
            let n = num(args, 0)?;
            let s = opt_num(args, 1, 1.0)?.abs();
            if s == 0.0 {
                return Ok(FValue::number(0.0));
            }
            Ok(FValue::number(super::functions::round_sig15(n / s).ceil() * s))
        }),
        "FLOOR.PRECISE" => r(|| {
            let n = num(args, 0)?;
            let s = opt_num(args, 1, 1.0)?.abs();
            if s == 0.0 {
                return Ok(FValue::number(0.0));
            }
            Ok(FValue::number(super::functions::round_sig15(n / s).floor() * s))
        }),
        "SUMX2MY2" | "SUMX2PY2" | "SUMXMY2" => r(|| {
            let a = args.first().ok_or(ErrKind::Value)?;
            let b = args.get(1).ok_or(ErrKind::Value)?;
            let (x, y) = paired_numbers(a, b)?;
            let mut s = 0.0;
            for i in 0..x.len() {
                s += match name {
                    "SUMX2MY2" => x[i] * x[i] - y[i] * y[i],
                    "SUMX2PY2" => x[i] * x[i] + y[i] * y[i],
                    _ => (x[i] - y[i]).powi(2),
                };
            }
            Ok(FValue::number(s))
        }),
        "SERIESSUM" => r(|| {
            let x = num(args, 0)?;
            let n = num(args, 1)?;
            let m = num(args, 2)?;
            let coeffs = args.get(3).ok_or(ErrKind::Value)?;
            let values = coeffs.slice();
            let scalar = !matches!(coeffs, Arg::Val(FValue::Array(_))) && values.len() == 1;
            let mut term = 0usize;
            let mut s = 0.0;
            for value in values {
                let a = match value {
                    FValue::Number(a) => *a,
                    FValue::Empty if !scalar => continue,
                    FValue::Empty | FValue::Text(_) if scalar => value.to_number()?,
                    FValue::Error(e) => return Err(*e),
                    _ => return Err(ErrKind::Value),
                };
                let exponent = n + term as f64 * m;
                if x == 0.0 && exponent <= 0.0 {
                    return Err(ErrKind::Num);
                }
                s += a * x.powf(exponent);
                term += 1;
            }
            Ok(FValue::number(s))
        }),
        "MULTINOMIAL" => r(|| {
            if args.is_empty() {
                return Err(ErrKind::Value);
            }
            let mut v = Vec::new();
            for a in args {
                if is_scalar_empty(a) {
                    return Err(ErrKind::Value);
                }
                match a {
                    Arg::Range { values, .. } if values.len() > 1 => {
                        for item in values.iter() {
                            match item {
                                FValue::Error(e) => return Err(*e),
                                FValue::Number(n) => v.push(*n),
                                _ => {}
                            }
                        }
                    }
                    Arg::Val(FValue::Array(arr)) => {
                        for item in arr.data.iter() {
                            match item {
                                FValue::Error(e) => return Err(*e),
                                FValue::Number(n) => v.push(*n),
                                _ => {}
                            }
                        }
                    }
                    _ => {
                        let item = a.first();
                        match item {
                            FValue::Error(e) => return Err(e),
                            FValue::Bool(_) | FValue::Empty => return Err(ErrKind::Value),
                            FValue::Number(n) => v.push(n),
                            FValue::Text(_) => v.push(item.to_number()?),
                            _ => return Err(ErrKind::Value),
                        }
                    }
                }
            }
            let mut total = 0.0f64;
            let mut sum_ln = 0.0f64;
            for x in v {
                if x < 0.0 {
                    return Err(ErrKind::Num);
                }
                let t = x.trunc();
                total += t;
                sum_ln += dist::gamma_ln(t + 1.0);
            }
            let ln = dist::gamma_ln(total + 1.0) - sum_ln;
            Ok(FValue::number(ln.exp().round()))
        }),
        "FACTDOUBLE" => r(|| {
            let n_raw = num(args, 0)?;
            if !n_raw.is_finite() || n_raw < -1.0 || n_raw >= 301.0 {
                return Err(ErrKind::Num);
            }
            let mut i = n_raw.trunc() as i64;
            let mut v = 1.0f64;
            while i > 1 {
                v *= i as f64;
                if v.is_infinite() {
                    return Err(ErrKind::Num);
                }
                i -= 2;
            }
            Ok(FValue::number(v))
        }),
        "COMBINA" => r(|| {
            let n_raw = num(args, 0)?;
            let k_raw = num(args, 1)?;
            if !n_raw.is_finite() || !k_raw.is_finite() || n_raw < 0.0 || k_raw < 0.0 {
                return Err(ErrKind::Num);
            }
            let n = n_raw.trunc();
            let k = k_raw.trunc();
            if n == 0.0 && k > 0.0 {
                return Err(ErrKind::Num);
            }
            if k == 0.0 || n <= 1.0 {
                return Ok(FValue::number(1.0));
            }
            // C(n+k-1, k) = C(n+k-1, n-1)，在 f64 域内按较小一侧累乘。
            let nn = n + k - 1.0;
            if !nn.is_finite() {
                return Err(ErrKind::Num);
            }
            let m = k.min(n - 1.0);
            let mut v = 1.0f64;
            let mut i = 0.0f64;
            while i < m {
                v = v * (nn - i) / (i + 1.0);
                if !v.is_finite() {
                    return Err(ErrKind::Num);
                }
                i += 1.0;
            }
            Ok(FValue::number(v.round()))
        }),
        "PERMUT" => r(|| {
            let n_raw = num(args, 0)?;
            let k_raw = num(args, 1)?;
            if !n_raw.is_finite() || !k_raw.is_finite() || n_raw < 0.0 || k_raw < 0.0 {
                return Err(ErrKind::Num);
            }
            let n = n_raw.trunc();
            let k = k_raw.trunc();
            if k > n {
                return Err(ErrKind::Num);
            }
            let mut v = 1.0f64;
            let mut i = 0.0f64;
            while i < k {
                v *= n - i;
                if !v.is_finite() {
                    return Err(ErrKind::Num);
                }
                i += 1.0;
            }
            Ok(FValue::number(v))
        }),
        "SEC" => r(|| Ok(FValue::number(1.0 / num(args, 0)?.cos()))),
        "CSC" => r(|| {
            let d = num(args, 0)?.sin();
            if d == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number(1.0 / d))
        }),
        "COT" => r(|| {
            let d = num(args, 0)?.tan();
            if d == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number(1.0 / d))
        }),
        "SECH" => r(|| Ok(FValue::number(1.0 / num(args, 0)?.cosh()))),
        "CSCH" => r(|| {
            let d = num(args, 0)?.sinh();
            if d == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number(1.0 / d))
        }),
        "COTH" => r(|| {
            let d = num(args, 0)?.tanh();
            if d == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number(1.0 / d))
        }),
        "ACOT" => r(|| {
            let n = num(args, 0)?;
            Ok(FValue::number(std::f64::consts::FRAC_PI_2 - n.atan()))
        }),
        "ASINH" => r(|| Ok(FValue::number(num(args, 0)?.asinh()))),
        "ACOSH" => r(|| {
            let n = num(args, 0)?;
            if n < 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(n.acosh()))
        }),
        "ATANH" => r(|| {
            let n = num(args, 0)?;
            if n.abs() >= 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(n.atanh()))
        }),
        "TEXTBEFORE" | "TEXTAFTER" => r(|| {
            let text_arg = args.first().ok_or(ErrKind::Value)?;
            let delims: Vec<Vec<u16>> = {
                let d_arg = args.get(1).ok_or(ErrKind::Value)?;
                let mut out = Vec::new();
                for v in d_arg.slice() {
                    out.push(v.cell_text()?.utf16().into_owned());
                }
                if out.is_empty() {
                    return Err(ErrKind::Value);
                }
                out
            };
            let has_empty_delim = delims.iter().any(|d| d.is_empty());
            let shortest = delims.iter().map(Vec::len).min().unwrap();
            let empty_arg = Arg::Val(FValue::Empty);
            let inst_arg = args.get(2).unwrap_or(&empty_arg);
            let implicit_instance = matches!(inst_arg, Arg::Val(FValue::Empty));
            let mm_arg = args.get(3).unwrap_or(&empty_arg);
            let me_arg = args.get(4).unwrap_or(&empty_arg);
            let has_nf = args.get(5).is_some();
            let nf_arg = args.get(5).unwrap_or(&empty_arg);

            let eval_one = |vals: &[&FValue]| -> Result<FValue, ErrKind> {
                let text = vals[0].cell_text()?;
                let inst = match vals[1] {
                    FValue::Empty => i64::from(implicit_instance),
                    v => v.to_number()?.floor() as i64,
                };
                let match_mode = match vals[2] {
                    FValue::Empty => 0i64,
                    v => v.to_number()?.trunc() as i64,
                };
                let match_end = match vals[3] {
                    FValue::Empty => 0i64,
                    v => v.to_number()?.trunc() as i64,
                };
                if (match_mode != 0 && match_mode != 1) || (match_end != 0 && match_end != 1) {
                    return Err(ErrKind::Value);
                }
                if inst == 0 {
                    return Err(ErrKind::Value);
                }
                // An empty delimiter matches immediately in either direction, even
                // when the requested occurrence exceeds the source length.
                if has_empty_delim {
                    return Ok(FValue::Text(if (name == "TEXTBEFORE") == (inst > 0) {
                        crate::model::CellText::default()
                    } else {
                        text.into_interned()
                    }));
                }
                let fallback = || -> Result<FValue, ErrKind> {
                    if has_nf {
                        Ok(match vals[4] {
                            FValue::Empty => FValue::Text(crate::model::CellText::default()),
                            other => other.clone(),
                        })
                    } else {
                        Err(ErrKind::Na)
                    }
                };
                // An explicitly requested occurrence must fit a possible start
                // position. Omission takes the normal no-match path instead.
                let units = text.utf16();
                let positions = (units.len() + 1).saturating_sub(shortest);
                let wanted = inst.unsigned_abs();
                if wanted > positions as u64 {
                    return if implicit_instance { fallback() } else { Err(ErrKind::Value) };
                }
                let ci = match_mode == 1;
                let (count, found) = find_delim_occurrence(&units, &delims, ci, inst);
                if let Some((start, end)) = found {
                    let slice = if name == "TEXTBEFORE" { &units[..start] } else { &units[end..] };
                    return Ok(FValue::Text(crate::model::CellText::from_utf16(slice.to_vec())));
                }
                if match_end == 1 && wanted == count + 1 {
                    return Ok(FValue::Text(if (name == "TEXTBEFORE") == (inst > 0) {
                        text.into_interned()
                    } else {
                        crate::model::CellText::default()
                    }));
                }
                fallback()
            };
            lift_broadcast_args(&[text_arg, inst_arg, mm_arg, me_arg, nf_arg], eval_one)
        }),
        "UNICHAR" => r(|| {
            let n = int_arg(args, 0)?;
            if !(1..=i64::from(i32::MAX)).contains(&n) {
                return Err(ErrKind::Value);
            }
            // Excel classifies surrogate code points and Unicode noncharacters
            // as #N/A before checking the upper bound of the Unicode range.
            if matches!(n, 0xD800..=0xDFFF | 0xFDD0..=0xFDEF) || n & 0xFFFF >= 0xFFFE {
                return Err(ErrKind::Na);
            }
            let c = char::from_u32(n as u32).ok_or(ErrKind::Value)?;
            let mut buf = [0u8; 4];
            Ok(FValue::Text(crate::model::CellText::from_interned(
                c.encode_utf8(&mut buf),
            )))
        }),
        "UNICODE" => r(|| {
            let s = arg(args, 0).cell_text()?;
            let code = if let Some(units) = s.unpaired_units() {
                let first = char::decode_utf16(units.iter().copied()).next().ok_or(ErrKind::Value)?;
                match first {
                    Ok(c) => c as u32,
                    Err(e) if e.unpaired_surrogate() >= 0xdc00 => u32::from(e.unpaired_surrogate()),
                    Err(_) => return Err(ErrKind::Value),
                }
            } else {
                s.chars().next().ok_or(ErrKind::Value)? as u32
            };
            Ok(FValue::number(code as f64))
        }),
        "VALUETOTEXT" => r(|| {
            let val_arg = args.first().ok_or(ErrKind::Value)?;
            let empty_arg = Arg::Val(FValue::Empty);
            let fmt_arg = args.get(1).unwrap_or(&empty_arg);
            lift_broadcast_args(&[val_arg, fmt_arg], |vals| {
                let fmt = match vals[1] {
                    FValue::Empty => 0i64,
                    v => {
                        let f = v.to_number()?;
                        if !f.is_finite() || f < 0.0 || f >= 2.0 {
                            return Err(ErrKind::Value);
                        }
                        f.trunc() as i64
                    }
                };
                Ok(FValue::Text(crate::model::CellText::from_interned_owned(
                    format_value_to_text_checked(vals[0], fmt == 1)?,
                )))
            })
        }),
        "ARRAYTOTEXT" => r(|| {
            let arr_arg = args.first().ok_or(ErrKind::Value)?;
            if let Some(e) = scalar_error(arr_arg) {
                return Err(e);
            }
            if is_scalar_empty(arr_arg) {
                return Err(ErrKind::Value);
            }
            let fmt = match args.get(1) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => {
                    let f = num(args, 1)?;
                    if !f.is_finite() || f < 0.0 || f >= 2.0 {
                        return Err(ErrKind::Value);
                    }
                    f.trunc() as i64
                }
                _ => 0,
            };
            let (rows, cols, data) = arr_arg.grid_slice();
            let mut out = crate::cell_text::CellTextBuffer::default();
            if fmt == 0 {
                for (i, v) in data.iter().enumerate() {
                    if i > 0 && !out.try_push_str(", ") {
                        return Err(ErrKind::Value);
                    }
                    let part = format_value_to_text_checked(v, false)?;
                    if !out.try_push_str(&part) {
                        return Err(ErrKind::Value);
                    }
                }
                return Ok(FValue::Text(out.finish()));
            }
            if !out.try_push_str("{") {
                return Err(ErrKind::Value);
            }
            for r_idx in 0..rows {
                if r_idx > 0 && !out.try_push_str(";") {
                    return Err(ErrKind::Value);
                }
                for c_idx in 0..cols {
                    if c_idx > 0 && !out.try_push_str(",") {
                        return Err(ErrKind::Value);
                    }
                    let part = format_value_to_text_checked(
                        data.get(r_idx * cols + c_idx).unwrap_or(&FValue::Empty),
                        true,
                    )?;
                    if !out.try_push_str(&part) {
                        return Err(ErrKind::Value);
                    }
                }
            }
            if !out.try_push_str("}") {
                return Err(ErrKind::Value);
            }
            Ok(FValue::Text(out.finish()))
        }),
        "ROMAN" => r(|| {
            let n_raw = num(args, 0)?;
            if !n_raw.is_finite() || !(0.0..4000.0).contains(&n_raw) {
                return Err(ErrKind::Value);
            }
            let n = n_raw.trunc() as usize;
            let form = match args.get(1) {
                None => 0usize,
                Some(a) => match a.first() {
                    FValue::Empty => 0,
                    FValue::Bool(true) => 0,
                    FValue::Bool(false) => 4,
                    v => {
                        let f_raw = v.to_number()?;
                        if !f_raw.is_finite() || f_raw < 0.0 || f_raw.trunc() > 4.0 {
                            return Err(ErrKind::Value);
                        }
                        f_raw.trunc() as usize
                    }
                },
            };
            Ok(FValue::Text(crate::model::CellText::from_interned_owned(
                to_roman_form(n, form),
            )))
        }),
        "ARABIC" => r(|| {
            let s = text(args, 0)?;
            Ok(FValue::number(from_roman(&s).ok_or(ErrKind::Value)? as f64))
        }),


        // ============================ 假设检验
        "T.TEST" | "TTEST" => r(|| {
            let arg0 = args.first().ok_or(ErrKind::Value)?;
            let arg1 = args.get(1).ok_or(ErrKind::Value)?;
            let tails = int_arg(args, 2)?;
            let kind = int_arg(args, 3)?;
            if tails != 1 && tails != 2 {
                return Err(ErrKind::Num);
            }
            let (t, df) = match kind {
                1 => {
                    let (a, b) = paired_numbers(arg0, arg1)?;
                    if a.len() < 2 {
                        return Err(ErrKind::Div0);
                    }
                    let d: Vec<f64> = a.iter().zip(b.iter()).map(|(x, y)| x - y).collect();
                    let n = d.len() as f64;
                    let m = d.iter().sum::<f64>() / n;
                    let var = d.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (n - 1.0);
                    if var == 0.0 {
                        return Err(ErrKind::Div0);
                    }
                    (m / (var / n).sqrt(), n - 1.0)
                }
                2 => {
                    let a = arg0.numbers()?;
                    let b = arg1.numbers()?;
                    let n1 = a.len() as f64;
                    let n2 = b.len() as f64;
                    if n1 < 1.0 || n2 < 1.0 || n1 + n2 < 3.0 {
                        return Err(ErrKind::Div0);
                    }
                    let m1 = a.iter().sum::<f64>() / n1;
                    let m2 = b.iter().sum::<f64>() / n2;
                    let ss1: f64 = a.iter().map(|x| (x - m1).powi(2)).sum();
                    let ss2: f64 = b.iter().map(|x| (x - m2).powi(2)).sum();
                    let df = n1 + n2 - 2.0;
                    let sp2 = (ss1 + ss2) / df;
                    let se = (sp2 * (1.0 / n1 + 1.0 / n2)).sqrt();
                    if se == 0.0 {
                        return Err(ErrKind::Div0);
                    }
                    ((m1 - m2) / se, df)
                }
                3 => {
                    let a = arg0.numbers()?;
                    let b = arg1.numbers()?;
                    let n1 = a.len() as f64;
                    let n2 = b.len() as f64;
                    if n1 < 2.0 || n2 < 2.0 {
                        return Err(ErrKind::Div0);
                    }
                    let m1 = a.iter().sum::<f64>() / n1;
                    let m2 = b.iter().sum::<f64>() / n2;
                    let v1 = a.iter().map(|x| (x - m1).powi(2)).sum::<f64>() / (n1 - 1.0);
                    let v2 = b.iter().map(|x| (x - m2).powi(2)).sum::<f64>() / (n2 - 1.0);
                    let se = (v1 / n1 + v2 / n2).sqrt();
                    if se == 0.0 {
                        return Err(ErrKind::Div0);
                    }
                    let t = (m1 - m2) / se;
                    let num_ = (v1 / n1 + v2 / n2).powi(2);
                    let den = (v1 / n1).powi(2) / (n1 - 1.0) + (v2 / n2).powi(2) / (n2 - 1.0);
                    (t, num_ / den)
                }
                _ => return Err(ErrKind::Num),
            };
            let p = super::dist::t_sf(t.abs(), df);
            Ok(FValue::number(if tails == 2 { 2.0 * p } else { p }))
        }),
        "F.TEST" | "FTEST" => r(|| {
            let a0 = args.first().ok_or(ErrKind::Value)?;
            let a1 = args.get(1).ok_or(ErrKind::Value)?;
            for a in [a0, a1] {
                if let Some(e) = scalar_error(a) {
                    return Err(e);
                }
                if is_scalar_empty(a) {
                    return Err(ErrKind::Value);
                }
            }
            let a = a0.numbers()?;
            let b = a1.numbers()?;
            let v1 = super::functions::std_dev(&a, true)?.powi(2);
            let v2 = super::functions::std_dev(&b, true)?.powi(2);
            if v1 == 0.0 || v2 == 0.0 {
                return Err(ErrKind::Div0);
            }
            let (f, d1, d2) = if v1 >= v2 {
                (v1 / v2, (a.len() - 1) as f64, (b.len() - 1) as f64)
            } else {
                (v2 / v1, (b.len() - 1) as f64, (a.len() - 1) as f64)
            };
            let upper = dist::f_sf(f, d1, d2);
            let lower = dist::f_cdf(f, d1, d2);
            if !upper.is_finite() || !lower.is_finite() {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(2.0 * upper.min(lower)))
        }),
        "CHISQ.TEST" | "CHITEST" => r(|| {
            let a0 = args.first().ok_or(ErrKind::Value)?;
            let a1 = args.get(1).ok_or(ErrKind::Value)?;
            for a in [a0, a1] {
                if let Some(e) = scalar_error(a) {
                    return Err(e);
                }
                if is_scalar_empty(a) {
                    return Err(ErrKind::Value);
                }
            }
            let (r1, c1, obs) = a0.grid();
            let (r2, c2, exp) = a1.grid();
            if r1 != r2 || c1 != c2 {
                return Err(ErrKind::Na);
            }
            if r1 == 0 || c1 == 0 || (r1 == 1 && c1 == 1) {
                return Err(ErrKind::Num);
            }
            let mut chi = 0.0;
            for i in 0..r1 * c1 {
                let o = obs[i].to_number()?;
                let e = exp[i].to_number()?;
                if e == 0.0 {
                    return Err(ErrKind::Div0);
                }
                if e < 0.0 {
                    return Err(ErrKind::Num);
                }
                chi += (o - e).powi(2) / e;
            }
            if !chi.is_finite() || chi < 0.0 {
                return Err(ErrKind::Num);
            }
            let df = if r1 == 1 {
                (c1 - 1) as f64
            } else if c1 == 1 {
                (r1 - 1) as f64
            } else {
                ((r1 - 1) * (c1 - 1)) as f64
            };
            Ok(FValue::number(super::dist::chisq_sf(chi, df)))
        }),

        // ============================ 回归
        "RSQ" => r(|| {
            let a = args.first().ok_or(ErrKind::Value)?;
            let b = args.get(1).ok_or(ErrKind::Value)?;
            let (y, x) = paired_numbers(a, b)?;
            let r = pearson(&x, &y)?;
            Ok(FValue::number(r * r))
        }),
        "FORECAST" | "FORECAST.LINEAR" => r(|| {
            let x0_arg = args.first().ok_or(ErrKind::Value)?;
            let y_arg = args.get(1).ok_or(ErrKind::Value)?;
            let x_arg = args.get(2).ok_or(ErrKind::Value)?;
            let (y, x) = paired_numbers(y_arg, x_arg)?;
            let (m, b) = linfit(&x, &y)?;
            lift_single_arg(x0_arg, |xv| {
                let x0 = xv.to_number()?;
                Ok(FValue::number(m * x0 + b))
            })
        }),
        "STEYX" => r(|| {
            let a = args.first().ok_or(ErrKind::Value)?;
            let b = args.get(1).ok_or(ErrKind::Value)?;
            let (y, x) = paired_numbers(a, b)?;
            let n = x.len();
            if n < 3 {
                return Err(ErrKind::Div0);
            }
            let mx = x.iter().sum::<f64>() / n as f64;
            let my = y.iter().sum::<f64>() / n as f64;
            let (mut xx, mut yy, mut xy) = (0.0, 0.0, 0.0);
            for (x, y) in x.iter().zip(&y) {
                let dx = x - mx;
                let dy = y - my;
                xx += dx * dx;
                yy += dy * dy;
                xy += dx * dy;
            }
            if xx == 0.0 {
                return Err(ErrKind::Div0);
            }
            // Excel uses centered sums, including #NUM! when roundoff makes the radicand negative.
            Ok(FValue::number(((yy - xy * xy / xx) / (n - 2) as f64).sqrt()))
        }),
        "TREND" | "GROWTH" => r(|| {
            let log_mode = name == "GROWTH";
            let (yr, yc, y_raw) = args.first().ok_or(ErrKind::Value)?.grid_slice();
            let mut ys = Vec::with_capacity(y_raw.len());
            for v in y_raw.iter() {
                let n = ols_num(v)?;
                if log_mode && n <= 0.0 {
                    return Err(ErrKind::Num);
                }
                ys.push(if log_mode { n.ln() } else { n });
            }
            let n = ys.len();
            if n == 0 {
                return Err(ErrKind::Value);
            }
            let horiz_y = yr == 1 && yc > 1;
            let with_const = match args.get(3) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                _ => true,
            };
            let (xs_rows, k) = extract_ols_x(args.get(1), yr, yc, horiz_y)?;
            let fit = ols_fit(&ys, &xs_rows, k, with_const)?;
            let (new_rows, out_r, out_c) = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => {
                    let (nr, nc, nd) = a.grid_slice();
                    if k == 1 {
                        let mut rows = Vec::with_capacity(nd.len());
                        for v in nd.iter() {
                            rows.push(vec![ols_num(v)?]);
                        }
                        (rows, nr, nc)
                    } else if horiz_y {
                        if nr != k {
                            return Err(ErrKind::Ref);
                        }
                        let mut rows = Vec::with_capacity(nc);
                        for j in 0..nc {
                            let mut row = Vec::with_capacity(k);
                            for i in 0..k {
                                row.push(ols_num(&nd[i * nc + j])?);
                            }
                            rows.push(row);
                        }
                        (rows, 1, nc)
                    } else {
                        if nc != k {
                            return Err(ErrKind::Ref);
                        }
                        let mut rows = Vec::with_capacity(nr);
                        for i in 0..nr {
                            let mut row = Vec::with_capacity(k);
                            for j in 0..k {
                                row.push(ols_num(&nd[i * nc + j])?);
                            }
                            rows.push(row);
                        }
                        (rows, nr, 1)
                    }
                }
                _ => (xs_rows, yr, yc),
            };
            let mut out = Vec::with_capacity(new_rows.len());
            for xr in &new_rows {
                let mut pred = fit.intercept;
                for (j, &xv) in xr.iter().enumerate() {
                    pred += fit.slopes[j] * xv;
                }
                out.push(FValue::number(if log_mode { pred.exp() } else { pred }));
            }
            if out.len() == 1 {
                Ok(out.into_iter().next().unwrap())
            } else {
                Ok(FValue::Array(Arc::new(super::value::Array::new(
                    out_r.max(1),
                    out_c.max(1),
                    out,
                ))))
            }
        }),
        "LINEST" => r(|| {
            let (yr, yc, y_raw) = args.first().ok_or(ErrKind::Value)?.grid_slice();
            let mut ys = Vec::with_capacity(y_raw.len());
            for v in y_raw.iter() {
                ys.push(ols_num(v)?);
            }
            if ys.is_empty() {
                return Err(ErrKind::Value);
            }
            let horiz_y = yr == 1 && yc > 1;
            let with_const = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                _ => true,
            };
            let stats = match args.get(3) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                _ => false,
            };
            let (xs_rows, k) = extract_ols_x(args.get(1), yr, yc, horiz_y)?;
            let fit = ols_fit(&ys, &xs_rows, k, with_const)?;
            Ok(build_ols_output(&fit, k, with_const, stats, false))
        }),

        // ============================ 百分位 / 排名补充
        "PERCENTRANK" | "PERCENTRANK.INC" => r(|| {
            let mut v = first_numbers(args)?;
            let x_arg = args.get(1).ok_or(ErrKind::Value)?;
            let sig_arg = args.get(2);
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let eval_one = |xv: &FValue, sv: Option<&FValue>| -> Result<FValue, ErrKind> {
                let x = xv.to_number()?;
                let sig = match sv {
                    Some(FValue::Empty) | None => 3i64,
                    Some(s) => s.to_number()?.trunc() as i64,
                };
                if sig < 1 {
                    return Err(ErrKind::Num);
                }
                if v.is_empty() || x < v[0] || x > *v.last().unwrap() {
                    return Err(ErrKind::Na);
                }
                let frac = if v.len() == 1 {
                    1.0
                } else {
                    let lo = v.partition_point(|&y| y < x);
                    if v.get(lo).is_some_and(|&y| y == x) {
                        lo as f64 / (v.len() - 1) as f64
                    } else {
                        let k = lo - 1;
                        let lo_v = v[k];
                        let hi_v = v[k + 1];
                        (k as f64 + (x - lo_v) / (hi_v - lo_v)) / (v.len() - 1) as f64
                    }
                };
                let scale = 10f64.powi(sig.min(15) as i32);
                Ok(FValue::number(
                    super::functions::round_sig15(frac * scale).trunc() / scale,
                ))
            };
            match sig_arg {
                Some(sa) => lift_broadcast_args(&[x_arg, sa], |vals| eval_one(vals[0], Some(vals[1]))),
                None => lift_single_arg(x_arg, |xv| eval_one(xv, None)),
            }
        }),
        "PERCENTILE.EXC" => r(|| {
            let mut v = first_numbers(args)?;
            let k_arg = args.get(1).ok_or(ErrKind::Value)?;
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            lift_single_arg(k_arg, |kv| {
                let p = check_p_open(kv.to_number()?)?;
                if v.is_empty() {
                    return Err(ErrKind::Num);
                }
                let pos = p * (v.len() + 1) as f64 - 1.0;
                if pos < 0.0 || pos > (v.len() - 1) as f64 {
                    return Err(ErrKind::Num);
                }
                let lo = pos.floor() as usize;
                let hi = pos.ceil() as usize;
                let frac = pos - lo as f64;
                Ok(FValue::number(v[lo] + (v[hi.min(v.len() - 1)] - v[lo]) * frac))
            })
        }),
        "QUARTILE.EXC" => r(|| {
            let mut sorted = first_numbers(args)?;
            let q_arg = args.get(1).ok_or(ErrKind::Value)?;
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
            lift_single_arg(q_arg, |qv| {
                let q = qv.to_number()?.trunc() as i64;
                if !(1..=3).contains(&q) || sorted.is_empty() {
                    return Err(ErrKind::Num);
                }
                let p = q as f64 / 4.0;
                let pos = p * (sorted.len() + 1) as f64 - 1.0;
                if pos < 0.0 || pos > (sorted.len() - 1) as f64 {
                    return Err(ErrKind::Num);
                }
                let lo = pos.floor() as usize;
                let hi = pos.ceil() as usize;
                let frac = pos - lo as f64;
                Ok(FValue::number(
                    sorted[lo] + (sorted[hi.min(sorted.len() - 1)] - sorted[lo]) * frac,
                ))
            })
        }),
        "RANK.AVG" => r(|| {
            let x_arg = args.first().ok_or(ErrKind::Value)?;
            let mut sorted = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            let order_arg = args.get(2);
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let n = sorted.len();
            let eval_one = |xv: &FValue, ov: Option<&FValue>| -> Result<FValue, ErrKind> {
                let x = xv.to_number()?;
                let asc = match ov {
                    Some(FValue::Empty) | None => false,
                    Some(o) => o.to_number()? != 0.0,
                };
                let lo = sorted.partition_point(|&y| y < x);
                let hi = sorted.partition_point(|&y| y <= x);
                if lo == hi {
                    return Err(ErrKind::Na);
                }
                let avg = if asc {
                    (lo + 1 + hi) as f64 / 2.0
                } else {
                    (2 * n - hi - lo + 1) as f64 / 2.0
                };
                Ok(FValue::number(avg))
            };
            match order_arg {
                Some(oa) => lift_broadcast_args(&[x_arg, oa], |vals| eval_one(vals[0], Some(vals[1]))),
                None => lift_single_arg(x_arg, |xv| eval_one(xv, None)),
            }
        }),

        // ============================ 单位换算
        "CONVERT" => r(|| {
            let v = engineering_number(&arg(args, 0))?;
            let from = text(args, 1)?;
            let to = text(args, 2)?;
            convert_unit(v, &from, &to)
        }),

        // ============================ 财务补充
        "VDB" => r(|| {
            let cost = num(args, 0)?;
            let salvage = num(args, 1)?;
            let life = num(args, 2)?;
            let start = num(args, 3)?;
            let end = num(args, 4)?;
            let factor = opt_num(args, 5, 2.0)?;
            let no_switch = match args.get(6) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                _ => false,
            };
            if cost < 0.0
                || salvage < 0.0
                || life <= 0.0
                || start < 0.0
                || end < start
                || end > life
                || factor <= 0.0
            {
                return Err(ErrKind::Num);
            }
            if cost == 0.0 || cost <= salvage || start == end {
                return Ok(FValue::number(0.0));
            }
            let rate = (factor / life).min(1.0);
            if end > MAX_DIRECT_TERMS && rate < 1.0 {
                return Ok(FValue::number(vdb_closed_form(
                    cost,
                    salvage,
                    life,
                    (start, end),
                    rate,
                    no_switch,
                )));
            }
            let mut book = cost;
            let mut total = 0.0;
            let mut period = 0.0f64;
            while period < end {
                let remaining_life = life - period;
                let step_len = remaining_life.min(1.0);
                let straight = if remaining_life > 0.0 {
                    ((book - salvage) / remaining_life).max(0.0)
                } else {
                    0.0
                };
                let mut dep = (book * rate).min(book - salvage).max(0.0);
                if !no_switch && straight > dep {
                    dep = straight;
                }
                let frac_start = (start - period).clamp(0.0, step_len);
                let frac_end = (end - period).clamp(0.0, step_len);
                total += dep * (frac_end - frac_start);
                book -= dep * step_len;
                period += 1.0;
                if book <= salvage {
                    break;
                }
            }
            Ok(FValue::number(total))
        }),
        "DURATION" | "MDURATION" => r(|| {
            let settlement = atp_date_num(sys, args, 0)?.floor();
            let maturity = atp_date_num(sys, args, 1)?.floor();
            let coupon = num(args, 2)?;
            let yld = num(args, 3)?;
            let freq = int_arg(args, 4)?;
            let basis = basis_arg(args, 5, false)?;
            if settlement < 0.0
                || settlement >= maturity
                || coupon < 0.0
                || yld < 0.0
                || !matches!(freq, 1 | 2 | 4)
            {
                return Err(ErrKind::Num);
            }
            let (_, _, n, e_len, a_days, dsc) = coupon_days(sys, settlement, maturity, freq, basis)?;
            let bond_dsc = if matches!(basis, 2 | 3) { e_len - a_days } else { dsc };
            let frac = if e_len > 0.0 { bond_dsc / e_len } else { 0.0 };
            let freq_f = freq as f64;
            let c = coupon * 100.0 / freq_f;
            let y = yld / freq_f;
            let mut price = 0.0;
            let mut weighted = 0.0;
            for k in 1..=n {
                let t_periods = (k as f64 - 1.0) + frac;
                let cf = c + if k == n { 100.0 } else { 0.0 };
                let pv = cf / (1.0 + y).powf(t_periods);
                price += pv;
                weighted += pv * (t_periods / freq_f);
            }
            if price == 0.0 {
                return Err(ErrKind::Div0);
            }
            let dur = weighted / price;
            Ok(FValue::number(if name == "MDURATION" { dur / (1.0 + y) } else { dur }))
        }),
        "TBILLPRICE" => r(|| {
            let settlement = atp_date_num(sys, args, 0)?.floor();
            let maturity = atp_date_num(sys, args, 1)?.floor();
            let discount = atp_num(args, 2)?;
            let days = maturity - settlement;
            if settlement < 0.0 || days <= 0.0 || days > 365.0 || discount <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(100.0 * (1.0 - discount * days / 360.0)))
        }),
        "TBILLYIELD" => r(|| {
            let settlement = atp_date_num(sys, args, 0)?.floor();
            let maturity = atp_date_num(sys, args, 1)?.floor();
            let price = atp_num(args, 2)?;
            let days = maturity - settlement;
            if settlement < 0.0 || days <= 0.0 || days > 365.0 || price <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((100.0 - price) / price * 360.0 / days))
        }),
        "TBILLEQ" => r(|| {
            let settlement = atp_date_num(sys, args, 0)?.floor();
            let maturity = atp_date_num(sys, args, 1)?.floor();
            let discount = atp_num(args, 2)?;
            let days = maturity - settlement;
            if settlement < 0.0 || days <= 0.0 || days > 365.0 || discount <= 0.0 {
                return Err(ErrKind::Num);
            }
            let denom = 360.0 - discount * days;
            if denom <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(365.0 * discount / denom))
        }),
        "AMORLINC" | "AMORDEGRC" => r(|| {
            let cost = num(args, 0)?;
            let purchased = date_num(sys, args, 1)?.floor();
            let first_end = date_num(sys, args, 2)?.floor();
            let salvage = num(args, 3)?;
            let period_raw = num(args, 4)?;
            let rate = num(args, 5)?;
            let basis = basis_arg(args, 6, false)?;
            if cost <= 0.0 || salvage < 0.0 || salvage > cost || period_raw < 0.0
                || rate <= 0.0 || first_end < purchased || !matches!(basis, 0 | 1 | 3 | 4) {
                return Err(ErrKind::Num);
            }
            let p = period_raw.trunc();
            let life = (1.0 / rate).ceil();
            let declining = name == "AMORDEGRC";
            if declining && life < 3.0 {
                return Err(ErrKind::Num);
            }
            let coeff = if !declining { 1.0 } else if life <= 4.0 { 1.5 }
                else if life <= 6.0 { 2.0 } else { 2.5 };
            let annual_rate = rate * coeff;
            let (purchase_year, _, _) = serial_to_date_in(sys, purchased).ok_or(ErrKind::Num)?;
            let first_fraction = if matches!(basis, 1 | 3) {
                // The fiscal fraction uses the purchase year's length. Both
                // fiscal endpoints treat leap day as 28 February.
                let fiscal_date = |serial: f64| -> Result<f64, ErrKind> {
                    let (_, month, day) = serial_to_date_in(sys, serial).ok_or(ErrKind::Num)?;
                    Ok(if (month, day) == (2, 29) { serial - 1.0 } else { serial })
                };
                let denominator = if basis == 1 && days_in_month(purchase_year, 2) == 29 { 366.0 } else { 365.0 };
                (fiscal_date(first_end)? - fiscal_date(purchased)?) / denominator
            } else {
                super::functions::year_fraction_in(sys, purchased, first_end, basis)?
            };
            let full_first = first_fraction == 0.0;
            let first_fraction = if full_first { 1.0 } else { first_fraction };
            let available = cost - salvage;
            let first = (cost * annual_rate * first_fraction).min(available);
            if !declining {
                let dep = if p == 0.0 { first } else {
                    let annual = cost * rate;
                    (available - first - (p - 1.0) * annual).clamp(0.0, annual)
                };
                return Ok(FValue::number(dep));
            }
            // Excel permits a later period when the book value reaches salvage,
            // but an asset acquired at its residual value never depreciates.
            if cost == salvage { return Ok(FValue::number(0.0)); }
            let first = first.round();
            if p == 0.0 { return Ok(FValue::number(first)); }
            // The final two periods split the remaining book value evenly.
            let split = life - if full_first { 3.0 } else { 2.0 };
            if p > life || (split > 0.0 && p > split + 1.0) { return Ok(FValue::number(0.0)); }
            let full_periods = if split <= 0.0 { p - 1.0 } else { (p - 1.0).min(split - 1.0) };
            let mut book = (cost - first) * ((-annual_rate).ln_1p() * full_periods).exp();
            if p == split + 1.0 && split >= 1.0 { book *= 0.5; }
            let fraction = if p == split { 0.5 } else if split > 0.0 && p > split { 1.0 } else { annual_rate };
            let dep = if book < salvage { 0.0 } else { book * fraction };
            Ok(FValue::number(dep.round()))
        }),


        // ============================ 条件聚合补充
        "AVERAGEIFS" => r(|| {
            let (avg, ranges, crit_args) = ifs_ranges_and_criteria(args)?;
            let len = ranges.iter().map(|r| r.len()).min().unwrap_or(0).min(avg.len());
            lift_broadcast_args(&crit_args, |cvals| {
                for cv in cvals {
                    super::functions::check_legacy_key(cv)?;
                }
                let crits: Vec<super::functions::Crit> = cvals
                    .iter()
                    .map(|cv| super::functions::Crit::from_fvalue(cv))
                    .collect();
                let mut sum = 0.0;
                let mut n = 0usize;
                for i in 0..len {
                    if ranges
                        .iter()
                        .zip(&crits)
                        .all(|(rg, c)| rg.get(i).is_some_and(|x| c.matches(x)))
                    {
                        match &avg[i] {
                            FValue::Number(v) => {
                                sum += v;
                                n += 1;
                            }
                            FValue::Error(e) => return Err(*e),
                            _ => {}
                        }
                    }
                }
                if n == 0 {
                    return Err(ErrKind::Div0);
                }
                Ok(FValue::number(sum / n as f64))
            })
        }),
        "MODE.SNGL" => r(|| {
            if args.len() == 1 && is_scalar_empty(&args[0]) {
                return Err(ErrKind::Value);
            }
            let v = numbers(args, 0)?;
            let mut counts: super::fxhash::FxHashMap<u64, (f64, usize, usize)> =
                super::fxhash::FxHashMap::default();
            for (idx, &x) in v.iter().enumerate() {
                if x.is_nan() {
                    continue;
                }
                let k = if x == 0.0 { 0.0f64.to_bits() } else { x.to_bits() };
                counts
                    .entry(k)
                    .and_modify(|e| e.1 += 1)
                    .or_insert((x, 1, idx));
            }
            let mut best: Option<(f64, usize, usize)> = None;
            for (_, (val, cnt, first_idx)) in counts {
                if cnt < 2 {
                    continue;
                }
                if best.is_none_or(|(_, bc, bi)| cnt > bc || (cnt == bc && first_idx < bi)) {
                    best = Some((val, cnt, first_idx));
                }
            }
            best.map(|(x, _, _)| FValue::number(x)).ok_or(ErrKind::Na)
        }),
        "MODE.MULT" => r(|| {
            if args.len() == 1 && is_scalar_empty(&args[0]) {
                return Err(ErrKind::Value);
            }
            let v = numbers(args, 0)?;
            let mut counts: super::fxhash::FxHashMap<u64, (f64, usize, usize)> =
                super::fxhash::FxHashMap::default();
            for (idx, &x) in v.iter().enumerate() {
                if x.is_nan() {
                    continue;
                }
                let k = if x == 0.0 { 0.0f64.to_bits() } else { x.to_bits() };
                counts
                    .entry(k)
                    .and_modify(|e| e.1 += 1)
                    .or_insert((x, 1, idx));
            }
            let mut out: Vec<(f64, usize, usize)> = counts
                .into_values()
                .filter(|&(_, cnt, _)| cnt > 1)
                .collect();
            if out.is_empty() {
                return Err(ErrKind::Na);
            }
            let top = out.iter().map(|&(_, c, _)| c).max().unwrap();
            out.retain(|&(_, c, _)| c == top);
            out.sort_unstable_by_key(|&(_, _, first_idx)| first_idx);
            let vals: Vec<FValue> = out.into_iter().map(|(x, _, _)| FValue::number(x)).collect();
            Ok(FValue::Array(Arc::new(super::value::Array::new(vals.len(), 1, vals))))
        }),
        "AGGREGATE" => r(|| {
            const FUNCTIONS: [&str; 19] = [
                "AVERAGE", "COUNT", "COUNTA", "MAX", "MIN", "PRODUCT", "STDEV.S", "STDEV.P",
                "SUM", "VAR.S", "VAR.P", "MEDIAN", "MODE.SNGL", "LARGE", "SMALL",
                "PERCENTILE.INC", "QUARTILE.INC", "PERCENTILE.EXC", "QUARTILE.EXC",
            ];
            let func = int_arg(args, 0)?;
            let option_raw = num(args, 1)?;
            if !(1..=19).contains(&func)
                || !option_raw.is_finite()
                || option_raw < 0.0
                || option_raw.trunc() > 7.0
                || args.len() < 3
                || (func >= 14 && args.len() != 4)
            {
                return Err(ErrKind::Value);
            }
            let option = option_raw.trunc() as i64;
            let operation = FUNCTIONS[func as usize - 1];
            let data = if func >= 14 { &args[2..3] } else { &args[2..] };
            for item in data {
                match item {
                    Arg::Val(FValue::Error(e)) => return Err(*e),
                    Arg::Val(_) if func < 14 => return Err(ErrKind::Value),
                    _ => {}
                }
            }
            let cleaned;
            let data = if matches!(option, 2 | 3 | 6 | 7) {
                cleaned = data.iter().map(|arg| {
                    if !arg.slice().iter().any(FValue::is_error) {
                        return arg.clone();
                    }
                    let values: Vec<_> = arg.slice().iter().filter(|v| !v.is_error()).cloned().collect();
                    Arg::Range { rows: values.len(), cols: 1, values: values.into() }
                }).collect::<Vec<_>>();
                cleaned.as_slice()
            } else {
                data
            };
            if func < 14 {
                return Ok(super::functions::call(operation, data));
            }
            // k is an argument to the statistic, never part of the data or error filtering.
            let k = &args[3];
            let (rows, cols) = range_dims(k);
            if rows * cols <= 1 {
                Ok(super::functions::call(operation, &[data[0].clone(), Arg::Val(k.first())]))
            } else {
                // Sort `data[0]` ONCE for all elements of array `k` instead of O(|k| * N log N).
                let mut sorted = data[0].numbers()?;
                sorted.sort_unstable_by(f64::total_cmp);
                let n = sorted.len();
                let compute_one = |kv: &FValue| -> FValue {
                    let kf = match kv.to_number() {
                        Ok(v) => v,
                        Err(e) => return FValue::Error(e),
                    };
                    match func {
                        14 | 15 => {
                            if !kf.is_finite() {
                                return FValue::Error(ErrKind::Num);
                            }
                            let ki = kf.trunc() as i64;
                            if ki < 1 || ki as usize > n {
                                return FValue::Error(ErrKind::Num);
                            }
                            let idx = if func == 14 { n - ki as usize } else { ki as usize - 1 };
                            FValue::number(sorted[idx])
                        }
                        16 => {
                            if n == 0 || !(0.0..=1.0).contains(&kf) {
                                return FValue::Error(ErrKind::Num);
                            }
                            let pos = kf * (n - 1) as f64;
                            let lo = pos.floor() as usize;
                            let hi = pos.ceil() as usize;
                            FValue::number(sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64))
                        }
                        17 => {
                            if !kf.is_finite() {
                                return FValue::Error(ErrKind::Num);
                            }
                            let q = kf.trunc() as i64;
                            if !(0..=4).contains(&q) || n == 0 {
                                return FValue::Error(ErrKind::Num);
                            }
                            let pos = (q as f64 / 4.0) * (n - 1) as f64;
                            let lo = pos.floor() as usize;
                            let hi = pos.ceil() as usize;
                            FValue::number(sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64))
                        }
                        18 => {
                            if n == 0 || !(kf > 0.0 && kf < 1.0) {
                                return FValue::Error(ErrKind::Num);
                            }
                            let pos = kf * (n + 1) as f64 - 1.0;
                            if pos < 0.0 || pos > (n - 1) as f64 {
                                return FValue::Error(ErrKind::Num);
                            }
                            let lo = pos.floor() as usize;
                            let hi = pos.ceil() as usize;
                            FValue::number(sorted[lo] + (sorted[hi.min(n - 1)] - sorted[lo]) * (pos - lo as f64))
                        }
                        19 => {
                            if !kf.is_finite() {
                                return FValue::Error(ErrKind::Num);
                            }
                            let q = kf.trunc() as i64;
                            if !(1..=3).contains(&q) || n == 0 {
                                return FValue::Error(ErrKind::Num);
                            }
                            let pos = (q as f64 / 4.0) * (n + 1) as f64 - 1.0;
                            if pos < 0.0 || pos > (n - 1) as f64 {
                                return FValue::Error(ErrKind::Num);
                            }
                            let lo = pos.floor() as usize;
                            let hi = pos.ceil() as usize;
                            FValue::number(sorted[lo] + (sorted[hi.min(n - 1)] - sorted[lo]) * (pos - lo as f64))
                        }
                        _ => super::functions::call(operation, &[data[0].clone(), Arg::Val(kv.clone())]),
                    }
                };
                let values = k.slice().iter().map(compute_one).collect();
                Ok(FValue::Array(Arc::new(super::value::Array::new(rows, cols, values))))
            }
        }),

        // ============================ 统计补充
        "FREQUENCY" => r(|| {
            let data = args.first().ok_or(ErrKind::Value)?.numbers()?;
            let bins_arg = args.get(1).ok_or(ErrKind::Value)?;
            let mut bins = Vec::with_capacity(bins_arg.slice().len());
            for v in bins_arg.slice() {
                match v {
                    FValue::Error(e) => return Err(*e),
                    FValue::Number(n) => bins.push(*n),
                    _ => bins.push(0.0),
                }
            }
            let mut order: Vec<usize> = (0..bins.len()).collect();
            order.sort_by(|&i, &j| bins[i].total_cmp(&bins[j]));
            let mut counts = vec![0f64; bins.len() + 1];
            for x in &data {
                let pos = order.partition_point(|&idx| bins[idx] < *x);
                if pos < order.len() {
                    counts[order[pos]] += 1.0;
                } else {
                    counts[bins.len()] += 1.0;
                }
            }
            let vals: Vec<FValue> = counts.into_iter().map(FValue::number).collect();
            Ok(FValue::Array(Arc::new(super::value::Array::new(vals.len(), 1, vals))))
        }),
        "PROB" => r(|| {
            let a0 = args.first().ok_or(ErrKind::Value)?;
            let a1 = args.get(1).ok_or(ErrKind::Value)?;
            let (xs, ps) = paired_numbers(a0, a1)?;
            let lo = num(args, 2)?;
            let hi = opt_num(args, 3, lo)?;
            let total: f64 = ps.iter().sum();
            if (total - 1.0).abs() > 1e-9 {
                return Err(ErrKind::Num);
            }
            let s: f64 = xs
                .iter()
                .zip(ps.iter())
                .filter(|(x, _)| **x >= lo && **x <= hi)
                .map(|(_, p)| *p)
                .sum();
            Ok(FValue::number(s))
        }),
        "STDEVA" | "VARA" => r(|| {
            let nums = collect_a_numbers(args)?;
            let sd = super::functions::std_dev(&nums, true)?;
            Ok(FValue::number(if name == "VARA" { sd * sd } else { sd }))
        }),
        "STDEVPA" => r(|| stdevpa(args)),
        "VARPA" => r(|| varpa(args)),
        "COVARIANCE.P" | "COVARIANCE.S" | "COVARIANCE" => r(|| {
            let a_arg = args.first().ok_or(ErrKind::Value)?;
            let b_arg = args.get(1).ok_or(ErrKind::Value)?;
            let (a, b) = paired_numbers(a_arg, b_arg)?;
            let n = a.len();
            let is_pop = name == "COVARIANCE.P";
            if (is_pop && n < 1) || (!is_pop && n < 2) {
                return Err(ErrKind::Div0);
            }
            let denom = if is_pop { n as f64 } else { (n as f64) - 1.0 };
            let ma = a.iter().sum::<f64>() / n as f64;
            let mb = b.iter().sum::<f64>() / n as f64;
            let s: f64 = (0..n).map(|i| (a[i] - ma) * (b[i] - mb)).sum();
            Ok(FValue::number(s / denom))
        }),
        "PEARSON" => r(|| {
            let a_arg = args.first().ok_or(ErrKind::Value)?;
            let b_arg = args.get(1).ok_or(ErrKind::Value)?;
            let (a, b) = paired_numbers(a_arg, b_arg)?;
            Ok(FValue::number(pearson(&a, &b)?))
        }),

        // ============================ 文本 / 链接
        "HYPERLINK" => r(|| {
            let url_arg = args.first().ok_or(ErrKind::Value)?;
            match args.get(1) {
                None => lift_single_arg(url_arg, |u| {
                    Ok(FValue::Text(u.cell_text()?.into_interned()))
                }),
                Some(friendly_arg) => lift_broadcast_args(&[url_arg, friendly_arg], |vals| {
                    let _ = vals[0].to_text()?;
                    match vals[1] {
                        FValue::Error(e) => Err(*e),
                        FValue::Empty => Ok(FValue::number(0.0)),
                        other => Ok(other.clone()),
                    }
                }),
            }
        }),
        "ENCODEURL" => r(|| {
            let s = text(args, 0)?;
            let mut out = String::new();
            for b in s.bytes() {
                match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                        out.push(b as char)
                    }
                    _ => out.push_str(&format!("%{b:02X}")),
                }
            }
            Ok(FValue::Text(crate::model::CellText::from_interned_owned(out)))
        }),
        "TEXTSPLIT" => r(|| {
            let s = text(args, 0)?;
            if s.is_empty() {
                return Err(ErrKind::Value);
            }
            let parse_delims = |a_opt: Option<&Arg>| -> Result<Vec<String>, ErrKind> {
                let Some(a) = a_opt else {
                    return Ok(Vec::new());
                };
                if matches!(a, Arg::Val(FValue::Empty)) {
                    return Ok(Vec::new());
                }
                let mut v = Vec::new();
                for item in a.slice() {
                    let t = item.to_text()?;
                    if t.is_empty() {
                        return Err(ErrKind::Value);
                    }
                    v.push(t);
                }
                Ok(v)
            };
            let col_delims = parse_delims(args.get(1))?;
            let row_delims = parse_delims(args.get(2))?;
            if col_delims.is_empty() && row_delims.is_empty() {
                return Err(ErrKind::Value);
            }
            let ignore_empty = match args.get(3) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                _ => false,
            };
            let match_mode = match args.get(4) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 4)?,
                _ => 0,
            };
            if match_mode != 0 && match_mode != 1 {
                return Err(ErrKind::Value);
            }
            let pad_with = match args.get(5) {
                Some(Arg::Val(FValue::Empty)) | None => FValue::Error(ErrKind::Na),
                Some(a) => match a.first() {
                    FValue::Empty => FValue::number(0.0),
                    other => other,
                },
            };
            let ci = match_mode == 1;
            let col_lows: Vec<String> = if ci {
                col_delims.iter().map(|d| d.to_lowercase()).collect()
            } else {
                Vec::new()
            };
            let row_lows: Vec<String> = if ci {
                row_delims.iter().map(|d| d.to_lowercase()).collect()
            } else {
                Vec::new()
            };
            let match_len_at = |rem: &str, delims: &[String], lows: &[String]| -> usize {
                let mut best = 0usize;
                if ci {
                    for (di, d) in delims.iter().enumerate() {
                        let dc = d.chars().count();
                        let mut end_b = 0usize;
                        let mut cnt = 0usize;
                        for (bi, ch) in rem.char_indices() {
                            if cnt == dc {
                                break;
                            }
                            end_b = bi + ch.len_utf8();
                            cnt += 1;
                        }
                        if cnt == dc && rem[..end_b].to_lowercase() == lows[di] && end_b > best {
                            best = end_b;
                        }
                    }
                } else {
                    for d in delims {
                        if rem.starts_with(d.as_str()) && d.len() > best {
                            best = d.len();
                        }
                    }
                }
                best
            };

            let mut grid: Vec<Vec<FValue>> = Vec::new();
            let mut cur_row: Vec<FValue> = Vec::new();
            let mut token_start = 0usize;
            let mut i = 0usize;
            while i < s.len() {
                let rem = &s[i..];
                let c_len = match_len_at(rem, &col_delims, &col_lows);
                let r_len = match_len_at(rem, &row_delims, &row_lows);
                if c_len == 0 && r_len == 0 {
                    if let Some(ch) = rem.chars().next() {
                        i += ch.len_utf8();
                    } else {
                        break;
                    }
                    continue;
                }
                let tok = &s[token_start..i];
                if !ignore_empty || !tok.is_empty() {
                    cur_row.push(FValue::Text(crate::model::CellText::from_interned(tok)));
                }
                if c_len >= r_len {
                    i += c_len;
                    token_start = i;
                } else {
                    if !ignore_empty || !cur_row.is_empty() {
                        grid.push(std::mem::take(&mut cur_row));
                    }
                    i += r_len;
                    token_start = i;
                }
            }
            let tail = &s[token_start..];
            if !ignore_empty || !tail.is_empty() {
                cur_row.push(FValue::Text(crate::model::CellText::from_interned(tail)));
            }
            if !ignore_empty || !cur_row.is_empty() {
                grid.push(cur_row);
            }
            if grid.is_empty() {
                return Err(ErrKind::Calc);
            }
            let cols = grid.iter().map(|r| r.len()).max().unwrap_or(0).max(1);
            let total = super::checked_array_len(grid.len(), cols, super::MAX_ARRAY_CELLS)?;
            let mut data = Vec::with_capacity(total);
            for row in &grid {
                for c in 0..cols {
                    data.push(row.get(c).cloned().unwrap_or_else(|| pad_with.clone()));
                }
            }
            Ok(FValue::Array(Arc::new(super::value::Array::new(grid.len(), cols, data))))
        }),
        "WRAPROWS" | "WRAPCOLS" => r(|| {
            let a0 = args.first().ok_or(ErrKind::Value)?;
            if let Some(e) = scalar_error(a0) {
                return Err(e);
            }
            if is_scalar_empty(a0) {
                return Err(ErrKind::Value);
            }
            let (in_r, in_c) = range_dims(a0);
            if in_r > 1 && in_c > 1 {
                return Err(ErrKind::Value);
            }
            let vals = a0.slice();
            let n = int_arg(args, 1)?;
            if n <= 0 {
                return Err(ErrKind::Num);
            }
            let pad = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first(),
                _ => FValue::Error(ErrKind::Na),
            };
            let n = (n as usize).min(vals.len().max(1));
            if vals.len() == 1 {
                return Ok(vals[0].clone());
            }
            let groups = vals.len().div_ceil(n);
            let (out_r, out_c) = if name == "WRAPROWS" { (groups, n) } else { (n, groups) };
            let total = super::checked_array_len(out_r, out_c, super::MAX_ARRAY_CELLS)?;
            let mut data = Vec::with_capacity(total);
            for i in 0..total {
                data.push(vals.get(i).cloned().unwrap_or_else(|| pad.clone()));
            }
            if name == "WRAPROWS" {
                Ok(FValue::Array(Arc::new(super::value::Array::new(groups, n, data))))
            } else {
                // WRAPCOLS: 每列高 n，共 cols = groups 列；输出 n 行 × groups 列
                let mut t = Vec::with_capacity(total);
                for r in 0..n {
                    for c in 0..groups {
                        t.push(data[c * n + r].clone());
                    }
                }
                Ok(FValue::Array(Arc::new(super::value::Array::new(n, groups, t))))
            }
        }),

        // ============================ 数学 / 统计补充
        "ACOTH" => r(|| {
            let x = num(args, 0)?;
            if x.abs() <= 1.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(0.5 * ((x + 1.0) / (x - 1.0)).ln()))
        }),
        "GAMMA" => r(|| {
            let x = num(args, 0)?;
            if x <= 0.0 && x.fract() == 0.0 {
                return Err(ErrKind::Num);
            }
            let v = if x < 0.5 {
                std::f64::consts::PI / ((std::f64::consts::PI * x).sin() * super::dist::gamma_ln(1.0 - x).exp())
            } else {
                super::dist::gamma_ln(x).exp()
            };
            Ok(FValue::number(v))
        }),
        "GAUSS" => r(|| Ok(FValue::number(0.5 * dist::erf(num(args, 0)? / std::f64::consts::SQRT_2)))),
        "PHI" => r(|| {
            let z = num(args, 0)?;
            Ok(FValue::number((-z * z / 2.0).exp() / (2.0 * std::f64::consts::PI).sqrt()))
        }),
        "PERMUTATIONA" => r(|| {
            let n_raw = num(args, 0)?;
            let k_raw = num(args, 1)?;
            if !n_raw.is_finite() || !k_raw.is_finite() || n_raw < 0.0 || k_raw < 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(n_raw.trunc().powf(k_raw.trunc())))
        }),
        "BINOM.DIST.RANGE" => r(|| {
            let n_raw = num(args, 0)?;
            let p = check_p(num(args, 1)?)?;
            let s1_raw = num(args, 2)?;
            let s2_raw = match args.get(3) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => num(args, 3)?,
                _ => s1_raw,
            };
            if !n_raw.is_finite()
                || !s1_raw.is_finite()
                || !s2_raw.is_finite()
                || n_raw < 0.0
                || s1_raw < 0.0
                || s2_raw < 0.0
            {
                return Err(ErrKind::Num);
            }
            let (n, s1, s2) = (n_raw.trunc(), s1_raw.trunc(), s2_raw.trunc());
            if s1 > s2 || s2 > n {
                return Err(ErrKind::Num);
            }
            if s2 - s1 > MAX_DIRECT_TERMS && p > 0.0 && p < 1.0 {
                let odds = p / (1.0 - p);
                let mass = unimodal_range_mass(
                    (0.0, n),
                    (s1, s2),
                    (n + 1.0) * p,
                    |k| (n - k) / (k + 1.0) * odds,
                    |k| k / (n - k + 1.0) / odds,
                )?;
                return Ok(FValue::number(mass));
            }
            if p == 0.0 || p == 1.0 {
                // 全部质量集中在一个点上，不必逐项扫描。
                let point = if p == 0.0 { 0.0 } else { n };
                return Ok(FValue::number(if (s1..=s2).contains(&point) { 1.0 } else { 0.0 }));
            }
            let mut acc = 0.0;
            let mut k = s1;
            while k <= s2 {
                acc += binom_pmf_safe(k, n, p);
                let next = k + 1.0;
                if next == k {
                    break;
                }
                k = next;
            }
            Ok(FValue::number(acc.min(1.0)))
        }),
        "TDIST" => r(|| {
            // 旧版：只给右尾/双尾，没有 cumulative 参数
            let x = num(args, 0)?;
            let df = num(args, 1)?.trunc();
            let tails = int_arg(args, 2)?;
            if x < 0.0 || df < 1.0 || (tails != 1 && tails != 2) {
                return Err(ErrKind::Num);
            }
            let p = super::dist::t_sf(x, df);
            Ok(FValue::number(if tails == 2 { 2.0 * p } else { p }))
        }),
        "COVAR" => r(|| {
            let a_arg = args.first().ok_or(ErrKind::Value)?;
            let b_arg = args.get(1).ok_or(ErrKind::Value)?;
            let (a, b) = paired_numbers(a_arg, b_arg)?;
            let n = a.len();
            if n == 0 {
                return Err(ErrKind::Div0);
            }
            let ma = a.iter().sum::<f64>() / n as f64;
            let mb = b.iter().sum::<f64>() / n as f64;
            let s: f64 = (0..n).map(|i| (a[i] - ma) * (b[i] - mb)).sum();
            Ok(FValue::number(s / n as f64))
        }),
        "PERCENTOF" => r(|| {
            let sum_percentof = |a: &Arg| -> Result<f64, ErrKind> {
                let mut total = super::ExcelSum::default();
                match a {
                    Arg::Range { values, .. } => {
                        for v in values.iter() {
                            match v {
                                FValue::Error(_) => return Err(ErrKind::Num),
                                FValue::Number(n) => total.push(*n),
                                _ => {}
                            }
                        }
                    }
                    Arg::Val(FValue::Array(arr)) => {
                        for v in arr.data.iter() {
                            match v {
                                FValue::Error(_) => return Err(ErrKind::Num),
                                FValue::Number(n) => total.push(*n),
                                _ => {}
                            }
                        }
                    }
                    Arg::Val(FValue::Error(_)) => return Err(ErrKind::Num),
                    Arg::Val(v) => match v {
                        FValue::Number(n) => total.push(*n),
                        FValue::Bool(b) => total.push(if *b { 1.0 } else { 0.0 }),
                        FValue::Text(_) => total.push(v.to_number()?),
                        FValue::Empty => {}
                        _ => return Err(ErrKind::Value),
                    },
                }
                Ok(total.finish())
            };
            let sub = sum_percentof(args.first().ok_or(ErrKind::Value)?)?;
            let all = sum_percentof(args.get(1).ok_or(ErrKind::Value)?)?;
            if all == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number(sub / all))
        }),
        "PERCENTRANK.EXC" => r(|| {
            let mut v = first_numbers(args)?;
            let x_arg = args.get(1).ok_or(ErrKind::Value)?;
            let sig_arg = args.get(2);
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let eval_one = |xv: &FValue, sv: Option<&FValue>| -> Result<FValue, ErrKind> {
                let x = xv.to_number()?;
                let sig = match sv {
                    Some(FValue::Empty) | None => 3i64,
                    Some(s) => s.to_number()?.trunc() as i64,
                };
                if sig < 1 {
                    return Err(ErrKind::Num);
                }
                if v.is_empty() || x < v[0] || x > *v.last().unwrap() {
                    return Err(ErrKind::Na);
                }
                let n = v.len() as f64;
                let lo = v.partition_point(|&y| y < x);
                let frac = if v.get(lo).is_some_and(|&y| y == x) {
                    (lo as f64 + 1.0) / (n + 1.0)
                } else {
                    let k = lo - 1;
                    let lo_v = v[k];
                    let hi_v = v[k + 1];
                    (k as f64 + 1.0 + (x - lo_v) / (hi_v - lo_v)) / (n + 1.0)
                };
                let scale = 10f64.powi(sig.min(15) as i32);
                Ok(FValue::number(
                    super::functions::round_sig15(frac * scale).trunc() / scale,
                ))
            };
            match sig_arg {
                Some(sa) => lift_broadcast_args(&[x_arg, sa], |vals| eval_one(vals[0], Some(vals[1]))),
                None => lift_single_arg(x_arg, |xv| eval_one(xv, None)),
            }
        }),
        "LOGEST" => r(|| {
            let (yr, yc, y_raw) = args.first().ok_or(ErrKind::Value)?.grid_slice();
            let mut ln_ys = Vec::with_capacity(y_raw.len());
            for v in y_raw.iter() {
                let y = ols_num(v)?;
                if y <= 0.0 {
                    return Err(ErrKind::Num);
                }
                ln_ys.push(y.ln());
            }
            if ln_ys.is_empty() {
                return Err(ErrKind::Value);
            }
            let horiz_y = yr == 1 && yc > 1;
            let with_const = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                _ => true,
            };
            let stats = match args.get(3) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                _ => false,
            };
            let (xs_rows, k) = extract_ols_x(args.get(1), yr, yc, horiz_y)?;
            let fit = ols_fit(&ln_ys, &xs_rows, k, with_const)?;
            Ok(build_ols_output(&fit, k, with_const, stats, true))
        }),

        // ============================ 矩阵
        "MUNIT" => r(|| munit(args)),
        "MDETERM" | "MINVERSE" => r(|| {
            let (rows, cols, data) = args.first().ok_or(ErrKind::Value)?.grid_slice();
            if rows != cols || rows == 0 {
                return Err(ErrKind::Value);
            }
            let n = rows;
            let mut m = vec![vec![0.0; n]; n];
            // Scale each equation separately, then judge each pivot relative
            // to its own column. A change of units must not change the rank.
            let mut scales = vec![0.0_f64; n];
            let mut column_max = vec![0.0_f64; n];
            for r in 0..n {
                for c in 0..n {
                    let v = strict_num(&data[r * n + c])?;
                    scales[r] = scales[r].max(v.abs());
                    m[r][c] = v;
                }
                if scales[r] != 0.0 {
                    for c in 0..n {
                        m[r][c] /= scales[r];
                        column_max[c] = column_max[c].max(m[r][c].abs());
                    }
                }
            }
            if name == "MDETERM" {
                let mut det = 1.0;
                for i in 0..n {
                    let mut piv = i;
                    for r in i + 1..n {
                        if m[r][i].abs() > m[piv][i].abs() {
                            piv = r;
                        }
                    }
                    if m[piv][i].abs() <= column_max[i] * 1e-14 {
                        return Ok(FValue::number(0.0));
                    }
                    if piv != i {
                        m.swap(piv, i);
                        det = -det;
                    }
                    det *= m[i][i] * scales[i];
                    let d = m[i][i];
                    for r in i + 1..n {
                        let f = m[r][i] / d;
                        for c in i..n {
                            m[r][c] -= f * m[i][c];
                        }
                    }
                }
                return Ok(FValue::number(det));
            }
            // MINVERSE：高斯-约当
            let mut inv: Vec<Vec<f64>> = (0..n)
                .map(|r| (0..n).map(|c| if r == c { 1.0 } else { 0.0 }).collect())
                .collect();
            for i in 0..n {
                let mut piv = i;
                for r in i + 1..n {
                    if m[r][i].abs() > m[piv][i].abs() {
                        piv = r;
                    }
                }
                if m[piv][i].abs() <= column_max[i] * 1e-14 {
                    return Err(ErrKind::Num);
                }
                m.swap(i, piv);
                inv.swap(i, piv);
                let d = m[i][i];
                for c in 0..n {
                    m[i][c] /= d;
                    inv[i][c] /= d;
                }
                for r in 0..n {
                    if r == i {
                        continue;
                    }
                    let f = m[r][i];
                    if f != 0.0 {
                        for c in 0..n {
                            m[r][c] -= f * m[i][c];
                            inv[r][c] -= f * inv[i][c];
                        }
                    }
                }
            }
            let out = inv.iter().flat_map(|row| {
                row.iter().zip(&scales).map(|(v, scale)| FValue::number(v / scale))
            }).collect();
            Ok(FValue::Array(Arc::new(super::value::Array::new(n, n, out))))
        }),

        // ============================ 文本补充
        "CLEAN" => r(|| {
            let ct = arg(args, 0).cell_text()?;
            // Excel retains DEL (U+007F) but removes the C0 and C1 controls.
            if let Some(units) = ct.unpaired_units() {
                let cleaned: Vec<u16> = units
                    .iter()
                    .copied()
                    .filter(|&u| !matches!(u, 0x0000..=0x001F | 0x0080..=0x009F))
                    .collect();
                return Ok(FValue::Text(crate::model::CellText::from_utf16(cleaned)));
            }
            let cleaned: String = ct
                .chars()
                .filter(|c| !matches!(*c, '\u{0000}'..='\u{001F}' | '\u{0080}'..='\u{009F}'))
                .collect();
            Ok(FValue::Text(crate::model::CellText::from_interned_owned(cleaned)))
        }),
        "ASC" | "DBCS" | "WIDECHAR" | "JIS" => r(|| {
            let s = args.first().ok_or(ErrKind::Value)?.first().cell_text()?;
            let japanese = matches!(name, "WIDECHAR" | "JIS") || super::ansi::japanese_width();
            Ok(FValue::Text(super::width::convert(&s, name != "ASC", japanese)))
        }),
        "BAHTTEXT" => r(|| bahttext(args)),
        "DOLLAR" | "RMB" | "FIXED" => r(|| {
            let v = num(args, 0)?;
            let dec = match args.get(1) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => int_arg(args, 1)?,
                _ => 2,
            };
            let no_commas = if name == "FIXED" {
                match args.get(2) {
                    Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                    _ => false,
                }
            } else {
                false
            };
            Ok(FValue::Text(crate::model::CellText::from_interned_owned(
                super::number_text::format(name, v, dec, no_commas)?,
            )))
        }),
        "NUMBERVALUE" => r(|| {
            let s = text(args, 0)?;
            let dec = match args.get(1) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => {
                    a.first().to_text()?.chars().next().ok_or(ErrKind::Value)?
                }
                _ => '.',
            };
            let grp = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => {
                    let g = a.first().to_text()?.chars().next().ok_or(ErrKind::Value)?;
                    if g == dec {
                        return Err(ErrKind::Value);
                    }
                    Some(g)
                }
                _ => {
                    if dec == ',' {
                        Some('.')
                    } else {
                        Some(',')
                    }
                }
            };
            let cleaned: String = s.chars().filter(|c| !c.is_whitespace()).collect();
            if cleaned.is_empty() {
                return Ok(FValue::number(0.0));
            }
            let outer_pct = cleaned.bytes().rev().take_while(|&b| b == b'%').count();
            let before_outer_pct = &cleaned[..cleaned.len() - outer_pct];
            let allow_parens = !matches!(dec, '(' | ')') && !matches!(grp, Some('(' | ')'));
            let (neg_parens, inner) = if allow_parens
                && before_outer_pct.starts_with('(')
                && before_outer_pct.ends_with(')')
                && before_outer_pct.len() >= 2
            {
                (true, &before_outer_pct[1..before_outer_pct.len() - 1])
            } else {
                (false, before_outer_pct)
            };
            let inner_pct = if neg_parens {
                inner.bytes().rev().take_while(|&b| b == b'%').count()
            } else {
                0
            };
            let pct_count = outer_pct + inner_pct;
            let body = &inner[..inner.len() - inner_pct];
            if body.is_empty()
                || (neg_parens && (body.starts_with('+') || body.starts_with('-')))
            {
                return Err(ErrKind::Value);
            }
            let mut dec_split = body.split(dec);
            let int_part = dec_split.next().unwrap_or("");
            let frac_part = dec_split.next();
            if dec_split.next().is_some() {
                return Err(ErrKind::Value);
            }
            if let (Some(g), Some(fp)) = (grp, frac_part)
                && fp.contains(g)
            {
                return Err(ErrKind::Value);
            }
            let int_clean: String = match grp {
                Some(g) => int_part.chars().filter(|&c| c != g).collect(),
                None => int_part.to_string(),
            };
            let norm = match frac_part {
                Some(fp) => format!("{int_clean}.{fp}"),
                None => int_clean,
            };
            // Excel processes the requested separators before interpreting CJK
            // fullwidth digits and punctuation with its standard numeric rules.
            let value = if norm.is_ascii() {
                super::value::parse_excel_decimal(&norm)
            } else {
                super::value::parse_excel_formatted_number(&norm)
            };
            match value {
                Some(v) => {
                    let mut scaled = if pct_count > 0 {
                        v / 100.0f64.powi(pct_count as i32)
                    } else {
                        v
                    };
                    if neg_parens {
                        scaled = -scaled;
                    }
                    if !scaled.is_finite() {
                        return Err(ErrKind::Value);
                    }
                    Ok(FValue::number(if scaled == 0.0 { 0.0 } else { scaled }))
                }
                _ => Err(ErrKind::Value),
            }
        }),

        // ============================ 日期补充
        "DAYS360" => r(|| {
            let start = date_num(sys, args, 0)?.floor();
            let end = date_num(sys, args, 1)?.floor();
            let european = match args.get(2) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                _ => false,
            };
            let diff = days360_count(sys, start, end, european)?;
            Ok(FValue::number(diff as f64))
        }),
        "DATEVALUE" => r(|| {
            let s = text(args, 0)?;
            match parse_excel_datetime_parts(&s, sys.is_1904()) {
                Some((Some(d), _)) => Ok(FValue::number(d)),
                Some((None, Some(_))) => Ok(FValue::number(0.0)),
                _ => Err(ErrKind::Value),
            }
        }),
        "TIMEVALUE" => r(|| {
            let s = text(args, 0)?;
            match parse_excel_datetime_parts(&s, sys.is_1904()) {
                Some((_, Some(tm))) => Ok(FValue::number(tm.rem_euclid(1.0))),
                Some((Some(_), None)) => Ok(FValue::number(0.0)),
                _ => Err(ErrKind::Value),
            }
        }),
        "ISOWEEKNUM" => r(|| {
            let serial = date_num(sys, args, 0)?;
            let _ = serial_to_date_in(sys, serial).ok_or(ErrKind::Num)?;
            let d = serial.floor() as i64;
            let days = if sys.is_1904() {
                super::functions::days_from_civil(1904, 1, 1) + d
            } else {
                // Excel 1900 体系中序列号连续推进（1900-01-01 为 serial=1 即周日，属 1899 第 52 周）
                d - 25_569
            };
            Ok(FValue::number(iso_week_from_days(days) as f64))
        }),

        // ============================ 债券：票息日推算
        "COUPPCD" | "COUPNCD" | "COUPNUM" | "COUPDAYS" | "COUPDAYBS" | "COUPDAYSNC" => r(|| {
            let settlement = atp_date_num(sys, args, 0)?.floor();
            let maturity = atp_date_num(sys, args, 1)?.floor();
            let freq = atp_int_arg(args, 2)?;
            let basis = basis_arg(args, 3, true)?;
            if settlement < 0.0 || settlement >= maturity || !matches!(freq, 1 | 2 | 4) {
                return Err(ErrKind::Num);
            }
            let (pcd, _, ncd, n) = coupon_frame(sys, settlement, maturity, freq)?;
            if pcd < 0.0 {
                let freq_f = freq as f64;
                return match name {
                    "COUPNUM" => Err(ErrKind::Num),
                    "COUPPCD" => Ok(FValue::number(0.0)),
                    "COUPNCD" => Ok(FValue::number(ncd)),
                    "COUPDAYS" => Ok(FValue::number(match basis {
                        0 | 2 | 4 => 360.0 / freq_f,
                        3 => 365.0 / freq_f,
                        1 => ncd,
                        _ => return Err(ErrKind::Num),
                    })),
                    "COUPDAYBS" => Ok(FValue::number(match basis {
                        0 => days360_count(sys, 0.0, settlement, false)? as f64,
                        4 => days360_count(sys, 0.0, settlement, true)? as f64,
                        _ => settlement,
                    })),
                    _ => Ok(FValue::number(match basis {
                        0 => days360_count(sys, settlement, ncd, false)? as f64,
                        4 => days360_count(sys, settlement, ncd, true)? as f64,
                        _ => ncd - settlement,
                    })),
                };
            }
            let (d_prev, d_next, n, e_len, a_days, dsc) =
                coupon_days_from_frame(sys, pcd, settlement, ncd, n, freq, basis)?;
            match name {
                "COUPPCD" => Ok(FValue::number(d_prev)),
                "COUPNCD" => Ok(FValue::number(d_next)),
                "COUPNUM" => Ok(FValue::number(n as f64)),
                "COUPDAYS" => Ok(FValue::number(e_len)),
                "COUPDAYBS" => Ok(FValue::number(a_days)),
                _ => Ok(FValue::number(dsc)),
            }
        }),
        "PRICE" | "YIELD" => r(|| {
            let settlement = atp_date_num(sys, args, 0)?.floor();
            let maturity = atp_date_num(sys, args, 1)?.floor();
            let rate = num(args, 2)?;
            // PRICE/YIELD: (settlement, maturity, rate, yld|pr, redemption, frequency, [basis])
            let redemption = if args.len() > 4 { num(args, 4)? } else { 100.0 };
            let freq = int_arg(args, 5)?;
            let basis = basis_arg(args, 6, false)?;
            if settlement < 0.0
                || settlement >= maturity
                || rate < 0.0
                || redemption <= 0.0
                || !matches!(freq, 1 | 2 | 4)
            {
                return Err(ErrKind::Num);
            }
            let (_, _, n, e_len, a_days, dsc) =
                coupon_days(sys, settlement, maturity, freq, basis)?;
            let bond_dsc = if matches!(basis, 2 | 3) { e_len - a_days } else { dsc };
            let freq_f = freq as f64;
            let frac = if e_len > 0.0 { bond_dsc / e_len } else { 0.0 };
            let accrued_frac = if e_len > 0.0 { a_days / e_len } else { 0.0 };
            let c = rate * 100.0 / freq_f;

            let price_at = |yld: f64| -> f64 {
                if n == 1 {
                    let t1 = redemption + c;
                    let t2 = 1.0 + frac * (yld / freq_f);
                    t1 / t2 - c * accrued_frac
                } else {
                    let y = yld / freq_f;
                    let base = 1.0 + y;
                    if base <= 0.0 {
                        return f64::INFINITY;
                    }
                    let mut pv = 0.0;
                    if c != 0.0 {
                        for k in 1..=n {
                            let t = (k as f64 - 1.0) + frac;
                            pv += c / base.powf(t);
                        }
                    }
                    let red = redemption / base.powf((n as f64 - 1.0) + frac);
                    pv + red - c * accrued_frac
                }
            };

            if name == "PRICE" {
                let yld = num(args, 3)?;
                if yld < 0.0 {
                    return Err(ErrKind::Num);
                }
                return Ok(FValue::number(price_at(yld)));
            }

            // YIELD：N == 1 解析闭式解，N > 1 按单调性从 0.0 动态扩界二分求解
            let price = num(args, 3)?;
            if price <= 0.0 {
                return Err(ErrKind::Num);
            }
            if n == 1 {
                if bond_dsc <= 0.0 {
                    return Err(ErrKind::Num);
                }
                let dirty = price + c * accrued_frac;
                if dirty <= 0.0 {
                    return Err(ErrKind::Num);
                }
                let yld = ((redemption + c - dirty) / dirty) * (freq_f * e_len / bond_dsc);
                return Ok(FValue::number(yld));
            }
            let p0 = price_at(0.0);
            if !p0.is_finite() {
                return Err(ErrKind::Num);
            }
            if p0 == price {
                return Ok(FValue::number(0.0));
            }
            let (mut lo, mut hi);
            if p0 > price {
                lo = 0.0;
                hi = rate.max(0.05);
                loop {
                    let fh = price_at(hi) - price;
                    if fh.is_nan() {
                        return Err(ErrKind::Num);
                    }
                    if fh == 0.0 {
                        return Ok(FValue::number(hi));
                    }
                    if fh < 0.0 {
                        break;
                    }
                    if hi >= 1e9 {
                        return Err(ErrKind::Num);
                    }
                    lo = hi;
                    hi *= 2.0;
                }
            } else {
                hi = 0.0;
                let mut cur = 0.0f64;
                let mut step = 0.01f64;
                let mut bracketed = None;
                for _ in 0..200 {
                    let cand = if cur - step > -freq_f {
                        cur - step
                    } else {
                        0.5 * (cur - freq_f)
                    };
                    if cand <= -freq_f || cand == cur {
                        break;
                    }
                    let fc = price_at(cand) - price;
                    if fc.is_nan() {
                        return Err(ErrKind::Num);
                    }
                    if fc == 0.0 {
                        return Ok(FValue::number(cand));
                    }
                    if fc > 0.0 {
                        bracketed = Some(cand);
                        break;
                    }
                    hi = cand;
                    cur = cand;
                    step *= 2.0;
                }
                lo = bracketed.ok_or(ErrKind::Num)?;
            }
            for _ in 0..200 {
                let mid = 0.5 * (lo + hi);
                if mid == lo || mid == hi {
                    break;
                }
                let fm = price_at(mid) - price;
                if fm.is_nan() {
                    return Err(ErrKind::Num);
                }
                if fm == 0.0 || (fm.is_finite() && (hi - lo) <= 1e-14 * mid.abs().max(1.0)) {
                    return Ok(FValue::number(mid));
                }
                if fm > 0.0 {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            let mid = 0.5 * (lo + hi);
            let fm = price_at(mid) - price;
            if !fm.is_finite() || mid <= -freq_f {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(mid))
        }),
        "DISC" | "INTRATE" | "RECEIVED" | "PRICEDISC" | "YIELDDISC" => r(|| {
            let settlement = atp_date_num(sys, args, 0)?.floor();
            let maturity = atp_date_num(sys, args, 1)?.floor();
            let basis = basis_arg(args, 4, false)?;
            let amount = atp_num(args, 2)?;
            let quote = atp_num(args, 3)?;
            if settlement < 0.0 || settlement >= maturity || amount <= 0.0 || quote <= 0.0 {
                return Err(ErrKind::Num);
            }
            let years = super::functions::year_fraction_in(sys, settlement, maturity, basis)?;
            let result = match name {
                "DISC" => (quote - amount) / quote / years,
                "INTRATE" | "YIELDDISC" => (quote - amount) / amount / years,
                "RECEIVED" => {
                    let denom = 1.0 - quote * years;
                    if denom <= 0.0 {
                        return Err(ErrKind::Num);
                    }
                    amount / denom
                }
                _ => quote * (1.0 - amount * years), // PRICEDISC
            };
            Ok(FValue::number(result))
        }),
        "PRICEMAT" | "YIELDMAT" => r(|| {
            let settlement = atp_date_num(sys, args, 0)?.floor();
            let maturity = atp_date_num(sys, args, 1)?.floor();
            let issue = atp_date_num(sys, args, 2)?.floor();
            let rate = atp_num(args, 3)?;
            let basis = basis_arg(args, 5, false)?;
            if issue < 0.0 || maturity <= settlement || settlement <= issue || rate < 0.0 {
                return Err(ErrKind::Num);
            }
            // The same year length B applies to all three intervals. For
            // actual/actual Excel obtains B over the issue-to-settlement span.
            let a = super::functions::year_fraction_in(sys, issue, settlement, basis)?;
            let year_days = match basis {
                1 => (settlement - issue) / a,
                3 => 365.0,
                _ => 360.0,
            };
            let dim = bond_days(sys, issue, maturity, basis)? / year_days;
            let dsm = dim - a;
            if name == "PRICEMAT" {
                let yld = num(args, 4)?;
                if yld < 0.0 { return Err(ErrKind::Num); }
                let price = (100.0 + dim * rate * 100.0) / (1.0 + dsm * yld);
                Ok(FValue::number(price - a * rate * 100.0))
            } else {
                let price = num(args, 4)?;
                if price <= 0.0 { return Err(ErrKind::Num); }
                let num_ = (100.0 + dim * rate * 100.0) - (price + a * rate * 100.0);
                let den = price + a * rate * 100.0;
                if den == 0.0 {
                    return Err(ErrKind::Div0);
                }
                Ok(FValue::number(num_ / den / dsm))
            }
        }),

        // ============================ 正则（Excel 365 全可选参数）
        "REGEXTEST" => r(|| {
            let subject = text_cow(args, 0)?;
            let pattern = regex::compile(&text_cow(args, 1)?, regex_case_insensitive(args, 2)?)?;
            Ok(FValue::Bool(pattern.matches(&subject)?.next()?))
        }),
        "REGEXEXTRACT" => r(|| {
            let subject = text_cow(args, 0)?;
            let mode = regex_return_mode(args, 2)?;
            let pattern = regex::compile(&text_cow(args, 1)?, regex_case_insensitive(args, 3)?)?;
            let mut matches = pattern.matches(&subject)?;
            if !matches.next()? {
                return Err(ErrKind::Na);
            }
            let value = |s: &str| FValue::Text(crate::model::CellText::from_interned(s));
            let mut hits = Vec::new();
            // All matches spill down, the groups of one match spill to the right.
            match mode {
                0 => return Ok(value(matches.group(0)?)),
                1 => loop {
                    hits.push(value(matches.group(0)?));
                    if !matches.next()? {
                        break;
                    }
                },
                _ => {
                    let groups = matches.group_count();
                    if groups <= 1 {
                        return Err(ErrKind::Na);
                    }
                    for i in 1..groups {
                        hits.push(value(matches.group(i)?));
                    }
                }
            }
            if hits.len() == 1 {
                Ok(hits.pop().unwrap())
            } else {
                let (rows, cols) = if mode == 1 { (hits.len(), 1) } else { (1, hits.len()) };
                Ok(FValue::Array(Arc::new(super::value::Array::new(rows, cols, hits))))
            }
        }),
        "REGEXREPLACE" => r(|| {
            let subject_val = arg_ref(args, 0);
            let subject = value_text_cow(subject_val)?;
            let pattern = regex::compile(&text_cow(args, 1)?, regex_case_insensitive(args, 4)?)?;
            let replacement = text_cow(args, 2)?;
            let result = match pattern.matches(&subject)?.replace(&replacement, regex_option(args, 3)?)? {
                Some(replaced) => replaced,
                None => match subject_val {
                    FValue::Text(s) => crate::model::CellText::from(Arc::clone(s)),
                    _ => crate::model::CellText::from_interned(subject.as_ref()),
                },
            };
            Ok(FValue::Text(result))
        }),

        // ============================ DBCS 双字节文本函数（中文财务常用）
        "LENB" => r(|| {
            let n = super::ansi::byte_length(&arg(args, 0).cell_text()?);
            Ok(FValue::number(n as f64))
        }),
        "LEFTB" | "RIGHTB" => r(|| {
            let count_raw = opt_num(args, 1, 1.0)?;
            if !count_raw.is_finite() || count_raw < 0.0 { return Err(ErrKind::Value); }
            let count = count_raw.trunc() as usize;
            let text = arg(args, 0).cell_text()?;
            let positions = super::byte_text::ByteText::new(&text);
            Ok(FValue::Text(positions.edge(count, name == "RIGHTB")))
        }),
        "MIDB" | "REPLACEB" => r(|| {
            let text = arg(args, 0).cell_text()?;
            let at_raw = num(args, 1)?;
            let count_raw = num(args, 2)?;
            if !at_raw.is_finite() || at_raw < 1.0 || !count_raw.is_finite() || count_raw < 0.0 {
                return Err(ErrKind::Value);
            }
            let at = at_raw.trunc() as usize;
            let count = count_raw.trunc() as usize;
            let positions = super::byte_text::ByteText::new(&text);
            let start = at - 1;
            let result = if name == "MIDB" {
                positions.slice(start, count)
            } else {
                positions
                    .replace(start, count, &arg(args, 3).cell_text()?)
                    .ok_or(ErrKind::Value)?
            };
            Ok(FValue::Text(result))
        }),
        "FINDB" | "SEARCHB" => r(|| {
            let needle = arg(args, 0).cell_text()?;
            let hay = arg(args, 1).cell_text()?;
            let at = opt_num(args, 2, 1.0)?.trunc() as i64;
            if at < 1 { return Err(ErrKind::Value); }
            let positions = super::byte_text::ByteText::new(&hay);
            let found = positions.find(&needle, (at-1) as usize, name == "SEARCHB").ok_or(ErrKind::Value)?;
            Ok(FValue::number((found+1) as f64))
        }),

        // ============================ 中文数字转换（财务常用 NUMBERSTRING）
        "DATESTRING" => r(|| {
            if args.len() != 1 { return Err(ErrKind::Value); }
            let serial = date_num(sys, args, 0)?;
            let (year, month, day) = serial_to_date_in(sys, serial).ok_or(ErrKind::Value)?;
            if !(1..=9999).contains(&year) { return Err(ErrKind::Value); }
            Ok(FValue::Text(crate::model::CellText::from_interned_owned(format!(
                "{}年{}月{}日",
                format_cn_digits(year as u64),
                format_cn_number(month as u64, false, true),
                format_cn_number(day as u64, false, true)
            ))))
        }),
        "NUMBERSTRING" => r(|| {
            let n = num(args, 0)?;
            let kind = int_arg(args, 1)?;
            if n < 0.0 || !n.is_finite() {
                return Err(ErrKind::Num);
            }
            let s = number_string(n, kind)?;
            Ok(FValue::Text(crate::model::CellText::from_interned_owned(s)))
        }),

        // ============================ 债券应计利息 ACCRINT / ACCRINTM
        "ACCRINT" => r(|| {
            let issue = date_num(sys, args, 0)?.floor();
            let first_int = date_num(sys, args, 1)?.floor();
            let settlement = date_num(sys, args, 2)?.floor();
            let rate = num(args, 3)?;
            let par = match args.get(4) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_number()?,
                _ => 1000.0,
            };
            let freq = int_arg(args, 5)?;
            let basis = basis_arg(args, 6, false)?;
            let calc_method = match args.get(7) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_bool()?,
                _ => true,
            };
            if issue < 0.0
                || first_int < 0.0
                || settlement < 0.0
                || rate <= 0.0
                || par <= 0.0
                || !matches!(freq, 1 | 2 | 4)
                || issue >= settlement
            {
                return Err(ErrKind::Num);
            }
            let accrued = accrint_excel(
                sys,
                issue,
                first_int,
                settlement,
                rate,
                par,
                freq,
                basis,
                calc_method,
            )?;
            Ok(FValue::number(accrued))
        }),
        "ACCRINTM" => r(|| {
            let issue = date_num(sys, args, 0)?.floor();
            let settlement = date_num(sys, args, 1)?.floor();
            let rate = num(args, 2)?;
            let par = match args.get(3) {
                Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_number()?,
                _ => 1000.0,
            };
            let basis = basis_arg(args, 4, false)?;
            if rate <= 0.0 || par <= 0.0 || issue > settlement {
                return Err(ErrKind::Num);
            }
            let yf = super::functions::year_fraction_in(sys, issue, settlement, basis)?;
            Ok(FValue::number(par * rate * yf))
        }),

        // ============================ 国际化工作日
        "NETWORKDAYS.INTL" | "WORKDAY.INTL" => r(|| {
            let weekend_mask = |a: Option<&Arg>| -> Result<[bool; 7], ErrKind> {
                let mut m = [false; 7]; // 0=周一 .. 6=周日
                match a.map(|x| x.first()) {
                    None | Some(FValue::Empty) => {
                        m[5] = true;
                        m[6] = true;
                    }
                    Some(FValue::Number(n)) => {
                        let code = n as i32;
                        let idx: Vec<usize> = match code {
                            1 => vec![5, 6],
                            2 => vec![6, 0],
                            3 => vec![0, 1],
                            4 => vec![1, 2],
                            5 => vec![2, 3],
                            6 => vec![3, 4],
                            7 => vec![4, 5],
                            11 => vec![6],
                            12 => vec![0],
                            13 => vec![1],
                            14 => vec![2],
                            15 => vec![3],
                            16 => vec![4],
                            17 => vec![5],
                            _ => return Err(ErrKind::Num),
                        };
                        for i in idx {
                            m[i] = true;
                        }
                    }
                    Some(v) => {
                        let s = v.to_text().map_err(|_| ErrKind::Value)?;
                        let chars: Vec<char> = s.chars().collect();
                        if chars.len() != 7 {
                            return Err(ErrKind::Value);
                        }
                        for (i, c) in chars.iter().enumerate() {
                            if *c == '1' {
                                m[i] = true;
                            } else if *c != '0' {
                                return Err(ErrKind::Value);
                            }
                        }
                    }
                }
                Ok(m)
            };
            let holidays: Vec<i64> = match args.get(3) {
                Some(a) => {
                    let mut hs = Vec::new();
                    for v in a.slice() {
                        match v {
                            FValue::Empty => {}
                            FValue::Error(e) => return Err(*e),
                            _ => {
                                let hf = date_val(sys, v)?;
                                if !hf.is_finite() {
                                    return Err(ErrKind::Num);
                                }
                                hs.push(hf.floor() as i64);
                            }
                        }
                    }
                    hs
                }
                None => Vec::new(),
            };
            let m = weekend_mask(args.get(2))?;
            if name == "NETWORKDAYS.INTL" {
                let start = atp_date_num(sys, args, 0)?;
                let end = atp_date_num(sys, args, 1)?;
                super::functions::networkdays_core(sys, start, end, &m, &holidays).map(FValue::number)
            } else {
                let start = atp_date_num(sys, args, 0)?;
                let days = num(args, 1)?;
                super::functions::workday_core(sys, start, days, &m, &holidays).map(FValue::number)
            }
        }),

        // ============================ 不规则首/末期的债券
        "ODDFPRICE" | "ODDFYIELD" | "ODDLPRICE" | "ODDLYIELD" => r(|| {
            let settlement = atp_date_num(sys, args, 0)?.floor();
            let maturity = atp_date_num(sys, args, 1)?.floor();
            let anchor = atp_date_num(sys, args, 2)?.floor();
            let first = name.starts_with("ODDF");
            let index = if first { 4 } else { 3 };
            let rate = atp_num(args, index)?;
            let price_or_yield = atp_num(args, index + 1)?;
            let redemption = atp_num(args, index + 2)?;
            let freq = atp_int_arg(args, index + 3)?;
            let basis = basis_arg(args, index + 4, false)?;
            let pricing = name.ends_with("PRICE");
            if anchor < 0.0 || !(anchor < settlement && settlement < maturity) || !matches!(freq, 1 | 2 | 4)
                || rate < 0.0 || redemption <= 0.0
                || price_or_yield < 0.0 || (!pricing && price_or_yield == 0.0) {
                return Err(ErrKind::Num);
            }
            let coupon = 100.0 * rate / freq as f64;
            if !first {
                let (full, accrued, remaining) =
                    odd_last_periods(sys, anchor, settlement, maturity, freq, basis)?;
                let payment = redemption + coupon * full;
                let interest = coupon * accrued;
                let result = if pricing {
                    payment / (1.0 + price_or_yield * remaining / freq as f64) - interest
                } else {
                    (payment / (price_or_yield + interest) - 1.0) * freq as f64 / remaining
                };
                return Ok(FValue::number(result));
            }
            let first_coupon = atp_date_num(sys, args, 3)?.floor();
            if !(settlement < first_coupon && first_coupon < maturity) {
                return Err(ErrKind::Num);
            }
            let (regular_count, first_amount, accrued, first_time) =
                odd_first_periods(sys, anchor, settlement, first_coupon, maturity, freq, basis)?;
            let price = |yield_rate: f64| {
                let factor = 1.0 + yield_rate / freq as f64;
                // Start at maturity and discount backwards by whole coupons.
                let mut future = redemption;
                for _ in 0..regular_count {
                    future = (future + coupon) / factor;
                }
                (future + coupon * first_amount) / factor.powf(first_time) - coupon * accrued
            };
            if pricing {
                Ok(FValue::number(price(price_or_yield)))
            } else {
                let f = |y: f64| price(y) - price_or_yield;
                let df = |y: f64| {
                    let h = (1.0 + y.abs()) * 1e-6;
                    (price(y + h) - price(y - h)) / (2.0 * h)
                };
                solve_financial_root(f, df, rate).map(FValue::number)
            }
        }),

        // ============================ 贝塞尔函数
        "BESSELJ" | "BESSELI" | "BESSELK" | "BESSELY" => r(|| {
            let x = num(args, 0)?;
            let order = num(args, 1)?;
            if order < 0.0 || order > i32::MAX as f64 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(bessel::evaluate(name, x, order as u32)?))
        }),

        // ============================ FORECAST.ETS 家族
        "FORECAST.ETS" | "FORECAST.ETS.CONFINT" | "FORECAST.ETS.SEASONALITY" | "FORECAST.ETS.STAT" => r(|| {
            // FORECAST.ETS / CONFINT 是 (target, values, timeline)，
            // SEASONALITY / STAT 是 (values, timeline, ...)
            let (vals, times) = if matches!(name, "FORECAST.ETS" | "FORECAST.ETS.CONFINT") {
                let v_arg = args.get(1).ok_or(ErrKind::Value)?;
                let t_arg = args.get(2).ok_or(ErrKind::Value)?;
                extract_ets_series(v_arg, Some(t_arg))?
            } else {
                let v_arg = args.first().ok_or(ErrKind::Value)?;
                extract_ets_series(v_arg, args.get(1))?
            };
            if times.len() != vals.len() {
                return Err(ErrKind::Na);
            }
            if times.len() < 2 {
                return Err(ErrKind::Div0);
            }
            let option_offset = match name {
                "FORECAST.ETS.SEASONALITY" => 2,
                "FORECAST.ETS.CONFINT" => 5,
                _ => 4,
            };
            let completion = opt_num(args, option_offset, 1.0)?;
            let aggregation = opt_num(args, option_offset + 1, 1.0)?;
            if !matches!(completion, 0.0 | 1.0) || aggregation.fract() != 0.0
                || !(1.0..=7.0).contains(&aggregation) {
                return Err(ErrKind::Num);
            }
            let mut observations: Vec<_> = times.into_iter().zip(vals).collect();
            observations.sort_by(|a, b| a.0.total_cmp(&b.0));
            let (times, vals) = ets_aggregate(&mut observations, aggregation as u8);
            let mut gaps: Vec<_> = times.windows(2).map(|w| w[1] - w[0]).filter(|gap| *gap > 0.0).collect();
            if gaps.is_empty() {
                return Err(ErrKind::Num);
            }
            gaps.sort_by(f64::total_cmp);
            let season_arg = match name {
                "FORECAST.ETS.SEASONALITY" => 1.0,
                "FORECAST.ETS.CONFINT" => opt_num(args, 4, 1.0)?,
                _ => opt_num(args, 3, 1.0)?,
            };
            if season_arg.fract() != 0.0 || !(0.0..=8784.0).contains(&season_arg) {
                return Err(ErrKind::Num);
            }
            let step_statistic = name == "FORECAST.ETS.STAT" && num(args, 2)? == 8.0;
            let step = ets_timeline_step(&gaps, &times)?;
            if step_statistic {
                return Ok(FValue::number(step));
            }
            let calendar = ets_calendar_months(&times, &gaps);
            let span = times[times.len() - 1] - times[0];
            // Gaps in the same narrow interval band describe consecutive
            // samples. Accumulated jitter alone does not create a missing value.
            let varied = gaps[gaps.len() - 1] - gaps[0] >= 0.12 * gaps[0];
            let vals = if calendar.is_none() && varied && (span / step).round() > (times.len() - 1) as f64 {
                ets_complete_grid(&times, &vals, step, completion == 1.0)
            } else {
                vals
            };
            let period = if season_arg >= 2.0 {
                let requested = season_arg as usize;
                if requested < vals.len() * 7 / 10 {
                    requested
                } else {
                    1
                }
            } else if season_arg == 0.0 {
                1
            } else {
                detect_seasonality(&vals)
            };

            if name == "FORECAST.ETS.SEASONALITY" {
                // Internally a fit with one seasonal slot is nonseasonal.
                return Ok(FValue::number(if period == 1 { 0.0 } else { period as f64 }));
            }

            let fit = ets_fit(&vals, period)?;

            if name == "FORECAST.ETS" {
                let target = num(args, 0)?;
                if target < times[0] { return Err(ErrKind::Num); }
                let h = ets_horizon(sys, times[times.len() - 1], calendar, step, target);
                return Ok(FValue::number(ets_predict(&fit, period, h)));
            }

            if name == "FORECAST.ETS.CONFINT" {
                let target = num(args, 0)?;
                let conf = match args.get(3) {
                    Some(a) if !matches!(a, Arg::Val(FValue::Empty)) => a.first().to_number()?,
                    _ => 0.95,
                };
                let h = ets_horizon(sys, times[times.len() - 1], calendar, step, target);
                if !(0.0..1.0).contains(&conf) || h == 0.0 || h <= -1.0 {
                    return Err(ErrKind::Num);
                }
                if h < 0.0 { return Ok(FValue::number(0.0)); }
                let z = super::dist::norm_inv(0.5 + conf / 2.0);
                return Ok(FValue::number(z * fit.innovation_rmse * ets_forecast_variance(&fit, h).sqrt()));
            }

            // FORECAST.ETS.STAT
            let which = int_arg(args, 2)?;
            Ok(FValue::number(match which {
                1 => fit.alpha,
                2 => fit.beta,
                3 => fit.gamma,
                4 => fit.mase,
                5 => fit.smape,
                6 => fit.mae,
                7 => fit.rmse,
                _ => return Err(ErrKind::Num),
            }))
        }),
        _ => return None,
    };
    Some(v)
}

// ---------------------------------------------------------------- 工程：进制

fn to_radix(mut n: u64, radix: u32) -> String {
    if n == 0 {
        return "0".into();
    }
    let digits = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut out = Vec::new();
    while n > 0 {
        out.push(digits[(n % radix as u64) as usize]);
        n /= radix as u64;
    }
    out.reverse();
    String::from_utf8(out).unwrap()
}

fn from_radix(s: &str, radix: u32) -> Result<u64, ErrKind> {
    let mut v: u64 = 0;
    for c in s.trim().chars() {
        let d = c.to_digit(radix).ok_or(ErrKind::Num)?;
        v = v.checked_mul(radix as u64).and_then(|n| n.checked_add(d as u64)).ok_or(ErrKind::Num)?;
    }
    Ok(v)
}

fn engineering_number(value: &FValue) -> Result<f64, ErrKind> {
    match value {
        FValue::Bool(_) => Err(ErrKind::Value),
        _ => value.to_number(),
    }
}

fn base_convert(name: &str, args: &[Arg]) -> Result<FValue, ErrKind> {
    // Each engineering radix uses a signed ten-digit representation.
    let radix = |label| match label {
        "BIN" => Ok(2_u32),
        "OCT" => Ok(8),
        "DEC" => Ok(10),
        "HEX" => Ok(16),
        _ => Err(ErrKind::Name),
    };
    let (source, target) = name.split_once('2').ok_or(ErrKind::Name)?;
    let source = radix(source)?;
    let target = radix(target)?;
    let places = match args.get(1).map(Arg::first) {
        None | Some(FValue::Empty) => None,
        Some(value) => {
            let width = engineering_number(&value)?.trunc();
            if !(1.0..=10.0).contains(&width) {
                return Err(ErrKind::Num);
            }
            Some(width as usize)
        }
    };
    let input = arg(args, 0);
    let signed = if source == 10 {
        engineering_number(&input)?.trunc() as i64
    } else {
        if matches!(input, FValue::Bool(_)) { return Err(ErrKind::Value); }
        let digits = input.to_text()?;
        if digits.len() > 10 || digits.trim() != digits {
            return Err(ErrKind::Num);
        }
        let raw = from_radix(&digits, source)? as i64;
        let modulus = i64::from(source).pow(10);
        if raw >= modulus / 2 { raw - modulus } else { raw }
    };
    if target == 10 {
        return Ok(FValue::number(signed as f64));
    }
    let modulus = i64::from(target).pow(10);
    if !(-modulus / 2..modulus / 2).contains(&signed) {
        return Err(ErrKind::Num);
    }
    let digits = to_radix(signed.rem_euclid(modulus) as u64, target);
    if let Some(width) = places.filter(|_| signed >= 0) {
        if width < digits.len() {
            return Err(ErrKind::Num);
        }
        return Ok(FValue::Text(crate::model::CellText::from_interned_owned(format!(
            "{digits:0>width$}"
        ))));
    }
    Ok(FValue::Text(crate::model::CellText::from_interned_owned(digits)))
}

// ---------------------------------------------------------------- 复数

#[derive(Clone, Copy, Debug)]
struct Complex {
    re: f64,
    im: f64,
}

fn parse_complex(value: &FValue, suffix: &mut Option<char>) -> Result<Complex, ErrKind> {
    if matches!(value, FValue::Bool(_)) {
        return Err(ErrKind::Value);
    }
    if matches!(value, FValue::Empty) {
        return Ok(Complex { re: 0.0, im: 0.0 });
    }
    if let FValue::Number(re) = value {
        return Ok(Complex { re: *re, im: 0.0 });
    }
    let text = value.to_text()?;
    let text = text.trim();
    let number = |s: &str| {
        let s = s.trim();
        let (sign, magnitude) = if let Some(rest) = s.strip_prefix('-') {
            (-1.0, rest.trim_start())
        } else { (1.0, s.strip_prefix('+').unwrap_or(s).trim_start()) };
        if magnitude.starts_with(['+', '-']) { return Err(ErrKind::Num); }
        magnitude.parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| sign * v).ok_or(ErrKind::Num)
    };
    let Some(unit) = text.chars().last().filter(|&c| c == 'i' || c == 'j') else {
        return Ok(Complex { re: number(text)?, im: 0.0 });
    };
    let body = &text[..text.len() - 1];
    // A sign in an exponent belongs to that component, e.g. 1E-3-2E-4i.
    let split = body.as_bytes().windows(2).position(|pair| {
        !matches!(pair[0], b'e' | b'E') && matches!(pair[1], b'+' | b'-')
    });
    let (real, imag) = split.map_or(("0", body), |n| body.split_at(n + 1));
    let re = number(real)?;
    let im = match imag {
        "" | "+" => 1.0,
        "-" => -1.0,
        _ => number(imag)?,
    };
    if suffix.is_some_and(|prev| prev != unit) {
        return Err(ErrKind::Value);
    }
    *suffix = Some(unit);
    Ok(Complex { re, im })
}

fn fmt_complex(c: Complex, suffix: Option<char>) -> Result<FValue, ErrKind> {
    if !c.re.is_finite() || !c.im.is_finite() {
        return Err(ErrKind::Num);
    }
    // Excel emits up to 15 significant digits, choosing fixed notation when the
    // unsigned component fits in 21 characters (including its decimal point).
    let number = |n: f64| {
        if n == 0.0 { return "0".to_owned(); }
        let scientific = format!("{:.14e}", n.abs());
        let (mantissa, exp) = scientific.split_once('e').unwrap();
        let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
        let digits = mantissa.replace('.', "");
        let exponent: i32 = exp.parse().unwrap();
        let decimal = exponent + 1;
        let width = if decimal <= 0 { 2 - decimal + digits.len() as i32 }
            else if decimal < digits.len() as i32 { digits.len() as i32 + 1 } else { decimal };
        let mut result = if n < 0.0 { "-".to_owned() } else { String::new() };
        if width > 21 {
            result.push_str(&format!("{mantissa}E{exponent:+03}"));
        } else if decimal <= 0 {
            result.push_str("0.");
            result.extend(std::iter::repeat_n('0', (-decimal) as usize));
            result.push_str(&digits);
        } else if decimal as usize >= digits.len() {
            result.push_str(&digits);
            result.extend(std::iter::repeat_n('0', decimal as usize - digits.len()));
        } else {
            let (whole, fraction) = digits.split_at(decimal as usize);
            result.push_str(whole);
            result.push('.');
            result.push_str(fraction);
        }
        result
    };
    let mut text = if c.re != 0.0 || c.im == 0.0 { number(c.re) } else { String::new() };
    if c.im != 0.0 {
        if c.im < 0.0 { text.push('-'); } else if !text.is_empty() { text.push('+'); }
        if c.im.abs() != 1.0 { text.push_str(&number(c.im.abs())); }
        text.push(suffix.unwrap_or('i'));
    }
    Ok(FValue::Text(crate::model::CellText::from_interned_owned(text)))
}

// Excel's engineering functions reduce angles against the 64-bit-significand
// approximation of pi used by extended precision arithmetic. Its residual at
// the coordinate axes is visible in the 15-digit complex result string.
fn complex_polar(radius: f64, angle: f64) -> Result<Complex, ErrKind> {
    use std::f64::consts::FRAC_PI_2;
    if angle.abs() >= (1u32 << 27) as f64 || !angle.is_finite() {
        return Err(ErrKind::Num);
    }
    let quadrant = (angle / FRAC_PI_2).round_ties_even();
    let high = (-quadrant).mul_add(FRAC_PI_2, angle);
    // Extended pi/2 has significand 0xc90fdaa22168c235. Its trailing
    // 0x235 bits are lost when represented by binary64 FRAC_PI_2.
    const FRAC_PI_2_TAIL: f64 = 0x235 as f64 / (1u64 << 63) as f64;
    let low = -quadrant * FRAC_PI_2_TAIL;
    let x = high + low;
    let tail = (high - x) + low;

    // Taylor series on [-pi/4, pi/4]. Compensate the leading cosine terms
    // and the reduction tail before rounding each component to binary64.
    let z = x * x;
    let sin_coefficients = [
        -1.0 / 121645100408832000.0, 1.0 / 355687428096000.0,
        -1.0 / 1307674368000.0, 1.0 / 6227020800.0, -1.0 / 39916800.0,
        1.0 / 362880.0, -1.0 / 5040.0, 1.0 / 120.0, -1.0 / 6.0,
    ];
    let cos_coefficients = [
        1.0 / 2432902008176640000.0, -1.0 / 6402373705728000.0,
        1.0 / 20922789888000.0, -1.0 / 87178291200.0, 1.0 / 479001600.0,
        -1.0 / 3628800.0, 1.0 / 40320.0, -1.0 / 720.0, 1.0 / 24.0,
    ];
    let sine = sin_coefficients.into_iter().fold(0.0_f64, |v, c| v.mul_add(z, c));
    let cosine = cos_coefficients.into_iter().fold(0.0_f64, |v, c| v.mul_add(z, c));
    let leading = 1.0 - 0.5 * z;
    let remainder = ((1.0 - leading) - 0.5 * z) - 0.5 * x.mul_add(x, -z);
    let cos = leading + ((z * z).mul_add(cosine, remainder) - x * tail);
    let sin = x + (x * z).mul_add(sine, tail * cos);
    let (re, im) = match (quadrant as i32).rem_euclid(4) {
        0 => (cos, sin),
        1 => (-sin, cos),
        2 => (-cos, -sin),
        _ => (sin, -cos),
    };
    // Excel flushes subnormal numeric results before assembling the text.
    let scale = |v: f64| {
        let product = radius * v;
        if product.is_subnormal() { 0.0 } else { product }
    };
    Ok(Complex { re: scale(re), im: scale(im) })
}

fn complex_radius_power(radius: f64, exponent: f64) -> f64 {
    if exponent.abs() == 0.5 {
        let root = radius.sqrt();
        return if exponent < 0.0 { root.recip() } else { root };
    }
    if exponent.fract() != 0.0 {
        return (exponent * radius.ln()).exp();
    }
    if exponent.abs() >= u64::MAX as f64 {
        return radius.powf(exponent);
    }
    // At a binary64 midpoint, rounding to the extended 64-bit significand
    // first can change the binary64 product. Exponentiation by squaring
    // amplifies that one-bit difference even for ordinary inputs.
    let multiply = |a: f64, b: f64| {
        let product = a * b;
        if product.is_normal() && product.to_bits() & 1 != 0 {
            let residual = a.mul_add(b, -product);
            let adjacent = if residual < 0.0 { product.next_down() } else { product.next_up() };
            let half_ulp = (product - adjacent).abs() * 0.5;
            if half_ulp.is_normal() && residual.abs() >= half_ulp * (1.0 - 1.0 / 2048.0) {
                return adjacent;
            }
        }
        product
    };
    let mut n = exponent.abs() as u64;
    let mut base = radius;
    let mut power = 1.0;
    while n > 0 {
        if n & 1 != 0 { power = multiply(power, base); }
        n >>= 1;
        if n != 0 { base = multiply(base, base); }
    }
    if exponent < 0.0 { power.recip() } else { power }
}

fn complex_fn(name: &str, args: &[Arg]) -> Result<FValue, ErrKind> {
    let mut suffix = None;
    let mut get = |i: usize| parse_complex(&arg(args, i), &mut suffix);
    let out = match name {
        "COMPLEX" => {
            suffix = match text(args, 2)?.as_str() {
                "" | "i" => Some('i'),
                "j" => Some('j'),
                _ => return Err(ErrKind::Value),
            };
            let re = engineering_number(&arg(args, 0))?;
            let im = engineering_number(&arg(args, 1))?;
            fmt_complex(Complex { re, im }, suffix)?
        }
        "IMREAL" => FValue::number(get(0)?.re),
        "IMAGINARY" => FValue::number(get(0)?.im),
        "IMABS" => {
            let c = get(0)?;
            FValue::number(c.re.hypot(c.im))
        }
        "IMARGUMENT" => {
            let c = get(0)?;
            if c.re == 0.0 && c.im == 0.0 {
                return Err(ErrKind::Div0);
            }
            FValue::number(c.im.atan2(c.re))
        }
        "IMCONJUGATE" => {
            let c = get(0)?;
            fmt_complex(Complex { re: c.re, im: -c.im }, suffix)?
        }
        "IMADD" | "IMSUB" | "IMMUL" | "IMDIV" => {
            let a = get(0)?;
            let b = get(1)?;
            let r = match name {
                "IMADD" => Complex { re: a.re + b.re, im: a.im + b.im },
                "IMSUB" => Complex { re: a.re - b.re, im: a.im - b.im },
                "IMMUL" => Complex {
                    re: a.re * b.re - a.im * b.im,
                    im: a.re * b.im + a.im * b.re,
                },
                _ => {
                    if b.re == 0.0 && b.im == 0.0 {
                        return Err(ErrKind::Num);
                    }
                    // Smith's scaled complex division avoids intermediate squaring overflow/underflow.
                    let (ar, ai, br, bi) = if b.re.abs().max(b.im.abs()) > f64::MAX * 0.25 {
                        (a.re * 0.5, a.im * 0.5, b.re * 0.5, b.im * 0.5)
                    } else {
                        (a.re, a.im, b.re, b.im)
                    };
                    if br.abs() >= bi.abs() {
                        let r = bi / br;
                        let d = br + bi * r;
                        Complex {
                            re: (ar + ai * r) / d,
                            im: (ai - ar * r) / d,
                        }
                    } else {
                        let r = br / bi;
                        let d = bi + br * r;
                        Complex {
                            re: (ar * r + ai) / d,
                            im: (ai * r - ar) / d,
                        }
                    }
                }
            };
            fmt_complex(r, suffix)?
        }
        "IMPOWER" => {
            let a = get(0)?;
            let n = engineering_number(&arg(args, 1))?;
            let r = a.re.hypot(a.im);
            if r == 0.0 && n <= 0.0 {
                return Err(ErrKind::Num);
            }
            let theta = a.im.atan2(a.re);
            fmt_complex(complex_polar(complex_radius_power(r, n), n * theta)?, suffix)?
        }
        "IMSQRT" => {
            let a = get(0)?;
            let r = a.re.hypot(a.im).sqrt();
            let theta = a.im.atan2(a.re) / 2.0;
            fmt_complex(complex_polar(r, theta)?, suffix)?
        }
        "IMEXP" => {
            let a = get(0)?;
            let e = a.re.exp();
            fmt_complex(Complex { re: e * a.im.cos(), im: e * a.im.sin() }, suffix)?
        }
        "IMLN" | "IMLOG10" | "IMLOG2" => {
            let a = get(0)?;
            let r = a.re.hypot(a.im);
            if r == 0.0 {
                return Err(ErrKind::Num);
            }
            let base = match name {
                "IMLOG10" => 10f64.ln(),
                "IMLOG2" => 2f64.ln(),
                _ => 1.0,
            };
            fmt_complex(Complex {
                re: r.ln() / base,
                im: a.im.atan2(a.re) / base,
            }, suffix)?
        }
        "IMSIN" | "IMCOS" | "IMTAN" => {
            let a = get(0)?;
            let r = if name == "IMSIN" {
                Complex {
                    re: a.re.sin() * a.im.cosh(),
                    im: a.re.cos() * a.im.sinh(),
                }
            } else if name == "IMCOS" {
                Complex {
                    re: a.re.cos() * a.im.cosh(),
                    im: -a.re.sin() * a.im.sinh(),
                }
            } else {
                let cx = a.re.cos();
                let sy = a.im.sinh();
                let d = cx * cx + sy * sy;
                if d == 0.0 {
                    return Err(ErrKind::Num);
                }
                Complex {
                    re: (a.re.sin() * cx) / d,
                    im: (sy * a.im.cosh()) / d,
                }
            };
            fmt_complex(r, suffix)?
        }
        "IMSUM" | "IMPRODUCT" => {
            let mut acc = if name == "IMSUM" {
                Complex { re: 0.0, im: 0.0 }
            } else {
                Complex { re: 1.0, im: 0.0 }
            };
            for a in args.iter() {
                for v in a.slice() {
                    let c = parse_complex(v, &mut suffix)?;
                    acc = if name == "IMSUM" {
                        Complex { re: acc.re + c.re, im: acc.im + c.im }
                    } else {
                        Complex {
                            re: acc.re * c.re - acc.im * c.im,
                            im: acc.re * c.im + acc.im * c.re,
                        }
                    };
                }
            }
            fmt_complex(acc, suffix)?
        }
        _ => return Err(ErrKind::Name),
    };
    Ok(out)
}

trait RoundTo {
    fn round_to(self, digits: i32) -> f64;
}

impl RoundTo for f64 {
    fn round_to(self, digits: i32) -> f64 {
        let f = 10f64.powi(digits);
        (self * f).round() / f
    }
}

// ---------------------------------------------------------------- 数据库函数

/// Pre-compiled database criteria matcher hoisted above the row loop in `database_fn` and
/// `try_eval_db_with_formula_criteria` so `Crit::parse` / wildcard pattern strings are built ONCE.
pub(super) enum CompiledDbMatcher {
    Always,
    EmptyOnly,
    NonEmpty,
    Crit(super::functions::Crit),
    PrefixWild(String),
    Bool(bool),
    Error(ErrKind),
}

impl CompiledDbMatcher {
    pub(super) fn compile(cond: &FValue) -> Self {
        match cond {
            FValue::Empty => Self::Always,
            FValue::Text(s) => {
                if s.is_empty() {
                    return Self::Always;
                }
                if s.as_ref() == "=" {
                    return Self::EmptyOnly;
                }
                if s.as_ref() == "<>" {
                    return Self::NonEmpty;
                }
                if s.starts_with("<>")
                    || s.starts_with("<=")
                    || s.starts_with(">=")
                    || s.starts_with('=')
                    || s.starts_with('<')
                    || s.starts_with('>')
                    || s.trim().parse::<f64>().is_ok_and(|x| x.is_finite())
                    || s.eq_ignore_ascii_case("TRUE")
                    || s.eq_ignore_ascii_case("FALSE")
                {
                    return Self::Crit(super::functions::Crit::parse(s));
                }
                let trailing_tildes = s.chars().rev().take_while(|&c| c == '~').count();
                let mut pat = if trailing_tildes % 2 == 1 {
                    format!("{s}~*")
                } else {
                    format!("{s}*")
                };
                if pat.contains('Σ') {
                    pat = pat.to_lowercase();
                }
                Self::PrefixWild(pat)
            }
            FValue::Bool(b) => Self::Bool(*b),
            FValue::Error(e) => Self::Error(*e),
            other => Self::Crit(super::functions::Crit::parse(&other.display())),
        }
    }

    #[inline]
    pub(super) fn matches(&self, target: &FValue) -> bool {
        match self {
            Self::Always => true,
            Self::EmptyOnly => matches!(target, FValue::Empty),
            Self::NonEmpty => !matches!(target, FValue::Empty),
            Self::Crit(c) => c.matches(target),
            Self::PrefixWild(pat) => match target {
                FValue::Text(ts) => super::functions::wildcard_match_ci(pat, ts),
                _ => false,
            },
            Self::Bool(b) => matches!(target, FValue::Bool(tb) if tb == b),
            Self::Error(e) => matches!(target, FValue::Error(te) if te == e),
        }
    }
}

/// Excel 数据库条件匹配：
/// - 带前导比较符（`=`、`<>`、`<=`、`>=`、`<`、`>`）：按精确/比较规则匹配（如 `"=Ap"` 仅精确匹配 `"Ap"`）；
/// - 纯文本条件（非数值、非布尔）：大小写不敏感前缀匹配（如 `"Ap"` 匹配 `"Apple"`）；
/// - 数值/布尔/错误：精确匹配。
#[allow(dead_code)]
pub(super) fn match_db_criteria(target: &FValue, cond: &FValue) -> bool {
    CompiledDbMatcher::compile(cond).matches(target)
}

pub fn is_database_function(name: &str) -> bool {
    matches!(
        name,
        "DSUM" | "DAVERAGE" | "DCOUNT" | "DCOUNTA" | "DGET" | "DMAX" | "DMIN" | "DPRODUCT"
            | "DSTDEV" | "DSTDEVP" | "DVAR" | "DVARP"
    )
}

fn database_fn(name: &str, args: &[Arg]) -> Result<FValue, ErrKind> {
    let db = args.first().ok_or(ErrKind::Value)?;
    let (rows, cols) = range_dims(db);
    if rows == 0 || cols == 0 {
        return Err(ErrKind::Value);
    }
    let field_idx: Option<usize> = match args.get(1) {
        None | Some(Arg::Val(FValue::Empty)) if matches!(name, "DCOUNT" | "DCOUNTA") => None,
        _ => match &arg(args, 1) {
            FValue::Error(e) => return Err(*e),
            FValue::Number(n) => {
                if !n.is_finite() {
                    return Err(ErrKind::Value);
                }
                let k = n.trunc() as i64;
                if k < 1 || (k as usize) > cols {
                    return Err(ErrKind::Value);
                }
                Some((k - 1) as usize)
            }
            FValue::Text(s) => {
                let mut found = None;
                for c in 0..cols {
                    if range_get(db, 0, c).display().eq_ignore_ascii_case(s) {
                        found = Some(c);
                        break;
                    }
                }
                Some(found.ok_or(ErrKind::Value)?)
            }
            _ => return Err(ErrKind::Value),
        },
    };
    let crit = args.get(2).ok_or(ErrKind::Value)?;
    let (crows, ccols) = range_dims(crit);
    if crows < 2 || ccols == 0 {
        return Err(ErrKind::Value);
    }

    // 条件表头对应的数据库列
    let mut crit_cols: Vec<(usize, usize)> = Vec::new(); // (crit_col, db_col)
    for cc in 0..ccols {
        let header = range_get(crit, 0, cc).display();
        for dc in 0..cols {
            if range_get(db, 0, dc).display().eq_ignore_ascii_case(&header) {
                crit_cols.push((cc, dc));
                break;
            }
        }
    }
    if crit_cols.is_empty() {
        return Err(ErrKind::Value);
    }

    // Hoist criteria compilation above the row loop so `Crit::parse` & wildcard patterns run ONCE.
    let compiled_rows: Vec<Vec<(usize, CompiledDbMatcher)>> = (1..crows)
        .map(|cr| {
            let mut row_preds = Vec::with_capacity(crit_cols.len());
            for &(cc, dc) in &crit_cols {
                let cond = range_get(crit, cr, cc);
                if matches!(cond, FValue::Empty) {
                    continue;
                }
                row_preds.push((dc, CompiledDbMatcher::compile(&cond)));
            }
            row_preds
        })
        .collect();

    let row_matches = |r: usize| -> bool {
        // 条件行之间是 OR，同一行内是 AND
        for row_preds in &compiled_rows {
            let mut all = true;
            for (dc, matcher) in row_preds {
                let target = range_get(db, r, *dc);
                if !matcher.matches(&target) {
                    all = false;
                    break;
                }
            }
            if all {
                return true;
            }
        }
        false
    };

    let mut matched_rows = 0usize;
    let mut vals: Vec<FValue> = Vec::new();
    for r in 1..rows {
        if row_matches(r) {
            matched_rows += 1;
            if let Some(fi) = field_idx {
                vals.push(range_get(db, r, fi));
            }
        }
    }

    database_result(name, field_idx, matched_rows, &vals)
}

// 整列数据库的尾部空行可被折叠，省略字段时计数和 DGET 的唯一性仍须按匹配行数判定。
pub(super) fn database_result(
    name: &str,
    field_idx: Option<usize>,
    matched_rows: usize,
    vals: &[FValue],
) -> Result<FValue, ErrKind> {
    match name {
        "DCOUNT" => Ok(FValue::number(if field_idx.is_none() {
            matched_rows as f64
        } else {
            vals.iter().filter(|v| matches!(v, FValue::Number(_))).count() as f64
        })),
        "DCOUNTA" => Ok(FValue::number(if field_idx.is_none() {
            matched_rows as f64
        } else {
            vals.iter().filter(|v| !matches!(v, FValue::Empty)).count() as f64
        })),
        "DGET" => match matched_rows {
            0 => Err(ErrKind::Value),
            1 => Ok(vals.first().cloned().unwrap_or(FValue::Empty)),
            _ => Err(ErrKind::Num),
        },
        _ => {
            let mut nums = Vec::with_capacity(vals.len());
            for v in vals {
                match v {
                    FValue::Error(e) => return Err(*e),
                    FValue::Number(n) => nums.push(*n),
                    _ => {}
                }
            }
            let out = match name {
                "DSUM" => nums.iter().sum(),
                "DPRODUCT" => {
                    if nums.is_empty() || nums.contains(&0.0) {
                        0.0
                    } else {
                        nums.iter().product()
                    }
                }
                "DAVERAGE" => {
                    if nums.is_empty() {
                        return Err(ErrKind::Div0);
                    }
                    nums.iter().sum::<f64>() / nums.len() as f64
                }
                "DMAX" => nums.iter().copied().reduce(f64::max).unwrap_or(0.0),
                "DMIN" => nums.iter().copied().reduce(f64::min).unwrap_or(0.0),
                "DSTDEV" | "DSTDEVP" | "DVAR" | "DVARP" => {
                    let sample = name == "DSTDEV" || name == "DVAR";
                    let sd = super::functions::std_dev(&nums, sample)?;
                    if name == "DVAR" || name == "DVARP" {
                        sd * sd
                    } else {
                        sd
                    }
                }
                _ => return Err(ErrKind::Name),
            };
            Ok(FValue::number(out))
        }
    }
}



/// ISO 8601 周数（基于连续公历日序计算）
fn iso_week_from_days(days: i64) -> u32 {
    // 1970-01-01 (days = 0) 为周四；映射到 ISO 星期 1=周一 .. 7=周日
    let iso_wd = (days + 3).rem_euclid(7) + 1;
    let thursday = days + (4 - iso_wd);
    let (ty, _, _) = super::functions::civil_from_days(thursday);
    let jan1 = super::functions::days_from_civil(ty, 1, 1);
    ((thursday - jan1) / 7 + 1) as u32
}


/// 票息框架：返回 (上一票息日, 结算日, 下一票息日, 剩余票息次数)
/// 从到期日按 12/freq 个月往前推，若到期日为月末则保持月末（Excel EOM 规则）。
fn coupon_frame(sys: DateSystem, settlement: f64, maturity: f64, freq: i64) -> Result<(f64, f64, f64, usize), ErrKind> {
    if !matches!(freq, 1 | 2 | 4) {
        return Err(ErrKind::Num);
    }
    let step = 12 / freq;
    let (my, mm, md) = serial_to_date_in(sys, maturity).ok_or(ErrKind::Num)?;
    let is_eom = md == days_in_month(my, mm);
    let at = |j: u32| -> Option<f64> {
        let (y, m, d) = shift_months_eom(my, mm, md, -(j as i64) * step, is_eom);
        date_to_serial_in(sys, y, m, d)
    };
    // 票息日随时间递减，找到第一个不晚于结算日的下标 jp
    let mut jp: u32 = 0;
    loop {
        let d = at(jp).ok_or(ErrKind::Num)?;
        if d <= settlement {
            break;
        }
        jp += 1;
        if jp > 2000 {
            return Err(ErrKind::Num);
        }
    }
    if jp == 0 {
        return Err(ErrKind::Num);
    }
    let pcd = at(jp).ok_or(ErrKind::Num)?;
    let ncd = at(jp - 1).ok_or(ErrKind::Num)?;
    if ncd <= pcd {
        return Err(ErrKind::Num);
    }
    Ok((pcd, settlement, ncd, jp as usize))
}

/// 按 `basis ∈ 0..=4` 计算票息期天数：返回 `(pcd, ncd, N, E, A, DSC)`。
fn coupon_days(
    sys: DateSystem,
    settlement: f64,
    maturity: f64,
    freq: i64,
    basis: i32,
) -> Result<(f64, f64, usize, f64, f64, f64), ErrKind> {
    let (pcd, s, ncd, n) = coupon_frame(sys, settlement, maturity, freq)?;
    if pcd < 0.0 {
        return Err(ErrKind::Num);
    }
    coupon_days_from_frame(sys, pcd, s, ncd, n, freq, basis)
}

fn coupon_days_from_frame(
    sys: DateSystem,
    pcd: f64,
    s: f64,
    ncd: f64,
    n: usize,
    freq: i64,
    basis: i32,
) -> Result<(f64, f64, usize, f64, f64, f64), ErrKind> {
    let freq_f = freq as f64;
    let (e_len, a_days, dsc) = match basis {
        0 => {
            let e = 360.0 / freq_f;
            let a = days360_count(sys, pcd, s, false)? as f64;
            let d = (e - a).max(0.0);
            (e, a, d)
        }
        1 => {
            let e = ncd - pcd;
            let a = s - pcd;
            let d = ncd - s;
            (e, a, d)
        }
        2 => {
            let e = 360.0 / freq_f;
            let a = s - pcd;
            let d = ncd - s;
            (e, a, d)
        }
        3 => {
            let e = 365.0 / freq_f;
            let a = s - pcd;
            let d = ncd - s;
            (e, a, d)
        }
        4 => {
            let e = 360.0 / freq_f;
            let a = days360_count(sys, pcd, s, true)? as f64;
            let d = (e - a).max(0.0);
            (e, a, d)
        }
        _ => return Err(ErrKind::Num),
    };
    Ok((pcd, ncd, n, e_len, a_days, dsc))
}



/// 按月偏移（正数向后、负数向前），若原日期是月末则保持月末（Excel 债券准付息日规则）
fn shift_months_eom(y: i32, m: u32, d: u32, delta_months: i64, eom: bool) -> (i32, u32, u32) {
    let total = (y as i64) * 12 + (m as i64 - 1) + delta_months;
    let ny = total.div_euclid(12) as i32;
    let nm = (total.rem_euclid(12) + 1) as u32;
    let maxd = days_in_month(ny, nm);
    let nd = if eom { maxd } else { d.min(maxd) };
    (ny, nm, nd)
}

/// 按 Excel / ODFF 准付息期（quasi-coupon period）规范计算 ACCRINT：
/// `par * (rate / freq) * sum(A_i / NL_i)`。
/// - `calc_method == false && settlement > first_int` 时仅从 `first_int` 计息至 `settlement`；
/// - 否则从 `issue` 计息至 `settlement`（按以 `first_int` 为锚点的准付息期分段累计）。
#[allow(clippy::too_many_arguments)]
fn accrint_excel(
    sys: DateSystem,
    issue: f64,
    first_int: f64,
    settlement: f64,
    rate: f64,
    par: f64,
    freq: i64,
    basis: i32,
    calc_method: bool,
) -> Result<f64, ErrKind> {
    let start = if !calc_method && settlement > first_int {
        first_int
    } else {
        issue
    };
    if start >= settlement {
        return Ok(0.0);
    }
    let step = (12 / freq) as i64;
    let (fy, fm, fd) = serial_to_date_in(sys, first_int).ok_or(ErrKind::Num)?;
    let is_eom = fd == days_in_month(fy, fm);
    let quasi_date = |k: i64| -> Result<f64, ErrKind> {
        let (y, m, d) = shift_months_eom(fy, fm, fd, k * step, is_eom);
        date_to_serial_in(sys, y, m, d).ok_or(ErrKind::Num)
    };

    // 找到包含 `start` 的准付息期下标 k，满足 quasi_date(k) <= start < quasi_date(k + 1)
    let mut k: i64 = 0;
    if start < first_int {
        while quasi_date(k)? > start {
            k -= 1;
            if k < -4000 {
                return Err(ErrKind::Num);
            }
        }
    } else {
        while quasi_date(k + 1)? <= start {
            k += 1;
            if k > 4000 {
                return Err(ErrKind::Num);
            }
        }
    }

    let freq_f = freq as f64;
    let mut sum_ratio = 0.0;
    let mut steps = 0usize;
    loop {
        let p_start = quasi_date(k)?;
        let p_end = quasi_date(k + 1)?;
        if p_end <= p_start {
            return Err(ErrKind::Num);
        }
        let seg_start = start.max(p_start);
        let seg_end = settlement.min(p_end);
        if seg_end > seg_start {
            let (a_days, nl_days) = match basis {
                0 | 4 => {
                    // US 30/360 (0) 或 Euro 30/360 (4)：直接复用 year_fraction_in 的 30/360 天数口径
                    let days = super::functions::year_fraction_in(sys, seg_start, seg_end, basis)? * 360.0;
                    (days, 360.0 / freq_f)
                }
                1 => (seg_end - seg_start, p_end - p_start),
                2 => (seg_end - seg_start, 360.0 / freq_f),
                3 => (seg_end - seg_start, 365.0 / freq_f),
                _ => return Err(ErrKind::Num),
            };
            if nl_days > 0.0 {
                sum_ratio += a_days / nl_days;
            }
        }
        if p_end >= settlement {
            break;
        }
        k += 1;
        steps += 1;
        if steps > 4000 {
            return Err(ErrKind::Num);
        }
    }
    Ok(par * (rate / freq_f) * sum_ratio)
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
    }
}


// ---------------------------------------------------------------- 不规则票息

fn bond_days(sys: DateSystem, from: f64, to: f64, basis: i32) -> Result<f64, ErrKind> {
    if to <= from { return Ok(0.0); }
    match basis {
        0 | 4 => Ok(days360_count(sys, from, to, basis == 4)? as f64),
        1..=3 => Ok(to - from),
        _ => Err(ErrKind::Num),
    }
}

// Total coupon, accrued coupon and settlement-to-maturity discount periods,
// measured against each quasi-coupon period from the last interest date.
fn odd_last_periods(
    sys: DateSystem, last: f64, settlement: f64, maturity: f64, freq: i64, basis: i32,
) -> Result<(f64, f64, f64), ErrKind> {
    let (y, m, d) = serial_to_date_in(sys, last).ok_or(ErrKind::Num)?;
    let is_eom = d == days_in_month(y, m);
    let (py, pm, pd) = shift_months_eom(y, m, d, -(12 / freq), is_eom);
    if date_to_serial_in(sys, py, pm, pd).is_none_or(|s| s < 0.0) {
        return Err(ErrKind::Num);
    }
    let freq_f = freq as f64;
    let mut previous = last;
    let (mut full, mut accrued, mut remaining) = (0.0, 0.0, 0.0);
    let mut index = 0;
    while previous < maturity {
        index += 1;
        let (ny, nm, nd) = shift_months_eom(y, m, d, index * (12 / freq), false);
        let next = date_to_serial_in(sys, ny, nm, nd).ok_or(ErrKind::Num)?;
        let end = next.min(maturity);
        let length = match basis {
            2 => 360.0 / freq_f,
            3 => 365.0 / freq_f,
            _ => bond_days(sys, previous, next, basis)?,
        };
        full += bond_days(sys, previous, end, basis)? / length;
        accrued += bond_days(sys, previous, end.min(settlement), basis)? / length;
        remaining += bond_days(sys, previous.max(settlement), end, basis)? / length;
        previous = next;
    }
    Ok((full, accrued, remaining))
}

#[allow(clippy::too_many_arguments)]
fn odd_first_periods(
    sys: DateSystem, issue: f64, settlement: f64, first: f64,
    maturity: f64, freq: i64, basis: i32,
) -> Result<(usize, f64, f64, f64), ErrKind> {
    let (prior, _, _, regular_count) = coupon_frame(sys, first, maturity, freq)?;
    if prior != first { return Err(ErrKind::Num); }
    let (_, _, time_periods, length, _, dsc) = coupon_days(sys, settlement, first, freq, basis)?;
    let first_days = bond_days(sys, issue, first, basis)?;
    if first_days == length {
        // Excel's odd-first-period function rejects this exact boundary.
        return Err(ErrKind::Num);
    }
    if first_days < length {
        return Ok((regular_count, first_days / length,
            bond_days(sys, issue, settlement, basis)? / length,
            bond_days(sys, settlement, first, basis)? / length));
    }
    // Complete quasi-periods following the earliest one earn one coupon
    // apiece even under actual/360 or actual/365.
    let (_, next, count, issue_length, _, _) = coupon_days(sys, issue, first, freq, basis)?;
    let full = (count - 1) as f64 + bond_days(sys, issue, next, basis)? / issue_length;
    let accrued = accrint_excel(sys, issue, first, settlement, freq as f64, 1.0, freq, basis, true)?;
    let time = (time_periods - 1) as f64 + dsc / length;
    Ok((regular_count, full, accrued, time))
}



// ---------------------------------------------------------------- ETS

/// Pair `values` and optional `timeline` element-by-element while preserving row alignment:
/// - Propagates cell errors immediately.
/// - Returns `#N/A` on mismatched `(rows, cols)` shapes.
/// - Skips `(Empty, valid finite time)` so `ets_complete_grid` fills missing observations per
///   `data_completion`, and skips `(Empty, Empty)`.
/// - Rejects `(valid value, Empty)` and any text/boolean entries with `#VALUE!`.
pub(super) fn extract_ets_series(
    v_arg: &Arg,
    t_arg: Option<&Arg>,
) -> Result<(Vec<f64>, Vec<f64>), ErrKind> {
    if let Some(e) = scalar_error(v_arg) {
        return Err(e);
    }
    if let Some(ta) = t_arg
        && let Some(e) = scalar_error(ta)
    {
        return Err(e);
    }
    match t_arg {
        Some(ta) => {
            if range_dims(v_arg) != range_dims(ta) {
                return Err(ErrKind::Na);
            }
            let vs = v_arg.slice();
            let ts = ta.slice();
            let mut vals = Vec::with_capacity(vs.len());
            let mut times = Vec::with_capacity(ts.len());
            for (v, t) in vs.iter().zip(ts.iter()) {
                match (v, t) {
                    (FValue::Error(e), _) | (_, FValue::Error(e)) => return Err(*e),
                    (FValue::Empty, FValue::Empty) => {}
                    (FValue::Empty, FValue::Number(tn)) => {
                        if !tn.is_finite() {
                            return Err(ErrKind::Num);
                        }
                    }
                    (FValue::Number(vn), FValue::Number(tn)) => {
                        if !vn.is_finite() || !tn.is_finite() {
                            return Err(ErrKind::Num);
                        }
                        vals.push(*vn);
                        times.push(*tn);
                    }
                    _ => return Err(ErrKind::Value),
                }
            }
            Ok((vals, times))
        }
        None => {
            let vs = v_arg.slice();
            let mut vals = Vec::with_capacity(vs.len());
            let mut times = Vec::with_capacity(vs.len());
            for (i, v) in vs.iter().enumerate() {
                match v {
                    FValue::Error(e) => return Err(*e),
                    FValue::Empty => {}
                    FValue::Number(vn) => {
                        if !vn.is_finite() {
                            return Err(ErrKind::Num);
                        }
                        vals.push(*vn);
                        times.push((i + 1) as f64);
                    }
                    _ => return Err(ErrKind::Value),
                }
            }
            Ok((vals, times))
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct EtsFit {
    alpha: f64,
    beta: f64,
    gamma: f64,
    level: f64,
    trend: f64,
    season: Vec<f64>,
    mae: f64,
    rmse: f64,
    innovation_rmse: f64,
    mase: f64,
    smape: f64,
    n: usize,
}

fn ets_aggregate(observations: &mut [(f64, f64)], aggregation: u8) -> (Vec<f64>, Vec<f64>) {
    let mut times = Vec::with_capacity(observations.len());
    let mut values = Vec::with_capacity(observations.len());
    for group in observations.chunk_by_mut(|a, b| a.0 == b.0) {
        times.push(group[0].0);
        let count = group.len() as f64;
        let value = match aggregation {
            2 | 3 => count,
            4 => group.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max),
            5 => {
                group.sort_by(|a, b| a.1.total_cmp(&b.1));
                let mid = group.len() / 2;
                if group.len() % 2 == 1 { group[mid].1 } else { group[mid - 1].1 * 0.5 + group[mid].1 * 0.5 }
            }
            6 => group.iter().map(|p| p.1).fold(f64::INFINITY, f64::min),
            7 => group.iter().map(|p| p.1).sum(),
            _ => group.iter().map(|p| p.1).sum::<f64>() / count,
        };
        values.push(value);
    }
    (times, values)
}

fn ets_complete_grid(times: &[f64], values: &[f64], step: f64, interpolate: bool) -> Vec<f64> {
    let mut filled = vec![values[0]];
    // Measure offsets from the first observation. Rounding each individual
    // gap would discard accumulated drift and miss genuine empty slots.
    let mut previous = 0;
    for (&time, pair) in times[1..].iter().zip(values.windows(2)) {
        let position = (((time - times[0]) / step).round() as usize).max(previous + 1);
        let slots = position - previous;
        previous = position;
        for j in 1..slots {
            let weight = j as f64 / slots as f64;
            filled.push(if interpolate { (1.0 - weight) * pair[0] + weight * pair[1] } else { 0.0 });
        }
        filled.push(pair[1]);
    }
    filled
}

fn ets_forecast_variance(fit: &EtsFit, h: f64) -> f64 {
    // Each new innovation acts on all later levels and trends, and returns
    // to its own seasonal phase. Interpolate variance for fractional steps.
    let variance = |periods: f64| {
        if periods == 0.0 { return 0.0; }
        let k = periods - 1.0;
        let a = fit.alpha;
        let b = fit.beta;
        let mut total = 1.0 + k * (a * a + (k + 1.0) * b * (a + (2.0 * k + 1.0) * b / 6.0));
        let m = fit.season.len() as f64;
        if m > 1.0 {
            let cycles = (k / m).floor();
            let g = fit.gamma;
            total += cycles * g * (g + 2.0 * a + b * m * (cycles + 1.0));
        }
        total
    };
    let lower = h.floor();
    let frac = h - lower;
    let base = variance(lower);
    if frac == 0.0 { base } else { base + frac * (variance(lower + 1.0) - base) }
}

mod ets_step;
use ets_step::ets_timeline_step;

#[cfg(test)]
pub(crate) static ETS_FIT_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[derive(Clone, Debug)]
pub(super) struct CachedEtsModel {
    pub(super) first_time: f64,
    pub(super) last_time: f64,
    pub(super) step: f64,
    pub(super) calendar: Option<i32>,
    pub(super) period: usize,
    pub(super) fit: Option<EtsFit>,
}

/// Iterative in-place radix-2 Cooley-Tukey FFT/IFFT over `(re, im)` arrays of power-of-2 length.
/// Checks `check_abort` at each butterfly stage so large transforms cancel promptly.
fn fft_in_place(
    re: &mut [f64],
    im: &mut [f64],
    inverse: bool,
    check_abort: &mut dyn FnMut() -> bool,
) -> bool {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let sign = if inverse { 1.0 } else { -1.0 };
    let mut len = 2usize;
    while len <= n {
        if check_abort() {
            return false;
        }
        let half = len >> 1;
        let ang = sign * std::f64::consts::TAU / len as f64;
        let (w_sin, w_cos) = ang.sin_cos();
        let mut i = 0usize;
        while i < n {
            let (mut wr, mut wi) = (1.0f64, 0.0f64);
            for k in 0..half {
                let u_r = re[i + k];
                let u_i = im[i + k];
                let v_r = re[i + k + half] * wr - im[i + k + half] * wi;
                let v_i = re[i + k + half] * wi + im[i + k + half] * wr;
                re[i + k] = u_r + v_r;
                im[i + k] = u_i + v_i;
                re[i + k + half] = u_r - v_r;
                im[i + k + half] = u_i - v_i;
                let nwr = wr * w_cos - wi * w_sin;
                let nwi = wr * w_sin + wi * w_cos;
                wr = nwr;
                wi = nwi;
            }
            i += len;
        }
        len <<= 1;
    }
    if inverse {
        let inv_n = 1.0 / n as f64;
        for k in 0..n {
            re[k] *= inv_n;
            im[k] *= inv_n;
        }
    }
    true
}

fn detect_seasonality(vals: &[f64]) -> usize {
    detect_seasonality_cancellable(vals, &mut || false).unwrap_or(1)
}

pub(super) fn detect_seasonality_cancellable(
    vals: &[f64],
    check_abort: &mut dyn FnMut() -> bool,
) -> Option<usize> {
    let n = vals.len();
    if n < 5 {
        return Some(1);
    }
    if check_abort() {
        return None;
    }
    // Normalize before removing the linear trend. The period is invariant to
    // the units of the observations and the mean square of the residuals can
    // otherwise underflow for a perfectly periodic, low-amplitude series.
    let (min, max) = vals.iter().fold((f64::INFINITY, f64::NEG_INFINITY),
        |(min, max), &y| (min.min(y), max.max(y)));
    if min == max { return Some(1); }
    let span = max - min;
    let mut dev: Vec<_> = vals.iter().map(|&y| if span.is_finite() {
        (y - min) / span
    } else {
        (y * 0.5 - min * 0.5) / (max * 0.5 - min * 0.5)
    }).collect();
    let mx = (n - 1) as f64 / 2.0;
    let my = dev.iter().sum::<f64>() / n as f64;
    let mut num = 0.0;
    let mut den = 0.0;
    for (i, &y) in dev.iter().enumerate() {
        let x = i as f64 - mx;
        num += x * (y - my);
        den += x * x;
    }
    let slope = num / den;
    for (i, y) in dev.iter_mut().enumerate() {
        *y -= my + slope * (i as f64 - mx);
    }
    let total: f64 = dev.iter().map(|d| d * d).sum();
    if total <= n as f64 * (8.0 * f64::EPSILON).powi(2) {
        return Some(1);
    }
    // For short histories the native detector resolves a period from the
    // strongest Fourier bin. At ten observations the first and last samples
    // enter the raised-cosine taper with weight 1/2.
    if n <= 10 {
        if n == 10 {
            dev[0] *= 0.5;
            dev[n - 1] *= 0.5;
        }
        let (mut peak, mut runner_up, mut frequency) = (0.0, 0.0, 1);
        for k in 1..=n / 2 {
            let angle = std::f64::consts::TAU * k as f64 / n as f64;
            let (mut re, mut im) = (0.0, 0.0);
            for (j, &v) in dev.iter().enumerate() {
                let (sin, cos) = (angle * j as f64).sin_cos();
                re += v * cos;
                im += v * sin;
            }
            let power = re * re + im * im;
            if power > peak {
                runner_up = peak;
                peak = power;
                frequency = k;
            } else if power > runner_up {
                runner_up = power;
            }
        }
        // Round the period to the nearest integer, breaking half ties down.
        let p = (2 * n + frequency - 1) / (2 * frequency);
        return Some(if 5 * p <= 2 * n && peak > runner_up * (2.0 - 3.0 / n as f64) { p } else { 1 });
    }
    // A period needs at least two and a half observed cycles. Check both
    // neighbors of the last admissible lag to distinguish a peak from a slope.
    let max_lag = (n * 2 / 5).min(8784);
    let acf_direct = |lag: usize| -> f64 {
        let mut acc = 0.0;
        for i in 0..(n - lag) {
            acc += dev[i] * dev[i + lag];
        }
        acc / total
    };
    // Fast direct check for common short lags (2..=32) so daily/weekly/monthly/24h cycles
    // return in O(N) without even allocating an FFT buffer.
    let direct_limit = if max_lag <= 64 { max_lag } else { 32 };
    let (mut left, mut peak) = (acf_direct(1), acf_direct(2));
    for lag in 2..=direct_limit {
        if (lag & 3) == 0 && check_abort() {
            return None;
        }
        let right = acf_direct(lag + 1);
        if peak > 0.3 && peak >= left && peak > right {
            return Some(lag);
        }
        (left, peak) = (peak, right);
    }
    if direct_limit >= max_lag {
        return Some(1);
    }
    // O(N log N) Wiener-Khinchin autocorrelation via zero-padded radix-2 FFT for remaining lags!
    let fft_len = (2 * n).next_power_of_two();
    let mut re = vec![0.0f64; fft_len];
    let mut im = vec![0.0f64; fft_len];
    re[..n].copy_from_slice(&dev);
    if !fft_in_place(&mut re, &mut im, false, check_abort) {
        return None;
    }
    for k in 0..fft_len {
        re[k] = re[k] * re[k] + im[k] * im[k];
        im[k] = 0.0;
    }
    if !fft_in_place(&mut re, &mut im, true, check_abort) {
        return None;
    }
    let inv_total = 1.0 / total;
    for lag in (direct_limit + 1)..=max_lag {
        let p_est = re[lag] * inv_total;
        if p_est > 0.2999 {
            let l_est = re[lag - 1] * inv_total;
            let r_est = re[lag + 1] * inv_total;
            if p_est + 1e-6 >= l_est && p_est + 1e-6 >= r_est {
                // Exact direct verification on the 3-point stencil preserves bit-exact parity.
                let l_ex = acf_direct(lag - 1);
                let p_ex = acf_direct(lag);
                let r_ex = acf_direct(lag + 1);
                if p_ex > 0.3 && p_ex >= l_ex && p_ex > r_ex {
                    return Some(lag);
                }
            }
        }
    }
    Some(1)
}

mod ets_model;
use ets_model::{ets_fit, ets_fit_cancellable};

/// Build & fit an ETS model (or seasonality-only summary when `need_fit == false`) with periodic
/// cancellation checks, suitable for cross-cell caching in `SharedCalcCaches`.
pub(super) fn fit_ets_model_cancellable(
    vals_in: Vec<f64>,
    times_in: Vec<f64>,
    season_arg: f64,
    completion: f64,
    aggregation: f64,
    need_fit: bool,
    check_abort: &mut dyn FnMut() -> bool,
) -> Result<CachedEtsModel, ErrKind> {
    if times_in.len() != vals_in.len() {
        return Err(ErrKind::Na);
    }
    if times_in.len() < 2 {
        return Err(ErrKind::Div0);
    }
    if !matches!(completion, 0.0 | 1.0)
        || aggregation.fract() != 0.0
        || !(1.0..=7.0).contains(&aggregation)
    {
        return Err(ErrKind::Num);
    }
    if season_arg.fract() != 0.0 || !(0.0..=8784.0).contains(&season_arg) {
        return Err(ErrKind::Num);
    }
    let mut observations: Vec<_> = times_in.into_iter().zip(vals_in).collect();
    observations.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (times, vals) = ets_aggregate(&mut observations, aggregation as u8);
    let mut gaps: Vec<_> = times
        .windows(2)
        .map(|w| w[1] - w[0])
        .filter(|gap| *gap > 0.0)
        .collect();
    if gaps.is_empty() {
        return Err(ErrKind::Num);
    }
    gaps.sort_by(f64::total_cmp);
    let step = ets_timeline_step(&gaps, &times)?;
    let calendar = ets_calendar_months(&times, &gaps);
    let span = times[times.len() - 1] - times[0];
    let varied = gaps[gaps.len() - 1] - gaps[0] >= 0.12 * gaps[0];
    let vals = if calendar.is_none() && varied && (span / step).round() > (times.len() - 1) as f64 {
        ets_complete_grid(&times, &vals, step, completion == 1.0)
    } else {
        vals
    };
    let period = if season_arg >= 2.0 {
        let requested = season_arg as usize;
        if requested < vals.len() * 7 / 10 {
            requested
        } else {
            1
        }
    } else if season_arg == 0.0 {
        1
    } else {
        detect_seasonality_cancellable(&vals, check_abort).ok_or(ErrKind::Value)?
    };
    let fit = if need_fit {
        #[cfg(test)]
        ETS_FIT_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(ets_fit_cancellable(&vals, period, check_abort)?)
    } else {
        None
    };
    Ok(CachedEtsModel {
        first_time: times[0],
        last_time: times[times.len() - 1],
        step,
        calendar,
        period,
        fit,
    })
}

pub(super) fn eval_ets_from_model(
    sys: crate::model::DateSystem,
    name: &str,
    model: &CachedEtsModel,
    target: Option<f64>,
    conf_or_which: Option<f64>,
) -> Result<FValue, ErrKind> {
    if name == "FORECAST.ETS.SEASONALITY" {
        return Ok(FValue::number(if model.period == 1 {
            0.0
        } else {
            model.period as f64
        }));
    }
    if name == "FORECAST.ETS.STAT" && conf_or_which == Some(8.0) {
        return Ok(FValue::number(model.step));
    }
    let fit = model.fit.as_ref().ok_or(ErrKind::Value)?;
    if name == "FORECAST.ETS" {
        let t = target.ok_or(ErrKind::Value)?;
        if t < model.first_time {
            return Err(ErrKind::Num);
        }
        let h = ets_horizon(sys, model.last_time, model.calendar, model.step, t);
        return Ok(FValue::number(ets_predict(fit, model.period, h)));
    }
    if name == "FORECAST.ETS.CONFINT" {
        let t = target.ok_or(ErrKind::Value)?;
        let conf = conf_or_which.unwrap_or(0.95);
        let h = ets_horizon(sys, model.last_time, model.calendar, model.step, t);
        if !(0.0..1.0).contains(&conf) || h == 0.0 || h <= -1.0 {
            return Err(ErrKind::Num);
        }
        if h < 0.0 {
            return Ok(FValue::number(0.0));
        }
        let z = super::dist::norm_inv(0.5 + conf / 2.0);
        return Ok(FValue::number(
            z * fit.innovation_rmse * ets_forecast_variance(fit, h).sqrt(),
        ));
    }
    let which = conf_or_which.ok_or(ErrKind::Value)?.trunc() as i64;
    Ok(FValue::number(match which {
        1 => fit.alpha,
        2 => fit.beta,
        3 => fit.gamma,
        4 => fit.mase,
        5 => fit.smape,
        6 => fit.mae,
        7 => fit.rmse,
        _ => return Err(ErrKind::Num),
    }))
}

/// Calendar forecasts advance from the final observation. STAT(8) still
/// reports a physical interval in days, including on a calendar axis.
fn ets_calendar_months(times: &[f64], gaps: &[f64]) -> Option<i32> {
    if times[0] < 0.0 { return None; }
    let step = 0.5 * gaps[(gaps.len() - 1) / 2] + 0.5 * gaps[gaps.len() / 2];
    let (min, max) = (gaps[0], gaps[gaps.len() - 1]);
    let years = (step / 365.25).round() as i32;
    let months = if (1..=100).contains(&years) && {
        let expected = (365.25 * years as f64).floor();
        let tol = (2 + years.ilog2()) as f64;
        (step - expected).abs() <= tol
            && (min - expected).abs() <= tol
            && (max - expected).abs() <= tol
    } {
        12 * years
    } else {
        let n = times.len();
        // Repeated identical day counts stop identifying a monthly/quarterly
        // calendar once there is sufficient history to distinguish the two.
        if min == max {
            if n <= 4 && (30.0..=31.0).contains(&step) { 1 }
            else if (n <= 3 && (90.0..=92.0).contains(&step))
                || (n == 4 && step > 90.5 && step <= 92.0) { 3 }
            else if n <= 3 && (181.5..=184.5).contains(&step) { 6 }
            else { return None; }
        } else if (28.0..=31.0).contains(&min) && max <= 32.0 && (30.0..=31.0).contains(&step) { 1 }
        else if min >= 88.0 && max <= 93.0 && (90.0..=92.0).contains(&step) { 3 }
        else if min >= 180.0 && max <= 185.0 && (181.5..=184.5).contains(&step) { 6 }
        else { return None; }
    };
    Some(months)
}

fn ets_calendar_horizon(sys: DateSystem, last: f64, target: f64, months: i32) -> Option<f64> {
    let (y, m, d) = serial_to_date_in(sys, last)?;
    let (target_year, target_month, _) = serial_to_date_in(sys, target)?;
    let origin_month = y * 12 + m as i32 - 1;
    // Excel constructs each anniversary from a calendar time at whole-second
    // resolution. The requested target keeps its original fractional day.
    let time_of_day = (last.fract() * 86_400.0).round() / 86_400.0;
    // Preserve the day offset including rollovers, such as leap day to March 1.
    let anniversary = |periods| {
        let month: i32 = origin_month + periods * months;
        date_to_serial_in(sys, month.div_euclid(12), (month.rem_euclid(12) + 1) as u32, 1)
            .map(|month_start| month_start + (d - 1) as f64 + time_of_day)
    };
    let mut periods = (target_year * 12 + target_month as i32 - 1 - origin_month).div_euclid(months);
    let mut lower = anniversary(periods)?;
    if target < lower {
        periods -= 1;
        lower = anniversary(periods)?;
    }
    let upper = anniversary(periods + 1)?;
    Some(periods as f64 + (target - lower) / (upper - lower))
}

fn ets_horizon(sys: DateSystem, last: f64, calendar: Option<i32>, step: f64, target: f64) -> f64 {
    if let Some(h) = calendar.and_then(|m| ets_calendar_horizon(sys, last, target, m)) { return h; }
    let h = (target - last) / step;
    // Numeric timelines recognize targets within one thousandth of a period
    // as grid points. Calendar intervals interpolate their exact day offsets.
    let whole = h.round();
    if (h - whole).abs() < 0.001 { whole } else { h }
}

fn ets_predict(fit: &EtsFit, period: usize, h: f64) -> f64 {
    let s = if period > 1 {
        // Historical fractions extend the next seasonal segment backwards from
        // the integer horizon nearest zero, using the same slope as its forecast.
        let whole = h.trunc();
        let phase = (whole % period as f64) as i64;
        let index = ((fit.n % period) as i64 - 1 + phase).rem_euclid(period as i64) as usize;
        let fraction = h - whole;
        fit.season[index] * (1.0 - fraction) + fit.season[(index + 1) % period] * fraction
    } else {
        0.0
    };
    fit.level + h * fit.trend + s
}

// ---------------------------------------------------------------- 回归辅助

fn pearson(x: &[f64], y: &[f64]) -> Result<f64, ErrKind> {
    let n = x.len().min(y.len());
    if n < 2 {
        return Err(ErrKind::Div0);
    }
    let mx = x[..n].iter().sum::<f64>() / n as f64;
    let my = y[..n].iter().sum::<f64>() / n as f64;
    let mut num = 0.0;
    let mut dx = 0.0;
    let mut dy = 0.0;
    for i in 0..n {
        num += (x[i] - mx) * (y[i] - my);
        dx += (x[i] - mx).powi(2);
        dy += (y[i] - my).powi(2);
    }
    if dx == 0.0 || dy == 0.0 {
        return Err(ErrKind::Div0);
    }
    Ok(num / (dx.sqrt() * dy.sqrt()))
}

fn linfit(x: &[f64], y: &[f64]) -> Result<(f64, f64), ErrKind> {
    let n = x.len().min(y.len());
    if n < 2 {
        return Err(ErrKind::Div0);
    }
    let mx = x[..n].iter().sum::<f64>() / n as f64;
    let my = y[..n].iter().sum::<f64>() / n as f64;
    let mut num = 0.0;
    let mut den = 0.0;
    for i in 0..n {
        num += (x[i] - mx) * (y[i] - my);
        den += (x[i] - mx).powi(2);
    }
    if den == 0.0 {
        return Err(ErrKind::Div0);
    }
    let m = num / den;
    Ok((m, my - m * mx))
}

// ---------------------------------------------------------------- 单位换算

fn unit_prefix(prefix: &str, binary_allowed: bool) -> Option<f64> {
    if binary_allowed && let Some(p) = prefix.strip_suffix('i') {
        let power = match p {
            "k" => 1, "M" => 2, "G" => 3, "T" => 4, "P" => 5, "E" => 6, "Z" => 7, "Y" => 8,
            _ => return None,
        };
        return Some(1024_f64.powi(power));
    }
    let power = match prefix {
        "" => 0, "Y" => 24, "Z" => 21, "E" => 18, "P" => 15, "T" => 12, "G" => 9, "M" => 6,
        "k" => 3, "h" => 2, "da" | "e" => 1, "d" => -1, "c" => -2, "m" => -3, "u" => -6,
        "n" => -9, "p" => -12, "f" => -15, "a" => -18, "z" => -21, "y" => -24,
        _ => return None,
    };
    Some(10_f64.powi(power))
}

fn convert_unit(v: f64, from: &str, to: &str) -> Result<FValue, ErrKind> {
    let temp = |u: &str| -> Option<char> {
        match u {
            "C" | "cel" => Some('C'),
            "F" | "fah" => Some('F'),
            "K" | "kel" => Some('K'),
            _ => None,
        }
    };
    if let (Some(a), Some(b)) = (temp(from), temp(to)) {
        if a == b { return Ok(FValue::number(v)); }
        let celsius = match a {
            'C' => v,
            'F' => (v - 32.0) * 5.0 / 9.0,
            _ => v - 273.15,
        };
        return Ok(FValue::number(match b {
            'C' => celsius,
            'F' => celsius * 9.0 / 5.0 + 32.0,
            _ => celsius + 273.15,
        }));
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Dim {
        Length,
        Mass,
        Time,
        Volume,
        Area,
        Information,
    }
    let ratio = |u: &str| -> Option<(Dim, f64)> {
        Some(match u {
            "m" => (Dim::Length, 1.0),
            "mi" => (Dim::Length, 1609.344),
            "yd" => (Dim::Length, 0.9144),
            "ft" => (Dim::Length, 0.3048),
            "in" => (Dim::Length, 0.0254),
            "Nmi" => (Dim::Length, 1852.0),
            "g" => (Dim::Mass, 0.001),
            "lbm" => (Dim::Mass, 0.45359237),
            "ozm" => (Dim::Mass, 0.028349523125),
            "ton" => (Dim::Mass, 907.18474),
            "sec" | "s" => (Dim::Time, 1.0),
            "min" | "mn" => (Dim::Time, 60.0),
            "hr" => (Dim::Time, 3600.0),
            "day" | "d" => (Dim::Time, 86400.0),
            "yr" => (Dim::Time, 31_557_600.0),
            "l" | "L" => (Dim::Volume, 1.0),
            "gal" => (Dim::Volume, 3.785411784),
            "qt" => (Dim::Volume, 0.946352946),
            "pt" => (Dim::Volume, 0.473176473),
            "cup" => (Dim::Volume, 0.2365882365),
            "tsp" => (Dim::Volume, 0.00492892159),
            "tbs" => (Dim::Volume, 0.0147867648),
            "m2" => (Dim::Area, 1.0),
            "ha" => (Dim::Area, 10_000.0),
            "ft2" => (Dim::Area, 0.09290304),
            "in2" => (Dim::Area, 0.00064516),
            _ => {
                let units = [("byte", Dim::Information, 8.0, 1), ("bit", Dim::Information, 1.0, 1),
                    ("sec", Dim::Time, 1.0, 1), ("s", Dim::Time, 1.0, 1),
                    ("m2", Dim::Area, 1.0, 2), ("m^2", Dim::Area, 1.0, 2),
                    ("m", Dim::Length, 1.0, 1), ("g", Dim::Mass, 0.001, 1),
                    ("l", Dim::Volume, 1.0, 1), ("L", Dim::Volume, 1.0, 1)];
                return units.iter().find_map(|&(unit, dim, factor, power)| {
                    let prefix = u.strip_suffix(unit)?;
                    Some((dim, factor * unit_prefix(prefix, dim == Dim::Information)?.powi(power)))
                });
            }
        })
    };
    match (ratio(from), ratio(to)) {
        (Some((da, a)), Some((db, b))) if da == db => Ok(FValue::number(v * (a / b))),
        _ => Err(ErrKind::Na),
    }
}

/// 财务收益率求根（IRR / XIRR / RATE）：调用方须先按现金流幅值归一化 `f`/`df`，
/// 先从 `guess` 出发跑 Newton-Raphson，不收敛时在分段区间内搜索变号区间并二分，无根则返回 `#NUM!`。
fn solve_financial_root(f: impl Fn(f64) -> f64, df: impl Fn(f64) -> f64, guess: f64) -> Result<f64, ErrKind> {
    let mut x = if guess.is_finite() && guess > -0.9999 { guess } else { 0.1 };
    for _ in 0..100 {
        let fx = f(x);
        if fx.is_finite() && fx.abs() < 1e-12 {
            return Ok(x);
        }
        let d = df(x);
        if !fx.is_finite() || !d.is_finite() || d.abs() < 1e-15 {
            break;
        }
        let next = x - fx / d;
        if !next.is_finite() || next <= -0.999999 || next > 1e6 {
            break;
        }
        if (next - x).abs() < 1e-13 * (1.0 + x.abs()) {
            if f(next).abs() < 1e-7 {
                return Ok(next);
            }
            break;
        }
        x = next;
    }
    // 扫描分段网格寻找变号区间再二分
    const GRID: &[f64] = &[
        -0.9999, -0.999, -0.99, -0.95, -0.9, -0.75, -0.5, -0.25, -0.1, -0.05, 0.0,
        0.05, 0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 50.0, 100.0, 1000.0, 10000.0,
    ];
    for w in GRID.windows(2) {
        let (mut a, mut b) = (w[0], w[1]);
        let (mut fa, fb) = (f(a), f(b));
        if !fa.is_finite() || !fb.is_finite() {
            continue;
        }
        if fa.abs() < 1e-12 {
            return Ok(a);
        }
        if fb.abs() < 1e-12 {
            return Ok(b);
        }
        if fa * fb < 0.0 {
            for _ in 0..120 {
                let mid = 0.5 * (a + b);
                let fm = f(mid);
                if !fm.is_finite() {
                    break;
                }
                if fm.abs() < 1e-12 || (b - a).abs() < 1e-14 * (1.0 + mid.abs()) {
                    return Ok(mid);
                }
                if fa * fm <= 0.0 {
                    b = mid;
                } else {
                    a = mid;
                    fa = fm;
                }
            }
            let mid = 0.5 * (a + b);
            if f(mid).abs() < 1e-6 {
                return Ok(mid);
            }
        }
    }
    Err(ErrKind::Num)
}

// ---------------------------------------------------------------- 罗马数字

fn to_roman_form(mut n: usize, form: usize) -> String {
    const TABLE: &[(usize, &str, usize)] = &[
        (1000, "M", 0),
        (999, "IM", 4),
        (995, "VM", 3),
        (990, "XM", 2),
        (950, "LM", 1),
        (900, "CM", 0),
        (500, "D", 0),
        (499, "ID", 4),
        (495, "VD", 3),
        (490, "XD", 2),
        (450, "LD", 1),
        (400, "CD", 0),
        (100, "C", 0),
        (99, "IC", 2),
        (95, "VC", 1),
        (90, "XC", 0),
        (50, "L", 0),
        (49, "IL", 2),
        (45, "VL", 1),
        (40, "XL", 0),
        (10, "X", 0),
        (9, "IX", 0),
        (5, "V", 0),
        (4, "IV", 0),
        (1, "I", 0),
    ];
    let mut out = String::new();
    for &(v, s, min_form) in TABLE {
        if form < min_form {
            continue;
        }
        while n >= v {
            out.push_str(s);
            n -= v;
        }
    }
    out
}

fn from_roman(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return Some(0);
    }
    let (neg, body) = if let Some(rest) = t.strip_prefix('-') {
        if rest.is_empty() {
            return None;
        }
        (true, rest)
    } else {
        (false, t)
    };
    let val = |c: char| -> Option<i64> {
        Some(match c.to_ascii_uppercase() {
            'I' => 1,
            'V' => 5,
            'X' => 10,
            'L' => 50,
            'C' => 100,
            'D' => 500,
            'M' => 1000,
            _ => return None,
        })
    };
    let chars: Vec<char> = body.chars().collect();
    let mut total = 0;
    let mut prev = 0;
    for c in chars.iter().rev() {
        let v = val(*c)?;
        if v < prev {
            total -= v;
        } else {
            total += v;
            prev = v;
        }
    }
    Some(if neg { -total } else { total })
}

// ---------------------------------------------------------------- Gap #6 辅助：多分隔符 / 多元 OLS / DBCS / 中文数字

fn find_delim_occurrence(
    text: &[u16], delims: &[Vec<u16>], ignore_case: bool, instance: i64,
) -> (u64, Option<(usize, usize)>) {
    let reverse = instance < 0;
    let mut starts = 0..text.len();
    let mut count = 0;
    while let Some(start) = if reverse { starts.next_back() } else { starts.next() } {
        let rest = &text[start..];
        let length = delims.iter().filter_map(|d| {
            let candidate = rest.get(..d.len())?;
            (candidate == d || (ignore_case && delimiter_equal_ci(candidate, d))).then_some(d.len())
        }).max();
        let Some(length) = length else { continue };
        count += 1;
        if count == instance.unsigned_abs() {
            return (count, Some((start, start + length)));
        }
        if reverse {
            starts.end = (start + 1).saturating_sub(length);
        } else {
            starts.start = start + length;
        }
    }
    (count, None)
}

fn delimiter_equal_ci(left: &[u16], right: &[u16]) -> bool {
    // Decode valid surrogate pairs for case mapping, but match a lone
    // surrogate only to that same code unit. It is distinct from U+FFFD.
    let mut text = char::decode_utf16(left.iter().copied());
    for pattern in char::decode_utf16(right.iter().copied()) {
        match (text.next(), pattern) {
            (Some(Ok(a)), Ok(b)) if a.to_lowercase().eq(b.to_lowercase()) => (),
            (Some(Err(a)), Err(b)) if a.unpaired_surrogate() == b.unpaired_surrogate() => (),
            _ => return false,
        }
    }
    text.next().is_none()
}

fn number_string(n: f64, kind: i64) -> Result<String, ErrKind> {
    if !(1..=3).contains(&kind) {
        return Err(ErrKind::Num);
    }
    let rounded = super::functions::round_sig15(n).round();
    if rounded < 1e16 {
        let iv = rounded as u64;
        return Ok(match kind {
            1 if iv == 0 => "○".to_string(),
            3 => format_cn_digits(iv),
            _ => format_cn_number(iv, kind == 2, false),
        });
    }
    // Excel uses at most 15 significant decimal digits. Above 9999 兆
    // the prefix is read digit by digit, without further magnitude units.
    let scientific = format!("{n:.14e}");
    let (head, exponent) = scientific.split_once('e').ok_or(ErrKind::Num)?;
    let len = exponent.parse::<usize>().map_err(|_| ErrKind::Num)? + 1;
    let mut digits = head.replace('.', "");
    digits.extend(std::iter::repeat_n('0', len.saturating_sub(digits.len())));
    let alphabet: Vec<_> = match kind {
        1 => "零一二三四五六七八九",
        2 => "零壹贰叁肆伍陆柒捌玖",
        _ => "〇一二三四五六七八九",
    }.chars().collect();
    let (prefix, rest) = digits.split_at(if kind == 3 { digits.len() } else { digits.len() - 12 });
    let mut out: String = prefix.bytes().map(|b| alphabet[(b-b'0') as usize]).collect();
    if !rest.is_empty() {
        out.push('兆');
        let tail: u64 = rest.parse().map_err(|_| ErrKind::Num)?;
        if tail != 0 {
            if rest.starts_with('0') {
                out.push('零');
            }
            out.push_str(&format_cn_number(tail, kind == 2, false));
        }
    }
    Ok(out)
}

fn format_cn_digits(n: u64) -> String {
    const DIG: [char; 10] = ['〇', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    n.to_string()
        .bytes()
        .map(|b| DIG[(b - b'0') as usize])
        .collect()
}

fn format_cn_number(n: u64, upper: bool, omit_leading_one_ten: bool) -> String {
    let digs: [char; 10] = if upper {
        ['零', '壹', '贰', '叁', '肆', '伍', '陆', '柒', '捌', '玖']
    } else {
        ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九']
    };
    let units: [&str; 4] = if upper {
        ["", "拾", "佰", "仟"]
    } else {
        ["", "十", "百", "千"]
    };
    let bigs: [&str; 5] = ["", "万", "亿", "兆", "京"];
    if n == 0 {
        return digs[0].to_string();
    }
    let mut groups = Vec::new();
    let mut v = n;
    while v > 0 {
        groups.push((v % 10000) as usize);
        v /= 10000;
    }
    let mut out = String::new();
    let mut need_zero = false;
    for (gi, &g) in groups.iter().enumerate().rev() {
        if g == 0 {
            if !out.is_empty() {
                need_zero = true;
            }
            continue;
        }
        if need_zero || (!out.is_empty() && g < 1000) {
            out.push(digs[0]);
        }
        need_zero = false;
        let ds = [g / 1000, (g / 100) % 10, (g / 10) % 10, g % 10];
        let mut group_started = false;
        let mut inner_zero = false;
        for (pos, &d) in ds.iter().enumerate() {
            let u = 3 - pos;
            if d == 0 {
                if group_started {
                    inner_zero = true;
                }
            } else {
                if inner_zero {
                    out.push(digs[0]);
                    inner_zero = false;
                }
                if omit_leading_one_ten && !upper && d == 1 && u == 1 && out.is_empty() {
                    out.push_str(units[u]);
                } else {
                    out.push(digs[d]);
                    out.push_str(units[u]);
                }
                group_started = true;
            }
        }
        out.push_str(bigs[gi.min(bigs.len() - 1)]);
    }
    out
}

struct OlsResult {
    slopes: Vec<f64>,
    intercept: f64,
    se_slopes: Vec<f64>,
    se_intercept: f64,
    r2: f64,
    sey: f64,
    f_stat: f64,
    df: f64,
    ss_reg: f64,
    ss_resid: f64,
}

fn build_ols_output(
    fit: &OlsResult,
    k: usize,
    with_const: bool,
    stats: bool,
    exp_coeffs: bool,
) -> FValue {
    let cols = k + 1;
    // Excel 规则：斜率逆序输出 [m_k, ..., m_1, b]
    let mut row0 = Vec::with_capacity(cols);
    for j in (0..k).rev() {
        let v = if exp_coeffs { fit.slopes[j].exp() } else { fit.slopes[j] };
        row0.push(FValue::number(v));
    }
    row0.push(FValue::number(if exp_coeffs {
        fit.intercept.exp()
    } else {
        fit.intercept
    }));
    if !stats {
        return FValue::Array(Arc::new(super::value::Array::new(1, cols, row0)));
    }
    let mut data = Vec::with_capacity(5 * cols);
    data.extend(row0);
    // Row 1: 标准误 [se_k, ..., se_1, se_b]
    for j in (0..k).rev() {
        data.push(FValue::number(fit.se_slopes[j]));
    }
    data.push(if with_const {
        FValue::number(fit.se_intercept)
    } else {
        FValue::Error(ErrKind::Na)
    });
    // Row 2: [r2, sey, #N/A...]
    data.push(FValue::number(fit.r2));
    data.push(FValue::number(fit.sey));
    for _ in 2..cols {
        data.push(FValue::Error(ErrKind::Na));
    }
    // Row 3: [F, df, #N/A...]
    data.push(FValue::number(fit.f_stat));
    data.push(FValue::number(fit.df));
    for _ in 2..cols {
        data.push(FValue::Error(ErrKind::Na));
    }
    // Row 4: [ss_reg, ss_resid, #N/A...]
    data.push(FValue::number(fit.ss_reg));
    data.push(FValue::number(fit.ss_resid));
    for _ in 2..cols {
        data.push(FValue::Error(ErrKind::Na));
    }
    FValue::Array(Arc::new(super::value::Array::new(5, cols, data)))
}

fn extract_ols_x(
    x_arg: Option<&Arg>,
    yr: usize,
    yc: usize,
    horiz_y: bool,
) -> Result<(Vec<Vec<f64>>, usize), ErrKind> {
    // Each observation becomes its own allocated row, including flattened grids.
    let n = yr.checked_mul(yc).filter(|&n| n <= super::MAX_ARRAY_ROWS).ok_or(ErrKind::Num)?;
    let Some(a) = x_arg.filter(|a| !matches!(a, Arg::Val(FValue::Empty))) else {
        let rows: Vec<Vec<f64>> = (1..=n).map(|i| vec![i as f64]).collect();
        return Ok((rows, 1));
    };
    let (xr, xc, xd) = a.grid_slice();
    if xr == yr && xc == yc {
        let mut rows = Vec::with_capacity(n);
        for v in xd.iter() {
            rows.push(vec![ols_num(v)?]);
        }
        return Ok((rows, 1));
    }
    if horiz_y {
        if xc != yc {
            return Err(ErrKind::Ref);
        }
        let k = xr;
        let mut rows = Vec::with_capacity(xc);
        for j in 0..xc {
            let mut row = Vec::with_capacity(k);
            for i in 0..k {
                row.push(ols_num(&xd[i * xc + j])?);
            }
            rows.push(row);
        }
        Ok((rows, k))
    } else {
        if xr != yr {
            return Err(ErrKind::Ref);
        }
        let k = xc;
        let mut rows = Vec::with_capacity(xr);
        for i in 0..xr {
            let mut row = Vec::with_capacity(k);
            for j in 0..k {
                row.push(ols_num(&xd[i * xc + j])?);
            }
            rows.push(row);
        }
        Ok((rows, k))
    }
}

fn ols_fit(ys: &[f64], xs_rows: &[Vec<f64>], k: usize, with_const: bool) -> Result<OlsResult, ErrKind> {
    let n = ys.len();
    if n == 0 || xs_rows.len() != n || k == 0 {
        return Err(ErrKind::Value);
    }
    if k >= super::MAX_ARRAY_COLS {
        return Err(ErrKind::Num);
    }
    if n == 1 && with_const {
        return Ok(OlsResult {
            slopes: vec![0.0; k],
            intercept: ys[0],
            se_slopes: vec![0.0; k],
            se_intercept: 0.0,
            r2: 1.0,
            sey: 0.0,
            f_stat: f64::NAN,
            df: 0.0,
            ss_reg: 0.0,
            ss_resid: 0.0,
        });
    }
    let p = k + usize::from(with_const);
    // A design with fewer observations than coefficients is rank deficient.
    // Bound scratch space and the leading O(np² + p³) work of the QR solve.
    if p > n {
        return Err(ErrKind::Num);
    }
    let square = super::checked_array_len(p, p, super::MAX_ARRAY_CELLS / 4)?;
    const MAX_OLS_WORK: usize = 128_000_000;
    if square.saturating_mul(n.saturating_add(2 * p)) > MAX_OLS_WORK {
        return Err(ErrKind::Num);
    }
    let fit = regression::fit(ys, xs_rows, with_const, p, square)?;
    let slopes = fit.slopes;
    let intercept = fit.intercept;
    let y_mean = ys.iter().sum::<f64>() / n as f64;
    let mut ss_resid = 0.0f64;
    let mut ss_tot = 0.0f64;
    for i in 0..n {
        let mut pred = intercept;
        for j in 0..k {
            pred += slopes[j] * xs_rows[i][j];
        }
        ss_resid += (ys[i] - pred).powi(2);
        ss_tot += if with_const {
            (ys[i] - y_mean).powi(2)
        } else {
            ys[i].powi(2)
        };
    }
    // 精确拟合时消除机器精度残差，避免 F 统计量落入伪有限大数
    if ss_tot > 0.0 && ss_resid <= 1e-26 * ss_tot {
        ss_resid = 0.0;
    }
    let ss_reg = (ss_tot - ss_resid).max(0.0);
    let r2 = if ss_tot > 0.0 {
        (1.0 - ss_resid / ss_tot).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let df = n.saturating_sub(p) as f64;
    let mse = if df > 0.0 { ss_resid / df } else { 0.0 };
    let sey = mse.sqrt();
    let se_slopes = fit.slope_errors.iter().map(|x| sey * x).collect();
    let se_intercept = sey * fit.intercept_error;
    let f_stat = if df > 0.0 && mse > 0.0 {
        (ss_reg / k as f64) / mse
    } else {
        f64::NAN
    };
    Ok(OlsResult {
        slopes,
        intercept,
        se_slopes,
        se_intercept,
        r2,
        sey,
        f_stat,
        df,
        ss_reg,
        ss_resid,
    })
}

#[cfg(test)]
mod regional_date_tests {
    use super::{DateOrder, DateSystem, date_to_serial_in, numeric_date};

    #[test]
    fn numeric_dates_follow_regional_order_and_preserve_explicit_iso_years() {
        let sys = DateSystem::D1900;
        let parts = ["02", "03", "2024"];
        assert_eq!(numeric_date(&parts, sys, DateOrder::MonthDayYear), date_to_serial_in(sys, 2024, 2, 3));
        assert_eq!(numeric_date(&parts, sys, DateOrder::DayMonthYear), date_to_serial_in(sys, 2024, 3, 2));
        assert_eq!(numeric_date(&["28", "02", "2024"], sys, DateOrder::MonthDayYear), None);
        assert_eq!(numeric_date(&["01", "15", "2024"], sys, DateOrder::DayMonthYear), None);
        assert_eq!(numeric_date(&["24", "02", "03"], sys, DateOrder::YearMonthDay), date_to_serial_in(sys, 2024, 2, 3));
        for order in [DateOrder::MonthDayYear, DateOrder::DayMonthYear, DateOrder::YearMonthDay] {
            assert_eq!(numeric_date(&["2024", "02", "03"], sys, order), date_to_serial_in(sys, 2024, 2, 3));
        }
    }
}
