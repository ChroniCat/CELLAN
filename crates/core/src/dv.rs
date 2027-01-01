//! 数据验证：整数/小数/序列/日期/时间/文本长度/自定义公式。
//!
//! 语义对齐 Excel：序列类型可以内联写 "甲,乙,丙"，也可以引用区域（$A$1:$A$5）；
//! 校验失败时拒绝写入（Excel 里是弹「重试/取消」，这里保持编辑框并提示原因）。

#[path = "dv_portable.rs"]
mod portable;
#[cfg(test)]
#[path = "dv_offset_tests.rs"]
mod offset_tests;
pub use portable::excel_multiselect_copy;

use crate::formula::{NameScope, dv_source::ListPass};
use crate::model::{Sheet, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum DvKind {
    Any,
    Whole,
    Decimal,
    List,
    Date,
    Time,
    TextLength,
    Custom,
}

impl DvKind {
    pub fn label(&self) -> &'static str {
        match self {
            DvKind::Any => "任何值",
            DvKind::Whole => "整数",
            DvKind::Decimal => "小数",
            DvKind::List => "序列",
            DvKind::Date => "日期",
            DvKind::Time => "时间",
            DvKind::TextLength => "文本长度",
            DvKind::Custom => "自定义",
        }
    }
    pub fn from_xml(s: &str) -> Self {
        match s {
            "whole" => DvKind::Whole,
            "decimal" => DvKind::Decimal,
            "list" => DvKind::List,
            "date" => DvKind::Date,
            "time" => DvKind::Time,
            "textLength" => DvKind::TextLength,
            "custom" => DvKind::Custom,
            _ => DvKind::Any,
        }
    }
    pub fn to_xml(&self) -> &'static str {
        match self {
            DvKind::Any => "none",
            DvKind::Whole => "whole",
            DvKind::Decimal => "decimal",
            DvKind::List => "list",
            DvKind::Date => "date",
            DvKind::Time => "time",
            DvKind::TextLength => "textLength",
            DvKind::Custom => "custom",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum DvOp {
    Between,
    NotBetween,
    Equal,
    NotEqual,
    Greater,
    Less,
    GreaterEq,
    LessEq,
}

impl DvOp {
    pub fn label(&self) -> &'static str {
        match self {
            DvOp::Between => "介于",
            DvOp::NotBetween => "不介于",
            DvOp::Equal => "等于",
            DvOp::NotEqual => "不等于",
            DvOp::Greater => "大于",
            DvOp::Less => "小于",
            DvOp::GreaterEq => "大于等于",
            DvOp::LessEq => "小于等于",
        }
    }
    pub fn from_xml(s: &str) -> Self {
        match s {
            "notBetween" => DvOp::NotBetween,
            "equal" => DvOp::Equal,
            "notEqual" => DvOp::NotEqual,
            "greaterThan" => DvOp::Greater,
            "lessThan" => DvOp::Less,
            "greaterThanOrEqual" => DvOp::GreaterEq,
            "lessThanOrEqual" => DvOp::LessEq,
            _ => DvOp::Between,
        }
    }
    pub fn to_xml(&self) -> &'static str {
        match self {
            DvOp::Between => "between",
            DvOp::NotBetween => "notBetween",
            DvOp::Equal => "equal",
            DvOp::NotEqual => "notEqual",
            DvOp::Greater => "greaterThan",
            DvOp::Less => "lessThan",
            DvOp::GreaterEq => "greaterThanOrEqual",
            DvOp::LessEq => "lessThanOrEqual",
        }
    }
    pub fn needs_pair(&self) -> bool {
        matches!(self, DvOp::Between | DvOp::NotBetween)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum DvStyle {
    Stop,
    Warning,
    Information,
}

impl DvStyle {
    pub fn label(&self) -> &'static str {
        match self {
            DvStyle::Stop => "停止",
            DvStyle::Warning => "警告",
            DvStyle::Information => "信息",
        }
    }
    pub fn from_xml(s: &str) -> Self {
        match s {
            "warning" => DvStyle::Warning,
            "information" => DvStyle::Information,
            _ => DvStyle::Stop,
        }
    }
    pub fn to_xml(&self) -> &'static str {
        match self {
            DvStyle::Stop => "stop",
            DvStyle::Warning => "warning",
            DvStyle::Information => "information",
        }
    }
}

/// 校验结果的处置：通过、静默放行、停止（留在编辑框）、警告（问是/否/取消）、
/// 信息（先提示再接受）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DvVerdict {
    Accept,
    AcceptSilently,
    Reject,
    AskWarning,
    InformThenAccept,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Encode per-option custom RGB overrides (`option_colors`) into a compact, XML-attribute-safe
/// percent-escaped `label=RRGGBB,...` string (lossless for arbitrary UTF-8 including `,`, `=`, `%`).
pub fn encode_option_colors_attr(colors: &[(String, [u8; 3])]) -> String {
    let mut out = String::new();
    for (i, (label, rgb)) in colors.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        for ch in label.chars() {
            match ch {
                '%' => out.push_str("%25"),
                '=' => out.push_str("%3D"),
                ',' => out.push_str("%2C"),
                '\n' => out.push_str("%0A"),
                '\r' => out.push_str("%0D"),
                '\t' => out.push_str("%09"),
                _ => out.push(ch),
            }
        }
        out.push_str(&format!("={:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]));
    }
    out
}

/// Decode `cln:optionColors` attribute emitted by [`encode_option_colors_attr`].
pub fn decode_option_colors_attr(raw: &str) -> Vec<(String, [u8; 3])> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for entry in raw.split(',') {
        let Some((k_enc, hex)) = entry.rsplit_once('=') else {
            continue;
        };
        let hex = hex.trim();
        if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let (Some(h0), Some(h1), Some(h2)) = (hex.get(0..2), hex.get(2..4), hex.get(4..6)) else {
            continue;
        };
        let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(h0, 16),
            u8::from_str_radix(h1, 16),
            u8::from_str_radix(h2, 16),
        ) else {
            continue;
        };
        let mut label = String::with_capacity(k_enc.len());
        let bytes = k_enc.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'%'
                && i + 2 < bytes.len()
                && bytes[i + 1].is_ascii_hexdigit()
                && bytes[i + 2].is_ascii_hexdigit()
                && let Some(sub) = k_enc.get(i + 1..i + 3)
                && let Ok(code) = u8::from_str_radix(sub, 16)
                && code < 0x80
            {
                label.push(code as char);
                i += 3;
                continue;
            }
            let Some(ch) = k_enc.get(i..).and_then(|s| s.chars().next()) else {
                break;
            };
            label.push(ch);
            i += ch.len_utf8();
        }
        if !label.is_empty() && !out.iter().any(|(k, _)| k == &label) {
            out.push((label, [r, g, b]));
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct DataValidation {
    pub ranges: Vec<(u32, u32, u32, u32)>,
    pub kind: DvKind,
    pub op: DvOp,
    pub f1: String,
    pub f2: String,
    pub allow_blank: bool,
    /// false 表示隐藏下拉箭头（Excel 的 showDropDown="1" 反而是「不显示」）
    pub show_dropdown: bool,
    #[serde(default)]
    pub multi_select: bool,
    /// 启用选项彩色胶囊标签样式（下拉项与单元格展示均生效，不影响单元格底层真实值）
    #[serde(default, skip_serializing_if = "is_false")]
    pub pill_style: bool,
    /// 单项自定义胶囊配色 `(选项文本, [R, G, B])`
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub option_colors: Vec<(String, [u8; 3])>,
    /// 多级联动下级规则标记：上游父格变更导致当前值失效时自动清空
    #[serde(default, skip_serializing_if = "is_false")]
    pub cascade_clear: bool,
    pub error_style: DvStyle,
    /// showErrorMessage；关掉时 Excel 不拦输入
    pub show_error: bool,
    /// showInputMessage；选中单元格时显示输入提示
    pub show_prompt: bool,
    pub error_title: String,
    pub error_msg: String,
    pub prompt_title: String,
    pub prompt_msg: String,
}

/// Semicolons separate selections. Escape literal semicolons and backslashes
/// so source values (including whitespace and punctuation) round-trip exactly.
pub fn selected_items(text: &str) -> Vec<String> {
    if text.is_empty() { return Vec::new(); }
    let mut items = Vec::new();
    let mut part = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if matches!(chars.peek(), Some('\\' | ';')) => part.push(chars.next().unwrap()),
            ';' => {
                items.push(std::mem::take(&mut part));
                if chars.peek() == Some(&' ') { chars.next(); }
            }
            _ => part.push(ch),
        }
    }
    items.push(part);
    items
}

fn valid_selection(text: &str, allowed: impl Fn(&str) -> bool) -> bool {
    valid_selected_items(&selected_items(text), allowed)
}

pub fn valid_selected_items(items: &[String], allowed: impl Fn(&str) -> bool) -> bool {
    let mut seen = std::collections::HashSet::new();
    !items.is_empty() && items.iter().all(|s| !s.is_empty() && allowed(s) && seen.insert(s.as_str()))
}

pub fn toggle_selected(text: &str, selected: &str) -> String {
    let mut items = selected_items(text);
    if items.iter().any(|s| s == selected) {
        items.retain(|s| s != selected);
    } else { items.push(selected.to_owned()); }
    encode_selected(items)
}

pub fn encode_selected(items: Vec<String>) -> String {
    encode_selected_for_grid(items.iter().map(String::as_str), false).expect("unlimited")
}

/// 按最终写入的转义文本计量。仅旧版 XLS 有此限制，超长时不继续取得剩余选项。
pub fn encode_selected_for_grid<'a>(items: impl IntoIterator<Item = &'a str>, xls: bool) -> Option<String> {
    let mut out = String::new();
    let mut units = 0;
    let mut append = |s: &str| {
        if xls {
            use crate::cell_text::CELL_TEXT_MAX_UTF16;
            let left = CELL_TEXT_MAX_UTF16 - units;
            units = crate::capacity::checked_total(
                units, s.encode_utf16().take(left + 1).count(), 1, CELL_TEXT_MAX_UTF16,
            )?;
        }
        out.push_str(s);
        Some(())
    };
    for (i, item) in items.into_iter().enumerate() {
        if i != 0 { append("; ")?; }
        let mut start = 0;
        for (idx, _) in item.match_indices([';', '\\']) {
            append(&item[start..idx])?;
            append("\\")?;
            start = idx;
        }
        append(&item[start..])?;
    }
    Some(out)
}

/// Short form used in the validation editor and the corresponding Excel formula.
/// A tilde is an escape only for COUNTIF criteria that actually contain * or ?.
/// Excel's custom rule takes one formula. Keep both forms together internally so
/// translation and clipping can move all relative references consistently.
pub fn duplicate_check_formulas(range: &str, cell: &str) -> (String, String) {
    let compact = format!("=COUNTIF({range},{cell})<=1");
    let guarded = format!(
        r#"=COUNTIF({range},IF(ISTEXT({cell}),"="&IF(OR(ISNUMBER(FIND("*",{cell})),ISNUMBER(FIND("?",{cell}))),SUBSTITUTE(SUBSTITUTE(SUBSTITUTE({cell},"~","~~"),"*","~*"),"?","~?"),{cell}),{cell}))<=1"#
    );
    (compact, guarded)
}

fn duplicate_check_pair(short: &str, guarded: &str) -> bool {
    if short.len() > 64 || guarded.is_empty() {
        return false;
    }
    let Some((range, cell)) = short.strip_prefix('=').unwrap_or(short)
        .strip_prefix("COUNTIF(").and_then(|s| s.strip_suffix(")<=1"))
        .and_then(|s| s.split_once(',')) else { return false };
    if !range.contains(':') || !range.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'$' | b':'))
        || cell.is_empty() || !cell.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return false;
    }
    let expected = duplicate_check_formulas(range, cell).1;
    guarded == expected || Some(guarded) == expected.strip_prefix('=')
}

impl DataValidation {
    /// The shortcut carries a compact formula for compatibility and the
    /// expanded, literal COUNTIF predicate edited and evaluated by Excel.
    pub fn has_literal_duplicate_check(&self) -> bool {
        self.kind == DvKind::Custom && duplicate_check_pair(&self.f1, &self.f2)
    }

    /// 判断两条数据验证规则除应用区域 `ranges` 外是否完全一致（粘贴验证合并规则时避免削弱停止/提示配置）。
    pub fn same_rule(&self, other: &Self) -> bool {
        let Self {
            ranges: _,
            kind,
            op,
            f1,
            f2,
            allow_blank,
            show_dropdown,
            multi_select,
            pill_style,
            option_colors,
            cascade_clear,
            error_style,
            show_error,
            show_prompt,
            error_title,
            error_msg,
            prompt_title,
            prompt_msg,
        } = self;
        *kind == other.kind
            && *op == other.op
            && *f1 == other.f1
            && *f2 == other.f2
            && *allow_blank == other.allow_blank
            && *multi_select == other.multi_select
            && *pill_style == other.pill_style
            && *option_colors == other.option_colors
            && *cascade_clear == other.cascade_clear
            && *show_dropdown == other.show_dropdown
            && *error_style == other.error_style
            && *show_error == other.show_error
            && *show_prompt == other.show_prompt
            && *error_title == other.error_title
            && *error_msg == other.error_msg
            && *prompt_title == other.prompt_title
            && *prompt_msg == other.prompt_msg
    }

    /// 不合规值的处置。show_error=false 时静默放行（Excel 的行为），
    /// 否则按 errorStyle 分停止/警告/信息。
    pub fn verdict(&self, valid: bool) -> DvVerdict {
        if valid {
            return DvVerdict::Accept;
        }
        if !self.show_error {
            return DvVerdict::AcceptSilently;
        }
        match self.error_style {
            DvStyle::Stop => DvVerdict::Reject,
            DvStyle::Warning => DvVerdict::AskWarning,
            DvStyle::Information => DvVerdict::InformThenAccept,
        }
    }

    /// 选中格要显示的输入提示；开关关掉或内容为空时不显示。
    pub fn prompt_text(&self) -> Option<String> {
        if !self.show_prompt {
            return None;
        }
        let t = self.prompt_title.trim();
        let m = self.prompt_msg.trim();
        if t.is_empty() && m.is_empty() {
            return None;
        }
        Some(match (t.is_empty(), m.is_empty()) {
            (false, false) => format!("{t}\n{m}"),
            (false, true) => t.to_string(),
            _ => m.to_string(),
        })
    }

    /// 允许任何值时，输入提示仍是独立的验证设置，隐藏提示不等于删除内容。
    pub fn is_empty_rule(&self) -> bool {
        self.kind == DvKind::Any && self.prompt_title.is_empty() && self.prompt_msg.is_empty()
    }

    /// 校验该规则时是否需要调用公式求值器（自定义公式或非常量阈值公式）。
    pub fn needs_formula_eval(&self, sys: crate::model::DateSystem) -> bool {
        match self.kind {
            DvKind::Any | DvKind::List => false,
            DvKind::Custom => !self.f1.trim().is_empty(),
            DvKind::Whole | DvKind::Decimal | DvKind::Date | DvKind::Time | DvKind::TextLength => {
                parse_bound_in(&self.f1, sys).is_none()
                    || (self.op.needs_pair() && parse_bound_in(&self.f2, sys).is_none())
            }
        }
    }
}

