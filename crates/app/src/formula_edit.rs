//! Function completion, argument hints, smart parentheses/quotes and wizard helpers for formula editing.

pub(super) mod popup;
pub(super) mod references;
pub(super) mod smart;

#[allow(unused_imports)]
pub(crate) use popup::{
    FormulaHelpAction, clear_formula_help_pick_guard, clear_formula_help_rect, draw_formula_help,
    pointer_over_formula_help,
};
#[allow(unused_imports)]
pub(crate) use references::formula_layout_job_with_caret;
#[allow(unused_imports)]
pub(crate) use smart::{
    ParenAnalysis, SmartEditOutcome, analyze_formula_parens, auto_close_formula_parens,
    formula_arg_char_span, intercept_formula_smart_edit, smart_handle_formula_backspace,
    smart_handle_formula_char, sync_text_edit_cursor,
};

use crate::{EditState, debug_flags};
use eframe::egui;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;

const MAX_SUGGESTIONS: usize = 24;
const FORMULA_HELP_CACHE_CAP: usize = 4;

static COMMON_FUNCTION_RANKS: OnceLock<HashMap<&'static str, usize>> = OnceLock::new();

fn common_function_rank(name: &str) -> usize {
    COMMON_FUNCTION_RANKS
        .get_or_init(|| {
            COMMON_FUNCTIONS
                .iter()
                .enumerate()
                .map(|(i, &fn_name)| (fn_name, i))
                .collect()
        })
        .get(name)
        .copied()
        .unwrap_or(usize::MAX)
}

type FormulaHelpCacheEntry = (String, usize, Vec<String>, Option<FormulaHelp>);

thread_local! {
    static FORMULA_HELP_CACHE: RefCell<Vec<FormulaHelpCacheEntry>> = const { RefCell::new(Vec::new()) };
}

/// High-frequency core spreadsheet functions prioritized ahead of obscure catalog entries.
const COMMON_FUNCTIONS: &[&str] = &[
    "SUM",
    "IF",
    "VLOOKUP",
    "XLOOKUP",
    "AVERAGE",
    "COUNT",
    "COUNTA",
    "COUNTIF",
    "COUNTIFS",
    "SUMIF",
    "SUMIFS",
    "IFERROR",
    "INDEX",
    "MATCH",
    "MAX",
    "MIN",
    "ROUND",
    "SUBTOTAL",
    "SUMPRODUCT",
    "IFS",
    "AVERAGEIF",
    "AVERAGEIFS",
    "MAXIFS",
    "MINIFS",
    "CONCAT",
    "TEXT",
    "LEFT",
    "RIGHT",
    "MID",
    "LEN",
    "TRIM",
    "SUBSTITUTE",
    "FIND",
    "SEARCH",
    "AND",
    "OR",
    "NOT",
    "TODAY",
    "NOW",
    "DATE",
    "YEAR",
    "MONTH",
    "DAY",
    "DATEDIF",
    "EOMONTH",
    "EDATE",
    "WEEKDAY",
    "RANK",
    "LARGE",
    "SMALL",
    "MEDIAN",
    "STDEV",
    "ABS",
    "INT",
    "MOD",
    "SQRT",
    "POWER",
    "PRODUCT",
    "ROUNDUP",
    "ROUNDDOWN",
    "FILTER",
    "UNIQUE",
    "SORT",
    "SORTBY",
    "XMATCH",
    "TEXTJOIN",
    "TEXTSPLIT",
    "OFFSET",
    "INDIRECT",
    "ROW",
    "COLUMN",
    "ROWS",
    "COLUMNS",
    "PMT",
    "PV",
    "FV",
    "NPV",
    "IRR",
    "XIRR",
    "XNPV",
    "SWITCH",
    "CHOOSE",
    "ISBLANK",
    "ISERROR",
    "ISNA",
    "ISNUMBER",
    "IFNA",
    "VALUE",
    "UPPER",
    "LOWER",
    "PROPER",
    "LET",
    "LAMBDA",
    "HLOOKUP",
    "LOOKUP",
    "COUNTBLANK",
    "RANDBETWEEN",
    "RAND",
    "PI",
    "TRUE",
    "FALSE",
];

