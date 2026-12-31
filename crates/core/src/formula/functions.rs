//! 函数库。所有函数经由 `call()` 分发，新增函数只需在 match 里加一行。

use super::text_positions::TextPositions;
use super::func_id::FuncId;
use super::fxhash::FxHashMap;
use super::{Arg, ErrKind, FValue};

// ---------------------------------------------------------------- 小工具

pub(crate) fn r(f: impl FnOnce() -> Result<FValue, ErrKind>) -> FValue {
    match f() {
        Ok(v) => v,
        Err(e) => FValue::Error(e),
    }
}

pub(crate) fn arg(args: &[Arg], i: usize) -> FValue {
    args.get(i).map(|a| a.first()).unwrap_or(FValue::Empty)
}

pub(crate) fn num(args: &[Arg], i: usize) -> Result<f64, ErrKind> {
    arg(args, i).to_number()
}

pub(crate) fn opt_num(args: &[Arg], i: usize, d: f64) -> Result<f64, ErrKind> {
    match args.get(i) {
        None => Ok(d),
        Some(a) => match a.first() {
            FValue::Empty => Ok(d),
            v => v.to_number(),
        },
    }
}

fn lift_unary(
    args: &[Arg],
    f: impl Fn(&FValue) -> Result<FValue, ErrKind>,
) -> Result<FValue, ErrKind> {
    if args.len() != 1 {
        return Err(ErrKind::Value);
    }
    let a = &args[0];
    let (rows, cols) = range_dims(a);
    if rows <= 1 && cols <= 1 {
        let v = a.slice().first().unwrap_or(&FValue::Empty);
        return f(v);
    }
    let total = super::checked_array_len(rows, cols, super::MAX_ARRAY_CELLS)?;
    let slice = a.slice();
    let mut out = Vec::with_capacity(total);
    for idx in 0..total {
        let v = slice.get(idx).unwrap_or(&FValue::Empty);
        out.push(f(v).unwrap_or_else(FValue::Error));
    }
    Ok(FValue::Array(std::sync::Arc::new(super::value::Array::new(rows, cols, out))))
}

fn lift_args(
    args: &[Arg],
    used: usize,
    f: impl Fn(&[&FValue]) -> Result<FValue, ErrKind>,
) -> Result<FValue, ErrKind> {
    let n = used.min(args.len()).min(4);
    let mut rows = 1usize;
    let mut cols = 1usize;
    let mut is_array = false;
    let mut dims = [(1usize, 1usize); 4];
    for (i, a) in args[..n].iter().enumerate() {
        let (r, c) = range_dims(a);
        dims[i] = (r, c);
        if r > 1 || c > 1 {
            is_array = true;
            rows = rows.max(r);
            cols = cols.max(c);
        }
    }
    if !is_array {
        let mut refs: [&FValue; 4] = [&FValue::Empty; 4];
        for i in 0..n {
            refs[i] = args[i].slice().first().unwrap_or(&FValue::Empty);
        }
        return f(&refs[..n]);
    }
    let total = super::checked_array_len(rows, cols, super::MAX_ARRAY_CELLS)?;
    let mut slices: [&[FValue]; 4] = [&[]; 4];
    for i in 0..n {
        slices[i] = args[i].slice();
    }
    let mut out = Vec::with_capacity(total);
    let mut refs: [&FValue; 4] = [&FValue::Empty; 4];
    for r in 0..rows {
        for c in 0..cols {
            let mut oob = false;
            for i in 0..n {
                let (ar, ac) = dims[i];
                let ri = if ar <= 1 { 0 } else { r };
                let ci = if ac <= 1 { 0 } else { c };
                if ri >= ar || ci >= ac {
                    oob = true;
                    break;
                }
                refs[i] = slices[i].get(ri * ac.max(1) + ci).unwrap_or(&FValue::Empty);
            }
            if oob {
                out.push(FValue::Error(ErrKind::Na));
            } else {
                out.push(f(&refs[..n]).unwrap_or_else(FValue::Error));
            }
        }
    }
    Ok(FValue::Array(std::sync::Arc::new(super::value::Array::new(rows, cols, out))))
}

/// 任意数量参数的 Excel `#N/A` 补齐广播提升。
fn lift_broadcast(
    args: &[&Arg],
    mut f: impl FnMut(&[&FValue]) -> Result<FValue, ErrKind>,
) -> Result<FValue, ErrKind> {
    let mut rows = 1usize;
    let mut cols = 1usize;
    let mut is_array = false;
    let mut dims = Vec::with_capacity(args.len());
    for a in args {
        let (r, c) = range_dims(a);
        dims.push((r, c));
        if r > 1 || c > 1 {
            is_array = true;
            rows = rows.max(r);
            cols = cols.max(c);
        }
    }
    if !is_array {
        let mut refs = Vec::with_capacity(args.len());
        for a in args {
            refs.push(a.slice().first().unwrap_or(&FValue::Empty));
        }
        return f(&refs);
    }
    let total = super::checked_array_len(rows, cols, super::MAX_ARRAY_CELLS)?;
    let slices: Vec<&[FValue]> = args.iter().map(|a| a.slice()).collect();
    let mut out = Vec::with_capacity(total);
    let mut refs = Vec::with_capacity(args.len());
    for r in 0..rows {
        for c in 0..cols {
            refs.clear();
            let mut oob = false;
            for (i, &(ar, ac)) in dims.iter().enumerate() {
                let ri = if ar <= 1 { 0 } else { r };
                let ci = if ac <= 1 { 0 } else { c };
                if ri >= ar || ci >= ac {
                    oob = true;
                    break;
                }
                refs.push(slices[i].get(ri * ac.max(1) + ci).unwrap_or(&FValue::Empty));
            }
            if oob {
                out.push(FValue::Error(ErrKind::Na));
            } else {
                out.push(f(&refs).unwrap_or_else(FValue::Error));
            }
        }
    }
    Ok(FValue::Array(std::sync::Arc::new(super::value::Array::new(rows, cols, out))))
}

#[inline]
pub(super) fn date_val(sys: DateSystem, v: &FValue) -> Result<f64, ErrKind> {
    match v {
        FValue::Text(s) => {
            let t = s.trim();
            if t.is_empty() {
                return Err(ErrKind::Value);
            }
            if let Ok(n) = t.parse::<f64>() {
                return if n.is_finite() { Ok(n) } else { Err(ErrKind::Value) };
            }
            super::extra::parse_excel_datetime_str(t, sys.is_1904()).ok_or(ErrKind::Value)
        }
        _ => v.to_number(),
    }
}

#[inline]
pub(super) fn date_arg(sys: DateSystem, args: &[Arg], i: usize) -> Result<f64, ErrKind> {
    date_val(sys, &arg(args, i))
}

#[inline]
fn strict_date_val(sys: DateSystem, v: &FValue) -> Result<f64, ErrKind> {
    match v {
        FValue::Bool(_) => Err(ErrKind::Value),
        _ => date_val(sys, v),
    }
}

#[inline]
fn strict_date_arg(sys: DateSystem, args: &[Arg], i: usize) -> Result<f64, ErrKind> {
    strict_date_val(sys, &arg(args, i))
}

/// ATP 整数聚合参数收集（GCD/LCM）：单格引用或标量参数拒绝空白与布尔（返 `#VALUE!`），
/// 多格区域/数组常数按常规忽略非数值并传播错误。
fn atp_int_list(args: &[Arg]) -> Result<Vec<f64>, ErrKind> {
    if args.is_empty() {
        return Err(ErrKind::Value);
    }
    let mut out = Vec::new();
    for a in args {
        match a {
            Arg::Range { values, rows: 1, cols: 1 } => {
                let v = values.first().unwrap_or(&FValue::Empty);
                match v {
                    FValue::Error(e) => return Err(*e),
                    FValue::Number(n) => out.push(*n),
                    FValue::Text(_) => out.push(v.to_number()?),
                    _ => return Err(ErrKind::Value),
                }
            }
            Arg::Range { .. } | Arg::Val(FValue::Array(_)) => {
                out.extend(a.numbers()?);
            }
            Arg::Val(v) => match v {
                FValue::Error(e) => return Err(*e),
                FValue::Number(n) => out.push(*n),
                FValue::Text(_) => out.push(v.to_number()?),
                _ => return Err(ErrKind::Value),
            },
        }
    }
    Ok(out)
}

#[inline]
fn is_single_blank_arg(args: &[Arg]) -> bool {
    args.len() == 1
        && match &args[0] {
            Arg::Range { rows: 1, cols: 1, values } => {
                matches!(values.first(), Some(FValue::Empty))
            }
            Arg::Val(FValue::Empty) => true,
            _ => false,
        }
}

pub(crate) fn text(args: &[Arg], i: usize) -> Result<String, ErrKind> {
    arg(args, i).to_text()
}

pub(crate) fn int_arg(args: &[Arg], i: usize) -> Result<i64, ErrKind> {
    Ok(num(args, i)?.trunc() as i64)
}

/// Truncate a finite `f64` to `i64` without saturation; values outside `[i64::MIN, i64::MAX]` return `#NUM!`.
pub(crate) fn checked_i64_trunc(x: f64) -> Result<i64, ErrKind> {
    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
    if !x.is_finite() {
        return Err(ErrKind::Num);
    }
    let t = x.trunc();
    if !(-TWO_POW_63..TWO_POW_63).contains(&t) {
        return Err(ErrKind::Num);
    }
    Ok(t as i64)
}

/// 只取第一个参数的数字序列。带 k / p 这类标量参数的函数必须用它，
/// 否则 numbers(args, 0) 会把后面的标量也当成数据（曾导致 TRIMMEAN/LARGE 结果错）。
pub(crate) fn first_numbers(args: &[Arg]) -> Result<Vec<f64>, ErrKind> {
    match args.first() {
        Some(a) => a.numbers(),
        None => Ok(Vec::new()),
    }
}

pub(crate) fn numbers(args: &[Arg], from: usize) -> Result<Vec<f64>, ErrKind> {
    let mut out = Vec::new();
    for a in args.iter().skip(from) {
        out.extend(a.numbers()?);
    }
    Ok(out)
}

pub(crate) fn flatten_values(args: &[Arg], from: usize) -> Vec<FValue> {
    let mut out = Vec::new();
    for a in args.iter().skip(from) {
        out.extend_from_slice(a.slice());
    }
    out
}

// ---------------------------------------------------------------- 日期系统

/// 1970-01-01 起的天数 → 公历年月日（Howard Hinnant 算法）
pub(crate) fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y } as i32, m, d)
}

pub(crate) fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

// ---------------------------------------------------------------- 日期体系
//
// Calc owns a private context. Only an active evaluation (or explicit
// with_date_system scope) exposes it through the legacy ambient APIs.

use crate::model::DateSystem;
use std::cell::Cell;

thread_local! {
    static DATE_SYSTEM: Cell<DateSystem> = const { Cell::new(DateSystem::D1900) };
    /// 验收注入：UTC Unix 秒 + 本地偏移秒；None 时读系统时钟/系统时区。
    static CLOCK_OVERRIDE: Cell<Option<(i64, i32)>> = const { Cell::new(None) };
    /// One calculation instant. A nested evaluation may use another epoch.
    static NOW_SNAPSHOT: Cell<Option<(DateSystem, f64)>> = const { Cell::new(None) };
}

/// 在这段求值里使用指定的 UTC 时间和本地 UTC 偏移（秒）。
/// 测试用它模拟 Asia/Shanghai 的 00:30、时区变化和午夜，不等待真实时间。
pub fn with_clock_at<T>(unix_secs: i64, offset_seconds: i32, f: impl FnOnce() -> T) -> T {
    let prev = CLOCK_OVERRIDE.with(|c| c.replace(Some((unix_secs, offset_seconds))));
    let out = f();
    CLOCK_OVERRIDE.with(|c| c.set(prev));
    out
}

#[inline]
pub(super) fn now_snapshot_in(sys: DateSystem) -> Option<f64> {
    let (epoch, value) = NOW_SNAPSHOT.with(Cell::get)?;
    // This conversion is only for the wall clock, never a user-entered serial.
    Some(if sys == epoch {
        value
    } else if sys.is_1904() {
        value - DateSystem::OFFSET
    } else {
        value + DateSystem::OFFSET
    })
}

#[inline]
pub fn now_snapshot() -> Option<f64> {
    now_snapshot_in(current_date_system())
}

pub fn set_now_snapshot(v: Option<f64>) {
    NOW_SNAPSHOT.with(|c| c.set(v.map(|n| (current_date_system(), n))));
}

fn clock_now() -> (i64, i32) {
    if let Some(v) = CLOCK_OVERRIDE.with(|c| c.get()) {
        return v;
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (secs, local_offset_seconds() as i32)
}

/// Use the same local offset as NOW and TODAY when opening a script session.
pub fn local_clock_offset_seconds() -> i32 {
    clock_now().1
}

pub(crate) fn sunday_weekday(sys: DateSystem, serial: i64) -> i64 {
    // 1904-01-01 is Friday. In the 1900 system Sunday has remainder one.
    (serial + if sys.is_1904() { 5 } else { -1 }).rem_euclid(7)
}

#[derive(Clone, Copy, Debug)]
pub struct EvalCtx {
    pub date_system: DateSystem,
    pub compatibility_version: u32,
    pub now_snapshot: Option<f64>,
}

impl EvalCtx {
    #[inline]
    pub fn from_ambient() -> Self {
        Self {
            date_system: current_date_system(),
            compatibility_version: 2,
            now_snapshot: now_snapshot(),
        }
    }

    #[inline]
    pub fn for_workbook(sys: DateSystem) -> Self {
        Self {
            date_system: sys,
            compatibility_version: 2,
            now_snapshot: Some(now_snapshot_in(sys).unwrap_or_else(|| now_serial_uncached_in(sys))),
        }
    }

    #[inline]
    pub fn now_serial(self) -> f64 {
        self.now_snapshot.unwrap_or_else(|| now_serial_uncached_in(self.date_system))
    }

    pub(crate) fn from_workbook(wb: &crate::Workbook) -> Self {
        Self { compatibility_version: wb.compatibility_version, ..Self::for_workbook(wb.date_system) }
    }
}

/// Legacy ambient functions read the lexical evaluation scope.
pub fn set_current_date_system(sys: DateSystem) {
    DATE_SYSTEM.with(|c| c.set(sys));
}

pub fn current_date_system() -> DateSystem {
    DATE_SYSTEM.with(|c| c.get())
}

/// 在这段求值里用指定日期体系；嵌套调用会正确恢复外层
pub fn with_date_system<T>(sys: DateSystem, f: impl FnOnce() -> T) -> T {
    let prev = DATE_SYSTEM.with(|c| c.replace(sys));
    let out = f();
    DATE_SYSTEM.with(|c| c.set(prev));
    out
}

pub fn date_to_serial_in(sys: DateSystem, y: i32, m: u32, d: u32) -> Option<f64> {
    if !(1..=12).contains(&m) || d == 0 || d > 31 {
        return None;
    }
    // Excel 的 1900 体系有虚构的 1900-02-29（序列 60），公历校验会拒绝它。
    if !sys.is_1904() && y == 1900 && m == 2 && d == 29 {
        return Some(60.0);
    }
    if d > days_in_month(y, m) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    if sys.is_1904() {
        // 1904 体系：1904-01-01 = 0，没有 1900 闰年 bug
        return Some((days - days_from_civil(1904, 1, 1)) as f64);
    }
    // Excel 的 1900 闰年 bug：1900-03-01 之前的序列号要 +1
    let pivot = days_from_civil(1900, 3, 1);
    Some((days + if days >= pivot { 25_569 } else { 25_568 }) as f64)
}

pub fn serial_to_date_in(sys: DateSystem, serial: f64) -> Option<(i32, u32, u32)> {
    if !serial.is_finite() || serial < 0.0 {
        return None;
    }
    let d = serial.floor();
    if d > max_date_serial(sys) as f64 {
        return None;
    }
    if sys.is_1904() {
        return Some(civil_from_days(days_from_civil(1904, 1, 1) + d as i64));
    }
    // 1900 体系：序列 0 对应 Excel 的 1900-01-00（YEAR(0)=1900, MONTH(0)=1, DAY(0)=0）
    if d == 0.0 {
        return Some((1900, 1, 0));
    }
    // 1900 体系：序列 60 是 Excel 虚构的 1900-02-29；不能落到公历 03-01。
    if d == 60.0 {
        return Some((1900, 2, 29));
    }
    let days = if d < 60.0 { d - 25_568.0 } else { d - 25_569.0 };
    Some(civil_from_days(days as i64))
}

fn serial_to_date_unclamped(sys: DateSystem, serial_day: i64) -> (i32, u32, u32) {
    if sys.is_1904() {
        return civil_from_days(days_from_civil(1904, 1, 1) + serial_day);
    }
    if serial_day == 60 {
        return (1900, 2, 29);
    }
    let days = if serial_day < 60 {
        serial_day - 25_568
    } else {
        serial_day - 25_569
    };
    civil_from_days(days)
}

pub(crate) fn date_to_serial(y: i32, m: u32, d: u32) -> Option<f64> {
    date_to_serial_in(current_date_system(), y, m, d)
}

pub(crate) fn serial_to_date(serial: f64) -> Option<(i32, u32, u32)> {
    serial_to_date_in(current_date_system(), serial)
}

pub(super) fn max_date_serial(sys: DateSystem) -> i64 {
    if sys.is_1904() { 2_957_003 } else { 2_958_465 }
}

fn checked_date_serial(sys: DateSystem, v: f64) -> Result<i64, ErrKind> {
    if !v.is_finite() {
        return Err(ErrKind::Num);
    }
    let f = v.floor();
    let max = max_date_serial(sys);
    if f < 0.0 || f > max as f64 {
        return Err(ErrKind::Num);
    }
    Ok(f as i64)
}

/// O(1 + H log H) 计算 `[start, end]` 闭区间内工作日天数（支持 1900/1904 与自定义周末掩码 `m[0..7]` = Mon..Sun）。
pub(super) fn networkdays_core(
    sys: DateSystem,
    start_f: f64,
    end_f: f64,
    mask: &[bool; 7],
    holidays: &[i64],
) -> Result<f64, ErrKind> {
    let a = checked_date_serial(sys, start_f)?;
    let b = checked_date_serial(sys, end_f)?;
    let date_off = if sys.is_1904() { 1462 } else { 0 };
    let (lo, hi, sign) = if a <= b { (a, b, 1.0) } else { (b, a, -1.0) };
    let total_days = hi - lo + 1;
    let wpw = mask.iter().filter(|&&w| !w).count() as i64;
    let full_weeks = total_days / 7;
    let rem = (total_days % 7) as usize;
    let mut count = full_weeks * wpw;
    let start_mon = ((lo + date_off + 5).rem_euclid(7)) as usize;
    for i in 0..rem {
        if !mask[(start_mon + i) % 7] {
            count += 1;
        }
    }
    if !holidays.is_empty() {
        let mut uniq: Vec<i64> = holidays
            .iter()
            .copied()
            .filter(|&h| h >= lo && h <= hi)
            .collect();
        uniq.sort_unstable();
        uniq.dedup();
        for h in uniq {
            let mon = ((h + date_off + 5).rem_euclid(7)) as usize;
            if !mask[mon] {
                count -= 1;
            }
        }
    }
    Ok(if count == 0 { 0.0 } else { sign * count as f64 })
}

/// O(1 + H log H) 计算从 `start` 增减 `days` 个工作日后的日期序列号。
pub(super) fn workday_core(
    sys: DateSystem,
    start_f: f64,
    days_f: f64,
    mask: &[bool; 7],
    holidays: &[i64],
) -> Result<f64, ErrKind> {
    if mask.iter().all(|&w| w) {
        return Err(ErrKind::Value);
    }
    let start = checked_date_serial(sys, start_f)?;
    if !days_f.is_finite() {
        return Err(ErrKind::Num);
    }
    let max_serial = max_date_serial(sys);
    let days_trunc = days_f.trunc();
    if days_trunc == 0.0 {
        return Ok(start as f64);
    }
    if days_trunc.abs() > (max_serial as f64 + 1.0) {
        return Err(ErrKind::Num);
    }
    let days = days_trunc as i64;
    let step: i64 = if days > 0 { 1 } else { -1 };
    let date_off = if sys.is_1904() { 1462 } else { 0 };
    let wpw = mask.iter().filter(|&&w| !w).count() as u64;
    let is_work_dow = |d: i64| !mask[((d + date_off + 5).rem_euclid(7)) as usize];
    let advance = |mut d: i64, k: u64| -> Result<i64, ErrKind> {
        if k == 0 {
            return Ok(d);
        }
        let full_weeks = (k - 1) / wpw;
        let rem = k - full_weeks * wpw;
        let week_delta = (full_weeks as i64)
            .checked_mul(7)
            .and_then(|v| v.checked_mul(step))
            .ok_or(ErrKind::Num)?;
        d = d.checked_add(week_delta).ok_or(ErrKind::Num)?;
        let mut left = rem;
        while left > 0 {
            d = d.checked_add(step).ok_or(ErrKind::Num)?;
            if is_work_dow(d) {
                left -= 1;
            }
        }
        if d < 0 || d > max_serial {
            return Err(ErrKind::Num);
        }
        Ok(d)
    };

    let mut hols: Vec<i64> = holidays
        .iter()
        .copied()
        .filter(|&h| {
            let in_dir = if step > 0 { h > start && h <= max_serial } else { h < start && h >= 0 };
            in_dir && is_work_dow(h)
        })
        .collect();
    if step > 0 {
        hols.sort_unstable();
    } else {
        hols.sort_unstable_by(|a, b| b.cmp(a));
    }
    hols.dedup();

    let mut cur = advance(start, days.unsigned_abs())?;
    let mut idx = 0usize;
    loop {
        let mut hit = 0u64;
        while idx < hols.len() {
            let h = hols[idx];
            if (step > 0 && h <= cur) || (step < 0 && h >= cur) {
                hit += 1;
                idx += 1;
            } else {
                break;
            }
        }
        if hit == 0 {
            break;
        }
        cur = advance(cur, hit)?;
    }
    Ok(cur as f64)
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// 本机 UTC 偏移（秒）。Excel 的 NOW/TODAY 用本地时间，不用 UTC。
/// 用 GetLocalTime 直接拿本地钟面（夏令时由系统处理），只声明一个 SYSTEMTIME，
/// 不碰 TIME_ZONE_INFORMATION 那种容易写错布局的大结构。
#[cfg(windows)]
fn local_offset_seconds() -> i64 {
    #[repr(C)]
    struct SystemTime {
        year: u16, month: u16, dow: u16, day: u16,
        hour: u16, minute: u16, second: u16, ms: u16,
    }
    unsafe extern "system" {
        fn GetLocalTime(st: *mut SystemTime);
    }
    let mut st = SystemTime { year: 0, month: 0, dow: 0, day: 0, hour: 0, minute: 0, second: 0, ms: 0 };
    unsafe { GetLocalTime(&mut st) };
    if st.year < 1970 {
        return 0;
    }
    let utc = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let local = days_from_civil(st.year as i32, st.month as u32, st.day as u32) * 86_400
        + st.hour as i64 * 3600 + st.minute as i64 * 60 + st.second as i64;
    // 取整到 15 分钟，去掉两次读钟之间的秒级抖动
    ((local - utc) as f64 / 900.0).round() as i64 * 900
}

#[cfg(not(windows))]
fn local_offset_seconds() -> i64 {
    0
}

fn now_serial_uncached() -> f64 {
    now_serial_uncached_in(current_date_system())
}

pub(crate) fn now_serial_uncached_in(sys: DateSystem) -> f64 {
    let (secs, offset) = clock_now();
    let local_secs = secs as f64 + offset as f64;
    let serial_1900 = local_secs / 86_400.0 + 25_569.0;
    if sys.is_1904() {
        serial_1900 - DateSystem::OFFSET
    } else {
        serial_1900
    }
}

pub(crate) fn now_serial() -> f64 {
    if let Some(v) = now_snapshot() {
        return v;
    }
    now_serial_uncached()
}

// ---------------------------------------------------------------- 条件匹配

/// Conditional aggregates compare 15 significant decimal digits, including indexed keys.
/// Amounts being summed and exact VLOOKUP/MATCH keys retain their original precision.
#[inline]
pub(super) fn criteria_number(n: f64) -> f64 {
    if n == 0.0 { return 0.0; }
    if n.fract() == 0.0 && n.abs() < 1e15 { return n; }
    if n.abs() < 1e-285 || n.abs() > 1e300 {
        return format!("{n:.14e}").parse().unwrap_or(n);
    }
    round_sig15(n)
}

/// Excel's legacy criteria and lookup limits are measured in UTF-16 code units.
pub(super) fn check_legacy_key(v: &FValue) -> Result<(), ErrKind> {
    if matches!(v, FValue::Text(s) if legacy_text_too_long(s)) {
        Err(ErrKind::Value)
    } else {
        Ok(())
    }
}

pub(super) fn legacy_text_too_long(s: &str) -> bool {
    s.len() > 255 && s.encode_utf16().nth(255).is_some()
}

/// Excel 的通配符与比较条件（"">10"、"<>x"、"a*" 等）

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CritKind {
    Standard,
    BlankOrEmptyStr,
    EmptyOnly,
    NonEmpty,
    ExactBool(bool),
    ExactError(ErrKind),
    NeverMatch,
}

/// 预编译的筛选条件：解析一次，逐格比较不再分配
pub(crate) struct Crit {
    pub(super) op: &'static str,
    pub(super) num: Option<f64>,
    pub(super) text: String,
    pub(super) wild: bool,
    pub(super) kind: CritKind,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct GroupStats {
    pub sum: f64,
    pub min: f64,
    pub max: f64,
    pub count_num: u32,
}

thread_local! {
    static GROUP_TEXT_KEY_CACHE: std::cell::RefCell<FxHashMap<String, Box<[u8]>>> =
        std::cell::RefCell::new(FxHashMap::default());
    static GROUP_QUERY_BUF: std::cell::RefCell<Vec<u8>> =
        std::cell::RefCell::new(Vec::with_capacity(128));
}

#[inline]
fn canonical_group_bits(n: f64) -> u64 {
    criteria_number(n).to_bits()
}

#[inline]
pub(super) fn push_group_num(buf: &mut Vec<u8>, n: f64) {
    buf.push(0u8);
    buf.extend_from_slice(&canonical_group_bits(n).to_le_bytes());
}

#[inline]
fn push_group_text_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.push(1u8);
    buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(bytes);
}

#[inline]
pub(super) fn push_group_text_cached_tls(buf: &mut Vec<u8>, text: &str) {
    GROUP_TEXT_KEY_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(bytes) = cache.get(text) {
            push_group_text_bytes(buf, bytes);
            return;
        }
        let key: Box<[u8]> = crate::collate::formula_text_key(text, false).into_boxed_slice();
        push_group_text_bytes(buf, &key);
        if cache.len() >= 2048 {
            cache.clear();
        }
        cache.insert(text.to_owned(), key);
    });
}

#[inline]
pub(super) fn push_group_text_build(
    buf: &mut Vec<u8>,
    cache: &mut FxHashMap<std::sync::Arc<str>, Box<[u8]>>,
    s: std::sync::Arc<str>,
) {
    if let Some(bytes) = cache.get(&s) {
        push_group_text_bytes(buf, bytes);
        return;
    }
    let bytes: Box<[u8]> = crate::collate::formula_text_key(&s, false).into_boxed_slice();
    push_group_text_bytes(buf, &bytes);
    cache.insert(s, bytes);
}

#[derive(Clone, Debug)]
pub(crate) struct BuiltGroups {
    pub map: FxHashMap<Box<[u8]>, GroupStats>,
}

