//! 用户单元格输入解析与编辑栏格式化（对齐 Excel / WPS 规则）。
//!
//! 负责：
//! - 文本格式（`@`）列保持原样为文本，避免长账号/身份证号丢失精度；
//! - 前导单引号 `'` 强制按文本存储并记录 `quote_prefix`；
//! - 自动识别日期、时间、日期时间、百分比、千分位数值、货币金额，并给出建议数字格式；
//! - 超过 15 位的长号码保持文本，任何入口都不丢末尾数字；
//! - 粘贴、CSV、分列、网页表格、图片和 PDF 等外来文字共用 [`parse_external_text`]；
//! - 进入编辑态 / 编辑栏时，将日期、百分比、前导撇号格格式化为人类可读的可编辑文本。

use crate::formula::functions::{date_to_serial_in, serial_to_date_in};
use crate::model::{intern_short_str, with_formatted_number, DateSystem, Value};
use crate::style::{active_numeric_section_kind, is_calendar_format, strip_literals, ActiveSectionKind};

/// 单元格手动输入的解析结果。
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedInput {
    pub value: Value,
    /// 若用户输入触发了自动格式推断（日期/时间/百分比/千分位/货币），给出建议格式串。
    /// 调用方通常仅在单元格当前为常规（空或 `General`）时套用。
    pub auto_format: Option<String>,
    /// 用户是否通过前导单引号 `'` 强制文本输入（对应 OOXML `quotePrefix="1"`）。
    pub quote_prefix: bool,
}

impl ParsedInput {
    #[inline]
    fn plain(value: Value) -> Self {
        Self {
            value,
            auto_format: None,
            quote_prefix: false,
        }
    }
}

/// 整数部分超过 15 位的纯数字（银行卡号、18 位身份证号、发票号）。`f64` 只能准确保存 15 位
/// 有效数字，转成数字会丢掉末几位，所以一律按文本保存。
pub fn is_long_digit_code(t: &str) -> bool {
    if t.len() <= 15 {
        return false;
    }
    let body = t.strip_prefix(['-', '+']).unwrap_or(t);
    let (int, frac) = body.split_once('.').unwrap_or((body, ""));
    int.len() > 15
        && int.bytes().all(|b| b.is_ascii_digit())
        && frac.bytes().all(|b| b.is_ascii_digit())
}

/// 带前导零的编号（`00123`、`010`、`0123E4`）。`0`、`0.5` 是普通数字。
pub fn is_leading_zero_code(t: &str) -> bool {
    let body = t.strip_prefix(['-', '+']).unwrap_or(t).as_bytes();
    body.len() >= 2
        && body[0] == b'0'
        && body[1].is_ascii_digit()
        && body
            .iter()
            .all(|b| b.is_ascii_digit() || matches!(b, b'e' | b'E' | b'+' | b'-' | b'.'))
}

/// 解析不是用户在格子里亲手输入的文字：粘贴的纯文本和网页表格、CSV、分列、图片和 PDF 表格。
///
/// 所有这类入口都走这里，同一段文字从哪里进来结果都一样。与手动输入相比更保守：
/// - 前导零编号保持文本；
/// - 没有年份的 `3-4`、`1/2` 和带分数保持文本，不猜成今年的日期；
/// - 首尾空格不影响识别数字，识别不出时原样保留。
///
/// `existing_format` 只用来判断目标是否为文本格式（`@`）。
pub fn parse_external_text(raw: &str, existing_format: &str, sys: DateSystem) -> ParsedInput {
    if raw.is_empty() {
        return ParsedInput::plain(Value::Empty);
    }
    let t = raw.trim();
    if existing_format.trim() != "@" {
        // 导出文件常用 `'00123` 防止编号被改写；其他撇号是正文的一部分。
        if let Some(rest) = t.strip_prefix('\'')
            && (is_long_digit_code(rest)
                || is_leading_zero_code(rest)
                || parse_strict_plain_f64(rest).is_some())
        {
            return ParsedInput {
                value: Value::text(intern_short_str(rest)),
                auto_format: None,
                quote_prefix: true,
            };
        }
        if let Some(parsed) = parse_external_value(t, sys) {
            return parsed;
        }
    }
    ParsedInput::plain(Value::text(intern_short_str(raw)))
}

/// [`parse_external_text`] 的识别部分。`t` 已去掉首尾空格；返回 `None` 表示保持文本，
/// 由调用方决定怎样保存原文（CSV 按批去重字符串）。
pub(crate) fn parse_external_value(t: &str, sys: DateSystem) -> Option<ParsedInput> {
    let first = *t.as_bytes().first()?;
    // 数字、日期和金额不以普通字母开头，只有 `US$100`、`USD 100` 这类货币写法例外。
    // 大文件里绝大多数文字在这里就能排除。
    if first.is_ascii_lowercase() && !t.starts_with('z') {
        return parse_bool(t).map(ParsedInput::plain);
    }
    if !t.bytes().any(|b| b.is_ascii_digit()) {
        return parse_bool(t).map(ParsedInput::plain);
    }
    if is_long_digit_code(t) || is_leading_zero_code(t) {
        return None;
    }
    if let Some(n) = parse_strict_plain_f64(t) {
        return Some(ParsedInput::plain(Value::Number(n)));
    }
    // 金额、百分比和日期都很短，长句子不必逐项尝试。
    if t.len() > 64 {
        return None;
    }
    parse_formatted_amount(t).or_else(|| parse_date_or_time(t, sys, None))
}

/// 识别出的数字格式只写进「常规」格，不覆盖用户已设的格式。
pub fn accepts_auto_format(current: &str) -> bool {
    let current = current.trim();
    current.is_empty() || crate::style::is_general_format_code(current)
}

/// 外来文字识别出的数字格式是否写进格式为 `current` 的单元格。常规格都写；已设成其他数字格式的
/// 单元格只接受日期，否则日期会显示成五位数字。`@` 格保留原文，由调用方先行处理。
pub fn applies_external_format(current: &str, suggested: &str) -> bool {
    accepts_auto_format(current)
        || (crate::style::is_date_format(suggested) && !crate::style::is_date_format(current))
}

/// 建议格式写不进去时该存的值：金额和百分比不带格式也读得懂，日期会变成五位数字，只能保留原文。
pub fn value_without_format(value: Value, format: &str, source: &str) -> Value {
    if crate::style::is_date_format(format) {
        Value::text(intern_short_str(source))
    } else {
        value
    }
}

/// 按单元格当前格式与工作簿日期体系解析用户输入（使用本地当前年份补全月/日简写）。
pub fn parse_cell_input(raw: &str, existing_format: &str, sys: DateSystem) -> ParsedInput {
    parse_cell_input_with_year(raw, existing_format, sys, current_local_year())
}