/// 参数名来自函数签名：`SUM(number1,[number2],…)` → ["number1","number2（可选）"]。
/// 正确处理带方括号组与省略号的签名（如 `MAP(array1,[array2,…],lambda)`、`GETPIVOTDATA(data_field,pivot_table,[field,item]…)`）。
pub(crate) fn fn_arg_names(name: &str) -> Vec<String> {
    let sig = formula_signature(name);
    let (Some(open), Some(close)) = (sig.find('('), sig.rfind(')')) else {
        return Vec::new();
    };
    let inner = &sig[open + 1..close];
    if inner.trim().is_empty() || inner.trim() == "参数…" {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut in_bracket = false;
    for raw in inner.split(',') {
        let trimmed = raw.trim();
        let starts_opt = trimmed.starts_with('[');
        let ends_opt = trimmed.ends_with(']') || trimmed.ends_with("]…");
        let opt = in_bracket || starts_opt;
        if starts_opt && !ends_opt {
            in_bracket = true;
        } else if ends_opt {
            in_bracket = false;
        }
        let cleaned = trimmed.trim_matches(|c| matches!(c, '[' | ']' | '…' | ' '));
        if cleaned.is_empty() {
            continue;
        }
        if opt {
            out.push(format!("{cleaned}（可选）"));
        } else {
            out.push(cleaned.to_string());
        }
    }
    out
}

/// 判断函数是否为严格无参函数（签名以 `()` 结尾，如 `TODAY()`、`NOW()`、`PI()`、`RAND()`、`TRUE()`、`FALSE()`、`NA()`）。
pub(crate) fn fn_is_zero_arg(name: &str) -> bool {
    sheetcore::formula::fncat::signature_ref(name).is_some_and(|sig| sig.ends_with("()"))
}

/// 判断函数是否接受可变长参数（签名含 `…`）。
pub(crate) fn fn_is_variadic(name: &str) -> bool {
    let sig = formula_signature(name);
    let (Some(open), Some(close)) = (sig.find('('), sig.rfind(')')) else {
        return false;
    };
    let inner = sig[open + 1..close].trim();
    inner != "参数…" && inner.contains('…')
}

/// 可变长函数每追加一组参数的步长（成对条件函数为 2，其余为 1）。
pub(crate) fn fn_variadic_step(name: &str) -> usize {
    let up = name.to_ascii_uppercase();
    if matches!(
        up.as_str(),
        "SUMIFS"
            | "COUNTIFS"
            | "AVERAGEIFS"
            | "MAXIFS"
            | "MINIFS"
            | "IFS"
            | "SWITCH"
            | "GETPIVOTDATA"
            | "LET"
            | "SORTBY"
    ) {
        2
    } else {
        1
    }
}

/// 按需为向导生成至少 `count` 个参数标签（支持可变长参数动态扩行，绝不截断已有参数）。
pub(crate) fn fn_arg_labels_for(name: &str, count: usize) -> Vec<String> {
    let mut labels = fn_arg_names(name);
    if labels.is_empty() || count <= labels.len() {
        return labels;
    }
    if name.eq_ignore_ascii_case("LET") {
        let tail = labels.pop().unwrap();
        while labels.len() + 1 < count {
            let i = labels.len() / 2 + 1;
            labels.push(format!("name{i}（可选）"));
            labels.push(format!("value{i}（可选）"));
        }
        labels.push(tail);
        return labels;
    }
    let step = fn_variadic_step(name);
    let base_len = labels.len();
    let split_stem_num = |lbl: &str| -> (String, usize) {
        let plain = fn_arg_plain(lbl);
        let digits_start = plain
            .rfind(|c: char| !c.is_ascii_digit())
            .map(|i| i + 1)
            .unwrap_or(0);
        let (stem, digits) = plain.split_at(digits_start);
        let base_num = digits.parse::<usize>().unwrap_or(1);
        let stem = if stem.is_empty() { plain } else { stem };
        (stem.to_string(), base_num)
    };
    while labels.len() < count {
        let idx = labels.len();
        if step == 2 && base_len >= 2 {
            let pair_off = (idx - base_len) % 2;
            let group_step = (idx - base_len) / 2 + 1;
            let tmpl = &labels[base_len - 2 + pair_off];
            let (stem, base_num) = split_stem_num(tmpl);
            labels.push(format!("{stem}{}（可选）", base_num + group_step));
        } else {
            let tmpl = &labels[base_len - 1];
            let (stem, base_num) = split_stem_num(tmpl);
            let num = base_num + (idx - base_len) + 1;
            labels.push(format!("{stem}{num}（可选）"));
        }
    }
    labels
}

/// 参数名去掉「（可选）」标记，用作输入框的值占位。
pub(crate) fn fn_arg_plain(label: &str) -> &str {
    label.trim_end_matches("（可选）")
}

/// 用向导里的参数拼出公式；一个参数都没填时给出 `=SUM()`（光标停在括号里）。
pub(crate) fn fn_formula_from_args(name: &str, args: &[String]) -> String {
    formula_from_slots(name, args, 0)
}

pub(crate) fn formula_from_slots(name: &str, args: &[String], explicit_end: usize) -> String {
    let mut used = args.iter().rposition(|a| !a.trim().is_empty())
        .map_or(0, |i| i + 1).max(explicit_end.min(args.len()));
    let mut calculation = None;
    if name.eq_ignore_ascii_case("LET") && args.len() >= 3 && args.len() % 2 == 1 && used > 0 {
        used = args.len() - 1;
        calculation = Some(&args[used]);
        while used > 2 && args[used-2..used].iter().all(|arg| arg.trim().is_empty()) {
            used -= 2;
        }
    }
    let inner = args[..used]
        .iter()
        .chain(calculation)
        .map(|a| a.trim())
        .collect::<Vec<_>>()
        .join(",");
    format!("={name}({inner})")
}

/// 公式自动补全/参数提示。`start..end` 是光标所在标识符在缓冲里的字节区间。
#[derive(Clone, Default)]
pub(crate) struct FormulaHelp {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) token: String,
    /// Suggestions match a prefix, but Enter replaces the whole token around the caret.
    replaces_address: bool,
    pub(crate) suggestions: Vec<(String, String)>,
    pub(crate) signature: Option<String>,
    /// 当前光标位于最内层未闭合函数的第几个参数（0 起）；用于参数提示加粗高亮。
    pub(crate) active_arg: Option<usize>,
}

impl FormulaHelp {
    fn selected(&self, idx: usize) -> Option<&str> {
        self.suggestions
            .get(idx.min(self.suggestions.len().saturating_sub(1)))
            .map(|x| x.0.as_str())
    }

    /// 光标前正在输入的函数名前缀原文。
    #[allow(dead_code)]
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// 光标所在标识符在公式缓冲里的字节区间 `(start, end)`。
    #[allow(dead_code)]
    pub(crate) fn token_span(&self) -> (usize, usize) {
        (self.start, self.end)
    }
}

/// 候选列表的键盘处理结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FormulaHelpKeyOutcome {
    None,
    /// 通过 ↑/↓/PageUp/PageDown 变更了当前高亮项。
    Navigated,
    /// 通过 Tab 或 Enter 接受指定下标的函数建议。
    Accept(usize),
    /// 通过 Esc 仅关闭建议弹窗（不取消整个公式编辑）。
    Dismissed,
}

/// 将字符下标安全转换为 UTF-8 字节偏移。
pub(crate) fn byte_index_of_char(s: &str, char_idx: usize) -> usize {
    if char_idx == 0 {
        return 0;
    }
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

/// 判断字节位置 `byte_pos` 是否落在公式的双引号字符串字面量内部（正确处理 `""` 转义）。
fn is_inside_string_literal(buf: &str, byte_pos: usize) -> bool {
    smart::lex_state_at(buf, byte_pos).in_str
}

/// 判断字节位置 `byte_pos` 是否落在双引号字符串、单引号工作表名或 `[...]` 结构化引用内部。
fn is_inside_quoted_or_bracket(buf: &str, byte_pos: usize) -> bool {
    smart::lex_state_at(buf, byte_pos).in_non_code()
}

pub(crate) fn formula_signature(name: &str) -> String {
    sheetcore::formula::fncat::signature(name)
}

pub(crate) fn function_desc(name: &str) -> &'static str {
    sheetcore::formula::fncat::description(name)
}