impl BuiltGroups {
    /// Zero-`Vec<FValue>` group-by builder directly from persistent `SharedCondColumn`s!
    pub(crate) fn build_from_cond_cols(
        cond_cols: &[std::sync::Arc<super::lookup_cache::SharedCondColumn>],
        val_col: Option<&super::lookup_cache::SharedCondColumn>,
        numeric: &[bool],
        limit: usize,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        deadline: Option<std::time::Instant>,
    ) -> Option<BuiltGroups> {
        let rows = cond_cols
            .iter()
            .map(|c| c.len)
            .min()?
            .min(val_col.map_or(usize::MAX, |v| v.len));
        if rows == 0 || cond_cols.len() != numeric.len() {
            return None;
        }
        if let Some(vc) = val_col
            && (vc.has_non_finite || vc.has_error)
        {
            return None;
        }
        for (col, &is_num) in cond_cols.iter().zip(numeric) {
            if is_num && col.has_non_finite {
                return None;
            }
        }

        let empty_arc: std::sync::Arc<str> = "".into();
        let mut map: FxHashMap<Box<[u8]>, GroupStats> = FxHashMap::default();
        let mut text_keys: FxHashMap<std::sync::Arc<str>, Box<[u8]>> = FxHashMap::default();
        let mut key_buf = Vec::with_capacity(cond_cols.len() * 16);
        'row: for row in 0..rows {
            if (row & 8191) == 0
                && (cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                    || deadline.is_some_and(|d| std::time::Instant::now() >= d))
            {
                return None;
            }
            key_buf.clear();
            for (col, &is_num) in cond_cols.iter().zip(numeric) {
                if is_num {
                    let Some(n) = col.coerced_number_at(row).or_else(|| {
                        if col.has_non_num && col.is_non_empty_at(row) {
                            if let FValue::Text(s) = col.cond_fvalue_at(row) {
                                super::value::parse_excel_criteria_number(&s)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }) else {
                        continue 'row;
                    };
                    if !n.is_finite() {
                        continue 'row;
                    }
                    push_group_num(&mut key_buf, n);
                } else {
                    let Some(t) = col.lower_text_opt_at(row, &empty_arc) else {
                        continue 'row;
                    };
                    push_group_text_build(&mut key_buf, &mut text_keys, t);
                }
            }
            let (add_sum, add_min, add_max, add_cnt) = match val_col {
                None => (1.0, 1.0, 1.0, 1u32),
                Some(vc) => match vc.strict_number_opt_at(row) {
                    Some(n) => (n, n, n, 1u32),
                    None => (0.0, f64::INFINITY, f64::NEG_INFINITY, 0u32),
                },
            };
            if let Some(stats) = map.get_mut(key_buf.as_slice()) {
                stats.sum += add_sum;
                if add_cnt > 0 {
                    if stats.count_num == 0 {
                        stats.min = add_min;
                        stats.max = add_max;
                    } else {
                        stats.min = stats.min.min(add_min);
                        stats.max = stats.max.max(add_max);
                    }
                    stats.count_num += add_cnt;
                }
            } else {
                if map.len() >= limit {
                    return None;
                }
                map.insert(
                    key_buf.as_slice().into(),
                    GroupStats {
                        sum: add_sum,
                        min: if add_cnt > 0 { add_min } else { f64::INFINITY },
                        max: if add_cnt > 0 { add_max } else { f64::NEG_INFINITY },
                        count_num: add_cnt,
                    },
                );
            }
        }
        Some(BuiltGroups { map })
    }

    #[inline]
    fn format_stats(function: u8, stats: &GroupStats) -> FValue {
        match function {
            1 => FValue::number(stats.count_num as f64),
            2 | 3 => {
                if stats.count_num == 0 {
                    FValue::Error(ErrKind::Div0)
                } else {
                    FValue::number(stats.sum / stats.count_num as f64)
                }
            }
            4 => FValue::number(if stats.count_num == 0 { 0.0 } else { stats.min }),
            5 => FValue::number(if stats.count_num == 0 { 0.0 } else { stats.max }),
            _ => FValue::number(stats.sum),
        }
    }

    pub(crate) fn answer(&self, function: u8, raw_criteria: &[Crit]) -> Option<FValue> {
        GROUP_QUERY_BUF.with(|cell| {
            let mut buf = cell.borrow_mut();
            buf.clear();
            for crit in raw_criteria {
                if !crit.indexable() {
                    return None;
                }
                if let Some(n) = crit.num {
                    if !n.is_finite() {
                        return Some(Self::empty_answer(function));
                    }
                    push_group_num(&mut buf, n);
                } else {
                    push_group_text_cached_tls(&mut buf, &crit.text);
                }
            }
            let Some(stats) = self.map.get(buf.as_slice()) else {
                return Some(Self::empty_answer(function));
            };
            Some(Self::format_stats(function, stats))
        })
    }

    /// Zero-allocation typed lookup directly from pre-parsed `CondCrit`s.
    pub(super) fn answer_typed(
        &self,
        function: u8,
        crits: &[super::conditional_index::CondCrit],
    ) -> Option<FValue> {
        use super::conditional_index::CondCritKind;
        GROUP_QUERY_BUF.with(|cell| {
            let mut buf = cell.borrow_mut();
            buf.clear();
            for crit in crits {
                match &crit.kind {
                    CondCritKind::Number { op: "=", val } => {
                        if !val.is_finite() {
                            return Some(Self::empty_answer(function));
                        }
                        push_group_num(&mut buf, *val);
                    }
                    CondCritKind::Text {
                        op: "=",
                        lower,
                        wild: false,
                    } => {
                        push_group_text_cached_tls(&mut buf, lower);
                    }
                    CondCritKind::BlankOrEmptyStr => {
                        push_group_text_cached_tls(&mut buf, "");
                    }
                    _ => return None,
                }
            }
            let Some(stats) = self.map.get(buf.as_slice()) else {
                return Some(Self::empty_answer(function));
            };
            Some(Self::format_stats(function, stats))
        })
    }

    #[inline]
    fn empty_answer(function: u8) -> FValue {
        match function {
            2 | 3 => FValue::Error(ErrKind::Div0),
            _ => FValue::number(0.0),
        }
    }
}

type GroupedKey = (Option<super::RangeKey>, Vec<super::RangeKey>, Vec<bool>);

/// Group a repeated set of literal SUMIFS/COUNTIFS/AVERAGEIFS/MINIFS/MAXIFS ranges by equality criteria.
/// Uses a zero-allocation LRU table (up to 32 entries) plus a separate warmup set so wide multi-column
/// financial reports (5..32+ SUMIFS columns per row) never thrash out before warming up!
#[derive(Default)]
pub(super) struct GroupedCriteria {
    entries: Vec<GroupedEntry>,
    seen: super::fxhash::FxHashSet<GroupedKey>,
    clock: u64,
}

struct GroupedEntry {
    val_range: Option<super::RangeKey>,
    cond_ranges: Vec<super::RangeKey>,
    numeric: Vec<bool>,
    attempted: bool,
    groups: Option<std::sync::Arc<BuiltGroups>>,
    last_used: u64,
}

#[inline]
pub(crate) fn range_cell_len(r: super::RangeKey) -> usize {
    if r.3 < r.1 || r.4 < r.2 {
        return 0;
    }
    ((r.3 - r.1 + 1) as usize).saturating_mul((r.4 - r.2 + 1) as usize)
}

impl GroupedCriteria {
    const MAX_ENTRIES: usize = 32;
    const MAX_SEEN: usize = 256;
    const TOTAL_GROUP_BUDGET: usize = 262_144;

    #[cfg(test)]
    pub(super) fn built_ranges(&self) -> usize {
        self.entries.iter().filter(|e| e.groups.is_some()).count()
    }
    #[cfg(test)]
    pub(super) fn entries_len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    fn find_entry_idx(
        &self,
        val_range: Option<super::RangeKey>,
        cond_ranges: &[super::RangeKey],
        numeric: &[bool],
    ) -> Option<usize> {
        self.entries.iter().position(|e| {
            e.val_range == val_range
                && e.cond_ranges.as_slice() == cond_ranges
                && e.numeric.as_slice() == numeric
        })
    }

    /// Zero-allocation fast-path lookup in this Calc's local LRU cache (returns `Some(Some(val))` on hit,
    /// `Some(None)` if this key was already attempted and deemed ineligible, `None` on cache miss).
    pub(super) fn try_answer_cached_typed(
        &mut self,
        function: u8,
        val_range: Option<super::RangeKey>,
        cond_ranges: &[super::RangeKey],
        numeric: &[bool],
        crits: &[super::conditional_index::CondCrit],
    ) -> Option<Option<FValue>> {
        let idx = self.find_entry_idx(val_range, cond_ranges, numeric)?;
        self.clock += 1;
        let entry = &mut self.entries[idx];
        entry.last_used = self.clock;
        if !entry.attempted {
            return None;
        }
        Some(entry.groups.as_ref().and_then(|g| g.answer_typed(function, crits)))
    }

    pub(super) fn cache_shared_entry(
        &mut self,
        val_range: Option<super::RangeKey>,
        cond_ranges: &[super::RangeKey],
        numeric: &[bool],
        groups: std::sync::Arc<BuiltGroups>,
    ) {
        self.insert_entry(
            (val_range, cond_ranges.to_vec(), numeric.to_vec()),
            true,
            Some(groups),
        );
    }

    #[inline]
    fn total_group_keys(&self) -> usize {
        self.entries
            .iter()
            .filter_map(|e| e.groups.as_ref())
            .map(|g| g.map.len())
            .sum()
    }

    fn evict_to_budget(&mut self, incoming_keys: usize, mut protect_idx: Option<usize>) {
        let mut total = self.total_group_keys();
        while total.saturating_add(incoming_keys) > Self::TOTAL_GROUP_BUDGET {
            let victim = self
                .entries
                .iter()
                .enumerate()
                .filter(|(i, e)| {
                    Some(*i) != protect_idx
                        && e.groups.as_ref().is_some_and(|g| !g.map.is_empty())
                })
                .min_by_key(|(_, e)| e.last_used)
                .map(|(i, _)| i);
            let Some(idx) = victim else {
                break;
            };
            let freed = self.entries[idx]
                .groups
                .as_ref()
                .map_or(0, |g| g.map.len());
            let last = self.entries.len() - 1;
            self.entries.swap_remove(idx);
            if protect_idx == Some(last) {
                protect_idx = Some(idx);
            }
            total = total.saturating_sub(freed);
        }
    }

    fn insert_entry(
        &mut self,
        gk: GroupedKey,
        attempted: bool,
        mut groups: Option<std::sync::Arc<BuiltGroups>>,
    ) {
        self.clock += 1;
        let tick = self.clock;
        if groups
            .as_ref()
            .is_some_and(|g| g.map.len() > Self::TOTAL_GROUP_BUDGET)
        {
            groups = None;
        }
        let incoming_keys = groups.as_ref().map_or(0, |g| g.map.len());
        if let Some(idx) = self.find_entry_idx(gk.0, &gk.1, &gk.2) {
            let entry = &mut self.entries[idx];
            entry.attempted = attempted;
            entry.groups = groups;
            entry.last_used = tick;
            if incoming_keys > 0 {
                self.evict_to_budget(0, Some(idx));
            }
            return;
        }
        if incoming_keys > 0 {
            self.evict_to_budget(incoming_keys, None);
        }
        if self.entries.len() >= Self::MAX_ENTRIES {
            if let Some((oldest_idx, _)) = self
                .entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.last_used)
            {
                self.entries.swap_remove(oldest_idx);
            }
        }
        self.entries.push(GroupedEntry {
            val_range: gk.0,
            cond_ranges: gk.1,
            numeric: gk.2,
            attempted,
            groups,
            last_used: tick,
        });
    }

    fn build_groups_from_slices(
        columns: &[&[FValue]],
        amounts: Option<&[FValue]>,
        numeric: &[bool],
        limit: usize,
    ) -> Option<BuiltGroups> {
        let rows = columns
            .iter()
            .map(|col| col.len())
            .min()?
            .min(amounts.map_or(usize::MAX, |v| v.len()));
        let eq_num = |v: &FValue| -> Option<f64> {
            match v {
                FValue::Number(n) if n.is_finite() => Some(*n),
                FValue::Text(s) => super::value::parse_excel_criteria_number(s),
                _ => None,
            }
        };
        if let Some(vals) = amounts
            && vals[..rows].iter().any(FValue::is_error)
        {
            return None;
        }

        let mut map: FxHashMap<Box<[u8]>, GroupStats> = FxHashMap::default();
        let mut text_keys: FxHashMap<std::sync::Arc<str>, Box<[u8]>> = FxHashMap::default();
        let empty_arc: std::sync::Arc<str> = "".into();
        let mut key_buf = Vec::with_capacity(columns.len() * 16);
        'row: for row in 0..rows {
            key_buf.clear();
            for (col, &is_num) in columns.iter().zip(numeric) {
                let value = &col[row];
                if is_num {
                    let Some(n) = eq_num(value) else { continue 'row };
                    push_group_num(&mut key_buf, n);
                } else {
                    let text: std::sync::Arc<str> = match value {
                        FValue::Text(s) => super::lookup_cache::lowercase_arc(s),
                        FValue::Empty => empty_arc.clone(),
                        FValue::Number(_) | FValue::Bool(_) | FValue::Error(_) => continue 'row,
                        other => other.display().to_lowercase().into(),
                    };
                    push_group_text_build(&mut key_buf, &mut text_keys, text);
                }
            }
            let (add_sum, add_min, add_max, add_cnt) = match amounts {
                None => (1.0, 1.0, 1.0, 1u32),
                Some(values) => match values[row] {
                    FValue::Number(n) => (n, n, n, 1u32),
                    _ => (0.0, f64::INFINITY, f64::NEG_INFINITY, 0u32),
                },
            };
            if let Some(stats) = map.get_mut(key_buf.as_slice()) {
                stats.sum += add_sum;
                if add_cnt > 0 {
                    if stats.count_num == 0 {
                        stats.min = add_min;
                        stats.max = add_max;
                    } else {
                        stats.min = stats.min.min(add_min);
                        stats.max = stats.max.max(add_max);
                    }
                    stats.count_num += add_cnt;
                }
            } else {
                if map.len() >= limit {
                    return None;
                }
                map.insert(
                    key_buf.as_slice().into(),
                    GroupStats {
                        sum: add_sum,
                        min: if add_cnt > 0 { add_min } else { f64::INFINITY },
                        max: if add_cnt > 0 { add_max } else { f64::NEG_INFINITY },
                        count_num: add_cnt,
                    },
                );
            }
        }
        Some(BuiltGroups { map })
    }

    pub(super) fn lookup_typed_lazy(
        &mut self,
        function: u8,
        val_range: Option<super::RangeKey>,
        cond_ranges: &[super::RangeKey],
        crits: &[super::conditional_index::CondCrit],
        shared_get: &mut dyn FnMut(Option<super::RangeKey>, &[super::RangeKey], &[bool]) -> Option<std::sync::Arc<BuiltGroups>>,
        shared_put: &mut dyn FnMut(Option<super::RangeKey>, Vec<super::RangeKey>, Vec<bool>, std::sync::Arc<BuiltGroups>),
        shared_build_from_cond: &mut dyn FnMut(
            Option<super::RangeKey>,
            &[super::RangeKey],
            &[bool],
            usize,
        ) -> Option<std::sync::Arc<BuiltGroups>>,
        load_col: &mut dyn FnMut(super::RangeKey) -> Option<std::sync::Arc<Vec<FValue>>>,
    ) -> Option<FValue> {
        use super::conditional_index::CondCritKind;
        if cond_ranges.len() != crits.len() {
            return None;
        }
        let min_len = cond_ranges
            .iter()
            .copied()
            .chain(val_range)
            .map(range_cell_len)
            .min()?;
        if min_len < 256 {
            return None;
        }
        let mut numeric = Vec::with_capacity(crits.len());
        for c in crits {
            match &c.kind {
                CondCritKind::Number { op: "=", val } if val.is_finite() => numeric.push(true),
                CondCritKind::Text {
                    op: "=",
                    wild: false,
                    ..
                }
                | CondCritKind::BlankOrEmptyStr => numeric.push(false),
                _ => return None,
            }
        }
        // 1. O(1) per-Calc local hit (zero locks, zero heap allocs!)
        if let Some(idx) = self.find_entry_idx(val_range, cond_ranges, &numeric) {
            self.clock += 1;
            let entry = &mut self.entries[idx];
            entry.last_used = self.clock;
            if entry.attempted {
                return entry.groups.as_ref().and_then(|g| g.answer_typed(function, crits));
            }
        }
        // 2. Shared pass/persistent hit
        if let Some(shared) = shared_get(val_range, cond_ranges, &numeric) {
            let ans = shared.answer_typed(function, crits);
            let gk: GroupedKey = (val_range, cond_ranges.to_vec(), numeric);
            self.insert_entry(gk, true, Some(shared));
            return ans;
        }
        let gk: GroupedKey = (val_range, cond_ranges.to_vec(), numeric);
        // 3. 2-visit warmup via separate `seen` set (never evicts active built entries!)
        if self.find_entry_idx(val_range, cond_ranges, &gk.2).is_none() && !self.seen.contains(&gk) {
            if self.seen.len() >= Self::MAX_SEEN {
                self.seen.clear();
            }
            self.seen.insert(gk);
            return None;
        }
        self.seen.remove(&gk);
        let used = self.total_group_keys();
        let limit = Self::TOTAL_GROUP_BUDGET
            .saturating_sub(used)
            .max(65_536)
            .min(Self::TOTAL_GROUP_BUDGET);
        let built = if let Some(b) = shared_build_from_cond(val_range, cond_ranges, &gk.2, limit) {
            Some(b)
        } else {
            let mut cols_owned = Vec::with_capacity(cond_ranges.len());
            for &rk in cond_ranges {
                let col = load_col(rk)?;
                cols_owned.push(col);
            }
            let amounts_owned = match val_range {
                Some(vr) => Some(load_col(vr)?),
                None => None,
            };
            let col_slices: Vec<&[FValue]> = cols_owned.iter().map(|c| c.as_slice()).collect();
            Self::build_groups_from_slices(
                &col_slices,
                amounts_owned.as_deref().map(Vec::as_slice),
                &gk.2,
                limit,
            )
            .map(std::sync::Arc::new)
        };
        if let Some(ref g) = built {
            shared_put(val_range, cond_ranges.to_vec(), gk.2.clone(), g.clone());
        }
        let ans = built.as_ref().and_then(|g| g.answer_typed(function, crits));
        self.insert_entry(gk, true, built);
        ans
    }

    #[allow(dead_code)]
    pub(super) fn lookup_lazy(
        &mut self,
        key: &super::CriteriaKey,
        shared_get: &mut dyn FnMut(Option<super::RangeKey>, &[super::RangeKey], &[bool]) -> Option<std::sync::Arc<BuiltGroups>>,
        shared_put: &mut dyn FnMut(Option<super::RangeKey>, Vec<super::RangeKey>, Vec<bool>, std::sync::Arc<BuiltGroups>),
        shared_build_from_cond: &mut dyn FnMut(
            Option<super::RangeKey>,
            &[super::RangeKey],
            &[bool],
            usize,
        ) -> Option<std::sync::Arc<BuiltGroups>>,
        load_col: &mut dyn FnMut(super::RangeKey) -> Option<std::sync::Arc<Vec<FValue>>>,
    ) -> Option<FValue> {
        let (val_range, cond_ranges) = key.split_ranges()?;
        if cond_ranges.len() != key.criteria.len() {
            return None;
        }
        let min_len = cond_ranges
            .iter()
            .copied()
            .chain(val_range)
            .map(range_cell_len)
            .min()?;
        if min_len < 256 {
            return None;
        }
        let mut parsed = Vec::with_capacity(key.criteria.len());
        let mut numeric = Vec::with_capacity(key.criteria.len());
        for text in &key.criteria {
            let crit = Crit::parse(text);
            if !crit.indexable() {
                return None;
            }
            if let Some(n) = crit.num
                && !n.is_finite()
            {
                return None;
            }
            numeric.push(crit.num.is_some());
            parsed.push(crit);
        }
        if let Some(idx) = self.find_entry_idx(val_range, cond_ranges, &numeric) {
            self.clock += 1;
            let entry = &mut self.entries[idx];
            entry.last_used = self.clock;
            if entry.attempted {
                return entry.groups.as_ref().and_then(|g| g.answer(key.function, &parsed));
            }
        }
        if let Some(shared) = shared_get(val_range, cond_ranges, &numeric) {
            let ans = shared.answer(key.function, &parsed);
            let gk: GroupedKey = (val_range, cond_ranges.to_vec(), numeric);
            self.insert_entry(gk, true, Some(shared));
            return ans;
        }
        let gk: GroupedKey = (val_range, cond_ranges.to_vec(), numeric);
        if self.find_entry_idx(val_range, cond_ranges, &gk.2).is_none() && !self.seen.contains(&gk) {
            if self.seen.len() >= Self::MAX_SEEN {
                self.seen.clear();
            }
            self.seen.insert(gk);
            return None;
        }
        self.seen.remove(&gk);
        let used = self.total_group_keys();
        let limit = Self::TOTAL_GROUP_BUDGET
            .saturating_sub(used)
            .max(65_536)
            .min(Self::TOTAL_GROUP_BUDGET);
        let built = if let Some(b) = shared_build_from_cond(val_range, cond_ranges, &gk.2, limit) {
            Some(b)
        } else {
            let mut cols_owned = Vec::with_capacity(cond_ranges.len());
            for &rk in cond_ranges {
                let col = load_col(rk)?;
                cols_owned.push(col);
            }
            let amounts_owned = match val_range {
                Some(vr) => Some(load_col(vr)?),
                None => None,
            };
            let col_slices: Vec<&[FValue]> = cols_owned.iter().map(|c| c.as_slice()).collect();
            Self::build_groups_from_slices(
                &col_slices,
                amounts_owned.as_deref().map(Vec::as_slice),
                &gk.2,
                limit,
            )
            .map(std::sync::Arc::new)
        };
        if let Some(ref g) = built {
            shared_put(val_range, cond_ranges.to_vec(), gk.2.clone(), g.clone());
        }
        let ans = built.as_ref().and_then(|g| g.answer(key.function, &parsed));
        self.insert_entry(gk, true, built);
        ans
    }
}

/// Matching row offsets for repeated COUNTIF and SUMIF equality queries.
#[derive(Default)]
pub(super) struct CountIndex {
    numbers: Vec<(f64, usize)>,
    numbers_ready: bool,
    text: super::lookup_cache::CollatedRows<usize>,
    empty_only_count: usize,
    empty_rows_indexed: bool,
    text_ready: bool,
}

#[test]
fn count_index_agrees_with_single_criterion_scan() {
    let data = vec![
        FValue::Empty, FValue::Text("".into()), FValue::Number(0.0), FValue::Number(-0.0),
        FValue::Number(f64::EPSILON), FValue::Number(-f64::EPSILON), FValue::Number(1.5),
        FValue::Text(" 1.50 ".into()), FValue::Text("HELLO".into()), FValue::Text("Ä".into()),
        FValue::Text("ä".into()), FValue::Bool(true), FValue::Text("true".into()), FValue::Error(ErrKind::Value),
    ];
    let index = CountIndex::new(&data);
    for query in ["0","1.50","HELLO","ä","Ä","","NaN","inf","0.00000000000000022"] {
        let crit = Crit::parse(query);
        assert!(crit.indexable(), "{query}");
        assert_eq!(index.count(&crit), data.iter().filter(|v| crit.matches(v)).count(), "{query}");
    }
    for query in ["a*", "a?", ">0", "<>x", "=", "<>", "true", "#N/A"] {
        assert!(!Crit::parse(query).indexable(), "{query}");
    }
}

impl CountIndex {
    #[allow(dead_code)]
    pub(super) fn new(data: &[FValue]) -> Self {
        let mut index = Self::default();
        index.ensure_numbers(data);
        index.ensure_text(data);
        index
    }

    fn ensure_numbers(&mut self, data: &[FValue]) {
        if self.numbers_ready {
            return;
        }
        for (row, value) in data.iter().enumerate() {
            match value {
                FValue::Number(n) if n.is_finite() => self.numbers.push((criteria_number(*n), row)),
                FValue::Text(s) => {
                    if let Some(n) = super::value::parse_excel_criteria_number(s) {
                        self.numbers.push((criteria_number(n), row));
                    }
                }
                _ => {}
            }
        }
        self.numbers
            .sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        self.numbers_ready = true;
    }

    fn ensure_text(&mut self, data: &[FValue]) {
        if self.text_ready && self.empty_rows_indexed {
            return;
        }
        let mut raw: FxHashMap<String, Vec<usize>> = FxHashMap::default();
        self.empty_only_count = 0;
        for (row, value) in data.iter().enumerate() {
            let text = match value {
                FValue::Text(s) => {
                    if s.is_ascii() {
                        s.to_ascii_lowercase()
                    } else {
                        s.to_lowercase()
                    }
                }
                FValue::Empty => String::new(),
                // Number/Bool/Error never match plain indexable text criteria.
                _ => continue,
            };
            raw.entry(text).or_default().push(row);
        }
        self.text = super::lookup_cache::CollatedRows::new(raw.into_iter().map(|(k, v)| (k, v.into())));
        self.empty_rows_indexed = true;
        self.text_ready = true;
    }

    pub(super) fn from_streamed_text(
        text: FxHashMap<String, Vec<usize>>,
        empty_only_count: usize,
    ) -> Self {
        Self {
            numbers: Vec::new(),
            numbers_ready: false,
            text: super::lookup_cache::CollatedRows::new(text.into_iter().map(|(k, v)| (k, v.into()))),
            empty_only_count,
            empty_rows_indexed: empty_only_count == 0,
            text_ready: true,
        }
    }

    fn matching_offsets(&self, crit: &Crit) -> (&[(f64, usize)], &[usize]) {
        let Some(n) = crit.num else {
            return (&[], self.text.get(&crit.text).map_or(&[], Vec::as_slice));
        };
        if !n.is_finite() { return (&[], &[]); }
        let start = self.numbers.partition_point(|(v, _)| *v < n);
        let end = self.numbers.partition_point(|(v, _)| *v <= n);
        (&self.numbers[start..end], &[])
    }

    pub(super) fn count(&self, crit: &Crit) -> usize {
        let (nums, text) = self.matching_offsets(crit);
        let extra_empty = if crit.num.is_none() && crit.text.is_empty() {
            self.empty_only_count
        } else {
            0
        };
        nums.len() + text.len() + extra_empty
    }

    pub(super) fn rows(&self, crit: &Crit) -> Option<impl Iterator<Item = usize> + '_> {
        if crit.num.is_none() && crit.text.is_empty() && !self.empty_rows_indexed {
            return None;
        }
        let (nums, text) = self.matching_offsets(crit);
        // Values within an epsilon (or signed zeros) can span several sorted keys.
        // Preserve source order for error propagation and floating-point addition.
        if nums.first().map(|v| v.0.to_bits()) != nums.last().map(|v| v.0.to_bits()) {
            return None;
        }
        Some(nums.iter().map(|v| v.1).chain(text.iter().copied()))
    }
}

#[derive(Default)]
pub(super) struct CountIndexes {
    ranges: FxHashMap<super::RangeKey, Option<CountIndex>>,
    indexed_values: usize,
}

impl CountIndexes {
    #[inline]
    pub(super) fn lookup_ready(&self, range: super::RangeKey, crit: &Crit) -> Option<&CountIndex> {
        if !crit.indexable() {
            return None;
        }
        let ix = self.ranges.get(&range)?.as_ref()?;
        if crit.num.is_some() {
            ix.numbers_ready.then_some(ix)
        } else {
            ix.text_ready.then_some(ix)
        }
    }

    pub(super) fn insert_streamed_text(
        &mut self,
        range: super::RangeKey,
        indexed_entries: usize,
        text: FxHashMap<String, Vec<usize>>,
        empty_only_count: usize,
    ) {
        const LIMIT: usize = 2_097_152;
        if indexed_entries > LIMIT {
            return;
        }
        if self.ranges.len() >= 4096 || self.indexed_values + indexed_entries > LIMIT {
            self.ranges.clear();
            self.indexed_values = 0;
        }
        self.ranges
            .insert(range, Some(CountIndex::from_streamed_text(text, empty_only_count)));
        self.indexed_values += indexed_entries;
    }

    pub(super) fn get(&mut self, range: super::RangeKey, data: &[FValue], crit: &Crit) -> Option<&CountIndex> {
        const LIMIT: usize = 2_097_152;
        if !crit.indexable() || !(256..=LIMIT).contains(&data.len()) { return None; }
        if !self.ranges.contains_key(&range) {
            if self.ranges.len() >= 4096 {
                self.ranges.clear();
                self.indexed_values = 0;
            }
            self.ranges.insert(range, None);
            return None;
        }
        if self.ranges[&range].is_none() {
            if self.indexed_values + data.len() > LIMIT {
                self.ranges.clear();
                self.indexed_values = 0;
            }
            self.ranges.insert(range, Some(CountIndex::default()));
            self.indexed_values += data.len();
        }
        let index = self.ranges.get_mut(&range)?.as_mut()?;
        if crit.num.is_some() {
            index.ensure_numbers(data);
        } else {
            index.ensure_text(data);
        }
        Some(index)
    }
}

impl Crit {
    pub(super) fn numeric_query(&self) -> Option<(&'static str, f64)> {
        if self.kind == CritKind::Standard {
            self.num.map(|n| (self.op, n))
        } else {
            None
        }
    }

    pub(super) fn numeric_bounds(&self) -> Option<(&'static str, f64)> {
        if self.kind != CritKind::Standard {
            return None;
        }
        let n = self.num?;
        (n.is_finite() && matches!(self.op, ">" | "<" | ">=" | "<=" | "<>")).then_some((self.op, n))
    }

    pub(super) fn indexable(&self) -> bool {
        self.op == "=" && !self.wild && matches!(self.kind, CritKind::Standard | CritKind::BlankOrEmptyStr)
    }

    pub(super) fn from_fvalue(v: &FValue) -> Crit {
        match v {
            FValue::Empty => Crit {
                op: "=",
                num: Some(0.0),
                text: "0".into(),
                wild: false,
                kind: CritKind::Standard,
            },
            FValue::Number(n) => {
                if n.is_finite() {
                    let n = criteria_number(*n);
                    Crit {
                        op: "=",
                        num: Some(n),
                        text: crate::model::format_number(n),
                        wild: false,
                        kind: CritKind::Standard,
                    }
                } else {
                    Crit {
                        op: "=",
                        num: None,
                        text: String::new(),
                        wild: false,
                        kind: CritKind::NeverMatch,
                    }
                }
            }
            FValue::Bool(b) => Crit {
                op: "=",
                num: None,
                text: if *b { "true" } else { "false" }.into(),
                wild: false,
                kind: CritKind::ExactBool(*b),
            },
            FValue::Error(e) => Crit {
                op: "=",
                num: None,
                text: e.text().to_ascii_lowercase(),
                wild: false,
                kind: CritKind::ExactError(*e),
            },
            FValue::Text(s) => Crit::parse(s),
            FValue::Array(a) => Crit::from_fvalue(&a.get(0, 0)),
            FValue::Lambda(_) => Crit {
                op: "=",
                num: None,
                text: String::new(),
                wild: false,
                kind: CritKind::NeverMatch,
            },
        }
    }

