//! Function completion, argument hints and wizard helpers for formula editing.

pub(super) mod references;

use crate::{EditState, debug_flags, theme};
use eframe::egui;

/// 参数名来自函数签名：`SUM(number1,[number2],…)` → ["number1","number2（可选）"]。
/// 正确处理带方括号组与省略号的签名（如 `MAP(array1,[array2,…],lambda)`、`GETPIVOTDATA(data_field,pivot_table,[field,item]…)`）。
pub(super) fn fn_arg_names(name: &str) -> Vec<String> {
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

/// 判断函数是否接受可变长参数（签名含 `…`）。
pub(super) fn fn_is_variadic(name: &str) -> bool {
    let sig = formula_signature(name);
    let (Some(open), Some(close)) = (sig.find('('), sig.rfind(')')) else {
        return false;
    };
    let inner = sig[open + 1..close].trim();
    inner != "参数…" && inner.contains('…')
}

/// 可变长函数每追加一组参数的步长（成对条件函数为 2，其余为 1）。
pub(super) fn fn_variadic_step(name: &str) -> usize {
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
pub(super) fn fn_arg_labels_for(name: &str, count: usize) -> Vec<String> {
    let mut labels = fn_arg_names(name);
    if labels.is_empty() || count <= labels.len() {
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
pub(super) fn fn_arg_plain(label: &str) -> &str {
    label.trim_end_matches("（可选）")
}

/// 用向导里的参数拼出公式；一个参数都没填时给出 `=SUM()`（光标停在括号里）。
pub(super) fn fn_formula_from_args(name: &str, args: &[String]) -> String {
    let used = args
        .iter()
        .rposition(|a| !a.trim().is_empty())
        .map(|i| i + 1)
        .unwrap_or(0);
    let inner = args[..used]
        .iter()
        .map(|a| a.trim().to_string())
        .collect::<Vec<_>>()
        .join(",");
    format!("={name}({inner})")
}

/// 公式自动补全/参数提示。`start..end` 是光标所在标识符在缓冲里的字节区间。
#[derive(Clone, Default)]
pub(super) struct FormulaHelp {
    start: usize,
    end: usize,
    token: String,
    pub(super) suggestions: Vec<(String, String)>,
    pub(super) signature: Option<String>,
    /// 当前光标位于最内层未闭合函数的第几个参数（0 起）；用于参数提示加粗高亮。
    pub(super) active_arg: Option<usize>,
}

impl FormulaHelp {
    fn selected(&self, idx: usize) -> Option<&str> {
        self.suggestions.get(idx.min(self.suggestions.len().saturating_sub(1))).map(|x| x.0.as_str())
    }
}

/// 将字符下标安全转换为 UTF-8 字节偏移。
pub(super) fn byte_index_of_char(s: &str, char_idx: usize) -> usize {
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
    let limit = byte_pos.min(buf.len());
    let bytes = buf.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    while i < limit {
        if bytes[i] == b'"' {
            if in_str && i + 1 < limit && bytes[i + 1] == b'"' {
                i += 2;
                continue;
            }
            in_str = !in_str;
        }
        i += 1;
    }
    in_str
}

/// 判断字节位置 `byte_pos` 是否落在双引号字符串、单引号工作表名或 `[...]` 结构化引用内部。
fn is_inside_quoted_or_bracket(buf: &str, byte_pos: usize) -> bool {
    let limit = byte_pos.min(buf.len());
    let bytes = buf.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    let mut in_quote = false;
    let mut bracket = 0usize;
    while i < limit {
        let b = bytes[i];
        if in_str {
            if b == b'"' {
                if i + 1 < limit && bytes[i + 1] == b'"' {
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
                if i + 1 < limit && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if bracket > 0 {
            if b == b'\'' && i + 1 < limit && matches!(bytes[i + 1], b'\'' | b'[' | b']' | b'#' | b'@') {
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
            _ => {}
        }
        i += 1;
    }
    in_str || in_quote || bracket > 0
}

pub(super) fn formula_signature(name: &str) -> String {
    sheetcore::formula::fncat::signature(name)
}

pub(super) fn function_desc(name: &str) -> &'static str {
    sheetcore::formula::fncat::description(name)
}

/// 取 `=` 后位于 `caret_chars` 处正在输入的函数名前缀字节区间 `(start, end)`；
/// 跳过双引号字符串、单引号表名与 `[...]` 结构化引用，数字开头或前导非运算符/分隔符返回 None。
fn formula_token_span_at(buf: &str, caret_chars: usize) -> Option<(usize, usize)> {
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
    let token = &buf[start..caret];
    if token.chars().next()?.is_ascii_digit() {
        return None;
    }
    let prev = buf[..start].chars().last();
    let ok = matches!(
        prev,
        None | Some('=') | Some('(') | Some(',') | Some('+') | Some('-') | Some('*')
            | Some('/') | Some('^') | Some('&') | Some('<') | Some('>') | Some(':')
            | Some(';') | Some('{') | Some(' ')
    );
    if !ok {
        return None;
    }
    Some((start, end))
}

/// 当前光标位置最内层未闭合函数的签名与当前参数索引（跳过 `"..."` 字符串、`'...'` 表名、`{...}` 数组常量与 `[...]` 结构化引用）。
fn formula_open_signature_at(buf: &str, caret_chars: usize) -> Option<(String, usize)> {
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
            if b == b'\'' && i + 1 < caret && matches!(bytes[i + 1], b'\'' | b'[' | b']' | b'#' | b'@') {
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
            return Some((formula_signature(&name), arg_idx));
        }
    }
    None
}

/// 函数名匹配分级：前缀 0、词内连续 1、子序列 2（如 VLO → VLOOKUP），不匹配返回 None
fn func_match_tier(name: &str, token_upper: &str) -> Option<u8> {
    if name.starts_with(token_upper) {
        return Some(0);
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

pub(super) fn formula_help_at(buf: &str, caret_chars: usize) -> Option<FormulaHelp> {
    let mut out = FormulaHelp::default();
    if let Some((start, end)) = formula_token_span_at(buf, caret_chars) {
        let caret = byte_index_of_char(buf, caret_chars);
        let token = &buf[start..caret];
        if token.chars().count() >= 2 {
            let up = token.to_ascii_uppercase();
            let mut ranked: Vec<(u8, &'static str)> = Vec::new();
            for f in sheetcore::formula::fncat::catalog() {
                if let Some(tier) = func_match_tier(f, &up) {
                    ranked.push((tier, f));
                }
            }
            // 0=前缀，1=词内连续，2=子序列；同级按长度、再按字典序
            ranked.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then(a.1.len().cmp(&b.1.len()))
                    .then(a.1.cmp(b.1))
            });
            for (_, f) in ranked {
                out.suggestions.push((f.to_string(), function_desc(f).to_string()));
            }
            out.suggestions.truncate(8);
            out.start = start;
            out.end = end;
            out.token = token.to_string();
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

#[cfg(test)]
pub(super) fn formula_help(buf: &str) -> Option<FormulaHelp> {
    formula_help_at(buf, buf.chars().count())
}

/// 候选列表的键盘选择：↑↓ 改变高亮，Enter/Tab 接受；返回要接受的索引。
pub(super) fn formula_help_keys(
    ctx: &egui::Context,
    help: &FormulaHelp,
    selected: &mut usize,
) -> Option<usize> {
    if help.suggestions.is_empty() {
        return None;
    }
    *selected = (*selected).min(help.suggestions.len().saturating_sub(1));
    let up = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp));
    let down = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown));
    if up {
        *selected = if *selected == 0 {
            help.suggestions.len() - 1
        } else {
            *selected - 1
        };
    }
    if down {
        *selected = (*selected + 1) % help.suggestions.len();
    }
    let accept = ctx.input_mut(|i| {
        i.consume_key(egui::Modifiers::NONE, egui::Key::Tab)
            || i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
    });
    accept.then_some(*selected)
}

/// 向导里的「帮助」链接：Excel 自己也是跳官方文档
pub(super) fn help_url(name: &str) -> String {
    format!(
        "https://support.microsoft.com/zh-cn/search/results?query={}%20%E5%87%BD%E6%95%B0",
        name
    )
}

pub(super) fn apply_formula_pick(ed: &mut EditState, help: &FormulaHelp, idx: usize) {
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
    let already_has_paren = ed.buf[end..].starts_with('(');
    let insert = if already_has_paren {
        name.clone()
    } else {
        format!("{name}(")
    };
    ed.buf.replace_range(help.start..end, &insert);
    let new_caret = ed.buf[..help.start].chars().count()
        + insert.chars().count()
        + usize::from(already_has_paren);
    ed.caret = new_caret.min(ed.buf.chars().count());
    ed.caret_override = Some(ed.caret);
    ed.complete_idx = 0;
}

/// 在编辑框下方（放不下则上方）画候选/签名提示。
/// 计算参数提示条（`draw_formula_help`）中当前 `arg_idx` 应高亮的签名片段索引。
/// 正确处理成对重复的可变长参数（如 `SUMIFS`/`COUNTIFS`/`AVERAGEIFS`/`MAXIFS`/`MINIFS`/
/// `IFS`/`SWITCH`/`LET`/`SORTBY`/`GETPIVOTDATA`）以及中置省略号签名（如 `LET`/`MAP`/`LAMBDA`）。
pub(super) fn active_signature_part_index(sig: &str, arg_idx: usize) -> Option<usize> {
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

pub(super) fn draw_formula_help(
    ctx: &egui::Context,
    anchor: egui::Pos2,
    above: bool,
    help: &FormulaHelp,
    selected: usize,
) {
    let screen = ctx.screen_rect();
    let h = 22.0 * help.suggestions.len().min(8) as f32
        + if help.suggestions.is_empty() { 0.0 } else { 6.0 }
        + if help.signature.is_some() { 22.0 } else { 0.0 }
        + 8.0;
    let y = if above {
        (anchor.y - h - 2.0).max(screen.top() + 4.0)
    } else {
        anchor.y.min(screen.bottom() - h - 4.0)
    };
    egui::Area::new(egui::Id::new("formula_complete"))
        .fixed_pos(egui::pos2(anchor.x, y))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_min_width(250.0);
                ui.spacing_mut().item_spacing.y = 1.0;
                for (i, (name, desc)) in help.suggestions.iter().enumerate() {
                    let mut rich = egui::RichText::new(format!("{name}    {desc}")).size(11.5);
                    if i == selected {
                        rich = rich.background_color(egui::Color32::from_rgb(212, 228, 246));
                    }
                    ui.label(rich);
                }
                if let Some(sig) = &help.signature {
                    if !help.suggestions.is_empty() {
                        ui.separator();
                    }
                    let pal = theme::palette();
                    let normal_fmt = egui::TextFormat {
                        font_id: egui::FontId::proportional(11.0),
                        color: pal.text_muted,
                        ..Default::default()
                    };
                    let active_fmt = egui::TextFormat {
                        font_id: egui::FontId::proportional(11.5),
                        color: pal.accent,
                        ..Default::default()
                    };
                    let mut job = egui::text::LayoutJob::default();
                    if let (Some(arg_idx), Some(open), Some(close)) =
                        (help.active_arg, sig.find('('), sig.rfind(')'))
                    {
                        let inner = &sig[open + 1..close];
                        let parts: Vec<&str> = if inner.is_empty() {
                            Vec::new()
                        } else {
                            inner.split(',').collect()
                        };
                        let target_idx = active_signature_part_index(sig, arg_idx);
                        job.append(&sig[..=open], 0.0, normal_fmt.clone());
                        for (idx, p) in parts.iter().enumerate() {
                            if idx > 0 {
                                job.append(",", 0.0, normal_fmt.clone());
                            }
                            if target_idx == Some(idx) {
                                job.append(p, 0.0, active_fmt.clone());
                            } else {
                                job.append(p, 0.0, normal_fmt.clone());
                            }
                        }
                        job.append(&sig[close..], 0.0, normal_fmt);
                    } else {
                        job.append(sig, 0.0, normal_fmt);
                    }
                    ui.label(job);
                }
            });
        });
}

/// 判断公式字符串在 `caret`（字符下标）处是否刚位于 `=` 或运算符/分隔符之后，按方向键可进入「点选引用」模式。
pub(super) fn formula_expects_ref_at_caret(buf: &str, caret: usize) -> bool {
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

/// 扫描从 `open`（`(` 字节偏移）开始的函数参数列表，返回 `(args, close_paren_byte_opt)`；
/// 正确跳过 `"..."`、`'...'`、`{...}` 与 `[...]` 内部的逗号与括号。
fn split_call_args_from_open(s: &str, open: usize) -> (Vec<String>, Option<usize>) {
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
pub(super) fn parse_outer_formula_call(raw: &str) -> Option<(String, Vec<String>)> {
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
pub(super) fn parse_formula_call_at_caret(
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