/// 取 `=` 后位于 `caret_chars` 处正在输入的函数名前缀字节区间 `(start, end, prev_char)`；
/// 跳过双引号字符串、单引号表名与 `[...]` 结构化引用，非字母开头或前导非运算符/分隔符返回 None。
fn formula_token_span_at(buf: &str, caret_chars: usize) -> Option<(usize, usize, Option<char>)> {
    if !buf.starts_with('=') {
        return None;
    }
    let caret = byte_index_of_char(buf, caret_chars);
    if is_inside_quoted_or_bracket(buf, caret) {
        return None;
    }
    let prefix = &buf[..caret];
    let mut start = caret;
    for (i, ch) in prefix.char_indices().rev() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' {
            start = i;
        } else {
            break;
        }
    }
    if start == caret {
        return None;
    }
    // 若光标后紧跟字母/数字/下划线且没有括号，说明正在编辑中间标识符，扩展 end 到标识符尾部
    let mut end = caret;
    for (i, ch) in buf[caret..].char_indices() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' {
            end = caret + i + ch.len_utf8();
        } else {
            break;
        }
    }
    // LOG|$1 is a mixed address. Replacing only its column would leave a dangling $1.
    if let Some(tail) = buf[end..].strip_prefix('$') {
        let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && references::is_a1_ref(&buf[start..end + 1 + digits]) {
            return None;
        }
    }
    let token = &buf[start..caret];
    if !token.chars().next()?.is_ascii_alphabetic() {
        return None;
    }
    let prev = buf[..start].chars().last();
    let ok = matches!(
        prev,
        None | Some('=')
            | Some('(')
            | Some(',')
            | Some('+')
            | Some('-')
            | Some('*')
            | Some('/')
            | Some('^')
            | Some('&')
            | Some('<')
            | Some('>')
            | Some(':')
            | Some(';')
            | Some('{')
            | Some(' ')
    );
    if !ok {
        return None;
    }
    Some((start, end, prev))
}

