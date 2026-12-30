//! 剪贴板里没有写明类型的文字：纯文本和网页表格。
//!
//! 识别规则在 `sheetcore::input_parse::parse_external_text`，与 CSV、分列等入口共用。这里只管
//! 一件事：同一段文字落进「文本」格要保留原文，落进「常规」格才转成数字并带上格式，
//! 而解析时还不知道会落到哪一格，所以先记下原文，写格子时再定。

use sheetcore::clipboard_xmlss::Kind;
use sheetcore::input_parse::{
    accepts_auto_format, applies_external_format, is_leading_zero_code, is_long_digit_code,
    parse_external_text, value_without_format,
};
use sheetcore::model::DateSystem;
use sheetcore::style::StyleTable;
use sheetcore::{Cell, Value};

pub(crate) type ClipRows = Vec<Vec<(Cell, u16)>>;

/// 解析好的剪贴板文字。`rows` 是落进「常规」格的结果。
#[derive(Clone, Default)]
pub(crate) struct ClipTable {
    pub(crate) rows: ClipRows,
    pub(crate) text: ClipText,
}

impl ClipTable {
    /// 每格都显示原文，用于粘贴为图片。
    pub(crate) fn into_source_text(mut self) -> ClipRows {
        for (i, row) in self.rows.iter_mut().enumerate() {
            for (j, (cell, _)) in row.iter_mut().enumerate() {
                if let Some(entry) = self.text.entry(i as u32, j as u32) {
                    cell.value = Value::Text(self.text.source(entry).into());
                }
            }
        }
        self.rows
    }
}

/// 被识别成数字、日期等的格子的原文和建议格式。其余格子原文就是值本身，不必记录。
#[derive(Clone, Default)]
pub(crate) struct ClipText {
    /// 按 (行, 列) 升序
    entries: Vec<Entry>,
    source: String,
    formats: Vec<String>,
    /// 源矩阵的行列数。平铺粘贴按它取余找回原文。
    size: (u32, u32),
    /// 整块都是纯文本，没有任何来源样式。
    pub(crate) plain: bool,
    /// Unquoted formulas with a possible workbook qualifier. Keep ordinary
    /// large text tables out of the link pass on the UI thread.
    pub(super) external_candidates: Vec<(u32, u32)>,
    /// 目标表受保护且不许改格式。日期没有格式会显示成五位数字，这时保留原文。
    pub(super) formats_locked: bool,
}

#[derive(Clone, Copy)]
struct Entry {
    row: u32,
    col: u32,
    start: usize,
    len: u32,
    /// `formats` 的下标加一，0 表示没有建议格式
    format: u32,
}

impl ClipText {
    pub(crate) fn plain() -> Self {
        Self { plain: true, ..Default::default() }
    }

    pub(crate) fn has_book_candidates(&self) -> bool {
        !self.external_candidates.is_empty()
    }

    /// Resolve only formulas that survived the paste policy and the target
    /// text format. This also handles a transposed or repeated source tile.
    pub(crate) fn bind_landed_formula(
        &self,
        cell: &mut Cell,
        session: Option<&mut super::cross_book::CrossBookPasteSession>,
    ) {
        if self.has_book_candidates()
            && let Some(session) = session
            && let Some(f) = cell.formula.as_mut()
            && f.contains('[') && f.contains('!')
        {
            *f = if self.plain {
                session.normalize_input_formula(f)
            } else {
                // Dense Office blocks already contain A1, unlike sparse XMLSS.
                session.normalize_xmlss_formula(f)
            }.into();
        }
    }

    /// 解析一个外来字段。必须按行列顺序调用。
    pub(crate) fn read(&mut self, row: u32, col: u32, field: &str, sys: DateSystem) -> Value {
        let parsed = parse_external_text(field, "", sys);
        self.push(row, col, field, &parsed.value, parsed.auto_format);
        parsed.value
    }

    pub(crate) fn push(&mut self, row: u32, col: u32, field: &str, value: &Value, format: Option<String>) {
        // 普通整数按位数还原就是原文；文本本身就是原文（去掉的前导撇号除外）。
        let same = match value {
            Value::Empty => true,
            Value::Text(_) => value.as_str() == Some(field),
            _ => format.is_none() && field.bytes().all(|b| b.is_ascii_digit()) && self.plain,
        };
        if same {
            return;
        }
        let format = format.map_or(0, |format| {
            let at = self.formats.iter().position(|f| *f == format).unwrap_or_else(|| {
                self.formats.push(format);
                self.formats.len() - 1
            });
            at as u32 + 1
        });
        let start = self.source.len();
        self.source.push_str(field);
        self.entries.push(Entry { row, col, start, len: field.len() as u32, format });
    }

    /// 解析结束时登记矩阵大小。
    pub(crate) fn finish(mut self, rows: &ClipRows) -> Self {
        self.size = (rows.len() as u32, rows.iter().map(Vec::len).max().unwrap_or(0) as u32);
        self
    }

    fn entry(&self, row: u32, col: u32) -> Option<Entry> {
        if self.entries.is_empty() {
            return None;
        }
        let key = (row % self.size.0, col % self.size.1);
        self.entries
            .binary_search_by_key(&key, |e| (e.row, e.col))
            .ok()
            .map(|at| self.entries[at])
    }