    pub(crate) fn parse(crit: &str) -> Crit {
        if crit.is_empty() {
            return Crit {
                op: "=",
                num: None,
                text: String::new(),
                wild: false,
                kind: CritKind::BlankOrEmptyStr,
            };
        }
        let (op, rest) = if let Some(x) = crit.strip_prefix(">=") {
            (">=", x)
        } else if let Some(x) = crit.strip_prefix("<=") {
            ("<=", x)
        } else if let Some(x) = crit.strip_prefix("<>") {
            ("<>", x)
        } else if let Some(x) = crit.strip_prefix('>') {
            (">", x)
        } else if let Some(x) = crit.strip_prefix('<') {
            ("<", x)
        } else if let Some(x) = crit.strip_prefix('=') {
            ("=", x)
        } else {
            ("=", crit)
        };
        if rest.is_empty() {
            let kind = match op {
                "=" => CritKind::EmptyOnly,
                "<>" => CritKind::NonEmpty,
                _ => CritKind::NeverMatch,
            };
            return Crit {
                op,
                num: None,
                text: String::new(),
                wild: false,
                kind,
            };
        }
        if let Some(n) = super::value::parse_excel_criteria_number(rest) {
            let n = criteria_number(n);
            return Crit {
                op,
                num: Some(n),
                text: rest.to_lowercase(),
                wild: false,
                kind: CritKind::Standard,
            };
        }
        if rest.eq_ignore_ascii_case("true") {
            return Crit {
                op,
                num: None,
                text: "true".into(),
                wild: false,
                kind: CritKind::ExactBool(true),
            };
        }
        if rest.eq_ignore_ascii_case("false") {
            return Crit {
                op,
                num: None,
                text: "false".into(),
                wild: false,
                kind: CritKind::ExactBool(false),
            };
        }
        if rest.starts_with('#')
            && rest.trim() == rest
            && let Some(e) = ErrKind::from_text(rest)
        {
            return Crit {
                op,
                num: None,
                text: e.text().to_ascii_lowercase(),
                wild: false,
                kind: CritKind::ExactError(e),
            };
        }
        Crit {
            op,
            num: None,
            text: rest.to_lowercase(),
            wild: crit_is_wildcard(rest),
            kind: CritKind::Standard,
        }
    }

    #[inline]
    fn cmp_num(&self, n: f64, t: f64) -> bool {
        let n = criteria_number(n);
        match self.op {
            ">=" => n >= t,
            "<=" => n <= t,
            ">" => n > t,
            "<" => n < t,
            "<>" => n != t,
            _ => n == t,
        }
    }

    #[inline]
    fn cmp_bool(&self, b: bool, target: bool) -> bool {
        match self.op {
            ">=" => b >= target,
            "<=" => b <= target,
            ">" => b > target,
            "<" => b < target,
            "<>" => b != target,
            _ => b == target,
        }
    }

    #[inline]
    pub(crate) fn matches(&self, v: &FValue) -> bool {
        match self.kind {
            CritKind::NeverMatch => return false,
            CritKind::EmptyOnly => return matches!(v, FValue::Empty),
            CritKind::NonEmpty => return !matches!(v, FValue::Empty),
            CritKind::BlankOrEmptyStr => {
                return matches!(v, FValue::Empty)
                    || matches!(v, FValue::Text(s) if s.is_empty());
            }
            CritKind::ExactBool(target) => {
                return match v {
                    FValue::Bool(b) => self.cmp_bool(*b, target),
                    _ => self.op == "<>",
                };
            }
            CritKind::ExactError(target) => {
                return match v {
                    FValue::Error(e) => {
                        let eq = *e == target || e.text() == target.text();
                        match self.op {
                            "=" => eq,
                            "<>" => !eq,
                            _ => false,
                        }
                    }
                    _ => self.op == "<>",
                };
            }
            CritKind::Standard => {}
        }
        if let Some(t) = self.num {
            let n = match v {
                FValue::Number(n) => *n,
                FValue::Text(s) if self.op == "=" => {
                    match super::value::parse_excel_criteria_number(s) {
                        Some(n) => n,
                        None => return false,
                    }
                }
                _ => return self.op == "<>",
            };
            return self.cmp_num(n, t);
        }
        match v {
            FValue::Text(s) => {
                if self.wild && matches!(self.op, "=" | "<>") {
                    let m = wildcard_match_ci(&self.text, s);
                    return if self.op == "<>" { !m } else { m };
                }
                let ord = super::value::compare_text(s, &self.text);
                match self.op {
                    "<>" => !ord.is_eq(),
                    ">" => ord.is_gt(),
                    "<" => ord.is_lt(),
                    ">=" => !ord.is_lt(),
                    "<=" => !ord.is_gt(),
                    _ => ord.is_eq(),
                }
            }
            FValue::Empty | FValue::Number(_) | FValue::Bool(_) | FValue::Error(_) => {
                self.op == "<>"
            }
            _ => self.op == "<>",
        }
    }

    /// Zero-conversion criterion match directly on a raw `f64` from `ColSlab::Numbers`.
    #[inline]
    pub(crate) fn matches_number(&self, n: f64) -> bool {
        match self.kind {
            CritKind::NeverMatch | CritKind::EmptyOnly | CritKind::BlankOrEmptyStr => false,
            CritKind::NonEmpty => true,
            CritKind::ExactBool(_) | CritKind::ExactError(_) => self.op == "<>",
            CritKind::Standard => match self.num {
                Some(t) => self.cmp_num(n, t),
                None => self.op == "<>",
            },
        }
    }

    /// Zero-conversion criterion match directly on a stored `crate::Value` in a Sheet page slab.
    #[inline]
    pub(crate) fn matches_value(&self, v: &crate::Value) -> bool {
        match self.kind {
            CritKind::NeverMatch => return false,
            CritKind::EmptyOnly => return matches!(v, crate::Value::Empty),
            CritKind::NonEmpty => return !matches!(v, crate::Value::Empty),
            CritKind::BlankOrEmptyStr => {
                return matches!(v, crate::Value::Empty)
                    || matches!(v, crate::Value::Text(s) if s.is_empty());
            }
            CritKind::ExactBool(target) => {
                return match v {
                    crate::Value::Bool(b) => self.cmp_bool(*b, target),
                    _ => self.op == "<>",
                };
            }
            CritKind::ExactError(target) => {
                return match v {
                    crate::Value::Error(e) => {
                        let eq = *e == target || e.text() == target.text();
                        match self.op {
                            "=" => eq,
                            "<>" => !eq,
                            _ => false,
                        }
                    }
                    _ => self.op == "<>",
                };
            }
            CritKind::Standard => {}
        }
        if let Some(t) = self.num {
            let n = match v {
                crate::Value::Number(n) => *n,
                crate::Value::Text(s) if self.op == "=" => {
                    match super::value::parse_excel_criteria_number(s) {
                        Some(n) => n,
                        None => return false,
                    }
                }
                _ => return self.op == "<>",
            };
            return self.cmp_num(n, t);
        }
        match v {
            crate::Value::Text(s) => {
                if self.wild && matches!(self.op, "=" | "<>") {
                    let m = wildcard_match_ci(&self.text, s);
                    return if self.op == "<>" { !m } else { m };
                }
                let ord = super::value::compare_text(s, &self.text);
                match self.op {
                    "<>" => !ord.is_eq(),
                    ">" => ord.is_gt(),
                    "<" => ord.is_lt(),
                    ">=" => !ord.is_lt(),
                    "<=" => !ord.is_gt(),
                    _ => ord.is_eq(),
                }
            }
            crate::Value::Empty
            | crate::Value::Number(_)
            | crate::Value::Bool(_)
            | crate::Value::Error(_) => self.op == "<>",
        }
    }

    /// Legacy multi-condition functions coerce numeric text, blanks and booleans through
    /// to_number. Retain those rules when sharing the compiled criterion.
    pub(super) fn matches_coerced(&self, v: &FValue) -> bool {
        if self.kind != CritKind::Standard {
            return self.matches(v);
        }
        if let Some(target) = self.num {
            let Ok(n) = v.to_number() else { return self.op == "<>" };
            return self.cmp_num(n, target);
        }
        if let FValue::Number(n) = v
            && n.is_finite()
            && !self.wild
            && matches!(self.op, "=" | "<>")
        {
            return self.op == "<>";
        }
        let display;
        let text = match v {
            FValue::Text(s) => s.as_ref(), FValue::Empty => "",
            FValue::Bool(true) => "true", FValue::Bool(false) => "false",
            _ => { display = v.display(); &display }
        };
        self.matches_coerced_text(text)
    }

    pub(super) fn matches_coerced_text(&self, text: &str) -> bool {
        if self.wild && matches!(self.op, "=" | "<>") {
            let matched = wildcard_match_ci(&self.text, text);
            return matched == (self.op == "=");
        }
        let order = super::value::compare_text(text, &self.text);
        match self.op {
            "<>" => !order.is_eq(), ">" => order.is_gt(), "<" => order.is_lt(),
            ">=" => !order.is_lt(), "<=" => !order.is_gt(), _ => order.is_eq(),
        }
    }
}

/// Pre-normalize a wildcard pattern once before a multi-row scan so `wildcard_match_ci`
/// never re-allocates per row when `pat` contains Greek `'Σ'`, while keeping ASCII and
/// non-sigma patterns zero-allocation.
#[inline]
pub(crate) fn prepare_wildcard_pat(pat: &str) -> std::borrow::Cow<'_, str> {
    if pat.contains('Σ') {
        std::borrow::Cow::Owned(pat.to_lowercase())
    } else {
        std::borrow::Cow::Borrowed(pat)
    }
}

/// 统一零分配、线性双指针大小写不敏感通配符匹配：支持 `*`、`?` 与 `~` 转义，
/// 无 `Vec<char>` 堆分配，无多重 `*` 指数级回溯，且保持希腊词尾 `Σ -> ς` 上下文语义。
pub(crate) fn wildcard_match_ci(pat: &str, s: &str) -> bool {
    if s.is_ascii() && pat.is_ascii() {
        return wildcard_ascii_ci(s.as_bytes(), pat.as_bytes());
    }
    let s_cow: std::borrow::Cow<'_, str> = if s.contains('Σ') {
        std::borrow::Cow::Owned(s.to_lowercase())
    } else {
        std::borrow::Cow::Borrowed(s)
    };
    let p_cow: std::borrow::Cow<'_, str> = if pat.contains('Σ') {
        std::borrow::Cow::Owned(pat.to_lowercase())
    } else {
        std::borrow::Cow::Borrowed(pat)
    };
    wildcard_unicode_ci(&s_cow, &p_cow)
}

