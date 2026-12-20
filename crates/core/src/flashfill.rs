//! 快速填充（Flash Fill）：基于程序合成（多列子串/词法单元/定界锚点/格式变换 DAG）
//! 与高置信度语义规则，从目标列已有示例反推通用变换程序，再套用到其余行。
//!
//! 核心能力（对齐 WPS / Excel `Ctrl+E`）：
//! - 感知单元格真实显示文本（日期、百分比、千分位货币等不再退化为内部序列号）；
//! - 常见分隔符前后 / 最后一段 / 第 N 段 / 成对括号 / 字符替换与移除；
//! - 通用多段程序合成：支持身份证提生日（`110101199005123456` → `1990-05-12`）、
//!   手机号/银行卡分段与脱敏（`13812345678` → `138-1234-5678` / `138****5678`）、
//!   中文地址区县提取（`北京市朝阳区...` → `朝阳区`）、中英数混合拆分（含小数提取）、
//!   姓名倒序与首字母缩写（`Doe, John` → `J. Doe`）、日期零补齐/去零重排（`2025/3/5` → `2025-03-05`）、
//!   多列子串自由组合（`A="张三", B="13812345678"` → `张(5678)`）；
//! - 多示例精确交集与连续性偏好（单示例优先语义锚点，多示例自动消歧并支持二次修正重填）；
//! - 智能表头识别（空白表头行不被误填）与数值/日期类型保留。

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use crate::input_parse::parse_cell_input;
use crate::model::{Cell, DateSystem, Sheet, Value, Workbook};
use crate::style::{format_cell_value_display, is_date_format, StyleTable};

mod contexts;
pub use contexts::ContextRule;
mod ranked;
#[cfg(test)]
mod ranked_tests;
pub use ranked::Field;
use ranked::infer_ranked_candidates;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TemplatePart {
    Literal(String),
    Col(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TokenClass {
    Digits,
    Decimal,
    FormattedNumber,
    Alpha,
    UpperAlpha,
    AlphaNum,
    Cjk,
    NonDelim(char),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Pos {
    AbsFromStart(usize),
    AbsFromEnd(usize),
    /// 第 k 个词法单元起点（k >= 1 从左起，k <= -1 从右起）
    TokenStart(TokenClass, isize),
    /// 第 k 个词法单元终点
    TokenEnd(TokenClass, isize),
    /// 第 k 个词法单元首字符之后（用于首字母缩写，如 `John` -> `J`）
    TokenFirstCharEnd(TokenClass, isize),
    /// 第 k 个指定字符之后
    AfterLiteral(char, isize),
    /// 第 k 个指定字符之前
    BeforeLiteral(char, isize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextTransform {
    Identity,
    Trim,
    Upper,
    Lower,
    TitleCase,
    PadLeftZero(usize),
    StripLeadingZeros,
    CanonicalNumber,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Expr {
    Literal(String),
    WholeCol {
        col: u32,
        transform: TextTransform,
    },
    Substr {
        col: u32,
        start: Pos,
        end: Pos,
        transform: TextTransform,
    },
    Sequence {
        base_row: u32,
        start: i64,
        step: i64,
        pad_width: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rule {
    /// 按输入结构提取字段，遇到缺失或无效字段时跳过该行。
    Field(Field),
    Context(ContextRule),
    /// 原样
    Whole,
    /// 去首尾空白
    Trim,
    /// 第一个分隔符之前 / 之后
    BeforeFirst(char),
    AfterFirst(char),
    /// 最后一个分隔符之后
    AfterLast(char),
    /// 按分隔符切分后的第 N 段（0 起）
    NthToken(char, usize),
    /// 成对定界符之间（如 `(...)`、`【...】`）
    Between(char, char),
    /// 前 N 个字符 / 后 N 个字符 / 任意定长切片
    Left(usize),
    Right(usize),
    Slice(usize, usize),
    /// 保留前 `prefix`、后 `suffix` 字符，中间用 `mask_char` 重复 `mask_len` 次脱敏
    Mask {
        prefix: usize,
        suffix: usize,
        mask_char: char,
        mask_len: usize,
    },
    /// 只留数字 / 只留非数字
    Digits,
    NonDigits,
    /// 大小写 / 词首大写
    Upper,
    Lower,
    TitleCase,
    /// 字符替换（如 `/` -> `-`）
    ReplaceChar(char, char),
    /// 移除指定字符（如去掉 `-` 或空格）
    RemoveChar(char),
    /// 拼接：源 + 分隔符 + 另一列
    Concat(char, u32),
    /// 直接拼接：源 + 另一列（无分隔符）
    Join(u32),
    /// 前后缀模板包装：`prefix + inner(src) + suffix`
    Template {
        prefix: String,
        inner: Box<Rule>,
        suffix: String,
    },
    /// 多列模板拼接（字面量 + 任意列组合）
    MultiConcat(Vec<TemplatePart>),
    /// 通用合成程序（多列、多段子串/锚点/变换/字面量组合）
    Program(Vec<Expr>),
}

/// 单元格文本读取上下文：有工作簿样式表时读取真实显示值（日期/百分比/千分位等）。
struct DisplayCtx<'a> {
    sheet: &'a Sheet,
    styles: Option<&'a StyleTable>,
    date_system: DateSystem,
}

impl<'a> DisplayCtx<'a> {
    fn from_sheet(sheet: &'a Sheet) -> Self {
        Self {
            sheet,
            styles: None,
            date_system: DateSystem::default(),
        }
    }

    fn from_workbook(wb: &'a Workbook, sheet_idx: usize) -> Self {
        Self {
            sheet: wb.sheet(sheet_idx),
            styles: Some(&wb.styles),
            date_system: wb.date_system,
        }
    }

    fn text(&self, r: u32, c: u32) -> String {
        self.source(r, c).0.into_owned()
    }

    // Keep simple text borrowed across the row checks. Dates, numbers and
    // custom text sections must follow the workbook's display formatter.
    fn source(&self, r: u32, c: u32) -> (std::borrow::Cow<'a, str>, Option<&'a str>) {
        use std::borrow::Cow;
        let Some(view) = self.sheet.get_view(r, c) else {
            return (Cow::Borrowed(""), None);
        };
        (self.display_view(r, c, &view), view.formula())
    }

    fn display_view(
        &self,
        r: u32,
        c: u32,
        view: &crate::store::CellView<'a>,
    ) -> std::borrow::Cow<'a, str> {
        use std::borrow::Cow;
        let style = self
            .styles
            .map(|styles| (styles, self.sheet.style_of(r, c)));
        if let Some(raw) = view.as_str()
            && style.is_none_or(|(styles, id)| {
                let fmt = &styles.get(id).format;
                fmt.is_empty() || fmt == "@" || fmt.eq_ignore_ascii_case("General")
            })
        {
            return Cow::Borrowed(raw);
        }
        let val = view.value();
        if matches!(val.as_ref(), Value::Empty) {
            Cow::Borrowed("")
        } else if let Some((styles, id)) = style {
            Cow::Owned(format_cell_value_display(
                val.as_ref(),
                id,
                styles,
                self.date_system,
            ))
        } else {
            Cow::Owned(val.display())
        }
    }

    // Text occupancy follows the stored input even for a custom fourth
    // format section. Formatted numbers may have an empty display.
    fn sample_source(&self, r: u32, c: u32) -> Option<std::borrow::Cow<'a, str>> {
        let view = self.sheet.get_view(r, c)?;
        let text = self.display_view(r, c, &view);
        (!view.as_str().unwrap_or(&text).trim().is_empty()).then_some(text)
    }

    fn is_non_empty(&self, r: u32, c: u32) -> bool {
        self.sheet
            .get_view(r, c)
            .is_some_and(|view| self.populated_view(r, c, &view))
    }

    fn populated_view(&self, r: u32, c: u32, view: &crate::store::CellView<'a>) -> bool {
        if let Some(raw) = view.as_str() {
            return !raw.trim().is_empty();
        }
        if matches!(view.value().as_ref(), Value::Empty) {
            return false;
        }
        self.styles.is_none_or(|styles| {
            let id = self.sheet.style_of(r, c);
            let fmt = &styles.get(id).format;
            fmt.is_empty()
                || fmt.eq_ignore_ascii_case("general")
                || !format_cell_value_display(view.value().as_ref(), id, styles, self.date_system)
                    .trim()
                    .is_empty()
        })
    }
}

impl TextTransform {
    fn apply(self, s: &str) -> String {
        match self {
            TextTransform::Identity => s.to_string(),
            TextTransform::Trim => s.trim().to_string(),
            TextTransform::Upper => s.to_uppercase(),
            TextTransform::Lower => s.to_lowercase(),
            TextTransform::TitleCase => title_case(s),
            TextTransform::PadLeftZero(w) => {
                let t = s.trim();
                if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) && t.len() < w {
                    format!("{:0>width$}", t, width = w)
                } else {
                    t.to_string()
                }
            }
            TextTransform::StripLeadingZeros => {
                let t = s.trim();
                if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
                    let stripped = t.trim_start_matches('0');
                    if stripped.is_empty() {
                        "0".to_string()
                    } else {
                        stripped.to_string()
                    }
                } else {
                    t.to_string()
                }
            }
            TextTransform::CanonicalNumber => {
                let clean: String = s.trim().chars().filter(|&c| c != ',').collect();
                let digit_count = clean.bytes().filter(|b| b.is_ascii_digit()).count();
                if digit_count > 0 && digit_count <= 15 {
                    if let Ok(n) = clean.parse::<f64>() {
                        if n.is_finite() {
                            return Value::Number(n).display();
                        }
                    }
                }
                clean
            }
        }
    }
}

#[inline]
fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2A6DF
    )
}

#[inline]
fn is_punct_delim(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\t'
            | ','
            | '，'
            | '-'
            | '_'
            | '/'
            | '|'
            | ':'
            | '：'
            | '.'
            | '@'
            | ';'
            | '；'
            | '\\'
            | '、'
            | '—'
            | '–'
            | '('
            | ')'
            | '（'
            | '）'
            | '['
            | ']'
            | '【'
            | '】'
            | '<'
            | '>'
            | '{'
            | '}'
            | '~'
            | '+'
            | '#'
            | '·'
            | '•'
            | '¥'
            | '$'
            | '￥'
            | '='
    )
}

#[inline]
fn is_cjk_struct_anchor(ch: char) -> bool {
    matches!(
        ch,
        '省' | '市' | '区' | '县' | '镇' | '乡' | '村' | '路' | '街' | '道' | '号' | '室' | '楼'
            | '栋' | '幢' | '层' | '年' | '月' | '日' | '时' | '分' | '秒' | '元' | '万' | '亿'
            | '部' | '组' | '科' | '班' | '级' | '第' | '个' | '件' | '台' | '套' | '项'
    )
}