/// 同 `parse_cell_input`，显式指定月/日简写（如 `11/25`、`11月25日`）所使用的基准年份。
pub fn parse_cell_input_with_year(
    raw: &str,
    existing_format: &str,
    sys: DateSystem,
    default_year: i32,
) -> ParsedInput {
    let is_text_fmt = existing_format.trim() == "@";
    if is_text_fmt {
        if raw.is_empty() {
            return ParsedInput::plain(Value::Empty);
        }
        return ParsedInput::plain(Value::text(intern_short_str(raw)));
    }

    if let Some(rest) = raw.strip_prefix('\'') {
        return ParsedInput {
            value: Value::text(intern_short_str(rest)),
            auto_format: None,
            quote_prefix: true,
        };
    }

    if raw.is_empty() {
        return ParsedInput::plain(Value::Empty);
    }
    // Spaces typed around a constant are part of its text, including a run of spaces alone.
    if raw.starts_with(char::is_whitespace) || raw.ends_with(char::is_whitespace) {
        return ParsedInput::plain(Value::text(intern_short_str(raw)));
    }
    let t = raw;

    // 1) 布尔值
    if let Some(v) = parse_bool(t) {
        return ParsedInput::plain(v);
    }

    // 2) 超过 15 位的长号码保持文本，避免丢失末尾数字
    if is_long_digit_code(t) {
        return ParsedInput::plain(Value::text(intern_short_str(raw)));
    }

    // 3) 纯数字（排除 inf / nan 等 Rust f64 特殊字面量）
    if let Some(n) = parse_strict_plain_f64(t) {
        if active_numeric_section_kind(existing_format, n) == ActiveSectionKind::Percent {
            return ParsedInput::plain(Value::Number(n / 100.0));
        }
        return ParsedInput::plain(Value::Number(n));
    }

    // 4) 会计括号负数、百分比、货币金额、千分位数值
    if let Some((parsed, scale_in_percent_cell)) = parse_formatted_amount_tagged(t) {
        if scale_in_percent_cell
            && let Value::Number(n) = parsed.value
            && active_numeric_section_kind(existing_format, n) == ActiveSectionKind::Percent
        {
            return ParsedInput::plain(Value::Number(n / 100.0));
        }
        return parsed;
    }

    // 5) 带分数（如 1 1/2、0 3/4、-2 3/8；遵循 Excel 规则，避免裸 3/4 与 3月4日 冲突）
    if let Some(parsed) = parse_mixed_fraction(t) {
        return parsed;
    }

    // 6) 日期 / 日期时间 / 时间（含 11/25、11月25日、2026-11、9:5、25:00 累计时间）
    if let Some(parsed) = parse_date_or_time(t, sys, Some(default_year)) {
        return parsed;
    }

    ParsedInput::plain(Value::text(intern_short_str(raw)))
}

fn parse_bool(t: &str) -> Option<Value> {
    if t.eq_ignore_ascii_case("TRUE") {
        Some(Value::Bool(true))
    } else if t.eq_ignore_ascii_case("FALSE") {
        Some(Value::Bool(false))
    } else {
        None
    }
}

/// 带格式的数值，按顺序尝试：
/// - 会计括号负数（`(1,000.50)`、`(¥1,000)`、`¥(1,000)`、`(15%)`）；
/// - 百分比（`15%`、`-12.5%`、`1,234.5%`）；
/// - 货币金额（`¥1,000`、`$1,000.50`、`-$500`、`¥-100`）；
/// - 千分位数值（`1,234`、`-1,234,567.89`）。
fn parse_formatted_amount(t: &str) -> Option<ParsedInput> {
    parse_formatted_amount_tagged(t).map(|(p, _)| p)
}

/// 同 `parse_formatted_amount`，额外标明是否属于不含 `%`/货币符号的纯数值写法
/// （千分位或纯括号负数），供手动输入到百分比格式格时按 Excel 规则 `/ 100.0`。
fn parse_formatted_amount_tagged(t: &str) -> Option<(ParsedInput, bool)> {
    parse_paren_negative_tagged(t)
        .or_else(|| parse_percent(t).map(|p| (p, false)))
        .or_else(|| parse_currency(t).map(|p| (p, false)))
        .or_else(|| parse_grouped_number(t).map(|p| (p, true)))
}

fn current_local_year() -> i32 {
    // 复用标准时间（本地近似 UTC+8 或系统 UTC 纪元换算）获取当前公历年
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // civil_from_days (Howard Hinnant algorithm)
    let z = secs.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + if m <= 2 { 1 } else { 0 }) as i32
}

/// 解析会计括号负数：`(1,000.50)`、`(¥500)`、`¥(500)`、`($1,200.00)`、`(HK$500)`、`USD (500)`、`(15%)`。
/// 第二个返回值在输入不含 `%` 与货币符号（如 `(15)`、`(1,200.50)`）时为 `true`。
fn parse_paren_negative_tagged(t: &str) -> Option<(ParsedInput, bool)> {
    // 支持货币符在括号外：¥(1,000.50) / $(500) / HK$(1,000) / USD (500)
    let mut outer_sym: Option<String> = None;
    let body = if let Some(inner) = t.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        inner.trim()
    } else {
        let (sym, rest) = crate::currency::strip_currency_input_prefix(t)?;
        let rest = rest.trim();
        let inner = rest.strip_prefix('(')?.strip_suffix(')')?.trim();
        outer_sym = Some(sym);
        inner
    };
    if body.is_empty() || body.starts_with('-') || body.starts_with('+') {
        return None;
    }
    // 括号内百分比：(15%) / (1E-11%)
    if outer_sym.is_none() {
        if let Some(pct_body) = body.strip_suffix('%') {
            let pct_body = pct_body.trim();
            if let Some((val, _, decimals)) = parse_decimal_with_optional_commas(pct_body) {
                let dec = format_decimals_suffix(decimals, 4);
                let fmt = format!("0{dec}%;(0{dec}%)");
                return Some((
                    ParsedInput {
                        value: Value::Number(-val / 100.0),
                        auto_format: Some(fmt),
                        quote_prefix: false,
                    },
                    false,
                ));
            }
            if pct_body.contains(['e', 'E'])
                && !pct_body.starts_with(['+', '-'])
                && !is_leading_zero_code(pct_body)
                && let Some(val) = parse_strict_plain_f64(pct_body)
            {
                let out = -val / 100.0;
                if out.is_finite() {
                    return Some((
                        ParsedInput {
                            value: Value::Number(out),
                            auto_format: Some("0.00%;(0.00%)".to_string()),
                            quote_prefix: false,
                        },
                        false,
                    ));
                }
            }
            return None;
        }
    }
    // 括号内或括号外带货币符：(¥1,000.50) / ¥(1,000.50) / (HK$500) / (USD 500)
    let (sym, num_part) = if let Some(s) = outer_sym {
        (Some(s), body)
    } else if let Some((s, rest)) = crate::currency::strip_currency_input_prefix(body) {
        (Some(s), rest.trim())
    } else {
        (None, body)
    };
    if num_part.is_empty() || num_part.starts_with('-') || num_part.starts_with('+') {
        return None;
    }
    let (val, has_comma, decimals) = parse_decimal_with_optional_commas(num_part)?;
    let dec = format_decimals_suffix(decimals, 4);
    let has_currency = sym.is_some();
    let fmt = if let Some(s) = sym {
        format!("{s}#,##0{dec};({s}#,##0{dec})")
    } else if has_comma {
        format!("#,##0{dec};(#,##0{dec})")
    } else {
        format!("0{dec};(0{dec})")
    };
    Some((
        ParsedInput {
            value: Value::Number(-val),
            auto_format: Some(fmt),
            quote_prefix: false,
        },
        !has_currency,
    ))
}

