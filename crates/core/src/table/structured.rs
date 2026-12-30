//! 结构化引用的句法模板。求值和改名共用说明符、列名及其原文边界。
//! 缓存只存语法，表归属、行号和列位置都在调用时按当前工作簿确定。

use super::{
    Table, bracket_group, escape_ident, needs_outer_column_brackets, needs_structured_brackets,
    same_col_name,
};
use std::ops::Range;
use std::sync::Arc;

pub(super) struct Reference {
    pub start: usize,
    pub open: usize,
    pub end: usize,
    pub spec: Option<Spec>,
}

#[derive(Default)]
pub(super) struct Spec {
    pub this_row: bool,
    pub areas: [u8; 4], // 1 数据，2 表头，3 汇总，4 全表
    pub area_len: usize,
    columns: Vec<Column>,
    // 兼容未加内层括号的旧写法 T[Ratio 1:2]。是否有此同名列要到绑定时才能判断。
    colon_name: Option<Box<Column>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Form {
    Direct,
    Row,
    Bracketed,
}

struct Column {
    span: Range<usize>,
    // 和 same_col_name 一致，只折叠 ASCII 大小写。改写保留原文的大小写和转义。
    key: String,
    form: Form,
}

impl Column {
    // 仅在已分出 @、区域、区间和括号的列名叶子上解码一次。
    fn parse(start: usize, raw: &str, form: Form) -> Option<Self> {
        if raw.is_empty() || raw.starts_with(['@', '#']) {
            return None;
        }
        let mut key = String::with_capacity(raw.len());
        let mut chars = raw.chars();
        while let Some(c) = chars.next() {
            match c {
                '\'' => match chars.next()? {
                    escaped @ ('[' | ']' | '#' | '\'' | '@') => key.push(escaped),
                    _ => return None,
                },
                '[' | ']' => return None,
                _ => key.push(c.to_ascii_lowercase()),
            }
        }
        Some(Self {
            span: start..start + raw.len(),
            key,
            form,
        })
    }
}

/// 只分割未转义的顶层标点。偏移始终相对整条原公式的 UTF-8 字节。
fn parts(s: &str, mut start: usize, sep: char) -> impl Iterator<Item = (usize, &str)> {
    let mut depth = 0usize;
    let mut escaped = false;
    s.split(move |c| {
        if escaped {
            escaped = false;
        } else {
            match c {
                '\'' => escaped = true,
                '[' => depth += 1,
                ']' => depth = depth.saturating_sub(1),
                _ => return depth == 0 && c == sep,
            }
        }
        false
    })
    .map(move |raw| {
        let pos = start + raw.len() - raw.trim_start().len();
        start += raw.len() + sep.len_utf8();
        (pos, raw.trim())
    })
}

impl Spec {
    fn parse(body: &str, open: usize, end: usize) -> Option<Self> {
        let mut spec = Self::default();
        let inner = &body[open + 1..end - 1];
        if inner.trim().is_empty() {
            return Some(spec); // 显式 T[] 指数据区
        }
        for (mut pos, mut term) in parts(inner, open + 1, ',') {
            let row = term.starts_with('@');
            if row {
                spec.this_row = true;
                let trimmed = term[1..].trim_start();
                pos += term.len() - trimmed.len();
                term = trimmed;
                if term.is_empty() {
                    continue;
                }
            }
            let already_has_column = !spec.columns.is_empty();
            let mut endpoints = parts(term, pos, ':');
            let first = endpoints.next()?;
            let second = endpoints.next();
            if second.is_some_and(|(_, s)| s.is_empty())
                || first.1.is_empty()
                || endpoints.next().is_some()
            {
                // 多个冒号或缺端点不能解释为区间。沿用旧格式，仅接受完整同名列。
                if already_has_column {
                    return None;
                }
                let form = if row { Form::Row } else { Form::Direct };
                spec.columns = vec![Column::parse(pos, term, form)?];
                continue;
            }
            for (mut start, mut token) in [Some(first), second].into_iter().flatten() {
                let form = if token.starts_with('[') {
                    let (inner, len) = bracket_group(token)?;
                    if len != token.len() {
                        return None;
                    }
                    token = inner;
                    start += 1;
                    Form::Bracketed
                } else if row {
                    Form::Row
                } else {
                    Form::Direct
                };
                // 按原文识别说明符，不能把 '#Data 当作 #Data，反向也一样。
                if token.starts_with('#') {
                    if second.is_some() || row {
                        return None;
                    }
                    if token.eq_ignore_ascii_case("#This Row") {
                        spec.this_row = true;
                    } else {
                        let area = ["#Data", "#Headers", "#Totals", "#All"]
                            .iter()
                            .position(|s| token.eq_ignore_ascii_case(s))? as u8 + 1;
                        if !spec.areas.contains(&area) {
                            spec.areas[spec.area_len] = area;
                            spec.area_len += 1;
                        }
                    }
                } else {
                    if already_has_column {
                        return None;
                    }
                    if spec.columns.is_empty() {
                        spec.columns.reserve_exact(1 + usize::from(second.is_some()));
                    }
                    spec.columns.push(Column::parse(start, token, form)?);
                }
            }
            if second.is_some() {
                let [a, b] = spec.columns.as_slice() else {
                    return None;
                };
                if a.form != Form::Bracketed && b.form != Form::Bracketed {
                    let sep = &body[a.span.end..b.span.start];
                    spec.colon_name = Some(Box::new(Column {
                        span: a.span.start..b.span.end,
                        key: format!("{}{sep}{}", a.key, b.key),
                        form: a.form,
                    }));
                }
            }
        }
        if spec.this_row && spec.area_len > 0 {
            return None;
        }
        Some(spec)
    }