// Shared by character-indexed programs and byte-indexed number extraction.
fn formatted_number_end<T: Copy + Into<char>>(input: &[T], mut i: usize) -> usize {
    let digit = |i: usize| input.get(i).is_some_and(|v| (*v).into().is_ascii_digit());
    while digit(i) {
        i += 1;
    }
    while i + 3 < input.len()
        && input[i].into() == ','
        && digit(i + 1)
        && digit(i + 2)
        && digit(i + 3)
    {
        i += 4;
    }
    if i < input.len() && input[i].into() == '.' && digit(i + 1) {
        i += 1;
        while digit(i) {
            i += 1;
        }
    }
    i
}
fn find_token_spans(chars: &[char], cls: TokenClass) -> Vec<(usize, usize)> {
    let n = chars.len();
    let mut out = Vec::new();
    match cls {
        TokenClass::Digits => {
            let mut i = 0;
            while i < n {
                if chars[i].is_ascii_digit() {
                    let s = i;
                    while i < n && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                    out.push((s, i));
                } else {
                    i += 1;
                }
            }
        }
        TokenClass::Decimal => {
            let mut i = 0;
            while i < n {
                if chars[i].is_ascii_digit() {
                    let s = i;
                    while i < n && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i + 1 < n && chars[i] == '.' && chars[i + 1].is_ascii_digit() {
                        i += 1;
                        while i < n && chars[i].is_ascii_digit() {
                            i += 1;
                        }
                    }
                    out.push((s, i));
                } else {
                    i += 1;
                }
            }
        }
        TokenClass::FormattedNumber => {
            let mut i = 0;
            while i < n {
                if chars[i].is_ascii_digit() {
                    let s = i;
                    i = formatted_number_end(chars, i);
                    out.push((s, i));
                } else {
                    i += 1;
                }
            }
        }
        TokenClass::Alpha => {
            let mut i = 0;
            while i < n {
                if chars[i].is_ascii_alphabetic() {
                    let s = i;
                    while i < n && chars[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    out.push((s, i));
                } else {
                    i += 1;
                }
            }
        }
        TokenClass::UpperAlpha => {
            let mut i = 0;
            while i < n {
                if chars[i].is_ascii_uppercase() {
                    let s = i;
                    while i < n && chars[i].is_ascii_uppercase() {
                        i += 1;
                    }
                    out.push((s, i));
                } else {
                    i += 1;
                }
            }
        }
        TokenClass::AlphaNum => {
            let mut i = 0;
            while i < n {
                if chars[i].is_ascii_alphanumeric() {
                    let s = i;
                    while i < n && chars[i].is_ascii_alphanumeric() {
                        i += 1;
                    }
                    out.push((s, i));
                } else {
                    i += 1;
                }
            }
        }
        TokenClass::Cjk => {
            let mut i = 0;
            while i < n {
                if is_cjk(chars[i]) {
                    let s = i;
                    while i < n && is_cjk(chars[i]) {
                        i += 1;
                    }
                    out.push((s, i));
                } else {
                    i += 1;
                }
            }
        }
        TokenClass::NonDelim(d) => {
            let mut s = 0;
            for i in 0..=n {
                if i == n || chars[i] == d {
                    out.push((s, i));
                    s = i + 1;
                }
            }
        }
    }
    out
}

fn pick_signed<T: Copy>(slice: &[T], k: isize) -> Option<T> {
    if k > 0 {
        slice.get((k - 1) as usize).copied()
    } else if k < 0 {
        let rev = (-k) as usize;
        if rev <= slice.len() {
            Some(slice[slice.len() - rev])
        } else {
            None
        }
    } else {
        None
    }
}

impl Pos {
    fn resolve(self, chars: &[char]) -> Option<usize> {
        let len = chars.len();
        match self {
            Pos::AbsFromStart(i) => (i <= len).then_some(i),
            Pos::AbsFromEnd(i) => len.checked_sub(i),
            Pos::TokenStart(cls, k) => {
                let spans = find_token_spans(chars, cls);
                pick_signed(&spans, k).map(|(s, _)| s)
            }
            Pos::TokenEnd(cls, k) => {
                let spans = find_token_spans(chars, cls);
                pick_signed(&spans, k).map(|(_, e)| e)
            }
            Pos::TokenFirstCharEnd(cls, k) => {
                let spans = find_token_spans(chars, cls);
                pick_signed(&spans, k).and_then(|(s, e)| (s < e).then_some(s + 1))
            }
            Pos::AfterLiteral(ch, k) => {
                let occs: Vec<usize> = chars
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &c)| (c == ch).then_some(i))
                    .collect();
                pick_signed(&occs, k).map(|i| i + 1)
            }
            Pos::BeforeLiteral(ch, k) => {
                let occs: Vec<usize> = chars
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &c)| (c == ch).then_some(i))
                    .collect();
                pick_signed(&occs, k)
            }
        }
    }

    fn resolve_indexed(self, ci: &ColIndexed) -> Option<usize> {
        let len = ci.chars.len();
        match self {
            Pos::AbsFromStart(i) => (i <= len).then_some(i),
            Pos::AbsFromEnd(i) => len.checked_sub(i),
            Pos::TokenStart(cls, k) => {
                let spans = ci.token_spans(cls)?;
                pick_signed(spans, k).map(|(s, _)| s)
            }
            Pos::TokenEnd(cls, k) => {
                let spans = ci.token_spans(cls)?;
                pick_signed(spans, k).map(|(_, e)| e)
            }
            Pos::TokenFirstCharEnd(cls, k) => {
                let spans = ci.token_spans(cls)?;
                pick_signed(spans, k).and_then(|(s, e)| (s < e).then_some(s + 1))
            }
            Pos::AfterLiteral(ch, k) => {
                let occs = ci.char_occs.get(&ch)?;
                pick_signed(occs, k).map(|i| i + 1)
            }
            Pos::BeforeLiteral(ch, k) => {
                let occs = ci.char_occs.get(&ch)?;
                pick_signed(occs, k)
            }
        }
    }
}

impl Expr {
    fn eval_indexed(
        &self,
        ex_cols: &HashMap<u32, ColIndexed>,
        ctx: &DisplayCtx<'_>,
        row: u32,
    ) -> Option<String> {
        match self {
            Expr::Literal(s) => Some(s.clone()),
            Expr::WholeCol { col, transform } => {
                if let Some(ci) = ex_cols.get(col) {
                    Some(transform.apply(&ci.text))
                } else {
                    let s = ctx.text(row, *col);
                    Some(transform.apply(&s))
                }
            }
            Expr::Substr {
                col,
                start,
                end,
                transform,
            } => {
                if let Some(ci) = ex_cols.get(col) {
                    let a = start.resolve_indexed(ci)?;
                    let b = end.resolve_indexed(ci)?;
                    if a > b || b > ci.chars.len() {
                        return None;
                    }
                    let raw: String = ci.chars[a..b].iter().collect();
                    Some(transform.apply(&raw))
                } else {
                    self.eval_ctx(ctx, row)
                }
            }
            Expr::Sequence { .. } => self.eval_ctx(ctx, row),
        }
    }

    fn eval_ctx(&self, ctx: &DisplayCtx<'_>, row: u32) -> Option<String> {
        match self {
            Expr::Literal(s) => Some(s.clone()),
            Expr::WholeCol { col, transform } => {
                let s = ctx.text(row, *col);
                Some(transform.apply(&s))
            }
            Expr::Substr {
                col,
                start,
                end,
                transform,
            } => {
                let s = ctx.text(row, *col);
                let chars: Vec<char> = s.chars().collect();
                let a = start.resolve(&chars)?;
                let b = end.resolve(&chars)?;
                if a > b || b > chars.len() {
                    return None;
                }
                let raw: String = chars[a..b].iter().collect();
                Some(transform.apply(&raw))
            }
            Expr::Sequence {
                base_row,
                start,
                step,
                pad_width,
            } => {
                let delta = i64::from(row) - i64::from(*base_row);
                let val = start.checked_add(step.checked_mul(delta)?)?;
                if *pad_width > 0 && val >= 0 {
                    Some(format!("{:0>width$}", val, width = *pad_width))
                } else {
                    Some(val.to_string())
                }
            }
        }
    }

    fn is_non_literal(&self) -> bool {
        !matches!(self, Expr::Literal(_))
    }
}

impl Rule {
    pub fn label(&self) -> String {
        match self {
            Rule::Context(rule) => rule.label(),
            Rule::Field(field) => field.label(),
            Rule::Whole => "原样".into(),
            Rule::Trim => "去除首尾空格".into(),
            Rule::BeforeFirst(c) => format!("「{c}」之前"),
            Rule::AfterFirst(c) => format!("「{c}」之后"),
            Rule::AfterLast(c) => format!("最后一个「{c}」之后"),
            Rule::NthToken(c, n) => format!("按「{c}」拆分第 {} 段", n + 1),
            Rule::Between(l, r) => format!("「{l}…{r}」之间"),
            Rule::Left(n) => format!("前 {n} 个字符"),
            Rule::Right(n) => format!("后 {n} 个字符"),
            Rule::Slice(s, n) => format!("第 {} 位起 {n} 个字符", s + 1),
            Rule::Mask {
                prefix,
                suffix,
                mask_char,
                ..
            } => format!("前 {prefix} 后 {suffix} 位保留，中间「{mask_char}」脱敏"),
            Rule::Digits => "只留数字".into(),
            Rule::NonDigits => "只留非数字".into(),
            Rule::Upper => "大写".into(),
            Rule::Lower => "小写".into(),
            Rule::TitleCase => "词首大写".into(),
            Rule::ReplaceChar(a, b) => format!("将「{a}」替换为「{b}」"),
            Rule::RemoveChar(c) => format!("移除「{c}」"),
            Rule::Concat(c, c2) => format!("与 {} 列用「{c}」拼接", crate::model::col_label(*c2)),
            Rule::Join(c2) => format!("与 {} 列直接拼接", crate::model::col_label(*c2)),
            Rule::Template {
                prefix,
                inner,
                suffix,
            } => format!("模板「{prefix}{{{}}}{suffix}」", inner.label()),
            Rule::MultiConcat(parts) => {
                let cols: Vec<String> = parts
                    .iter()
                    .filter_map(|p| match p {
                        TemplatePart::Col(c) => Some(crate::model::col_label(*c)),
                        TemplatePart::Literal(_) => None,
                    })
                    .collect();
                format!("多列模板拼接（{}）", cols.join("+"))
            }
            Rule::Program(exprs) => {
                let mut cols: Vec<u32> = Vec::new();
                let mut has_seq = false;
                for e in exprs {
                    match e {
                        Expr::WholeCol { col, .. } | Expr::Substr { col, .. } => {
                            if !cols.contains(col) {
                                cols.push(*col);
                            }
                        }
                        Expr::Sequence { .. } => has_seq = true,
                        Expr::Literal(_) => {}
                    }
                }
                if cols.len() >= 2 {
                    let names: Vec<String> =
                        cols.into_iter().map(crate::model::col_label).collect();
                    format!("多列智能组合（{}）", names.join("+"))
                } else if has_seq && cols.is_empty() {
                    "序列编号填充".into()
                } else if exprs.len() == 1 {
                    match &exprs[0] {
                        Expr::Substr {
                            start: Pos::TokenStart(TokenClass::Decimal | TokenClass::FormattedNumber, _),
                            end: Pos::TokenEnd(TokenClass::Decimal | TokenClass::FormattedNumber, _),
                            ..
                        } => "提取数值".into(),
                        Expr::Substr {
                            start: Pos::TokenStart(TokenClass::Cjk, _),
                            end: Pos::TokenEnd(TokenClass::Cjk, _),
                            ..
                        } => "提取中文片段".into(),
                        Expr::Substr {
                            start: Pos::TokenStart(TokenClass::Alpha, _),
                            end: Pos::TokenEnd(TokenClass::Alpha, _),
                            ..
                        } => "提取英文片段".into(),
                        Expr::Substr {
                            start: Pos::AfterLiteral(a, _),
                            end: Pos::BeforeLiteral(b, _),
                            ..
                        } => format!("提取「{a}…{b}」之间内容"),
                        Expr::Substr {
                            start: Pos::AfterLiteral(a, _),
                            end: Pos::AfterLiteral(b, _),
                            ..
                        } => format!("提取「{a}」至「{b}」"),
                        _ => "智能提取".into(),
                    }
                } else {
                    "智能提取与重组".into()
                }
            }
        }
    }

    pub fn apply(&self, src: &str, sheet: &Sheet, row: u32) -> String {
        let ctx = DisplayCtx::from_sheet(sheet);
        self.apply_ctx(src, &ctx, row)
    }