/// 解析带分数：`1 1/2`、`0 3/4`、`-2 3/8`（Excel 标准输入格式）。
fn parse_mixed_fraction(t: &str) -> Option<ParsedInput> {
    let (neg, rest) = if let Some(r) = t.strip_prefix('-') {
        (true, r.trim_start())
    } else if let Some(r) = t.strip_prefix('+') {
        (false, r.trim_start())
    } else {
        (false, t)
    };
    let (whole_s, frac_s) = rest.split_once(' ')?;
    let frac_s = frac_s.trim();
    if whole_s.is_empty()
        || !whole_s.bytes().all(|b| b.is_ascii_digit())
        || whole_s.len() > 12
    {
        return None;
    }
    let (num_s, den_s) = frac_s.split_once('/')?;
    if num_s.is_empty()
        || den_s.is_empty()
        || num_s.len() > 6
        || den_s.len() > 6
        || !num_s.bytes().all(|b| b.is_ascii_digit())
        || !den_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let whole: u64 = whole_s.parse().ok()?;
    let num: u64 = num_s.parse().ok()?;
    let den: u64 = den_s.parse().ok()?;
    if den == 0 {
        return None;
    }
    let abs_val = whole as f64 + (num as f64 / den as f64);
    let val = if neg { -abs_val } else { abs_val };
    if !val.is_finite() {
        return None;
    }
    let fmt = if den >= 100 {
        "# ???/???"
    } else if den >= 10 {
        "# ??/??"
    } else {
        "# ?/?"
    };
    Some(ParsedInput {
        value: Value::Number(val),
        auto_format: Some(fmt.to_string()),
        quote_prefix: false,
    })
}

/// 规范化公式输入：
/// - `=` 开头的公式自动补全缺失的尾部右括号 `)`（跳过双引号字符串字面量）；
/// - `+` / `-` 开头且主体为单元格引用、函数调用或算术表达式（而非纯有符号数字/货币/百分比/千分位/分数）时，
///   按 Excel / Lotus 习惯转为标准 `=` 公式并补全缺失右括号。
pub fn normalize_formula_input(raw: &str) -> Option<String> {
    let t = raw.trim_end();
    if t.is_empty() {
        return None;
    }
    if t.starts_with('=') {
        return Some(auto_close_parens(t));
    }
    let first = t.as_bytes()[0];
    if first != b'+' && first != b'-' {
        return None;
    }
    // 先排除合法的纯数值/百分比/货币/千分位/带分数输入
    if parse_strict_plain_f64(t).is_some()
        || parse_percent(t).is_some()
        || parse_currency(t).is_some()
        || parse_grouped_number(t).is_some()
        || parse_mixed_fraction(t).is_some()
    {
        return None;
    }
    let body = t[1..].trim_start();
    if body.is_empty() || !looks_like_signed_formula_body(body) {
        return None;
    }
    let formula = if first == b'+' {
        format!("={body}")
    } else {
        format!("=-{body}")
    };
    Some(auto_close_parens(&formula))
}

fn looks_like_signed_formula_body(body: &str) -> bool {
    let bytes = body.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    // 1) 以 `(` 开头，如 `+(A1+B1)` 或 `-(1+2)*3`
    if bytes[0] == b'(' {
        return true;
    }
    // 2) 以函数调用开头，如 `+SUM(A1:A5)` / `-AVERAGE(B1:B3)`
    if bytes[0].is_ascii_alphabetic() || bytes[0] == b'_' {
        let mut i = 0usize;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
        {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'(' {
            return true;
        }
    }
    // 3) 以 A1 引用或 `Sheet!A1` / `'Sheet 1'!A1` 开头
    if starts_with_ref_or_sheet_ref(body) {
        return true;
    }
    // 4) 纯数字算术表达式（含运算符 `+`/`-`/`*`/`/`/`^`，且至少两个操作数，排除日期或电话串以外的普通文字）
    if bytes[0].is_ascii_digit() || bytes[0] == b'.' {
        let mut has_op = false;
        let mut ok = true;
        for &b in bytes {
            match b {
                b'0'..=b'9' | b'.' | b' ' | b'(' | b')' => {}
                b'+' | b'-' | b'*' | b'/' | b'^' => has_op = true,
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        // 避免把 `-2026-11-25` 或 `+86-138-0013` 错判成公式：仅当含 `*`/`/`/`^`/`+` 或仅单一 `-` 且不含 2+ 个连字符时才视作算术式
        let dash_count = bytes.iter().filter(|&&b| b == b'-').count();
        if ok && has_op && (dash_count <= 1 || bytes.iter().any(|&b| matches!(b, b'+' | b'*' | b'/' | b'^'))) {
            return true;
        }
    }
    false
}

fn starts_with_ref_or_sheet_ref(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut pos = 0usize;
    if bytes.first() == Some(&b'\'') {
        let mut k = 1usize;
        while k < bytes.len() {
            if bytes[k] == b'\'' {
                if k + 1 < bytes.len() && bytes[k + 1] == b'\'' {
                    k += 2;
                    continue;
                }
                break;
            }
            k += 1;
        }
        if k + 1 >= bytes.len() || bytes[k + 1] != b'!' {
            return false;
        }
        pos = k + 2;
    } else if let Some(bang) = s.find('!') {
        let prefix = &s[..bang];
        if !prefix.is_empty()
            && prefix
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.'))
        {
            pos = bang + 1;
        }
    }
    let tail = &bytes[pos..];
    let mut i = 0usize;
    if i < tail.len() && tail[i] == b'$' {
        i += 1;
    }
    let cs = i;
    while i < tail.len() && tail[i].is_ascii_alphabetic() {
        i += 1;
    }
    let col_len = i - cs;
    if !(1..=3).contains(&col_len) {
        return false;
    }
    if i < tail.len() && tail[i] == b'$' {
        i += 1;
    }
    let ds = i;
    while i < tail.len() && tail[i].is_ascii_digit() {
        i += 1;
    }
    if i == ds || tail[ds] == b'0' || i - ds > 7 {
        return false;
    }
    // 紧随其后不能是普通字母或下划线（防止 `A1B` 被误判）
    if i < tail.len() && (tail[i].is_ascii_alphanumeric() || tail[i] == b'_') {
        return false;
    }
    true
}

/// 跳过 `"..."` 字符串字面量（含 `""` 转义）计算未闭合左括号数量，并在尾部补齐 `)`。
fn auto_close_parens(formula: &str) -> String {
    let bytes = formula.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    let mut open = 0i32;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_str = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'(' => open += 1,
            b')' => open -= 1,
            _ => {}
        }
        i += 1;
    }
    if open > 0 && !in_str {
        let mut out = String::with_capacity(formula.len() + open as usize);
        out.push_str(formula);
        for _ in 0..open {
            out.push(')');
        }
        out
    } else {
        formula.to_string()
    }
}

/// 仅当字符串是严格的数字字面量（允许正负号、小数点、科学计数，但拒绝 inf/nan）时解析为有限 f64。
fn parse_strict_plain_f64(t: &str) -> Option<f64> {
    let bytes = t.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut has_digit = false;
    for &b in bytes {
        match b {
            b'0'..=b'9' => has_digit = true,
            b'+' | b'-' | b'.' | b'e' | b'E' => {}
            _ => return None,
        }
    }
    if !has_digit {
        return None;
    }
    let n = t.parse::<f64>().ok()?;
    n.is_finite().then_some(n)
}

/// 校验并解析带合法千分位逗号或普通形式的十进制数，返回 `(数值, 是否有逗号, 小数位数)`。
fn parse_decimal_with_optional_commas(s: &str) -> Option<(f64, bool, usize)> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (neg, body) = if let Some(rest) = s.strip_prefix('-') {
        (true, rest.trim_start())
    } else if let Some(rest) = s.strip_prefix('+') {
        (false, rest.trim_start())
    } else {
        (false, s)
    };
    if body.is_empty() {
        return None;
    }
    let (int_part, frac_part) = match body.split_once('.') {
        Some((i, f)) => {
            if f.contains('.') || f.contains(',') || f.is_empty() && i.is_empty() {
                return None;
            }
            if !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (i, Some(f))
        }
        None => (body, None),
    };

    let has_comma = int_part.contains(',');
    let clean_int: String;
    if has_comma {
        let mut groups = int_part.split(',');
        let first = groups.next()?;
        if first.is_empty()
            || first.len() > 3
            || first.starts_with('0')
            || !first.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        clean_int = {
            let mut buf = String::with_capacity(int_part.len());
            buf.push_str(first);
            let mut count = 0usize;
            for g in groups {
                if g.len() != 3 || !g.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                buf.push_str(g);
                count += 1;
            }
            if count == 0 {
                return None;
            }
            buf
        };
    } else {
        if !int_part.is_empty() && !int_part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if int_part.is_empty() && frac_part.is_none() {
            return None;
        }
        clean_int = int_part.to_string();
    }

    if clean_int.len() > 15 {
        return None; // 括号、货币符里的长号码同样不能丢位
    }

    let decimals = frac_part.map(|f| f.len()).unwrap_or(0);
    let mut num_str = String::with_capacity(clean_int.len() + decimals + 2);
    if neg {
        num_str.push('-');
    }
    if clean_int.is_empty() {
        num_str.push('0');
    } else {
        num_str.push_str(&clean_int);
    }
    if let Some(f) = frac_part {
        if !f.is_empty() {
            num_str.push('.');
            num_str.push_str(f);
        }
    }
    let val = num_str.parse::<f64>().ok()?;
    val.is_finite().then_some((val, has_comma, decimals))
}