fn wildcard_ascii_ci(text: &[u8], pat: &[u8]) -> bool {
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;
    while ti < text.len() {
        if pi < pat.len() {
            match pat[pi] {
                b'*' => {
                    while pi < pat.len() && pat[pi] == b'*' {
                        pi += 1;
                    }
                    if pi == pat.len() {
                        return true;
                    }
                    star_pi = Some(pi);
                    star_ti = ti;
                    continue;
                }
                b'?' => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                b'~' => {
                    // Excel 16 规则：通配符模式下 ~ 转义其后任意字符，尾部孤立 ~ 忽略
                    if pi + 1 < pat.len() {
                        let lit = pat[pi + 1];
                        if text[ti].eq_ignore_ascii_case(&lit) {
                            ti += 1;
                            pi += 2;
                            continue;
                        }
                    }
                }
                c if text[ti].eq_ignore_ascii_case(&c) => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    if pi + 1 == pat.len() && pat[pi] == b'~' {
        pi += 1;
    }
    pi == pat.len()
}

fn wildcard_unicode_ci(text: &str, pat: &str) -> bool {
    let lower_fn: fn(char) -> std::char::ToLowercase = char::to_lowercase;
    let mut t_it = text.chars().flat_map(lower_fn);
    let mut p_it = pat.chars().flat_map(lower_fn);
    let mut star: Option<(
        std::iter::FlatMap<std::str::Chars<'_>, std::char::ToLowercase, fn(char) -> std::char::ToLowercase>,
        std::iter::FlatMap<std::str::Chars<'_>, std::char::ToLowercase, fn(char) -> std::char::ToLowercase>,
    )> = None;
    loop {
        let mut p_peek = p_it.clone();
        match p_peek.next() {
            Some('*') => {
                p_it = p_peek;
                loop {
                    let mut next_p = p_it.clone();
                    if next_p.next() == Some('*') {
                        p_it = next_p;
                    } else {
                        break;
                    }
                }
                if p_it.clone().next().is_none() {
                    return true;
                }
                star = Some((t_it.clone(), p_it.clone()));
                continue;
            }
            Some('?') => {
                if t_it.next().is_some() {
                    p_it = p_peek;
                    continue;
                }
            }
            Some('~') => {
                let mut after_tilde = p_peek.clone();
                match after_tilde.next() {
                    Some(lit) => {
                        let mut t_peek = t_it.clone();
                        if t_peek.next() == Some(lit) {
                            t_it = t_peek;
                            p_it = after_tilde;
                            continue;
                        }
                    }
                    None => {
                        if t_it.clone().next().is_none() {
                            return true;
                        }
                    }
                }
            }
            Some(pc) => {
                let mut t_peek = t_it.clone();
                if t_peek.next() == Some(pc) {
                    t_it = t_peek;
                    p_it = p_peek;
                    continue;
                }
            }
            None => {
                if t_it.clone().next().is_none() {
                    return true;
                }
            }
        }
        let Some((retry_t, retry_p)) = star.as_mut() else {
            return false;
        };
        if retry_t.next().is_none() {
            return false;
        }
        t_it = retry_t.clone();
        p_it = retry_p.clone();
    }
}

#[allow(dead_code)]
pub(crate) fn match_criteria(v: &FValue, crit: &str) -> bool {
    Crit::parse(crit).matches(v)
}

// ---------------------------------------------------------------- 1-based 行列参数

pub(crate) fn index_arg(args: &[Arg], i: usize) -> Result<usize, ErrKind> {
    let n = num(args, i)?;
    if n < 1.0 {
        return Err(ErrKind::Value);
    }
    Ok(n as usize - 1)
}

pub(crate) fn range_dims(a: &Arg) -> (usize, usize) {
    match a {
        Arg::Range { rows, cols, .. } => (*rows, *cols),
        Arg::Val(FValue::Array(arr)) => (arr.rows, arr.cols),
        Arg::Val(_) => (1, 1),
    }
}

#[derive(Clone, Copy, Hash, Eq, PartialEq)]
pub(super) enum LookupKind {
    Number,
    Text,
    Bool,
    /// XLOOKUP/XMATCH binary search operates on all non-error values in total order
    /// (`Number < Text < Bool < Empty`).
    AnyNonError,
}

impl LookupKind {
    pub(super) fn of(key: &FValue) -> Option<Self> {
        match key {
            FValue::Empty | FValue::Number(_) => Some(Self::Number),
            FValue::Text(_) => Some(Self::Text),
            FValue::Bool(_) => Some(Self::Bool),
            _ => None,
        }
    }

    /// Empty table cells, errors and other types have no position in legacy MATCH/VLOOKUP
    /// ordered sequences; `AnyNonError` includes all non-error values (including Empty)
    /// for XLOOKUP/XMATCH binary search.
    pub(super) fn positions(self, data: &[FValue], len: usize, stride: usize) -> Option<Vec<usize>> {
        self.positions_with_desc_sorted(data, len, stride).0
    }

    /// Single-pass filter returning `(positions, is_desc_sorted)`.
    /// `is_desc_sorted` is true iff the filtered sequence is monotonically non-increasing
    /// (with exact IEEE-754 `>=` for numbers so fuzzy `FValue::compare` tolerance remains
    /// strictly monotonic for every needle), enabling O(log N) binary search for `MATCH(..., -1)`
    /// while preserving exact early-stop linear scan semantics on unsorted data.
    pub(super) fn positions_with_desc_sorted(
        self,
        data: &[FValue],
        len: usize,
        stride: usize,
    ) -> (Option<Vec<usize>>, bool) {
        use std::cmp::Ordering;
        let mut positions: Option<Vec<usize>> = None;
        let mut is_desc_sorted = true;
        let mut prev: Option<&FValue> = None;
        for i in 0..len {
            let v = data.get(i * stride);
            let eligible = v.is_some_and(|v| match self {
                Self::AnyNonError => {
                    !matches!(v, FValue::Error(_) | FValue::Array(_) | FValue::Lambda(_))
                }
                _ => !matches!(v, FValue::Empty) && Self::of(v) == Some(self),
            });
            if eligible {
                let cur = v.unwrap();
                if is_desc_sorted
                    && let Some(p) = prev
                {
                    let non_inc = match (p, cur) {
                        (FValue::Number(a), FValue::Number(b)) => a >= b,
                        _ => matches!(p.compare(cur), Ok(Ordering::Greater | Ordering::Equal)),
                    };
                    if !non_inc {
                        is_desc_sorted = false;
                    }
                }
                prev = Some(cur);
            }
            match &mut positions {
                Some(indices) if eligible => Vec::push(indices, i),
                None if !eligible => positions = Some((0..i).collect()),
                _ => {}
            }
        }
        (positions, is_desc_sorted)
    }
}

pub(super) fn search_sorted_fast(
    data: &[FValue],
    len: usize,
    stride: usize,
    positions: Option<&[usize]>,
    needle: &FValue,
    ascending: bool,
    is_desc_sorted: bool,
) -> Option<usize> {
    use std::cmp::Ordering;
    let needle = if matches!(needle, FValue::Empty) { &FValue::Number(0.0) } else { needle };
    let index = |i| positions.map_or(i, |p| p[i]);
    let count = positions.map_or(len, |p| p.len());
    if count == 0 {
        return None;
    }
    if !ascending {
        if is_desc_sorted {
            // Mathematically identical to the early-stop linear scan on any non-increasing
            // sequence `a[0] >= a[1] >= ... >= a[count-1]`: find first `lo` with `a[lo] <= needle`;
            // if `a[lo] == needle` return `Some(index(lo))` (first exact match), else return
            // `lo - 1` (last element strictly `> needle`), or `None` if `lo == 0`.
            let (mut lo, mut hi) = (0usize, count);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                match data[index(mid) * stride].compare(needle).ok()? {
                    Ordering::Greater => lo = mid + 1,
                    Ordering::Equal | Ordering::Less => hi = mid,
                }
            }
            if lo < count
                && matches!(data[index(lo) * stride].compare(needle), Ok(Ordering::Equal))
            {
                return Some(index(lo));
            }
            return lo.checked_sub(1).map(index);
        }
        // Excel `MATCH(..., -1)` 从索引 0 起线性早停扫描（用于未排序序列）：
        // - 首个精确匹配立即返回；
        // - 遇到 `< needle` 立即停止并返回之前最后一个 `> needle` 的位置。
        let mut best = None;
        for i in 0..count {
            let idx = index(i);
            match data[idx * stride].compare(needle).ok()? {
                Ordering::Greater => best = Some(idx),
                Ordering::Equal => return Some(idx),
                Ordering::Less => break,
            }
        }
        return best;
    }
    // Excel 升序近似查找：闭区间 `[0, count - 1]` 二分（`mid = (lo + hi) / 2`），
    // 命中相等项时线性向后推进至最后一个连续相等项并立即返回。
    let (mut lo, mut hi) = (0usize, count - 1);
    let mut best = None;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        match data[index(mid) * stride].compare(needle).ok()? {
            Ordering::Equal => {
                let mut k = mid;
                while k + 1 < count
                    && matches!(data[index(k + 1) * stride].compare(needle), Ok(Ordering::Equal))
                {
                    k += 1;
                }
                return Some(index(k));
            }
            Ordering::Less => {
                best = Some(index(mid));
                lo = mid + 1;
            }
            Ordering::Greater => {
                if mid == 0 {
                    break;
                }
                hi = mid - 1;
            }
        }
    }
    best
}

pub(super) fn approximate_match(data: &[FValue], len: usize, stride: usize, needle: &FValue, ascending: bool) -> Option<usize> {
    let (positions, is_desc_sorted) = LookupKind::of(needle)?.positions_with_desc_sorted(data, len, stride);
    search_sorted_fast(data, len, stride, positions.as_deref(), needle, ascending, is_desc_sorted)
}

/// Build a deduplicated ascending index `(value, first_idx, last_idx)` ordered by `xlookup_cmp`
/// (excluding Error / Array / Lambda cells) for O(log N) `XLOOKUP` / `XMATCH` approximate
/// lookup (`match_mode = -1` or `1`, `search_mode = 1` or `-1`).
pub(super) fn xlookup_build_sorted_index(
    data: &[FValue],
    len: usize,
    stride: usize,
) -> Vec<(FValue, usize, usize)> {
    use std::cmp::Ordering;
    let mut items: Vec<(FValue, usize)> = Vec::with_capacity(len);
    for i in 0..len {
        let Some(v) = data.get(i * stride) else { continue };
        if matches!(v, FValue::Error(_) | FValue::Array(_) | FValue::Lambda(_)) {
            continue;
        }
        items.push((v.clone(), i));
    }
    items.sort_by(|(a, ia), (b, ib)| {
        xlookup_cmp(a, b)
            .unwrap_or(Ordering::Equal)
            .then_with(|| ia.cmp(ib))
    });
    let mut out: Vec<(FValue, usize, usize)> = Vec::with_capacity(items.len());
    for (v, idx) in items {
        if let Some(last) = out.last_mut()
            && matches!(xlookup_cmp(&last.0, &v), Ok(Ordering::Equal))
        {
            last.2 = idx;
        } else {
            out.push((v, idx, idx));
        }
    }
    out.shrink_to_fit();
    out
}

pub(super) fn xlookup_search_sorted_approx(
    sorted: &[(FValue, usize, usize)],
    needle: &FValue,
    match_mode: i64,
    search_mode: i64,
) -> Result<Option<usize>, ErrKind> {
    use std::cmp::Ordering;
    if !matches!(match_mode, -1 | 1) || !matches!(search_mode, -1 | 1) {
        return Err(ErrKind::Value);
    }
    if matches!(needle, FValue::Error(_)) || sorted.is_empty() {
        return Ok(None);
    }
    let forward = search_mode >= 0;
    let pick = |entry: &(FValue, usize, usize)| if forward { entry.1 } else { entry.2 };
    let lo = sorted.partition_point(|(v, _, _)| matches!(xlookup_cmp(v, needle), Ok(Ordering::Less)));
    if lo < sorted.len() && matches!(xlookup_cmp(&sorted[lo].0, needle), Ok(Ordering::Equal)) {
        return Ok(Some(pick(&sorted[lo])));
    }
    if match_mode == -1 {
        Ok(lo.checked_sub(1).map(|k| pick(&sorted[k])))
    } else {
        Ok((lo < sorted.len()).then(|| pick(&sorted[lo])))
    }
}

/// Excel XLOOKUP / XMATCH total ordering: `Number < Text < Bool < Empty`.
/// Errors cannot be ordered and return `Err`.
#[inline]
pub(super) fn xlookup_cmp(a: &FValue, b: &FValue) -> Result<std::cmp::Ordering, ErrKind> {
    use std::cmp::Ordering;
    match (a, b) {
        (FValue::Error(e), _) | (_, FValue::Error(e)) => Err(*e),
        (FValue::Number(a), FValue::Number(b)) => Ok(a.partial_cmp(b).unwrap_or(Ordering::Equal)),
        (FValue::Text(a), FValue::Text(b)) => {
            if a.is_ascii() && b.is_ascii() {
                Ok(super::value::compare_text(a,b))
            } else {
                Ok(crate::collate::formula_text_key(a, true).cmp(&crate::collate::formula_text_key(b, true)))
            }
        }
        (FValue::Empty, FValue::Empty) => Ok(Ordering::Equal),
        (FValue::Empty, _) => Ok(Ordering::Greater),
        (_, FValue::Empty) => Ok(Ordering::Less),
        _ => a.compare(b),
    }
}

#[derive(Clone, Copy)]
pub(super) enum XLookupPositions<'a> {
    /// Caller has not pre-filtered error cells yet; compute once if `search_mode.abs() == 2`.
    Uncomputed,
    /// Caller already verified every slot `0..len` is non-error; index directly in O(log N).
    Dense,
    /// Caller pre-filtered valid non-error indices into this sorted slice.
    Filtered(&'a [usize]),
}

impl<'a> XLookupPositions<'a> {
    #[inline]
    pub(super) fn from_precomputed(pos: Option<&'a [usize]>) -> Self {
        match pos {
            Some(slice) => Self::Filtered(slice),
            None => Self::Dense,
        }
    }
}

pub(super) fn xlookup_search(
    data: &[FValue],
    len: usize,
    stride: usize,
    positions: XLookupPositions<'_>,
    needle: &FValue,
    match_mode: i64,
    search_mode: i64,
) -> Result<Option<usize>, ErrKind> {
    use std::cmp::Ordering;
    if !matches!(match_mode, -1..=2) || !matches!(search_mode, -2 | -1 | 1 | 2) {
        return Err(ErrKind::Value);
    }
    if match_mode == 2 && search_mode.abs() == 2 {
        return Err(ErrKind::Value);
    }
    if search_mode.abs() == 2 {
        let ascending = search_mode == 2;
        let owned_pos;
        let pos = match positions {
            XLookupPositions::Dense => None,
            XLookupPositions::Filtered(p) => Some(p),
            XLookupPositions::Uncomputed => {
                owned_pos = LookupKind::AnyNonError.positions(data, len, stride);
                owned_pos.as_deref()
            }
        };
        let index = |i: usize| pos.map_or(i, |p| p[i]);
        let count = pos.map_or(len, |p| p.len());
        if count == 0 {
            return Ok(None);
        }
        let desc_exact = !ascending && match_mode == 0;
        let (mut lo, mut hi) = (0usize, count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let Ok(ord) = xlookup_cmp(&data[index(mid) * stride], needle) else {
                return Ok(None);
            };
            let go_right = if ascending {
                ord.is_lt()
            } else if desc_exact {
                !ord.is_lt()
            } else {
                ord.is_gt()
            };
            if go_right {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if desc_exact {
            return Ok(lo.checked_sub(1).filter(|&i| {
                matches!(xlookup_cmp(&data[index(i) * stride], needle), Ok(Ordering::Equal))
            }).map(index));
        }
        if lo < count && matches!(xlookup_cmp(&data[index(lo) * stride], needle), Ok(Ordering::Equal)) {
            return Ok(Some(index(lo)));
        }
        return Ok(match (match_mode, ascending) {
            (0, _) => None,
            (-1, true) => lo.checked_sub(1).map(index),
            (1, true) => (lo < count).then(|| index(lo)),
            (-1, false) => (lo < count).then(|| index(lo)),
            (1, false) => lo.checked_sub(1).map(index),
            _ => None,
        });
    }

    let forward = search_mode >= 0;
    let wild_pat = if match_mode == 2 {
        match needle {
            FValue::Text(b) => Some(prepare_wildcard_pat(b)),
            _ => None,
        }
    } else {
        None
    };
    let mut best: Option<(usize, &FValue)> = None;
    for step in 0..len {
        let i = if forward { step } else { len - 1 - step };
        let Some(cell) = data.get(i * stride) else { continue };
        if match_mode == 2 {
            let hit = match (cell, wild_pat.as_deref()) {
                (FValue::Text(a), Some(p)) => wildcard_match_ci(p, a),
                _ => matches!(xlookup_cmp(cell, needle), Ok(Ordering::Equal)),
            };
            if hit {
                return Ok(Some(i));
            }
            continue;
        }
        if match_mode == 0 {
            if matches!(xlookup_cmp(cell, needle), Ok(Ordering::Equal)) {
                return Ok(Some(i));
            }
            continue;
        }
        let Ok(ord) = xlookup_cmp(cell, needle) else { continue };
        match ord {
            Ordering::Equal => return Ok(Some(i)),
            Ordering::Less if match_mode == -1 => {
                let replace = match best {
                    None => true,
                    Some((_, prev)) => matches!(xlookup_cmp(cell, prev), Ok(Ordering::Greater)),
                };
                if replace {
                    best = Some((i, cell));
                }
            }
            Ordering::Greater if match_mode == 1 => {
                let replace = match best {
                    None => true,
                    Some((_, prev)) => matches!(xlookup_cmp(cell, prev), Ok(Ordering::Less)),
                };
                if replace {
                    best = Some((i, cell));
                }
            }
            _ => {}
        }
    }
    Ok(best.map(|(i, _)| i))
}

pub(crate) fn range_get(a: &Arg, r: usize, c: usize) -> FValue {
    match a {
        Arg::Range { values, rows, cols } => {
            if r >= *rows || c >= *cols {
                FValue::Error(ErrKind::Ref)
            } else {
                values.get(r * cols + c).cloned().unwrap_or(FValue::Empty)
            }
        }
        Arg::Val(FValue::Array(arr)) => {
            if r >= arr.rows || c >= arr.cols {
                FValue::Error(ErrKind::Ref)
            } else {
                arr.get(r, c)
            }
        }
        Arg::Val(v) => {
            if r == 0 && c == 0 {
                v.clone()
            } else {
                FValue::Error(ErrKind::Ref)
            }
        }
    }
}

// ---------------------------------------------------------------- 分发

// Shift the decimal point in Excel's 15-significant-digit representation. Multiplying
// the binary value by 100 first would turn an exact monetary 0.29 into 28.999… .
pub(crate) fn truncate_decimal(n: f64, digits: f64) -> f64 {
    if n == 0.0 { return n; }
    let digits = digits.trunc();
    let exponent = n.abs().log10().floor();
    if exponent + digits >= 14.0 { return round_sig15(n); }
    if exponent + digits < -1.0 { return 0.0; }
    let factor = 10f64.powf(digits);
    let scaled = n * factor;
    if factor.is_finite() && factor > 0.0 && scaled.is_finite() {
        return round_sig15(scaled).trunc() / factor;
    }
    // Very small or large inputs may have a valid result even when 10^digits overflows.
    let scientific = format!("{n:.14e}");
    let (mantissa, exp) = scientific.split_once('e').unwrap();
    let kept = (exp.parse::<f64>().unwrap() + digits + 1.0).clamp(0.0, 15.0) as usize;
    if kept == 0 { return 0.0; }
    let mut seen = 0;
    let truncated: String = mantissa.chars().map(|ch| {
        if ch.is_ascii_digit() { seen += 1; }
        if seen > kept { '0' } else { ch }
    }).collect();
    format!("{truncated}e{exp}").parse().unwrap_or(n)
}

pub(crate) fn round_decimal(n: f64, digits: f64, up: bool) -> Result<f64, ErrKind> {
    if !n.is_finite() || !digits.is_finite() {
        return Err(ErrKind::Num);
    }
    if n == 0.0 {
        return Ok(0.0);
    }
    let d_trunc = digits.trunc();
    let exp = n.abs().log10().floor();
    if exp + d_trunc >= 15.0 {
        return Ok(n);
    }
    if exp + d_trunc < -1.0 {
        if !up {
            return Ok(0.0);
        }
        let step = 10f64.powf(-d_trunc);
        if !step.is_finite() {
            return Err(ErrKind::Num);
        }
        return Ok(n.signum() * step);
    }
    let d = d_trunc as i32;
    let apply = |scaled: f64| -> f64 {
        let x = round_sig15(scaled);
        if up {
            if x >= 0.0 { x.ceil() } else { x.floor() }
        } else {
            x.round()
        }
    };
    let out = if d >= 0 {
        if d <= 300 {
            let f = 10f64.powi(d);
            let scaled = n * f;
            if scaled.is_finite() {
                apply(scaled) / f
            } else {
                let d1 = d / 2;
                let f1 = 10f64.powi(d1);
                let f2 = 10f64.powi(d - d1);
                apply((n * f1) * f2) / f2 / f1
            }
        } else {
            let d1 = d / 2;
            let f1 = 10f64.powi(d1);
            let f2 = 10f64.powi(d - d1);
            apply((n * f1) * f2) / f2 / f1
        }
    } else {
        let neg_d = -d;
        if neg_d <= 300 {
            let f = 10f64.powi(neg_d);
            apply(n / f) * f
        } else {
            let d1 = neg_d / 2;
            let f1 = 10f64.powi(d1);
            let f2 = 10f64.powi(neg_d - d1);
            apply(n / f1 / f2) * f2 * f1
        }
    };
    if !out.is_finite() {
        Err(ErrKind::Num)
    } else {
        Ok(if out == 0.0 { 0.0 } else { out })
    }
}

/// Excel 的算术只保留 15 位有效数字：57*275.75*0.62 在二进制里是
/// 9745.004999999998，Excel 看到的是 9745.005，于是 ROUND 进位到 9745.01。
/// 先把中间结果收到 15 位有效数字，再按"四舍五入远离零"取整，才能对上。
pub(crate) fn round_sig15(x: f64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    let e = x.abs().log10().floor() as i32;
    let p = 14 - e;
    if p.abs() > 300 {
        return x;
    }
    let m = 10f64.powi(p);
    let y = x * m;
    if !y.is_finite() {
        return x;
    }
    y.round() / m
}

pub fn call(name: &str, args: &[Arg]) -> FValue {
    call_in(EvalCtx::from_ambient(), name, args)
}

pub(crate) fn call_in(ctx: EvalCtx, name: &str, args: &[Arg]) -> FValue {
    call_or_else_in(ctx, name, args, &mut || FValue::Error(ErrKind::Name))
}

#[allow(dead_code)]
pub(super) fn call_or_else(name: &str, args: &[Arg], unknown: &mut dyn FnMut() -> FValue) -> FValue {
    call_or_else_in(EvalCtx::from_ambient(), name, args, unknown)
}

pub(crate) fn call_id_in(ctx: EvalCtx, id: FuncId, name: &str, args: &[Arg]) -> FValue {
    call_by_id_in(ctx, id, name, args, &mut || FValue::Error(ErrKind::Name))
}

pub(super) fn call_or_else_in(
    ctx: EvalCtx,
    name: &str,
    args: &[Arg],
    unknown: &mut dyn FnMut() -> FValue,
) -> FValue {
    call_by_id_in(ctx, FuncId::from_upper(name), name, args, unknown)
}

/// Apply the same short-year and overflow policy to DATE in formulas,
/// data validation and conditional formatting.
fn excel_date(sys: DateSystem, y_raw: i64, m: i64, d: i64) -> Result<f64, ErrKind> {
    let y = if y_raw < 1900 { y_raw + 1900 } else { y_raw };
    // 允许月份、日期溢出（Excel 行为）
    let month_index = m.checked_sub(1).ok_or(ErrKind::Num)?;
    let y2 = y.checked_add(month_index.div_euclid(12)).ok_or(ErrKind::Num)?;
    let m2 = (month_index.rem_euclid(12) + 1) as u32;
    let y2_i32 = i32::try_from(y2).map_err(|_| ErrKind::Num)?;
    let base = date_to_serial_in(sys, y2_i32, m2, 1).ok_or(ErrKind::Num)?;
    let serial = base + d as f64 - 1.0;
    let max_serial = max_date_serial(sys) as f64;
    if !serial.is_finite()
        || serial < 0.0
        || serial > max_serial
        || (!sys.is_1904() && y2 < 1900 && serial == 0.0)
    {
        return Err(ErrKind::Num);
    }
    Ok(serial)
}

/// Fast path for literal DATE arguments. Expressions go through the evaluator.
pub(crate) fn literal_date(src: &str, sys: DateSystem) -> Option<f64> {
    if !src.get(..4)?.eq_ignore_ascii_case("DATE") {
        return None;
    }
    let mut parts = src[4..].trim_start().strip_prefix('(')?.strip_suffix(')')?.split(',');
    let y = parts.next()?.trim().parse::<i64>().ok()?;
    let m = parts.next()?.trim().parse::<i64>().ok()?;
    let d = parts.next()?.trim().parse::<i64>().ok()?;
    if parts.next().is_some() || !(0..10_000).contains(&y) {
        return None;
    }
    excel_date(sys, y, m, d).ok()
}

pub(super) fn call_by_id_in(
    ctx: EvalCtx,
    id: FuncId,
    name: &str,
    args: &[Arg],
    unknown: &mut dyn FnMut() -> FValue,
) -> FValue {
    match id {
        // ---------------- 数学 / 三角
        FuncId::Sum => r(|| {
            let mut sum = super::ExcelSum::default();
            for a in args {
                match a {
                    Arg::Val(FValue::Array(arr)) => {
                        for v in arr.data.iter() {
                            match v {
                                FValue::Number(n) => sum.push(*n),
                                FValue::Error(e) => return Err(*e),
                                _ => {}
                            }
                        }
                    }
                    Arg::Val(v) => match v {
                        FValue::Number(n) => sum.push(*n),
                        FValue::Bool(b) => {
                            sum.push(f64::from(*b));
                        }
                        FValue::Text(_) => sum.push(v.to_number()?),
                        FValue::Error(e) => return Err(*e),
                        FValue::Empty => sum.push(0.0),
                        FValue::Lambda(_) => return Err(ErrKind::Value),
                        FValue::Array(_) => unreachable!(),
                    },
                    Arg::Range { values, .. } => {
                        for v in values.iter() {
                            match v {
                                FValue::Number(n) => sum.push(*n),
                                FValue::Error(e) => return Err(*e),
                                _ => {}
                            }
                        }
                    }
                }
            }
            Ok(FValue::number(sum.finish()))
        }),
        FuncId::Product => r(|| {
            let v = numbers(args, 0)?;
            if v.is_empty() {
                Ok(FValue::number(0.0))
            } else {
                Ok(FValue::number(v.iter().product()))
            }
        }),
        FuncId::Abs => r(|| Ok(FValue::number(num(args, 0)?.abs()))),
        FuncId::Sign => r(|| {
            let n = num(args, 0)?;
            Ok(FValue::number(if n == 0.0 { 0.0 } else { n.signum() }))
        }),
        FuncId::Int => r(|| Ok(FValue::number(num(args, 0)?.floor()))),

        FuncId::Round => r(|| {
            let n = num(args, 0)?;
            let d = num(args, 1)?;
            Ok(FValue::number(round_decimal(n, d, false)?))
        }),
        FuncId::RoundUp => r(|| {
            let n = num(args, 0)?;
            let d = num(args, 1)?;
            Ok(FValue::number(round_decimal(n, d, true)?))
        }),
        FuncId::Trunc | FuncId::RoundDown => r(|| {
            let n = num(args, 0)?;
            let digits = if id == FuncId::Trunc { opt_num(args, 1, 0.0)? } else { num(args, 1)? };
            Ok(FValue::number(truncate_decimal(n, digits)))
        }),
        FuncId::Mod => r(|| {
            let a = num(args, 0)?;
            let b = num(args, 1)?;
            if b == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number(a - b * (a / b).floor()))
        }),
        FuncId::Quotient => r(|| {
            let a = num(args, 0)?;
            let b = num(args, 1)?;
            if b == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number((a / b).trunc()))
        }),
        FuncId::Power => r(|| {
            let a = num(args, 0)?;
            let b = num(args, 1)?;
            if a == 0.0 {
                if b == 0.0 {
                    return Err(ErrKind::Num);
                }
                if b < 0.0 {
                    return Err(ErrKind::Div0);
                }
            }
            Ok(FValue::number(a.powf(b)))
        }),
        FuncId::Sqrt => r(|| {
            let n = num(args, 0)?;
            if n < 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(n.sqrt()))
        }),
        FuncId::SqrtPi => r(|| {
            let n = num(args, 0)?;
            if n < 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((n * std::f64::consts::PI).sqrt()))
        }),
        FuncId::Exp => r(|| Ok(FValue::number(num(args, 0)?.exp()))),
        FuncId::Ln => r(|| {
            let n = num(args, 0)?;
            if n <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(n.ln()))
        }),
        FuncId::Log10 => r(|| {
            let n = num(args, 0)?;
            if n <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(n.log10()))
        }),
        FuncId::Log => r(|| {
            let n = num(args, 0)?;
            let b = opt_num(args, 1, 10.0)?;
            if n <= 0.0 || b <= 0.0 {
                return Err(ErrKind::Num);
            }
            if b == 1.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number(n.log(b)))
        }),
        FuncId::Pi => FValue::number(std::f64::consts::PI),
        FuncId::Sin => r(|| Ok(FValue::number(num(args, 0)?.sin()))),
        FuncId::Cos => r(|| Ok(FValue::number(num(args, 0)?.cos()))),
        FuncId::Tan => r(|| Ok(FValue::number(num(args, 0)?.tan()))),
        FuncId::Asin => r(|| Ok(FValue::number(num(args, 0)?.asin()))),
        FuncId::Acos => r(|| Ok(FValue::number(num(args, 0)?.acos()))),
        FuncId::Atan => r(|| Ok(FValue::number(num(args, 0)?.atan()))),
        FuncId::Atan2 => r(|| {
            let x = num(args, 0)?;
            let y = num(args, 1)?;
            if x == 0.0 && y == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number(y.atan2(x)))
        }),
        FuncId::Sinh => r(|| Ok(FValue::number(num(args, 0)?.sinh()))),
        FuncId::Cosh => r(|| Ok(FValue::number(num(args, 0)?.cosh()))),
        FuncId::Tanh => r(|| Ok(FValue::number(num(args, 0)?.tanh()))),
        FuncId::Degrees => r(|| Ok(FValue::number(num(args, 0)?.to_degrees()))),
        FuncId::Radians => r(|| Ok(FValue::number(num(args, 0)?.to_radians()))),
        FuncId::Fact => r(|| {
            let n_raw = num(args, 0)?;
            if !n_raw.is_finite() || n_raw < 0.0 || n_raw >= 171.0 {
                return Err(ErrKind::Num);
            }
            let n = n_raw.trunc() as u64;
            let mut v = 1.0f64;
            for i in 2..=n {
                v *= i as f64;
                if v.is_infinite() {
                    return Err(ErrKind::Num);
                }
            }
            Ok(FValue::number(v))
        }),
        FuncId::Gcd => r(|| {
            const MAX_INT: f64 = 9_007_199_254_740_992.0; // 2^53
            let v = atp_int_list(args)?;
            let mut g = 0u64;
            for x in v {
                if !x.is_finite() || x < 0.0 || x.trunc() > MAX_INT {
                    return Err(ErrKind::Num);
                }
                let mut a = g;
                let mut b = x.trunc() as u64;
                while b != 0 {
                    let t = a % b;
                    a = b;
                    b = t;
                }
                g = a;
            }
            Ok(FValue::number(g as f64))
        }),
        FuncId::Lcm => r(|| {
            const MAX_INT: f64 = 9_007_199_254_740_992.0; // 2^53
            const MAX_INT_U128: u128 = 9_007_199_254_740_992;
            let v = atp_int_list(args)?;
            let mut l: u128 = 1;
            let mut has_zero = false;
            for x in v {
                if !x.is_finite() || x < 0.0 || x.trunc() > MAX_INT {
                    return Err(ErrKind::Num);
                }
                let xu = x.trunc() as u128;
                if xu == 0 {
                    has_zero = true;
                    continue;
                }
                if !has_zero {
                    let mut a = l;
                    let mut b = xu;
                    while b != 0 {
                        let t = a % b;
                        a = b;
                        b = t;
                    }
                    l = (l / a).checked_mul(xu).ok_or(ErrKind::Num)?;
                    if l > MAX_INT_U128 {
                        return Err(ErrKind::Num);
                    }
                }
            }
            Ok(FValue::number(if has_zero { 0.0 } else { l as f64 }))
        }),
        FuncId::Combin => r(|| {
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
            // C(n,k)=C(n,n-k)。在 f64 域内按较小一侧累乘，避免大数截断到 i64::MAX，且在超过 ~515 项前必然溢出退出。
            let m = k.min(n - k);
            let mut v = 1.0f64;
            let mut i = 0.0f64;
            while i < m {
                v = v * (n - i) / (i + 1.0);
                if !v.is_finite() {
                    return Err(ErrKind::Num);
                }
                i += 1.0;
            }
            Ok(FValue::number(v))
        }),
        FuncId::Ceiling => r(|| {
            let n = num(args, 0)?;
            let s = if args.len() >= 2 { num(args, 1)? } else { 1.0 };
            if n == 0.0 || s == 0.0 {
                return Ok(FValue::number(0.0));
            }
            if n > 0.0 && s < 0.0 {
                return Err(ErrKind::Num);
            }
            let units = round_sig15(n / s);
            Ok(FValue::number(units.ceil() * s))
        }),
        FuncId::Floor => r(|| {
            let n = num(args, 0)?;
            let s = if args.len() >= 2 { num(args, 1)? } else { 1.0 };
            if s == 0.0 {
                return if n == 0.0 {
                    Ok(FValue::number(0.0))
                } else {
                    Err(ErrKind::Div0)
                };
            }
            if n == 0.0 {
                return Ok(FValue::number(0.0));
            }
            if n > 0.0 && s < 0.0 {
                return Err(ErrKind::Num);
            }
            let units = round_sig15(n / s);
            Ok(FValue::number(units.floor() * s))
        }),
        FuncId::CeilingMath | FuncId::FloorMath => r(|| {
            let n = num(args, 0)?;
            let step = opt_num(args, 1, 1.0)?.abs();
            let mode = opt_num(args, 2, 0.0)?;
            if step == 0.0 { return Ok(FValue::number(0.0)); }
            let units = round_sig15(n / step);
            let up = (id == FuncId::CeilingMath) != (n < 0.0 && mode != 0.0);
            Ok(FValue::number(if up { units.ceil() } else { units.floor() } * step))
        }),
        FuncId::MRound => r(|| {
            let n = num(args, 0)?;
            let s = num(args, 1)?;
            if s == 0.0 || n == 0.0 {
                return Ok(FValue::number(0.0));
            }
            if (n > 0.0) != (s > 0.0) {
                return Err(ErrKind::Num);
            }
            let units = round_sig15(n / s);
            Ok(FValue::number(units.round() * s))
        }),
        FuncId::Even => r(|| {
            let n = num(args, 0)?;
            let v = (n.abs() / 2.0).ceil() * 2.0;
            Ok(FValue::number(if n < 0.0 { -v } else { v }))
        }),
        FuncId::Odd => r(|| {
            let n = num(args, 0)?;
            let mut v = n.abs().ceil();
            if v % 2.0 == 0.0 {
                v += 1.0;
            }
            Ok(FValue::number(if n < 0.0 { -v } else { v }))
        }),
        FuncId::Rand => FValue::number(rand_f64()),
        FuncId::RandBetween => r(|| {
            let a = checked_i64_trunc(num(args, 0)?)?;
            let b = checked_i64_trunc(num(args, 1)?)?;
            if a > b {
                return Err(ErrKind::Num);
            }
            let span = (b as f64 - a as f64) + 1.0;
            Ok(FValue::number((a as f64 + (rand_f64() * span).floor()).min(b as f64)))
        }),
        FuncId::SumSq => r(|| Ok(FValue::number(numbers(args, 0)?.iter().map(|x| x * x).sum()))),
        FuncId::SumProduct => r(|| {
            // 先传播直接标量错误（如 SUMPRODUCT(1/0, A1:A3) -> #DIV/0!），再严格要求各参数同形（1×1 不广播）
            for a in args {
                if let Arg::Val(FValue::Error(e)) = a {
                    return Err(*e);
                }
            }
            if is_single_blank_arg(args) {
                return Err(ErrKind::Value);
            }
            let grids: Vec<_> = args
                .iter()
                .map(|a| {
                    let (rows, cols) = range_dims(a);
                    (rows, cols, a.slice())
                })
                .collect();
            let Some(&(rows, cols, _)) = grids.first() else {
                return Err(ErrKind::Value);
            };
            if grids.iter().any(|&(r, c, _)| r != rows || c != cols) {
                return Err(ErrKind::Value);
            }
            let total = rows * cols;
            let cell_num = |v: &FValue| -> Result<f64, ErrKind> {
                match v {
                    FValue::Error(e) => Err(*e),
                    FValue::Number(n) => Ok(*n),
                    _ => Ok(0.0),
                }
            };
            if grids.len() == 2 && grids[0].0 == rows && grids[0].1 == cols && grids[1].0 == rows && grids[1].1 == cols {
                let a = &grids[0].2[..total];
                let b = &grids[1].2[..total];
                let mut sum = 0.0;
                for i in 0..total {
                    sum += cell_num(&a[i])? * cell_num(&b[i])?;
                }
                return Ok(FValue::number(sum));
            }
            if grids.len() == 3 && grids.iter().all(|(r, c, _)| *r == rows && *c == cols) {
                let a = &grids[0].2[..total];
                let b = &grids[1].2[..total];
                let c = &grids[2].2[..total];
                let mut sum = 0.0;
                for i in 0..total {
                    sum += cell_num(&a[i])? * cell_num(&b[i])? * cell_num(&c[i])?;
                }
                return Ok(FValue::number(sum));
            }
            let mut sum = 0.0;
            for i in 0..total {
                let mut p = 1.0;
                for (r, c, data) in &grids {
                    let idx = if *r == 1 && *c == 1 { 0 } else { i };
                    p *= cell_num(&data[idx])?;
                }
                sum += p;
            }
            Ok(FValue::number(sum))
        }),
        FuncId::SumIf => r(|| {
            for reference in [args.first(), args.get(2)].into_iter().flatten() {
                if let Arg::Val(FValue::Error(error)) = reference {
                    return Err(*error);
                }
            }
            let target = args.first().map(|a| a.slice()).unwrap_or(&[]);
            let sum_range = args.get(2).map(|a| a.slice()).unwrap_or(target);
            let crit_arg = args.get(1).ok_or(ErrKind::Value)?;
            let eval_one = |cv: &FValue| -> Result<FValue, ErrKind> {
                check_legacy_key(cv)?;
                let crit = Crit::from_fvalue(cv);
                let mut s = 0.0;
                for (i, v) in target.iter().enumerate() {
                    if crit.matches(v)
                        && let Some(sv) = sum_range.get(i)
                    {
                        match sv {
                            FValue::Number(n) => s += n,
                            FValue::Error(e) => return Err(*e),
                            _ => {}
                        }
                    }
                }
                Ok(FValue::number(s))
            };
            lift_broadcast(&[crit_arg], |vals| eval_one(vals[0]))
        }),
        FuncId::SumIfs => r(|| {
            let amounts = args.first().ok_or(ErrKind::Value)?;
            if let Arg::Val(FValue::Error(e)) = amounts {
                return Err(*e);
            }
            let rest = &args[1..];
            if rest.is_empty() || !rest.len().is_multiple_of(2) {
                return Err(ErrKind::Value);
            }
            let shape = range_dims(amounts);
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
            let sum_range = amounts.slice();
            lift_broadcast(&crit_args, |cvals| {
                for cv in cvals { check_legacy_key(cv)?; }
                let crits: Vec<Crit> = cvals.iter().map(|cv| Crit::from_fvalue(cv)).collect();
                let mut s = 0.0;
                for (i, v) in sum_range.iter().enumerate() {
                    if ranges
                        .iter()
                        .zip(&crits)
                        .all(|(rg, c)| rg.get(i).is_some_and(|x| c.matches(x)))
                    {
                        match v {
                            FValue::Number(n) => s += n,
                            FValue::Error(e) => return Err(*e),
                            _ => {}
                        }
                    }
                }
                Ok(FValue::number(s))
            })
        }),
        FuncId::Subtotal => r(|| {
            let f = int_arg(args, 0)?;
            if !((1..=11).contains(&f) || (101..=111).contains(&f)) {
                return Err(ErrKind::Value);
            }
            let base = f % 100;
            let sub = &args[1.min(args.len())..];
            Ok(match base {
                1 => call_in(ctx, "AVERAGE", sub),
                2 => call_in(ctx, "COUNT", sub),
                3 => call_in(ctx, "COUNTA", sub),
                4 => call_in(ctx, "MAX", sub),
                5 => call_in(ctx, "MIN", sub),
                6 => call_in(ctx, "PRODUCT", sub),
                9 => call_in(ctx, "SUM", sub),
                7 => call_in(ctx, "STDEV", sub),
                8 => call_in(ctx, "STDEVP", sub),
                10 => call_in(ctx, "VAR", sub),
                11 => call_in(ctx, "VARP", sub),
                _ => FValue::Error(ErrKind::Value),
            })
        }),

        // ---------------- 统计
        FuncId::Average => r(|| {
            let visit = |add: &mut dyn FnMut(f64)| -> Result<(), ErrKind> {
                for a in args {
                    match a {
                        Arg::Range { values, .. } => {
                            for v in values.iter() {
                                match v {
                                    FValue::Number(x) => {
                                        add(*x);
                                    }
                                    FValue::Error(e) => return Err(*e),
                                    _ => {}
                                }
                            }
                        }
                        Arg::Val(FValue::Array(arr)) => {
                            for v in arr.data.iter() {
                                match v {
                                    FValue::Number(x) => {
                                        add(*x);
                                    }
                                    FValue::Error(e) => return Err(*e),
                                    _ => {}
                                }
                            }
                        }
                        Arg::Val(v) => match v {
                            FValue::Number(x) => {
                                add(*x);
                            }
                            FValue::Bool(b) => {
                                add(f64::from(*b));
                            }
                            FValue::Text(_) => {
                                add(v.to_number()?);
                            }
                            FValue::Empty => {
                                add(0.0);
                            }
                            FValue::Error(e) => return Err(*e),
                            FValue::Lambda(_) => return Err(ErrKind::Value),
                            FValue::Array(_) => unreachable!(),
                        },
                    }
                }
                Ok(())
            };
            let mut sum = super::ExcelSum::default();
            let mut n = 0u64;
            visit(&mut |v| {
                sum.push(v);
                n += 1;
            })?;
            if n == 0 {
                return Err(ErrKind::Div0);
            }
            let total = sum.finish();
            let mean = if total.is_finite() {
                total / n as f64
            } else {
                // Revisit the already evaluated arguments only on overflow.
                let mut wide = crate::numeric_total::NumericTotal::new();
                visit(&mut |v| wide.push(v))?;
                wide.mean(n)
            };
            Ok(FValue::number(mean))
        }),
        FuncId::AverageA => r(|| {
            let mut sum = super::ExcelSum::default();
            let mut count = 0usize;
            for arg in args {
                let direct = matches!(arg, Arg::Val(v) if !matches!(v, FValue::Array(_)));
                for v in arg.slice() {
                    let n = match v {
                        FValue::Number(n) => *n,
                        FValue::Bool(b) => f64::from(*b),
                        FValue::Text(_) if direct => v.to_number()?,
                        FValue::Text(_) => 0.0,
                        FValue::Empty if direct => 0.0,
                        FValue::Empty | FValue::Array(_) => continue,
                        FValue::Error(e) => return Err(*e),
                        FValue::Lambda(_) => return Err(ErrKind::Value),
                    };
                    sum.push(n);
                    count += 1;
                }
            }
            if count == 0 { return Err(ErrKind::Div0); }
            Ok(FValue::number(sum.finish() / count as f64))
        }),
        FuncId::Count => r(|| {
            let mut n = 0usize;
            for a in args {
                match a {
                    Arg::Range { values, .. } => {
                        for v in values.iter() {
                            if matches!(v, FValue::Number(_)) {
                                n += 1;
                            }
                        }
                    }
                    Arg::Val(FValue::Array(arr)) => {
                        for v in arr.data.iter() {
                            if matches!(v, FValue::Number(_)) {
                                n += 1;
                            }
                        }
                    }
                    // 直接标量参数：数字、逻辑值、可转数字/日期的文本、省略空参数均计数；不可解析文本/错误不报错不计数
                    Arg::Val(v) => match v {
                        FValue::Number(_) | FValue::Bool(_) | FValue::Empty => n += 1,
                        FValue::Text(_) => {
                            if v.to_number().is_ok() {
                                n += 1;
                            }
                        }
                        _ => {}
                    },
                }
            }
            Ok(FValue::number(n as f64))
        }),
        FuncId::CountA => r(|| {
            let n: usize = args
                .iter()
                .map(|a| match a {
                    Arg::Range { values, .. } => {
                        values.iter().filter(|v| !matches!(v, FValue::Empty)).count()
                    }
                    Arg::Val(FValue::Array(arr)) => {
                        arr.data.iter().filter(|v| !matches!(v, FValue::Empty)).count()
                    }
                    // 直接标量参数（含 COUNTA(1,,3) 中省略的空参数）计数为 1
                    Arg::Val(_) => 1,
                })
                .sum();
            Ok(FValue::number(n as f64))
        }),
        FuncId::CountBlank => r(|| {
            let n = args
                .iter()
                .flat_map(|a| a.slice())
                .filter(|v| match v {
                    FValue::Empty => true,
                    FValue::Text(s) => s.is_empty(),
                    _ => false,
                })
                .count();
            Ok(FValue::number(n as f64))
        }),
        FuncId::CountIf => r(|| {
            let target = args.first().map(|a| a.slice()).unwrap_or(&[]);
            let crit_arg = args.get(1).ok_or(ErrKind::Value)?;
            lift_broadcast(&[crit_arg], |vals| {
                check_legacy_key(vals[0])?;
                let crit = Crit::from_fvalue(vals[0]);
                let mut n = 0usize;
                for v in target {
                    if crit.matches(v) {
                        n += 1;
                    }
                }
                Ok(FValue::number(n as f64))
            })
        }),
        FuncId::CountIfs => r(|| {
            let first = args.first().ok_or(ErrKind::Value)?;
            if args.len() < 2 || !args.len().is_multiple_of(2) {
                return Err(ErrKind::Value);
            }
            let shape = range_dims(first);
            let mut ranges = Vec::with_capacity(args.len() / 2);
            let mut crit_args = Vec::with_capacity(args.len() / 2);
            for pair in args.chunks_exact(2) {
                if range_dims(&pair[0]) != shape {
                    return Err(ErrKind::Value);
                }
                ranges.push(pair[0].slice());
                crit_args.push(&pair[1]);
            }
            let len = first.slice().len();
            lift_broadcast(&crit_args, |cvals| {
                for cv in cvals { check_legacy_key(cv)?; }
                let crits: Vec<Crit> = cvals.iter().map(|cv| Crit::from_fvalue(cv)).collect();
                let mut count = 0usize;
                for i in 0..len {
                    if ranges
                        .iter()
                        .zip(&crits)
                        .all(|(rg, c)| rg.get(i).is_some_and(|x| c.matches(x)))
                    {
                        count += 1;
                    }
                }
                Ok(FValue::number(count as f64))
            })
        }),
        FuncId::AverageIf => r(|| {
            for reference in [args.first(), args.get(2)].into_iter().flatten() {
                if let Arg::Val(FValue::Error(error)) = reference {
                    return Err(*error);
                }
            }
            let target = args.first().map(|a| a.slice()).unwrap_or(&[]);
            let vals = args.get(2).map(|a| a.slice()).unwrap_or(target);
            let crit_arg = args.get(1).ok_or(ErrKind::Value)?;
            lift_broadcast(&[crit_arg], |cvals| {
                check_legacy_key(cvals[0])?;
                let crit = Crit::from_fvalue(cvals[0]);
                let mut s = 0.0;
                let mut n = 0.0;
                for (i, v) in target.iter().enumerate() {
                    if crit.matches(v)
                        && let Some(sv) = vals.get(i)
                    {
                        match sv {
                            FValue::Number(x) => {
                                s += x;
                                n += 1.0;
                            }
                            FValue::Error(e) => return Err(*e),
                            _ => {}
                        }
                    }
                }
                if n == 0.0 {
                    return Err(ErrKind::Div0);
                }
                Ok(FValue::number(s / n))
            })
        }),
        FuncId::Max => r(|| {
            let mut m = f64::NEG_INFINITY;
            let mut any = false;
            let mut push = |x: f64| {
                any = true;
                if x > m {
                    m = x;
                }
            };
            for a in args {
                match a {
                    Arg::Range { values, .. } => {
                        for v in values.iter() {
                            match v {
                                FValue::Number(n) => push(*n),
                                FValue::Error(e) => return Err(*e),
                                _ => {}
                            }
                        }
                    }
                    Arg::Val(FValue::Array(arr)) => {
                        for v in arr.data.iter() {
                            match v {
                                FValue::Number(n) => push(*n),
                                FValue::Error(e) => return Err(*e),
                                _ => {}
                            }
                        }
                    }
                    Arg::Val(v) => match v {
                        FValue::Number(n) => push(*n),
                        FValue::Bool(b) => push(if *b { 1.0 } else { 0.0 }),
                        FValue::Text(_) => push(v.to_number()?),
                        FValue::Empty => push(0.0),
                        FValue::Error(e) => return Err(*e),
                        FValue::Lambda(_) => return Err(ErrKind::Value),
                        FValue::Array(_) => unreachable!(),
                    },
                }
            }
            Ok(FValue::number(if any { m } else { 0.0 }))
        }),
        FuncId::Min => r(|| {
            let mut m = f64::INFINITY;
            let mut any = false;
            let mut push = |x: f64| {
                any = true;
                if x < m {
                    m = x;
                }
            };
            for a in args {
                match a {
                    Arg::Range { values, .. } => {
                        for v in values.iter() {
                            match v {
                                FValue::Number(n) => push(*n),
                                FValue::Error(e) => return Err(*e),
                                _ => {}
                            }
                        }
                    }
                    Arg::Val(FValue::Array(arr)) => {
                        for v in arr.data.iter() {
                            match v {
                                FValue::Number(n) => push(*n),
                                FValue::Error(e) => return Err(*e),
                                _ => {}
                            }
                        }
                    }
                    Arg::Val(v) => match v {
                        FValue::Number(n) => push(*n),
                        FValue::Bool(b) => push(if *b { 1.0 } else { 0.0 }),
                        FValue::Text(_) => push(v.to_number()?),
                        FValue::Empty => push(0.0),
                        FValue::Error(e) => return Err(*e),
                        FValue::Lambda(_) => return Err(ErrKind::Value),
                        FValue::Array(_) => unreachable!(),
                    },
                }
            }
            Ok(FValue::number(if any { m } else { 0.0 }))
        }),
        FuncId::MaxA | FuncId::MinA => r(|| {
            let is_max = id == FuncId::MaxA;
            let mut best = if is_max { f64::NEG_INFINITY } else { f64::INFINITY };
            let mut any = false;
            let mut push = |x: f64| {
                any = true;
                best = if is_max { best.max(x) } else { best.min(x) };
            };
            for a in args {
                match a {
                    Arg::Range { values, .. } => {
                        for v in values.iter() {
                            match v {
                                FValue::Error(e) => return Err(*e),
                                FValue::Empty => {}
                                FValue::Number(n) => push(*n),
                                FValue::Bool(b) => push(if *b { 1.0 } else { 0.0 }),
                                FValue::Text(_) => push(0.0),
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
                                FValue::Number(n) => push(*n),
                                FValue::Bool(b) => push(if *b { 1.0 } else { 0.0 }),
                                FValue::Text(_) => push(0.0),
                                FValue::Lambda(_) => return Err(ErrKind::Value),
                                FValue::Array(_) => {}
                            }
                        }
                    }
                    Arg::Val(v) => match v {
                        FValue::Error(e) => return Err(*e),
                        FValue::Empty => push(0.0),
                        FValue::Number(n) => push(*n),
                        FValue::Bool(b) => push(if *b { 1.0 } else { 0.0 }),
                        FValue::Text(_) => push(v.to_number()?),
                        FValue::Lambda(_) => return Err(ErrKind::Value),
                        FValue::Array(_) => unreachable!(),
                    },
                }
            }
            Ok(FValue::number(if any { best } else { 0.0 }))
        }),
        FuncId::Median => r(|| {
            let mut v = numbers(args, 0)?;
            let n = v.len();
            if n == 0 {
                return Err(ErrKind::Num);
            }
            let mid = n / 2;
            let (_, &mut hi, _) = v.select_nth_unstable_by(mid, f64::total_cmp);
            if n % 2 == 1 {
                Ok(FValue::number(hi))
            } else {
                let lo = v[..mid].iter().copied().fold(f64::NEG_INFINITY, f64::max);
                Ok(FValue::number((lo + hi) / 2.0))
            }
        }),
        FuncId::Mode => r(|| {
            if is_single_blank_arg(args) {
                return Err(ErrKind::Value);
            }
            let v = numbers(args, 0)?;
            // O(N) frequency table preserving Excel's first-occurrence tie-break.
            let mut counts: FxHashMap<u64, (f64, usize, usize)> = FxHashMap::default();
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
                let better = match best {
                    None => true,
                    Some((_, b_cnt, b_idx)) => cnt > b_cnt || (cnt == b_cnt && first_idx < b_idx),
                };
                if better {
                    best = Some((val, cnt, first_idx));
                }
            }
            match best {
                Some((val, _, _)) => Ok(FValue::number(val)),
                None => Err(ErrKind::Na),
            }
        }),
        FuncId::Large | FuncId::Small => r(|| {
            let mut v = first_numbers(args)?;
            let k_arg = args.get(1).ok_or(ErrKind::Value)?;
            let n = v.len();
            let is_large = id == FuncId::Large;
            let (kr, kc) = range_dims(k_arg);
            if kr == 1 && kc == 1 {
                let k_f = k_arg.first().to_number()?;
                if !k_f.is_finite() {
                    return Err(ErrKind::Num);
                }
                let k = k_f.trunc() as i64;
                if k < 1 || k as usize > n {
                    return Err(ErrKind::Num);
                }
                let idx = if is_large { n - k as usize } else { k as usize - 1 };
                let (_, &mut val, _) = v.select_nth_unstable_by(idx, f64::total_cmp);
                return Ok(FValue::number(val));
            }
            v.sort_unstable_by(f64::total_cmp);
            lift_broadcast(&[k_arg], |vals| {
                let k_f = vals[0].to_number()?;
                if !k_f.is_finite() {
                    return Err(ErrKind::Num);
                }
                let k = k_f.trunc() as i64;
                if k < 1 || k as usize > n {
                    return Err(ErrKind::Num);
                }
                let idx = if is_large { n - k as usize } else { k as usize - 1 };
                Ok(FValue::number(v[idx]))
            })
        }),
        FuncId::Rank | FuncId::RankEq => r(|| {
            let x_arg = args.first().ok_or(ErrKind::Value)?;
            let mut sorted = args.get(1).ok_or(ErrKind::Value)?.numbers()?;
            sorted.sort_by(|a, b| a.total_cmp(b));
            let n = sorted.len();
            let empty_order = Arg::Val(FValue::Number(0.0));
            let order_arg = args.get(2).unwrap_or(&empty_order);
            lift_broadcast(&[x_arg, order_arg], |vals| {
                let x = vals[0].to_number()?;
                let asc = match vals[1] {
                    FValue::Empty => false,
                    other => other.to_number()? != 0.0,
                };
                if asc {
                    let lo = sorted.partition_point(|y| *y < x);
                    if sorted.get(lo).is_some_and(|y| *y == x) {
                        Ok(FValue::number((lo + 1) as f64))
                    } else {
                        Err(ErrKind::Na)
                    }
                } else {
                    let hi = sorted.partition_point(|y| *y <= x);
                    if hi > 0 && sorted[hi - 1] == x {
                        Ok(FValue::number((n - hi + 1) as f64))
                    } else {
                        Err(ErrKind::Na)
                    }
                }
            })
        }),
        FuncId::Stdev | FuncId::StdevS | FuncId::StdevP | FuncId::StdevDotP => r(|| {
            let v = numbers(args, 0)?;
            let sample = name != "STDEVP" && name != "STDEV.P";
            Ok(FValue::number(std_dev(&v, sample)?))
        }),
        FuncId::Var | FuncId::VarS | FuncId::VarP | FuncId::VarDotP => r(|| {
            let v = numbers(args, 0)?;
            let sample = name != "VARP" && name != "VAR.P";
            let sd = std_dev(&v, sample)?;
            Ok(FValue::number(sd * sd))
        }),
        FuncId::AveDev => r(|| {
            let v = numbers(args, 0)?;
            if v.is_empty() {
                return Err(ErrKind::Num);
            }
            let m = v.iter().sum::<f64>() / v.len() as f64;
            Ok(FValue::number(v.iter().map(|x| (x - m).abs()).sum::<f64>() / v.len() as f64))
        }),
        FuncId::DevSq => r(|| {
            let v = numbers(args, 0)?;
            if v.is_empty() {
                return Err(ErrKind::Num);
            }
            let m = v.iter().sum::<f64>() / v.len() as f64;
            Ok(FValue::number(v.iter().map(|x| (x - m).powi(2)).sum::<f64>()))
        }),
        FuncId::GeoMean => r(|| {
            let v = numbers(args, 0)?;
            if v.is_empty() || v.iter().any(|x| *x <= 0.0) {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((v.iter().map(|x| x.ln()).sum::<f64>() / v.len() as f64).exp()))
        }),
        FuncId::HarMean => r(|| {
            let v = numbers(args, 0)?;
            if v.is_empty() {
                return Err(ErrKind::Na);
            }
            if v.iter().any(|x| *x <= 0.0) {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(v.len() as f64 / v.iter().map(|x| 1.0 / x).sum::<f64>()))
        }),
        FuncId::Percentile | FuncId::PercentileInc => r(|| {
            let mut v = first_numbers(args)?;
            let p_arg = args.get(1).ok_or(ErrKind::Value)?;
            v.sort_by(|a, b| a.total_cmp(b));
            lift_broadcast(&[p_arg], |vals| {
                let p = vals[0].to_number()?;
                if v.is_empty() || !(0.0..=1.0).contains(&p) {
                    return Err(ErrKind::Num);
                }
                Ok(FValue::number(percentile(&v, p)))
            })
        }),
        FuncId::Quartile | FuncId::QuartileInc => r(|| {
            let mut v = first_numbers(args)?;
            let q_arg = args.get(1).ok_or(ErrKind::Value)?;
            v.sort_by(|a, b| a.total_cmp(b));
            lift_broadcast(&[q_arg], |vals| {
                let q_f = vals[0].to_number()?;
                // 4.5 counts as 4, while -0.5 is below the range.
                if !q_f.is_finite() || q_f < 0.0 || q_f.trunc() > 4.0 || v.is_empty() {
                    return Err(ErrKind::Num);
                }
                let q = q_f.trunc() as i64;
                Ok(FValue::number(percentile(&v, q as f64 / 4.0)))
            })
        }),
        FuncId::Correl => r(|| {
            let a_arg = args.first().ok_or(ErrKind::Value)?;
            let b_arg = args.get(1).ok_or(ErrKind::Value)?;
            let (a, b) = super::extra::paired_numbers(a_arg, b_arg)?;
            let n = a.len();
            if n < 2 {
                return Err(ErrKind::Div0);
            }
            let ma = a.iter().sum::<f64>() / n as f64;
            let mb = b.iter().sum::<f64>() / n as f64;
            let mut num = 0.0;
            let mut da = 0.0;
            let mut db = 0.0;
            for i in 0..n {
                let x = a[i] - ma;
                let y = b[i] - mb;
                num += x * y;
                da += x * x;
                db += y * y;
            }
            if da == 0.0 || db == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number(num / (da.sqrt() * db.sqrt())))
        }),
        FuncId::Slope => r(|| {
            let y_arg = args.first().ok_or(ErrKind::Value)?;
            let x_arg = args.get(1).ok_or(ErrKind::Value)?;
            let (y, x) = super::extra::paired_numbers(y_arg, x_arg)?;
            let n = x.len();
            if n < 2 {
                return Err(ErrKind::Div0);
            }
            let mx = x.iter().sum::<f64>() / n as f64;
            let my = y.iter().sum::<f64>() / n as f64;
            let mut a = 0.0;
            let mut b = 0.0;
            for i in 0..n {
                a += (x[i] - mx) * (y[i] - my);
                b += (x[i] - mx).powi(2);
            }
            if b == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number(a / b))
        }),
        FuncId::Intercept => r(|| {
            let y_arg = args.first().ok_or(ErrKind::Value)?;
            let x_arg = args.get(1).ok_or(ErrKind::Value)?;
            let (y, x) = super::extra::paired_numbers(y_arg, x_arg)?;
            let n = x.len();
            if n < 2 {
                return Err(ErrKind::Div0);
            }
            let mx = x.iter().sum::<f64>() / n as f64;
            let my = y.iter().sum::<f64>() / n as f64;
            let mut a = 0.0;
            let mut b = 0.0;
            for i in 0..n {
                a += (x[i] - mx) * (y[i] - my);
                b += (x[i] - mx).powi(2);
            }
            if b == 0.0 {
                return Err(ErrKind::Div0);
            }
            let slope = a / b;
            Ok(FValue::number(my - slope * mx))
        }),

        // ---------------- 文本
        FuncId::Len => r(|| lift_unary(args, |v| {
            let text = v.cell_text()?;
            let length = TextPositions::new(ctx.compatibility_version).len(&text);
            Ok(FValue::number(length as f64))
        })),
        FuncId::Left | FuncId::Right => r(|| lift_args(args, 2, |v| {
            let s = v.first().copied().unwrap_or(&FValue::Empty).cell_text()?;
            let nf = match v.get(1) {
                None => 1.0,
                Some(x) => x.to_number()?,
            };
            if !nf.is_finite() || nf < 0.0 {
                return Err(ErrKind::Value);
            }
            let n = nf as usize;
            if n >= s.len() {
                return Ok(FValue::Text(s.into_interned()));
            }
            let slice = if s.unpaired_units().is_some() {
                // LEFT/RIGHT count a valid surrogate pair as one in both
                // compatibility versions. A lone unit is also one position.
                let positions = TextPositions::new(2);
                let start = if id == FuncId::Left { 0 } else { positions.len(&s).saturating_sub(n) };
                positions.mid(&s, start, n)
            } else if id == FuncId::Left {
                let byte_end = s.char_indices().nth(n).map_or(s.len(), |(idx, _)| idx);
                crate::model::CellText::from_interned(&s[..byte_end])
            } else {
                let skip = s.chars().count().saturating_sub(n);
                let byte_start = s.char_indices().nth(skip).map_or(s.len(), |(idx, _)| idx);
                crate::model::CellText::from_interned(&s[byte_start..])
            };
            Ok(FValue::Text(slice))
        })),
        FuncId::Mid => r(|| lift_args(args, 3, |v| {
            let s = v.first().copied().unwrap_or(&FValue::Empty).cell_text()?;
            let start_f = v.get(1).copied().unwrap_or(&FValue::Empty).to_number()?;
            let n_f = v.get(2).copied().unwrap_or(&FValue::Empty).to_number()?;
            if !start_f.is_finite() || start_f < 1.0 || !n_f.is_finite() || n_f < 0.0 {
                return Err(ErrKind::Value);
            }
            let positions = TextPositions::new(ctx.compatibility_version);
            Ok(FValue::Text(positions.mid(&s, start_f as usize - 1, n_f as usize)))
        })),
        FuncId::Lower => r(|| lift_unary(args, |v| Ok(FValue::Text(super::casing::lower(&v.cell_text()?))))),
        FuncId::Upper => r(|| lift_unary(args, |v| Ok(FValue::Text(super::casing::upper(&v.cell_text()?))))),
        FuncId::Proper => r(|| lift_unary(args, |v| Ok(FValue::Text(super::casing::proper(&v.cell_text()?))))),
        FuncId::Trim => r(|| lift_unary(args, |v| {
            if let FValue::Text(ct) = v
                && let Some(units) = ct.unpaired_units()
            {
                let is_trim_u16 = |u: u16| u == 0x0020 || u == 0x3000;
                let start = units
                    .iter()
                    .position(|&u| !is_trim_u16(u))
                    .unwrap_or(units.len());
                let end = units[start..]
                    .iter()
                    .rposition(|&u| !is_trim_u16(u))
                    .map_or(start, |p| start + p + 1);
                let trimmed = &units[start..end];
                let mut out = Vec::with_capacity(trimmed.len());
                let mut prev_space = false;
                for &u in trimmed {
                    if is_trim_u16(u) {
                        if !prev_space {
                            out.push(u);
                            prev_space = true;
                        }
                    } else {
                        out.push(u);
                        prev_space = false;
                    }
                }
                return Ok(FValue::Text(crate::model::CellText::from_utf16(out)));
            }
            let owned;
            let s: &str = match v {
                FValue::Text(ct) => ct.as_ref(),
                _ => {
                    owned = v.to_text()?;
                    &owned
                }
            };
            // Excel TRIM 仅去除首尾并压缩连续 ASCII 空格 (0x20) 及 CJK 全角空格 (U+3000)，保留 \n/\t/NBSP
            let is_trim_space = |c: char| c == ' ' || c == '\u{3000}';
            let trimmed = s.trim_matches(is_trim_space);
            let mut prev_space = false;
            let mut has_dup_space = false;
            for ch in trimmed.chars() {
                if is_trim_space(ch) {
                    if prev_space {
                        has_dup_space = true;
                        break;
                    }
                    prev_space = true;
                } else {
                    prev_space = false;
                }
            }
            if !has_dup_space {
                return Ok(FValue::Text(crate::model::CellText::from_interned(trimmed)));
            }
            let mut out = String::with_capacity(trimmed.len());
            let mut prev_space = false;
            for ch in trimmed.chars() {
                if is_trim_space(ch) {
                    if !prev_space {
                        out.push(ch);
                        prev_space = true;
                    }
                } else {
                    out.push(ch);
                    prev_space = false;
                }
            }
            Ok(FValue::Text(crate::model::CellText::from_interned_owned(out)))
        })),
        FuncId::Concat => r(|| {
            let mut out = crate::cell_text::CellTextBuffer::default();
            for a in args {
                for v in a.slice() {
                    append_join_text(&mut out, &v.cell_text()?)?;
                }
            }
            Ok(FValue::Text(out.finish()))
        }),
        FuncId::Concatenate => r(|| {
            let arg_refs: Vec<&Arg> = args.iter().collect();
            lift_broadcast(&arg_refs, |vals| {
                let mut out = crate::cell_text::CellTextBuffer::default();
                for v in vals {
                    append_join_text(&mut out, &v.cell_text()?)?;
                }
                Ok(FValue::Text(out.finish()))
            })
        }),
        FuncId::TextJoin => r(|| {
            let sep_arg = args.first().ok_or(ErrKind::Value)?;
            let mut seps = Vec::with_capacity(sep_arg.slice().len().max(1));
            for v in sep_arg.slice() {
                seps.push(v.cell_text()?);
            }
            if seps.is_empty() {
                seps.push(crate::model::CellText::default());
            }
            let ignore_empty = args.get(1).ok_or(ErrKind::Value)?.first().to_bool()?;
            let mut out = crate::cell_text::CellTextBuffer::default();
            let mut first = true;
            let mut sep_idx = 0usize;
            for a in args.iter().skip(2) {
                for v in a.slice() {
                    let s = v.cell_text()?;
                    if ignore_empty && s.is_empty() {
                        continue;
                    }
                    if !first {
                        append_join_text(&mut out, &seps[sep_idx % seps.len()])?;
                        sep_idx += 1;
                    }
                    append_join_text(&mut out, &s)?;
                    first = false;
                }
            }
            Ok(FValue::Text(out.finish()))
        }),
        FuncId::Rept => r(|| {
            let ct = arg(args, 0).cell_text()?;
            let n_f = num(args, 1)?;
            if !n_f.is_finite() || n_f < 0.0 {
                return Err(ErrKind::Value);
            }
            let n_trunc = n_f.trunc();
            if ct.is_empty() || n_trunc == 0.0 {
                return Ok(FValue::Text(crate::model::CellText::default()));
            }
            if n_trunc > 32_767.0 {
                return Err(ErrKind::Value);
            }
            let n = n_trunc as usize;
            // The cell limit counts UTF-16 units, so an emoji counts twice.
            let unit_len = ct.utf16_len();
            if unit_len
                .checked_mul(n)
                .is_none_or(|t| t > crate::cell_text::CELL_TEXT_MAX_UTF16)
            {
                return Err(ErrKind::Value);
            }
            if let Some(units) = ct.unpaired_units() {
                return Ok(FValue::Text(crate::model::CellText::from_utf16(
                    units.repeat(n),
                )));
            }
            Ok(FValue::Text(crate::model::CellText::from_interned_owned(
                ct.as_ref().repeat(n),
            )))
        }),
        FuncId::Substitute => r(|| lift_args(args, 4, |v| {
            let s_ct = v.first().copied().unwrap_or(&FValue::Empty).cell_text()?;
            let old_ct = v.get(1).copied().unwrap_or(&FValue::Empty).cell_text()?;
            let new_ct = v.get(2).copied().unwrap_or(&FValue::Empty).cell_text()?;
            if s_ct.unpaired_units().is_some()
                || old_ct.unpaired_units().is_some()
                || new_ct.unpaired_units().is_some()
            {
                return substitute_utf16(&s_ct, &old_ct, &new_ct, v.get(3).copied());
            }
            let s: &str = s_ct.as_ref();
            let old: &str = old_ct.as_ref();
            let new: &str = new_ct.as_ref();
            match v.get(3) {
                None => {
                    if old.is_empty() {
                        return Ok(FValue::Text(s_ct.into_interned()));
                    }
                    if !substitute_all_fits(s, old, new) {
                        return Err(ErrKind::Value);
                    }
                    Ok(FValue::Text(crate::model::CellText::from_interned_owned(s.replace(old, new))))
                }
                Some(nth_v) => {
                    let nth_f = nth_v.to_number()?;
                    if !nth_f.is_finite() || nth_f < 1.0 {
                        return Err(ErrKind::Value);
                    }
                    if old.is_empty() {
                        return Ok(FValue::Text(s_ct.into_interned()));
                    }
                    let nth = nth_f.trunc();
                    if nth > s.len() as f64 + 1.0 {
                        return Ok(FValue::Text(s_ct.into_interned()));
                    }
                    // With instance_num Excel counts overlapping matches.
                    let step = old.chars().next().unwrap().len_utf8();
                    let mut start = 0;
                    for occurrence in 1..=nth as usize {
                        let Some(pos) = s[start..].find(old) else { break };
                        let pos = start + pos;
                        if occurrence == nth as usize {
                            let bytes = (s.len() - old.len())
                                .checked_add(new.len())
                                .ok_or(ErrKind::Value)?;
                            if !crate::cell_text::within_cell_text_limit(bytes, || {
                                s.encode_utf16().count() - old.encode_utf16().count()
                                    + new.encode_utf16().count()
                            }) {
                                return Err(ErrKind::Value);
                            }
                            let mut out = s.to_owned();
                            out.replace_range(pos..pos + old.len(), new);
                            return Ok(FValue::Text(crate::model::CellText::from_interned_owned(out)));
                        }
                        start = pos + step;
                    }
                    Ok(FValue::Text(s_ct.into_interned()))
                }
            }
        })),
        FuncId::Replace => r(|| lift_args(args, 4, |v| {
            let s = v.first().copied().unwrap_or(&FValue::Empty).cell_text()?;
            let start_f = v.get(1).copied().unwrap_or(&FValue::Empty).to_number()?;
            let count_f = v.get(2).copied().unwrap_or(&FValue::Empty).to_number()?;
            if !start_f.is_finite() || start_f < 1.0 || !count_f.is_finite() || count_f < 0.0 {
                return Err(ErrKind::Value);
            }
            let new = v.get(3).copied().unwrap_or(&FValue::Empty).cell_text()?;
            let positions = TextPositions::new(ctx.compatibility_version);
            let (start, count) = (start_f as usize - 1, count_f as usize);
            // The result never exceeds `s` plus `new`; count exactly only near the cell limit.
            if s.len().saturating_add(new.len()) > crate::cell_text::CELL_TEXT_MAX_UTF16
                && positions.replace_utf16_len(&s, start, count, &new)
                    > crate::cell_text::CELL_TEXT_MAX_UTF16
            {
                return Err(ErrKind::Value);
            }
            Ok(FValue::Text(positions.replace(&s, start, count, &new)))
        })),
        FuncId::Find | FuncId::Search => r(|| lift_args(args, 3, |v| {
            let needle = v.first().copied().unwrap_or(&FValue::Empty).cell_text()?;
            let hay = v.get(1).copied().unwrap_or(&FValue::Empty).cell_text()?;
            let start_f = match v.get(2) {
                None => 1.0,
                Some(x) => x.to_number()?,
            };
            if !start_f.is_finite() || start_f < 1.0 {
                return Err(ErrKind::Value);
            }
            let positions = TextPositions::new(ctx.compatibility_version);
            let offset = start_f as usize - 1;
            let pos = positions.find(&hay, &needle, offset, id == FuncId::Search).ok_or(ErrKind::Value)?;
            Ok(FValue::number((pos + 1) as f64))
        })),
        FuncId::Exact => r(|| lift_args(args, 2, |v| {
            let a = v.first().copied().unwrap_or(&FValue::Empty).cell_text()?;
            let b = v.get(1).copied().unwrap_or(&FValue::Empty).cell_text()?;
            Ok(FValue::Bool(a == b))
        })),
        FuncId::Char => r(|| {
            let code = int_arg(args, 0)?;
            let ch = super::ansi::character(code).ok_or(ErrKind::Value)?;
            let mut buf = [0u8; 4];
            Ok(FValue::Text(crate::model::CellText::from_interned(
                ch.encode_utf8(&mut buf),
            )))
        }),
        FuncId::Code => r(|| {
            let s = text(args, 0)?;
            let first = s.encode_utf16().next().ok_or(ErrKind::Value)?;
            Ok(FValue::number(f64::from(super::ansi::code(first))))
        }),
        FuncId::Value => r(|| lift_unary(args, |v| match v {
            FValue::Error(e) => Err(*e),
            FValue::Empty => Ok(FValue::number(0.0)),
            FValue::Number(n) => Ok(FValue::number(*n)),
            FValue::Text(s) => {
                if let Some(n) = super::value::parse_value_number(s) {
                    return Ok(FValue::number(n));
                }
                let raw = s.trim();
                if !raw.is_empty()
                    && let Some(serial) =
                        super::extra::parse_excel_datetime_str(raw, ctx.date_system.is_1904())
                {
                    return Ok(FValue::number(serial));
                }
                Err(ErrKind::Value)
            }
            _ => Err(ErrKind::Value),
        })),
        FuncId::Text => r(|| lift_args(args, 2, |v| {
            let val = v.first().copied().unwrap_or(&FValue::Empty);
            if let FValue::Error(e) = val {
                return Err(*e);
            }
            let fmt = v.get(1).copied().unwrap_or(&FValue::Empty).to_text()?;
            Ok(FValue::Text(crate::model::CellText::from_interned_owned(
                format_value_in(ctx.date_system, val, &fmt)?,
            )))
        })),
        FuncId::T => r(|| lift_unary(args, |v| match v {
            FValue::Text(s) => Ok(FValue::Text(s.clone())),
            FValue::Error(e) => Err(*e),
            _ => Ok(FValue::Text(crate::model::CellText::default())),
        })),

        // ---------------- 逻辑
        FuncId::True => FValue::Bool(true),
        FuncId::False => FValue::Bool(false),
        FuncId::Not => r(|| lift_unary(args, |v| Ok(FValue::Bool(!v.to_bool()?)))),
        FuncId::And | FuncId::Or | FuncId::Xor => r(|| {
            let mut any = false;
            let mut acc = match id {
                FuncId::And => true,
                FuncId::Or | FuncId::Xor => false,
                _ => unreachable!(),
            };
            let mut feed = |b: bool| {
                any = true;
                match id {
                    FuncId::And => acc &= b,
                    FuncId::Or => acc |= b,
                    FuncId::Xor => acc ^= b,
                    _ => unreachable!(),
                }
            };
            // 不短路：必须扫描全部参数以传播靠后的错误；区域/数组中忽略文本与空白，直接标量省略空参按 FALSE
            for a in args {
                match a {
                    Arg::Range { values, .. } => {
                        for v in values.iter() {
                            match v {
                                FValue::Error(e) => return Err(*e),
                                FValue::Bool(b) => feed(*b),
                                FValue::Number(n) => feed(*n != 0.0),
                                FValue::Empty | FValue::Text(_) | FValue::Array(_) => {}
                                FValue::Lambda(_) => return Err(ErrKind::Value),
                            }
                        }
                    }
                    Arg::Val(FValue::Array(arr)) => {
                        for v in arr.data.iter() {
                            match v {
                                FValue::Error(e) => return Err(*e),
                                FValue::Bool(b) => feed(*b),
                                FValue::Number(n) => feed(*n != 0.0),
                                FValue::Empty | FValue::Text(_) | FValue::Array(_) => {}
                                FValue::Lambda(_) => return Err(ErrKind::Value),
                            }
                        }
                    }
                    Arg::Val(v) => match v {
                        FValue::Error(e) => return Err(*e),
                        FValue::Bool(b) => feed(*b),
                        FValue::Number(n) => feed(*n != 0.0),
                        FValue::Empty => feed(false),
                        FValue::Text(s) => {
                            if s.eq_ignore_ascii_case("TRUE") {
                                feed(true);
                            } else if s.eq_ignore_ascii_case("FALSE") {
                                feed(false);
                            }
                        }
                        FValue::Lambda(_) => return Err(ErrKind::Value),
                        FValue::Array(_) => unreachable!(),
                    },
                }
            }
            if !any {
                return Err(ErrKind::Value);
            }
            Ok(FValue::Bool(acc))
        }),
        FuncId::If => {
            let cond = arg(args, 0);
            // IF 需要短路：只求对应分支的值
            match cond.to_bool() {
                Ok(true) => arg(args, 1),
                Ok(false) => {
                    if args.len() >= 3 {
                        arg(args, 2)
                    } else {
                        FValue::Bool(false)
                    }
                }
                Err(e) => FValue::Error(e),
            }
        }
        FuncId::IfError => {
            let v = arg(args, 0);
            if v.is_error() {
                arg(args, 1)
            } else {
                v
            }
        }
        FuncId::IfNa => {
            let v = arg(args, 0);
            if matches!(v, FValue::Error(ErrKind::Na)) {
                arg(args, 1)
            } else {
                v
            }
        }
        FuncId::Ifs => {
            for pair in args.chunks(2) {
                if pair.len() < 2 {
                    break;
                }
                match pair[0].first().to_bool() {
                    Ok(true) => return pair[1].first(),
                    Ok(false) => continue,
                    Err(e) => return FValue::Error(e),
                }
            }
            FValue::Error(ErrKind::Na)
        }
        FuncId::Switch => r(|| {
            if args.is_empty() {
                return Err(ErrKind::Value);
            }
            let arg_refs: Vec<&Arg> = args.iter().collect();
            lift_broadcast(&arg_refs, |vals| {
                let target = vals[0];
                if let FValue::Error(e) = target {
                    return Err(*e);
                }
                let mut i = 1;
                while i + 1 < vals.len() {
                    if let Ok(std::cmp::Ordering::Equal) = target.compare(vals[i]) {
                        return Ok(vals[i + 1].clone());
                    }
                    i += 2;
                }
                if i < vals.len() {
                    Ok(vals[i].clone())
                } else {
                    Err(ErrKind::Na)
                }
            })
        }),

        // ---------------- 查找
        FuncId::Row => r(|| {
            if args.is_empty() {
                return Err(ErrKind::Value);
            }
            Ok(FValue::number(1.0))
        }),
        FuncId::Column => r(|| {
            if args.is_empty() {
                return Err(ErrKind::Value);
            }
            Ok(FValue::number(1.0))
        }),
        FuncId::Rows => match args.first() {
            Some(Arg::Val(FValue::Error(e))) => FValue::Error(*e),
            Some(a) => FValue::number(range_dims(a).0 as f64),
            None => FValue::Error(ErrKind::Value),
        },
        FuncId::Columns => match args.first() {
            Some(Arg::Val(FValue::Error(e))) => FValue::Error(*e),
            Some(a) => FValue::number(range_dims(a).1 as f64),
            None => FValue::Error(ErrKind::Value),
        },
        FuncId::Choose => r(|| {
            if args.len() < 2 {
                return Err(ErrKind::Value);
            }
            let idx_arg = &args[0];
            let (ir, ic) = range_dims(idx_arg);
            if ir <= 1 && ic <= 1 {
                let idx_f = arg(args, 0).to_number()?;
                if !idx_f.is_finite() || idx_f < 1.0 {
                    return Err(ErrKind::Value);
                }
                let i = idx_f.trunc() as usize;
                if i < 1 || i >= args.len() {
                    return Err(ErrKind::Value);
                }
                return Ok(match &args[i] {
                    Arg::Val(v) => v.clone(),
                    Arg::Range { values, rows, cols } => {
                        if *rows <= 1 && *cols <= 1 {
                            values.first().cloned().unwrap_or(FValue::Empty)
                        } else {
                            FValue::Array(std::sync::Arc::new(
                                super::value::Array::from_shared(*rows, *cols, values.clone()),
                            ))
                        }
                    }
                });
            }
            // 数组 index_num：先收集被选中的候选项最大维度，再逐格广播
            let mut out_r = ir;
            let mut out_c = ic;
            let idx_slice = idx_arg.slice();
            for v in idx_slice {
                if let Ok(f) = v.to_number()
                    && f.is_finite()
                    && f >= 1.0
                {
                    let i = f.trunc() as usize;
                    if i >= 1 && i < args.len() {
                        let (cr, cc) = range_dims(&args[i]);
                        out_r = out_r.max(cr);
                        out_c = out_c.max(cc);
                    }
                }
            }
            let total = super::checked_array_len(out_r, out_c, super::MAX_ARRAY_CELLS)?;
            let mut out = Vec::with_capacity(total);
            for rr in 0..out_r {
                for cc in 0..out_c {
                    let ri = if ir <= 1 { 0 } else { rr };
                    let ci = if ic <= 1 { 0 } else { cc };
                    if ri >= ir || ci >= ic {
                        out.push(FValue::Error(ErrKind::Na));
                        continue;
                    }
                    let iv = idx_slice.get(ri * ic.max(1) + ci).unwrap_or(&FValue::Empty);
                    let idx_f = match iv.to_number() {
                        Ok(f) => f,
                        Err(e) => {
                            out.push(FValue::Error(e));
                            continue;
                        }
                    };
                    if !idx_f.is_finite() || idx_f < 1.0 {
                        out.push(FValue::Error(ErrKind::Value));
                        continue;
                    }
                    let i = idx_f.trunc() as usize;
                    if i < 1 || i >= args.len() {
                        out.push(FValue::Error(ErrKind::Value));
                        continue;
                    }
                    let choice = &args[i];
                    let (cr, cc_dim) = range_dims(choice);
                    let cri = if cr <= 1 { 0 } else { rr };
                    let cci = if cc_dim <= 1 { 0 } else { cc };
                    if cri >= cr || cci >= cc_dim {
                        out.push(FValue::Error(ErrKind::Na));
                    } else {
                        out.push(range_get(choice, cri, cci));
                    }
                }
            }
            Ok(FValue::Array(std::sync::Arc::new(super::value::Array::new(out_r, out_c, out))))
        }),
        FuncId::VLookup | FuncId::HLookup => r(|| {
            let key_arg = args.first().ok_or(ErrKind::Value)?;
            let table = args.get(1).ok_or(ErrKind::Value)?;
            if let Arg::Val(FValue::Error(e)) = table {
                return Err(*e);
            }
            let idx_arg = args.get(2).ok_or(ErrKind::Value)?;
            let is_v = id == FuncId::VLookup;
            let (rows, cols) = range_dims(table);
            let (n, limit) = if is_v { (rows, cols) } else { (cols, rows) };
            let stride = if is_v { cols } else { 1 };
            let data = table.slice();
            let mut lift_vec = Vec::with_capacity(3);
            lift_vec.push(key_arg);
            lift_vec.push(idx_arg);
            if let Some(approx_arg) = args.get(3) {
                lift_vec.push(approx_arg);
            }
            let idx_is_ref = matches!(idx_arg, Arg::Range { .. });
            let (kr, kc) = range_dims(key_arg);
            let multi_key = kr.saturating_mul(kc) >= 4 && n >= 32;
            let mut local_map: Option<super::lookup_cache::LookupMap> = None;
            let mut local_approx: Option<(LookupKind, Option<Vec<usize>>, bool)> = None;
            lift_broadcast(&lift_vec, |vals| {
                let needle = vals[0];
                check_legacy_key(needle)?;
                if let FValue::Error(e) = needle {
                    return Err(*e);
                }
                if let FValue::Error(e) = vals[1] {
                    return Err(*e);
                }
                let idx_res = vals[1].to_number();
                if let Err(e) = idx_res
                    && !idx_is_ref
                {
                    return Err(e);
                }
                let approx = match vals.get(2) {
                    None => true,
                    Some(v) => v.to_bool()?,
                };
                let best = if approx {
                    if multi_key {
                        if let Some(kind) = LookupKind::of(needle) {
                            if local_approx.as_ref().is_none_or(|(k, _, _)| *k != kind) {
                                let (p, desc) = kind.positions_with_desc_sorted(data, n, stride);
                                local_approx = Some((kind, p, desc));
                            }
                            let (_, pos, desc) = local_approx.as_ref().unwrap();
                            search_sorted_fast(data, n, stride, pos.as_deref(), needle, true, *desc)
                        } else {
                            None
                        }
                    } else {
                        approximate_match(data, n, stride, needle, true)
                    }
                } else {
                    let eff_key = if matches!(needle, FValue::Empty) {
                        &FValue::Number(0.0)
                    } else {
                        needle
                    };
                    let wc_literal = match eff_key {
                        FValue::Text(t) if is_wildcard(t) => Some(unescape_wildcard_if_literal(t)),
                        _ => None,
                    };
                    let can_hash = multi_key
                        && match &wc_literal {
                            None => true,
                            Some(Some(_)) => true,
                            Some(None) => false,
                        };
                    if can_hash {
                        let map = local_map.get_or_insert_with(|| {
                            let mut m = super::lookup_cache::LookupMap::with_capacity(n);
                            for i in 0..n {
                                if let Some(v) = data.get(i * stride) {
                                    m.insert_next(super::lookup_cache::LookupKey::from_fvalue(v), i as u32);
                                }
                            }
                            m
                        });
                        match wc_literal {
                            Some(Some(ref lit)) => map.get_first_text_str(lit),
                            _ => map.get_first_legacy(eff_key),
                        }
                    } else if let Some(wild_pat) = match eff_key {
                        FValue::Text(t) if is_wildcard(t) => Some(prepare_wildcard_pat(t)),
                        _ => None,
                    } {
                        (0..n).find(|&i| {
                            matches!(
                                data.get(i * stride),
                                Some(FValue::Text(a)) if wildcard_match_ci(&wild_pat, a)
                            )
                        })
                    } else {
                        (0..n).find(|&i| {
                            legacy_exact_eq(data.get(i * stride).unwrap_or(&FValue::Empty), needle)
                        })
                    }
                };
                let Some(i) = best else {
                    return Err(ErrKind::Na);
                };
                let idx_f = idx_res.map_err(|_| ErrKind::Ref)?;
                if !idx_f.is_finite() || idx_f.trunc() < 1.0 {
                    return Err(ErrKind::Value);
                }
                let idx = idx_f.trunc() as usize - 1;
                if idx >= limit {
                    return Err(ErrKind::Ref);
                }
                Ok(if is_v {
                    range_get(table, i, idx)
                } else {
                    range_get(table, idx, i)
                })
            })
        }),
        FuncId::Match => r(|| {
            let key_arg = args.first().ok_or(ErrKind::Value)?;
            let lookup = args.get(1).ok_or(ErrKind::Value)?;
            let (l_rows, l_cols) = range_dims(lookup);
            if l_rows > 1 && l_cols > 1 {
                return Err(ErrKind::Na);
            }
            let vals_slice = lookup.slice();
            let mut lift_vec = Vec::with_capacity(2);
            lift_vec.push(key_arg);
            if let Some(mt_arg) = args.get(2) {
                lift_vec.push(mt_arg);
            }
            let (kr, kc) = range_dims(key_arg);
            let n = vals_slice.len();
            let multi_key = kr.saturating_mul(kc) >= 4 && n >= 32;
            let mut local_map: Option<super::lookup_cache::LookupMap> = None;
            let mut local_approx: Option<(LookupKind, Option<Vec<usize>>, bool)> = None;
            lift_broadcast(&lift_vec, |vals| {
                let needle = vals[0];
                check_legacy_key(needle)?;
                if let FValue::Error(e) = needle {
                    return Err(*e);
                }
                let match_type = match vals.get(1) {
                    None => 1.0,
                    Some(v) => v.to_number()?,
                };
                if match_type == 0.0 {
                    let eff_key = if matches!(needle, FValue::Empty) {
                        &FValue::Number(0.0)
                    } else {
                        needle
                    };
                    let wc_literal = match eff_key {
                        FValue::Text(t) if is_wildcard(t) => Some(unescape_wildcard_if_literal(t)),
                        _ => None,
                    };
                    let can_hash = multi_key
                        && match &wc_literal {
                            None => true,
                            Some(Some(_)) => true,
                            Some(None) => false,
                        };
                    if can_hash {
                        let map = local_map.get_or_insert_with(|| {
                            let mut m = super::lookup_cache::LookupMap::with_capacity(n);
                            for (i, v) in vals_slice.iter().enumerate() {
                                m.insert_next(super::lookup_cache::LookupKey::from_fvalue(v), i as u32);
                            }
                            m
                        });
                        let hit = match wc_literal {
                            Some(Some(ref lit)) => map.get_first_text_str(lit),
                            _ => map.get_first_legacy(eff_key),
                        };
                        return hit
                            .map(|i| FValue::number((i + 1) as f64))
                            .ok_or(ErrKind::Na);
                    }
                    if let Some(wild_pat) = match eff_key {
                        FValue::Text(t) if is_wildcard(t) => Some(prepare_wildcard_pat(t)),
                        _ => None,
                    } {
                        for (i, v) in vals_slice.iter().enumerate() {
                            if let FValue::Text(a) = v
                                && wildcard_match_ci(&wild_pat, a)
                            {
                                return Ok(FValue::number((i + 1) as f64));
                            }
                        }
                        return Err(ErrKind::Na);
                    }
                    for (i, v) in vals_slice.iter().enumerate() {
                        if legacy_exact_eq(v, needle) {
                            return Ok(FValue::number((i + 1) as f64));
                        }
                    }
                    return Err(ErrKind::Na);
                }
                let hit = if multi_key {
                    if let Some(kind) = LookupKind::of(needle) {
                        if local_approx.as_ref().is_none_or(|(k, _, _)| *k != kind) {
                            let (p, desc) = kind.positions_with_desc_sorted(vals_slice, n, 1);
                            local_approx = Some((kind, p, desc));
                        }
                        let (_, pos, desc) = local_approx.as_ref().unwrap();
                        search_sorted_fast(vals_slice, n, 1, pos.as_deref(), needle, match_type > 0.0, *desc)
                    } else {
                        None
                    }
                } else {
                    approximate_match(vals_slice, n, 1, needle, match_type > 0.0)
                };
                hit.map(|i| FValue::number((i + 1) as f64))
                    .ok_or(ErrKind::Na)
            })
        }),
        FuncId::XMatch => r(|| {
            let key_arg = args.first().ok_or(ErrKind::Value)?;
            let lookup = args.get(1).ok_or(ErrKind::Value)?;
            let match_type = opt_num(args, 2, 0.0)?;
            let vals = lookup.slice();
            let (l_rows, l_cols) = range_dims(lookup);
            if l_rows > 1 && l_cols > 1 {
                return Err(ErrKind::Value);
            }
            let mm = match_type.trunc() as i64;
            let search_mode = opt_num(args, 3, 1.0)?.trunc() as i64;
            if !matches!(mm, -1..=2)
                || !matches!(search_mode, -2 | -1 | 1 | 2)
                || (mm == 2 && search_mode.abs() == 2)
            {
                return Err(ErrKind::Value);
            }
            let (kr, kc) = range_dims(key_arg);
            if kr > 1 || kc > 1 {
                let total = super::checked_array_len(kr, kc, super::MAX_ARRAY_CELLS)?;
                let pos_vec = if search_mode.abs() == 2 {
                    Some(LookupKind::AnyNonError.positions(vals, vals.len(), 1))
                } else {
                    None
                };
                let pos = match &pos_vec {
                    Some(p) => XLookupPositions::from_precomputed(p.as_deref()),
                    None => XLookupPositions::Uncomputed,
                };
                let mut out = Vec::with_capacity(total);
                for needle in key_arg.slice().iter().take(total) {
                    if let FValue::Error(e) = needle {
                        out.push(FValue::Error(*e));
                        continue;
                    }
                    match xlookup_search(vals, vals.len(), 1, pos, needle, mm, search_mode)? {
                        Some(i) => out.push(FValue::number((i + 1) as f64)),
                        None => out.push(FValue::Error(ErrKind::Na)),
                    }
                }
                return Ok(FValue::Array(std::sync::Arc::new(super::value::Array::new(kr, kc, out))));
            }
            let needle = arg(args, 0);
            if let FValue::Error(e) = needle {
                return Err(e);
            }
            let hit = xlookup_search(vals, vals.len(), 1, XLookupPositions::Uncomputed, &needle, mm, search_mode)?;
            hit.map(|i| FValue::number((i + 1) as f64)).ok_or(ErrKind::Na)
        }),
        FuncId::XLookup => r(|| {
            let key_arg = args.first().ok_or(ErrKind::Value)?;
            let lookup = args.get(1).ok_or(ErrKind::Value)?;
            let ret = args.get(2).ok_or(ErrKind::Value)?;
            let vals = lookup.slice();
            let (l_rows, l_cols) = range_dims(lookup);
            if l_rows > 1 && l_cols > 1 {
                return Err(ErrKind::Value);
            }
            let (rows, cols) = range_dims(ret);
            let vertical = !(l_rows == 1 && l_cols > 1);
            let dims_ok = if l_rows == 1 && l_cols == 1 {
                rows == 1 || cols == 1
            } else if vertical {
                rows == l_rows
            } else {
                cols == l_cols
            };
            if !dims_ok {
                return Err(ErrKind::Value);
            }
            let match_mode = opt_num(args, 4, 0.0)?.trunc() as i64;
            let search_mode = opt_num(args, 5, 1.0)?.trunc() as i64;
            if !matches!(match_mode, -1..=2)
                || !matches!(search_mode, -2 | -1 | 1 | 2)
                || (match_mode == 2 && search_mode.abs() == 2)
            {
                return Err(ErrKind::Value);
            }
            let vertical_ret = if l_rows == 1 && l_cols == 1 {
                rows == 1
            } else {
                vertical
            };
            let (kr, kc) = range_dims(key_arg);
            if kr > 1 || kc > 1 {
                let total = super::checked_array_len(kr, kc, super::MAX_ARRAY_CELLS)?;
                let pos_vec = if search_mode.abs() == 2 {
                    Some(LookupKind::AnyNonError.positions(vals, vals.len(), 1))
                } else {
                    None
                };
                let pos = match &pos_vec {
                    Some(p) => XLookupPositions::from_precomputed(p.as_deref()),
                    None => XLookupPositions::Uncomputed,
                };
                let miss_val = match args.get(3) {
                    None | Some(Arg::Val(FValue::Empty)) => FValue::Error(ErrKind::Na),
                    Some(Arg::Val(FValue::Array(a))) if a.rows > 1 || a.cols > 1 => {
                        FValue::Error(ErrKind::Value)
                    }
                    Some(Arg::Val(v)) => v.scalar(),
                    Some(Arg::Range { values, rows, cols }) => {
                        if *rows > 1 || *cols > 1 {
                            FValue::Error(ErrKind::Value)
                        } else {
                            values.first().cloned().unwrap_or(FValue::Empty)
                        }
                    }
                };
                let mut out = Vec::with_capacity(total);
                for needle in key_arg.slice().iter().take(total) {
                    if let FValue::Error(e) = needle {
                        out.push(FValue::Error(*e));
                        continue;
                    }
                    match xlookup_search(vals, vals.len(), 1, pos, needle, match_mode, search_mode)? {
                        Some(i) => out.push(if vertical_ret {
                            range_get(ret, i, 0)
                        } else {
                            range_get(ret, 0, i)
                        }),
                        None => out.push(miss_val.clone()),
                    }
                }
                return Ok(FValue::Array(std::sync::Arc::new(super::value::Array::new(kr, kc, out))));
            }
            let needle = arg(args, 0);
            if let FValue::Error(e) = needle {
                return Err(e);
            }
            if let Some(i) = xlookup_search(vals, vals.len(), 1, XLookupPositions::Uncomputed, &needle, match_mode, search_mode)? {
                return Ok(if vertical_ret {
                    if cols <= 1 {
                        range_get(ret, i, 0)
                    } else {
                        let row_data = (0..cols).map(|c| range_get(ret, i, c)).collect();
                        FValue::Array(std::sync::Arc::new(super::value::Array::new(1, cols, row_data)))
                    }
                } else if rows <= 1 {
                    range_get(ret, 0, i)
                } else {
                    let col_data = (0..rows).map(|r| range_get(ret, r, i)).collect();
                    FValue::Array(std::sync::Arc::new(super::value::Array::new(rows, 1, col_data)))
                });
            }
            if let Some(nf) = args.get(3) {
                match nf {
                    Arg::Val(FValue::Empty) => {}
                    Arg::Val(v) => return Ok(v.clone()),
                    Arg::Range { values, rows, cols } => {
                        if *rows <= 1 && *cols <= 1 {
                            return Ok(values.first().cloned().unwrap_or(FValue::Empty));
                        }
                        return Ok(FValue::Array(std::sync::Arc::new(
                            super::value::Array::from_shared(*rows, *cols, values.clone()),
                        )));
                    }
                }
            }
            Err(ErrKind::Na)
        }),
        FuncId::Index => r(|| {
            let area = args.first().ok_or(ErrKind::Value)?;
            if let Arg::Val(FValue::Error(e)) = area {
                return Err(*e);
            }
            if args.len() >= 4 {
                let area_f = num(args, 3)?;
                if !area_f.is_finite() || area_f < 1.0 {
                    return Err(ErrKind::Value);
                }
                let area_i = area_f.trunc() as usize;
                if area_i > 1 {
                    return Err(ErrKind::Ref);
                }
            }
            let (rows, cols) = range_dims(area);
            let has_col = args.len() > 2;
            let row_arg = args.get(1).ok_or(ErrKind::Value)?;
            let (rr, rc) = range_dims(row_arg);
            let (cr, cc) = args.get(2).map_or((1, 1), range_dims);
            let is_lifted = rr > 1 || rc > 1 || cr > 1 || cc > 1;

            let eval_one = |rv: &FValue, cv_opt: Option<&FValue>, scalar_only: bool| -> Result<FValue, ErrKind> {
                let row_raw = rv.to_number()?;
                if !row_raw.is_finite() || row_raw < 0.0 {
                    return Err(ErrKind::Value);
                }
                let row = row_raw.trunc() as usize;
                let col = if let Some(cv) = cv_opt {
                    let col_raw = cv.to_number()?;
                    if !col_raw.is_finite() || col_raw < 0.0 {
                        return Err(ErrKind::Value);
                    }
                    col_raw.trunc() as usize
                } else {
                    0
                };
                if !has_col && rows > 1 && cols > 1 {
                    return Err(ErrKind::Ref);
                }
                if !has_col && rows == 1 && cols > 1 {
                    if row == 0 {
                        if scalar_only {
                            return Ok(range_get(area, 0, 0));
                        }
                        let data = (0..cols).map(|c| range_get(area, 0, c)).collect();
                        return Ok(FValue::Array(std::sync::Arc::new(super::value::Array::new(1, cols, data))));
                    }
                    if row > cols {
                        return Err(ErrKind::Ref);
                    }
                    return Ok(range_get(area, 0, row - 1));
                }
                if row == 0 {
                    let target_c = if has_col {
                        if col == 0 {
                            if scalar_only {
                                return Ok(range_get(area, 0, 0));
                            }
                            let data = area.slice().to_vec();
                            return Ok(FValue::Array(std::sync::Arc::new(super::value::Array::new(rows, cols, data))));
                        }
                        if col > cols {
                            return Err(ErrKind::Ref);
                        }
                        col - 1
                    } else {
                        0
                    };
                    if scalar_only || rows <= 1 {
                        return Ok(range_get(area, 0, target_c));
                    }
                    let col_data = (0..rows).map(|r| range_get(area, r, target_c)).collect();
                    return Ok(FValue::Array(std::sync::Arc::new(super::value::Array::new(rows, 1, col_data))));
                }
                if has_col && col == 0 {
                    if row > rows {
                        return Err(ErrKind::Ref);
                    }
                    if scalar_only || cols <= 1 {
                        return Ok(range_get(area, row - 1, 0));
                    }
                    let row_data = (0..cols).map(|c| range_get(area, row - 1, c)).collect();
                    return Ok(FValue::Array(std::sync::Arc::new(super::value::Array::new(1, cols, row_data))));
                }
                let target_c = if has_col { col - 1 } else { 0 };
                if row > rows || target_c >= cols {
                    return Err(ErrKind::Ref);
                }
                Ok(range_get(area, row - 1, target_c))
            };

            if !is_lifted {
                let rv = row_arg.first();
                let cv = args.get(2).map(Arg::first);
                return eval_one(&rv, cv.as_ref(), false);
            }
            let mut lift_vec = Vec::with_capacity(2);
            lift_vec.push(row_arg);
            if let Some(col_arg) = args.get(2) {
                lift_vec.push(col_arg);
            }
            lift_broadcast(&lift_vec, |vals| eval_one(vals[0], vals.get(1).copied(), true))
        }),
        FuncId::Lookup => r(|| {
            let key_arg = args.first().ok_or(ErrKind::Value)?;
            let lookup_arg = args.get(1).ok_or(ErrKind::Value)?;
            if let Arg::Val(FValue::Error(e)) = lookup_arg {
                return Err(*e);
            }
            let (lr, lc) = range_dims(lookup_arg);
            let lookup_slice = lookup_arg.slice();
            if let Some(result_arg) = args.get(2) {
                // 3-arg 向量形式
                if lr > 1 && lc > 1 {
                    return Err(ErrKind::Na);
                }
                let res_slice = result_arg.slice();
                let l_len = lookup_slice.len();
                return lift_broadcast(&[key_arg], |vals| {
                    let needle = vals[0];
                    if let FValue::Error(e) = needle {
                        return Err(*e);
                    }
                    match approximate_match(lookup_slice, l_len, 1, needle, true) {
                        Some(i) => Ok(res_slice.get(i).cloned().unwrap_or(FValue::Error(ErrKind::Na))),
                        None => Err(ErrKind::Na),
                    }
                });
            }
            // 2-arg 数组形式：rows >= cols 时搜首列返末列，否则搜首行返末行
            let by_col = lr >= lc;
            let (l_len, stride) = if by_col { (lr, lc) } else { (lc, 1) };
            lift_broadcast(&[key_arg], |vals| {
                let needle = vals[0];
                if let FValue::Error(e) = needle {
                    return Err(*e);
                }
                match approximate_match(lookup_slice, l_len, stride, needle, true) {
                    Some(i) => Ok(if by_col {
                        range_get(lookup_arg, i, lc.saturating_sub(1))
                    } else {
                        range_get(lookup_arg, lr.saturating_sub(1), i)
                    }),
                    None => Err(ErrKind::Na),
                }
            })
        }),

        // ---------------- 日期时间
        FuncId::Today => FValue::number(ctx.now_serial().floor()),
        FuncId::Now => FValue::number(ctx.now_serial()),
        FuncId::Date => r(|| {
            let y_f = num(args, 0)?;
            if !y_f.is_finite() || !(0.0..10_000.0).contains(&y_f) {
                return Err(ErrKind::Num);
            }
            let m = checked_i64_trunc(num(args, 1)?)?;
            let d = checked_i64_trunc(num(args, 2)?)?;
            excel_date(ctx.date_system, y_f.trunc() as i64, m, d).map(FValue::number)
        }),
        FuncId::Time => r(|| {
            let h = checked_i64_trunc(num(args, 0)?)?;
            let m = checked_i64_trunc(num(args, 1)?)?;
            let s = checked_i64_trunc(num(args, 2)?)?;
            let total = h
                .checked_mul(3600)
                .and_then(|v| v.checked_add(m.checked_mul(60)?))
                .and_then(|v| v.checked_add(s))
                .ok_or(ErrKind::Num)?;
            if total < 0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((total.rem_euclid(86_400) as f64) / 86_400.0))
        }),
        FuncId::Year => r(|| {
            let (y, _, _) =
                serial_to_date_in(ctx.date_system, date_arg(ctx.date_system, args, 0)?)
                    .ok_or(ErrKind::Num)?;
            Ok(FValue::number(y as f64))
        }),
        FuncId::Month => r(|| {
            let (_, m, _) =
                serial_to_date_in(ctx.date_system, date_arg(ctx.date_system, args, 0)?)
                    .ok_or(ErrKind::Num)?;
            Ok(FValue::number(m as f64))
        }),
        FuncId::Day => r(|| {
            let (_, _, d) =
                serial_to_date_in(ctx.date_system, date_arg(ctx.date_system, args, 0)?)
                    .ok_or(ErrKind::Num)?;
            Ok(FValue::number(d as f64))
        }),
        FuncId::Hour | FuncId::Minute | FuncId::Second => r(|| {
            let serial = date_arg(ctx.date_system, args, 0)?;
            if !serial.is_finite() || serial < 0.0 {
                return Err(ErrKind::Num);
            }
            let total_secs = ((serial.fract() * 86_400.0).round() as u64) % 86_400;
            let val = match id {
                FuncId::Hour => total_secs / 3600,
                FuncId::Minute => (total_secs % 3600) / 60,
                FuncId::Second => total_secs % 60,
                _ => unreachable!(),
            };
            Ok(FValue::number(val as f64))
        }),
        FuncId::Weekday => r(|| {
            let serial = checked_date_serial(ctx.date_system, date_arg(ctx.date_system, args, 0)?)?;
            let t = opt_num(args, 1, 1.0)?.trunc() as i64;
            let adj = serial + if ctx.date_system.is_1904() { 1462 } else { 0 };
            let sun0 = (adj + 6).rem_euclid(7); // 0=Sunday .. 6=Saturday
            let v = match t {
                1 | 17 => sun0 + 1,
                2 | 11 => (sun0 + 6) % 7 + 1,
                3 => (sun0 + 6) % 7,
                12 => (sun0 + 5) % 7 + 1,
                13 => (sun0 + 4) % 7 + 1,
                14 => (sun0 + 3) % 7 + 1,
                15 => (sun0 + 2) % 7 + 1,
                16 => (sun0 + 1) % 7 + 1,
                _ => return Err(ErrKind::Num),
            };
            Ok(FValue::number(v as f64))
        }),
        FuncId::EDate => r(|| {
            let serial = date_arg(ctx.date_system, args, 0)?;
            let months = checked_i64_trunc(num(args, 1)?)?;
            let (y, m, d) = serial_to_date_in(ctx.date_system, serial).ok_or(ErrKind::Num)?;
            let base = (y as i64)
                .checked_mul(12)
                .and_then(|v| v.checked_add(m as i64 - 1))
                .ok_or(ErrKind::Num)?;
            let total = base.checked_add(months).ok_or(ErrKind::Num)?;
            let y2 = i32::try_from(total.div_euclid(12)).map_err(|_| ErrKind::Num)?;
            let m2 = (total.rem_euclid(12) + 1) as u32;
            if !ctx.date_system.is_1904() && y2 < 1900 {
                return Err(ErrKind::Num);
            }
            let out = if d == 0 {
                if months == 0 {
                    0.0
                } else {
                    date_to_serial_in(ctx.date_system, y2, m2, 1).ok_or(ErrKind::Num)? - 1.0
                }
            } else {
                let d2 = d.min(days_in_month(y2, m2));
                date_to_serial_in(ctx.date_system, y2, m2, d2).ok_or(ErrKind::Num)?
            };
            if !out.is_finite() || out < 0.0 || out > max_date_serial(ctx.date_system) as f64 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(out))
        }),
        FuncId::EOMonth => r(|| {
            let serial = date_arg(ctx.date_system, args, 0)?;
            let months = checked_i64_trunc(num(args, 1)?)?;
            let (y, m, _) = serial_to_date_in(ctx.date_system, serial).ok_or(ErrKind::Num)?;
            let base = (y as i64)
                .checked_mul(12)
                .and_then(|v| v.checked_add(m as i64 - 1))
                .ok_or(ErrKind::Num)?;
            let total = base.checked_add(months).ok_or(ErrKind::Num)?;
            let y2 = i32::try_from(total.div_euclid(12)).map_err(|_| ErrKind::Num)?;
            let m2 = (total.rem_euclid(12) + 1) as u32;
            if !ctx.date_system.is_1904() && y2 < 1900 {
                return Err(ErrKind::Num);
            }
            let out = date_to_serial_in(ctx.date_system, y2, m2, days_in_month(y2, m2))
                .ok_or(ErrKind::Num)?;
            if !out.is_finite() || out < 0.0 || out > max_date_serial(ctx.date_system) as f64 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(out))
        }),
        FuncId::Days => r(|| {
            let end = checked_date_serial(ctx.date_system, date_arg(ctx.date_system, args, 0)?)?;
            let start = checked_date_serial(ctx.date_system, date_arg(ctx.date_system, args, 1)?)?;
            Ok(FValue::number((end - start) as f64))
        }),
        FuncId::DateDif => r(|| {
            let a = date_arg(ctx.date_system, args, 0)?.floor();
            let b = date_arg(ctx.date_system, args, 1)?.floor();
            if a > b {
                return Err(ErrKind::Num);
            }
            let unit = text(args, 2)?.to_ascii_uppercase();
            let (y1, m1, d1) = serial_to_date_in(ctx.date_system, a).ok_or(ErrKind::Num)?;
            let (y2, m2, d2) = serial_to_date_in(ctx.date_system, b).ok_or(ErrKind::Num)?;
            let v = match unit.as_str() {
                "D" => b - a,
                "M" => ((y2 - y1) * 12 + m2 as i32 - m1 as i32 - if d2 < d1 { 1 } else { 0 }) as f64,
                "Y" => (y2 - y1 - if (m2, d2) < (m1, d1) { 1 } else { 0 }) as f64,
                "YM" => (((m2 as i32 - m1 as i32) - if d2 < d1 { 1 } else { 0 }).rem_euclid(12)) as f64,
                "MD" => {
                    let mut md = d2 as i32 - d1 as i32;
                    if md < 0 {
                        let pm = if m2 == 1 { 12 } else { m2 - 1 };
                        let py = if m2 == 1 { y2 - 1 } else { y2 };
                        md += days_in_month(py, pm) as i32;
                    }
                    md as f64
                }
                "YD" => {
                    let (sy1, sm1, sd1) = if d1 == 0 { (1899, 12, 31) } else { (y1, m1, d1) };
                    let (sy2, sm2, sd2) = if d2 == 0 { (1899, 12, 31) } else { (y2, m2, d2) };
                    let ann_y = if (sm2, sd2) >= (sm1, sd1) { sy2 } else { sy2 - 1 };
                    if ann_y == sy1 {
                        b - a
                    } else {
                        let ann_d = sd1.min(days_in_month(ann_y, sm1));
                        (days_from_civil(sy2, sm2, sd2) - days_from_civil(ann_y, sm1, ann_d)) as f64
                    }
                }
                _ => return Err(ErrKind::Num),
            };
            Ok(FValue::number(v))
        }),
        FuncId::WeekNum => r(|| {
            let s_int = checked_date_serial(ctx.date_system, date_arg(ctx.date_system, args, 0)?)?;
            let serial = s_int as f64;
            let rt = opt_num(args, 1, 1.0)?.trunc() as i64;
            if rt == 21 {
                // ISO 8601 周数（周一为周首，含当年首个周四的周为第 1 周）
                let adj = s_int + if ctx.date_system.is_1904() { 1462 } else { 0 };
                let mon0 = (adj + 5).rem_euclid(7); // 0=Mon..6=Sun
                let thu_serial = s_int + (3 - mon0);
                let (iso_y, _, _) = serial_to_date_unclamped(ctx.date_system, thu_serial);
                let jan4 = date_to_serial_in(ctx.date_system, iso_y, 1, 4).ok_or(ErrKind::Num)? as i64;
                let jan4_adj = jan4 + if ctx.date_system.is_1904() { 1462 } else { 0 };
                let jan4_mon0 = (jan4_adj + 5).rem_euclid(7);
                let week1_mon = jan4 - jan4_mon0;
                let wn = (s_int - week1_mon).div_euclid(7) + 1;
                return Ok(FValue::number(wn as f64));
            }
            let start_dow: i64 = match rt {
                1 | 17 => 0, // Sun
                2 | 11 => 1, // Mon
                12 => 2,     // Tue
                13 => 3,     // Wed
                14 => 4,     // Thu
                15 => 5,     // Fri
                16 => 6,     // Sat
                _ => return Err(ErrKind::Num),
            };
            let (y, _, _) = serial_to_date_in(ctx.date_system, serial).ok_or(ErrKind::Num)?;
            let jan1 = date_to_serial_in(ctx.date_system, y, 1, 1).ok_or(ErrKind::Num)?;
            let jan1_adj = jan1 as i64 + if ctx.date_system.is_1904() { 1462 } else { 0 };
            let jan1_sun0 = (jan1_adj + 6).rem_euclid(7);
            let offset = (jan1_sun0 - start_dow).rem_euclid(7) as f64;
            Ok(FValue::number(((serial - jan1 + offset) / 7.0).floor() + 1.0))
        }),
        FuncId::NetworkDays => r(|| {
            let a = strict_date_arg(ctx.date_system, args, 0)?;
            let b = strict_date_arg(ctx.date_system, args, 1)?;
            let mut holidays = Vec::new();
            if let Some(h_arg) = args.get(2) {
                for v in h_arg.slice() {
                    match v {
                        FValue::Empty => {}
                        FValue::Error(e) => return Err(*e),
                        _ => {
                            let hf = strict_date_val(ctx.date_system, v)?;
                            if !hf.is_finite() {
                                return Err(ErrKind::Num);
                            }
                            holidays.push(hf.floor() as i64);
                        }
                    }
                }
            }
            let mask = [false, false, false, false, false, true, true];
            networkdays_core(ctx.date_system, a, b, &mask, &holidays).map(FValue::number)
        }),
        FuncId::Workday => r(|| {
            let start = date_arg(ctx.date_system, args, 0)?;
            let days = num(args, 1)?;
            let mut holidays = Vec::new();
            if let Some(h_arg) = args.get(2) {
                for v in h_arg.slice() {
                    match v {
                        FValue::Empty => {}
                        FValue::Error(e) => return Err(*e),
                        _ => {
                            let hf = date_val(ctx.date_system, v)?;
                            if !hf.is_finite() {
                                return Err(ErrKind::Num);
                            }
                            holidays.push(hf.floor() as i64);
                        }
                    }
                }
            }
            let mask = [false, false, false, false, false, true, true];
            workday_core(ctx.date_system, start, days, &mask, &holidays).map(FValue::number)
        }),
        FuncId::YearFrac => r(|| {
            let start = date_arg(ctx.date_system, args, 0)?.floor();
            let end = date_arg(ctx.date_system, args, 1)?.floor();
            let basis_raw = opt_num(args, 2, 0.0)?;
            if !basis_raw.is_finite() || basis_raw < 0.0 || basis_raw.trunc() > 4.0 {
                return Err(ErrKind::Num);
            }
            let basis = basis_raw.trunc() as i32;
            year_fraction_in(ctx.date_system, start.min(end), start.max(end), basis).map(FValue::number)
        }),

        // ---------------- 财务
        FuncId::Pmt => r(|| {
            let rate = num(args, 0)?;
            let nper = num(args, 1)?;
            let pv = num(args, 2)?;
            let fv = opt_num(args, 3, 0.0)?;
            let t = if opt_num(args, 4, 0.0)? != 0.0 { 1.0 } else { 0.0 };
            if rate == -1.0 || nper == 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number(pmt(rate, nper, pv, fv, t)))
        }),
        FuncId::Fv => r(|| {
            let rate = num(args, 0)?;
            let nper = num(args, 1)?;
            let pmt_v = num(args, 2)?;
            let pv = opt_num(args, 3, 0.0)?;
            let t = if opt_num(args, 4, 0.0)? != 0.0 { 1.0 } else { 0.0 };
            Ok(FValue::number(fv(rate, nper, pmt_v, pv, t)))
        }),
        FuncId::Pv => r(|| {
            let rate = num(args, 0)?;
            let nper = num(args, 1)?;
            let pmt_v = num(args, 2)?;
            let fv_ = opt_num(args, 3, 0.0)?;
            let t = if opt_num(args, 4, 0.0)? != 0.0 { 1.0 } else { 0.0 };
            Ok(FValue::number(pv(rate, nper, pmt_v, fv_, t)?))
        }),
        FuncId::Nper => r(|| {
            let rate = num(args, 0)?;
            let pmt_v = num(args, 1)?;
            let pv_ = num(args, 2)?;
            let fv_ = opt_num(args, 3, 0.0)?;
            let t = if opt_num(args, 4, 0.0)? != 0.0 { 1.0 } else { 0.0 };
            if rate == 0.0 {
                if pmt_v == 0.0 {
                    return Err(ErrKind::Div0);
                }
                return Ok(FValue::number(-(pv_ + fv_) / pmt_v));
            }
            if rate <= -1.0 {
                return Err(ErrKind::Num);
            }
            let z = pmt_v * (1.0 + rate * t) / rate;
            let num_ = z - fv_;
            let den = pv_ + z;
            if num_ / den <= 0.0 {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((num_ / den).ln() / (1.0 + rate).ln()))
        }),
        FuncId::Ipmt => r(|| {
            let rate = num(args, 0)?;
            let per = num(args, 1)?;
            let nper = num(args, 2)?;
            let pv_ = num(args, 3)?;
            let fv_ = opt_num(args, 4, 0.0)?;
            let t = if opt_num(args, 5, 0.0)? != 0.0 { 1.0 } else { 0.0 };
            if per < 1.0 || per > nper {
                return Err(ErrKind::Num);
            }
            let p = pmt(rate, nper, pv_, fv_, t);
            let interest = ipmt_calc(rate, per, p, pv_, t);
            Ok(FValue::number(interest))
        }),
        FuncId::Ppmt => r(|| {
            let rate = num(args, 0)?;
            let per = num(args, 1)?;
            let nper = num(args, 2)?;
            let pv_ = num(args, 3)?;
            let fv_ = opt_num(args, 4, 0.0)?;
            let t = if opt_num(args, 5, 0.0)? != 0.0 { 1.0 } else { 0.0 };
            if per < 1.0 || per > nper || rate == -1.0 {
                return Err(ErrKind::Num);
            }
            if rate == 0.0 {
                return Ok(FValue::number(-(pv_ + fv_) / nper));
            }
            if t != 0.0 && per <= 1.0 {
                return Ok(FValue::number(pmt(rate, nper, pv_, fv_, t)));
            }
            // 使用代数消元闭式 `-(r*(pv+fv))*q^exp / (q^n - 1)`，避免 `p - interest` 在大利率下发生灾难性相消
            let q = 1.0 + rate;
            let exp = if t != 0.0 { per - 2.0 } else { per - 1.0 };
            let (p_n, installments) = annuity_factors(rate, nper, 0.0);
            let principal = if p_n.is_infinite() {
                -(rate * (pv_ + fv_)) * q.powf(exp - nper)
            } else {
                -(pv_ + fv_) * q.powf(exp) / installments
            };
            Ok(FValue::number(principal))
        }),
        FuncId::Npv => r(|| {
            let rate = num(args, 0)?;
            let flows = numbers(args, 1)?;
            if rate == -1.0 && !flows.is_empty() {
                return Err(ErrKind::Div0);
            }
            let v = flows.iter().rev().fold(0.0, |pv, cash| (pv + cash) / (1.0 + rate));
            Ok(FValue::number(v))
        }),
        FuncId::Sln => r(|| {
            let cost = num(args, 0)?;
            let salvage = num(args, 1)?;
            let life = num(args, 2)?;
            if life == 0.0 {
                return Err(ErrKind::Div0);
            }
            Ok(FValue::number((cost - salvage) / life))
        }),
        FuncId::Syd => r(|| {
            let cost = num(args, 0)?;
            let salvage = num(args, 1)?;
            let life = num(args, 2)?;
            let per = num(args, 3)?;
            if salvage < 0.0 || life <= 0.0 || per <= 0.0 || per > life {
                return Err(ErrKind::Num);
            }
            Ok(FValue::number((cost - salvage) * (life - per + 1.0) * 2.0 / (life * (life + 1.0))))
        }),

        // ---------------- 信息
        FuncId::IsBlank => r(|| lift_unary(args, |v| Ok(FValue::Bool(matches!(v, FValue::Empty))))),
        FuncId::IsNumber => r(|| lift_unary(args, |v| Ok(FValue::Bool(matches!(v, FValue::Number(_)))))),
        FuncId::IsText => r(|| lift_unary(args, |v| Ok(FValue::Bool(matches!(v, FValue::Text(_)))))),
        FuncId::IsNonText => r(|| lift_unary(args, |v| Ok(FValue::Bool(!matches!(v, FValue::Text(_)))))),
        FuncId::IsLogical => r(|| lift_unary(args, |v| Ok(FValue::Bool(matches!(v, FValue::Bool(_)))))),
        FuncId::IsEven | FuncId::IsOdd => r(|| lift_unary(args, |v| {
            let n = match v {
                FValue::Error(e) => return Err(*e),
                FValue::Bool(_) => return Err(ErrKind::Value),
                FValue::Empty => 0.0,
                FValue::Number(n) => *n,
                FValue::Text(_) => v.to_number()?,
                _ => return Err(ErrKind::Value),
            };
            if !n.is_finite() {
                return Err(ErrKind::Num);
            }
            let even = (n.trunc() % 2.0) == 0.0;
            Ok(FValue::Bool(if id == FuncId::IsEven { even } else { !even }))
        })),
        FuncId::IsError => r(|| lift_unary(args, |v| Ok(FValue::Bool(v.is_error())))),
        FuncId::IsErr => r(|| lift_unary(args, |v| Ok(FValue::Bool(matches!(v, FValue::Error(e) if *e != ErrKind::Na))))),
        FuncId::IsNa => r(|| lift_unary(args, |v| Ok(FValue::Bool(matches!(v, FValue::Error(ErrKind::Na)))))),
        FuncId::IsRef => FValue::Bool(false),
        FuncId::Na => FValue::Error(ErrKind::Na),
        FuncId::N => r(|| match arg(args, 0) {
            FValue::Number(n) => Ok(FValue::number(n)),
            FValue::Bool(b) => Ok(FValue::number(if b { 1.0 } else { 0.0 })),
            FValue::Error(e) => Err(e),
            _ => Ok(FValue::number(0.0)),
        }),
        FuncId::Type => FValue::number(match args.first() {
            None => 1.0,
            Some(Arg::Range { rows, cols, .. }) if *rows > 1 || *cols > 1 => 64.0,
            Some(Arg::Val(FValue::Array(_))) => 64.0,
            Some(a) => match a.first() {
                FValue::Array(_) => 64.0,
                FValue::Number(_) | FValue::Empty => 1.0,
                FValue::Text(_) => 2.0,
                FValue::Bool(_) => 4.0,
                FValue::Error(_) => 16.0,
                FValue::Lambda(_) => 128.0,
            },
        }),
        FuncId::ErrorType => r(|| match arg(args, 0) {
            FValue::Error(e) => Ok(FValue::number(match e {
                ErrKind::Null => 1.0,
                ErrKind::Div0 => 2.0,
                ErrKind::Value => 3.0,
                ErrKind::Ref => 4.0,
                ErrKind::Name => 5.0,
                ErrKind::Num => 6.0,
                ErrKind::Na => 7.0,
                ErrKind::Circular => 4.0,
                ErrKind::Spill => 9.0,
                ErrKind::Field => 13.0,
                ErrKind::Calc => 14.0,
            })),
            _ => Err(ErrKind::Na),
        }),

        _ => crate::formula::array::call_array(name, args)
            .or_else(|| crate::formula::extra::call_extra_in(ctx.date_system, name, args))
            .unwrap_or_else(unknown),
    }
}