impl Default for DataValidation {
    fn default() -> Self {
        Self {
            ranges: Vec::new(),
            kind: DvKind::Any,
            op: DvOp::Between,
            f1: String::new(),
            f2: String::new(),
            allow_blank: true,
            show_dropdown: true,
            multi_select: false,
            pill_style: false,
            option_colors: Vec::new(),
            cascade_clear: false,
            error_style: DvStyle::Stop,
            show_error: true,
            show_prompt: true,
            error_title: "输入值非法".into(),
            error_msg: "此单元格的值不符合验证规则".into(),
            prompt_title: String::new(),
            prompt_msg: String::new(),
        }
    }
}

pub fn in_ranges(ranges: &[(u32, u32, u32, u32)], r: u32, c: u32) -> bool {
    ranges.iter().any(|(r1, c1, r2, c2)| r >= *r1 && r <= *r2 && c >= *c1 && c <= *c2)
}

/// Sorted row-interval index for `O(log M)` `DataValidation` lookup on sheets with many rules.
#[derive(Clone, Debug, Default)]
pub struct DvIndex {
    ranges: Vec<(u32, u32, u32, u32, usize)>,
    ends: Vec<u32>,
}

impl DvIndex {
    pub fn new(list: &[DataValidation]) -> Self {
        let mut ranges: Vec<(u32, u32, u32, u32, usize)> = list
            .iter()
            .enumerate()
            .flat_map(|(idx, dv)| {
                dv.ranges
                    .iter()
                    .filter_map(move |&(r1, c1, r2, c2)| (r1 <= r2 && c1 <= c2).then_some((r1, r2, c1, c2, idx)))
            })
            .collect();
        ranges.sort_unstable_by_key(|&(r1, r2, _, _, idx)| (r1, idx, r2));
        let mut max_end = 0u32;
        let ends = ranges
            .iter()
            .map(|&(_, r2, _, _, _)| {
                max_end = max_end.max(r2);
                max_end
            })
            .collect();
        Self { ranges, ends }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    #[inline]
    pub fn find_idx(&self, r: u32, c: u32) -> Option<usize> {
        if self.ranges.is_empty() {
            return None;
        }
        let start = self.ends.partition_point(|&end| end < r);
        let end = self.ranges.partition_point(|&(r1, _, _, _, _)| r1 <= r);
        let mut best: Option<usize> = None;
        for &(_, r2, c1, c2, idx) in &self.ranges[start..end] {
            if r <= r2 && c >= c1 && c <= c2 {
                best = Some(best.map_or(idx, |cur| cur.min(idx)));
            }
        }
        best
    }

    pub fn find<'a>(&self, list: &'a [DataValidation], r: u32, c: u32) -> Option<&'a DataValidation> {
        self.find_idx(r, c).and_then(|idx| list.get(idx))
    }

    /// O(log M) range-overlap test against all indexed validation ranges.
    pub fn any_overlapping_rect(&self, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
        if r1 > r2 || c1 > c2 || self.ranges.is_empty() {
            return false;
        }
        let start = self.ends.partition_point(|&end| end < r1);
        let end = self.ranges.partition_point(|&(a1, _, _, _, _)| a1 <= r2);
        if start >= end {
            return false;
        }
        self.ranges[start..end]
            .iter()
            .any(|&(_, a2, b1, b2, _)| a2 >= r1 && b1 <= c2 && b2 >= c1)
    }
}

/// 找到作用于该格的验证规则
pub fn find<'a>(list: &'a [DataValidation], r: u32, c: u32) -> Option<&'a DataValidation> {
    list.iter().find(|d| in_ranges(&d.ranges, r, c))
}

/// A retained validation rectangle is evaluated from its own top-left cell.
/// Preserve cell-looking choices inside quoted list literals.
pub fn reanchored_validations(
    template: &DataValidation,
    original: &DataValidation,
    pieces: impl IntoIterator<Item = ((u32, u32), (u32, u32, u32, u32))>,
) -> Vec<DataValidation> {
    let mut out: Vec<DataValidation> = Vec::new();
    let mut prototype = template.clone();
    prototype.ranges.clear();
    for ((r, c), part) in pieces {
        let shift = |now: &str, old: &str| {
            if (r, c) == (part.0, part.1) || now.is_empty() || now != old
                || (template.kind == DvKind::List && inline_list_literal(now).is_some())
            {
                return now.to_owned();
            }
            crate::refs::translate(now, i64::from(part.0) - i64::from(r), i64::from(part.1) - i64::from(c), "")
        };
        let f1 = shift(&template.f1, &original.f1);
        let f2 = if original.has_literal_duplicate_check() && template.f2 == original.f2
            && (template.kind != original.kind || template.f1 != original.f1)
        {
            String::new()
        } else {
            shift(&template.f2, &original.f2)
        };
        if let Some(last) = out.last_mut().filter(|q| q.f1 == f1 && q.f2 == f2) {
            last.ranges.push(part);
        } else {
            out.push(DataValidation { f1, f2, ranges: vec![part], ..prototype.clone() });
        }
    }
    out
}


/// 数据验证公式的基准是规则范围左上角；相对/混合引用要按这个基准平移。
pub fn range_anchor(dv: &DataValidation, r: u32, c: u32) -> (u32, u32) {
    dv.ranges
        .iter()
        .find(|(r1, c1, r2, c2)| r >= *r1 && r <= *r2 && c >= *c1 && c <= *c2)
        .map(|(r1, c1, _, _)| (*r1, *c1))
        .unwrap_or((0, 0))
}

/// 序列来源：内联 "甲,乙" 或引用区域
pub fn list_items(dv: &DataValidation, sheet: &Sheet) -> Vec<String> {
    let src = dv.f1.trim();
    if src.is_empty() {
        return Vec::new();
    }
    if let Some(items) = inline_list_items(src) {
        return items;
    }
    // 区域引用（用稀疏 `iter_rect_views` 避免整列 104 万行空扫）
    let clean: String = src.chars().filter(|c| *c != '$' && *c != '=').collect();
    if let Some((a, b)) = clean.split_once(':') {
        if let (Some((r1, c1)), Some((r2, c2))) = (crate::a1::parse_cell(a), crate::a1::parse_cell(b)) {
            let rect = (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2));
            return collect_rect(sheet, rect);
        }
    }
    Vec::new()
}

/// 内联序列 `"甲,乙"`（Excel 英文双引号格式）。
fn inline_items(src: &str) -> Option<Vec<String>> {
    let rest = src.trim().strip_prefix('"')?.strip_suffix('"')?;
    Some(split_inline_items(&undouble_quotes(rest)))
}

/// 双引号常量里连写的两个引号代表一个引号字符：`"12""管"` 的内容是 `12"管`。
fn undouble_quotes(inner: &str) -> std::borrow::Cow<'_, str> {
    if inner.contains("\"\"") {
        inner.replace("\"\"", "\"").into()
    } else {
        inner.into()
    }
}

/// 把 `甲,12"管` 这样的可选项写成 Excel 的双引号常量，选项里的引号按规则写成两个。
pub fn quoted_inline_list(choices: &str) -> String {
    format!("\"{}\"", choices.replace('"', "\"\""))
}

fn split_inline_items(text: &str) -> Vec<String> {
    text.split(|c| c == ',' || c == '，')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 判断未加双引号的文本是否包含位于括号/引号之外的顶层逗号，用于区分字面量列表
/// （如 `普通常规(A),普通常规(B)`、`08:30,14:00`、`注意!,普通`）与公式/带逗号工作表引用
/// （如 `SUMPRODUCT(1,2)`、`'A,B'!$A$1:$A$3`）。
fn has_top_level_list_comma(t: &str) -> bool {
    let mut depth = 0u32;
    let mut in_single = false;
    let mut in_double = false;
    let mut saw_comma = false;
    let mut chars = t.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => {
                if in_single && chars.peek() == Some(&'\'') {
                    chars.next();
                } else {
                    in_single = !in_single;
                }
            }
            '(' | '[' | '{' if !in_single && !in_double => depth += 1,
            ')' | ']' | '}' if !in_single && !in_double => depth = depth.saturating_sub(1),
            ',' | '，' if !in_single && !in_double && depth == 0 => saw_comma = true,
            _ => {}
        }
    }
    saw_comma && depth == 0 && !in_single && !in_double
}

/// 识别原始 `dv.f1` 中的字面量内联列表（返回去掉外层双引号、并把 `""` 还原为一个引号后的内容）：
/// - 带双引号：`"甲,乙"`、`"普通常规"`、`"普通常规(A),普通常规(B)"`（以及 `="甲,乙"`）；
/// - 未加双引号且无前导 `=`：含顶层逗号且至少有一项非空文本（如 `普通常规(A),普通常规(B)`、`08:30,14:00`、`注意!,普通`）。
pub fn inline_list_literal(raw: &str) -> Option<std::borrow::Cow<'_, str>> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(inner) = t.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return Some(undouble_quotes(inner));
    }
    if let Some(after_eq) = t.strip_prefix('=') {
        let after_eq = after_eq.trim();
        if let Some(inner) = after_eq.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
            // 剩下单个引号的是 `="甲"&"乙"` 这类公式。
            && !inner.replace("\"\"", "").contains('"')
        {
            return Some(undouble_quotes(inner));
        }
        return None;
    }
    if has_top_level_list_comma(t)
        && t.split(|c| c == ',' || c == '，')
            .any(|s| !s.trim().is_empty())
    {
        return Some(t.into());
    }
    None
}

fn inline_list_items(raw: &str) -> Option<Vec<String>> {
    inline_list_literal(raw).map(|choices| split_inline_items(&choices))
}

/// 兼容未加双引号的逗号分隔字面量序列（如 UI 提示中的 `甲,乙,丙`、`普通常规(A),普通常规(B)`），
/// 仅在不含公式前缀 `=` 且存在顶层逗号时生效，避免误拦截公式（如 `SUMPRODUCT(1,2)`）或命名区域。
fn inline_items_unquoted(src: &str) -> Option<Vec<String>> {
    let t = src.trim();
    if t.is_empty() || t.starts_with('=') || t.starts_with('"') || !has_top_level_list_comma(t) {
        return None;
    }
    let items = split_inline_items(t);
    (!items.is_empty()).then_some(items)
}

/// 按 `!` 拆工作表前缀：跳过单引号表名（`''` 是转义的单引号）和双引号字符串。
/// 这样 `'预算(2026)'!$A$1:$A$2` 的括号不会被当成函数调用。
fn split_sheet_prefix(text: &str) -> (Option<String>, &str) {
    let t = text.trim();
    let bytes = t.as_bytes();
    if !bytes.contains(&b'!') {
        return (None, t);
    }
    let mut in_quote = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                if in_quote && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_quote = !in_quote;
            }
            b'!' if !in_quote => {
                let head = t[..i].trim();
                let tail = t[i + 1..].trim();
                return (Some(unquote_sheet_name(head)), tail);
            }
            _ => {}
        }
        i += 1;
    }
    (None, t)
}

/// 解析一个端点（零分配 `&str`，自动忽略 `$` 与空白）为 `(Option<col>, Option<row>)`。
fn parse_endpoint(s: &str) -> Option<(Option<u32>, Option<u32>)> {
    const MAXR: u32 = 1_048_575;
    const MAXC: u32 = 16_383;
    let mut col = 0u32;
    let mut has_col = false;
    let mut row = 0u32;
    let mut has_row = false;
    for b in s.bytes() {
        if b == b'$' || b.is_ascii_whitespace() {
            continue;
        }
        if b.is_ascii_alphabetic() {
            if has_row {
                return None;
            }
            has_col = true;
            col = col
                .checked_mul(26)?
                .checked_add((b.to_ascii_uppercase() - b'A' + 1) as u32)?;
            if col > MAXC + 1 {
                return None;
            }
        } else if b.is_ascii_digit() {
            has_row = true;
            row = row.checked_mul(10)?.checked_add((b - b'0') as u32)?;
            if row > MAXR + 1 {
                return None;
            }
        } else {
            return None;
        }
    }
    if !has_col && !has_row {
        return None;
    }
    let c = if has_col {
        Some(col.checked_sub(1)?)
    } else {
        None
    };
    let r = if has_row {
        Some(row.checked_sub(1)?)
    } else {
        None
    };
    Some((c, r))
}

/// 解析 A1 / A1:B2 / A:A / 1:1 / $A$1:$B$2 → 0 基矩形（零分配）。
fn parse_rect(text: &str) -> Option<(u32, u32, u32, u32)> {
    const MAXR: u32 = 1_048_575;
    const MAXC: u32 = 16_383;
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    let (a, b) = match t.split_once(':') {
        Some((a, b)) => (a, b),
        None => (t, t),
    };
    let (ac, ar) = parse_endpoint(a)?;
    // 只有带冒号的 IDS:IDS 或 1:1 才是整轴。Ids 可能是短名称。
    if !t.contains(':') && (ac.is_none() || ar.is_none()) {
        return None;
    }
    let (bc, br) = parse_endpoint(b)?;
    // 行/列必须成对出现：A:5 这种混合端点不合法
    if ar.is_some() != br.is_some() || ac.is_some() != bc.is_some() {
        return None;
    }
    let (r1, r2) = match (ar, br) {
        (Some(x), Some(y)) => (x.min(y), x.max(y)),
        _ => (0, MAXR),
    };
    let (c1, c2) = match (ac, bc) {
        (Some(x), Some(y)) => (x.min(y), x.max(y)),
        _ => (0, MAXC),
    };
    if ar.is_none() && ac.is_none() {
        return None;
    }
    Some((r1, c1, r2, c2))
}

/// Excel 数据验证下拉列表条目上限（与 Excel 32,767 限制对齐）。
const MAX_DV_LIST_ITEMS: usize = 32_767;