fn format_decimals_suffix(decimals: usize, max_d: usize) -> String {
    let d = decimals.min(max_d);
    if d == 0 {
        String::new()
    } else {
        let mut s = String::with_capacity(d + 1);
        s.push('.');
        for _ in 0..d {
            s.push('0');
        }
        s
    }
}

fn parse_percent(t: &str) -> Option<ParsedInput> {
    let body = t.strip_suffix('%')?.trim();
    if body.is_empty() {
        return None;
    }
    if let Some((val, _, decimals)) = parse_decimal_with_optional_commas(body) {
        let fmt = format!("0{}%", format_decimals_suffix(decimals, 4));
        return Some(ParsedInput {
            value: Value::Number(val / 100.0),
            auto_format: Some(fmt),
            quote_prefix: false,
        });
    }
    if body.contains(['e', 'E'])
        && !is_leading_zero_code(body)
        && let Some(val) = parse_strict_plain_f64(body)
    {
        let out = val / 100.0;
        if out.is_finite() {
            return Some(ParsedInput {
                value: Value::Number(out),
                auto_format: Some("0.00%".to_string()),
                quote_prefix: false,
            });
        }
    }
    None
}

fn parse_currency(t: &str) -> Option<ParsedInput> {
    let (has_leading_sign, leading_neg, rest) = if let Some(r) = t.strip_prefix('-') {
        (true, true, r.trim_start())
    } else if let Some(r) = t.strip_prefix('+') {
        (true, false, r.trim_start())
    } else {
        (false, false, t)
    };
    let (sym, after_sym) = crate::currency::strip_currency_input_prefix(rest)?;
    let num_part = after_sym.trim();
    if num_part.is_empty() {
        return None;
    }
    if has_leading_sign && (num_part.starts_with('-') || num_part.starts_with('+')) {
        return None;
    }
    let (mut val, _, decimals) = parse_decimal_with_optional_commas(num_part)?;
    if leading_neg {
        val = -val;
    }
    let fmt = format!("{sym}#,##0{}", format_decimals_suffix(decimals, 4));
    Some(ParsedInput {
        value: Value::Number(val),
        auto_format: Some(fmt),
        quote_prefix: false,
    })
}

fn parse_grouped_number(t: &str) -> Option<ParsedInput> {
    if !t.contains(',') {
        return None;
    }
    let (val, has_comma, decimals) = parse_decimal_with_optional_commas(t)?;
    if !has_comma {
        return None;
    }
    let fmt = format!("#,##0{}", format_decimals_suffix(decimals, 4));
    Some(ParsedInput {
        value: Value::Number(val),
        auto_format: Some(fmt),
        quote_prefix: false,
    })
}

fn is_valid_ymd(sys: DateSystem, y: i32, m: u32, d: u32) -> bool {
    let min_y = if sys.is_1904() { 1904 } else { 1900 };
    if !(min_y..=9999).contains(&y) || !(1..=12).contains(&m) || d == 0 {
        return false;
    }
    // Excel 1900 date system includes the historical 1900-02-29 serial (60.0).
    if !sys.is_1904() && y == 1900 && m == 2 && d == 29 {
        return true;
    }
    let max_d = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    d <= max_d
}