/// 当前光标位置最内层未闭合目录函数调用：返回 `(左括号字节偏移, 大写函数名, 当前参数索引)`；
/// 跳过 `"..."` 字符串、`'...'` 表名、`{...}` 数组常量与 `[...]` 结构化引用。
fn formula_open_call_at(buf: &str, caret_chars: usize) -> Option<(usize, String, usize)> {
    if !buf.starts_with('=') {
        return None;
    }
    let caret = byte_index_of_char(buf, caret_chars);
    let bytes = buf.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    let mut in_quote = false;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    // 栈帧：(左括号字节偏移, 该层已见逗号数)
    let mut stack: Vec<(usize, usize)> = Vec::new();
    while i < caret {
        let b = bytes[i];
        if in_str {
            if b == b'"' {
                if i + 1 < caret && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_str = false;
            }
            i += 1;
            continue;
        }
        if in_quote {
            if b == b'\'' {
                if i + 1 < caret && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if bracket_depth > 0 {
            if b == b'\''
                && i + 1 < caret
                && matches!(bytes[i + 1], b'\'' | b'[' | b']' | b'#' | b'@')
            {
                i += 2;
                continue;
            }
            if b == b'[' {
                bracket_depth += 1;
            } else if b == b']' {
                bracket_depth -= 1;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'\'' => in_quote = true,
            b'[' => bracket_depth += 1,
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b'(' if brace_depth == 0 => stack.push((i, 0)),
            b')' if brace_depth == 0 => {
                let _ = stack.pop();
            }
            b',' if brace_depth == 0 => {
                if let Some(top) = stack.last_mut() {
                    top.1 += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    // 从最内层向上找最近一个带合法函数名的左括号（跳过纯分组括号 `(a+b)`）
    for &(open, arg_idx) in stack.iter().rev() {
        let mut start = open;
        while start > 0 {
            let Some(ch) = buf[..start].chars().next_back() else { break };
            if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' {
                start -= ch.len_utf8();
            } else {
                break;
            }
        }
        if start == open {
            continue;
        }
        let name = buf[start..open].to_ascii_uppercase();
        if sheetcore::formula::fncat::is_catalog_function(&name) {
            return Some((open, name, arg_idx));
        }
    }
    None
}

/// 当前光标所在最内层未闭合函数的左括号字节偏移（供 `smart::formula_arg_char_span` 使用）。
pub(super) fn formula_open_paren_at(buf: &str, caret_chars: usize) -> Option<usize> {
    formula_open_call_at(buf, caret_chars).map(|(open, _, _)| open)
}

/// 当前光标位置最内层未闭合函数的签名与当前参数索引。
fn formula_open_signature_at(buf: &str, caret_chars: usize) -> Option<(String, usize)> {
    formula_open_call_at(buf, caret_chars).map(|(_, name, arg_idx)| (formula_signature(&name), arg_idx))
}

/// 函数名匹配分级：前缀 0、词内连续 1、子序列 2（如 VLO → VLOOKUP），不匹配返回 None。
fn func_match_tier(name: &str, token_upper: &str, prefix_only: bool) -> Option<u8> {
    if name.starts_with(token_upper) {
        return Some(0);
    }
    if prefix_only {
        return None;
    }
    if name.contains(token_upper) {
        return Some(1);
    }
    let mut it = name.chars();
    if token_upper.chars().all(|c| it.any(|n| n == c)) {
        return Some(2);
    }
    None
}

/// 根据光标位置与最近使用函数列表计算公式补全建议和参数提示。
/// - 支持单字母前缀即时提示（如 `=S` → `SUM`/`SUMIF`…，单字母仅做前缀匹配且紧跟 `:` 后不误弹）；
/// - 合法 A1 单元格引用（如 `=A2`/`=B2`/`=L1`）不触发子串/子序列误匹配，防止 Enter 误替换成 `ATAN2`/`BIN2DEC`/`LOG10`；
/// - 排序：匹配级别 → 完全匹配 → 最近使用 → 高频常用函数 → 名称更短 → 字典序。
pub(crate) fn formula_help_at_with_recent(
    buf: &str,
    caret_chars: usize,
    recent: &[String],
) -> Option<FormulaHelp> {
    if !buf.starts_with('=') {
        return None;
    }
    if let Some(hit) = FORMULA_HELP_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(idx) = cache
            .iter()
            .position(|(b, c, r, _)| b.as_str() == buf && *c == caret_chars && r.as_slice() == recent)
        {
            if idx + 1 != cache.len() {
                let entry = cache.remove(idx);
                cache.push(entry);
            }
            Some(cache.last().unwrap().3.clone())
        } else {
            None
        }
    }) {
        return hit;
    }

    let computed = compute_formula_help_at_with_recent(buf, caret_chars, recent);
    FORMULA_HELP_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= FORMULA_HELP_CACHE_CAP {
            cache.remove(0);
        }
        cache.push((
            buf.to_string(),
            caret_chars,
            recent.to_vec(),
            computed.clone(),
        ));
    });
    computed
}

fn compute_formula_help_at_with_recent(
    buf: &str,
    caret_chars: usize,
    recent: &[String],
) -> Option<FormulaHelp> {
    let mut out = FormulaHelp::default();
    if let Some((start, end, prev)) = formula_token_span_at(buf, caret_chars) {
        let caret = byte_index_of_char(buf, caret_chars);
        let token = &buf[start..caret];
        let token_len = token.chars().count();
        // 紧跟范围冒号 `:` 时（如 `=SUM(A:A)`、`=SUM(AA:AA)`、`=SUM(A:AB)`、`=SUM(A:XFD)`），
        // 1..=3 字母为合法整列标，不得触发函数补全；仅当长度 >= 4 且前缀匹配时放行（如 `A1:INDEX`、`A1:OFFSET`）。
        let after_colon = prev == Some(':');
        let suppress_after_colon = after_colon && token_len < 4;
        if token_len >= 1 && !suppress_after_colon {
            let up = token.to_ascii_uppercase();
            let token_is_a1 = references::is_a1_ref(&up);
            // A1 形态 token（如 A2/B2/D3/L1）仅当长度 >= 4 时允许前缀匹配（如 LOG1→LOG10、BIN2→BIN2DEC）
            if !(token_is_a1 && token_len < 4) {
                let prefix_only = token_len == 1 || token_is_a1 || after_colon;
                let recent_rank = |name: &str| -> usize {
                    recent
                        .iter()
                        .position(|r| r.eq_ignore_ascii_case(name))
                        .unwrap_or(usize::MAX)
                };
                let mut ranked: Vec<(u8, bool, usize, usize, usize, &'static str)> = Vec::new();
                for &f in sheetcore::formula::fncat::catalog_slice() {
                    if let Some(tier) = func_match_tier(f, &up, prefix_only) {
                        let not_exact = f != up;
                        ranked.push((
                            tier,
                            not_exact,
                            recent_rank(f),
                            common_function_rank(f),
                            f.len(),
                            f,
                        ));
                    }
                }
                ranked.sort_by(|a, b| {
                    a.0.cmp(&b.0)
                        .then(a.1.cmp(&b.1))
                        .then(a.2.cmp(&b.2))
                        .then(a.3.cmp(&b.3))
                        .then(a.4.cmp(&b.4))
                        .then(a.5.cmp(b.5))
                });
                for (_, _, _, _, _, f) in ranked.into_iter().take(MAX_SUGGESTIONS) {
                    out.suggestions
                        .push((f.to_string(), function_desc(f).to_string()));
                }
                if !out.suggestions.is_empty() {
                    out.start = start;
                    out.end = end;
                    out.token = token.to_string();
                    out.replaces_address = if caret == end {
                        token_is_a1
                    } else {
                        references::is_a1_ref(&buf[start..end])
                    };
                }
            }
        }
    }
    if let Some((sig, arg_idx)) = formula_open_signature_at(buf, caret_chars) {
        out.signature = Some(sig);
        out.active_arg = Some(arg_idx);
    }
    if out.suggestions.is_empty() && out.signature.is_none() {
        None
    } else {
        Some(out)
    }
}

#[allow(dead_code)]
pub(crate) fn formula_help_at(buf: &str, caret_chars: usize) -> Option<FormulaHelp> {
    formula_help_at_with_recent(buf, caret_chars, &[])
}

#[cfg(test)]
pub(crate) fn formula_help(buf: &str) -> Option<FormulaHelp> {
    formula_help_at(buf, buf.chars().count())
}

/// 候选列表的扩展键盘处理：↑↓/PageUp/PageDown 移动高亮，Tab/Enter 接受，Esc 仅关闭建议框。
pub(crate) fn formula_help_keys_ext(
    ctx: &egui::Context,
    help: &FormulaHelp,
    selected: &mut usize,
) -> FormulaHelpKeyOutcome {
    ordered_help_keys(ctx, help, selected, false)
}

pub(crate) fn editor_help_keys(
    ctx: &egui::Context,
    help: &FormulaHelp,
    ed: &mut EditState,
) -> FormulaHelpKeyOutcome {
    let explicit = ed.help_navigated_at.as_ref().is_some_and(|(b, c)| *c == ed.caret && *b == ed.buf);
    let result = ordered_help_keys(ctx, help, &mut ed.complete_idx, explicit);
    if matches!(result, FormulaHelpKeyOutcome::Navigated) {
        ed.help_navigated_at = Some((ed.buf.clone(), ed.caret));
    }
    result
}

fn ordered_help_keys(
    ctx: &egui::Context,
    help: &FormulaHelp,
    selected: &mut usize,
    explicit: bool,
) -> FormulaHelpKeyOutcome {
    let len = help.suggestions.len();
    if len == 0 {
        return FormulaHelpKeyOutcome::None;
    }
    *selected = (*selected).min(len - 1);
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        return FormulaHelpKeyOutcome::Dismissed;
    }
    let up = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp));
    let down = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown));
    let page_up = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::PageUp));
    let page_down = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::PageDown));
    let mut navigated = false;
    if up {
        *selected = if *selected == 0 { len - 1 } else { *selected - 1 };
        navigated = true;
    }
    if down {
        *selected = (*selected + 1) % len;
        navigated = true;
    }
    if page_up {
        *selected = selected.saturating_sub(7);
        navigated = true;
    }
    if page_down {
        *selected = (*selected + 7).min(len - 1);
        navigated = true;
    }
    let accept = ctx.input_mut(|i| {
        i.consume_key(egui::Modifiers::NONE, egui::Key::Tab)
            || ((explicit || navigated || !help.replaces_address)
                && i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
    });
    if accept {
        FormulaHelpKeyOutcome::Accept(*selected)
    } else if navigated {
        FormulaHelpKeyOutcome::Navigated
    } else {
        FormulaHelpKeyOutcome::None
    }
}

/// 候选列表的键盘选择（兼容旧签名）：↑↓ 改变高亮，Enter/Tab 接受；返回要接受的索引。
#[allow(dead_code)]
pub(crate) fn formula_help_keys(
    ctx: &egui::Context,
    help: &FormulaHelp,
    selected: &mut usize,
) -> Option<usize> {
    match formula_help_keys_ext(ctx, help, selected) {
        FormulaHelpKeyOutcome::Accept(idx) => Some(idx),
        _ => None,
    }
}

/// 向导里的「帮助」链接：Excel 自己也是跳官方文档
pub(crate) fn help_url(name: &str) -> String {
    format!(
        "https://support.microsoft.com/zh-cn/search/results?query={}%20%E5%87%BD%E6%95%B0",
        name
    )
}