// ---------------------------------------------------------------- 辅助实现

pub(crate) fn opt_bool(args: &[Arg], i: usize, d: bool) -> bool {
    args.get(i).and_then(|a| a.first().to_bool().ok()).unwrap_or(d)
}

pub(crate) fn gcd(a: i64, b: i64) -> i64 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

pub(crate) fn std_dev(v: &[f64], sample: bool) -> Result<f64, ErrKind> {
    let n = v.len();
    if n == 0 || (sample && n < 2) {
        return Err(ErrKind::Div0);
    }
    let m = v.iter().sum::<f64>() / n as f64;
    let ss = v.iter().map(|x| (x - m).powi(2)).sum::<f64>();
    let denom = if sample { n - 1 } else { n } as f64;
    Ok((ss / denom).sqrt())
}

pub(crate) fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let pos = p * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
    }
}

// Keep the growth factor and the accumulated installments separate:
// 1 + rate can round to 1 even when the installments are substantial.
fn annuity_factors(rate: f64, nper: f64, t: f64) -> (f64, f64) {
    if rate == 0.0 {
        return (1.0, nper);
    }
    let due = 1.0 + rate * t;
    if nper == 1.0 {
        return (1.0 + rate, due);
    }
    if rate.abs() < 1e-4 {
        let log = rate.ln_1p() * nper;
        return (log.exp(), due * (log.exp_m1() / rate));
    }
    let p = (1.0 + rate).powf(nper);
    (p, due * ((p - 1.0) / rate))
}