/// 取矩形里的去重非空显示文本（保留首次出现顺序，复用 `DictText` 字典快路径并限幅 32,767 项），
/// 避免 50 万行重复文本源列物化 50 万份重复 `String`。
fn collect_rect(sheet: &Sheet, rect: (u32, u32, u32, u32)) -> Vec<String> {
    let (r1, c1, r2, c2) = rect;
    let mut out: Vec<String> = Vec::new();
    let mut seen_str: crate::sort_filter::FxHashSet<String> = Default::default();
    let mut seen_ptrs: crate::sort_filter::FxHashSet<usize> = Default::default();
    let mut seen_nums: crate::sort_filter::FxHashSet<u64> = Default::default();
    let mut seen_true = false;
    let mut seen_false = false;

    if c1 == c2 {
        let p1 = r1 / crate::store::PAGE_ROWS;
        let p2 = r2 / crate::store::PAGE_ROWS;
        for (pi, page) in sheet.cells().iter_pages_in(p1, p2) {
            if out.len() >= MAX_DV_LIST_ITEMS {
                break;
            }
            let base = pi * crate::store::PAGE_ROWS;
            let lo = r1.saturating_sub(base) as usize;
            let hi_incl = (r2 - base).min(crate::store::PAGE_ROWS - 1) as usize;
            let Some(slab) = page.cols.get(c1) else {
                continue;
            };
            let end = (hi_incl + 1).min(slab.len());
            if lo >= end {
                continue;
            }
            let hi = end - 1;
            let start_w = lo / 64;
            let end_w = hi / 64;
            match slab.as_ref() {
                crate::store::ColSlab::Numbers(ns) => {
                    ns.for_each_occupied_in(lo, end, |_, n| {
                        if out.len() >= MAX_DV_LIST_ITEMS {
                            return;
                        }
                        let nb = if n == 0.0 { 0u64 } else { n.to_bits() };
                        if seen_nums.insert(nb) {
                            let s = crate::model::format_number(n);
                            if seen_str.insert(s.clone()) {
                                out.push(s);
                            }
                        }
                    });
                }
                crate::store::ColSlab::Values(vs) => {
                    if let Some((codes, dict)) = vs.dict_text() {
                        // 按首次出现顺序扫描代码数组：每个重复码仅做 1 次数组查表，零 String 分配
                        let mut page_seen = [false; crate::store::DICT_TEXT_TABLE_LEN];
                        for &code in &codes[lo..end] {
                            let ci = code as usize;
                            if ci == 0 || page_seen[ci] {
                                continue;
                            }
                            page_seen[ci] = true;
                            if let Some(Value::Text(s)) = dict.get(ci)
                                && !s.is_empty()
                            {
                                let ptr = s.as_ptr() as usize;
                                if seen_ptrs.insert(ptr) && !seen_str.contains(s.as_ref()) {
                                    let owned = s.to_string();
                                    seen_str.insert(owned.clone());
                                    out.push(owned);
                                    if out.len() >= MAX_DV_LIST_ITEMS {
                                        break;
                                    }
                                }
                            }
                        }
                    } else {
                        for w in start_w..=end_w {
                            if out.len() >= MAX_DV_LIST_ITEMS {
                                break;
                            }
                            let mut bits = vs.present[w];
                            if w == start_w {
                                bits &= !0u64 << (lo % 64);
                            }
                            if w == end_w && (hi % 64) < 63 {
                                bits &= (1u64 << ((hi % 64) + 1)) - 1;
                            }
                            while bits != 0 {
                                let tz = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                if let Some(v) = vs.get_val_cow(w * 64 + tz) {
                                    v.with_display_str(|s| {
                                        if !s.is_empty() && !seen_str.contains(s) {
                                            let owned = s.to_owned();
                                            seen_str.insert(owned.clone());
                                            out.push(owned);
                                        }
                                    });
                                    if out.len() >= MAX_DV_LIST_ITEMS {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                crate::store::ColSlab::Mixed(cs) => {
                    let pm = cs.row_mask();
                    for w in start_w..=end_w {
                        if out.len() >= MAX_DV_LIST_ITEMS {
                            break;
                        }
                        let mut bits = pm[w];
                        if w == start_w {
                            bits &= !0u64 << (lo % 64);
                        }
                        if w == end_w && (hi % 64) < 63 {
                            bits &= (1u64 << ((hi % 64) + 1)) - 1;
                        }
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            if let Some(val_cow) = cs.value_ref(w * 64 + tz) {
                                match val_cow.as_ref() {
                                    Value::Empty => {}
                                    Value::Number(n) => {
                                        let nb = if *n == 0.0 { 0u64 } else { n.to_bits() };
                                        if seen_nums.insert(nb) {
                                            let s = crate::model::format_number(*n);
                                            if seen_str.insert(s.clone()) {
                                                out.push(s);
                                            }
                                        }
                                    }
                                    Value::Text(s) if !s.is_empty() => {
                                        let ptr = s.as_ptr() as usize;
                                        if seen_ptrs.insert(ptr) && !seen_str.contains(s.as_ref()) {
                                            let owned = s.to_string();
                                            seen_str.insert(owned.clone());
                                            out.push(owned);
                                        }
                                    }
                                    Value::Bool(true) => {
                                        if !seen_true {
                                            seen_true = true;
                                            if seen_str.insert("TRUE".to_owned()) {
                                                out.push("TRUE".to_owned());
                                            }
                                        }
                                    }
                                    Value::Bool(false) => {
                                        if !seen_false {
                                            seen_false = true;
                                            if seen_str.insert("FALSE".to_owned()) {
                                                out.push("FALSE".to_owned());
                                            }
                                        }
                                    }
                                    v => v.with_display_str(|s| {
                                        if !s.is_empty() && !seen_str.contains(s) {
                                            let owned = s.to_owned();
                                            seen_str.insert(owned.clone());
                                            out.push(owned);
                                        }
                                    }),
                                }
                                if out.len() >= MAX_DV_LIST_ITEMS {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    } else {
        for (_, cell) in sheet.iter_rect_views(rect) {
            if out.len() >= MAX_DV_LIST_ITEMS {
                break;
            }
            let v = cell.value();
            match v.as_ref() {
                Value::Empty => {}
                Value::Number(n) => {
                    let nb = if *n == 0.0 { 0u64 } else { n.to_bits() };
                    if seen_nums.insert(nb) {
                        let s = crate::model::format_number(*n);
                        if seen_str.insert(s.clone()) {
                            out.push(s);
                        }
                    }
                }
                Value::Text(s) if !s.is_empty() => {
                    let ptr = s.as_ptr() as usize;
                    if seen_ptrs.insert(ptr) && !seen_str.contains(s.as_ref()) {
                        let owned = s.to_string();
                        seen_str.insert(owned.clone());
                        out.push(owned);
                    }
                }
                other => other.with_display_str(|s| {
                    if !s.is_empty() && !seen_str.contains(s) {
                        let owned = s.to_owned();
                        seen_str.insert(owned.clone());
                        out.push(owned);
                    }
                }),
            }
        }
    }
    out
}

/// Build deduplicated `HashSet<String>` directly from slab bitmasks (`DictText` / `Arc::as_ptr` / `f64::to_bits`)
/// without per-row `String` allocations on repeated items.
fn collect_rect_set(sheet: &Sheet, rect: (u32, u32, u32, u32)) -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    let mut seen_ptrs: crate::sort_filter::FxHashSet<usize> = Default::default();
    let mut seen_nums: crate::sort_filter::FxHashSet<u64> = Default::default();
    let mut seen_true = false;
    let mut seen_false = false;
    let (r1, c1, r2, c2) = rect;
    let p1 = r1 / crate::store::PAGE_ROWS;
    let p2 = r2 / crate::store::PAGE_ROWS;
    for (pi, page) in sheet.cells().iter_pages_in(p1, p2) {
        let base = pi * crate::store::PAGE_ROWS;
        let lo = r1.saturating_sub(base) as usize;
        let hi_incl = (r2 - base).min(crate::store::PAGE_ROWS - 1) as usize;
        for (_, slab) in page.cols.iter_entries_in(c1, c2) {
            let end = (hi_incl + 1).min(slab.len());
            if lo >= end {
                continue;
            }
            match slab.as_ref() {
                crate::store::ColSlab::Numbers(ns) => {
                    ns.for_each_occupied_in(lo, end, |_, n| {
                        let nb = if n == 0.0 { 0u64 } else { n.to_bits() };
                        if seen_nums.insert(nb) {
                            set.insert(crate::model::format_number(n));
                        }
                    });
                }
                crate::store::ColSlab::Values(vs) => {
                    if let Some((codes, dict)) = vs.dict_text() {
                        let mut page_codes = [false; crate::store::DICT_TEXT_TABLE_LEN];
                        for &code in &codes[lo..end] {
                            page_codes[code as usize] = true;
                        }
                        for (code, seen) in page_codes.iter().enumerate().take(dict.len()).skip(1) {
                            if *seen
                                && let Value::Text(s) = &dict[code]
                                && !s.is_empty()
                            {
                                let ptr = s.as_ptr() as usize;
                                if seen_ptrs.insert(ptr) && !set.contains(s.as_ref()) {
                                    set.insert(s.to_string());
                                }
                            }
                        }
                    } else {
                        let _ = vs.try_for_each_view_in(lo, end, |_, view| -> Result<(), ()> {
                            let val = view.value();
                            match val.as_ref() {
                                Value::Empty => {}
                                Value::Number(n) => {
                                    let nb = if *n == 0.0 { 0u64 } else { n.to_bits() };
                                    if seen_nums.insert(nb) {
                                        set.insert(crate::model::format_number(*n));
                                    }
                                }
                                Value::Text(s) if !s.is_empty() => {
                                    let ptr = s.as_ptr() as usize;
                                    if seen_ptrs.insert(ptr) && !set.contains(s.as_ref()) {
                                        set.insert(s.to_string());
                                    }
                                }
                                Value::Bool(true) => {
                                    if !seen_true {
                                        seen_true = true;
                                        set.insert("TRUE".to_string());
                                    }
                                }
                                Value::Bool(false) => {
                                    if !seen_false {
                                        seen_false = true;
                                        set.insert("FALSE".to_string());
                                    }
                                }
                                v => v.with_display_str(|s| {
                                    if !s.is_empty() && !set.contains(s) {
                                        set.insert(s.to_string());
                                    }
                                }),
                            }
                            Ok(())
                        });
                    }
                }
                crate::store::ColSlab::Mixed(cs) => {
                    let _ = cs.try_for_each_view_in(lo, end, |_, view| -> Result<(), ()> {
                        let val = view.value();
                        match val.as_ref() {
                            Value::Empty => {}
                            Value::Number(n) => {
                                let nb = if *n == 0.0 { 0u64 } else { n.to_bits() };
                                if seen_nums.insert(nb) {
                                    set.insert(crate::model::format_number(*n));
                                }
                            }
                            Value::Text(s) if !s.is_empty() => {
                                let ptr = s.as_ptr() as usize;
                                if seen_ptrs.insert(ptr) && !set.contains(s.as_ref()) {
                                    set.insert(s.to_string());
                                }
                            }
                            Value::Bool(true) => {
                                if !seen_true {
                                    seen_true = true;
                                    set.insert("TRUE".to_string());
                                }
                            }
                            Value::Bool(false) => {
                                if !seen_false {
                                    seen_false = true;
                                    set.insert("FALSE".to_string());
                                }
                            }
                            v => v.with_display_str(|s| {
                                if !s.is_empty() && !set.contains(s) {
                                    set.insert(s.to_string());
                                }
                            }),
                        }
                        Ok(())
                    });
                }
            }
        }
    }
    set
}

/// 表名选定取数的工作表，名称定义的作用域决定里面的裸名称怎么解析。
#[derive(Clone, Copy)]
struct ListOrigin {
    sheet: usize,
    scope: NameScope,
    remaining: u8,
}

struct ListSource<'a> {
    expr: &'a str,
    // An identical FILTER predicate moves with its source. Mixed anchors
    // ($A1 versus $A$1) must still match after moving to the target cell.
    filters: Vec<(&'a str, &'a str)>,
}

impl<'a> ListSource<'a> {
    fn at(&self, (dr, dc): (u32, u32)) -> Option<&'a str> {
        for &(range, condition_range) in &self.filters {
            let range = shift_list_formula(range, dr, dc, None);
            let condition_range = shift_list_formula(condition_range, dr, dc, None);
            if norm_ref(&range) != norm_ref(&condition_range) {
                return None;
            }
        }
        Some(self.expr)
    }
}

impl ListOrigin {
    fn cell(sheet: usize) -> Self {
        Self { sheet, scope: NameScope::Cell, remaining: 32 }
    }

    /// 先展开列表别名，随后按规则左上角平移定义中的相对引用。
    fn expand<'a>(&mut self, wb: &'a crate::Workbook, text: &'a str) -> &'a str {
        let mut expr = text.trim().trim_start_matches('=').trim();
        while self.remaining > 0 {
            if expr.is_empty() || expr.starts_with('"') || expr.contains(':')
                || (expr.contains('(') && !expr.starts_with('\''))
            {
                break;
            }
            let (prefix, name) = split_sheet_prefix(expr);
            if parse_rect(name).is_some() {
                break;
            }
            let sheet = match prefix.as_deref() {
                Some(n) => {
                    let Some(index) = wb.sheets.iter().position(|s| s.name.eq_ignore_ascii_case(n)) else {
                        break;
                    };
                    index
                }
                None => self.sheet,
            };
            let Some(index) = self.scope.resolve(wb, None, name, sheet, prefix.is_some()) else {
                break;
            };
            self.sheet = sheet;
            self.scope = NameScope::Definition(wb.names[index].1);
            self.remaining -= 1;
            expr = wb.names[index].2.trim().trim_start_matches('=').trim();
        }
        expr
    }

    /// 下拉、手输和圈释都先取出实际列表来源，随后只平移一次。否则
    /// UNIQUE(名称) 中的相对引用在整式平移之后才出现，第二行仍会取第一行。
    /// collect_rect / collect_rect_set 已去重、跳过空白，只有下拉需要排序。
    fn source<'a>(
        &mut self,
        wb: &'a crate::Workbook,
        text: &'a str,
        mut orders: Option<&mut Vec<bool>>,
    ) -> Option<ListSource<'a>> {
        let mut expr = self.expand(wb, text);
        let mut filters = Vec::new();
        while let Some((wrapper, args)) = ["FILTER", "UNIQUE", "SORT"].into_iter()
            .find_map(|name| func_args(expr, name).map(|args| (name, args)))
        {
            self.remaining = self.remaining.checked_sub(1)?;
            let parts = split_args(args);
            let inner = *parts.first()?;
            if wrapper == "FILTER" {
                if parts.len() != 2 {
                    return None;
                }
                let range = parts[1].strip_suffix("\"\"")?.trim_end().strip_suffix("<>")?.trim();
                // 相同来源不必逐格再比较。字面量可能用于区分大小写的条件。
                if range != inner && (inner.contains('"') || !range.eq_ignore_ascii_case(inner)) {
                    filters.push((inner, range));
                }
            }
            if wrapper == "SORT" && let Some(orders) = orders.as_mut() {
                orders.push(parts.get(2) == Some(&"-1"));
            }
            expr = self.expand(wb, inner);
            if expr.is_empty() || expr.starts_with('"') {
                return None;
            }
        }
        Some(ListSource { expr, filters })
    }
}

/// 下拉选项及其成员集合共用同一矩形。
enum ListSrc<'a> {
    Reference(&'a Sheet, (u32, u32, u32, u32)),
    Empty,
    Invalid,
    NotRef,
}

fn is_dynamic_ref_formula(expr: &str) -> bool {
    func_args(expr, "INDIRECT").is_some()
        || func_args(expr, "IF").is_some()
        || func_args(expr, "IFERROR").is_some()
        || func_args(expr, "IFNA").is_some()
        || func_args(expr, "IFS").is_some()
        || func_args(expr, "SWITCH").is_some()
        || func_args(expr, "CHOOSE").is_some()
        || func_args(expr, "INDEX").is_some()
        || func_args(expr, "LET").is_some()
        || func_args(expr, "XLOOKUP").is_some()
}

fn list_reference<'a>(
    pass: &mut ListPass<'a>,
    origin: ListOrigin,
    text: &str,
    at: (u32, u32),
    delta: (u32, u32),
) -> ListSrc<'a> {
    let wb = pass.wb;
    let si = origin.sheet;
    // 名称在这里已被拆成定义体，与 OFFSET(名称,...) 共用表格解析。
    // 平移先完成，展开后的实际表坐标不能再次随验证目标平移。
    let expanded = match origin.scope {
        NameScope::Definition(_) => {
            crate::table::expand_structured_at(wb, si, Some(at.0), Some(at.1), text)
        }
        NameScope::Cell => None,
    };
    let text = expanded.as_deref().unwrap_or(text);
    if func_args(text, "OFFSET").is_some() || is_dynamic_ref_formula(text) {
        let rect = match pass.validation_reference(si, origin.scope, at, text, delta) {
            Ok(Some(rect)) => rect,
            Ok(None) => return ListSrc::Empty,
            Err(_) => return ListSrc::Invalid,
        };
        return ListSrc::Reference(
            wb.sheet(rect.sheet),
            (rect.r1 as u32, rect.c1 as u32, rect.r2 as u32, rect.c2 as u32),
        );
    }
    let (sheet_name, range) = split_sheet_prefix(text);
    // 区域部分必须整段就是一个引用（A1、A1:B2、A:A）；否则这是公式，不是引用。
    let Some(rect) = parse_rect(&range) else {
        return ListSrc::NotRef;
    };
    let sheet = match sheet_name.as_deref() {
        Some(n) if !n.is_empty() => match wb.sheets.iter().find(|s| s.name.eq_ignore_ascii_case(n)) {
            Some(s) => s,
            None => return ListSrc::Invalid,
        },
        _ => wb.sheet(si),
    };
    ListSrc::Reference(sheet, rect)
}

/// 整个表达式就是一个函数调用时取参数文本：`OFFSET(a,b)` → `a,b`。
fn func_args<'a>(expr: &'a str, name: &str) -> Option<&'a str> {
    let t = expr.trim();
    let head = t.get(..name.len())?;
    if !head.eq_ignore_ascii_case(name) {
        return None;
    }
    let rest = t.get(name.len()..)?.trim_start();
    let rest = rest.strip_prefix('(')?;
    let rest = rest.strip_suffix(')')?;
    Some(rest)
}

/// 字符串、带引号的表名和结构化列名（含单引号转义）均作为一个词元。
fn quoted_or_bracket_end(text: &str, i: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    match bytes[i] {
        b'"' | b'\'' => Some(crate::refs::quoted_end(bytes, i, bytes[i])),
        b'[' => Some(crate::refs::skip_bracket_group(bytes, text, i)),
        _ => None,
    }
}

/// 按顶层逗号切参数，保留结构化引用中的分隔符。
fn split_args(args: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut depth = 0i32;
    let mut pos = 0;
    while pos < args.len() {
        if let Some(end) = quoted_or_bracket_end(args, pos) {
            pos = end;
            continue;
        }
        match args.as_bytes()[pos] {
            b'(' | b'{' => depth += 1,
            b')' | b'}' => depth -= 1,
            b',' if depth == 0 => {
                out.push(args[start..pos].trim());
                start = pos + 1;
            }
            _ => {}
        }
        pos += 1;
    }
    let last = args[start..].trim();
    if !last.is_empty() || !out.is_empty() {
        out.push(last);
    }
    out
}

/// FILTER 的同源非空简写只可忽略引用的锁定符和排版空白。
/// 表名和列名中的空白及 $ 都有意义，字符串常量还要保留原有大小写。
fn norm_ref(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut key = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = quoted_or_bracket_end(s, i) {
            if bytes[i] == b'"' {
                key.extend_from_slice(&bytes[i..end]);
            } else {
                key.extend(bytes[i..end].iter().map(u8::to_ascii_uppercase));
            }
            i = end;
        } else {
            if bytes[i] != b'$' && !bytes[i].is_ascii_whitespace() {
                key.push(bytes[i].to_ascii_uppercase());
            }
            i += 1;
        }
    }
    key
}

/// 数字优先、其余按文本排序，和 Excel 的 SORT 默认升序一致；
/// 预先一次性解析 `Option<f64>` 避免排序比较器中 O(N log N) 次重复字符串浮点解析。
fn sort_items(items: &mut [String]) {
    if items.len() <= 1 {
        return;
    }
    let mut keyed: Vec<(Option<f64>, String)> = items
        .iter_mut()
        .map(|s| {
            let owned = std::mem::take(s);
            // `"NaN"` / `"inf"` 也能解析成 f64；按文本处理，否则比较器不满足全序，`sort_by` 会 panic。
            let num = owned.parse::<f64>().ok().filter(|n| n.is_finite());
            (num, owned)
        })
        .collect();
    keyed.sort_by(|(na, a), (nb, b)| match (na, nb) {
        (Some(x), Some(y)) => x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.cmp(b),
    });
    for (dst, (_, owned)) in items.iter_mut().zip(keyed) {
        *dst = owned;
    }
}

fn lookup_name<'a>(wb: &'a crate::Workbook, si: usize, name: &str) -> Option<&'a str> {
    let index = NameScope::Cell.resolve(wb, None, name, si, false)?;
    Some(&wb.names[index].2)
}