    fn columns(&self, has_header: impl FnOnce(&str) -> bool) -> &[Column] {
        if let Some(col) = self.colon_name.as_deref()
            && has_header(&col.key)
        {
            return std::slice::from_ref(col);
        }
        &self.columns
    }

    pub fn bounds(&self, headers: &[String], width: usize) -> Option<(usize, usize)> {
        let find = |col: &Column| headers.iter().position(|c| same_col_name(c, &col.key));
        match self.columns(|key| headers.iter().any(|s| same_col_name(s, key))) {
            [] => Some((0, width.saturating_sub(1))),
            [col] => find(col).map(|i| (i, i)),
            [first, last] => {
                let (a, b) = (find(first)?, find(last)?);
                Some((a.min(b), a.max(b)))
            }
            _ => None,
        }
    }
}

fn parse(body: &str) -> Vec<Reference> {
    let mut refs = Vec::new();
    let mut start = 0;
    // LAMBDA 的 [参数] 是声明，不能作为当前表的裸列改写。
    for decl in crate::lambda_optional::bracket_ranges(body)
        .into_iter()
        .chain(std::iter::once(body.len()..body.len()))
    {
        let text = &body[..decl.start];
        let bytes = text.as_bytes();
        let mut i = start;
        while i < bytes.len() {
            match bytes[i] {
                b'"' | b'\'' => {
                    i = crate::refs::quoted_end(bytes, i, bytes[i]);
                }
                b'[' => {
                    let Some((_, len)) = bracket_group(&text[i..]) else {
                        break; // 未闭合组不能再把其内部当成独立列引用
                    };
                    let end = i + len;
                    let prefix = text[start..i].trim_end_matches(|c: char| {
                        c.is_alphanumeric() || matches!(c, '_' | '.' | '\\')
                    });
                    let name_start = start + prefix.len();
                    let after = text[end..].trim_start();
                    let external = name_start == i
                        && after.chars().next().is_some_and(|ch| {
                            ch.is_alphabetic() || matches!(ch, '_' | '!' | '\'')
                        });
                    let empty_bare = name_start == i && text[i + 1..end - 1].trim().is_empty();
                    if !external && !empty_bare && !prefix.ends_with(']') {
                        refs.push(Reference {
                            start: name_start,
                            open: i,
                            end,
                            spec: Spec::parse(body, i, end),
                        });
                    }
                    i = end;
                }
                _ => i += 1,
            }
        }
        start = decl.end;
    }
    refs
}

/// Excel displays [@Amount] but reads [[#This Row],[Amount]] in both the worksheet
/// and the table definition. Use the same parsed spans as rename, so text, quoted
/// names, external books and escaped column headers stay untouched.
pub(crate) fn row_selectors(body: &str, storing: bool) -> Option<String> {
    if !body.contains(if storing { '@' } else { '#' }) || !body.contains('[') {
        return None;
    }
    let mut out = String::new();
    let mut copied = 0;
    for reference in template(body).iter() {
        let Some(spec) = &reference.spec else { continue };
        let inner = body[reference.open + 1..reference.end - 1].trim();
        if !spec.this_row || inner.starts_with('@') != storing {
            continue;
        }
        out.push_str(&body[copied..reference.open]);
        if storing && spec.columns.is_empty() {
            out.push_str("[#This Row]");
        } else {
            out.push_str(if storing { "[[#This Row]," } else { "[@" });
            for (i, col) in spec.columns.iter().enumerate() {
                if i > 0 {
                    out.push(':');
                }
                let bracket = storing || spec.columns.len() > 1 || needs_structured_brackets(&col.key);
                if bracket { out.push('['); }
                out.push_str(&body[col.span.clone()]);
                if bracket { out.push(']'); }
            }
            out.push(']');
        }
        copied = reference.end;
    }
    if copied == 0 {
        return None;
    }
    out.push_str(&body[copied..]);
    Some(out)
}

pub(super) fn template(body: &str) -> Arc<Vec<Reference>> {
    // 计算列常有成千上万份相同公式。长公式不驻留，命中时无需重新分词或解码。
    thread_local! {
        static CACHE: std::cell::RefCell<Vec<(String, Arc<Vec<Reference>>)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(pos) = cache.iter().position(|(k, _)| k == body) {
            if pos != 0 {
                cache.swap(0, pos);
            }
            return cache[0].1.clone();
        }
        let parsed = Arc::new(parse(body));
        if body.len() <= 2048 {
            if cache.len() >= 64 {
                cache.pop();
            }
            cache.insert(0, (body.to_string(), parsed.clone()));
        }
        parsed
    })
}