    fn apply_ctx(&self, src: &str, ctx: &DisplayCtx<'_>, row: u32) -> String {
        match self {
            Rule::Context(rule) => rule.apply(src, ctx, row).unwrap_or_default(),
            Rule::Field(field) => field.extract(src).unwrap_or_default(),
            Rule::Whole => src.to_string(),
            Rule::Trim => src.trim().to_string(),
            Rule::BeforeFirst(c) => ranked::split(src, *c).next().unwrap_or("").into(),
            Rule::AfterFirst(c) => ranked::split_once(src, *c).unwrap_or("").into(),
            Rule::AfterLast(c) => ranked::split(src, *c).next_back().unwrap_or("").into(),
            Rule::NthToken(c, n) => ranked::split(src, *c).nth(*n).unwrap_or("").into(),
            Rule::Between(l, r) => {
                if let Some(after) = src.splitn(2, *l).nth(1) {
                    after.split_once(*r).map_or("", |(part, _)| part).to_string()
                } else {
                    String::new()
                }
            }
            Rule::Left(n) => src.chars().take(*n).collect(),
            Rule::Right(n) => {
                let len = src.chars().count();
                src.chars().skip(len.saturating_sub(*n)).collect()
            }
            Rule::Slice(start, len) => src.chars().skip(*start).take(*len).collect(),
            Rule::Mask {
                prefix,
                suffix,
                mask_char,
                mask_len,
            } => {
                let chars: Vec<char> = src.chars().collect();
                if chars.len() <= prefix + suffix {
                    return String::new();
                }
                let mut out = String::with_capacity(src.len());
                for &ch in &chars[..*prefix] {
                    out.push(ch);
                }
                for _ in 0..*mask_len {
                    out.push(*mask_char);
                }
                for &ch in &chars[chars.len() - *suffix..] {
                    out.push(ch);
                }
                out
            }
            Rule::Digits => src.chars().filter(|c| c.is_ascii_digit()).collect(),
            Rule::NonDigits => src
                .chars()
                .filter(|c| !c.is_ascii_digit() && !c.is_whitespace())
                .collect(),
            Rule::Upper => src.to_uppercase(),
            Rule::Lower => src.to_lowercase(),
            Rule::TitleCase => title_case(src),
            Rule::ReplaceChar(a, b) => src.chars().map(|c| if c == *a { *b } else { c }).collect(),
            Rule::RemoveChar(c) => src.chars().filter(|ch| ch != c).collect(),
            Rule::Concat(c, col) => {
                let other = ctx.text(row, *col);
                format!("{src}{c}{other}")
            }
            Rule::Join(col) => {
                let other = ctx.text(row, *col);
                format!("{src}{other}")
            }
            Rule::Template {
                prefix,
                inner,
                suffix,
            } => {
                let mid = inner.apply_ctx(src, ctx, row);
                if mid.is_empty() {
                    return String::new();
                }
                format!("{prefix}{mid}{suffix}")
            }
            Rule::MultiConcat(parts) => {
                let mut out = String::new();
                for p in parts {
                    match p {
                        TemplatePart::Literal(s) => out.push_str(s),
                        TemplatePart::Col(col) => out.push_str(&ctx.text(row, *col)),
                    }
                }
                out
            }
            Rule::Program(exprs) => {
                let mut out = String::new();
                let mut any_extracted_non_empty = false;
                let mut has_non_literal = false;
                // Cache `(text, Option<Vec<char>>)` per referenced column within this row so multi-part
                // programs extracting 4 substrings from the same column don't re-format and re-decode UTF-8 4x.
                let mut col_cache: Vec<(u32, String, Option<Vec<char>>)> = Vec::new();
                fn get_cached<'a>(
                    cache: &'a mut Vec<(u32, String, Option<Vec<char>>)>,
                    ctx: &DisplayCtx<'_>,
                    row: u32,
                    col: u32,
                    need_chars: bool,
                ) -> (&'a str, Option<&'a [char]>) {
                    let idx = if let Some(pos) = cache.iter().position(|(c, _, _)| *c == col) {
                        pos
                    } else {
                        let txt = ctx.text(row, col);
                        cache.push((col, txt, None));
                        cache.len() - 1
                    };
                    if need_chars && cache[idx].2.is_none() {
                        cache[idx].2 = Some(cache[idx].1.chars().collect());
                    }
                    let entry = &cache[idx];
                    (entry.1.as_str(), entry.2.as_deref())
                }
                for e in exprs {
                    if e.is_non_literal() {
                        has_non_literal = true;
                    }
                    let piece = match e {
                        Expr::Literal(s) => s.clone(),
                        Expr::WholeCol { col, transform } => {
                            let (s, _) = get_cached(&mut col_cache, ctx, row, *col, false);
                            transform.apply(s)
                        }
                        Expr::Substr {
                            col,
                            start,
                            end,
                            transform,
                        } => {
                            let (_, chars_opt) = get_cached(&mut col_cache, ctx, row, *col, true);
                            let chars = chars_opt.unwrap();
                            let Some(a) = start.resolve(chars) else {
                                return String::new();
                            };
                            let Some(b) = end.resolve(chars) else {
                                return String::new();
                            };
                            if a > b || b > chars.len() {
                                return String::new();
                            }
                            let raw: String = chars[a..b].iter().collect();
                            transform.apply(&raw)
                        }
                        Expr::Sequence { .. } => {
                            let Some(p) = e.eval_ctx(ctx, row) else {
                                return String::new();
                            };
                            p
                        }
                    };
                    if e.is_non_literal() && !piece.is_empty() {
                        any_extracted_non_empty = true;
                    }
                    out.push_str(&piece);
                }
                if has_non_literal && !any_extracted_non_empty {
                    return String::new();
                }
                out
            }
        }
    }

    fn uses_multiple_cols(&self) -> bool {
        match self {
            Rule::MultiConcat(_) | Rule::Concat(_, _) | Rule::Join(_) => true,
            Rule::Program(exprs) => {
                let mut first_col: Option<u32> = None;
                for e in exprs {
                    match e {
                        Expr::WholeCol { col, .. } | Expr::Substr { col, .. } => {
                            if let Some(fc) = first_col {
                                if fc != *col {
                                    return true;
                                }
                            } else {
                                first_col = Some(*col);
                            }
                        }
                        Expr::Sequence { .. } => return true,
                        Expr::Literal(_) => {}
                    }
                }
                false
            }
            _ => false,
        }
    }
}