/// 直接区域、展开的名称与 OFFSET 统一按复制公式平移，越过 XFD 得到 #REF!。
fn shift_list_formula(
    expr: &str,
    dr: u32,
    dc: u32,
    fills: Option<&mut crate::refs::FillFormulas>,
) -> String {
    if dr == 0 && dc == 0 {
        return expr.to_owned();
    }
    match fills {
        Some(fills) => fills.translate(expr, dr.into(), dc.into()),
        None => crate::refs::translate(expr, dr.into(), dc.into(), ""),
    }
}

/// 从工作簿上下文解析列表来源：内联、区域引用、名称、INDIRECT/OFFSET 动态来源。
/// `r/c` 是正在校验的目标单元格：Excel 的数据验证公式以规则范围左上角为基准，
/// 每个单元格看到的是平移后的 Formula1（本机 Excel COM 实测：C2:C3 用 =$A1:$A2，
/// C3 的 Formula1 为 =$A2:$A3，C3 接受 A3 的值、拒绝 A2 的值）。
/// 返回 `None` 表示配置无法解析；调用方必须拒绝并给出诊断，不能当成“无限制”。
pub fn list_items_wb(
    wb: &crate::model::Workbook,
    si: usize,
    dv: &DataValidation,
    r: u32,
    c: u32,
) -> Option<Vec<String>> {
    let mut pass = ListPass::new(wb);
    if let Some(original) = portable::original(wb, si, dv) {
        return portable::next_choices(&mut pass, si, original, r, c);
    }
    let (ar, ac) = range_anchor(dv, r, c);
    resolve_list(&mut pass, si, &dv.f1, (r, c), (r - ar, c - ac))
}

fn resolve_list(
    pass: &mut ListPass<'_>,
    si: usize,
    expr: &str,
    at: (u32, u32),
    delta: (u32, u32),
) -> Option<Vec<String>> {
    if let Some(items) = inline_list_items(expr) {
        return Some(items);
    }
    let allow_unquoted = !expr.trim().starts_with('=');
    let mut origin = ListOrigin::cell(si);
    let mut orders = Vec::new();
    let expr = origin.source(pass.wb, expr, Some(&mut orders))?.at(delta)?;
    if expr.is_empty() {
        return Some(Vec::new());
    }
    if let Some(items) = inline_items(expr) {
        return Some(items);
    }
    let shifted = shift_list_formula(expr, delta.0, delta.1, None);
    match list_reference(pass, origin, &shifted, at, delta) {
        ListSrc::Reference(sheet, rect) => {
            let mut items = collect_rect(sheet, rect);
            for descending in orders.into_iter().rev() {
                sort_items(&mut items);
                if descending {
                    items.reverse();
                }
            }
            Some(items)
        }
        ListSrc::Empty => Some(Vec::new()),
        ListSrc::Invalid => None,
        ListSrc::NotRef => allow_unquoted.then(|| inline_items_unquoted(&shifted)).flatten(),
    }
}

/// 同一轮圈释中，绝对 OFFSET + COUNT/COUNTA 等固定来源只求一次。
/// ROW()、隐式交集及动态名称即使平移后文本相同也不能跨目标复用。
fn target_dependent(wb: &crate::Workbook, origin: ListOrigin, expr: &str) -> bool {
    use crate::formula::Node;
    fn fixed(wb: &crate::Workbook, mut origin: ListOrigin, node: &Node) -> bool {
        match node {
            Node::Ref(_) | Node::Range(..) | Node::Empty | Node::Number(_) | Node::Text(_)
            | Node::Bool(_) => true,
            Node::Unary(_, n) | Node::Percent(n) => fixed(wb, origin, n),
            Node::Binary(_, a, b) => fixed(wb, origin, a) && fixed(wb, origin, b),
            Node::Name(name) => {
                // Translation cannot change the name token. A relative address
                // inside its definition still moves with the validation target.
                let target = origin.expand(wb, name);
                portable::absolute_named_range(split_sheet_prefix(target).1)
            }
            Node::ScopedName { book: None, sheet: Some(sheet), name } => {
                let qualified = format!("'{}'!{name}", sheet.replace('\'', "''"));
                let target = origin.expand(wb, &qualified);
                portable::absolute_named_range(split_sheet_prefix(target).1)
            }
            Node::Func(f, args) => matches!(f.as_str(),
                "OFFSET" | "COUNTA" | "COUNT" | "ROWS" | "COLUMNS" | "SORT" | "UNIQUE" | "FILTER"
            ) && args.iter().all(|arg| fixed(wb, origin, arg)),
            _ => false,
        }
    }
    if is_dynamic_ref_formula(expr) {
        return true;
    }
    if matches!(origin.scope, NameScope::Definition(_)) && expr.contains('[') {
        // 不带目标坐标也能绑定到一个完整矩形，才可跨目标复用。
        // 当前行或表内裸列随位置变化，不能复用首格的结果。
        return !crate::table::expand_structured(wb, origin.sheet, expr)
            .is_some_and(|s| parse_rect(split_sheet_prefix(&s).1).is_some());
    }
    func_args(expr, "OFFSET").is_some()
        && !crate::formula::compile_at(expr, 0, 0).is_ok_and(|node| fixed(wb, origin, &node))
}

/// Membership for a single rule during a read-only validation pass. Compare the
/// actual shifted expression so mixed, named and dynamic sources retain their anchors.
pub struct ListMembership<'a> {
    target_sheet: usize,
    pass: ListPass<'a>,
    fills: crate::refs::FillFormulas,
    origin: ListOrigin,
    rule: &'a DataValidation,
    source: Option<ListSource<'a>>,
    inline_literal: Option<std::borrow::Cow<'a, str>>,
    allow_unquoted: bool,
    portable_original: Option<&'a str>,
    shift_invariant: bool,
    last_expression: Option<String>,
    target_dependent: bool,
    items: Option<std::sync::Arc<std::collections::HashSet<String>>>,
}

impl<'a> ListMembership<'a> {
    pub fn new(wb: &'a crate::Workbook, si: usize, dv: &'a DataValidation) -> Self {
        let portable_original = portable::original(wb, si, dv);
        let inline_literal = inline_list_literal(&dv.f1);
        let allow_unquoted = !dv.f1.trim().starts_with('=');
        let mut origin = ListOrigin::cell(si);
        let source = if portable_original.is_some() || inline_literal.is_some() {
            None
        } else {
            origin.source(wb, &dv.f1, None)
        };
        let target_dependent = source.as_ref().is_some_and(|s| target_dependent(wb, origin, s.expr));
        let shift_invariant = inline_literal.is_some()
            || (!target_dependent && source.as_ref().is_some_and(|s| {
                s.filters.is_empty() && shift_list_formula(s.expr, 1, 1, None) == s.expr
            }));
        Self {
            target_sheet: si,
            pass: ListPass::new(wb),
            fills: Default::default(),
            origin,
            rule: dv,
            source,
            inline_literal,
            allow_unquoted,
            portable_original,
            shift_invariant,
            target_dependent,
            last_expression: None,
            items: None,
        }
    }

    pub fn contains(&mut self, value: &Value, r: u32, c: u32) -> Option<bool> {
        if let Some(original) = self.portable_original {
            return portable::next_choices(&mut self.pass, self.origin.sheet, original, r, c)
                .map(|choices| match value {
                    Value::Empty => self.rule.allow_blank,
                    Value::Text(s) if self.rule.multi_select => {
                        valid_selection(s, |item| choices.iter().any(|c| c == item))
                    }
                    _ => matches_list_value(self.pass.wb, self.target_sheet, value, r, c, |s| {
                        choices.iter().any(|choice| choice == s)
                    }),
                });
        }
        if let Some(literal) = &self.inline_literal {
            if self.last_expression.is_none() {
                self.items = Some(cached_inline_list_set(literal));
                self.last_expression = Some(String::new());
            }
        } else if self.shift_invariant {
            if self.last_expression.is_none() {
                let (ar, ac) = range_anchor(self.rule, r, c);
                self.items = cached_list_set_for_shifted(
                    &mut self.pass,
                    self.origin,
                    self.source.as_ref()?.expr,
                    (r, c),
                    (r - ar, c - ac),
                    self.allow_unquoted,
                );
                self.last_expression = Some(String::new());
            }
        } else {
            let (ar, ac) = range_anchor(self.rule, r, c);
            let source = self.source.as_ref()?.at((r - ar, c - ac))?;
            let expr = shift_list_formula(source, r - ar, c - ac, Some(&mut self.fills));
            if self.target_dependent || self.last_expression.as_ref() != Some(&expr) {
                self.items = cached_list_set_for_shifted(
                    &mut self.pass,
                    self.origin,
                    &expr,
                    (r, c),
                    (r - ar, c - ac),
                    self.allow_unquoted,
                );
                self.last_expression = Some(expr);
            }
        }
        self.items.as_ref().map(|items| match value {
            Value::Empty => self.rule.allow_blank,
            Value::Text(s) if self.rule.multi_select => {
                valid_selection(s, |item| items.contains(item))
            }
            Value::Text(s) => items.contains(s.as_ref()),
            _ => matches_list_value(self.pass.wb, self.target_sheet, value, r, c, |s| items.contains(s)),
        })
    }
}

fn unquote_sheet_name(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        // Excel 的 O'Brien 写作 'O''Brien'!A1
        s[1..s.len() - 1].replace("''", "'")
    } else {
        s.to_string()
    }
}

fn num_of(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => Some(*n),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Text(t) => t.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn parse_bound_in(expr: &str, sys: crate::model::DateSystem) -> Option<f64> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return None;
    }
    let is_1904 = sys.is_1904();
    thread_local! {
        static BOUND_CACHE: std::cell::RefCell<Vec<(bool, String, Option<f64>)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    if let Some(hit) = BOUND_CACHE.with(|cell| {
        let cache = cell.borrow();
        cache
            .iter()
            .find(|(d, k, _)| *d == is_1904 && k == trimmed)
            .map(|(_, _, v)| *v)
    }) {
        return hit;
    }
    let result = parse_bound_in_uncached(trimmed, sys);
    if trimmed.len() <= 128 {
        BOUND_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            if cache.len() >= 16 {
                cache.pop();
            }
            cache.insert(0, (is_1904, trimmed.to_string(), result));
        });
    }
    result
}