fn pmt(rate: f64, nper: f64, pv: f64, fv: f64, t: f64) -> f64 {
    let (p, installments) = annuity_factors(rate, nper, t);
    -(pv * p + fv) / installments
}

pub(super) fn year_fraction_in(sys: DateSystem, start: f64, end: f64, basis: i32) -> Result<f64, ErrKind> {
    if start < 0.0 || end > date_to_serial_in(sys, 9999, 12, 31).ok_or(ErrKind::Num)? {
        return Err(ErrKind::Num);
    }
    let calendar = |serial| {
        if serial == 0.0 && !sys.is_1904() {
            Ok((1900, 1, 0))
        } else {
            serial_to_date_in(sys, serial).ok_or(ErrKind::Num)
        }
    };
    let (y1, m1, d1) = calendar(start)?;
    let (y2, m2, d2) = calendar(end)?;
    let actual = end - start;
    match basis {
        0 | 4 => {
            let last_feb = |year, month, day| month == 2 && days_in_month(year, 2) == day;
            let (from, to) = if basis == 4 {
                (d1.min(30), d2.min(30))
            } else if last_feb(y1, m1, d1) {
                (30, if last_feb(y2, m2, d2) { 30 } else { d2 })
            } else {
                (d1.min(30), if d1 >= 30 { d2.min(30) } else { d2 })
            };
            let days = 360 * (y2 - y1) + 30 * (m2 as i32 - m1 as i32) + to as i32 - from as i32;
            Ok(days as f64 / 360.0)
        }
        1 => {
            // For periods longer than a year, Excel averages the lengths of all
            // calendar years touched, including the first and last.
            let longer = y2 > y1 + 1 || (y2 == y1 + 1 && (m2, d2) > (m1, d1));
            let denominator = if longer {
                let days = days_from_civil(y2 + 1, 1, 1) - days_from_civil(y1, 1, 1);
                days as f64 / f64::from(y2 - y1 + 1)
            } else {
                let leap = |year| days_in_month(year, 2) == 29;
                let includes_leap = (leap(y1) && (y1 == y2 || m1 <= 2))
                    || (leap(y2) && (m2, d2) >= (2, 29));
                if includes_leap { 366.0 } else { 365.0 }
            };
            Ok(actual / denominator)
        }
        2 => Ok(actual / 360.0),
        3 => Ok(actual / 365.0),
        _ => Err(ErrKind::Num),
    }
}