/// 解析时间段：`H:M` / `H:MM` / `H:MM:SS` / `H:M:S` / `H:MM:SS.fff`。
/// 当 `allow_elapsed = true` 时，允许小时 `>= 24`（如 `25:00`、`100:30:15`），
/// 返回 `(时间值, has_sec, is_elapsed, frac_digits)`。
fn parse_time_part(s: &str, allow_elapsed: bool) -> Option<(f64, bool, bool, u8)> {
    let s = s.trim();
    let mut parts = s.split(':');
    let h_str = parts.next()?;
    let m_str = parts.next()?;
    let s_opt = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let max_h_len = if allow_elapsed { 5 } else { 2 };
    if h_str.is_empty()
        || h_str.len() > max_h_len
        || m_str.is_empty()
        || m_str.len() > 2
        || !h_str.bytes().all(|b| b.is_ascii_digit())
        || !m_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let h: u32 = h_str.parse().ok()?;
    let m: u32 = m_str.parse().ok()?;
    if (!allow_elapsed && h >= 24) || m >= 60 {
        return None;
    }
    let (sec, frac_sec, has_sec, frac_digits) = match s_opt {
        Some(ss) => {
            let (sec_str, frac_part) = match ss.split_once('.') {
                Some((i, f)) => (i, Some(f)),
                None => (ss, None),
            };
            if sec_str.is_empty()
                || sec_str.len() > 2
                || !sec_str.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let v: u32 = sec_str.parse().ok()?;
            if v >= 60 {
                return None;
            }
            let (fsec, fdig) = match frac_part {
                Some(fp) => {
                    if fp.is_empty()
                        || fp.len() > 9
                        || !fp.bytes().all(|b| b.is_ascii_digit())
                    {
                        return None;
                    }
                    let fv: u64 = fp.parse().ok()?;
                    let denom = 10f64.powi(fp.len() as i32);
                    (fv as f64 / denom, fp.len().min(3) as u8)
                }
                None => (0.0, 0),
            };
            (v, fsec, true, fdig)
        }
        None => (0, 0.0, false, 0),
    };
    let total_secs = ((h as u64) * 3600 + (m as u64) * 60 + (sec as u64)) as f64 + frac_sec;
    let frac = total_secs / 86_400.0;
    Some((frac, has_sec, h >= 24, frac_digits))
}

fn parse_ymd_sep(sys: DateSystem, s: &str, sep: char) -> Option<(i32, u32, u32)> {
    let mut parts = s.split(sep);
    let ys = parts.next()?;
    let ms = parts.next()?;
    let ds = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if ys.len() != 4
        || ms.is_empty()
        || ms.len() > 2
        || ds.is_empty()
        || ds.len() > 2
        || !ys.bytes().all(|b| b.is_ascii_digit())
        || !ms.bytes().all(|b| b.is_ascii_digit())
        || !ds.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let y: i32 = ys.parse().ok()?;
    let m: u32 = ms.parse().ok()?;
    let d: u32 = ds.parse().ok()?;
    is_valid_ymd(sys, y, m, d).then_some((y, m, d))
}

/// 解析年月：`2026-11` / `2026/11` -> `(2026, 11, 1)`。
fn parse_ym_sep(sys: DateSystem, s: &str, sep: char) -> Option<(i32, u32, u32)> {
    let (ys, ms) = s.split_once(sep)?;
    if ms.contains(sep) {
        return None;
    }
    if ys.len() != 4
        || ms.is_empty()
        || ms.len() > 2
        || !ys.bytes().all(|b| b.is_ascii_digit())
        || !ms.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let y: i32 = ys.parse().ok()?;
    let m: u32 = ms.parse().ok()?;
    is_valid_ymd(sys, y, m, 1).then_some((y, m, 1))
}

/// 解析月日简写：`11/25` / `11-25` -> `(default_year, 11, 25)`。
fn parse_md_sep(sys: DateSystem, s: &str, sep: char, default_year: i32) -> Option<(i32, u32, u32)> {
    let (ms, ds) = s.split_once(sep)?;
    if ds.contains(sep) {
        return None;
    }
    if ms.is_empty()
        || ms.len() > 2
        || ds.is_empty()
        || ds.len() > 2
        || !ms.bytes().all(|b| b.is_ascii_digit())
        || !ds.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let m: u32 = ms.parse().ok()?;
    let d: u32 = ds.parse().ok()?;
    is_valid_ymd(sys, default_year, m, d).then_some((default_year, m, d))
}

fn parse_cn_ymd(sys: DateSystem, s: &str) -> Option<(i32, u32, u32)> {
    let (ys, rest) = s.split_once('年')?;
    let (ms, rest) = rest.split_once('月')?;
    let ds = rest.strip_suffix('日').or_else(|| rest.strip_suffix('号'))?;
    if ys.len() != 4
        || ms.is_empty()
        || ms.len() > 2
        || ds.is_empty()
        || ds.len() > 2
        || !ys.bytes().all(|b| b.is_ascii_digit())
        || !ms.bytes().all(|b| b.is_ascii_digit())
        || !ds.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let y: i32 = ys.parse().ok()?;
    let m: u32 = ms.parse().ok()?;
    let d: u32 = ds.parse().ok()?;
    is_valid_ymd(sys, y, m, d).then_some((y, m, d))
}

/// 解析中文年月：`2026年11月` -> `(2026, 11, 1)`。
fn parse_cn_ym(sys: DateSystem, s: &str) -> Option<(i32, u32, u32)> {
    let (ys, rest) = s.split_once('年')?;
    let ms = rest.strip_suffix('月')?;
    if ys.len() != 4
        || ms.is_empty()
        || ms.len() > 2
        || !ys.bytes().all(|b| b.is_ascii_digit())
        || !ms.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let y: i32 = ys.parse().ok()?;
    let m: u32 = ms.parse().ok()?;
    is_valid_ymd(sys, y, m, 1).then_some((y, m, 1))
}

/// 解析中文月日简写：`11月25日` / `11月25号` -> `(default_year, 11, 25)`。
fn parse_cn_md(sys: DateSystem, s: &str, default_year: i32) -> Option<(i32, u32, u32)> {
    if s.contains('年') {
        return None;
    }
    let (ms, rest) = s.split_once('月')?;
    let ds = rest.strip_suffix('日').or_else(|| rest.strip_suffix('号'))?;
    if ms.is_empty()
        || ms.len() > 2
        || ds.is_empty()
        || ds.len() > 2
        || !ms.bytes().all(|b| b.is_ascii_digit())
        || !ds.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let m: u32 = ms.parse().ok()?;
    let d: u32 = ds.parse().ok()?;
    is_valid_ymd(sys, default_year, m, d).then_some((default_year, m, d))
}