fn parse_bound_in_uncached(trimmed: &str, sys: crate::model::DateSystem) -> Option<f64> {
    let is_formula = trimmed.starts_with('=');
    let s = trimmed.trim_start_matches('=').trim();
    if let Ok(v) = s.parse::<f64>() {
        return Some(v);
    }
    if let Some(serial) = crate::formula::functions::literal_date(s, sys) {
        return Some(serial);
    }
    // TIME(h,m,s)
    if s.len() > 6
        && s.as_bytes()
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"TIME("))
        && s.ends_with(')')
    {
        let inner = &s[5..s.len() - 1];
        let mut p = inner.split(',');
        if let (Some(hs), Some(ms), Some(ss), None) = (p.next(), p.next(), p.next(), p.next()) {
            let h = hs.trim().parse::<f64>().ok()?;
            let m = ms.trim().parse::<f64>().ok()?;
            let sec = ss.trim().parse::<f64>().ok()?;
            let secs = h * 3600.0 + m * 60.0 + sec;
            if secs >= 0.0 {
                return Some((secs / 86400.0).rem_euclid(1.0));
            }
        }
    }
    // 非 `=` 开头时支持用户直接键入日期/时间字面量（如 2026-01-01、2026/1/1、08:30、09:00:00），
    // 防止 2026-01-01 跌落到公式求值器被算成减法 2024！
    if !is_formula {
        let parsed = crate::input_parse::parse_cell_input(s, "", sys);
        if parsed.auto_format.is_some()
            && let Value::Number(n) = parsed.value
        {
            return Some(n);
        }
    }
    None
}

fn cmp_ok(op: DvOp, v: f64, a: f64, b: Option<f64>) -> bool {
    match op {
        DvOp::Between => v >= a && v <= b.unwrap_or(a),
        DvOp::NotBetween => !(v >= a && v <= b.unwrap_or(a)),
        DvOp::Equal => (v - a).abs() < 1e-9,
        DvOp::NotEqual => (v - a).abs() >= 1e-9,
        DvOp::Greater => v > a,
        DvOp::Less => v < a,
        DvOp::GreaterEq => v >= a,
        DvOp::LessEq => v <= a,
    }
}

/// 求值一个数值边界。先尝试字面量/日期/时间，再走公式求值器；
/// 支持命名区域、`=A1*2` 这类阈值，而不是把无法解析的公式静默当 0。
fn bound_value_in<F>(
    expr: &str,
    r: u32,
    c: u32,
    sys: crate::model::DateSystem,
    formula_eval: &mut F,
) -> Option<f64>
where
    F: FnMut(&str, u32, u32) -> crate::formula::FValue,
{
    if let Some(n) = parse_bound_in(expr, sys) {
        return Some(n);
    }
    match formula_eval(expr, r, c) {
        crate::formula::FValue::Number(n) => Some(n),
        crate::formula::FValue::Bool(b) => Some(if b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// 校验一个值是否合法。`formula_eval` 同时用于自定义公式和公式阈值。
/// 这个入口只带当前表上下文；需要命名区域/跨表列表时用 `validate_wb`。
pub fn validate<F>(dv: &DataValidation, value: &Value, sheet: &Sheet, r: u32, c: u32, formula_eval: F) -> bool
where
    F: FnMut(&str, u32, u32) -> crate::formula::FValue,
{
    validate_impl(
        dv,
        value,
        sheet,
        r,
        c,
        crate::formula::current_date_system(),
        None,
        formula_eval,
    )
}

struct CachedRectEntry {
    sheet_id: u64,
    rect: (u32, u32, u32, u32),
    last_version: crate::store::CellVersion,
    slabs: Vec<(u32, u32, std::sync::Weak<crate::store::ColSlab>)>,
    set: std::sync::Arc<std::collections::HashSet<String>>,
}

fn rect_slabs(
    sheet: &Sheet,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
) -> Vec<(u32, u32, std::sync::Weak<crate::store::ColSlab>)> {
    let p1 = r1 / crate::store::PAGE_ROWS;
    let p2 = r2 / crate::store::PAGE_ROWS;
    let mut out = Vec::new();
    for (pi, page) in sheet.cells().iter_pages_in(p1, p2) {
        let base = pi * crate::store::PAGE_ROWS;
        let lo = r1.saturating_sub(base) as usize;
        let hi_excl = ((r2 - base).min(crate::store::PAGE_ROWS - 1) + 1) as usize;
        for (col, slab) in page.cols.iter_entries_in(c1, c2) {
            if slab.has_any_in(lo, hi_excl) {
                out.push((pi, col, std::sync::Arc::downgrade(slab)));
            }
        }
    }
    out
}

#[inline]
fn slabs_match_rect(
    sheet: &Sheet,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
    cached: &[(u32, u32, std::sync::Weak<crate::store::ColSlab>)],
) -> bool {
    let p1 = r1 / crate::store::PAGE_ROWS;
    let p2 = r2 / crate::store::PAGE_ROWS;
    let mut idx = 0usize;
    for (pi, page) in sheet.cells().iter_pages_in(p1, p2) {
        let base = pi * crate::store::PAGE_ROWS;
        let lo = r1.saturating_sub(base) as usize;
        let hi_excl = ((r2 - base).min(crate::store::PAGE_ROWS - 1) + 1) as usize;
        for (col, slab) in page.cols.iter_entries_in(c1, c2) {
            if slab.has_any_in(lo, hi_excl) {
                let Some((cpi, ccol, cslab)) = cached.get(idx) else {
                    return false;
                };
                if *cpi != pi
                    || *ccol != col
                    || !cslab
                        .upgrade()
                        .is_some_and(|arc| std::sync::Arc::ptr_eq(&arc, slab))
                {
                    return false;
                }
                idx += 1;
            }
        }
    }
    idx == cached.len()
}

fn cached_inline_list_set(literal: &str) -> std::sync::Arc<std::collections::HashSet<String>> {
    thread_local! {
        static INLINE_CACHE: std::cell::RefCell<Vec<(String, std::sync::Arc<std::collections::HashSet<String>>)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    INLINE_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(pos) = cache.iter().position(|(k, _)| k == literal) {
            let arc = cache[pos].1.clone();
            if pos != 0 {
                cache.swap(0, pos);
            }
            return arc;
        }
        let set: std::sync::Arc<std::collections::HashSet<String>> =
            std::sync::Arc::new(split_inline_items(literal).into_iter().collect());
        if cache.len() >= 64 {
            cache.pop();
        }
        cache.insert(0, (literal.to_string(), set.clone()));
        set
    })
}

fn cached_list_set_for_shifted(
    pass: &mut ListPass<'_>,
    origin: ListOrigin,
    shifted: &str,
    at: (u32, u32),
    delta: (u32, u32),
    allow_unquoted: bool,
) -> Option<std::sync::Arc<std::collections::HashSet<String>>> {
    if shifted.is_empty() {
        return Some(Default::default());
    }
    if let Some(inner) = shifted.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return Some(cached_inline_list_set(&undouble_quotes(inner)));
    }
    let (sheet, rect) = match list_reference(pass, origin, shifted, at, delta) {
        ListSrc::Reference(sheet, rect) => (sheet, rect),
        ListSrc::Empty => return Some(Default::default()),
        ListSrc::Invalid => return None,
        ListSrc::NotRef => {
            return allow_unquoted.then(|| inline_items_unquoted(shifted)).flatten()
                .map(|v| std::sync::Arc::new(v.into_iter().collect()));
        }
    };
    thread_local! {
        static RECT_CACHE: std::cell::RefCell<Vec<CachedRectEntry>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    RECT_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        let cur_ver = sheet.cell_version();
        if let Some(pos) = cache.iter().position(|e| {
            e.sheet_id == sheet.identity
                && e.rect == rect
                && (&e.last_version == cur_ver || slabs_match_rect(sheet, rect, &e.slabs))
        }) {
            cache[pos].last_version = cur_ver.clone();
            let arc = cache[pos].set.clone();
            if pos != 0 {
                cache.swap(0, pos);
            }
            return Some(arc);
        }
        let set = std::sync::Arc::new(collect_rect_set(sheet, rect));
        let slabs = rect_slabs(sheet, rect);
        cache.retain(|e| {
            !(e.sheet_id == sheet.identity && e.rect == rect)
                && e.slabs.iter().all(|(_, _, w)| w.strong_count() > 0)
        });
        if cache.len() >= 64 {
            cache.pop();
        }
        cache.insert(
            0,
            CachedRectEntry {
                sheet_id: sheet.identity,
                rect,
                last_version: cur_ver.clone(),
                slabs,
                set: set.clone(),
            },
        );
        Some(set)
    })
}

pub fn cached_list_set_wb(
    wb: &crate::model::Workbook,
    si: usize,
    dv: &DataValidation,
    r: u32,
    c: u32,
) -> Option<std::sync::Arc<std::collections::HashSet<String>>> {
    let mut pass = ListPass::new(wb);
    if let Some(original) = portable::original(wb, si, dv) {
        return portable::next_choices(&mut pass, si, original, r, c)
            .map(|choices| std::sync::Arc::new(choices.into_iter().collect()));
    }
    if let Some(literal) = inline_list_literal(&dv.f1) {
        return Some(cached_inline_list_set(&literal));
    }
    let allow_unquoted = !dv.f1.trim().starts_with('=');
    let mut origin = ListOrigin::cell(si);
    let (ar, ac) = range_anchor(dv, r, c);
    let expr = origin.source(wb, &dv.f1, None)?.at((r - ar, c - ac))?;
    let shifted = shift_list_formula(expr, r - ar, c - ac, None);
    cached_list_set_for_shifted(&mut pass, origin, &shifted, (r, c), (r - ar, c - ac), allow_unquoted)
}

/// 日期和百分比按数字保存，验证时也要尝试当前目标格的显示形式。
fn matches_list_value(
    wb: &crate::Workbook, si: usize, value: &Value, r: u32, c: u32,
    contains: impl Fn(&str) -> bool,
) -> bool {
    value.with_display_str(&contains) || {
        let format = &wb.styles.get(wb.sheet(si).style_of(r, c)).format;
        contains(&crate::style::format_value_in(wb.date_system, value, format))
    }
}

/// 带工作簿上下文的校验入口：列表来源可解析为命名区域或跨表区域，并复用版本安全的候选集合缓存。
pub fn validate_wb<F>(
    wb: &crate::model::Workbook,
    si: usize,
    dv: &DataValidation,
    value: &Value,
    r: u32,
    c: u32,
    formula_eval: F,
) -> bool
where
    F: FnMut(&str, u32, u32) -> crate::formula::FValue,
{
    if dv.kind == DvKind::List {
        if matches!(value, Value::Empty) {
            return dv.allow_blank;
        }
        let Some(set) = cached_list_set_wb(wb, si, dv, r, c) else {
            return false;
        };
        if set.is_empty() {
            return false;
        }
        return match value {
            Value::Text(s) if dv.multi_select => valid_selection(s, |item| set.contains(item)),
            Value::Text(s) => set.contains(s.as_ref()),
            _ => matches_list_value(wb, si, value, r, c, |s| set.contains(s)),
        };
    }
    validate_impl(dv, value, wb.sheet(si), r, c, wb.date_system, None, formula_eval)
}

fn validate_impl<F>(
    dv: &DataValidation,
    value: &Value,
    sheet: &Sheet,
    r: u32,
    c: u32,
    sys: crate::model::DateSystem,
    resolved_list: Option<&[String]>,
    mut formula_eval: F,
) -> bool
where
    F: FnMut(&str, u32, u32) -> crate::formula::FValue,
{
    if matches!(value, Value::Empty) {
        return dv.allow_blank;
    }
    match dv.kind {
        DvKind::Any => true,
        DvKind::List => {
            let local;
            let items = match resolved_list {
                Some(v) => v,
                None => { local = list_items(dv, sheet); &local }
            };
            // 带工作簿上下文时，空列表意味着来源无法解析或确实没有候选；
            // 不能像旧逻辑那样把非法值全部放行。
            if items.is_empty() {
                return resolved_list.is_none();
            }
            let text = value.display();
            if dv.multi_select { valid_selection(&text, |item| items.iter().any(|s| s == item)) }
            else { items.iter().any(|i| i == &text) }
        }
        DvKind::Custom => {
            let f = if dv.has_literal_duplicate_check() { &dv.f2 } else { &dv.f1 }.trim();
            if f.is_empty() {
                return true;
            }
            match formula_eval(f, r, c) {
                crate::formula::FValue::Bool(true) => true,
                crate::formula::FValue::Number(n) => n.is_finite() && n != 0.0,
                _ => false,
            }
        }
        DvKind::TextLength => {
            let len = value.with_display_str(|s| s.chars().count()) as f64;
            let Some(a) = bound_value_in(&dv.f1, r, c, sys, &mut formula_eval) else { return false };
            let b = if dv.op.needs_pair() {
                bound_value_in(&dv.f2, r, c, sys, &mut formula_eval)
            } else {
                None
            };
            if dv.op.needs_pair() && b.is_none() {
                return false;
            }
            cmp_ok(dv.op, len, a, b)
        }
        DvKind::Whole | DvKind::Decimal | DvKind::Date | DvKind::Time => {
            let Some(v) = num_of(value) else { return false };
            if dv.kind == DvKind::Whole && (v.fract() != 0.0) {
                return false;
            }
            let Some(a) = bound_value_in(&dv.f1, r, c, sys, &mut formula_eval) else { return false };
            let b = if dv.op.needs_pair() {
                bound_value_in(&dv.f2, r, c, sys, &mut formula_eval)
            } else {
                None
            };
            if dv.op.needs_pair() && b.is_none() {
                return false;
            }
            cmp_ok(dv.op, v, a, b)
        }
    }
}

/// 生成错误提示
pub fn error_text(dv: &DataValidation) -> String {
    if dv.error_msg.is_empty() {
        format!("输入值非法（{}）", dv.kind.label())
    } else {
        format!("{}：{}", dv.error_title, dv.error_msg)
    }
}

// ---------------------------------------------------------------------------
// XML 解析
// ---------------------------------------------------------------------------

use quick_xml::events::Event;
use quick_xml::reader::NsReader;