    fn source(&self, entry: Entry) -> &str {
        &self.source[entry.start..entry.start + entry.len as usize]
    }

    /// 源矩阵第 (row, col) 格落进数字格式为 `current` 的单元格：必要时把 `cell` 改回原文，
    /// 并返回要写进目标格的数字格式。
    pub(crate) fn settle(&self, row: u32, col: u32, cell: &mut Cell, current: &str) -> Option<&str> {
        if cell.is_blank() {
            return None;
        }
        let entry = self.entry(row, col);
        if current.trim() == "@" {
            if let Some(entry) = entry {
                *cell = Cell { value: Value::Text(self.source(entry).into()), formula: None };
            } else if self.plain {
                // 没有记录的只剩普通整数、文本和公式，公式的值就是原文。
                if let Value::Number(n) = cell.value {
                    cell.value = Value::Text(n.to_string().into());
                }
                cell.formula = None;
            }
            return None;
        }
        let entry = entry?;
        let format = &self.formats[(entry.format as usize).checked_sub(1)?];
        if !applies_external_format(current, format) {
            return None;
        }
        if self.formats_locked {
            cell.value = value_without_format(std::mem::take(&mut cell.value), format, self.source(entry));
            return None;
        }
        Some(format)
    }

    /// 同 [`Self::settle`]，并登记好目标格的新样式。
    pub(crate) fn land(
        &self,
        (row, col): (usize, usize),
        cell: &mut Cell,
        base: u16,
        styles: &mut StyleTable,
    ) -> Option<u16> {
        let format = self.settle(row as u32, col as u32, cell, &styles.get(base).format)?;
        match styles.derive_format(base, format) {
            Ok(id) => (id != base).then_some(id),
            Err(_) => {
                let entry = self.entry(row as u32, col as u32)?;
                cell.value = value_without_format(std::mem::take(&mut cell.value), format, self.source(entry));
                None
            }
        }
    }
}

/// Office/WPS/网页剪贴板里一格的值，以及来源没有给数字格式时该补的格式。所有富格式粘贴共用。
///
/// - `kind`：来源写明的类型；`None` 表示没有写明，按外来文字的公共规则识别。
/// - `format`：来源的数字格式；没有时传目标格的，目标也不知道就传空串。
/// - `has_formula`：带公式的格子只是取缓存值，之后会重算。
pub(crate) fn clip_value(
    kind: Option<Kind>,
    text: &str,
    format: &str,
    has_formula: bool,
    sys: DateSystem,
) -> (Value, Option<String>) {
    let t = text.trim();
    let as_text = || if text.is_empty() { Value::Empty } else { Value::Text(text.into()) };
    let value = match kind {
        None => return undeclared_value(text, format, sys),
        Some(Kind::Text) => as_text(),
        Some(_) if t.is_empty() => Value::Empty,
        Some(Kind::Number) => match declared_number(t) {
            Some(n) => Value::Number(n),
            None if has_formula => Value::Empty,
            None => as_text(),
        },
        Some(Kind::Bool) => Value::Bool(t == "1" || t.eq_ignore_ascii_case("true")),
        // 错误格还原成错误值，不能当文本，也不能当成 0。
        Some(Kind::Error) => {
            sheetcore::formula::ErrKind::from_text(t).map_or_else(as_text, Value::Error)
        }
        // XMLSS 给的是 ISO 文本，按目标簿的日期体系换算（1900 与 1904 差 1462 天）。
        Some(Kind::DateTime) => match sheetcore::clipboard_xmlss::iso_to_serial(sys, t) {
            Some((serial, _)) => {
                let suggested = (!has_formula && applies_external_format(format, "yyyy-mm-dd"))
                    .then(|| "yyyy-mm-dd".to_owned());
                return (Value::Number(serial), suggested);
            }
            None => as_text(),
        },
    };
    (value, None)
}

/// 来源写明是数字的文字。部分网页导出把身份证号、编号也标成数字，转换后还原不出原文的不能当数字。
fn declared_number(t: &str) -> Option<f64> {
    let t = if t.contains(',') { t.replace(',', "").into() } else { std::borrow::Cow::Borrowed(t) };
    if is_leading_zero_code(&t) {
        return None;
    }
    let n = t.parse::<f64>().ok().filter(|n| n.is_finite())?;
    (!is_long_digit_code(&t) || n.to_string() == *t).then_some(n)
}

fn undeclared_value(text: &str, format: &str, sys: DateSystem) -> (Value, Option<String>) {
    let t = text.trim();
    // 来源写明了 `000000` 这类数字格式，前导零是显示出来的，不是编号的一部分。
    if format.trim() != "@"
        && !accepts_auto_format(format)
        && is_leading_zero_code(t)
        && !is_long_digit_code(t)
        && let Ok(n) = t.parse::<f64>()
    {
        return (Value::Number(n), None);
    }
    let parsed = parse_external_text(text, format, sys);
    let suggested = parsed.auto_format.filter(|f| applies_external_format(format, f));
    (parsed.value, suggested)
}