fn fv(rate: f64, nper: f64, pmt_v: f64, pv: f64, t: f64) -> f64 {
    let (p, installments) = annuity_factors(rate, nper, t);
    -(pv * p + pmt_v * installments)
}

fn pv(rate: f64, nper: f64, pmt_v: f64, fv: f64, t: f64) -> Result<f64, ErrKind> {
    let (p, installments) = annuity_factors(rate, nper, t);
    if p == 0.0 {
        return Err(ErrKind::Div0);
    }
    Ok(-(fv + pmt_v * installments) / p)
}

fn fv_after(rate: f64, nper: f64, pmt_v: f64, pv: f64, t: f64) -> f64 {
    fv(rate, nper, pmt_v, pv, t)
}

fn rand_f64() -> f64 {
    use std::cell::Cell;
    use std::time::{SystemTime, UNIX_EPOCH};
    thread_local! {
        static SEED: Cell<u64> = Cell::new(
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(12345)
        );
    }
    SEED.with(|s| {
        let mut x = s.get();
        // xorshift64*
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        s.set(x);
        ((x.wrapping_mul(0x2545F4914F6CDD1D)) >> 11) as f64 / (1u64 << 53) as f64
    })
}

/// 按 y/m/d 记号逐个展开日期格式：`yyyy`/`yy`/`y`、`mm`/`m`、`dd`/`d`。
/// 和 Excel 一样，格式里夹着的中文（如 `yyyy年m月d日`）原样保留；
/// 双引号包裹的段落与反斜杠转义都按字面输出。
/// 三字母以上的 m/d（`mmm` 月份名、`ddd` 星期名）依赖区域语言，这里按数值展开。
/// 由年月日算星期（0=周日），与 Excel 的 WEEKDAY(...,1) 一致。
fn weekday_from_ymd(y: i32, m: u32, d: u32) -> usize {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let yy = if m < 3 { y - 1 } else { y };
    let w = (yy + yy / 4 - yy / 100 + yy / 400 + T[(m as usize - 1).min(11)] + d as i32) % 7;
    w.rem_euclid(7) as usize
}

fn format_date_tokens(fmt: &str, y: i32, m: u32, d: u32) -> Option<String> {
    let chars: Vec<char> = fmt.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' {
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                out.push(chars[i]);
                i += 1;
            }
            i += 1;
            continue;
        }
        if c == '\\' && i + 1 < chars.len() {
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        let lower = c.to_ascii_lowercase();
        if !matches!(lower, 'y' | 'm' | 'd') {
            out.push(c);
            i += 1;
            continue;
        }
        let mut j = i;
        while j < chars.len() && chars[j].to_ascii_lowercase() == lower {
            j += 1;
        }
        let run = j - i;
        match lower {
            'y' => {
                if run <= 2 {
                    out.push_str(&format!("{:02}", y.rem_euclid(100)));
                } else {
                    out.push_str(&format!("{y:04}"));
                }
            }
            'm' => {
                const MON: [&str; 12] = [
                    "January", "February", "March", "April", "May", "June", "July", "August",
                    "September", "October", "November", "December",
                ];
                match run {
                    1 => out.push_str(&m.to_string()),
                    2 => out.push_str(&format!("{m:02}")),
                    3 => out.push_str(&MON[(m as usize - 1).min(11)][..3]),
                    _ => out.push_str(MON[(m as usize - 1).min(11)]),
                }
            }
            'd' => {
                const DAY: [&str; 7] = [
                    "Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday",
                ];
                let wd = weekday_from_ymd(y, m, d);
                match run {
                    1 => out.push_str(&d.to_string()),
                    2 => out.push_str(&format!("{d:02}")),
                    3 => out.push_str(&DAY[wd][..3]),
                    _ => out.push_str(DAY[wd]),
                }
            }
            _ => out.push(c),
        }
        i = j;
    }
    Some(out)
}

/// Excel 传统查找函数（VLOOKUP/HLOOKUP/MATCH）的精确匹配语义：
/// - 空白查询键按 `0` 匹配；
/// - 查找表中的空白单元格永不匹配（即使是 `0`、`""`、`FALSE` 或空白查询键）；
/// - 不同类型间不匹配；文本支持通配符且大小写不敏感。
#[inline]
pub(super) fn legacy_exact_eq(cell: &FValue, needle: &FValue) -> bool {
    if matches!(cell, FValue::Empty | FValue::Error(_) | FValue::Array(_) | FValue::Lambda(_)) {
        return false;
    }
    let key = if matches!(needle, FValue::Empty) {
        &FValue::Number(0.0)
    } else {
        needle
    };
    match (cell, key) {
        (FValue::Text(a), FValue::Text(b)) if is_wildcard(b) => wildcard_match_ci(b, a),
        (FValue::Text(a), FValue::Text(b)) => super::lookup_cache::lowercase_arc(a) == super::lookup_cache::lowercase_arc(b),
        (FValue::Number(_), FValue::Number(_)) => {
            matches!(cell.compare(key), Ok(std::cmp::Ordering::Equal))
        }
        (FValue::Bool(a), FValue::Bool(b)) => a == b,
        _ => false,
    }
}