/// `default_year` 为 `None` 时只认写明年份的日期和 `H:MM` 形式的时间。
fn parse_date_or_time(
    t: &str,
    sys: DateSystem,
    default_year: Option<i32>,
) -> Option<ParsedInput> {
    // 1) 纯时间 H:M / H:MM / H:MM:SS / H:MM:SS.fff / 累计时间 25:00 / 100:30:15
    if t.contains(':') && !t.contains('/') && !t.contains('-') && !t.contains('年') && !t.contains('月') && !t.contains(' ') {
        // `3:2` 在外来文字里多半是比分或比例
        if default_year.is_none()
            && t.split(':').enumerate().skip(1).any(|(idx, part)| {
                let p = part.trim();
                let int_part = if idx == 2 {
                    p.split('.').next().unwrap_or(p)
                } else {
                    p
                };
                int_part.len() != 2
            })
        {
            return None;
        }
        let (frac, has_sec, is_elapsed, frac_digits) = parse_time_part(t, true)?;
        let fmt = match (is_elapsed, has_sec, frac_digits) {
            (true, true, d) if d > 0 => format!("[h]:mm:ss.{}", "0".repeat(d as usize)),
            (true, true, _) => "[h]:mm:ss".to_string(),
            (true, false, _) => "[h]:mm".to_string(),
            (false, true, d) if d > 0 => format!("hh:mm:ss.{}", "0".repeat(d as usize)),
            (false, true, _) => "hh:mm:ss".to_string(),
            (false, false, _) => "hh:mm".to_string(),
        };
        return Some(ParsedInput {
            value: Value::Number(frac),
            auto_format: Some(fmt),
            quote_prefix: false,
        });
    }

    // 2) 分离可能的日期 + 时间部分（支持空格或 ISO-8601 'T'）
    let (date_part, time_part) = if let Some((d, tm)) = t.split_once(' ') {
        (d.trim(), Some(tm.trim()))
    } else if let Some((d, tm)) = t.split_once('T') {
        (d.trim(), Some(tm.trim()))
    } else {
        (t, None)
    };

    let (ymd, base_fmt) = if let Some(ymd) = parse_ymd_sep(sys, date_part, '/') {
        (ymd, "yyyy/mm/dd")
    } else if let Some(ymd) = parse_ymd_sep(sys, date_part, '-') {
        (ymd, "yyyy-mm-dd")
    } else if let Some(ymd) = parse_cn_ymd(sys, date_part) {
        (ymd, "yyyy\"年\"m\"月\"d\"日\"")
    } else if let Some(ymd) = parse_ym_sep(sys, date_part, '-') {
        (ymd, "yyyy-mm")
    } else if let Some(ymd) = parse_ym_sep(sys, date_part, '/') {
        (ymd, "yyyy/mm")
    } else if let Some(ymd) = parse_cn_ym(sys, date_part) {
        (ymd, "yyyy\"年\"m\"月\"")
    } else if let Some(ymd) = default_year.and_then(|y| parse_md_sep(sys, date_part, '/', y)) {
        (ymd, "m/d")
    } else if let Some(ymd) = default_year.and_then(|y| parse_md_sep(sys, date_part, '-', y)) {
        (ymd, "m-d")
    } else if let Some(ymd) = default_year.and_then(|y| parse_cn_md(sys, date_part, y)) {
        (ymd, "m\"月\"d\"日\"")
    } else {
        return None;
    };

    let serial = date_to_serial_in(sys, ymd.0, ymd.1, ymd.2)?;
    if !serial.is_finite() || serial < 0.0 {
        return None;
    }
    if let Some(tm) = time_part {
        if tm.is_empty() {
            return Some(ParsedInput {
                value: Value::Number(serial),
                auto_format: Some(base_fmt.to_string()),
                quote_prefix: false,
            });
        }
        let (frac, has_sec, _, frac_digits) = parse_time_part(tm, false)?;
        let fmt = if has_sec && frac_digits > 0 {
            format!("{base_fmt} hh:mm:ss.{}", "0".repeat(frac_digits as usize))
        } else if has_sec {
            format!("{base_fmt} hh:mm:ss")
        } else {
            format!("{base_fmt} hh:mm")
        };
        return Some(ParsedInput {
            value: Value::Number(serial + frac),
            auto_format: Some(fmt),
            quote_prefix: false,
        });
    }

    Some(ParsedInput {
        value: Value::Number(serial),
        auto_format: Some(base_fmt.to_string()),
        quote_prefix: false,
    })
}

/// 将单元格的值按编辑栏 / F2 规则转为可编辑文本：
/// - 带 `quote_prefix` 的文本补回前导 `'`；
/// - 日期/时间格式显示为可读日期时间而非序列号；
/// - 百分比格式显示为 `15%` 形式而非 `0.15`；
/// - 其余数字返回原始数值文本（与 Excel 编辑栏行为一致）。
pub fn format_cell_for_edit(
    sys: DateSystem,
    value: &Value,
    fmt: &str,
    quote_prefix: bool,
) -> String {
    if quote_prefix {
        if let Value::Text(s) = value {
            let mut out = String::with_capacity(s.len() + 1);
            out.push('\'');
            out.push_str(s);
            return out;
        }
    }

    let Value::Number(n) = *value else {
        return value.display();
    };
    if !n.is_finite() {
        return value.display();
    }

    let trimmed = fmt.trim();
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("general") {
        match active_numeric_section_kind(trimmed, n) {
            ActiveSectionKind::Date(active_sec) if n >= 0.0 => {
                if let Some(s) = format_serial_for_edit(sys, n, &active_sec) {
                    return s;
                }
            }
            ActiveSectionKind::Percent => {
                let pct = n * 100.0;
                if pct.is_finite() {
                    return with_formatted_number(pct, |s| format!("{s}%"));
                }
            }
            _ => {}
        }
    }

    value.display()
}

fn format_ms_suffix(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    let raw = format!(".{ms:03}");
    raw.trim_end_matches('0').to_string()
}