fn title_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut start_word = true;
    for ch in s.chars() {
        if ch.is_whitespace() || matches!(ch, '-' | '_' | '/' | '.') {
            start_word = true;
            out.push(ch);
        } else if start_word {
            for uc in ch.to_uppercase() {
                out.push(uc);
            }
            start_word = false;
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

const BRACKET_PAIRS: [(char, char); 9] = [
    ('(', ')'),
    ('（', '）'),
    ('[', ']'),
    ('【', '】'),
    ('〔', '〕'),
    ('［', '］'),
    ('《', '》'),
    ('<', '>'),
    ('{', '}'),
];

#[derive(Debug)]
pub struct FlashFill {
    pub rule: Rule,
    pub filled: usize,
}

/// 单格计划写入结果（供只读规划与事务提交分离，无需整表克隆）。
#[derive(Clone, Debug)]
pub struct FlashFillWrite {
    pub row: u32,
    pub col: u32,
    pub text: String,
    pub cell: Cell,
    pub auto_format: Option<String>,
}

/// 一次 Ctrl+E 自动规划结果（包含本次用到的示例行，支持二次修正迭代）。
#[derive(Clone, Debug)]
pub struct FlashFillPlan {
    pub rule: Rule,
    pub dst_col: u32,
    pub r1: u32,
    pub r2: u32,
    pub example_rows: Vec<u32>,
    pub writes: Vec<FlashFillWrite>,
    pub skipped_hidden: usize,
    /// 公式、溢出、数组或合并区域，以及被格式隐藏的已有输入。
    pub skipped_protected: usize,
    pub skipped_summary: usize,
    pub unmatched: usize,
    pub first_unmatched: Option<u32>,
    pub unmatched_rows: Vec<u32>,
    pub candidates: Vec<String>,
    pub candidate_index: usize,
    /// 与候选顺序一致，每个候选至多展示三条实际行结果。
    pub previews: Vec<Vec<String>>,
    pub needs_confirmation: bool,
    /// 当前规则实际读取的源列；不包含其他探测到但未使用的列。
    pub source_cols: Vec<u32>,
}

mod evidence;
mod planning;
pub(crate) use planning::is_summary_label;
pub use planning::{
    FlashFillOptions, flash_fill_snapshot, plan_auto_flash_fill_in_workbook,
    plan_auto_flash_fill_with_options, plan_flash_fill_in_workbook,
    plan_flash_fill_in_workbook_with_options,
};

fn infer_multi_col_template(
    ctx: &DisplayCtx<'_>,
    examples: &[(u32, String, String)],
    cand_cols: &[u32],
) -> Option<Rule> {
    if cand_cols.len() < 2 || examples.is_empty() {
        return None;
    }
    let (row0, _, dst0) = &examples[0];
    let col_vals: Vec<(u32, String)> = cand_cols
        .iter()
        .map(|&c| (c, ctx.text(*row0, c)))
        .filter(|(_, v)| !v.is_empty())
        .collect();
    if col_vals.len() < 2 {
        return None;
    }
    let mut parts: Vec<TemplatePart> = Vec::new();
    let mut pos = 0usize;
    let mut used_cols = 0usize;
    let mut used_mask = vec![false; col_vals.len()];
    while pos < dst0.len() {
        let mut best: Option<(usize, usize, usize)> = None;
        for (idx, (_, val)) in col_vals.iter().enumerate() {
            if used_mask[idx] {
                continue;
            }
            if let Some(rel) = dst0[pos..].find(val.as_str()) {
                let off = pos + rel;
                let better = match best {
                    None => true,
                    Some((boff, _, blen)) => off < boff || (off == boff && val.len() > blen),
                };
                if better {
                    best = Some((off, idx, val.len()));
                }
            }
        }
        let Some((off, idx, vlen)) = best else {
            break;
        };
        if off > pos {
            parts.push(TemplatePart::Literal(dst0[pos..off].to_string()));
        }
        parts.push(TemplatePart::Col(col_vals[idx].0));
        used_mask[idx] = true;
        used_cols += 1;
        pos = off + vlen;
    }
    if used_cols < 2 {
        return None;
    }
    if pos < dst0.len() {
        parts.push(TemplatePart::Literal(dst0[pos..].to_string()));
    }
    let rule = Rule::MultiConcat(parts);
    if examples
        .iter()
        .all(|(row, src, want)| rule.apply_ctx(src, ctx, *row) == *want)
    {
        Some(rule)
    } else {
        None
    }
}

fn infer_mask_rule(examples: &[(u32, String, String)]) -> Option<Rule> {
    let (_, src0, dst0) = examples.first()?;
    let sc: Vec<char> = src0.chars().collect();
    let dc: Vec<char> = dst0.chars().collect();
    if sc.len() < 2 || dc.len() < 2 {
        return None;
    }
    let mut prefix = 0usize;
    while prefix < sc.len() && prefix < dc.len() && sc[prefix] == dc[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < sc.len() - prefix
        && suffix < dc.len() - prefix
        && sc[sc.len() - 1 - suffix] == dc[dc.len() - 1 - suffix]
    {
        suffix += 1;
    }
    if prefix == 0 && suffix == 0 {
        return None;
    }
    let mid = &dc[prefix..dc.len() - suffix];
    if mid.is_empty() || sc.len() <= prefix + suffix {
        return None;
    }
    let mask_char = mid[0];
    if !matches!(mask_char, '*' | '#' | 'X' | 'x' | '•' | '·')
        || !mid.iter().all(|&c| c == mask_char)
    {
        return None;
    }
    Some(Rule::Mask {
        prefix,
        suffix,
        mask_char,
        mask_len: mid.len(),
    })
}

fn infer_replace_or_remove(examples: &[(u32, String, String)]) -> Vec<Rule> {
    let Some((_, src0, dst0)) = examples.first() else {
        return Vec::new();
    };
    if src0 == dst0 || src0.is_empty() || dst0.is_empty() {
        return Vec::new();
    }
    let sc: Vec<char> = src0.chars().collect();
    let dc: Vec<char> = dst0.chars().collect();
    let mut out = Vec::new();
    // 1) 同长度单字符替换（如 2025/03/15 -> 2025-03-15, a_b_c -> a-b-c）
    if sc.len() == dc.len() {
        let mut pair: Option<(char, char)> = None;
        let mut ok = true;
        for (&a, &b) in sc.iter().zip(dc.iter()) {
            if a != b {
                if let Some((pa, pb)) = pair {
                    if pa != a || pb != b {
                        ok = false;
                        break;
                    }
                } else {
                    pair = Some((a, b));
                }
            }
        }
        if ok {
            if let Some((a, b)) = pair {
                if is_punct_delim(a) || is_punct_delim(b) {
                    out.push(Rule::ReplaceChar(a, b));
                }
            }
        }
    }
    // 2) 移除单一分隔/符号字符（如 A-B-C -> ABC, 1,234.50 -> 1234.50, 138 1234 5678 -> 13812345678）
    if dc.len() < sc.len() {
        let mut removed: Option<char> = None;
        let mut si = 0usize;
        let mut di = 0usize;
        let mut ok = true;
        while si < sc.len() {
            if di < dc.len() && sc[si] == dc[di] {
                si += 1;
                di += 1;
            } else {
                let ch = sc[si];
                if let Some(prev) = removed {
                    if prev != ch {
                        ok = false;
                        break;
                    }
                } else {
                    removed = Some(ch);
                }
                si += 1;
            }
        }
        if ok && di == dc.len() {
            if let Some(ch) = removed {
                if is_punct_delim(ch) {
                    out.push(Rule::RemoveChar(ch));
                }
            }
        }
    }
    out
}

/// Phase 0：高置信度语义单步规则（不提前塞入固定长度 Left/Right/Slice，
/// 让语义锚点/词法单元能在 Phase 1 程序合成中优先胜出）。
fn build_semantic_phase0_candidates(
    examples: &[(u32, String, String)],
    aux_col: Option<u32>,
) -> Vec<Rule> {
    let mut cands: Vec<Rule> = vec![
        Rule::Whole,
        Rule::Trim,
        Rule::Digits,
        Rule::NonDigits,
        Rule::Upper,
        Rule::Lower,
        Rule::TitleCase,
    ];
    cands.extend(infer_replace_or_remove(examples));
    let mut delims = Vec::new();
    if let Some((_, src0, _)) = examples.first() {
        for ch in src0.chars() {
            if (is_punct_delim(ch) || ch.is_whitespace() || matches!(ch, '－' | '／' | '｜'))
                && !delims.contains(&ch)
            {
                delims.push(ch);
            }
        }
    }
    for d in delims {
        cands.push(Rule::BeforeFirst(d));
        cands.push(Rule::AfterFirst(d));
        cands.push(Rule::AfterLast(d));
        for nth in 0..=6 {
            cands.push(Rule::NthToken(d, nth));
        }
    }
    for (l, r) in BRACKET_PAIRS {
        cands.push(Rule::Between(l, r));
    }
    if let Some(mask) = infer_mask_rule(examples) {
        cands.push(mask);
    }
    cands.extend(ranked::fields(examples));
    if let Some(a) = aux_col {
        cands.push(Rule::Join(a));
        for d in [' ', '-', '/', '_', ',', '，', ':', '：'] {
            cands.push(Rule::Concat(d, a));
        }
    }
    cands
}

// ============================================================================
//  Phase 1：Gulwani / PROSE 风格多列子串 + 词法锚点 + 格式变换 DAG 合成器
// ============================================================================

#[derive(Clone, Debug)]
struct ColIndexed {
    col: u32,
    prox_cost: i32,
    text: String,
    trimmed_chars: Vec<char>,
    all_ascii_digits: bool,
    chars: Vec<char>,
    lower: Vec<char>,
    tokens: Vec<(TokenClass, Vec<(usize, usize)>)>,
    char_occs: HashMap<char, Vec<usize>>,
    lower_occs: HashMap<char, Vec<usize>>,
}

impl ColIndexed {
    fn build(col: u32, prox_cost: i32, text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        let lower: Vec<char> = chars
            .iter()
            .map(|c| c.to_lowercase().next().unwrap_or(*c))
            .collect();
        let mut char_occs: HashMap<char, Vec<usize>> = HashMap::new();
        let mut lower_occs: HashMap<char, Vec<usize>> = HashMap::new();
        let mut delim_chars: Vec<char> = Vec::new();
        let mut all_ascii_digits = !chars.is_empty();
        for (i, (&ch, &lch)) in chars.iter().zip(&lower).enumerate() {
            char_occs.entry(ch).or_default().push(i);
            lower_occs.entry(lch).or_default().push(i);
            if !ch.is_ascii_digit() {
                all_ascii_digits = false;
            }
            if is_punct_delim(ch) && !delim_chars.contains(&ch) {
                delim_chars.push(ch);
            }
        }
        let mut classes = vec![
            TokenClass::FormattedNumber,
            TokenClass::Decimal,
            TokenClass::Digits,
            TokenClass::Cjk,
            TokenClass::Alpha,
            TokenClass::UpperAlpha,
            TokenClass::AlphaNum,
        ];
        for d in delim_chars {
            classes.push(TokenClass::NonDelim(d));
        }
        let mut tokens = Vec::with_capacity(classes.len());
        for cls in classes {
            let spans = find_token_spans(&chars, cls);
            if !spans.is_empty() {
                tokens.push((cls, spans));
            }
        }
        let trimmed_chars: Vec<char> = text.trim().chars().collect();
        Self {
            col,
            prox_cost,
            text: text.to_owned(),
            trimmed_chars,
            all_ascii_digits,
            chars,
            lower,
            tokens,
            char_occs,
            lower_occs,
        }
    }

    #[inline]
    fn token_spans(&self, cls: TokenClass) -> Option<&[(usize, usize)]> {
        self.tokens
            .iter()
            .find(|(c, _)| *c == cls)
            .map(|(_, spans)| spans.as_slice())
    }
}

fn signed_index_candidates(idx: usize, total: usize) -> Vec<(isize, i32)> {
    let mut out = Vec::with_capacity(2);
    let fwd = (idx + 1) as isize;
    let bwd = -((total - idx) as isize);
    if idx == 0 {
        out.push((1, 0));
        if total == 1 {
            return out;
        }
        out.push((bwd, 4));
    } else if idx + 1 == total {
        out.push((-1, 1));
        out.push((fwd, 3 + (idx as i32).min(6)));
    } else {
        out.push((fwd, 2 + (idx as i32).min(6)));
        out.push((bwd, 4 + ((total - 1 - idx) as i32).min(6)));
    }
    out
}

fn start_pos_candidates(ci: &ColIndexed, a: usize, multi_ex: bool) -> Vec<(Pos, i32)> {
    let mut out: Vec<(Pos, i32)> = Vec::new();
    let len = ci.chars.len();
    if a == 0 {
        out.push((Pos::AbsFromStart(0), 2));
    }
    // 词法单元起点
    for (cls, spans) in &ci.tokens {
        for (idx, &(s, e)) in spans.iter().enumerate() {
            if s == a && s < e {
                let cls_cost = match cls {
                    TokenClass::NonDelim(_) => 4,
                    TokenClass::FormattedNumber
                    | TokenClass::Decimal
                    | TokenClass::Digits
                    | TokenClass::Cjk
                    | TokenClass::Alpha => 5,
                    TokenClass::UpperAlpha | TokenClass::AlphaNum => 7,
                };
                for (k, ic) in signed_index_candidates(idx, spans.len()) {
                    out.push((Pos::TokenStart(*cls, k), cls_cost + ic));
                }
            }
        }
    }
    // 前一个字符作为定界/结构锚点
    if a > 0 {
        let prev = ci.chars[a - 1];
        if let Some(occs) = ci.char_occs.get(&prev) {
            if let Some(occ_idx) = occs.iter().position(|&p| p == a - 1) {
                let anchor_cost = if is_punct_delim(prev) {
                    5
                } else if is_cjk_struct_anchor(prev) {
                    8
                } else if multi_ex {
                    18
                } else {
                    32
                };
                for (k, ic) in signed_index_candidates(occ_idx, occs.len()) {
                    out.push((Pos::AfterLiteral(prev, k), anchor_cost + ic));
                }
            }
        }
    }
    // 固定字符偏移（低于语义锚点优先级，但身份证/手机号分段时可胜出）
    if a > 0 {
        out.push((Pos::AbsFromStart(a), 18));
    }
    if a > 0 && a < len {
        out.push((Pos::AbsFromEnd(len - a), 19));
    }
    out
}

fn end_pos_candidates(ci: &ColIndexed, a: usize, b: usize, multi_ex: bool) -> Vec<(Pos, i32)> {
    let mut out: Vec<(Pos, i32)> = Vec::new();
    let len = ci.chars.len();
    if b == len {
        out.push((Pos::AbsFromEnd(0), 2));
    }
    // 词法单元终点 / 首字符终点
    for (cls, spans) in &ci.tokens {
        for (idx, &(s, e)) in spans.iter().enumerate() {
            if e == b && s < e {
                let cls_cost = match cls {
                    TokenClass::NonDelim(_) => 4,
                    TokenClass::FormattedNumber
                    | TokenClass::Decimal
                    | TokenClass::Digits
                    | TokenClass::Cjk
                    | TokenClass::Alpha => 5,
                    TokenClass::UpperAlpha | TokenClass::AlphaNum => 7,
                };
                for (k, ic) in signed_index_candidates(idx, spans.len()) {
                    out.push((Pos::TokenEnd(*cls, k), cls_cost + ic));
                }
            }
            if b == a + 1 && s == a && s < e {
                let cls_cost = match cls {
                    TokenClass::Alpha | TokenClass::Cjk | TokenClass::AlphaNum => 7,
                    _ => 10,
                };
                for (k, ic) in signed_index_candidates(idx, spans.len()) {
                    out.push((Pos::TokenFirstCharEnd(*cls, k), cls_cost + ic));
                }
            }
        }
    }
    // 后一个字符作为 BeforeLiteral 锚点
    if b < len {
        let next = ci.chars[b];
        if let Some(occs) = ci.char_occs.get(&next) {
            if let Some(occ_idx) = occs.iter().position(|&p| p == b) {
                let anchor_cost = if is_punct_delim(next) {
                    5
                } else if is_cjk_struct_anchor(next) {
                    8
                } else if multi_ex {
                    18
                } else {
                    32
                };
                for (k, ic) in signed_index_candidates(occ_idx, occs.len()) {
                    out.push((Pos::BeforeLiteral(next, k), anchor_cost + ic));
                }
            }
        }
    }
    // 末尾字符本身是结构单位（如「朝阳区」中的「区」、「北京市」中的「市」）
    if b > a && b <= len {
        let last = ci.chars[b - 1];
        if is_cjk_struct_anchor(last) {
            if let Some(occs) = ci.char_occs.get(&last) {
                if let Some(occ_idx) = occs.iter().position(|&p| p == b - 1) {
                    for (k, ic) in signed_index_candidates(occ_idx, occs.len()) {
                        out.push((Pos::AfterLiteral(last, k), 9 + ic));
                    }
                }
            }
        }
    }
    if b < len {
        out.push((Pos::AbsFromStart(b), 18));
        out.push((Pos::AbsFromEnd(len - b), 20));
    }
    out
}

#[derive(Clone, Debug)]
struct CandAtom {
    expr: Expr,
    cost: i32,
    /// 在 example[0] 输出中的字符区间 `(i0, j0)`
    out0_span: (usize, usize),
    /// 在 example[0] 源列中的字符区间 `(col, a0, b0)`，用于连续性加分
    src0_span: Option<(u32, usize, usize)>,
    /// 对每个示例求值结果（多示例过滤/对齐用）
    evals: Vec<String>,
}

fn transform_cost(t: TextTransform) -> i32 {
    match t {
        TextTransform::Identity => 0,
        TextTransform::Trim => 3,
        TextTransform::Upper | TextTransform::Lower | TextTransform::TitleCase => 4,
        TextTransform::CanonicalNumber => 4,
        TextTransform::PadLeftZero(_) | TextTransform::StripLeadingZeros => 6,
    }
}

fn is_single_char_noisy_slice(ci: &ColIndexed, a: usize, b: usize, start: Pos, end: Pos) -> bool {
    if b - a != 1 {
        return false;
    }
    // 允许起止在头尾或词法单元边界上的单字符提取（如姓氏「张」、首字母「J」）
    if a == 0 || b == ci.chars.len() {
        return false;
    }
    let semantic_start = matches!(start, Pos::TokenStart(_, _))
        || matches!(start, Pos::AfterLiteral(ch, _) if is_punct_delim(ch));
    let semantic_end = matches!(end, Pos::TokenEnd(_, _) | Pos::TokenFirstCharEnd(_, _))
        || matches!(end, Pos::BeforeLiteral(ch, _) if is_punct_delim(ch));
    !(semantic_start || semantic_end)
}

fn collect_dag_atoms(
    ctx: &DisplayCtx<'_>,
    examples: &[(u32, String, String)],
    cand_cols: &[u32],
    dst_col: u32,
) -> Vec<CandAtom> {
    let Some((row0, _, out0)) = examples.first() else {
        return Vec::new();
    };
    let out0_chars: Vec<char> = out0.chars().collect();
    let out0_lower: Vec<char> = out0_chars
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let m = out0_chars.len();
    if m == 0 || m > 200 {
        return Vec::new();
    }
    let multi_ex = examples.len() >= 2;
    let check_ex = &examples[..examples.len().min(32)];

    const MAX_DAG_COLS: usize = 24;
    const MAX_DAG_SUBSTR_LEN: usize = 512;
    const MAX_DAG_STEPS: usize = 120_000;
    const MAX_DAG_MS: u128 = 250;

    let mut ranked_cols: Vec<(u32, bool, u32)> = cand_cols
        .iter()
        .map(|&col| (col.abs_diff(dst_col), col > dst_col, col))
        .collect();
    ranked_cols.sort_unstable();
    ranked_cols.truncate(MAX_DAG_COLS);

    let indexed_cols: Vec<ColIndexed> = ranked_cols
        .iter()
        .map(|&(dist, _, col)| {
            let text = ctx.text(*row0, col);
            let side_pen = if col < dst_col { 0 } else { 2 };
            ColIndexed::build(col, (dist as i32).min(12) + side_pen, &text)
        })
        .filter(|ci| !ci.chars.is_empty())
        .collect();

    // Precompute per-example `ColIndexed` once so `consider()` evaluates candidate expressions
    // without repeating `ctx.text` + `chars().collect()` + `find_token_spans` on every atom.
    let ex_indexed: Vec<HashMap<u32, ColIndexed>> = check_ex
        .iter()
        .enumerate()
        .map(|(ex_i, (r, _, _))| {
            let mut map = HashMap::with_capacity(indexed_cols.len());
            if ex_i == 0 {
                for ci in &indexed_cols {
                    map.insert(ci.col, ci.clone());
                }
            } else {
                for ci in &indexed_cols {
                    let text = ctx.text(*r, ci.col);
                    map.insert(ci.col, ColIndexed::build(ci.col, ci.prox_cost, &text));
                }
            }
            map
        })
        .collect();

    // 去重键：(out0_span, evals) -> 最优原子
    let mut best_by_key: HashMap<((usize, usize), Vec<String>, Option<(u32, usize, usize)>), CandAtom> =
        HashMap::new();
    let started_at = std::time::Instant::now();
    let mut dag_steps = 0usize;

    let mut consider = |expr: Expr,
                        cost: i32,
                        out0_span: (usize, usize),
                        src0_span: Option<(u32, usize, usize)>| {
        let mut evals = Vec::with_capacity(check_ex.len());
        for (idx, (r, _, want)) in check_ex.iter().enumerate() {
            let Some(v) = expr.eval_indexed(&ex_indexed[idx], ctx, *r) else {
                return;
            };
            if v.is_empty() {
                return;
            }
            if idx == 0 {
                if !v.chars().eq(out0_chars[out0_span.0..out0_span.1].iter().copied()) {
                    return;
                }
            } else if !want.contains(v.as_str()) {
                return;
            }
            evals.push(v);
        }
        // 单示例时按 (out0_span, src0_span) 去重，保留同源位置最优表达式；多示例按 (out0_span, evals) 去重
        let dedup_src = if multi_ex { None } else { src0_span };
        let key = (out0_span, evals.clone(), dedup_src);
        let replace = match best_by_key.get(&key) {
            None => true,
            Some(old) => cost < old.cost,
        };
        if replace {
            best_by_key.insert(
                key,
                CandAtom {
                    expr,
                    cost,
                    out0_span,
                    src0_span,
                    evals,
                },
            );
        }
    };

    'cols: for ci in &indexed_cols {
        let slen = ci.chars.len();
        let src_str = ci.text.as_str();
        let trimmed_len = ci.trimmed_chars.len();

        // 1) 整列匹配（含大小写/去空格/补零/去零）— 先按长度精确剪枝，避免 O(m²) String 分配
        if slen <= m {
            for i in 0..=(m - slen) {
                let j = i + slen;
                if out0_chars[i..j] == ci.chars[..] {
                    consider(
                        Expr::WholeCol {
                            col: ci.col,
                            transform: TextTransform::Identity,
                        },
                        8 + ci.prox_cost,
                        (i, j),
                        Some((ci.col, 0, slen)),
                    );
                } else if out0_lower[i..j] == ci.lower[..] {
                    let sub: String = out0_chars[i..j].iter().collect();
                    let tf = if sub == src_str.to_uppercase() {
                        Some(TextTransform::Upper)
                    } else if sub == src_str.to_lowercase() {
                        Some(TextTransform::Lower)
                    } else if sub == title_case(src_str) {
                        Some(TextTransform::TitleCase)
                    } else {
                        None
                    };
                    if let Some(transform) = tf {
                        consider(
                            Expr::WholeCol {
                                col: ci.col,
                                transform,
                            },
                            12 + ci.prox_cost,
                            (i, j),
                            Some((ci.col, 0, slen)),
                        );
                    }
                }
            }
        }
        if trimmed_len > 0 && trimmed_len < slen && trimmed_len <= m {
            for i in 0..=(m - trimmed_len) {
                let j = i + trimmed_len;
                if out0_chars[i..j] == ci.trimmed_chars[..] {
                    consider(
                        Expr::WholeCol {
                            col: ci.col,
                            transform: TextTransform::Trim,
                        },
                        11 + ci.prox_cost,
                        (i, j),
                        Some((ci.col, 0, slen)),
                    );
                }
            }
        }
        if ci.all_ascii_digits && slen <= 6 {
            if let Ok(sv) = src_str.parse::<u64>() {
                for i in 0..m {
                    for j in (i + 1)..=(i + 6).min(m) {
                        let dlen = j - i;
                        if dlen == slen || !out0_chars[i..j].iter().all(|c| c.is_ascii_digit()) {
                            continue;
                        }
                        let sub: String = out0_chars[i..j].iter().collect();
                        let Ok(dv) = sub.parse::<u64>() else { continue };
                        if sv != dv {
                            continue;
                        }
                        if dlen > slen && out0_chars[i] == '0' {
                            consider(
                                Expr::WholeCol {
                                    col: ci.col,
                                    transform: TextTransform::PadLeftZero(dlen),
                                },
                                14 + ci.prox_cost,
                                (i, j),
                                Some((ci.col, 0, slen)),
                            );
                        } else if slen > dlen && ci.chars[0] == '0' {
                            consider(
                                Expr::WholeCol {
                                    col: ci.col,
                                    transform: TextTransform::StripLeadingZeros,
                                },
                                14 + ci.prox_cost,
                                (i, j),
                                Some((ci.col, 0, slen)),
                            );
                        }
                    }
                }
            }
        }

        // 2) 子串匹配（原样 / 大小写变换）— 基于字符倒排索引 + 增量交集剪枝，避免 O(m³ · slen)
        if slen <= MAX_DAG_SUBSTR_LEN {
            let mut active: Vec<usize> = Vec::new();
            for i in 0..m {
                let Some(first_occs) = ci.lower_occs.get(&out0_lower[i]) else {
                    continue;
                };
                active.clear();
                active.extend_from_slice(first_occs);
                for j in (i + 1)..=m {
                    let dlen = j - i;
                    if dlen > slen {
                        break;
                    }
                    if dlen > 1 {
                        let next_lch = out0_lower[j - 1];
                        active.retain(|&a| a + dlen <= slen && ci.lower[a + dlen - 1] == next_lch);
                        if active.is_empty() {
                            break;
                        }
                    }
                    let sub_chars = &out0_chars[i..j];
                    let mut matches_found = 0usize;
                    for &a in &active {
                        dag_steps += 1;
                        if (dag_steps & 511) == 0
                            && (dag_steps >= MAX_DAG_STEPS
                                || started_at.elapsed().as_millis() >= MAX_DAG_MS)
                        {
                            break 'cols;
                        }
                        let b = a + dlen;
                        let exact = ci.chars[a..b] == *sub_chars;
                        let tf = if exact {
                            TextTransform::Identity
                        } else {
                            let raw: String = ci.chars[a..b].iter().collect();
                            let sub: String = sub_chars.iter().collect();
                            if raw.to_uppercase() == sub {
                                TextTransform::Upper
                            } else if raw.to_lowercase() == sub {
                                TextTransform::Lower
                            } else if title_case(&raw) == sub {
                                TextTransform::TitleCase
                            } else {
                                continue;
                            }
                        };
                        matches_found += 1;
                        if matches_found > 6 {
                            break;
                        }
                        let starts = start_pos_candidates(ci, a, multi_ex);
                        let ends = end_pos_candidates(ci, a, b, multi_ex);
                        for &(sp, sc) in &starts {
                            for &(ep, ec) in &ends {
                                if !multi_ex && is_single_char_noisy_slice(ci, a, b, sp, ep) {
                                    continue;
                                }
                                // 成对完整词法单元（如同一 TokenClass 的 Start..End）再给显著语义加分
                                let pair_bonus = match (sp, ep) {
                                    (Pos::TokenStart(c1, k1), Pos::TokenEnd(c2, k2))
                                        if c1 == c2 && k1 == k2 =>
                                    {
                                        -5
                                    }
                                    (Pos::TokenStart(c1, k1), Pos::TokenFirstCharEnd(c2, k2))
                                        if c1 == c2 && k1 == k2 =>
                                    {
                                        -4
                                    }
                                    (Pos::AbsFromStart(0), Pos::BeforeLiteral(ch, 1))
                                    | (Pos::AfterLiteral(ch, 1), Pos::AbsFromEnd(0))
                                    | (Pos::AfterLiteral(ch, -1), Pos::AbsFromEnd(0))
                                        if is_punct_delim(ch) =>
                                    {
                                        -3
                                    }
                                    (Pos::AbsFromEnd(_), Pos::AbsFromEnd(0)) => -1,
                                    _ => 0,
                                };
                                let total_cost =
                                    10 + sc + ec + pair_bonus + transform_cost(tf) + ci.prox_cost;
                                consider(
                                    Expr::Substr {
                                        col: ci.col,
                                        start: sp,
                                        end: ep,
                                        transform: tf,
                                    },
                                    total_cost,
                                    (i, j),
                                    Some((ci.col, a, b)),
                                );
                            }
                        }
                    }
                }
            }
        }

        // 3) 词法单元补零 / 去前导零（如 2025/3/5 -> 2025-03-05，2025-03-05 -> 2025年3月5日）
        if let Some((_, digit_spans)) = ci.tokens.iter().find(|(c, _)| *c == TokenClass::Digits) {
            for (idx, &(a, b)) in digit_spans.iter().enumerate() {
                let dlen = b - a;
                if dlen == 0 || dlen > 6 {
                    continue;
                }
                let raw: String = ci.chars[a..b].iter().collect();
                let Ok(sv) = raw.parse::<u64>() else { continue };
                for i in 0..m {
                    for j in (i + 1)..=(i + 6).min(m) {
                        if !out0_chars[i..j].iter().all(|c| c.is_ascii_digit()) {
                            continue;
                        }
                        let sub: String = out0_chars[i..j].iter().collect();
                        let Ok(dv) = sub.parse::<u64>() else { continue };
                        if sv != dv {
                            continue;
                        }
                        let tf = if j - i > dlen && out0_chars[i] == '0' {
                            TextTransform::PadLeftZero(j - i)
                        } else if dlen > j - i && ci.chars[a] == '0' {
                            TextTransform::StripLeadingZeros
                        } else {
                            continue;
                        };
                        for (k, ic) in signed_index_candidates(idx, digit_spans.len()) {
                            let cost = 18 + ic + transform_cost(tf) + ci.prox_cost;
                            consider(
                                Expr::Substr {
                                    col: ci.col,
                                    start: Pos::TokenStart(TokenClass::Digits, k),
                                    end: Pos::TokenEnd(TokenClass::Digits, k),
                                    transform: tf,
                                },
                                cost,
                                (i, j),
                                Some((ci.col, a, b)),
                            );
                        }
                    }
                }
            }
        }

        // 3.5) 财务小数/千分位数值规整匹配（如 "金额125.50元" -> 数值 125.5，"¥1,234.50" -> 1234.5）
        for cls in [TokenClass::FormattedNumber, TokenClass::Decimal] {
            if let Some((_, num_spans)) = ci.tokens.iter().find(|(c, _)| *c == cls) {
                for (idx, &(a, b)) in num_spans.iter().enumerate() {
                    let raw: String = ci.chars[a..b].iter().collect();
                    let canon = TextTransform::CanonicalNumber.apply(&raw);
                    if canon == raw || canon.is_empty() {
                        continue;
                    }
                    let cchars: Vec<char> = canon.chars().collect();
                    let cl = cchars.len();
                    if cl == 0 || cl > m {
                        continue;
                    }
                    for i in 0..=(m - cl) {
                        if out0_chars[i..i + cl] == cchars[..] {
                            for (k, ic) in signed_index_candidates(idx, num_spans.len()) {
                                let cost = 14 + ic + transform_cost(TextTransform::CanonicalNumber) + ci.prox_cost;
                                consider(
                                    Expr::Substr {
                                        col: ci.col,
                                        start: Pos::TokenStart(cls, k),
                                        end: Pos::TokenEnd(cls, k),
                                        transform: TextTransform::CanonicalNumber,
                                    },
                                    cost,
                                    (i, i + cl),
                                    Some((ci.col, a, b)),
                                );
                            }
                        }
                    }
                }
            }
        }

        // 4) 分隔符段去首尾空格（如 "张三 - 研发部" -> "研发部", "Doe, John" -> "John"）
        for (cls, spans) in &ci.tokens {
            let TokenClass::NonDelim(_) = cls else { continue };
            for (idx, &(a, b)) in spans.iter().enumerate() {
                let raw: String = ci.chars[a..b].iter().collect();
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.len() == raw.len() {
                    continue;
                }
                let tchars: Vec<char> = trimmed.chars().collect();
                let tl = tchars.len();
                if tl == 0 || tl > m {
                    continue;
                }
                for i in 0..=(m - tl) {
                    if out0_chars[i..i + tl] == tchars[..] {
                        for (k, ic) in signed_index_candidates(idx, spans.len()) {
                            let cost = 16 + ic + transform_cost(TextTransform::Trim) + ci.prox_cost;
                            consider(
                                Expr::Substr {
                                    col: ci.col,
                                    start: Pos::TokenStart(*cls, k),
                                    end: Pos::TokenEnd(*cls, k),
                                    transform: TextTransform::Trim,
                                },
                                cost,
                                (i, i + tl),
                                Some((ci.col, a, b)),
                            );
                        }
                    }
                }
            }
        }
    }

    // 5) 多示例序列编号（如 "1. 张三", "2. 李四" 或 "NO.001", "NO.002"）
    if examples.len() >= 2 {
        let (r0, _, _o0) = &examples[0];
        let (r1, _, o1) = &examples[1];
        if r1 != r0 {
            let d0 = find_token_spans(&out0_chars, TokenClass::Digits);
            let o1_chars: Vec<char> = o1.chars().collect();
            let d1 = find_token_spans(&o1_chars, TokenClass::Digits);
            let row_diff = i64::from(*r1) - i64::from(*r0);
            for &(a0, b0) in &d0 {
                let s0: String = out0_chars[a0..b0].iter().collect();
                let Ok(v0) = s0.parse::<i64>() else { continue };
                let pad0 = if b0 - a0 > 1 && out0_chars[a0] == '0' {
                    b0 - a0
                } else {
                    0
                };
                for &(a1, b1) in &d1 {
                    let s1: String = o1_chars[a1..b1].iter().collect();
                    let Ok(v1) = s1.parse::<i64>() else { continue };
                    let dv = v1 - v0;
                    if dv == 0 || dv % row_diff != 0 {
                        continue;
                    }
                    let step = dv / row_diff;
                    if step.abs() > 1000 {
                        continue;
                    }
                    let pad = if pad0 > 0 && b1 - a1 == pad0 { pad0 } else { 0 };
                    let expr = Expr::Sequence {
                        base_row: *r0,
                        start: v0,
                        step,
                        pad_width: pad,
                    };
                    consider(expr, 24, (a0, b0), None);
                }
            }
        }
    }

    let _ = o0_unused_guard(examples);
    best_by_key.into_values().collect()
}

#[inline]
fn o0_unused_guard(_: &[(u32, String, String)]) {}

fn merge_literals(exprs: Vec<Expr>) -> Vec<Expr> {
    let mut out: Vec<Expr> = Vec::with_capacity(exprs.len());
    for e in exprs {
        if let Expr::Literal(s) = e {
            if let Some(Expr::Literal(prev)) = out.last_mut() {
                prev.push_str(&s);
                continue;
            }
            out.push(Expr::Literal(s));
        } else {
            out.push(e);
        }
    }
    out
}

fn continuity_bonus(prev: Option<(u32, usize)>, cur: Option<(u32, usize, usize)>) -> i32 {
    let (Some((pc, pe)), Some((cc, ca, _))) = (prev, cur) else {
        return 0;
    };
    if pc != cc {
        return 0;
    }
    if ca == pe {
        -10
    } else if ca > pe {
        -4
    } else {
        0
    }
}

#[inline]
fn literal_char_cost(ch: char, continuing: bool) -> i32 {
    let base = if is_punct_delim(ch)
        || is_cjk_struct_anchor(ch)
        || matches!(
            ch,
            '*' | '•' | '·' | '!' | '?' | '！' | '？' | '"' | '\'' | '“' | '”' | '‘' | '’' | '%' | '‰'
        )
    {
        6
    } else {
        // 数字/字母/普通汉字作为字面量硬编码代价极高，确保能从源列提取时一律优先提取（例如 2025、03、J、01-12）
        48
    };
    if continuing { base } else { base + 4 }
}

fn synthesize_single_example(
    out0_chars: &[char],
    atoms: &[CandAtom],
) -> Option<Vec<Expr>> {
    let m = out0_chars.len();
    let mut by_start: Vec<Vec<usize>> = vec![Vec::new(); m];
    for (idx, a) in atoms.iter().enumerate() {
        by_start[a.out0_span.0].push(idx);
    }
    // 每个位置按 (last_col_end, used_non_lit) 维护最优路径（Beam 宽度上限 16）
    #[derive(Clone)]
    struct PathState {
        cost: i32,
        last_src: Option<(u32, usize)>,
        used_non_lit: bool,
        extracted_chars: usize,
        literal_chars: usize,
        in_lit: bool,
        steps: Vec<Expr>,
    }

    let mut dp: Vec<Vec<PathState>> = vec![Vec::new(); m + 1];
    dp[0].push(PathState {
        cost: 0,
        last_src: None,
        used_non_lit: false,
        extracted_chars: 0,
        literal_chars: 0,
        in_lit: false,
        steps: Vec::new(),
    });

    for pos in 0..m {
        if dp[pos].is_empty() {
            continue;
        }
        // 按成本排序并剪枝，保留不同 last_src 下的最佳状态
        dp[pos].sort_by_key(|s| s.cost);
        let mut kept: Vec<PathState> = Vec::new();
        for st in dp[pos].drain(..) {
            if kept.len() >= 16 {
                break;
            }
            let dup = kept.iter().any(|k| {
                k.last_src == st.last_src
                    && k.used_non_lit == st.used_non_lit
                    && k.in_lit == st.in_lit
            });
            if !dup {
                kept.push(st);
            }
        }
        for st in &kept {
            // 1) 尝试所有从 pos 出发的提取原子
            for &aidx in &by_start[pos] {
                let atom = &atoms[aidx];
                let next_pos = atom.out0_span.1;
                let bonus = continuity_bonus(st.last_src, atom.src0_span);
                let next_cost = st.cost + atom.cost + bonus;
                let mut steps = st.steps.clone();
                steps.push(atom.expr.clone());
                dp[next_pos].push(PathState {
                    cost: next_cost,
                    last_src: atom.src0_span.map(|(c, _, b)| (c, b)),
                    used_non_lit: true,
                    extracted_chars: st.extracted_chars + (next_pos - pos),
                    literal_chars: st.literal_chars,
                    in_lit: false,
                    steps,
                });
            }
            // 2) 单字符字面量边（标点/单位廉价，数字/字母/正文汉字硬编码高成本以优先源列提取）
            let lit_step = literal_char_cost(out0_chars[pos], st.in_lit);
            let mut steps = st.steps.clone();
            steps.push(Expr::Literal(out0_chars[pos].to_string()));
            dp[pos + 1].push(PathState {
                cost: st.cost + lit_step,
                last_src: st.last_src,
                used_non_lit: st.used_non_lit,
                extracted_chars: st.extracted_chars,
                literal_chars: st.literal_chars + 1,
                in_lit: true,
                steps,
            });
        }
    }

    let best = dp[m]
        .iter()
        .filter(|st| {
            if !st.used_non_lit || st.extracted_chars == 0 {
                return false;
            }
            // 防止单示例偶然命中 1 个字符且几乎全靠硬编码字面量糊弄（如 "apple" -> "xyzpqr"）
            if st.extracted_chars == 1 && st.literal_chars >= 4 {
                let single_is_whole_col = st
                    .steps
                    .iter()
                    .any(|e| matches!(e, Expr::WholeCol { .. }));
                if !single_is_whole_col {
                    return false;
                }
            }
            true
        })
        .min_by_key(|st| st.cost)?;

    Some(merge_literals(best.steps.clone()))
}

fn synthesize_multi_example(
    ctx: &DisplayCtx<'_>,
    examples: &[(u32, String, String)],
    atoms: &[CandAtom],
) -> Option<Vec<Expr>> {
    let out0: Vec<char> = examples[0].2.chars().collect();
    let out1: Vec<char> = examples[1].2.chars().collect();
    let (m0, m1) = (out0.len(), out1.len());
    if m0 == 0 || m1 == 0 || m0 > 200 || m1 > 200 {
        return None;
    }

    // 为每个原子预计算其在 out1 中的所有匹配起点
    let mut by_start0: Vec<Vec<(usize, Vec<usize>)>> = vec![Vec::new(); m0];
    for (idx, atom) in atoms.iter().enumerate() {
        let e1: Vec<char> = atom.evals[1].chars().collect();
        let l1 = e1.len();
        if l1 == 0 || l1 > m1 {
            continue;
        }
        let mut pos1s = Vec::new();
        for p in 0..=(m1 - l1) {
            if out1[p..p + l1] == e1[..] {
                pos1s.push(p);
            }
        }
        if !pos1s.is_empty() {
            by_start0[atom.out0_span.0].push((idx, pos1s));
        }
    }

    #[derive(Clone, Eq, PartialEq)]
    struct Node {
        cost: i32,
        i0: usize,
        i1: usize,
        last_src: Option<(u32, usize)>,
        in_lit: bool,
        used_non_lit: bool,
        steps: Vec<Expr>,
    }

    impl Ord for Node {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            self.cost
                .cmp(&other.cost)
                .then_with(|| (other.i0 + other.i1).cmp(&(self.i0 + self.i1)))
        }
    }
    impl PartialOrd for Node {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }

    let mut heap: BinaryHeap<Reverse<Node>> = BinaryHeap::new();
    let mut visited: HashMap<(usize, usize, Option<(u32, usize)>, bool, bool), i32> = HashMap::new();
    heap.push(Reverse(Node {
        cost: 0,
        i0: 0,
        i1: 0,
        last_src: None,
        in_lit: false,
        used_non_lit: false,
        steps: Vec::new(),
    }));

    let mut expansions = 0usize;
    while let Some(Reverse(cur)) = heap.pop() {
        if cur.i0 == m0 && cur.i1 == m1 {
            if !cur.used_non_lit {
                continue;
            }
            let merged = merge_literals(cur.steps);
            let rule = Rule::Program(merged.clone());
            if examples
                .iter()
                .all(|(r, s, want)| rule.apply_ctx(s, ctx, *r) == *want)
            {
                return Some(merged);
            }
            continue;
        }
        expansions += 1;
        if expansions > 8_000 {
            break;
        }
        let vkey = (cur.i0, cur.i1, cur.last_src, cur.in_lit, cur.used_non_lit);
        if visited.get(&vkey).is_some_and(|&old| old < cur.cost) {
            continue;
        }
        // 1) 提取原子边
        if cur.i0 < m0 {
            for (aidx, pos1s) in &by_start0[cur.i0] {
                if !pos1s.contains(&cur.i1) {
                    continue;
                }
                let atom = &atoms[*aidx];
                let j0 = atom.out0_span.1;
                let j1 = cur.i1 + atom.evals[1].chars().count();
                let bonus = continuity_bonus(cur.last_src, atom.src0_span);
                let next_cost = cur.cost + atom.cost + bonus;
                let next_last = atom.src0_span.map(|(c, _, b)| (c, b));
                let nkey = (j0, j1, next_last, false, true);
                if visited.get(&nkey).is_none_or(|&old| next_cost < old) {
                    visited.insert(nkey, next_cost);
                    let mut steps = cur.steps.clone();
                    steps.push(atom.expr.clone());
                    heap.push(Reverse(Node {
                        cost: next_cost,
                        i0: j0,
                        i1: j1,
                        last_src: next_last,
                        in_lit: false,
                        used_non_lit: true,
                        steps,
                    }));
                }
            }
        }
        // 2) 公共字面量字符边
        if cur.i0 < m0 && cur.i1 < m1 && out0[cur.i0] == out1[cur.i1] {
            let lit_step = literal_char_cost(out0[cur.i0], cur.in_lit);
            let next_cost = cur.cost + lit_step;
            let nkey = (cur.i0 + 1, cur.i1 + 1, cur.last_src, true, cur.used_non_lit);
            if visited.get(&nkey).is_none_or(|&old| next_cost < old) {
                visited.insert(nkey, next_cost);
                let mut steps = cur.steps.clone();
                steps.push(Expr::Literal(out0[cur.i0].to_string()));
                heap.push(Reverse(Node {
                    cost: next_cost,
                    i0: cur.i0 + 1,
                    i1: cur.i1 + 1,
                    last_src: cur.last_src,
                    in_lit: true,
                    used_non_lit: cur.used_non_lit,
                    steps,
                }));
            }
        }
    }
    None
}

fn synthesize_program(
    ctx: &DisplayCtx<'_>,
    examples: &[(u32, String, String)],
    cand_cols: &[u32],
    dst_col: u32,
) -> Option<Rule> {
    if examples.is_empty() || cand_cols.is_empty() {
        return None;
    }
    let atoms = collect_dag_atoms(ctx, examples, cand_cols, dst_col);
    if atoms.is_empty() {
        return None;
    }
    let exprs = if examples.len() == 1 {
        let out0_chars: Vec<char> = examples[0].2.chars().collect();
        synthesize_single_example(&out0_chars, &atoms)?
    } else {
        synthesize_multi_example(ctx, examples, &atoms)?
    };
    let rule = Rule::Program(exprs);
    if examples
        .iter()
        .all(|(r, s, want)| rule.apply_ctx(s, ctx, *r) == *want)
    {
        Some(rule)
    } else {
        None
    }
}

/// 根据示例单元格的类型与格式，决定写入的 `Cell` 值（数字/日期/文本）及建议数字格式。
fn build_typed_cell(
    out: &str,
    ctx: &DisplayCtx<'_>,
    dst_col: u32,
    row: u32,
    examples_all_numeric: bool,
    example_date_fmt: Option<&str>,
) -> (Cell, Option<String>) {
    let target_fmt = ctx
        .styles
        .map(|st| st.get(ctx.sheet.style_of(row, dst_col)).format.as_str())
        .unwrap_or("");
    if target_fmt.trim() == "@" {
        return (
            Cell {
                value: Value::Text(out.into()),
                formula: None,
            },
            None,
        );
    }
    if let Some(dfmt) = example_date_fmt {
        let parsed = parse_cell_input(out, target_fmt, ctx.date_system);
        if matches!(parsed.value, Value::Number(_))
            && parsed
                .auto_format
                .as_deref()
                .is_some_and(is_date_format)
        {
            let fmt = if target_fmt.is_empty() || target_fmt.eq_ignore_ascii_case("General") {
                Some(dfmt.to_string())
            } else {
                None
            };
            return (
                Cell {
                    value: parsed.value,
                    formula: None,
                },
                fmt,
            );
        }
    }
    if examples_all_numeric
        && out.strip_suffix('%').is_some_and(should_store_as_number)
    {
        let parsed = parse_cell_input(out, target_fmt, ctx.date_system);
        if matches!(parsed.value, Value::Number(_)) {
            let fmt = if target_fmt.is_empty() || target_fmt.eq_ignore_ascii_case("General") {
                parsed.auto_format
            } else {
                None
            };
            return (Cell { value: parsed.value, formula: None }, fmt);
        }
    }
    if examples_all_numeric && should_store_as_number(out) {
        if let Ok(n) = out.trim().parse::<f64>() {
            if n.is_finite() {
                return (
                    Cell {
                        value: Value::Number(n),
                        formula: None,
                    },
                    None,
                );
            }
        }
    }
    (
        Cell {
            value: Value::Text(out.into()),
            formula: None,
        },
        None,
    )
}

fn should_store_as_number(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    let body = t.strip_prefix('-').or_else(|| t.strip_prefix('+')).unwrap_or(t);
    if body.is_empty() {
        return false;
    }
    // 保留带前导零的编码（如 "00123"）和超长号段（如 18 位身份证/16 位银行卡）为文本
    let int_part = body.split('.').next().unwrap_or(body);
    if int_part.len() > 1 && int_part.starts_with('0') {
        return false;
    }
    let digit_count = body.bytes().filter(|b| b.is_ascii_digit()).count();
    if digit_count == 0 || digit_count > 15 {
        return false;
    }
    body.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && body.bytes().filter(|&b| b == b'.').count() <= 1
}

fn inspect_example_typing(
    ctx: &DisplayCtx<'_>,
    dst_col: u32,
    example_rows: &[u32],
) -> (bool, Option<String>) {
    if example_rows.is_empty() {
        return (false, None);
    }
    let mut all_numeric = true;
    let mut date_fmt: Option<String> = None;
    let mut all_date = true;
    for &r in example_rows {
        let Some(cell) = ctx.sheet.get(r, dst_col) else {
            all_numeric = false;
            all_date = false;
            continue;
        };
        if !matches!(cell.value, Value::Number(_)) {
            all_numeric = false;
            all_date = false;
            continue;
        }
        let fmt = ctx
            .styles
            .map(|st| st.get(ctx.sheet.style_of(r, dst_col)).format.as_str())
            .unwrap_or("");
        if fmt.trim() == "@" {
            all_numeric = false;
            all_date = false;
        } else if is_date_format(fmt) {
            if date_fmt.is_none() {
                date_fmt = Some(fmt.to_string());
            }
        } else {
            all_date = false;
        }
    }
    if all_date && date_fmt.is_some() {
        (false, date_fmt)
    } else {
        (all_numeric, None)
    }
}

/// 用 `dst_col` 里已有的示例反推规则，并填到 `r1..=r2` 的空目标格里（纯 `&mut Sheet` 兼容入口）。
pub fn flash_fill(
    sheet: &mut Sheet,
    src_col: u32,
    dst_col: u32,
    r1: u32,
    r2: u32,
    aux_col: Option<u32>,
) -> Result<FlashFill, String> {
    let plan = planning::plan_explicit_flash_fill(
        &DisplayCtx::from_sheet(sheet), src_col, dst_col, r1, r2, aux_col, None, None, Default::default(),
    )?;
    let filled = plan.writes.len();
    for w in plan.writes {
        sheet.set(w.row, w.col, w.cell);
    }
    Ok(FlashFill { rule: plan.rule, filled })
}

/// Ctrl+E 一键自动快速填充（`&mut Sheet` 兼容入口）：
/// 自动探测相邻数据列和连续行范围，推断规则并填充所有空白目标格，返回 `(FlashFill, 实际写入坐标列表)`。
pub fn auto_flash_fill(
    sheet: &mut Sheet,
    dst_col: u32,
    anchor_row: u32,
) -> Result<(FlashFill, Vec<(u32, u32)>), String> {
    let plan = {
        let ctx = DisplayCtx::from_sheet(sheet);
        planning::plan_auto_flash_fill_ctx(
            &ctx,
            (anchor_row, dst_col, anchor_row, dst_col),
            (anchor_row, dst_col),
            None,
            None,
            Default::default(),
        )?
    };
    let mut written = Vec::with_capacity(plan.writes.len());
    for w in plan.writes {
        sheet.set(w.row, w.col, w.cell);
        written.push((w.row, w.col));
    }
    let filled = written.len();
    Ok((
        FlashFill {
            rule: plan.rule,
            filled,
        },
        written,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::CellStyle;

    fn sheet_with(rows: &[(&str, &str, &str)]) -> Sheet {
        let mut sh = Sheet::new("S");
        for (i, (a, b, c)) in rows.iter().enumerate() {
            let r = i as u32;
            sh.set(r, 0, Cell { value: Value::Text((*a).into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Text((*b).into()), formula: None });
            sh.set(r, 2, Cell { value: Value::Text((*c).into()), formula: None });
        }
        sh
    }

    #[test]
    fn learns_suffix_after_dash() {
        let mut sh = sheet_with(&[
            ("张三-研发部", "研发部", ""),
            ("李四-销售部", "", ""),
            ("王五-研发部", "", ""),
        ]);
        let out = flash_fill(&mut sh, 0, 1, 0, 2, None).unwrap();
        assert_eq!(out.rule, Rule::AfterFirst('-'));
        assert_eq!(out.filled, 2);
        assert_eq!(sh.value(1, 1).display(), "销售部");
        assert_eq!(sh.value(2, 1).display(), "研发部");
    }

    #[test]
    fn learns_digits_only() {
        let mut sh = sheet_with(&[
            ("订单 A-1001", "1001", ""),
            ("订单 B-2002", "", ""),
        ]);
        let out = flash_fill(&mut sh, 0, 1, 0, 1, None).unwrap();
        assert_eq!(out.rule, Rule::Digits);
        assert_eq!(sh.value(1, 1).display(), "2002");
    }

    #[test]
    fn learns_concat_from_aux_column() {
        let mut sh = Sheet::new("S");
        sh.set(0, 0, Cell { value: Value::Text("张".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("三".into()), formula: None });
        sh.set(0, 2, Cell { value: Value::Text("张三".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("李".into()), formula: None });
        sh.set(1, 1, Cell { value: Value::Text("四".into()), formula: None });
        let out = flash_fill(&mut sh, 0, 2, 0, 1, Some(1)).unwrap();
        assert_eq!(out.rule, Rule::Join(1), "示例「张三」没有分隔符 → 直接拼接");
        assert_eq!(sh.value(1, 2).display(), "李四");
    }

    #[test]
    fn refuses_without_examples() {
        let mut sh = sheet_with(&[("甲", "", ""), ("乙", "", "")]);
        let err = flash_fill(&mut sh, 0, 1, 0, 1, None).unwrap_err();
        assert!(err.contains("示例"), "{err}");
    }

    #[test]
    fn refuses_when_no_rule_matches() {
        let mut sh = sheet_with(&[("abc", "xyz", ""), ("abd", "", "")]);
        let err = flash_fill(&mut sh, 0, 1, 0, 1, None).unwrap_err();
        assert!(err.contains("推不出"), "{err}");
    }

    #[test]
    fn does_not_overwrite_existing_targets() {
        let mut sh = sheet_with(&[
            ("A-1", "1", ""),
            ("B-2", "2", ""),
            ("C-3", "", ""),
        ]);
        let out = flash_fill(&mut sh, 0, 1, 0, 2, None).unwrap();
        assert_eq!(out.filled, 1, "只填空格");
        assert_eq!(sh.value(1, 1).display(), "2", "已有内容不动");
        assert_eq!(sh.value(2, 1).display(), "3");
    }

    #[test]
    fn learns_advanced_templates_masks_and_multi_col() {
        // 1) 模板包装：zhangsan -> zhangsan@corp.com
        let mut sh = sheet_with(&[
            ("zhangsan", "zhangsan@corp.com", ""),
            ("lisi", "", ""),
        ]);
        let out = flash_fill(&mut sh, 0, 1, 0, 1, None).unwrap();
        assert_eq!(out.filled, 1);
        assert_eq!(sh.value(1, 1).display(), "lisi@corp.com");

        // 2) 手机号脱敏：13812345678 -> 138****5678
        let mut sh2 = sheet_with(&[
            ("13812345678", "138****5678", ""),
            ("13987654321", "", ""),
        ]);
        let out2 = flash_fill(&mut sh2, 0, 1, 0, 1, None).unwrap();
        assert_eq!(out2.filled, 1);
        assert_eq!(sh2.value(1, 1).display(), "139****4321");

        // 3) Ctrl+E 多列模板自动拼接：A="张", B="三", C="研发" -> D="张三(研发)"
        let mut sh3 = Sheet::new("S");
        sh3.set(0, 0, Cell { value: Value::Text("张".into()), formula: None });
        sh3.set(0, 1, Cell { value: Value::Text("三".into()), formula: None });
        sh3.set(0, 2, Cell { value: Value::Text("研发".into()), formula: None });
        sh3.set(0, 3, Cell { value: Value::Text("张三(研发)".into()), formula: None });
        sh3.set(1, 0, Cell { value: Value::Text("李".into()), formula: None });
        sh3.set(1, 1, Cell { value: Value::Text("四".into()), formula: None });
        sh3.set(1, 2, Cell { value: Value::Text("财务".into()), formula: None });
        let (out3, written) = auto_flash_fill(&mut sh3, 3, 1).unwrap();
        assert_eq!(out3.filled, 1);
        assert_eq!(written, vec![(1, 3)]);
        assert_eq!(sh3.value(1, 3).display(), "李四(财务)");
    }

    #[test]
    fn wps_id_card_birthday_and_phone_grouping() {
        // 身份证提取出生日期（即使月份 "01" 在前 6 位也重复出现，连续性偏好仍应精准命中 10..12！）
        let mut sh = sheet_with(&[
            ("110101199001123456", "1990-01-12", ""),
            ("31010419851123001X", "", ""),
            ("440305200207089999", "", ""),
        ]);
        let (out, _) = auto_flash_fill(&mut sh, 1, 1).unwrap();
        assert_eq!(out.filled, 2);
        assert_eq!(sh.value(1, 1).display(), "1985-11-23");
        assert_eq!(sh.value(2, 1).display(), "2002-07-08");

        // 手机号 3-4-4 分段（含重复 0）
        let mut sh2 = sheet_with(&[
            ("13800001234", "138-0000-1234", ""),
            ("15987654321", "", ""),
        ]);
        auto_flash_fill(&mut sh2, 1, 1).unwrap();
        assert_eq!(sh2.value(1, 1).display(), "159-8765-4321");
    }

    #[test]
    fn wps_chinese_address_decimal_and_mixed_extraction() {
        // 中文地址按「市」「区」提取区县（单示例即可泛化到不同字数区名）
        let mut sh = sheet_with(&[
            ("北京市朝阳区建国路88号", "朝阳区", ""),
            ("上海市浦东新区陆家嘴1号", "", ""),
            ("广州市天河区体育西路", "", ""),
        ]);
        auto_flash_fill(&mut sh, 1, 1).unwrap();
        assert_eq!(sh.value(1, 1).display(), "浦东新区");
        assert_eq!(sh.value(2, 1).display(), "天河区");

        // 混合文本提取小数金额
        let mut sh2 = sheet_with(&[
            ("苹果Apple金额125.50元", "125.50", ""),
            ("香蕉Banana金额9.8元", "", ""),
        ]);
        auto_flash_fill(&mut sh2, 1, 1).unwrap();
        assert_eq!(sh2.value(1, 1).display(), "9.8");

        // 中英数混合提取第一段中文 / 第一段英文
        let mut sh3 = sheet_with(&[
            ("张三13812345678北京", "张三", ""),
            ("欧阳明日13900001111上海", "", ""),
        ]);
        auto_flash_fill(&mut sh3, 1, 1).unwrap();
        assert_eq!(sh3.value(1, 1).display(), "欧阳明日");

        let mut sh4 = sheet_with(&[
            ("Apple苹果100个", "Apple", ""),
            ("Banana香蕉200个", "", ""),
        ]);
        auto_flash_fill(&mut sh4, 1, 1).unwrap();
        assert_eq!(sh4.value(1, 1).display(), "Banana");
    }

    #[test]
    fn wps_reorder_initials_multi_col_substrings_and_dates() {
        // 姓名倒序与首字母缩写：Doe, John -> J. Doe
        let mut sh = sheet_with(&[
            ("Doe, John", "J. Doe", ""),
            ("Smith, Alice", "", ""),
        ]);
        auto_flash_fill(&mut sh, 1, 1).unwrap();
        assert_eq!(sh.value(1, 1).display(), "A. Smith");

        // 段倒序重排：张三-研发部 -> 研发部：张三
        let mut sh2 = sheet_with(&[
            ("张三-研发部", "研发部：张三", ""),
            ("欧阳修-市场运营部", "", ""),
        ]);
        auto_flash_fill(&mut sh2, 1, 1).unwrap();
        assert_eq!(sh2.value(1, 1).display(), "市场运营部：欧阳修");

        // 多列子串组合：A="张三", B="13812345678" -> C="张(5678)"
        let mut sh3 = sheet_with(&[
            ("张三", "13812345678", "张(5678)"),
            ("李四", "13987654321", ""),
        ]);
        auto_flash_fill(&mut sh3, 2, 1).unwrap();
        assert_eq!(sh3.value(1, 2).display(), "李(4321)");

        // 日期零补齐与去零重排
        let mut sh4 = sheet_with(&[
            ("2025/3/5", "2025-03-05", ""),
            ("2025/12/8", "", ""),
        ]);
        auto_flash_fill(&mut sh4, 1, 1).unwrap();
        assert_eq!(sh4.value(1, 1).display(), "2025-12-08");

        let mut sh5 = sheet_with(&[
            ("2025-03-05", "2025年3月5日", ""),
            ("2025-10-08", "", ""),
        ]);
        auto_flash_fill(&mut sh5, 1, 1).unwrap();
        assert_eq!(sh5.value(1, 1).display(), "2025年10月8日");

        // 路径提取文件名（不同层级数）：a/b/c/file1.txt -> file1
        let mut sh6 = sheet_with(&[
            ("a/b/c/file1.txt", "file1", ""),
            ("x/y/report_2025.xlsx", "", ""),
        ]);
        auto_flash_fill(&mut sh6, 1, 1).unwrap();
        assert_eq!(sh6.value(1, 1).display(), "report_2025");

        // 替换与移除字符
        let mut sh7 = sheet_with(&[
            ("A-B-C", "ABC", ""),
            ("X-Y-Z-W", "", ""),
        ]);
        auto_flash_fill(&mut sh7, 1, 1).unwrap();
        assert_eq!(sh7.value(1, 1).display(), "XYZW");
    }

    #[test]
    fn workbook_formatted_dates_headers_and_numeric_typing() {
        let mut wb = Workbook::new_blank();
        let date_sid = wb.styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        }) as u16;
        let bold_sid = wb.styles.intern(CellStyle {
            bold: true,
            ..Default::default()
        }) as u16;
        {
            let sh = wb.sheet_mut(0);
            // 表头行（B1 为空！不应被误填）
            sh.set(0, 0, Cell { value: Value::Text("日期".into()), formula: None });
            sh.set_style(0, 0, bold_sid);
            // Excel 序列号：45731 = 2025-03-15, 45767 = 2025-04-20
            sh.set(1, 0, Cell { value: Value::Number(45731.0), formula: None });
            sh.set_style(1, 0, date_sid);
            sh.set(2, 0, Cell { value: Value::Number(45767.0), formula: None });
            sh.set_style(2, 0, date_sid);
            // B2 示例："2025年03月"
            sh.set(1, 1, Cell { value: Value::Text("2025年03月".into()), formula: None });
        }
        let plan = plan_auto_flash_fill_in_workbook(&wb, 0, (2, 1, 2, 1), (2, 1), None, None).unwrap();
        assert_eq!(plan.writes.len(), 1, "表头行 B1 不得被误填，只填 B3");
        assert_eq!(plan.writes[0].row, 2);
        assert_eq!(plan.writes[0].text, "2025年04月");

        // 数值提取应保留 Value::Number 以便 SUM 直接汇总（含末尾零与千分位金额规整）
        let mut wb2 = Workbook::new_blank();
        {
            let sh = wb2.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("发票¥1,234.50元".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("发票¥89,000.00元".into()), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("发票¥9.8元".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Number(1234.5), formula: None });
        }
        let plan2 = plan_auto_flash_fill_in_workbook(&wb2, 0, (1, 1, 1, 1), (1, 1), None, None).unwrap();
        assert_eq!(plan2.writes.len(), 2);
        assert_eq!(plan2.writes[0].cell.value, Value::Number(89000.0));
        assert_eq!(plan2.writes[1].cell.value, Value::Number(9.8));
    }

    #[test]
    fn iterative_refinement_and_explicit_range_with_above_example() {
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("张三-研发部".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("李四-财务部".into()), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("王五-市场部".into()), formula: None });
            sh.set(3, 0, Cell { value: Value::Text("合计".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("研发部".into()), formula: None });
        }
        // 用户在 B1 写示例，显式框选空区域 B2:B3 按 Ctrl+E -> 只填 B2:B3，不碰 B4 合计行
        let plan = plan_auto_flash_fill_in_workbook(&wb, 0, (1, 1, 2, 1), (1, 1), None, None).unwrap();
        assert_eq!(plan.writes.len(), 2);
        assert_eq!(plan.writes[0].row, 1);
        assert_eq!(plan.writes[0].text, "财务部");
        assert_eq!(plan.writes[1].row, 2);
        assert_eq!(plan.writes[1].text, "市场部");

        // 二次修正消歧：先只有 1 个示例 "100-200" -> "200"（单示例按后段），用户把第 2 行改为前段后重填
        let mut wb2 = Workbook::new_blank();
        {
            let sh = wb2.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("A1-10-X".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("B22-20-Y".into()), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("C333-30-Z".into()), formula: None });
            // 假设初次填充把 row1/row2 错填了，用户修改了 row1 为 "B22-20"，row0 原示例为 "A1-10"
            sh.set(0, 1, Cell { value: Value::Text("A1-10".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Text("B22-20".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Text("错误旧值".into()), formula: None });
        }
        let mut overwrite = HashSet::new();
        overwrite.insert(2);
        let plan2 = plan_auto_flash_fill_in_workbook(
            &wb2,
            0,
            (0, 1, 2, 1),
            (1, 1),
            Some(&[0, 1]),
            Some(&overwrite),
        )
        .unwrap();
        assert_eq!(plan2.writes.len(), 1);
        assert_eq!(plan2.writes[0].row, 2);
        assert_eq!(plan2.writes[0].text, "C333-30");
    }
}