/// 接受补全建议并智能补全括号：
/// - 后面已有 `(`：仅替换函数名，光标落到 `(` 之后（不重复插入 `(`）；
/// - 严格无参函数（`TODAY`/`NOW`/`PI`/`RAND`/`TRUE`/`FALSE`/`NA`）：补成 `NAME()`（复用已有 `()`），光标落到 `)` 之后；
/// - 带参函数：若后续为空/空白/分隔符/运算符，补成 `NAME()` 且光标落到括号内部 `(|)`；若紧接操作数（如 `$A$1`）则补成 `NAME(` 方便包裹。
pub(crate) fn apply_formula_pick(ed: &mut EditState, help: &FormulaHelp, idx: usize) {
    let Some(name) = help.selected(idx).map(str::to_string) else {
        return;
    };
    let end = help.end.max(help.start).min(ed.buf.len());
    if ed.buf.len() < help.start {
        return;
    }
    if debug_flags::formula_log() {
        eprintln!(
            "[formula] pick idx={} start={} end={} token={:?} name={:?} before={:?}",
            idx, help.start, end, help.token, name, ed.buf
        );
    }
    let rest = &ed.buf[end..];
    let already_has_paren = rest.starts_with('(');
    let prefix_chars = ed.buf[..help.start].chars().count();
    let name_chars = name.chars().count();

    let (insert, caret_offset_after_start) = if fn_is_zero_arg(&name) {
        if rest.starts_with("()") {
            (name.clone(), name_chars + 2)
        } else if already_has_paren {
            (name.clone(), name_chars + 1)
        } else {
            (format!("{name}()"), name_chars + 2)
        }
    } else if already_has_paren {
        (name.clone(), name_chars + 1)
    } else if smart::should_auto_close_after(rest.chars().next()) {
        (format!("{name}()"), name_chars + 1)
    } else {
        (format!("{name}("), name_chars + 1)
    };

    ed.buf.replace_range(help.start..end, &insert);
    let new_caret = prefix_chars + caret_offset_after_start;
    ed.caret = new_caret.min(ed.buf.chars().count());
    ed.caret_override = Some(ed.caret);
    ed.focus_requested = true;
    ed.complete_idx = 0;
}

/// 计算参数提示条（`draw_formula_help`）中当前 `arg_idx` 应高亮的签名片段索引。
/// 正确处理成对重复的可变长参数（如 `SUMIFS`/`COUNTIFS`/`AVERAGEIFS`/`MAXIFS`/`MINIFS`/
/// `IFS`/`SWITCH`/`LET`/`SORTBY`/`GETPIVOTDATA`）以及中置省略号签名（如 `LET`/`MAP`/`LAMBDA`）。
pub(crate) fn active_signature_part_index(sig: &str, arg_idx: usize) -> Option<usize> {
    let (open, close) = (sig.find('(')?, sig.rfind(')')?);
    if close <= open {
        return None;
    }
    let fn_name = sig[..open].trim();
    let inner = &sig[open + 1..close];
    if inner.is_empty() {
        return None;
    }
    let parts: Vec<&str> = inner.split(',').collect();
    let is_ellipsis_only = |p: &str| {
        p.trim_matches(|c: char| matches!(c, '[' | ']' | '…' | ' '))
            .is_empty()
    };
    let repeat_at = parts
        .iter()
        .position(|p| is_ellipsis_only(p))
        .or_else(|| parts.iter().any(|p| p.contains('…')).then_some(parts.len()));
    match repeat_at {
        None => (arg_idx < parts.len()).then_some(arg_idx),
        Some(ep) => {
            if arg_idx < ep {
                Some(arg_idx)
            } else if ep == 0 {
                None
            } else {
                let step = fn_variadic_step(fn_name);
                let group_len = step.min(ep);
                let group_start = ep - group_len;
                Some(group_start + (arg_idx - ep) % group_len)
            }
        }
    }
}

/// 判断公式字符串在 `caret`（字符下标）处是否刚位于 `=` 或运算符/分隔符之后，按方向键可进入「点选引用」模式。
pub(crate) fn formula_expects_ref_at_caret(buf: &str, caret: usize) -> bool {
    if !buf.starts_with('=') {
        return false;
    }
    let bpos = byte_index_of_char(buf, caret);
    if is_inside_string_literal(buf, bpos) {
        return false;
    }
    let trimmed = buf[..bpos].trim_end();
    matches!(
        trimmed.chars().last(),
        Some('=' | '+' | '-' | '*' | '/' | '^' | '&' | '(' | ',' | ';' | ':' | '<' | '>')
    )
}

/// 判断公式字符串在 `caret`（字符下标）右侧是否允许紧跟新插入的单元格引用，
/// 避免光标偶然落在 `=IF(A1>0,|SUM(...),0)` 逗号后、标识符前时拼出 `D5SUM(...)` 这类语法错误。
pub(crate) fn formula_allows_ref_before_suffix(buf: &str, caret: usize) -> bool {
    let bpos = byte_index_of_char(buf, caret);
    if is_inside_quoted_or_bracket(buf, bpos) {
        return false;
    }
    let rest = buf[bpos..].trim_start();
    match rest.chars().next() {
        None => true,
        Some(')' | ',' | ';' | '+' | '-' | '*' | '/' | '^' | '&' | '=' | '<' | '>' | ':' | '%') => {
            true
        }
        Some(_) => false,
    }
}

/// 判断编辑公式时鼠标点击单元格或行列标是否应插入/替换引用（对齐 Excel 行为）：
/// - 处于本轮点选引用态（`pick_span` 有效且光标仍在引用末尾）时允许继续点选替换/扩选/Ctrl+追加；
/// - 存在有效文本选区（非 Ctrl 点击）时，仅替换完整引用、完整端点或左右允许接引用的选区；
/// - 否则仅当光标左侧期待引用且右侧允许接引用时才点选引用；其余情况（如完整公式末尾、数字/文本/右括号后、字符串内或紧邻既有标识符前）
///   一律提交编辑并把焦点与选区转移至被点击单元格。
pub(crate) fn formula_accepts_mouse_ref_pick(
    buf: &str,
    caret: usize,
    text_selection: Option<(usize, usize)>,
    pick_span: Option<(usize, usize)>,
    ctrl: bool,
) -> bool {
    mouse_ref_pick_span(buf, caret, text_selection, pick_span, ctrl).is_some()
}