fn strip_brackets_for_sep(fmt: &str) -> String {
    let mut out = String::with_capacity(fmt.len());
    let mut it = fmt.chars();
    let mut in_quote = false;
    while let Some(c) = it.next() {
        if c == '"' {
            in_quote = !in_quote;
            out.push(c);
        } else if !in_quote && c == '[' {
            for c2 in it.by_ref() {
                if c2 == ']' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn format_serial_for_edit(sys: DateSystem, serial: f64, fmt: &str) -> Option<String> {
    let max_day: i64 = if sys.is_1904() { 2_957_003 } else { 2_958_465 };
    if !serial.is_finite() || serial < 0.0 || serial.floor() > max_day as f64 {
        return None;
    }
    let total_ms = (serial * 86_400_000.0).round() as i64;
    if total_ms < 0 {
        return None;
    }
    let total_secs = total_ms / 1000;
    let ms = total_ms % 1000;
    let tokens_low = strip_literals(fmt).to_ascii_lowercase();
    let ms_sfx = format_ms_suffix(ms);

    // 累计时间格式（[h]:mm / [hh]:mm:ss）保留总小时数而非转成 1900-01-01 日期
    if tokens_low.contains("[h") {
        let th = total_secs / 3600;
        let m = (total_secs % 3600) / 60;
        let s = total_secs % 60;
        return if ms == 0 && s == 0 && !tokens_low.contains('s') {
            Some(format!("{th}:{m:02}"))
        } else {
            Some(format!("{th}:{m:02}:{s:02}{ms_sfx}"))
        };
    }

    let day = total_secs / 86_400;
    if day > max_day {
        return None;
    }
    let rem = total_secs % 86_400;
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;

    if day == 0 && (!sys.is_1904() || !is_calendar_format(fmt)) {
        return if ms == 0 && s == 0 && !tokens_low.contains('s') {
            Some(format!("{h:02}:{m:02}"))
        } else {
            Some(format!("{h:02}:{m:02}:{s:02}{ms_sfx}"))
        };
    }

    let (y, mo, d) = serial_to_date_in(sys, day as f64)?;
    let no_brackets = strip_brackets_for_sep(fmt);
    let sep = if no_brackets.contains('-') && !no_brackets.contains('/') {
        '-'
    } else {
        '/'
    };
    if rem == 0 && ms == 0 {
        Some(format!("{y:04}{sep}{mo:02}{sep}{d:02}"))
    } else if ms == 0 && s == 0 && !tokens_low.contains('s') {
        Some(format!("{y:04}{sep}{mo:02}{sep}{d:02} {h:02}:{m:02}"))
    } else {
        Some(format!("{y:04}{sep}{mo:02}{sep}{d:02} {h:02}:{m:02}:{s:02}{ms_sfx}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dates_percent_grouped_and_currency() {
        let d = parse_cell_input("2026/11/25", "", DateSystem::D1900);
        assert_eq!(d.value, Value::Number(date_to_serial_in(DateSystem::D1900, 2026, 11, 25).unwrap()));
        assert_eq!(d.auto_format.as_deref(), Some("yyyy/mm/dd"));
        assert!(!d.quote_prefix);

        let d2 = parse_cell_input("2026-11-25 14:30", "", DateSystem::D1900);
        let expected_dt = date_to_serial_in(DateSystem::D1900, 2026, 11, 25).unwrap() + (14.5 / 24.0);
        assert!((match d2.value { Value::Number(v) => v, _ => panic!() } - expected_dt).abs() < 1e-9);
        assert_eq!(d2.auto_format.as_deref(), Some("yyyy-mm-dd hh:mm"));

        let cn = parse_cell_input("2026年11月25日", "", DateSystem::D1900);
        assert_eq!(cn.value, d.value);

        let p = parse_cell_input("15%", "", DateSystem::D1900);
        assert_eq!(p.value, Value::Number(0.15));
        assert_eq!(p.auto_format.as_deref(), Some("0%"));

        let g = parse_cell_input("1,234.56", "", DateSystem::D1900);
        assert_eq!(g.value, Value::Number(1234.56));
        assert_eq!(g.auto_format.as_deref(), Some("#,##0.00"));

        let c = parse_cell_input("¥1,000", "", DateSystem::D1900);
        assert_eq!(c.value, Value::Number(1000.0));
        assert_eq!(c.auto_format.as_deref(), Some("¥#,##0"));

        let c2 = parse_cell_input("-$1,250.50", "", DateSystem::D1900);
        assert_eq!(c2.value, Value::Number(-1250.5));
        assert_eq!(c2.auto_format.as_deref(), Some("$#,##0.00"));

        // 扩展全球币种输入自动识别
        let hk = parse_cell_input("HK$1,234.50", "", DateSystem::D1900);
        assert_eq!(hk.value, Value::Number(1234.5));
        assert_eq!(hk.auto_format.as_deref(), Some("[$HK$-C04]#,##0.00"));

        let krw = parse_cell_input("₩50,000", "", DateSystem::D1900);
        assert_eq!(krw.value, Value::Number(50000.0));
        assert_eq!(krw.auto_format.as_deref(), Some("[$₩-412]#,##0"));

        let inr = parse_cell_input("₹999.95", "", DateSystem::D1900);
        assert_eq!(inr.value, Value::Number(999.95));
        assert_eq!(inr.auto_format.as_deref(), Some("[$₹-4009]#,##0.00"));

        let chf = parse_cell_input("CHF 2,500.00", "", DateSystem::D1900);
        assert_eq!(chf.value, Value::Number(2500.0));
        assert_eq!(chf.auto_format.as_deref(), Some("[$CHF] #,##0.00"));

        let aed = parse_cell_input("AED 1,200.50", "", DateSystem::D1900);
        assert_eq!(aed.value, Value::Number(1200.5));
        assert_eq!(aed.auto_format.as_deref(), Some("[$AED] #,##0.00"));

        let neg_usd = parse_cell_input("(USD 800.25)", "", DateSystem::D1900);
        assert_eq!(neg_usd.value, Value::Number(-800.25));
        assert_eq!(neg_usd.auto_format.as_deref(), Some("[$USD] #,##0.00;([$USD] #,##0.00)"));

        // 防止普通英文词或编号被误判为货币
        for plain in ["TOP 10", "ALL 100", "PHP 8", "TRY 3", "CUP 2", "USD100", "RM50", "CAD2026"] {
            assert_eq!(
                parse_cell_input(plain, "", DateSystem::D1900).value,
                Value::Text(plain.into()),
                "{plain:?} 不应误判为货币数值"
            );
        }
    }

    #[test]
    fn preserves_text_column_and_leading_apostrophe() {
        let acct = parse_cell_input("6222021234567890123", "@", DateSystem::D1900);
        assert_eq!(acct.value, Value::Text("6222021234567890123".into()));
        assert!(!acct.quote_prefix);
        assert!(acct.auto_format.is_none());

        let q = parse_cell_input("'00123", "", DateSystem::D1900);
        assert_eq!(q.value, Value::Text("00123".into()));
        assert!(q.quote_prefix);
        assert!(q.auto_format.is_none());
    }

    #[test]
    fn rejects_invalid_grouping_and_non_finite() {
        assert_eq!(parse_cell_input("1,23", "", DateSystem::D1900).value, Value::Text("1,23".into()));
        assert_eq!(parse_cell_input("inf", "", DateSystem::D1900).value, Value::Text("inf".into()));
        assert_eq!(parse_cell_input("NaN", "", DateSystem::D1900).value, Value::Text("NaN".into()));
        assert_eq!(parse_cell_input("2026/02/30", "", DateSystem::D1900).value, Value::Text("2026/02/30".into()));

        // Issue 05: leading-zero thousands groups are invalid and must never amplify 1000x
        for bad in [
            "0,123",
            "-0,123",
            "+0,123",
            "00,123",
            "000,123",
            "01,234",
            "0,000",
            "0,123.45",
            "¥0,123",
            "0,123%",
            "(0,123)",
        ] {
            assert_eq!(
                parse_cell_input(bad, "", DateSystem::D1900).value,
                Value::Text(bad.into()),
                "{bad:?} must stay Text rather than being misparsed as thousands-grouped number"
            );
        }
        // Valid plain zero-leading decimals and valid thousands groups remain numeric
        assert_eq!(parse_cell_input("0.123", "", DateSystem::D1900).value, Value::Number(0.123));
        assert_eq!(parse_cell_input("10,234.50", "", DateSystem::D1900).value, Value::Number(10234.5));
        assert_eq!(parse_cell_input("-100,000", "", DateSystem::D1900).value, Value::Number(-100000.0));
    }

    #[test]
    fn formats_dates_percent_and_quote_for_edit() {
        let serial = date_to_serial_in(DateSystem::D1900, 2026, 11, 25).unwrap();
        assert_eq!(
            format_cell_for_edit(DateSystem::D1900, &Value::Number(serial), "yyyy/mm/dd", false),
            "2026/11/25"
        );
        assert_eq!(
            format_cell_for_edit(DateSystem::D1900, &Value::Number(serial), "yyyy-mm-dd", false),
            "2026-11-25"
        );
        assert_eq!(
            format_cell_for_edit(DateSystem::D1900, &Value::Number(0.15), "0%", false),
            "15%"
        );
        assert_eq!(
            format_cell_for_edit(DateSystem::D1900, &Value::Text("00123".into()), "", true),
            "'00123"
        );
    }
}

/// 同一段文字从哪个入口进来，结果都必须一样。
#[cfg(test)]
mod external_text_tests {
    use super::*;
    use crate::model::{Sheet, Workbook};

    fn serial(y: i32, m: u32, d: u32) -> Value {
        Value::Number(date_to_serial_in(DateSystem::D1900, y, m, d).unwrap())
    }

    fn text(t: &str) -> Value {
        Value::Text(t.into())
    }

    /// (原文, 值, 数字格式)。格式为空表示不写格式。
    fn cases() -> Vec<(&'static str, Value, &'static str)> {
        vec![
            ("110101199003078515", text("110101199003078515"), ""),
            ("6222021234567890123", text("6222021234567890123"), ""),
            ("-1234567890123456", text("-1234567890123456"), ""),
            ("00123", text("00123"), ""),
            ("007", text("007"), ""),
            ("123456789012345", Value::Number(123456789012345.0), ""),
            ("0", Value::Number(0.0), ""),
            ("0.5", Value::Number(0.5), ""),
            ("-12.5", Value::Number(-12.5), ""),
            ("1.20E+03", Value::Number(1200.0), ""),
            ("nan", text("nan"), ""),
            ("inf", text("inf"), ""),
            ("TRUE", Value::Bool(true), ""),
            ("1,234.56", Value::Number(1234.56), "#,##0.00"),
            ("12.5%", Value::Number(0.125), "0.0%"),
            ("2026-12-01", serial(2026, 12, 1), "yyyy-mm-dd"),
            ("2026/12/1", serial(2026, 12, 1), "yyyy/mm/dd"),
            // 没有年份的日期和比分不猜
            ("3-4", text("3-4"), ""),
            ("1/2", text("1/2"), ""),
            ("3:2", text("3:2"), ""),
            ("A-001", text("A-001"), ""),
            ("合计", text("合计"), ""),
        ]
    }

    #[test]
    fn every_external_entry_reads_the_same_text_the_same_way() {
        for (raw, value, format) in cases() {
            let direct = parse_external_text(raw, "", DateSystem::D1900);
            assert_eq!(direct.value, value, "公共规则：{raw}");
            assert_eq!(direct.auto_format.as_deref().unwrap_or(""), format, "公共规则格式：{raw}");

            // CSV：字段加引号，避免千分位被当成分隔符
            let mut wb = Workbook::new_blank();
            let imported = crate::external::import_csv_str_parallel_with_key_limit(
                &mut wb.sheets[0], &format!("\"{raw}\"\n"), ',', '"', false, &[], (0, 0), (0, 0),
                None, Some(DateSystem::D1900), &|| true,
            )
            .unwrap();
            imported.formats.apply(&mut wb.sheets[0], &mut wb.styles, true).unwrap();
            let shown = |wb: &Workbook| wb.styles.get(wb.sheets[0].style_of(0, 0)).format.clone();
            assert_eq!(wb.sheets[0].value(0, 0), value, "CSV：{raw}");
            assert_eq!(shown(&wb), format, "CSV 格式：{raw}");

            // 不能写格式时：日期保留原文，其余仍是数字
            let mut wb = Workbook::new_blank();
            let imported = crate::external::import_csv_str_parallel_with_key_limit(
                &mut wb.sheets[0], &format!("x,\"{raw}\"\n"), ',', '"', false, &[], (0, 0), (0, 0),
                None, Some(DateSystem::D1900), &|| true,
            )
            .unwrap();
            assert!(imported.formats.apply(&mut wb.sheets[0], &mut wb.styles, false).unwrap().is_empty());
            assert_eq!(wb.sheets[0].style_of(0, 1), 0);
            let kept = if crate::style::is_date_format(format) { text(raw) } else { value.clone() };
            assert_eq!(wb.sheets[0].value(0, 1), kept, "CSV 不改格式：{raw}");

            // 分列
            let mut sheet = Sheet::new("分列");
            sheet.set(0, 0, crate::model::Cell { value: Value::Text(raw.into()), formula: None });
            let opts = crate::data_tools::SplitOpts {
                delim: '\t',
                detect_types: true,
                ..Default::default()
            };
            let report = crate::data_tools::text_to_columns_ex(&mut sheet, (0, 0, 0, 0), &opts, false);
            assert_eq!(sheet.value(0, 0), value, "分列：{raw}");
            let split_format = report.formatted_cells.first().map_or("", |(_, _, f)| f.as_str());
            assert_eq!(split_format, format, "分列格式：{raw}");

            // 网页表格存成的 .xls
            let html = format!("<html><body><table><tr><td>{raw}</td></tr></table></body></html>");
            let (wb, _) = crate::xls_pseudo::try_parse_pseudo_xls_bytes(html.as_bytes(), None)
                .unwrap()
                .expect("网页表格");
            assert_eq!(wb.sheets[0].value(0, 0), value, "网页表格：{raw}");
            assert_eq!(shown(&wb), format, "网页表格格式：{raw}");
        }
    }

    #[test]
    fn text_targets_keep_the_source_text() {
        for (raw, _, _) in cases() {
            let parsed = parse_external_text(raw, "@", DateSystem::D1900);
            assert_eq!(parsed.value, Value::Text(raw.into()), "{raw}");
            assert_eq!(parsed.auto_format, None);
        }
    }

    #[test]
    fn typed_long_codes_keep_every_digit() {
        for raw in ["110101199003078515", "6222021234567890123", "¥1234567890123456"] {
            assert_eq!(parse_cell_input(raw, "", DateSystem::D1900).value, Value::Text(raw.into()));
        }
        // 手动输入的短编号仍按 Excel 习惯转成数字
        assert_eq!(parse_cell_input("00123", "", DateSystem::D1900).value, Value::Number(123.0));
        assert!(!crate::errors::looks_numeric("110101199003078515"), "长号码不提示转成数字");
        assert!(crate::errors::looks_numeric("00123"));
    }

    #[test]
    fn suggested_formats_respect_the_existing_format() {
        assert!(applies_external_format("", "0%"));
        assert!(applies_external_format("general", "0%"));
        assert!(!applies_external_format("0.00", "#,##0.00"));
        assert!(applies_external_format("0.00", "yyyy-mm-dd"), "日期不能显示成五位数字");
        assert!(!applies_external_format("yyyy年m月d日", "yyyy-mm-dd"));
        let date = parse_external_text("2026-12-01", "", DateSystem::D1900);
        let kept = value_without_format(date.value, "yyyy-mm-dd", "2026-12-01");
        assert_eq!(kept, Value::Text("2026-12-01".into()));
        assert_eq!(value_without_format(Value::Number(0.125), "0.0%", "12.5%"), Value::Number(0.125));
    }
}