/// Wildcard check for `VLOOKUP`/`HLOOKUP`/`MATCH`: in Excel 16 any `*`, `?`, or `~`
/// activates wildcard/escape matching (`~` escapes any following char; trailing `~` is dropped).
pub(crate) fn is_wildcard(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'*' | b'?' | b'~'))
}

/// If `pat` contains `~` escapes but NO unescaped `*` or `?`, returns the exact literal
/// string that `wildcard_match_ci(pat, text)` matches (case-insensitively), enabling O(1)
/// hash lookup in `LookupMap` instead of an O(N) wildcard scan.
pub(crate) fn unescape_wildcard_if_literal(pat: &str) -> Option<String> {
    let mut out = String::with_capacity(pat.len());
    let mut chars = pat.chars();
    while let Some(c) = chars.next() {
        match c {
            '*' | '?' => return None,
            '~' => {
                if let Some(lit) = chars.next() {
                    out.push(lit);
                }
            }
            other => out.push(other),
        }
    }
    Some(out)
}

/// Wildcard check for `COUNTIF`/`SUMIF`/`*IFS`: in Excel 16 wildcard mode activates ONLY
/// when `*` or `?` is present (`"A~B"` is literal, `"A~B*"` escapes `B` and matches `"AB*"`).
#[inline]
pub(crate) fn crit_is_wildcard(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'*' | b'?'))
}

/// 按顶层 `;` 切分 TEXT 格式（引号内的分号不算分隔符）。Excel 最多 4 段：
/// 正数;负数;零;文本。
fn split_format_sections(fmt: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    for c in fmt.chars() {
        match c {
            '"' => {
                in_quote = !in_quote;
                cur.push(c);
            }
            ';' if !in_quote => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

/// 去掉 `[Red]`/`[$-409]` 这类颜色与区域标记；`[h]`/`[m]`/`[s]` 是经过时长，本引擎不支持，一并去掉。
fn strip_format_brackets(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for c in s.chars() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

fn ipmt_calc(rate: f64, per: f64, p: f64, pv_: f64, t: f64) -> f64 {
    if rate == 0.0 {
        return 0.0;
    }
    if t != 0.0 {
        if per <= 1.0 {
            0.0
        } else {
            fv(rate, per - 1.0, p, pv_, 1.0) * rate / (1.0 + rate)
        }
    } else {
        fv(rate, per - 1.0, p, pv_, 0.0) * rate
    }
}

/// CONCAT/CONCATENATE/TEXTJOIN results must fit a cell's 32,767 UTF-16 code units;
/// Microsoft documents `#VALUE!` past that, the same error as `&`, REPT and SUBSTITUTE.
fn append_join_text(out: &mut crate::cell_text::CellTextBuffer, text: &crate::model::CellText) -> Result<(), ErrKind> {
    if out.try_push(text) { Ok(()) } else { Err(ErrKind::Value) }
}

/// UTF-16 code-unit `SUBSTITUTE` preserving unpaired surrogates.
fn substitute_utf16(
    s_ct: &crate::model::CellText,
    old_ct: &crate::model::CellText,
    new_ct: &crate::model::CellText,
    nth_opt: Option<&FValue>,
) -> Result<FValue, ErrKind> {
    let su = s_ct.utf16();
    let ou = old_ct.utf16();
    let nu = new_ct.utf16();
    match nth_opt {
        None => {
            if ou.is_empty() {
                return Ok(FValue::Text(s_ct.clone()));
            }
            let mut hits = 0usize;
            let mut pos = 0usize;
            while pos + ou.len() <= su.len() {
                if let Some(rel) = su[pos..].windows(ou.len()).position(|w| w == ou.as_ref()) {
                    hits += 1;
                    pos += rel + ou.len();
                } else {
                    break;
                }
            }
            if hits == 0 {
                return Ok(FValue::Text(s_ct.clone()));
            }
            let final_len = hits
                .checked_mul(nu.len())
                .and_then(|added| (su.len() - hits * ou.len()).checked_add(added))
                .ok_or(ErrKind::Value)?;
            if final_len > crate::cell_text::CELL_TEXT_MAX_UTF16 {
                return Err(ErrKind::Value);
            }
            let mut out = Vec::with_capacity(final_len);
            let mut cur = 0usize;
            while cur + ou.len() <= su.len() {
                if let Some(rel) = su[cur..].windows(ou.len()).position(|w| w == ou.as_ref()) {
                    out.extend_from_slice(&su[cur..cur + rel]);
                    out.extend_from_slice(nu.as_ref());
                    cur += rel + ou.len();
                } else {
                    break;
                }
            }
            out.extend_from_slice(&su[cur..]);
            Ok(FValue::Text(crate::model::CellText::from_utf16(out)))
        }
        Some(nth_v) => {
            let nth_f = nth_v.to_number()?;
            if !nth_f.is_finite() || nth_f < 1.0 {
                return Err(ErrKind::Value);
            }
            if ou.is_empty() {
                return Ok(FValue::Text(s_ct.clone()));
            }
            let nth = nth_f.trunc();
            if nth > su.len() as f64 + 1.0 {
                return Ok(FValue::Text(s_ct.clone()));
            }
            let mut start = 0usize;
            for occurrence in 1..=nth as usize {
                if start + ou.len() > su.len() {
                    break;
                }
                let Some(rel) = su[start..].windows(ou.len()).position(|w| w == ou.as_ref()) else {
                    break;
                };
                let pos = start + rel;
                if occurrence == nth as usize {
                    let final_len = (su.len() - ou.len())
                        .checked_add(nu.len())
                        .ok_or(ErrKind::Value)?;
                    if final_len > crate::cell_text::CELL_TEXT_MAX_UTF16 {
                        return Err(ErrKind::Value);
                    }
                    let mut out = Vec::with_capacity(final_len);
                    out.extend_from_slice(&su[..pos]);
                    out.extend_from_slice(nu.as_ref());
                    out.extend_from_slice(&su[pos + ou.len()..]);
                    return Ok(FValue::Text(crate::model::CellText::from_utf16(out)));
                }
                start = pos + 1;
            }
            Ok(FValue::Text(s_ct.clone()))
        }
    }
}

/// Whether `SUBSTITUTE(s, old, new)` (every non-overlapping match, like `str::replace`)
/// fits the cell text limit, decided before the result is allocated.
fn substitute_all_fits(s: &str, old: &str, new: &str) -> bool {
    use crate::cell_text::{CELL_TEXT_MAX_UTF16, within_cell_text_limit};
    if new.len() <= old.len() && s.len() <= CELL_TEXT_MAX_UTF16 {
        return true;
    }
    let hits = s.matches(old).count();
    let Some(bytes) = hits
        .checked_mul(new.len())
        .and_then(|added| (s.len() - hits * old.len()).checked_add(added))
    else {
        return false;
    };
    within_cell_text_limit(bytes, || {
        let units = s.encode_utf16().count() - hits * old.encode_utf16().count();
        hits.checked_mul(new.encode_utf16().count())
            .and_then(|added| units.checked_add(added))
            .unwrap_or(usize::MAX)
    })
}

fn format_value_in(sys: DateSystem, v: &FValue, fmt: &str) -> Result<String, ErrKind> {
    let mv = match v {
        FValue::Number(n) => crate::model::Value::Number(*n),
        FValue::Empty => crate::model::Value::Number(0.0),
        FValue::Bool(b) => crate::model::Value::Bool(*b),
        FValue::Error(e) => return Err(*e),
        FValue::Text(t) => {
            if super::value::parse_excel_formatted_number(t).is_none()
                && let Some(serial) = super::extra::parse_excel_datetime_str(t, sys.is_1904())
            {
                crate::model::Value::Number(serial)
            } else {
                crate::model::Value::Text(t.clone())
            }
        }
        other => crate::model::Value::Text(other.display().into()),
    };
    crate::style::format_for_text_fn(&mv, fmt, sys.is_1904()).map_err(|()| ErrKind::Value)
}

/// 已实现的函数名列表（用于覆盖率统计与文档）
pub fn implemented() -> Vec<&'static str> {
    IMPLEMENTED.to_vec()
}

pub(super) fn listed_builtin(name: &str) -> bool {
    static NAMES: std::sync::LazyLock<std::collections::HashSet<&'static str>> =
        std::sync::LazyLock::new(|| IMPLEMENTED.iter().copied().collect());
    NAMES.contains(name)
}

const IMPLEMENTED: &[&str] = &[
    "ABS","ACOS","ACOSH","ACOT","AND","ARABIC","ARRAYTOTEXT","ASIN","ASINH","ATAN","ATAN2","ATANH","AVEDEV","AVERAGE","AVERAGEA","AVERAGEIF","BASE","BETA.DIST","BETA.INV","BETADIST","BETAINV","BIN2DEC","BIN2HEX","BIN2OCT","BINOM.DIST","BINOM.INV","BINOMDIST","BITAND","BITLSHIFT","BITOR","BITRSHIFT","BITXOR","CEILING","CEILING.MATH","CEILING.PRECISE","CHAR","CHIDIST","CHIINV","CHISQ.DIST","CHISQ.DIST.RT","CHISQ.INV","CHISQ.INV.RT","CHOOSE","CHOOSECOLS","CHOOSEROWS","CODE","COLUMN","COLUMNS","COMBIN","COMBINA","COMPLEX","CONCAT","CONCATENATE","CONFIDENCE","CONFIDENCE.NORM","CONFIDENCE.T","CORREL","COS","COSH","COT","COTH","COUNT","COUNTA","COUNTBLANK","COUNTIF","COUNTIFS","CRITBINOM","CSC","CSCH","CUMIPMT","CUMPRINC","DATE","DATEDIF","DAVERAGE","DAY","DAYS","DB","DCOUNT","DCOUNTA","DDB","DEC2BIN","DEC2HEX","DEC2OCT","DECIMAL","DEGREES","DELTA","DEVSQ","DGET","DMAX","DMIN","DOLLARDE","DOLLARFR","DPRODUCT","DROP","DSTDEV","DSTDEVP","DSUM","DVAR","DVARP","EDATE","EFFECT","EOMONTH","ERF","ERF.PRECISE","ERFC","ERFC.PRECISE","ERROR.TYPE","EVEN","EXACT","EXP","EXPAND","EXPON.DIST","EXPONDIST","F.DIST","F.DIST.RT","F.INV","F.INV.RT","FACT","FACTDOUBLE","FALSE","FDIST","FILTER","FIND","FINV","FISHER","FISHERINV","FLOOR","FLOOR.MATH","FLOOR.PRECISE","FV","FVSCHEDULE","GAMMA.DIST","GAMMA.INV","GAMMADIST","GAMMAINV","GAMMALN","GAMMALN.PRECISE","GCD","GEOMEAN","GESTEP","HARMEAN","HEX2BIN","HEX2DEC","HEX2OCT","HLOOKUP","HOUR","HSTACK","HYPGEOM.DIST","HYPGEOMDIST","IF","IFERROR","IFNA","IFS","IMABS","IMAGINARY","IMARGUMENT","IMCONJUGATE","IMCOS","IMDIV","IMEXP","IMLN","IMLOG10","IMLOG2","IMPOWER","IMPRODUCT","IMREAL","IMSIN","IMSQRT","IMSUB","IMSUM","IMTAN","INDEX","INT","INTERCEPT","IPMT","IRR","ISBLANK","ISERR","ISERROR","ISEVEN","ISLOGICAL","ISNA","ISNONTEXT","ISNUMBER","ISO.CEILING","ISODD","ISREF","ISTEXT","KURT","LARGE","LCM","LEFT","LEN","LET","LN","LOG","LOG10","LOGINV","LOGNORM.DIST","LOGNORM.INV","LOGNORMDIST","LOOKUP","LOWER","MATCH","MAX","MAXA","MAXIFS","MEDIAN","MID","MIN","MINA","MINIFS","MINUTE","MIRR","MMULT","MOD","MODE","MONTH","MROUND","MULTINOMIAL","N","NA","NEGBINOM.DIST","NEGBINOMDIST","NETWORKDAYS","NOMINAL","NORM.DIST","NORM.INV","NORM.S.DIST","NORM.S.INV","NORMDIST","NORMINV","NORMSDIST","NORMSINV","NOT","NOW","NPER","NPV","OCT2BIN","OCT2DEC","OCT2HEX","ODD","OR","PDURATION","PERCENTILE","PERCENTILE.INC","PERMUT","PI","PMT","POISSON","POISSON.DIST","POWER","PPMT","PRODUCT","PROPER","PV","QUARTILE","QUARTILE.INC","QUOTIENT","RADIANS","RAND","RANDARRAY","RANDBETWEEN","RANK","RANK.EQ","RATE","REPLACE","REPT","RIGHT","ROMAN","ROUND","ROUNDDOWN","ROUNDUP","ROW","ROWS","RRI","SEARCH","SEC","SECH","SECOND","SEQUENCE","SERIESSUM","SIGN","SIN","SINH","SKEW","SKEW.P","SLN","SLOPE","SMALL","SORT","SORTBY","SQRT","SQRTPI","STANDARDIZE","STDEV","STDEV.P","STDEV.S","STDEVP","SUBSTITUTE","SUBTOTAL","SUM","SUMIF","SUMIFS","SUMPRODUCT","SUMSQ","SUMX2MY2","SUMX2PY2","SUMXMY2","SWITCH","SYD","T","T.DIST","T.DIST.2T","T.DIST.RT","T.INV","T.INV.2T","TAKE","TAN","TANH","TEXT","TEXTAFTER","TEXTBEFORE","TEXTJOIN","TIME","TINV","TOCOL","TODAY","TOROW","TRANSPOSE","TRIM","TRIMMEAN","TRUE","TRUNC","TYPE","UNICHAR","UNICODE","UNIQUE","UPPER","VALUE","VALUETOTEXT","VAR","VAR.P","VAR.S","VARP","VLOOKUP","VSTACK","WEEKDAY","WEEKNUM","WEIBULL","WEIBULL.DIST","WORKDAY","XIRR","XLOOKUP","XMATCH","XNPV","XOR","YEAR","YEARFRAC","Z.TEST","ZTEST","T.TEST","F.TEST","CHISQ.TEST","RSQ","FORECAST","FORECAST.LINEAR","STEYX","TREND","GROWTH","LINEST","PERCENTRANK","PERCENTRANK.INC","PERCENTILE.EXC","QUARTILE.EXC","RANK.AVG","CONVERT","VDB","DURATION","MDURATION","TBILLPRICE","TBILLYIELD","TBILLEQ","AMORLINC","AMORDEGRC","AVERAGEIFS","MODE.SNGL","MODE.MULT","AGGREGATE","FREQUENCY","PROB","STDEVA","VARA","COVARIANCE.P","COVARIANCE.S","PEARSON","HYPERLINK","ENCODEURL","TEXTSPLIT","WRAPROWS","WRAPCOLS","ISFORMULA","FORMULATEXT","SHEET","SHEETS","ADDRESS","INDIRECT","OFFSET","LAMBDA","MAP","REDUCE","SCAN","BYROW","BYCOL","MAKEARRAY","ISOMITTED",
    "GETPIVOTDATA","GROUPBY","PIVOTBY","ACOTH","GAMMA","GAUSS","PHI","PERMUTATIONA","BINOM.DIST.RANGE","COVAR","PERCENTOF","PERCENTRANK.EXC","LOGEST","MDETERM","MINVERSE","CLEAN","ASC","DOLLAR","FIXED","NUMBERVALUE","DAYS360","DATEVALUE","TIMEVALUE","ISOWEEKNUM","CELL","AREAS","INFO","COUPPCD","COUPNCD","COUPNUM","COUPDAYS","COUPDAYBS","COUPDAYSNC","PRICE","YIELD","DISC","INTRATE","RECEIVED","PRICEDISC","YIELDDISC","PRICEMAT","YIELDMAT","REGEXTEST","REGEXEXTRACT","REGEXREPLACE","NETWORKDAYS.INTL","WORKDAY.INTL","ODDFPRICE","ODDFYIELD","ODDLPRICE","ODDLYIELD","BESSELI","BESSELJ","BESSELK","BESSELY","FORECAST.ETS","FORECAST.ETS.CONFINT","FORECAST.ETS.SEASONALITY","FORECAST.ETS.STAT","LENB","LEFTB","RIGHTB","MIDB","FINDB","SEARCHB","NUMBERSTRING","DATESTRING","IMAGE","DISPIMG","ACCRINT","ACCRINTM",
    "TTEST","FTEST","CHITEST","TDIST","STDEVPA","VARPA","MUNIT","REPLACEB","DBCS","WIDECHAR","JIS","BAHTTEXT","RMB",
];

#[cfg(test)]
mod clock_and_serial60_tests {
    use super::*;
    use crate::formula::eval_formula;
    use crate::model::{DateSystem, Workbook};

    fn number(v: crate::formula::FValue) -> f64 {
        match v {
            crate::formula::FValue::Number(n) => n,
            other => panic!("expected number, got {other:?}"),
        }
    }

    fn text(v: crate::formula::FValue) -> String {
        match v {
            crate::formula::FValue::Text(s) => s.to_string(),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn serial_59_60_61_and_fictional_feb29_are_distinct() {
        assert_eq!(serial_to_date_in(DateSystem::D1900, 59.0), Some((1900, 2, 28)));
        assert_eq!(serial_to_date_in(DateSystem::D1900, 60.0), Some((1900, 2, 29)));
        assert_eq!(serial_to_date_in(DateSystem::D1900, 61.0), Some((1900, 3, 1)));
        assert_eq!(date_to_serial_in(DateSystem::D1900, 1900, 2, 29), Some(60.0));
        assert_eq!(date_to_serial_in(DateSystem::D1900, 1900, 3, 1), Some(61.0));
        // 1904 体系没有这个虚构日，不能凭空接受 1900-02-29。
        assert_eq!(date_to_serial_in(DateSystem::D1904, 1900, 2, 29), None);
    }

    #[test]
    fn day_month_year_and_text_agree_on_serial_60() {
        let wb = Workbook::new_blank();
        assert_eq!(number(eval_formula(&wb, 0, "=DAY(60)")), 29.0);
        assert_eq!(number(eval_formula(&wb, 0, "=MONTH(60)")), 2.0);
        assert_eq!(number(eval_formula(&wb, 0, "=YEAR(60)")), 1900.0);
        assert_eq!(text(eval_formula(&wb, 0, "=TEXT(60,\"yyyy-mm-dd\")")), "1900-02-29");
        assert_eq!(text(eval_formula(&wb, 0, "=TEXT(59,\"yyyy-mm-dd\")")), "1900-02-28");
        assert_eq!(text(eval_formula(&wb, 0, "=TEXT(61,\"yyyy-mm-dd\")")), "1900-03-01");
        assert_eq!(number(eval_formula(&wb, 0, "=DATE(1900,2,29)")), 60.0);
        assert_eq!(
            crate::style::format_value_in(
                DateSystem::D1900,
                &crate::model::Value::Number(60.0),
                "yyyy-mm-dd"
            ),
            "1900-02-29"
        );
    }

    #[test]
    fn injected_clock_uses_local_midnight_not_utc_and_is_stable() {
        let wb = Workbook::new_blank();
        // 2024-03-01 00:30 Asia/Shanghai == 2024-02-29 16:30 UTC
        let utc = days_from_civil(2024, 2, 29) * 86_400 + 16 * 3600 + 30 * 60;
        let mar1 = date_to_serial_in(DateSystem::D1900, 2024, 3, 1).unwrap();
        with_clock_at(utc, 8 * 3600, || {
            assert_eq!(number(eval_formula(&wb, 0, "=TODAY()")), mar1);
            let now = number(eval_formula(&wb, 0, "=NOW()"));
            assert_eq!(now.floor(), mar1);
            assert!((now - mar1 - (30.0 / (24.0 * 60.0))).abs() < 1e-9);
            // 同一次求值里的两个 NOW 必须来自同一快照。
            assert_eq!(number(eval_formula(&wb, 0, "=NOW()-NOW()")), 0.0);
        });
    }

    fn recalc_now_book(sys: DateSystem, one_sheet: bool) -> Workbook {
        // 2024-03-01 00:30 Asia/Shanghai == 2024-02-29 16:30 UTC
        let utc = days_from_civil(2024, 2, 29) * 86_400 + 16 * 3600 + 30 * 60;
        let mut wb = Workbook::new_blank();
        wb.date_system = sys;
        wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::Empty, formula: Some("=TODAY()".into()) });
        wb.sheets[0].set(0, 1, crate::model::Cell { value: crate::model::Value::Empty, formula: Some("=NOW()".into()) });
        wb.sheets[0].set(0, 2, crate::model::Cell { value: crate::model::Value::Empty, formula: Some("=NOW()-NOW()".into()) });
        with_clock_at(utc, 8 * 3600, || {
            if one_sheet {
                crate::formula::recalc_sheet(&mut wb, 0);
            } else {
                crate::formula::recalc_all_force(&mut wb);
            }
        });
        wb
    }

    #[test]
    fn recalc_binds_now_snapshot_to_workbook_date_system() {
        let mar1_1900 = date_to_serial_in(DateSystem::D1900, 2024, 3, 1).unwrap();
        assert_eq!(mar1_1900, 45_352.0);
        assert_eq!(mar1_1900 - DateSystem::OFFSET, 43_890.0);
        for (sys, want_day) in [
            (DateSystem::D1900, 45_352.0),
            (DateSystem::D1904, 43_890.0),
        ] {
            for one_sheet in [false, true] {
                let wb = recalc_now_book(sys, one_sheet);
                assert_eq!(
                    wb.sheets[0].value(0, 0),
                    crate::model::Value::Number(want_day),
                    "sys={sys:?} one_sheet={one_sheet}"
                );
                let want_now = want_day + 30.0 / (24.0 * 60.0);
                let now = match wb.sheets[0].value(0, 1) {
                    crate::model::Value::Number(n) => n,
                    other => panic!("expected NOW number, got {other:?}"),
                };
                assert!((now - want_now).abs() < 1e-9, "sys={sys:?} NOW={now}");
                assert_eq!(
                    wb.sheets[0].value(0, 2),
                    crate::model::Value::Number(0.0),
                    "sys={sys:?} 同轮 NOW 快照不一致"
                );
            }
        }
    }

    #[test]
    fn timezone_and_midnight_changes_do_not_leak_previous_snapshot() {
        let wb = Workbook::new_blank();
        let feb29 = date_to_serial_in(DateSystem::D1900, 2024, 2, 29).unwrap();
        let mar1 = date_to_serial_in(DateSystem::D1900, 2024, 3, 1).unwrap();
        // 本地 2024-02-29 23:59（UTC 15:59 +08:00）
        let utc_before = days_from_civil(2024, 2, 29) * 86_400 + 15 * 3600 + 59 * 60;
        with_clock_at(utc_before, 8 * 3600, || {
            assert_eq!(number(eval_formula(&wb, 0, "=TODAY()")), feb29);
        });
        // 本地 2024-03-01 00:00（UTC 16:00 +08:00）
        let utc_after = days_from_civil(2024, 2, 29) * 86_400 + 16 * 3600;
        with_clock_at(utc_after, 8 * 3600, || {
            assert_eq!(number(eval_formula(&wb, 0, "=TODAY()")), mar1);
        });
        // UTC 仍为 02-29 16:00 时，改注入 -5 小时时区应回到 02-29 11:00。
        with_clock_at(utc_after, -5 * 3600, || {
            assert_eq!(number(eval_formula(&wb, 0, "=TODAY()")), feb29);
        });
    }
}

#[cfg(test)]
mod round_precision {
    use super::round_sig15;

    /// 57*275.75*0.62 在二进制里是 9745.004999999998，
    /// Excel 按 15 位有效数字看到 9745.005，ROUND(...,2) 得 9745.01。
    #[test]
    fn matches_excel_fifteen_digit_arithmetic() {
        let v = 57.0 * 275.75 * 0.62;
        // 乘积正好是 9745.005，但乘 100 之后二进制落在 974500.4999999999
        assert!(v * 100.0 < 974500.5);
        assert_eq!(round_sig15(v * 100.0).round() / 100.0, 9745.01);
    }

    #[test]
    fn plain_rounding_is_unchanged() {
        assert_eq!(round_sig15(2.5).round(), 3.0);
        assert_eq!(round_sig15(-2.5).round(), -3.0);
        assert_eq!(round_sig15(0.0), 0.0);
        assert_eq!(round_sig15(1234.5678 * 100.0).round() / 100.0, 1234.57);
    }

    #[test]
    fn text_criteria_on_numbers_short_circuits_accurately() {
        use super::{Crit, FValue};
        let n = FValue::Number(42.0);
        for (crit, want) in [
            ("apple", false),
            ("=apple", false),
            ("<>apple", true),
            (">apple", false),
            ("<apple", false),
            (">=apple", false),
            ("<=apple", false),
            ("", false),
            ("<>", true),
            (">", false),
            ("4*", false),
            ("<>4*", true),
            ("*", false),
            ("?", false),
            ("42", true),
            ("=42", true),
            ("<>42", false),
            (">41", true),
            ("<=42", true),
        ] {
            let c = Crit::parse(crit);
            assert_eq!(c.matches(&n), want, "Crit::matches({crit:?}) on 42.0");
        }
    }
}

#[cfg(test)]
mod m5p3b_tests {
    use super::super::{Calc, FValue, RangeKey, compile_at};
    use super::{BuiltGroups, FxHashMap, GroupStats, GroupedCriteria};
    use crate::{Cell, Value, Workbook};
    use std::sync::Arc;

    // #92: COUNTIFS per-Calc local GroupedCriteria must evict cold groups to stay within TOTAL_GROUP_BUDGET.
    #[test]
    fn m5p3b_92_countifs_local_group_cache_respects_budget() {
        let mut wb = Workbook::new_blank();
        for r in 0..8225u32 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::text(format!("k{}", r + 1)),
                    formula: None,
                },
            );
        }

        // 1. Sliding 32 windows of 8193 distinct text keys, queried 3 times each in a single Calc.
        let mut calc = Calc::new(&wb);
        for w in 0..32u32 {
            let r1 = w + 1;
            let r2 = w + 8193;
            for q in 0..3u32 {
                let expr = format!(r#"COUNTIFS(A{r1}:A{r2},"k{}")"#, w + 1 + q);
                let node = compile_at(&expr, 0, 0).unwrap();
                assert_eq!(
                    calc.eval_node(&node, 0),
                    FValue::Number(1.0),
                    "sliding window={w} q={q}"
                );
            }
        }
        let local_keys: usize = calc.grouped_criteria[1]
            .entries
            .iter()
            .filter_map(|e| e.groups.as_ref())
            .map(|g| g.map.len())
            .sum();
        assert!(
            local_keys > 0,
            "sliding COUNTIFS test must exercise GroupedCriteria slot 1"
        );
        assert!(
            local_keys <= GroupedCriteria::TOTAL_GROUP_BUDGET,
            "COUNTIFS local GroupedCriteria held {local_keys} keys beyond budget {}",
            GroupedCriteria::TOTAL_GROUP_BUDGET
        );

        // 2. Fixed-first-row expanding control must keep results accurate and within budget.
        let mut expanding_calc = Calc::new(&wb);
        for w in 0..32u32 {
            let r2 = 8193 + w;
            for q in 0..3u32 {
                let expr = format!(r#"COUNTIFS($A$1:$A${r2},"k{}")"#, 1 + q);
                let node = compile_at(&expr, 0, 0).unwrap();
                assert_eq!(
                    expanding_calc.eval_node(&node, 0),
                    FValue::Number(1.0),
                    "expanding control w={w} q={q}"
                );
            }
        }
        let expanding_keys: usize = expanding_calc.grouped_criteria[1]
            .entries
            .iter()
            .filter_map(|e| e.groups.as_ref())
            .map(|g| g.map.len())
            .sum();
        assert!(
            expanding_keys <= GroupedCriteria::TOTAL_GROUP_BUDGET,
            "expanding control exceeded budget: {expanding_keys}"
        );

        // 3. Direct cache_shared_entry path must also honor TOTAL_GROUP_BUDGET.
        let mut direct = GroupedCriteria::default();
        let mut map = FxHashMap::default();
        for k in 0..8193u32 {
            map.insert(
                k.to_le_bytes().to_vec().into_boxed_slice(),
                GroupStats {
                    sum: 1.0,
                    min: 1.0,
                    max: 1.0,
                    count_num: 1,
                },
            );
        }
        let template = Arc::new(BuiltGroups { map });
        for w in 0..32i64 {
            let rk: RangeKey = (0, w, 0, w + 8192, 0);
            direct.cache_shared_entry(None, &[rk], &[false], Arc::clone(&template));
        }
        let direct_keys: usize = direct
            .entries
            .iter()
            .filter_map(|e| e.groups.as_ref())
            .map(|g| g.map.len())
            .sum();
        assert!(
            direct_keys <= GroupedCriteria::TOTAL_GROUP_BUDGET,
            "cache_shared_entry held {direct_keys} keys beyond budget {}",
            GroupedCriteria::TOTAL_GROUP_BUDGET
        );
    }
}