/// 点击准入与实际替换共用字符区间。空区间表示在光标处插入。
pub(crate) fn mouse_ref_pick_span(
    buf: &str,
    caret: usize,
    text_selection: Option<(usize, usize)>,
    pick_span: Option<(usize, usize)>,
    ctrl: bool,
) -> Option<(usize, usize)> {
    if !buf.starts_with('=') {
        return None;
    }
    let char_len = buf.chars().count();
    let caret = caret.min(char_len);

    if let Some((s, e)) = (!ctrl)
        .then_some(text_selection)
        .flatten()
        .filter(|&(s, e)| s < e && e <= char_len && (caret == s || caret == e))
    {
        // 表名、结构化引用、字符串内的类似坐标不能单独取代。
        if s == 0
            || is_inside_quoted_or_bracket(buf, byte_index_of_char(buf, s))
            || is_inside_quoted_or_bracket(buf, byte_index_of_char(buf, e))
        {
            return None;
        }
        // 显式选中 A1 时，保留 Sheet!、@ 和 #。只选 B8 中的 B 不能拼出 D88。
        let slot = formula_expects_ref_at_caret(buf, s) && formula_allows_ref_before_suffix(buf, e);
        return (slot || references::selected_reference(buf, (s, e)).is_some()).then_some((s, e));
    }

    if let Some((s, e)) = pick_span
        && s < e
        && e <= char_len
        && caret == e
    {
        return Some((s, e));
    }

    (formula_expects_ref_at_caret(buf, caret) && formula_allows_ref_before_suffix(buf, caret))
        .then_some((caret, caret))
}