pub(super) struct ColumnRename<'a> {
    pub name: String,
    display: String,
    headers: std::collections::HashSet<String>,
    old: &'a str,
    new: &'a str,
    escaped: String,
    wrap_direct: bool,
    wrap_row: bool,
}

impl<'a> ColumnRename<'a> {
    pub fn new(table: &Table, old: &'a str, new: &'a str) -> Self {
        Self {
            name: table.name.clone(),
            display: table.display.clone(),
            // 只在改名开始时索引一次旧表头，工作表和并行扫描块共用。
            headers: table.columns.iter().map(|s| s.to_ascii_lowercase()).collect(),
            old,
            new,
            escaped: escape_ident(new),
            wrap_direct: needs_outer_column_brackets(new),
            wrap_row: needs_structured_brackets(new),
        }
    }

    pub fn rewrite(&self, body: &str, bare_inside: bool) -> String {
        if !body.contains('[') {
            return body.to_string();
        }
        let mut out = String::new();
        let mut copied = 0;
        for reference in template(body).iter() {
            let table = &body[reference.start..reference.open];
            let applies = if table.is_empty() {
                bare_inside
            } else {
                table.eq_ignore_ascii_case(&self.name) || table.eq_ignore_ascii_case(&self.display)
            };
            if !applies {
                continue;
            }
            let Some(spec) = &reference.spec else {
                continue;
            };
            let columns = spec.columns(|key| self.headers.contains(key));
            // 按旧表头先区分单列和区间。仅当端点改名或新表头将占用旧拼写时，
            // 把 A:B 写成 [A]:[B]，避免下次绑定把两个端点当作一列。
            let pin_range = if let [a, b] = columns {
                if !self.headers.contains(&a.key) || !self.headers.contains(&b.key) {
                    continue;
                }
                spec.colon_name.as_ref().is_some_and(|joined| {
                    same_col_name(&a.key, self.old)
                        || same_col_name(&b.key, self.old)
                        || same_col_name(&joined.key, self.new)
                })
            } else {
                false
            };
            for col in columns {
                let renamed = same_col_name(&col.key, self.old);
                if !renamed && !pin_range {
                    continue;
                }
                let wrap = pin_range || match col.form {
                    Form::Direct => self.wrap_direct,
                    Form::Row => self.wrap_row,
                    Form::Bracketed => false,
                };
                out.push_str(&body[copied..col.span.start]);
                if wrap {
                    out.push('[');
                }
                if renamed {
                    out.push_str(&self.escaped);
                } else {
                    out.push_str(&body[col.span.clone()]);
                }
                if wrap {
                    out.push(']');
                }
                copied = col.span.end;
            }
        }
        out.push_str(&body[copied..]);
        out
    }
}