fn validation_attribute(key: &str, raw: &str) -> String {
    if matches!(key, "promptTitle" | "prompt" | "errorTitle" | "error") {
        if let Ok(text) = quick_xml::escape::unescape(raw) {
            return text.into_owned();
        }
    }
    crate::model::xml_unescape(raw)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DvSubField {
    Formula1,
    Formula2,
    Sqref,
}

fn xml_local_name(qname: &str) -> &str {
    qname.rsplit_once(':').map_or(qname, |(_, local)| local)
}

pub fn parse_validations(xml: &str) -> Vec<DataValidation> {
    if !xml.contains("dataValidation") {
        return Vec::new();
    }
    // Preserve root `<worksheet ...>` (or `<x:worksheet ...>`) namespace declarations while skipping multi-MB `<sheetData>...</sheetData>`.
    let pfx = crate::patch::worksheet_root_prefix(xml);
    let sd_close = format!("</{pfx}sheetData>");
    let ws_open = format!("<{pfx}worksheet");
    let trimmed_xml: std::borrow::Cow<'_, str> = if let Some(sd_end) = xml.rfind(&sd_close) {
        let after_sd = sd_end + sd_close.len();
        if let Some(ws_start) = crate::patch::find_exact_open_tag(xml, &ws_open)
            && let Some(ws_gt) = crate::patch::open_tag_end(xml, ws_start)
        {
            let head = &xml[ws_start..=ws_gt];
            if head.ends_with("/>") {
                std::borrow::Cow::Borrowed(xml)
            } else {
                let mut s = String::with_capacity(head.len() + xml.len() - after_sd);
                s.push_str(head);
                s.push_str(&xml[after_sd..]);
                std::borrow::Cow::Owned(s)
            }
        } else {
            std::borrow::Cow::Borrowed(xml)
        }
    } else {
        std::borrow::Cow::Borrowed(xml)
    };
    let mut out: Vec<DataValidation> = Vec::new();
    let mut r = NsReader::from_str(&trimmed_xml);
    let mut cur: Option<DataValidation> = None;
    let mut duplicate_check = None;
    let mut has_range = false;
    let mut field: Option<DvSubField> = None;
    let mut buf = String::new();
    loop {
        match r.read_event() {
            Ok(Event::Start(e)) if xml_local_name(e.name().as_ref()) == "dataValidation" => {
                let mut dv = DataValidation::default();
                duplicate_check = None;
                has_range = false;
                let mut show_dropdown_attr: Option<bool> = None;
                for a in e.attributes().flatten() {
                    let k = a.key.as_ref().to_string();
                    let v = validation_attribute(&k, a.value.as_ref());
                    match k.as_str() {
                        "type" => dv.kind = DvKind::from_xml(&v),
                        "operator" => dv.op = DvOp::from_xml(&v),
                        "allowBlank" => dv.allow_blank = v == "1" || v == "true",
                        _ if matches!(r.resolver().resolve_attribute(a.key).0,
                            quick_xml::name::ResolveResult::Bound(ns) if ns.as_ref() == "urn:cellan:validation") => {
                            match a.key.local_name().as_ref() {
                                "duplicateCheck" => duplicate_check = Some(v),
                                "multiSelect" => dv.multi_select = v == "1" || v == "true",
                                "pillStyle" => dv.pill_style = v == "1" || v == "true",
                                "optionColors" => dv.option_colors = decode_option_colors_attr(&v),
                                "cascadeClear" => dv.cascade_clear = v == "1" || v == "true",
                                _ => {}
                            }
                        }
                        "showDropDown" => show_dropdown_attr = Some(v == "1" || v == "true"),
                        "showErrorMessage" => dv.show_error = v == "1" || v == "true",
                        "showInputMessage" => dv.show_prompt = v == "1" || v == "true",
                        "errorStyle" => dv.error_style = DvStyle::from_xml(&v),
                        "sqref" => {
                            dv.ranges = crate::cf::parse_sqref(&v);
                            has_range = !dv.ranges.is_empty();
                        }
                        "formula1" => dv.f1 = v,
                        "formula2" => dv.f2 = v,
                        "errorTitle" => dv.error_title = v,
                        "error" => dv.error_msg = v,
                        "promptTitle" => dv.prompt_title = v,
                        "prompt" => dv.prompt_msg = v,
                        _ => {}
                    }
                }
                dv.show_dropdown = !show_dropdown_attr.unwrap_or(false);
                cur = Some(dv);
            }
            Ok(Event::Empty(e)) if xml_local_name(e.name().as_ref()) == "dataValidation" => {
                let mut dv = DataValidation::default();
                has_range = false;
                let mut show_dropdown_attr: Option<bool> = None;
                for a in e.attributes().flatten() {
                    let k = a.key.as_ref().to_string();
                    let v = validation_attribute(&k, a.value.as_ref());
                    match k.as_str() {
                        "type" => dv.kind = DvKind::from_xml(&v),
                        "operator" => dv.op = DvOp::from_xml(&v),
                        "allowBlank" => dv.allow_blank = v == "1" || v == "true",
                        _ if matches!(r.resolver().resolve_attribute(a.key).0,
                            quick_xml::name::ResolveResult::Bound(ns) if ns.as_ref() == "urn:cellan:validation") => {
                            match a.key.local_name().as_ref() {
                                "multiSelect" => dv.multi_select = v == "1" || v == "true",
                                "pillStyle" => dv.pill_style = v == "1" || v == "true",
                                "optionColors" => dv.option_colors = decode_option_colors_attr(&v),
                                "cascadeClear" => dv.cascade_clear = v == "1" || v == "true",
                                _ => {}
                            }
                        }
                        "showDropDown" => show_dropdown_attr = Some(v == "1" || v == "true"),
                        "showErrorMessage" => dv.show_error = v == "1" || v == "true",
                        "showInputMessage" => dv.show_prompt = v == "1" || v == "true",
                        "errorStyle" => dv.error_style = DvStyle::from_xml(&v),
                        "sqref" => {
                            dv.ranges = crate::cf::parse_sqref(&v);
                            has_range = !dv.ranges.is_empty();
                        }
                        "formula1" => dv.f1 = v,
                        "formula2" => dv.f2 = v,
                        "errorTitle" => dv.error_title = v,
                        "error" => dv.error_msg = v,
                        "promptTitle" => dv.prompt_title = v,
                        "prompt" => dv.prompt_msg = v,
                        _ => {}
                    }
                }
                dv.show_dropdown = !show_dropdown_attr.unwrap_or(false);
                if has_range {
                    out.push(dv);
                }
            }
            Ok(Event::Start(e)) if cur.is_some() => {
                match xml_local_name(e.name().as_ref()) {
                    "formula1" => {
                        field = Some(DvSubField::Formula1);
                        buf.clear();
                    }
                    "formula2" => {
                        field = Some(DvSubField::Formula2);
                        buf.clear();
                    }
                    "sqref" => {
                        field = Some(DvSubField::Sqref);
                        buf.clear();
                    }
                    // `<x14:formula1><xm:f>...</xm:f></x14:formula1>`: keep `field` active so `<xm:f>` text is captured.
                    _ => {}
                }
            }
            Ok(Event::Text(t)) if field.is_some() => {
                let raw: &str = &t;
                buf.push_str(&crate::model::xml_unescape(raw));
            }
            // quick_xml 把 &quot; 这类实体单独发成 GeneralRef；不接住的话
            // 内联序列 "甲,乙" 的引号会整个丢掉，重开后来源就解析不出来了。
            Ok(Event::GeneralRef(e)) if field.is_some() => {
                let name: String = e.into_inner().to_string();
                buf.push_str(&crate::model::resolve_entity(&name));
            }
            Ok(Event::End(e)) if xml_local_name(e.name().as_ref()) == "dataValidation" => {
                field = None;
                buf.clear();
                if let Some(mut dv) = cur.take() {
                    if has_range {
                        // Only restore the editor's shorthand if it exactly reproduces
                        // the standard Excel rule. Never execute metadata as a formula.
                        if dv.kind == DvKind::Custom && dv.f2.is_empty()
                            && let Some(short) = duplicate_check.take()
                            && duplicate_check_pair(&short, &dv.f1)
                        {
                            dv.f2 = std::mem::replace(&mut dv.f1, short);
                        }
                        out.push(dv);
                    }
                }
            }
            Ok(Event::End(e)) if field.is_some() => {
                let qname = e.name();
                let local = xml_local_name(qname.as_ref());
                let matched = match (field, local) {
                    (Some(DvSubField::Formula1), "formula1") => {
                        if let Some(dv) = cur.as_mut() {
                            dv.f1 = buf.trim().to_string();
                        }
                        true
                    }
                    (Some(DvSubField::Formula2), "formula2") => {
                        if let Some(dv) = cur.as_mut() {
                            dv.f2 = buf.trim().to_string();
                        }
                        true
                    }
                    (Some(DvSubField::Sqref), "sqref") => {
                        if let Some(dv) = cur.as_mut() {
                            dv.ranges = crate::cf::parse_sqref(buf.trim());
                            has_range = !dv.ranges.is_empty();
                        }
                        true
                    }
                    // Ignore inner `</xm:f>` so buffered formula text survives until `</x14:formula1|2>`.
                    _ => false,
                };
                if matched {
                    field = None;
                    buf.clear();
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    // Attribute, element and x14 forms all carry the same OOXML formula.
    // Decode after collecting the full text, including escaped string data.
    for validation in &mut out {
        for source in [&mut validation.f1, &mut validation.f2] {
            if let std::borrow::Cow::Owned(decoded) = crate::normalize_formula_cow(source) {
                *source = decoded;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Cell;

    fn sheet() -> Sheet {
        let mut s = Sheet::new("T");
        s.set(0, 0, Cell { value: Value::Text("甲".into()), formula: None });
        s.set(1, 0, Cell { value: Value::Text("乙".into()), formula: None });
        s
    }

    #[test]
    fn list_inline_and_range() {
        let sh = sheet();
        let mut dv = DataValidation::default();
        dv.kind = DvKind::List;
        dv.f1 = "\"红,绿,蓝\"".into();
        assert_eq!(list_items(&dv, &sh), vec!["红", "绿", "蓝"]);
        dv.f1 = "$A$1:$A$2".into();
        assert_eq!(list_items(&dv, &sh), vec!["甲", "乙"]);
        // 校验
        let items_dv = DataValidation { kind: DvKind::List, f1: "\"红,绿\"".into(), ..Default::default() };
        assert!(validate(&items_dv, &Value::Text("红".into()), &sh, 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));
        assert!(!validate(&items_dv, &Value::Text("黄".into()), &sh, 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));
        assert!(validate(&items_dv, &Value::Empty, &sh, 0, 0, |_, _, _| crate::formula::FValue::Bool(true)), "空值默认允许");
    }

    #[test]
    fn whole_and_decimal_bounds() {
        let sh = sheet();
        let dv = DataValidation {
            kind: DvKind::Whole,
            op: DvOp::Between,
            f1: "1".into(),
            f2: "10".into(),
            ..Default::default()
        };
        assert!(validate(&dv, &Value::Number(5.0), &sh, 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));
        assert!(!validate(&dv, &Value::Number(11.0), &sh, 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));
        assert!(!validate(&dv, &Value::Number(5.5), &sh, 0, 0, |_, _, _| crate::formula::FValue::Bool(true)), "整型不接受小数");
        assert!(!validate(&dv, &Value::Text("abc".into()), &sh, 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));

        let dv2 = DataValidation {
            kind: DvKind::Decimal,
            op: DvOp::Greater,
            f1: "0".into(),
            ..Default::default()
        };
        assert!(validate(&dv2, &Value::Number(0.5), &sh, 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));
        assert!(!validate(&dv2, &Value::Number(0.0), &sh, 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));
    }

    #[test]
    fn text_length_and_custom() {
        let sh = sheet();
        let dv = DataValidation {
            kind: DvKind::TextLength,
            op: DvOp::LessEq,
            f1: "3".into(),
            ..Default::default()
        };
        assert!(validate(&dv, &Value::Text("abc".into()), &sh, 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));
        assert!(!validate(&dv, &Value::Text("abcd".into()), &sh, 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));

        let custom = DataValidation { kind: DvKind::Custom, f1: "MOD(A1,2)=0".into(), ..Default::default() };
        assert!(validate(&custom, &Value::Number(4.0), &sh, 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));
        assert!(!validate(&custom, &Value::Number(4.0), &sh, 0, 0, |_, _, _| crate::formula::FValue::Bool(false)));
        assert!(validate(&custom, &Value::Number(4.0), &sh, 0, 0, |_, _, _| crate::formula::FValue::Number(2.0)));
        assert!(!validate(&custom, &Value::Number(4.0), &sh, 0, 0, |_, _, _| crate::formula::FValue::Number(0.0)));
        assert!(!validate(&custom, &Value::Number(4.0), &sh, 0, 0, |_, _, _| crate::formula::FValue::Error(crate::formula::ErrKind::Value)));
        assert!(!validate(&custom, &Value::Number(4.0), &sh, 0, 0, |_, _, _| crate::formula::FValue::Text("TRUE".into())));

        let sys = crate::model::DateSystem::default();
        assert!(custom.needs_formula_eval(sys));
        assert!(!dv.needs_formula_eval(sys));
        let formula_bound = DataValidation {
            kind: DvKind::Whole,
            op: DvOp::Between,
            f1: "1".into(),
            f2: "=$B$1".into(),
            ..Default::default()
        };
        assert!(formula_bound.needs_formula_eval(sys));
        let list = DataValidation { kind: DvKind::List, f1: "=$A$1:$A$3".into(), ..Default::default() };
        assert!(!list.needs_formula_eval(sys));
    }

    #[test]
    fn workbook_lists_and_formula_bounds() {
        use crate::model::{Cell, Value, Workbook};
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        let mut list = crate::model::Sheet::default();
        list.name = "列表".into();
        list.set(0, 0, Cell { value: Value::Text("甲".into()), formula: None });
        list.set(1, 0, Cell { value: Value::Text("乙".into()), formula: None });
        wb.sheets.push(list);
        wb.names.push(("甲乙".into(), None, "'列表'!$A$1:$A$2".into()));

        let named = DataValidation { kind: DvKind::List, f1: "=甲乙".into(), ..Default::default() };
        assert!(validate_wb(&wb, 0, &named, &Value::Text("甲".into()), 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));
        assert!(!validate_wb(&wb, 0, &named, &Value::Text("丙".into()), 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));

        // 跨表区域，不经过名称
        let cross = DataValidation { kind: DvKind::List, f1: "列表!$A$1:$A$2".into(), ..Default::default() };
        assert!(validate_wb(&wb, 0, &cross, &Value::Text("乙".into()), 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));
        assert!(!validate_wb(&wb, 0, &cross, &Value::Text("甲2".into()), 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));

        // 无法解析的名称必须拒绝，不能退回“全部允许”
        let bad = DataValidation { kind: DvKind::List, f1: "=不存在".into(), ..Default::default() };
        assert!(!validate_wb(&wb, 0, &bad, &Value::Text("甲".into()), 0, 0, |_, _, _| crate::formula::FValue::Bool(true)));

        // 公式阈值 =A1；A1=1
        let mut calc = crate::formula::Calc::new(&wb);
        let bound = DataValidation {
            kind: DvKind::Decimal,
            op: DvOp::GreaterEq,
            f1: "=$A$1".into(),
            ..Default::default()
        };
        let mut eval = |f: &str, rr: u32, cc: u32| {
            let shifted = crate::cf::shift_formula(f.trim_start_matches('='), rr, cc);
            crate::formula::parse(&shifted)
                .map(|n| calc.eval_node(&n, 0))
                .unwrap_or(crate::formula::FValue::Error(crate::formula::ErrKind::Value))
        };
        assert!(!validate_wb(&wb, 0, &bound, &Value::Number(0.0), 0, 1, &mut eval));
        assert!(validate_wb(&wb, 0, &bound, &Value::Number(2.0), 0, 1, &mut eval));
    }

    #[test]
    fn threshold_follows_referenced_cell_and_list_skips_blanks() {
        use crate::model::{Cell, Value, Workbook};
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        let mut list = crate::model::Sheet::default();
        list.name = "列表".into();
        list.set(0, 0, Cell { value: Value::Text("甲".into()), formula: None });
        list.set(1, 0, Cell { value: Value::Text("乙".into()), formula: None });
        // A3/A4 留空：列表区域里的空白不得变成候选，也不得整段失效
        wb.sheets.push(list);

        // 单值区域
        let single = DataValidation { kind: DvKind::List, f1: "=列表!$A$1".into(), ..Default::default() };
        assert_eq!(
            list_items_wb(&wb, 0, &single, 0, 0).as_deref(),
            Some(&["甲".to_string()][..])
        );
        // 含空白的多格区域
        let gap = DataValidation { kind: DvKind::List, f1: "=列表!$A$1:$A$4".into(), ..Default::default() };
        assert_eq!(
            list_items_wb(&wb, 0, &gap, 0, 0).as_deref(),
            Some(&["甲".to_string(), "乙".to_string()][..]),
            "空白跳过，不能变成空候选"
        );
        let mut ev = |_: &str, _: u32, _: u32| crate::formula::FValue::Bool(true);
        assert!(validate_wb(&wb, 0, &gap, &Value::Text("乙".into()), 0, 0, &mut ev));
        // 空白输入由 allow_blank 决定，不走候选列表
        let strict = DataValidation { allow_blank: false, ..gap.clone() };
        assert!(!validate_wb(&wb, 0, &strict, &Value::Empty, 0, 0, &mut ev), "allow_blank=false 时空值拒绝");

        // 阈值引用 A1：改 A1 后同一规则立即跟着变
        let bound = DataValidation {
            kind: DvKind::Whole,
            op: DvOp::GreaterEq,
            f1: "=$A$1".into(),
            ..Default::default()
        };
        let check = |wb: &Workbook, v: f64| {
            let mut calc = crate::formula::Calc::new(wb);
            let mut ev = |f: &str, rr: u32, cc: u32| {
                let shifted = crate::cf::shift_formula(f.trim_start_matches('='), rr, cc);
                crate::formula::parse(&shifted)
                    .map(|n| calc.eval_node(&n, 0))
                    .unwrap_or(crate::formula::FValue::Error(crate::formula::ErrKind::Value))
            };
            validate_wb(wb, 0, &bound, &Value::Number(v), 0, 2, &mut ev)
        };
        assert!(check(&wb, 10.0), "A1=10 时 10 通过");
        assert!(!check(&wb, 9.0), "A1=10 时 9 拒绝");
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        assert!(check(&wb, 100.0), "A1 改成 100 后 100 通过");
        assert!(!check(&wb, 11.0), "A1 改成 100 后 11 拒绝");
    }

    #[test]
    fn unsafe_list_sources_do_not_panic_or_turn_into_values() {
        let wb = crate::model::Workbook::new_blank();
        for f1 in [
            "=SUMPRODUCT(1,2)",
            "=ABCDEFGHIJKLMNOPQRSTUVWXYZ",
            "=A1:A2:A3",
            "=A999999999999999999999",
        ] {
            let dv = DataValidation { kind: DvKind::List, f1: f1.into(), ..Default::default() };
            assert!(list_items_wb(&wb, 0, &dv, 0, 0).is_none(), "不应把 {f1} 当列表来源");
        }
    }

    /// 动态列表来源按 Excel 语义解析：OFFSET/INDIRECT/FILTER(非空)/名称，以及相对来源按
    /// 规则范围左上角平移。基准值来自本机 Excel COM 实测（见 docs 证据）。
    #[test]
    fn dynamic_list_sources_follow_excel_semantics() {
        use crate::model::{Cell, Sheet, Value, Workbook};
        let mut wb = Workbook::new_blank();
        for (i, v) in [10.0, 20.0, 30.0].iter().enumerate() {
            wb.sheets[0].set(i as u32, 0, Cell { value: Value::Number(*v), formula: None });
        }
        let mut list = Sheet::default();
        list.name = "列表".into();
        for (i, t) in ["甲", "乙", "丙"].iter().enumerate() {
            list.set(i as u32, 0, Cell { value: Value::Text((*t).into()), formula: None });
        }
        wb.sheets.push(list);
        let mut paren = Sheet::default();
        paren.name = "预算(2026)".into();
        paren.set(0, 0, Cell { value: Value::Text("甲".into()), formula: None });
        paren.set(1, 0, Cell { value: Value::Text("乙".into()), formula: None });
        wb.sheets.push(paren);
        wb.names.push(("动态".into(), None, "=OFFSET(列表!$A$1,0,0,COUNTA(列表!$A$1:$A$3),1)".into()));

        let off = DataValidation {
            kind: DvKind::List,
            f1: "=OFFSET(列表!$A$1,0,0,COUNTA(列表!$A$1:$A$4),1)".into(),
            ..Default::default()
        };
        assert_eq!(
            list_items_wb(&wb, 0, &off, 0, 0).as_deref(),
            Some(&["甲".to_string(), "乙".to_string(), "丙".to_string()][..])
        );

        let ind = DataValidation {
            kind: DvKind::List,
            f1: "=INDIRECT(\"列表!A1:A2\")".into(),
            ..Default::default()
        };
        assert_eq!(
            list_items_wb(&wb, 0, &ind, 0, 0).as_deref(),
            Some(&["甲".to_string(), "乙".to_string()][..])
        );

        let filt = DataValidation {
            kind: DvKind::List,
            f1: "=FILTER(列表!$A$1:$A$4,列表!$A$1:$A$4<>\"\")".into(),
            ..Default::default()
        };
        assert_eq!(
            list_items_wb(&wb, 0, &filt, 0, 0).as_deref(),
            Some(&["甲".to_string(), "乙".to_string(), "丙".to_string()][..])
        );

        let named = DataValidation { kind: DvKind::List, f1: "=动态".into(), ..Default::default() };
        assert_eq!(
            list_items_wb(&wb, 0, &named, 0, 0).as_deref(),
            Some(&["甲".to_string(), "乙".to_string(), "丙".to_string()][..])
        );

        let par = DataValidation {
            kind: DvKind::List,
            f1: "='预算(2026)'!$A$1:$A$2".into(),
            ..Default::default()
        };
        assert_eq!(
            list_items_wb(&wb, 0, &par, 0, 0).as_deref(),
            Some(&["甲".to_string(), "乙".to_string()][..]),
            "带括号的表名不能被当成动态公式拒绝"
        );
        let mut ev = |_: &str, _: u32, _: u32| crate::formula::FValue::Bool(true);
        assert!(validate_wb(&wb, 0, &par, &Value::Text("乙".into()), 0, 0, &mut ev));
        assert!(!validate_wb(&wb, 0, &par, &Value::Text("丙".into()), 0, 0, &mut ev));

        let rel = DataValidation {
            kind: DvKind::List,
            f1: "=$A1:$A2".into(),
            ranges: vec![(1, 2, 2, 2)],
            ..Default::default()
        };
        assert_eq!(
            list_items_wb(&wb, 0, &rel, 1, 2).as_deref(),
            Some(&["10".to_string(), "20".to_string()][..]),
            "C2 看 A1:A2"
        );
        assert_eq!(
            list_items_wb(&wb, 0, &rel, 2, 2).as_deref(),
            Some(&["20".to_string(), "30".to_string()][..]),
            "C3 看 A2:A3（和 Excel 的 Formula1 平移一致）"
        );
        let mut ev2 = |_: &str, _: u32, _: u32| crate::formula::FValue::Bool(true);
        assert!(validate_wb(&wb, 0, &rel, &Value::Number(30.0), 2, 2, &mut ev2));
        assert!(!validate_wb(&wb, 0, &rel, &Value::Number(10.0), 2, 2, &mut ev2));
    }

    #[test]
    fn prompt_and_error_text_preserve_numeric_references_and_literal_ampersands() {
        let attributes = r#"type="whole" sqref="A1" promptTitle="&#24405;&#x5165;" prompt="&amp;#65; &#x1F4CA;" errorTitle="&#x8D85;&#20986;" error="A&amp;B&#10;&quot;C&quot;&#13;&#9;&amp;#x42;""#;
        let xml = format!(
            "<dataValidations><dataValidation {attributes}/><dataValidation {attributes}><formula1>1</formula1></dataValidation></dataValidations>"
        );
        let rules = parse_validations(&xml);
        assert_eq!(rules.len(), 2);
        for rule in &rules {
            assert_eq!(rule.prompt_title, "录入");
            assert_eq!(rule.prompt_msg, "&#65; 📊");
            assert_eq!(rule.error_title, "超出");
            assert_eq!(rule.error_msg, "A&B\n\"C\"\r\t&#x42;");
        }
        let saved = crate::patch::dv_xml(&rules);
        let doc = roxmltree::Document::parse(&saved).unwrap();
        for node in doc.descendants().filter(|node| node.has_tag_name("dataValidation")) {
            assert_eq!(node.attribute("error"), Some(rules[0].error_msg.as_str()));
            assert_eq!(node.attribute("prompt"), Some("&#65; 📊"));
        }
        assert_eq!(parse_validations(&saved), rules);
    }

    #[test]
    fn parses_xml() {
        let xml = r#"<dataValidations count="2">
            <dataValidation type="list" allowBlank="1" sqref="B2:B10" formula1="&quot;甲,乙,丙&quot;"/>
            <dataValidation type="whole" operator="between" sqref="C2 C5" formula1="1" formula2="100" showDropDown="1" errorTitle="越界" error="只能填 1-100"/>
        </dataValidations>"#;
        let list = parse_validations(xml);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].kind, DvKind::List);
        assert_eq!(list[0].ranges, vec![(1, 1, 9, 1)]);
        assert!(list[0].show_dropdown, "没有 showDropDown 属性时应显示箭头");
        assert_eq!(list[1].op, DvOp::Between);
        assert_eq!(list[1].ranges.len(), 2);
        assert!(!list[1].show_dropdown, "showDropDown=1 表示隐藏箭头");
        assert_eq!(list[1].error_title, "越界");
    }
}

#[cfg(test)]
mod c07_offset_tests {
    use super::*;
    use crate::model::{Cell, Sheet, Value, Workbook};

    fn blank() -> Workbook {
        Workbook::new_blank()
    }

    fn put(sheet: &mut Sheet, r: u32, c: u32, v: Value) {
        sheet.set(r, c, Cell { value: v, formula: None });
    }

    fn list(f1: &str) -> DataValidation {
        DataValidation { kind: DvKind::List, f1: f1.into(), ..Default::default() }
    }

    /// OFFSET 省略 height/width 时继承 reference 的行列数；负数 height 反向展开。
    /// Excel 16.0 实测：ROWS(OFFSET($A$1:$A$3,0,0))=3、
    /// ROWS(OFFSET($A$3,0,0,-2,1))=2（$A$2:$A$3）。
    #[test]
    fn offset_inherits_reference_size_and_allows_negative_span() {
        let mut wb = blank();
        for (i, t) in ["甲", "乙", "丙", "丁"].iter().enumerate() {
            put(&mut wb.sheets[0], i as u32, 0, Value::Text((*t).into()));
        }
        assert_eq!(
            list_items_wb(&wb, 0, &list("=OFFSET($A$1:$A$3,0,0)"), 0, 0).as_deref(),
            Some(&["甲".to_string(), "乙".to_string(), "丙".to_string()][..]),
            "省略 height 必须继承 reference 的 3 行"
        );
        assert_eq!(
            list_items_wb(&wb, 0, &list("=OFFSET($A$1:$A$3,1,0)"), 0, 0).as_deref(),
            Some(&["乙".to_string(), "丙".to_string(), "丁".to_string()][..]),
            "平移 1 行后仍是 3 行高"
        );
        assert_eq!(
            list_items_wb(&wb, 0, &list("=OFFSET($A$3,0,0,-2,1)"), 0, 0).as_deref(),
            Some(&["乙".to_string(), "丙".to_string()][..]),
            "height=-2 从 A3 向上取 A2:A3"
        );
        assert_eq!(
            list_items_wb(&wb, 0, &list("=OFFSET($A$1,0,0,2,2)"), 0, 0).as_deref(),
            Some(&["甲".to_string(), "乙".to_string()][..]),
            "单格 reference + 显式 2x2 只取 A 列两格非空"
        );
    }

    /// 跨表 reference 只决定取哪张表，其余参数仍按公式所在表求值。
    /// Excel 16.0 实测：主表 A 列 2 个值、数据表 5 个值时
    /// =ROWS(OFFSET(数据!$A$1,0,0,COUNTA($A:$A),1)) 得 2。
    #[test]
    fn offset_arguments_keep_the_rule_sheet_context() {
        let mut wb = blank();
        put(&mut wb.sheets[0], 0, 0, Value::Number(1.0));
        put(&mut wb.sheets[0], 1, 0, Value::Number(2.0));
        let mut data = Sheet::default();
        data.name = "数据".into();
        for (i, v) in [100.0, 200.0, 300.0, 400.0, 500.0].iter().enumerate() {
            put(&mut data, i as u32, 0, Value::Number(*v));
        }
        wb.sheets.push(data);

        let dv = list("=OFFSET(数据!$A$1,0,0,COUNTA($A:$A),1)");
        assert_eq!(
            list_items_wb(&wb, 0, &dv, 0, 0).as_deref(),
            Some(&["100".to_string(), "200".to_string()][..]),
            "高度取主表 COUNTA=2，不是数据表的 5；400/500 不能被接受"
        );
        // 明确带表名的 COUNTA 才用数据表
        let dv2 = list("=OFFSET(数据!$A$1,0,0,COUNTA(数据!$A:$A),1)");
        assert_eq!(
            list_items_wb(&wb, 0, &dv2, 0, 0).as_deref(),
            Some(&["100".to_string(), "200".to_string(), "300".to_string(), "400".to_string(), "500".to_string()][..])
        );
    }
}


#[cfg(test)]
mod wave5_dv_cache_tests {
    use super::*;
    use crate::model::{Cell, Value, Workbook};

    #[test]
    fn same_sheet_range_list_cache_stays_warm_across_unrelated_edits_and_invalidates_on_source_edit() {
        let mut wb = Workbook::new_blank();
        for (r, item) in ["合格", "待检", "报废"].iter().enumerate() {
            wb.sheets[0].set(r as u32, 0, Cell { value: Value::Text((*item).into()), formula: None });
        }
        let dv = DataValidation {
            ranges: vec![(0, 1, 5_000, 1)],
            kind: DvKind::List,
            f1: "=$A$1:$A$10".into(),
            ..Default::default()
        };
        let arc_before = cached_list_set_wb(&wb, 0, &dv, 10, 1).unwrap();
        assert!(validate_wb(&wb, 0, &dv, &Value::Text("合格".into()), 10, 1, |_, _, _| crate::formula::FValue::Bool(true)));

        // Edit 100 cells in column B on the SAME sheet: A1:A10 slab pointers are unchanged -> exact Arc hit!
        for r in 0..100u32 {
            wb.sheets[0].set(r, 1, Cell { value: Value::Text("合格".into()), formula: None });
        }
        let arc_after_unrelated = cached_list_set_wb(&wb, 0, &dv, 50, 1).unwrap();
        assert!(
            std::sync::Arc::ptr_eq(&arc_before, &arc_after_unrelated),
            "same-sheet edits outside DV source range must keep cached HashSet warm"
        );

        // Edit A4 inside source range -> cache must invalidate and accept new item
        wb.sheets[0].set(3, 0, Cell { value: Value::Text("返修".into()), formula: None });
        assert!(validate_wb(&wb, 0, &dv, &Value::Text("返修".into()), 50, 1, |_, _, _| crate::formula::FValue::Bool(true)));
    }

    #[test]
    fn literal_lists_with_punctuation_parse_without_breaking_formulas_or_sheet_refs() {
        let mut wb = Workbook::new_blank();
        let mut comma_sheet = Sheet::new("A,B");
        comma_sheet.set(0, 0, Cell { value: Value::Text("表项1".into()), formula: None });
        comma_sheet.set(1, 0, Cell { value: Value::Text("表项2".into()), formula: None });
        wb.sheets.push(comma_sheet);

        let cases = [
            (r#""普通常规(A),普通常规(B)""#, vec!["普通常规(A)", "普通常规(B)"]),
            ("普通常规(A),普通常规(B)", vec!["普通常规(A)", "普通常规(B)"]),
            ("普通常规(A)，普通常规(B)", vec!["普通常规(A)", "普通常规(B)"]),
            ("08:30,14:00", vec!["08:30", "14:00"]),
            ("注意!,普通", vec!["注意!", "普通"]),
            (r#""普通常规""#, vec!["普通常规"]),
            (r#"="普通常规""#, vec!["普通常规"]),
            ("普通常规(A1),普通常规(B1)", vec!["普通常规(A1)", "普通常规(B1)"]),
        ];
        for (f1, expected) in cases {
            let dv = DataValidation {
                ranges: vec![(0, 0, 10, 0)],
                kind: DvKind::List,
                f1: f1.into(),
                ..Default::default()
            };
            assert_eq!(list_items(&dv, &wb.sheets[0]), expected, "list_items failed for {f1}");
            // Verify non-anchor row (5, 0) does NOT shift cell-like text inside literal lists!
            assert_eq!(
                list_items_wb(&wb, 0, &dv, 5, 0).as_deref(),
                Some(expected.iter().map(|s| s.to_string()).collect::<Vec<_>>().as_slice()),
                "list_items_wb failed for {f1}"
            );
            assert!(
                validate_wb(&wb, 0, &dv, &Value::Text(expected[0].into()), 5, 0, |_, _, _| {
                    crate::formula::FValue::Bool(true)
                }),
                "validate_wb should accept {} for {f1}",
                expected[0]
            );
            assert!(!validate_wb(
                &wb,
                0,
                &dv,
                &Value::Text("无关值".into()),
                5,
                0,
                |_, _, _| crate::formula::FValue::Bool(true)
            ));
            let mut membership = ListMembership::new(&wb, 0, &dv);
            assert_eq!(membership.contains(&Value::Text(expected[0].into()), 5, 0), Some(true));
            assert_eq!(membership.contains(&Value::Text("无关值".into()), 5, 0), Some(false));
        }

        // Cross-sheet reference with comma in single-quoted sheet name must still resolve as a sheet ref.
        let sheet_ref = DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            kind: DvKind::List,
            f1: "'A,B'!$A$1:$A$2".into(),
            ..Default::default()
        };
        assert_eq!(
            list_items_wb(&wb, 0, &sheet_ref, 0, 0).as_deref(),
            Some(&["表项1".to_string(), "表项2".to_string()][..])
        );

        // Explicit formulas and bare function calls must NOT be misparsed as literal lists.
        for bad in [
            "=SUMPRODUCT(1,2)",
            "SUMPRODUCT(1,2)",
            "=普通常规(A),普通常规(B)",
            "=不存在",
            "不存在",
        ] {
            let dv = DataValidation {
                ranges: vec![(0, 0, 0, 0)],
                kind: DvKind::List,
                f1: bad.into(),
                ..Default::default()
            };
            assert!(
                list_items_wb(&wb, 0, &dv, 0, 0).is_none(),
                "{bad} must not be treated as a literal list"
            );
            let mut membership = ListMembership::new(&wb, 0, &dv);
            assert_eq!(membership.contains(&Value::Text("1".into()), 0, 0), None);
        }
    }

    #[test]
    fn dv_index_lookup_precedence_and_rect_overlap() {
        let empty = DvIndex::new(&[]);
        assert!(empty.is_empty());
        assert_eq!(empty.find(&[], 0, 0), None);
        assert!(!empty.any_overlapping_rect(0, 0, 100, 100));

        let list = vec![
            DataValidation {
                ranges: vec![(10, 2, 20, 4)],
                f1: "rule0".into(),
                ..Default::default()
            },
            DataValidation {
                ranges: vec![(5, 1, 15, 3), (1000, 0, 11_737, 0)],
                f1: "rule1".into(),
                ..Default::default()
            },
        ];
        let idx = DvIndex::new(&list);
        assert!(!idx.is_empty());
        // Overlapping cell (12, 2) must return earliest rule (rule0).
        assert_eq!(idx.find_idx(12, 2), Some(0));
        assert_eq!(idx.find(&list, 12, 2).map(|d| d.f1.as_str()), Some("rule0"));
        assert_eq!(idx.find(&list, 6, 1).map(|d| d.f1.as_str()), Some("rule1"));
        assert_eq!(idx.find(&list, 11_737, 0).map(|d| d.f1.as_str()), Some("rule1"));
        assert_eq!(idx.find(&list, 11_738, 0), None);
        assert_eq!(idx.find(&list, 0, 0), None);

        assert!(idx.any_overlapping_rect(0, 0, 5, 1));
        assert!(!idx.any_overlapping_rect(0, 0, 4, 10));
        assert!(idx.any_overlapping_rect(500, 0, 1000, 0));
        assert!(!idx.any_overlapping_rect(500, 1, 2000, 5));
        assert!(!idx.any_overlapping_rect(20, 0, 10, 5)); // inverted
    }

    #[test]
    fn collect_rect_dedups_preserving_first_seen_order_and_sort_items_numeric_first() {
        let mut sh = Sheet::new("DvDedup");
        let vals = ["华东", "华北", "华东", "华南", "华北", "10", "2", "10"];
        for (r, &v) in vals.iter().enumerate() {
            if let Ok(n) = v.parse::<f64>() {
                sh.set(r as u32, 0, crate::model::Cell { value: Value::Number(n), formula: None });
            } else {
                sh.set(r as u32, 0, crate::model::Cell { value: Value::Text(v.into()), formula: None });
            }
        }
        // 大量重复值验证去重后仅保留首次出现的唯一项
        for r in 10..2_000u32 {
            sh.set(r, 0, crate::model::Cell { value: Value::Text("华东".into()), formula: None });
        }
        let mut got = collect_rect(&sh, (0, 0, 2_000, 0));
        assert_eq!(got, vec!["华东", "华北", "华南", "10", "2"]);
        sort_items(&mut got);
        assert_eq!(got, vec!["2", "10", "华东", "华北", "华南"]);
    }

    #[test]
    fn collect_rect_does_not_materialize_shared_formula_slabs() {
        let mut sh = Sheet::new("SharedDv");
        let tpl = std::sync::Arc::new(
            crate::refs::SharedFormulaTemplate::compile_normalized("=A1*2"),
        );
        for r in 0..512u32 {
            sh.set_loaded_shared_formula(
                r,
                1,
                Value::Number(f64::from((r % 5) * 2)),
                tpl.clone(),
                r as i32,
                0,
            );
        }
        let got = collect_rect(&sh, (0, 1, 511, 1));
        assert_eq!(got, vec!["0", "2", "4", "6", "8"]);
        let mut checked_slabs = 0usize;
        for (_, page) in sh.cells().iter_pages_in(0, 1) {
            if let Some(slab) = page.cols.get(1) {
                checked_slabs += 1;
                match slab.as_ref() {
                    crate::store::ColSlab::Mixed(cs) => {
                        assert!(
                            !cs.is_materialized(),
                            "collect_rect must not trigger dense_cache materialization on Shared formula slabs"
                        );
                    }
                    crate::store::ColSlab::Values(vs) => {
                        assert!(
                            !vs.is_materialized(),
                            "collect_rect must not trigger dense_cache materialization on Values slabs"
                        );
                    }
                    crate::store::ColSlab::Numbers(_) => {}
                }
            }
        }
        assert!(checked_slabs >= 2, "must cover at least 2 shared formula pages");
    }

    #[test]
    fn if_iferror_indirect_wrapper_and_cellan_pill_cascade_attrs_roundtrip() {
        use crate::model::{Cell, Sheet, Value, Workbook};
        let mut wb = Workbook::new_blank();
        let mut helper = Sheet::new("联动数据");
        helper.set(0, 0, Cell { value: Value::Text("杭州".into()), formula: None });
        helper.set(1, 0, Cell { value: Value::Text("宁波".into()), formula: None });
        helper.set(0, 1, Cell { value: Value::Text("默认项".into()), formula: None });
        wb.sheets.push(helper);
        wb.names.push(("_LD1_2_浙江".into(), None, "'联动数据'!$A$1:$A$2".into()));
        wb.names.push(("_LD1_FALLBACK".into(), None, "'联动数据'!$B$1:$B$1".into()));

        // IFERROR(INDIRECT(...), fallback) when A2 is empty -> falls back cleanly; when A2="浙江" -> resolves!
        let dv_iferr = DataValidation {
            ranges: vec![(1, 1, 5, 1)],
            kind: DvKind::List,
            f1: "=IFERROR(INDIRECT(\"_LD1_2_\"&A2),_LD1_FALLBACK)".into(),
            pill_style: true,
            option_colors: vec![
                ("杭州".into(), [59, 130, 246]),
                ("A=B,50%".into(), [16, 185, 129]),
            ],
            cascade_clear: true,
            ..Default::default()
        };
        assert_eq!(
            list_items_wb(&wb, 0, &dv_iferr, 1, 1).as_deref(),
            Some(&["默认项".to_string()][..])
        );
        wb.sheets[0].set(1, 0, Cell { value: Value::Text("浙江".into()), formula: None });
        assert_eq!(
            list_items_wb(&wb, 0, &dv_iferr, 1, 1).as_deref(),
            Some(&["杭州".to_string(), "宁波".to_string()][..])
        );

        // IF(A2="","",INDIRECT(...)) resolves when A2 populated!
        let dv_if = DataValidation {
            ranges: vec![(1, 1, 5, 1)],
            kind: DvKind::List,
            f1: "=IF(A2=\"\",\"\",INDIRECT(\"_LD1_2_\"&A2))".into(),
            ..Default::default()
        };
        assert_eq!(
            list_items_wb(&wb, 0, &dv_if, 1, 1).as_deref(),
            Some(&["杭州".to_string(), "宁波".to_string()][..])
        );

        // XML serialization & parsing roundtrip of cln:pillStyle / cln:optionColors / cln:cascadeClear
        let xml = crate::patch::dv_xml(&[dv_iferr.clone()]);
        assert!(xml.contains(r#"mc:Ignorable="cln""#));
        assert!(xml.contains(r#"cln:pillStyle="1""#));
        assert!(xml.contains(r#"cln:cascadeClear="1""#));
        assert!(xml.contains(r#"cln:optionColors="#));
        let parsed = parse_validations(&xml);
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].pill_style);
        assert!(parsed[0].cascade_clear);
        assert_eq!(parsed[0].option_colors, dv_iferr.option_colors);
    }

    #[test]
    fn decode_option_colors_attr_rejects_malformed_non_ascii_without_panic() {
        // M13: 6-byte non-ASCII UTF-8 hex ("中文") and percent-escape slicing into multi-byte UTF-8
        // must never panic on char boundary violations.
        assert!(decode_option_colors_attr("A=中文").is_empty());
        assert!(decode_option_colors_attr("A=+1+2+3").is_empty());
        assert_eq!(
            decode_option_colors_attr("%中=FF0000"),
            vec![("%中".to_string(), [0xFF, 0x00, 0x00])]
        );
        assert_eq!(
            decode_option_colors_attr("A%2中=00FF00"),
            vec![("A%2中".to_string(), [0x00, 0xFF, 0x00])]
        );
        assert_eq!(
            decode_option_colors_attr("高%FF值=112233"),
            vec![("高%FF值".to_string(), [0x11, 0x22, 0x33])]
        );
        // Mixed malformed + valid entries: malformed entries skipped cleanly, valid entries decoded!
        assert_eq!(
            decode_option_colors_attr("坏=中文,测试%2C标签%3D1=1A2B3C,%25正常=00FF00"),
            vec![
                ("测试,标签=1".to_string(), [0x1A, 0x2B, 0x3C]),
                ("%正常".to_string(), [0x00, 0xFF, 0x00]),
            ]
        );
    }

    #[test]
    fn c1_parse_bound_handles_multibyte_chinese_formulas_without_panic() {
        let sys = crate::model::DateSystem::D1900;
        // Byte offset 5 falls inside the 2nd CJK character (bytes 3..6) for all three strings.
        for expr in ["=参数表!A1", "=单价上限", "=日期下限", "参数表!A1", "单价上限", "日期下限"] {
            assert_eq!(parse_bound_in(expr, sys), None, "expr={expr}");
        }
        // Valid ASCII DATE(...) and TIME(...) literals must continue to parse case-insensitively.
        assert_eq!(
            parse_bound_in("=DATE(2026,1,1)", sys),
            crate::formula::functions::date_to_serial_in(sys, 2026, 1, 1)
        );
        assert_eq!(
            parse_bound_in("=date(2026, 1, 1)", sys),
            crate::formula::functions::date_to_serial_in(sys, 2026, 1, 1)
        );
        let t = parse_bound_in("=time(12,0,0)", sys).expect("TIME literal must parse");
        assert!((t - 0.5).abs() < 1e-9);

        // End-to-end validation against a Chinese sheet & defined name must not panic.
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].name = "主表".into();
        let mut param = Sheet::new("参数表");
        param.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        param.set(0, 1, Cell { value: Value::Number(100.0), formula: None });
        wb.sheets.push(param);
        wb.names.push(("单价上限".into(), None, "参数表!$B$1".into()));
        let dv = DataValidation {
            ranges: vec![(0, 0, 5, 0)],
            kind: DvKind::Decimal,
            op: DvOp::Between,
            f1: "=参数表!A1".into(),
            f2: "=单价上限".into(),
            ..Default::default()
        };
        let eval = |expr: &str, _r: u32, _c: u32| -> crate::formula::FValue {
            crate::formula::eval_formula(&wb, 0, expr)
        };
        assert!(validate_wb(&wb, 0, &dv, &Value::Number(50.0), 0, 0, eval));
        assert!(!validate_wb(&wb, 0, &dv, &Value::Number(150.0), 0, 0, eval));
        assert!(!validate_wb(&wb, 0, &dv, &Value::Number(5.0), 0, 0, eval));
    }
}

#[cfg(test)]
#[test]
fn list_prefix_is_decoded_in_attribute_element_and_x14_but_not_text() {
    for (xml, expected) in [
        (
            r#"<dataValidation type="list" sqref="B1" formula1="_xlfn.UNIQUE(A1:A2)"/>"#,
            "UNIQUE(A1:A2)",
        ),
        (
            r#"<dataValidation type="list" sqref="B1"><formula1>_xlfn._xlws.SORT(A1:A2)</formula1></dataValidation>"#,
            "SORT(A1:A2)",
        ),
        (
            r#"<x14:dataValidation type="list"><x14:formula1><xm:f>_xlfn._xlws.FILTER(A1:A2,A1:A2)</xm:f></x14:formula1><xm:sqref>B1</xm:sqref></x14:dataValidation>"#,
            "FILTER(A1:A2,A1:A2)",
        ),
        (
            r#"<dataValidation type="list" sqref="B1"><formula1>"_xlfn.UNIQUE(abc),正常"</formula1></dataValidation>"#,
            r#""_xlfn.UNIQUE(abc),正常""#,
        ),
    ] {
        let sheet = format!(
            r#"<worksheet xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main" xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main"><dataValidations count="1">{xml}</dataValidations></worksheet>"#
        );
        let rules = parse_validations(&sheet);
        assert_eq!(rules.len(), 1, "{xml}");
        assert_eq!(rules[0].f1.trim_start_matches('='), expected);
        assert_eq!(rules[0].ranges, vec![(0, 1, 0, 1)]);
    }
}