/// 扫描从 `open`（`(` 字节偏移）开始的函数参数列表，返回 `(args, close_paren_byte_opt)`；
/// 正确跳过 `"..."`、`'...'`、`{...}` 与 `[...]` 内部的逗号与括号。
pub(crate) fn split_call_args_from_open(s: &str, open: usize) -> (Vec<String>, Option<usize>) {
    let bytes = s.as_bytes();
    let mut i = open + 1;
    let mut depth = 1i32;
    let mut brace = 0i32;
    let mut bracket = 0i32;
    let mut in_str = false;
    let mut in_quote = false;
    let mut arg_start = i;
    let mut args = Vec::new();
    let mut close_pos = None;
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
        if in_quote {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if bracket > 0 {
            if b == b'\''
                && i + 1 < bytes.len()
                && matches!(bytes[i + 1], b'\'' | b'[' | b']' | b'#' | b'@')
            {
                i += 2;
                continue;
            }
            if b == b'[' {
                bracket += 1;
            } else if b == b']' {
                bracket -= 1;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'\'' => in_quote = true,
            b'[' => bracket += 1,
            b'{' => brace += 1,
            b'}' => brace = (brace - 1).max(0),
            b'(' if brace == 0 => depth += 1,
            b')' if brace == 0 => {
                depth -= 1;
                if depth == 0 {
                    args.push(s[arg_start..i].trim().to_string());
                    close_pos = Some(i);
                    break;
                }
            }
            b',' if depth == 1 && brace == 0 => {
                args.push(s[arg_start..i].trim().to_string());
                arg_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if close_pos.is_none() {
        let tail = s[arg_start..].trim();
        if !tail.is_empty() || !args.is_empty() {
            args.push(tail.to_string());
        }
    }
    if args.len() == 1 && args[0].is_empty() {
        args.clear();
    }
    (args, close_pos)
}

/// 解析外层公式调用 `=FUNC(arg1, arg2, ...)` 用于函数向导回填（正确跳过双引号、单引号、数组花括号与结构化方括号）。
pub(crate) fn parse_outer_formula_call(raw: &str) -> Option<(String, Vec<String>)> {
    let t = raw.trim();
    let body = t.strip_prefix('=')?.trim();
    let open = body.find('(')?;
    let name = body[..open].trim().to_ascii_uppercase();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
    {
        return None;
    }
    if !sheetcore::formula::fncat::is_catalog_function(&name) {
        return None;
    }
    let (args, close_pos) = split_call_args_from_open(body, open);
    if let Some(cp) = close_pos {
        // 确保外层是单一函数调用而非 `=SUM(A1)+SUM(B1)`
        if !body[cp + 1..].trim().is_empty() {
            return None;
        }
    }
    Some((name, args))
}

/// 在编辑态打开 `fx` 时定位要替换的函数调用字符区间 `(start_char, end_char, name, args)`：
/// 优先匹配光标所在的最内层函数调用区间（不含前导 `=`），若光标落在外层公式之外（如 `=` 前）
/// 则回退到整条外层公式（含前导 `=`），以便确定后原地替换而不重复拼接。
pub(crate) fn parse_formula_call_at_caret(
    raw: &str,
    caret_chars: usize,
) -> Option<(usize, usize, String, Vec<String>)> {
    if !raw.trim_start().starts_with('=') {
        return None;
    }
    let caret = byte_index_of_char(raw, caret_chars);
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    let mut in_quote = false;
    let mut brace = 0usize;
    let mut bracket = 0usize;
    let mut best: Option<(usize, usize, String, Vec<String>)> = None;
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
        if in_quote {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if bracket > 0 {
            if b == b'\''
                && i + 1 < bytes.len()
                && matches!(bytes[i + 1], b'\'' | b'[' | b']' | b'#' | b'@')
            {
                i += 2;
                continue;
            }
            if b == b'[' {
                bracket += 1;
            } else if b == b']' {
                bracket -= 1;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'\'' => in_quote = true,
            b'[' => bracket += 1,
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'(' if brace == 0 => {
                let mut ns = i;
                while ns > 0 {
                    let Some(ch) = raw[..ns].chars().next_back() else { break };
                    if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' {
                        ns -= ch.len_utf8();
                    } else {
                        break;
                    }
                }
                if ns < i {
                    let name = raw[ns..i].to_ascii_uppercase();
                    if sheetcore::formula::fncat::is_catalog_function(&name) {
                        let (args, close_pos) = split_call_args_from_open(raw, i);
                        let end_b = close_pos.map(|cp| cp + 1).unwrap_or(raw.len());
                        if caret >= ns && caret <= end_b {
                            let s_ch = raw[..ns].chars().count();
                            let e_ch = raw[..end_b].chars().count();
                            let replace = match &best {
                                None => true,
                                Some((bs, be, _, _)) => (e_ch - s_ch) <= (be - bs),
                            };
                            if replace {
                                best = Some((s_ch, e_ch, name, args));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    if best.is_some() {
        return best;
    }
    parse_outer_formula_call(raw).map(|(name, args)| (0, raw.chars().count(), name, args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_char_triggers_and_ranks_common_and_recent_functions() {
        let h_s = formula_help("=S").expect("=S 应立即弹出常用函数建议");
        assert_eq!(h_s.suggestions.first().map(|(n, _)| n.as_str()), Some("SUM"));
        assert_eq!(h_s.token(), "S");
        assert_eq!(h_s.token_span(), (1, 2));

        let recent = vec!["SUBTOTAL".to_string()];
        let h_rec = formula_help_at_with_recent("=S", 2, &recent).unwrap();
        assert_eq!(h_rec.suggestions.first().map(|(n, _)| n.as_str()), Some("SUBTOTAL"));

        // Exact match always outranks recent prefix matches
        let h_exact = formula_help_at_with_recent("=SUM", 4, &["SUMIF".to_string()]).unwrap();
        assert_eq!(h_exact.suggestions.first().map(|(n, _)| n.as_str()), Some("SUM"));

        // Range tail after ':' should not flash single-char popup
        let h_colon = formula_help("=SUM(A1:B").expect("应保留 SUM 签名");
        assert!(h_colon.suggestions.is_empty());
        assert!(h_colon.signature.is_some());
    }

    #[test]
    fn a1_cell_refs_never_trigger_false_subsequence_suggestions() {
        for cell_formula in ["=A1", "=A2", "=B2", "=D3", "=L1", "=C10"] {
            assert!(
                formula_help(cell_formula).is_none(),
                "{cell_formula} 不应误触发函数补全"
            );
        }
        // 4+ char prefix matches like LOG1 -> LOG10 still work
        let h_log1 = formula_help("=LOG1").expect("=LOG1 应匹配 LOG10");
        assert!(h_log1.suggestions.iter().any(|(n, _)| n == "LOG10"));
    }

    #[test]
    fn whole_column_ranges_after_colon_never_trigger_false_autocomplete() {
        for range_formula in [
            "=SUM(A:A",
            "=SUM(AA:AA",
            "=SUM(A:AB",
            "=SUM(A1:B",
            "=SUM(A1:AB",
            "=SUM(A:XFD",
        ] {
            let h = formula_help(range_formula).expect("应保留 SUM 参数签名");
            assert!(
                h.suggestions.is_empty(),
                "{range_formula} 冒号后列标不应误触发函数建议: {:?}",
                h.suggestions
            );
            assert!(h.signature.is_some());
        }
        // Legitimate 4+ char reference-returning functions after ':' still autocomplete via prefix
        let h_idx = formula_help("=SUM(A1:INDE").expect("应提示 INDEX");
        assert!(h_idx.suggestions.iter().any(|(n, _)| n == "INDEX"));
        let h_off = formula_help("=SUM(A1:OFFS").expect("应提示 OFFSET");
        assert!(h_off.suggestions.iter().any(|(n, _)| n == "OFFSET"));
    }

    #[test]
    fn apply_formula_pick_smart_parens_zero_arg_nested_and_wrap() {
        // Standard arg function -> =SUM(|)
        let help = formula_help("=SU").unwrap();
        let sum_idx = help.suggestions.iter().position(|(n, _)| n == "SUM").unwrap();
        let mut ed = EditState::new("=SU".into());
        apply_formula_pick(&mut ed, &help, sum_idx);
        assert_eq!(ed.buf, "=SUM()");
        assert_eq!(ed.caret, 5);
        assert_eq!(ed.caret_override, Some(5));
        assert!(ed.focus_requested);
        assert!(formula_help_at(&ed.buf, ed.caret).and_then(|h| h.signature).is_some());
        assert!(formula_expects_ref_at_caret(&ed.buf, ed.caret));

        // Zero-arg function -> =TODAY()|
        assert!(fn_is_zero_arg("TODAY"));
        assert!(fn_is_zero_arg("NOW"));
        assert!(!fn_is_zero_arg("SUM"));
        assert!(!fn_is_zero_arg("ROW"));
        let h_to = formula_help("=TO").unwrap();
        let today_idx = h_to.suggestions.iter().position(|(n, _)| n == "TODAY").unwrap();
        let mut ed_to = EditState::new("=TO".into());
        apply_formula_pick(&mut ed_to, &h_to, today_idx);
        assert_eq!(ed_to.buf, "=TODAY()");
        assert_eq!(ed_to.caret, 8);

        // Nested inside outer function -> =IF(SUM(|))
        let mut ed_nest = EditState::new("=IF(SU)".into());
        ed_nest.caret = 6;
        let h_nest = formula_help_at(&ed_nest.buf, ed_nest.caret).unwrap();
        let sum_i = h_nest.suggestions.iter().position(|(n, _)| n == "SUM").unwrap();
        apply_formula_pick(&mut ed_nest, &h_nest, sum_i);
        assert_eq!(ed_nest.buf, "=IF(SUM())");
        assert_eq!(ed_nest.caret, 8);

        // Mid-formula before binary operator -> =SUM(|)+B1
        let mut ed_mid = EditState::new("=SU+B1".into());
        ed_mid.caret = 3;
        let h_mid = formula_help_at(&ed_mid.buf, ed_mid.caret).unwrap();
        let sum_m = h_mid.suggestions.iter().position(|(n, _)| n == "SUM").unwrap();
        apply_formula_pick(&mut ed_mid, &h_mid, sum_m);
        assert_eq!(ed_mid.buf, "=SUM()+B1");
        assert_eq!(ed_mid.caret, 5);

        // Already followed by '(' -> do not duplicate '('
        let mut ed_exist = EditState::new("=SU(A1:A5)".into());
        ed_exist.caret = 3;
        let h_ex = formula_help_at(&ed_exist.buf, ed_exist.caret).unwrap();
        let sum_e = h_ex.suggestions.iter().position(|(n, _)| n == "SUM").unwrap();
        apply_formula_pick(&mut ed_exist, &h_ex, sum_e);
        assert_eq!(ed_exist.buf, "=SUM(A1:A5)");
        assert_eq!(ed_exist.caret, 5);

        // Wrapping immediately following operand '$A$1' -> insert only '('
        let mut ed_wrap = EditState::new("=SU$A$1".into());
        ed_wrap.caret = 3;
        let h_wr = formula_help_at(&ed_wrap.buf, ed_wrap.caret).unwrap();
        let sum_w = h_wr.suggestions.iter().position(|(n, _)| n == "SUM").unwrap();
        apply_formula_pick(&mut ed_wrap, &h_wr, sum_w);
        assert_eq!(ed_wrap.buf, "=SUM($A$1");
        assert_eq!(ed_wrap.caret, 5);
    }

    #[test]
    fn formula_help_keys_ext_handles_escape_dismiss_and_navigation() {
        let ctx = egui::Context::default();
        let help = formula_help("=SU").unwrap();
        let mut sel = 0usize;
        let _ = ctx.run(egui::RawInput::default(), |_| {});

        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(raw, |_| {});
        assert_eq!(
            formula_help_keys_ext(&ctx, &help, &mut sel),
            FormulaHelpKeyOutcome::Dismissed
        );
    }

    #[test]
    fn formula_mouse_ref_pick_matches_excel_caret_and_selection_rules() {
        // 合法引用槽位：等号/运算符/左括号/逗号后，且右侧允许接引用
        assert!(formula_accepts_mouse_ref_pick("=", 1, None, None, false));
        assert!(formula_accepts_mouse_ref_pick("=SUM(", 5, None, None, false));
        assert!(formula_accepts_mouse_ref_pick("=SUM()", 5, None, None, false));
        assert!(formula_accepts_mouse_ref_pick("=A1+", 4, None, None, false));
        assert!(formula_accepts_mouse_ref_pick("=IF(A1>0,)", 9, None, None, false));
        assert!(formula_accepts_mouse_ref_pick("=SUM(,B1)", 5, None, None, false));
        assert!(formula_accepts_mouse_ref_pick("=+B1", 1, None, None, false));

        // 完整公式末尾、数字/文本/右括号/标识符后、或光标紧邻既有标识符前：必须提交并转焦点
        assert!(!formula_accepts_mouse_ref_pick("=SUM(A1:A10)", 12, None, None, false));
        assert!(!formula_accepts_mouse_ref_pick("=A1+B1", 6, None, None, false));
        assert!(!formula_accepts_mouse_ref_pick("=A1+100", 7, None, None, false));
        assert!(!formula_accepts_mouse_ref_pick("=IF(A1>0,SUM(B1:B3),0)", 9, None, None, false));
        assert!(!formula_accepts_mouse_ref_pick("=SUM(A1:A10)", 5, None, None, false));
        assert!(!formula_accepts_mouse_ref_pick("=IF(A1=\"a=\",1,0)", 10, None, None, false));
        assert!(!formula_accepts_mouse_ref_pick("plain", 5, None, None, false));

        // 活跃点选态（pick_span 有效且光标在其末尾）：允许继续点击替换、Shift+点扩选、Ctrl+点追加
        assert!(formula_accepts_mouse_ref_pick("=SUM(A1)", 7, None, Some((5, 7)), false));
        assert!(formula_accepts_mouse_ref_pick("=SUM(A1)", 7, None, Some((5, 7)), true));
        // 光标已移离 pick_span 末尾则不再视为活跃点选态
        assert!(!formula_accepts_mouse_ref_pick("=SUM(A1)", 8, None, Some((5, 7)), false));

        // 文本选区：选中括号内引用 A1:B4 可点选替换；Ctrl+A 全选整条公式 (0..len) 必须转焦点而非毁掉公式
        assert!(formula_accepts_mouse_ref_pick("=SUM(A1:B4)", 10, Some((5, 10)), None, false));
        assert!(formula_accepts_mouse_ref_pick("=SUM(A1:B4)", 5, Some((5, 10)), None, false));
        assert!(!formula_accepts_mouse_ref_pick("=SUM(A1:B4)", 11, Some((0, 11)), None, false));
        assert!(!formula_accepts_mouse_ref_pick("=IF(A1=\"abc\",1,0)", 11, Some((8, 11)), None, false));

        // 选中整个引用可正向或反向改选，截断的引用不能退回到光标处或上一次的点选区间。
        for caret in [4, 6] {
            assert_eq!(
                mouse_ref_pick_span("=A1+B1", caret, Some((4, 6)), None, false),
                Some((4, 6))
            );
        }
        assert!(!formula_accepts_mouse_ref_pick("=A1+B1", 4, Some((4, 5)), None, false));
        assert!(!formula_accepts_mouse_ref_pick("=A1+B1", 6, Some((5, 6)), Some((4, 6)), false));
        assert_eq!(
            mouse_ref_pick_span("=SUM(A8:C8)", 10, None, Some((8, 10)), false),
            Some((8, 10))
        );
        for formula in ["=SUM(A1#)", "=@A1", "='财务 表'!A1+1", "=Sheet1!A1"] {
            let start = formula.split_once("A1").unwrap().0.chars().count();
            let end = start + 2;
            assert!(formula_accepts_mouse_ref_pick(formula, end, Some((start, end)), None, false));
            assert!(!formula_accepts_mouse_ref_pick(formula, end, Some((start + 1, end)), None, false));
            assert!(!formula_accepts_mouse_ref_pick(formula, end, None, None, false));
        }
        for formula in ["='成本-A1-表'!B2", "=SUM(Table1[成本-A1-金额])", "=\"成本-A1-金额\""] {
            let start = formula.split_once("A1").unwrap().0.chars().count();
            let end = start + 2;
            assert!(!formula_accepts_mouse_ref_pick(formula, end, Some((start, end)), None, false));
        }
        let quoted = "='成本-A1-表'!B2";
        let end = quoted.chars().count();
        assert!(formula_accepts_mouse_ref_pick(quoted, end, Some((1, end)), None, false));
        assert_eq!(
            references::replace_picked_reference("=SUM(A8:B8)", (5, 7), "D:D").0,
            "=SUM(D:D)"
        );
        assert_eq!(
            references::replace_picked_reference("=SUM('源 表'!A8:B8)", (14, 16), "'新 表'!C8").0,
            "=SUM('新 表'!A8:C8)"
        );
        for (formula, selection) in [
            ("=SUM(A8: B8)", (8, 11)),
            ("=SUM(A8 : B8)", (5, 7)),
            ("=SUM(A8:)", (8, 8)),
            ("=SUM(:B8)", (5, 5)),
        ] {
            assert_eq!(
                references::replace_picked_reference(formula, selection, "D:D"),
                ("=SUM(D:D)".into(), (5, 8)),
                "{formula}"
            );
        }
        assert_eq!(
            references::insert_reference_ctrl("=SUM(C8:B8)", 7, "D8").0,
            "=SUM(C8:B8,D8)"
        );
    }
}
