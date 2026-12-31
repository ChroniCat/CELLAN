//! 解析剪贴板上的 **XML Spreadsheet**（SpreadsheetML 2003）。
//!
//! Excel 复制区域时除了 HTML，还会放一份这个格式：里面有公式（R1C1）、缓存值、
//! 数据类型，以及字体名/字号/边框/数字格式——比 HTML 那条路拿到的还全。
//!
//! 实测样本（复制 A1:B2，B 列两个公式）：
//!
//! ```xml
//! <Cell ss:StyleID="s63" ss:Formula="=RC[-1]+R[1]C[-1]"><Data ss:Type="Number">3</Data></Cell>
//! ```
//!
//! 所以"带公式的粘贴"不需要解 OLE/BIFF：把 R1C1 折成 A1 就够了。

mod columns;
pub use columns::{escape_xmlss_into, sparse_column_xmlss, write_interior, xmlss_border_style};

use quick_xml::events::Event;
use quick_xml::Reader;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Number,
    Text,
    Bool,
    DateTime,
    Error,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub double_underline: bool,
    pub accounting_underline: bool,
    pub strike: bool,
    pub font: String,
    pub size: f32,
    pub color: Option<[u8; 3]>,
    pub fill: Option<[u8; 3]>,
    pub border: Option<[u8; 3]>,
    /// 四边独立边框颜色：[Top, Bottom, Left, Right]
    pub borders: [Option<[u8; 3]>; 4],
    pub border_styles: [u8; 4],
    pub num_format: String,
    /// 0 常规 1 左 2 中 3 右
    pub halign: u8,
    /// 0 下 1 中 2 上
    pub valign: u8,
    pub wrap: bool,
}

/// 与写出端共用线型表。单一粗细的线型（例如双线）不依赖 Weight。
pub(crate) fn xmlss_border_code(name: Option<&str>, weight: Option<u8>) -> u8 {
    let line = name.filter(|s| !s.is_empty()).unwrap_or("Continuous");
    let weight = weight.unwrap_or(1).min(3);
    let mut matched = None;
    for code in 0..=13 {
        let (label, w) = xmlss_border_style(code);
        if line.eq_ignore_ascii_case(label) {
            if w == weight {
                return code;
            }
            if matched.is_none() || w <= weight {
                matched = Some(code);
            }
        }
    }
    matched.unwrap_or(1)
}


/// SpreadsheetML 2003 spells out both the weight and the accounting variant.
pub fn underline_attribute(style: &crate::style::CellStyle) -> &'static str {
    match (style.underline, style.double_underline, style.accounting_underline) {
        (false, _, _) => "",
        (true, false, false) => r#" ss:Underline="Single""#,
        (true, true, false) => r#" ss:Underline="Double""#,
        (true, false, true) => r#" ss:Underline="SingleAccounting""#,
        (true, true, true) => r#" ss:Underline="DoubleAccounting""#,
    }
}

/// 序列号（含小数时间部分）→ XMLSS ISO DateTime 字符串（保留毫秒精度）
pub fn serial_to_iso(sys: crate::model::DateSystem, serial: f64) -> Option<String> {
    if !serial.is_finite() || serial < 0.0 {
        return None;
    }
    let mut day = serial.floor();
    let mut ms = ((serial - day) * 86_400_000.0).round() as i64;
    if ms >= 86_400_000 {
        day += 1.0;
        ms -= 86_400_000;
    }
    if ms < 0 {
        ms = 0;
    }
    let (y, m, d) = if !sys.is_1904() && day == 0.0 {
        (1899, 12, 31)
    } else {
        crate::formula::serial_to_date_in(sys, day)?
    };
    let hh = ms / 3_600_000;
    let rem = ms % 3_600_000;
    let mm = rem / 60_000;
    let rem = rem % 60_000;
    let ss = rem / 1000;
    let sub = rem % 1000;
    Some(format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{sub:03}"))
}

/// XMLSS 的 `<Data ss:Type="DateTime">1904-01-02T00:00:00</Data>` → 目标簿的序列号。
///
/// 跨工作簿复制日期**不能**照搬数字：1900 簿的 1 是 1900-01-01，1904 簿的 1 是 1904-01-02，
/// 差 1462 天。所以按 ISO 日期 + **目标簿的日期体系**重新算序列号；普通数字原样保留。
pub fn iso_to_serial(sys: crate::model::DateSystem, iso: &str) -> Option<(f64, (i32, u32, u32))> {
    let s = iso.trim();
    let (date_part, time_part) = match s.find(['T', ' ']) {
        Some(i) => (&s[..i], s[i + 1..].trim()),
        None => (s, ""),
    };
    let mut it = date_part.split('-');
    let y: i32 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let d: u32 = it.next()?.parse().ok()?;
    let serial = crate::formula::date_to_serial_in(sys, y, m, d)?;
    // 时间部分必须保留：XMLSS 的 DateTime 是完整时间戳，
    // "2024-03-01T12:00:00" 是中午，丢掉就成了午夜（差 0.5 天）。
    Some((serial + time_fraction(time_part)?, (y, m, d)))
}

/// "12:34:56.789" → 0.5242683…（一天的分数）；空串 → 0；格式不对 → None
pub(crate) fn time_fraction(t: &str) -> Option<f64> {
    let t = t.trim();
    if t.is_empty() {
        return Some(0.0);
    }
    // ISO 8601 uses 24:00 for the end of the day. Check the spelling so even
    // a nonzero subsecond too small to survive f64 parsing cannot roll over.
    if t == "24:00" || t == "24:00:00" || t.strip_prefix("24:00:00.").is_some_and(|fraction| {
        !fraction.is_empty() && fraction.bytes().all(|digit| digit == b'0')
    }) {
        return Some(1.0);
    }
    let mut parts = t.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let mi: f64 = parts.next()?.parse().ok()?;
    let sec: f64 = parts.next().unwrap_or("0").parse().ok()?;
    if !(0.0..24.0).contains(&h) || !(0.0..60.0).contains(&mi) || !(0.0..61.0).contains(&sec) {
        return None;
    }
    Some((h * 3600.0 + mi * 60.0 + sec) / 86_400.0)
}

#[derive(Clone, Debug, Default)]
pub struct Cell {
    /// 显示值（数值会保留原始文本，便于回退）
    pub text: String,
    pub kind: Kind,
    /// A1 形式、带前导 `=`；没有公式就是 None
    pub formula: Option<String>,
    pub style: Style,
    pub colspan: u32,
    pub rowspan: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Block {
    pub rows: Vec<Vec<Cell>>,
}

impl Block {
    pub fn cols(&self) -> usize {
        self.rows.iter().map(|r| r.len()).max().unwrap_or(0)
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() || self.cols() == 0
    }
}

/// 稀疏 XML Spreadsheet 单元格（保留原始 R1C1 公式以便按目标粘贴锚点 `(r0 + row, c0 + col)` 精算 A1 引用）。
#[derive(Clone, Debug, Default)]
pub struct SparseCell {
    pub row: u32,
    pub col: u32,
    pub text: String,
    pub kind: Kind,
    pub r1c1_formula: Option<String>,
    pub style_idx: u32,
    pub has_explicit_style: bool,
    /// A numeric source with a calendar format, retained when values-only strips styles.
    pub calendar_number: bool,
    pub colspan: u32,
    pub rowspan: u32,
}

/// 支持百万行整列（`ExpandedRowCount="1048576"`）与超 50 万格大选区的稀疏 XML Spreadsheet 块。
#[derive(Clone, Debug, Default)]
pub struct SparseBlock {
    pub rows: u32,
    pub cols: u32,
    pub full_columns: bool,
    pub date1904: bool,
    pub styles: Vec<Style>,
    /// Sorted `(rel_col, style_idx)` from `<Column ss:StyleID="..."/>` elements (`style_idx != 0`).
    pub col_styles: Vec<(u32, u32)>,
    pub cells: Vec<SparseCell>,
}

fn sorted_col_styles(map: std::collections::HashMap<u32, u32>) -> Vec<(u32, u32)> {
    if map.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<(u32, u32)> = map.into_iter().filter(|&(_, sid)| sid != 0).collect();
    out.sort_unstable_by_key(|&(col, _)| col);
    out
}

/// Bound allocations by the actual addressed rectangle. Rejecting an oversized
/// block must never change an ss:Index into a different address.
#[derive(Default)]
struct DenseExtent {
    rows: usize,
    cols: usize,
}

impl DenseExtent {
    fn include(&mut self, rows: usize, cols: usize) -> Option<()> {
        self.rows = self.rows.max(rows);
        self.cols = self.cols.max(cols);
        (self.rows <= 1_048_576 && self.cols <= 16_384
            && self.rows.max(1).checked_mul(self.cols.max(1))? <= crate::undo::MAX_DENSE_RECT_KEYS).then_some(())
    }
}

#[inline]
fn local_bytes(q: &[u8]) -> &[u8] {
    match q.iter().rposition(|&b| b == b':') {
        Some(pos) => &q[pos + 1..],
        None => q,
    }
}

#[inline]
fn unescape_cow<'a>(raw: std::borrow::Cow<'a, str>) -> std::borrow::Cow<'a, str> {
    match raw {
        std::borrow::Cow::Borrowed(s) => {
            if s.as_bytes().contains(&b'&') {
                match quick_xml::escape::unescape(s) {
                    Ok(c) => std::borrow::Cow::Owned(c.into_owned()),
                    Err(_) => std::borrow::Cow::Borrowed(s),
                }
            } else {
                std::borrow::Cow::Borrowed(s)
            }
        }
        std::borrow::Cow::Owned(s) => {
            if s.as_bytes().contains(&b'&') {
                match quick_xml::escape::unescape(&s) {
                    Ok(c) => std::borrow::Cow::Owned(c.into_owned()),
                    Err(_) => std::borrow::Cow::Owned(s),
                }
            } else {
                std::borrow::Cow::Owned(s)
            }
        }
    }
}

#[inline]
fn parse_ascii_usize(s: &[u8]) -> Option<usize> {
    if s.is_empty() {
        return None;
    }
    let mut acc = 0usize;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add((b - b'0') as usize)?;
    }
    Some(acc)
}

#[inline]
fn decode_kind_bytes(v: &[u8]) -> Kind {
    match v {
        b"String" => Kind::Text,
        b"Boolean" => Kind::Bool,
        b"DateTime" => Kind::DateTime,
        b"Error" => Kind::Error,
        _ => Kind::Number,
    }
}

enum FastTableErr {
    Reject,
    Fallback,
}

#[inline]
fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

#[inline]
fn is_name_end(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>' | b'=')
}

/// 扫描 `<Tag ...>` 的单个属性 `(local_key, raw_value_slice)`，返回下一起始偏移或遇到 `>`/`/>`。
/// 遇到语法异常返回 `Err(FastTableErr::Fallback)` 交由通用 quick-xml 处理。
#[inline]
fn next_attr<'a>(b: &'a [u8], pos: &mut usize) -> Result<Option<(&'a [u8], &'a [u8])>, FastTableErr> {
    let mut i = skip_ws(b, *pos);
    if i >= b.len() {
        return Err(FastTableErr::Fallback);
    }
    if b[i] == b'>' || b[i] == b'/' {
        *pos = i;
        return Ok(None);
    }
    let kstart = i;
    while i < b.len() && !is_name_end(b[i]) {
        i += 1;
    }
    if i == kstart {
        return Err(FastTableErr::Fallback);
    }
    let key = local_bytes(&b[kstart..i]);
    i = skip_ws(b, i);
    if i >= b.len() || b[i] != b'=' {
        return Err(FastTableErr::Fallback);
    }
    i = skip_ws(b, i + 1);
    if i >= b.len() || (b[i] != b'"' && b[i] != b'\'') {
        return Err(FastTableErr::Fallback);
    }
    let quote = b[i];
    i += 1;
    let vstart = i;
    let Some(rel) = crate::xlsx::sheets::stream::simd_memchr(quote, &b[vstart..]) else {
        return Err(FastTableErr::Fallback);
    };
    i = vstart + rel;
    let val = &b[vstart..i];
    *pos = i + 1;
    Ok(Some((key, val)))
}

#[inline]
fn finish_tag_head(b: &[u8], pos: &mut usize) -> Result<bool, FastTableErr> {
    let i = skip_ws(b, *pos);
    if i >= b.len() {
        return Err(FastTableErr::Fallback);
    }
    if b[i] == b'>' {
        *pos = i + 1;
        Ok(false)
    } else if b[i] == b'/' && b.get(i + 1) == Some(&b'>') {
        *pos = i + 2;
        Ok(true)
    } else {
        Err(FastTableErr::Fallback)
    }
}

/// Skip the body of a non-value child element (`<Comment>`, `<PhoneticText>`, `<NamedCell>`)
/// after its non-self-closing opening tag `>` has been consumed. Respects quoted attribute values
/// (so `>` inside quotes cannot desync depth) and falls back to `quick-xml` on `<!` / `<?`
/// (comments, CDATA, PIs) or malformed syntax.
fn skip_fast_subtree(b: &[u8], pos: &mut usize) -> Result<(), FastTableErr> {
    let len = b.len();
    let mut i = *pos;
    let mut depth = 1usize;
    while depth > 0 {
        let Some(rel) = crate::xlsx::sheets::stream::simd_memchr(b'<', &b[i..]) else {
            return Err(FastTableErr::Fallback);
        };
        i += rel + 1;
        if i >= len {
            return Err(FastTableErr::Fallback);
        }
        if b[i] == b'!' || b[i] == b'?' {
            return Err(FastTableErr::Fallback);
        }
        if b[i] == b'/' {
            i += 1;
            let nstart = i;
            while i < len && !is_name_end(b[i]) {
                i += 1;
            }
            if i == nstart {
                return Err(FastTableErr::Fallback);
            }
            i = skip_ws(b, i);
            if i >= len || b[i] != b'>' {
                return Err(FastTableErr::Fallback);
            }
            i += 1;
            depth -= 1;
        } else {
            let nstart = i;
            while i < len && !is_name_end(b[i]) {
                i += 1;
            }
            if i == nstart {
                return Err(FastTableErr::Fallback);
            }
            while next_attr(b, &mut i)?.is_some() {}
            let sc = finish_tag_head(b, &mut i)?;
            if !sc {
                depth += 1;
            }
        }
    }
    *pos = i;
    Ok(())
}

/// 在 `<Table ...>` 与 `</Table>` 之间走单遍零拷贝字节快速路径，
/// 避免 100k 行 / 200k 格场景下 quick-xml 的百万次事件与重复属性扫描开销。
#[allow(clippy::too_many_arguments)]
fn parse_sparse_table_fast(
    xml: &str,
    start_pos: usize,
    style_lookup: &std::collections::HashMap<String, u32>,
    col_styles: &mut std::collections::HashMap<u32, u32>,
    cells: &mut Vec<SparseCell>,
    max_rows: &mut usize,
    max_cols: &mut usize,
) -> Result<usize, FastTableErr> {
    const MAX_R: usize = 1_048_576;
    const MAX_C: usize = 16_384;

    let b = xml.as_bytes();
    let len = b.len();
    let mut i = start_pos;
    let mut col_cursor = 0usize;
    let mut row_cursor = 0usize;
    let mut in_row = false;
    let mut row_index = 0usize;
    let mut row_span = 1usize;
    let mut row_style_idx: Option<u32> = None;
    let mut next_col = 0usize;

    // 按 XML 字节长度预估容量，避免大选区 20 次 Vec 扩容搬移
    let est = ((len.saturating_sub(start_pos)) / 48).min(crate::undo::MAX_DENSE_RECT_KEYS);
    if est > cells.capacity() {
        cells.reserve(est - cells.len());
    }

    let include_bounds = |rows: usize, cols: usize, mr: &mut usize, mc: &mut usize| -> Result<(), FastTableErr> {
        *mr = (*mr).max(rows);
        *mc = (*mc).max(cols);
        if *mr <= MAX_R && *mc <= MAX_C {
            Ok(())
        } else {
            Err(FastTableErr::Reject)
        }
    };

    while i < len {
        // 跳到下一个 `<`
        let Some(lt_rel) = crate::xlsx::sheets::stream::simd_memchr(b'<', &b[i..]) else {
            return Err(FastTableErr::Fallback);
        };
        i += lt_rel + 1; // 跳过 `<`
        if i >= len {
            return Err(FastTableErr::Fallback);
        }
        let first = b[i];
        if first == b'!' || first == b'?' {
            // 注释 / CDATA / PI：回退给 quick-xml 完整处理
            return Err(FastTableErr::Fallback);
        }
        if first == b'/' {
            // 闭合标签
            i += 1;
            let nstart = i;
            while i < len && !matches!(b[i], b'>' | b' ' | b'\t' | b'\r' | b'\n') {
                i += 1;
            }
            let close_local = local_bytes(&b[nstart..i]);
            i = skip_ws(b, i);
            if i >= len || b[i] != b'>' {
                return Err(FastTableErr::Fallback);
            }
            i += 1;
            match close_local {
                b"Row" => {
                    if !in_row {
                        return Err(FastTableErr::Fallback);
                    }
                    in_row = false;
                    row_cursor = row_index + row_span;
                    row_style_idx = None;
                }
                b"Table" => {
                    if in_row {
                        return Err(FastTableErr::Fallback);
                    }
                    return Ok(i);
                }
                _ => return Err(FastTableErr::Fallback),
            }
            continue;
        }

        // 开始标签名
        let nstart = i;
        while i < len && !is_name_end(b[i]) {
            i += 1;
        }
        let tag_local = local_bytes(&b[nstart..i]);

        match tag_local {
            b"Row" => {
                if in_row {
                    return Err(FastTableErr::Fallback);
                }
                let mut idx_attr: Option<usize> = None;
                let mut span_attr: usize = 0;
                let mut sty_attr: Option<u32> = None;
                if i < len && b[i] == b'>' {
                    i += 1;
                    // 最热路径：无属性 `<Row>`
                    let ri = row_cursor;
                    include_bounds(ri.checked_add(1).ok_or(FastTableErr::Reject)?, 1, max_rows, max_cols)?;
                    in_row = true;
                    row_index = ri;
                    row_span = 1;
                    row_style_idx = None;
                    next_col = 0;
                    continue;
                }
                while let Some((k, v)) = next_attr(b, &mut i)? {
                    match k {
                        b"Index" => idx_attr = Some(parse_ascii_usize(v).ok_or(FastTableErr::Reject)?),
                        b"Span" => span_attr = parse_ascii_usize(v).ok_or(FastTableErr::Reject)?,
                        b"StyleID" => {
                            if let Ok(s) = std::str::from_utf8(v) {
                                let cow = unescape_cow(std::borrow::Cow::Borrowed(s));
                                sty_attr = style_lookup.get(cow.as_ref()).copied().filter(|&id| id != 0);
                            }
                        }
                        _ => {}
                    }
                }
                let self_closing = finish_tag_head(b, &mut i)?;
                let ri = idx_attr.unwrap_or(row_cursor + 1).checked_sub(1).ok_or(FastTableErr::Reject)?;
                let span = span_attr.checked_add(1).ok_or(FastTableErr::Reject)?;
                if ri < row_cursor {
                    return Err(FastTableErr::Reject);
                }
                if sty_attr.is_some() {return Err(FastTableErr::Fallback);}
                include_bounds(ri.checked_add(span).ok_or(FastTableErr::Reject)?, 1, max_rows, max_cols)?;
                if self_closing {
                    row_cursor = ri + span;
                } else {
                    in_row = true;
                    row_index = ri;
                    row_span = span;
                    row_style_idx = sty_attr;
                    next_col = 0;
                }
            }
            b"Cell" => {
                if !in_row {
                    return Err(FastTableErr::Fallback);
                }
                let (col, across, down, style_idx, has_explicit_style, r1c1_formula, self_closing) =
                    if i < len && b[i] == b'>' {
                        // 最热路径：无属性 `<Cell>`
                        i += 1;
                        let col = next_col;
                        include_bounds(
                            row_index.checked_add(1).ok_or(FastTableErr::Reject)?,
                            col.checked_add(1).ok_or(FastTableErr::Reject)?,
                            max_rows,
                            max_cols,
                        )?;
                        next_col = col + 1;
                        let style_idx = row_style_idx
                            .or_else(|| {
                                if col_styles.is_empty() {
                                    None
                                } else {
                                    col_styles.get(&(col as u32)).copied()
                                }
                            })
                            .unwrap_or(0);
                        (col, 1usize, 1usize, style_idx, style_idx != 0, None, false)
                    } else {
                        let mut idx_attr: Option<usize> = None;
                        let mut across_attr = 0usize;
                        let mut down_attr = 0usize;
                        let mut raw_style: Option<&[u8]> = None;
                        let mut raw_formula: Option<&[u8]> = None;
                        while let Some((k, v)) = next_attr(b, &mut i)? {
                            match k {
                                b"Index" => {
                                    idx_attr = Some(parse_ascii_usize(v).ok_or(FastTableErr::Reject)?);
                                }
                                b"MergeAcross" => {
                                    across_attr = parse_ascii_usize(v).ok_or(FastTableErr::Reject)?;
                                }
                                b"MergeDown" => {
                                    down_attr = parse_ascii_usize(v).ok_or(FastTableErr::Reject)?;
                                }
                                b"StyleID" => raw_style = Some(v),
                                b"Formula" => raw_formula = Some(v),
                                _ => {}
                            }
                        }
                        let self_closing = finish_tag_head(b, &mut i)?;
                        let col = idx_attr.unwrap_or(next_col + 1).checked_sub(1).ok_or(FastTableErr::Reject)?;
                        let across = across_attr.checked_add(1).ok_or(FastTableErr::Reject)?;
                        let down = down_attr.checked_add(1).ok_or(FastTableErr::Reject)?;
                        if col < next_col {
                            return Err(FastTableErr::Reject);
                        }
                        include_bounds(
                            row_index.checked_add(down).ok_or(FastTableErr::Reject)?,
                            col.checked_add(across).ok_or(FastTableErr::Reject)?,
                            max_rows,
                            max_cols,
                        )?;
                        next_col = col + across;
                        let has_raw_style = raw_style.is_some();
                        let style_idx = match raw_style {
                            Some(v) => std::str::from_utf8(v)
                                .ok()
                                .and_then(|s| {
                                    let cow = unescape_cow(std::borrow::Cow::Borrowed(s));
                                    style_lookup.get(cow.as_ref()).copied()
                                })
                                .unwrap_or(0),
                            None => row_style_idx
                                .or_else(|| {
                                    if col_styles.is_empty() {
                                        None
                                    } else {
                                        col_styles.get(&(col as u32)).copied()
                                    }
                                })
                                .unwrap_or(0),
                        };
                        let r1c1_formula = raw_formula
                            .and_then(|v| std::str::from_utf8(v).ok())
                            .map(|s| unescape_cow(std::borrow::Cow::Borrowed(s)).into_owned());
                        (
                            col,
                            across,
                            down,
                            style_idx,
                            has_raw_style || style_idx != 0,
                            r1c1_formula,
                            self_closing,
                        )
                    };

                let mut text = String::new();
                let mut kind = Kind::Number;
                let mut had_data = false;

                if !self_closing {
                    // 超热快路径：直接匹配标准单子元素 `<Data ss:Type="...">...</Data></Cell>`
                    let d_pos = skip_ws(b, i);
                    let fast_matched = if b[d_pos..].starts_with(b"<Data ss:Type=\"") {
                        let type_start = d_pos + 15;
                        let fast_type = if b[type_start..].starts_with(b"Number\">") {
                            Some((Kind::Number, type_start + 8))
                        } else if b[type_start..].starts_with(b"String\">") {
                            Some((Kind::Text, type_start + 8))
                        } else if b[type_start..].starts_with(b"Boolean\">") {
                            Some((Kind::Bool, type_start + 9))
                        } else if b[type_start..].starts_with(b"DateTime\">") {
                            Some((Kind::DateTime, type_start + 10))
                        } else if b[type_start..].starts_with(b"Error\">") {
                            Some((Kind::Error, type_start + 7))
                        } else {
                            None
                        };
                        if let Some((dtype, tstart)) = fast_type {
                            let mut scan = tstart;
                            let mut has_amp = false;
                            let val_end = loop {
                                match crate::xlsx::sheets::stream::simd_memchr2(
                                    b'<',
                                    b'&',
                                    &b[scan..],
                                ) {
                                    Some(rel) => {
                                        let hit = scan + rel;
                                        if b[hit] == b'<' {
                                            break Some(hit);
                                        }
                                        has_amp = true;
                                        scan = hit + 1;
                                    }
                                    None => break None,
                                }
                            };
                            if let Some(vend) = val_end
                                && b[vend..].starts_with(b"</Data></Cell>")
                            {
                                let raw_str = &xml[tstart..vend];
                                text = if has_amp {
                                    match quick_xml::escape::unescape(raw_str) {
                                        Ok(c) => c.into_owned(),
                                        Err(_) => return Err(FastTableErr::Fallback),
                                    }
                                } else {
                                    raw_str.to_owned()
                                };
                                kind = dtype;
                                had_data = true;
                                i = vend + 14;
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };

                    if !fast_matched {
                        // 读取 `<Cell>` 内部直至 `</Cell>`
                        loop {
                            let Some(lt_rel) =
                                crate::xlsx::sheets::stream::simd_memchr(b'<', &b[i..])
                            else {
                                return Err(FastTableErr::Fallback);
                            };
                            i += lt_rel;
                            if i + 1 >= len {
                                return Err(FastTableErr::Fallback);
                            }
                            i += 1;
                            if b[i] == b'!' || b[i] == b'?' {
                                return Err(FastTableErr::Fallback);
                            }
                            if b[i] == b'/' {
                                i += 1;
                                let cs = i;
                                while i < len && !matches!(b[i], b'>' | b' ' | b'\t' | b'\r' | b'\n') {
                                    i += 1;
                                }
                                let cl = local_bytes(&b[cs..i]);
                                i = skip_ws(b, i);
                                if i >= len || b[i] != b'>' || cl != b"Cell" {
                                    return Err(FastTableErr::Fallback);
                                }
                                i += 1;
                                break;
                            }
                            let cs = i;
                            while i < len && !is_name_end(b[i]) {
                                i += 1;
                            }
                            let child = local_bytes(&b[cs..i]);
                            if child == b"Data" {
                                let mut dtype = Kind::Number;
                                while let Some((k, v)) = next_attr(b, &mut i)? {
                                    if k == b"Type" {
                                        dtype = decode_kind_bytes(v);
                                    }
                                }
                                let data_empty = finish_tag_head(b, &mut i)?;
                                if !data_empty {
                                    // 直接扫描到 `</Data>`；若含子标签或 CDATA/注释则回退 quick-xml
                                    let tstart = i;
                                    let mut has_amp = false;
                                    let vend = loop {
                                        match crate::xlsx::sheets::stream::simd_memchr2(
                                            b'<',
                                            b'&',
                                            &b[i..],
                                        ) {
                                            Some(rel) => {
                                                let hit = i + rel;
                                                if b[hit] == b'<' {
                                                    break hit;
                                                }
                                                has_amp = true;
                                                i = hit + 1;
                                            }
                                            None => return Err(FastTableErr::Fallback),
                                        }
                                    };
                                    i = vend;
                                    if i + 2 >= len || b[i + 1] != b'/' {
                                        return Err(FastTableErr::Fallback);
                                    }
                                    let raw_str = &xml[tstart..i];
                                    i += 2; // 跳过 `</`
                                    let es = i;
                                    while i < len && !matches!(b[i], b'>' | b' ' | b'\t' | b'\r' | b'\n') {
                                        i += 1;
                                    }
                                    if local_bytes(&b[es..i]) != b"Data" {
                                        return Err(FastTableErr::Fallback);
                                    }
                                    i = skip_ws(b, i);
                                    if i >= len || b[i] != b'>' {
                                        return Err(FastTableErr::Fallback);
                                    }
                                    i += 1;
                                    text = if has_amp {
                                        match quick_xml::escape::unescape(raw_str) {
                                            Ok(c) => c.into_owned(),
                                            Err(_) => return Err(FastTableErr::Fallback),
                                        }
                                    } else {
                                        raw_str.to_owned()
                                    };
                                    kind = dtype;
                                    had_data = true;
                                }
                            } else if child == b"NamedCell" || child == b"Comment" || child == b"PhoneticText" {
                                // Skip non-value child elements (`<NamedCell ss:Name="_FilterDatabase"/>`, `<Comment>`)
                                // without aborting the fast parser into quick-xml!
                                while next_attr(b, &mut i)?.is_some() {}
                                let child_sc = finish_tag_head(b, &mut i)?;
                                if !child_sc {
                                    skip_fast_subtree(b, &mut i)?;
                                }
                            } else {
                                return Err(FastTableErr::Fallback);
                            }
                        }
                    }
                }

                let meaningful = had_data
                    || !text.is_empty()
                    || r1c1_formula.is_some()
                    || has_explicit_style
                    || across > 1
                    || down > 1;
                if meaningful {
                    if cells.len() >= crate::undo::MAX_DENSE_RECT_KEYS {
                        return Err(FastTableErr::Reject);
                    }
                    cells.push(SparseCell {
                        row: row_index as u32,
                        col: col as u32,
                        text,
                        kind,
                        r1c1_formula,
                        style_idx,
                        has_explicit_style,
                        calendar_number: false,
                        colspan: across as u32,
                        rowspan: down as u32,
                    });
                }
            }
            b"Column" => {
                if in_row {
                    return Err(FastTableErr::Fallback);
                }
                let mut idx_attr: Option<usize> = None;
                let mut span_attr = 0usize;
                let mut raw_style: Option<&[u8]> = None;
                while let Some((k, v)) = next_attr(b, &mut i)? {
                    match k {
                        b"Index" => idx_attr = Some(parse_ascii_usize(v).ok_or(FastTableErr::Reject)?),
                        b"Span" => span_attr = parse_ascii_usize(v).ok_or(FastTableErr::Reject)?,
                        b"StyleID" => raw_style = Some(v),
                        _ => {}
                    }
                }
                let self_closing = finish_tag_head(b, &mut i)?;
                if !self_closing {
                    // 消费 `</Column>`
                    while i < len && b[i] != b'<' {
                        i += 1;
                    }
                    if i + 2 >= len || b[i + 1] != b'/' {
                        return Err(FastTableErr::Fallback);
                    }
                    i += 2;
                    let cs = i;
                    while i < len && !matches!(b[i], b'>' | b' ' | b'\t' | b'\r' | b'\n') {
                        i += 1;
                    }
                    if local_bytes(&b[cs..i]) != b"Column" {
                        return Err(FastTableErr::Fallback);
                    }
                    i = skip_ws(b, i);
                    if i >= len || b[i] != b'>' {
                        return Err(FastTableErr::Fallback);
                    }
                    i += 1;
                }
                let c_idx = idx_attr.unwrap_or(col_cursor + 1).checked_sub(1).ok_or(FastTableErr::Reject)?;
                let c_span = span_attr.checked_add(1).ok_or(FastTableErr::Reject)?;
                if c_idx < col_cursor {
                    return Err(FastTableErr::Reject);
                }
                include_bounds(0, c_idx.checked_add(c_span).ok_or(FastTableErr::Reject)?, max_rows, max_cols)?;
                if let Some(sid) = raw_style
                    .and_then(|v| std::str::from_utf8(v).ok())
                    .and_then(|s| {
                        let cow = unescape_cow(std::borrow::Cow::Borrowed(s));
                        style_lookup.get(cow.as_ref()).copied()
                    })
                {
                    if sid != 0 {
                        for cc in c_idx..(c_idx + c_span) {
                            col_styles.insert(cc as u32, sid);
                        }
                    }
                }
                col_cursor = c_idx + c_span;
            }
            _ => return Err(FastTableErr::Fallback),
        }
    }
    Err(FastTableErr::Fallback)
}

#[inline]
fn attr_cow<'a>(
    e: &'a quick_xml::events::BytesStart<'a>,
    key: &[u8],
) -> Option<std::borrow::Cow<'a, str>> {
    for a in e.attributes().flatten() {
        if local_bytes(a.key.as_ref().as_bytes()) == key {
            return Some(unescape_cow(a.value));
        }
    }
    None
}

#[inline]
fn index_attr(e: &quick_xml::events::BytesStart<'_>, key: &[u8], default: usize) -> Option<usize> {
    match attr_cow(e, key) {
        Some(s) => s.parse().ok(),
        None => Some(default),
    }
}

fn prepare_row(
    e: &quick_xml::events::BytesStart<'_>,
    rows_len: usize,
    extent: &mut DenseExtent,
) -> Option<(usize, usize)> {
    let row = index_attr(e, b"Index", rows_len + 1)?.checked_sub(1)?;
    let span = index_attr(e, b"Span", 0)?.checked_add(1)?;
    if row < rows_len {
        return None;
    }
    extent.include(row.checked_add(span)?, 1)?;
    Some((row, span))
}

#[derive(Default)]
struct RawCell {
    text: String,
    kind: Kind,
    formula: Option<String>,
    style_idx: u32,
    colspan: u32,
    rowspan: u32,
}

#[allow(clippy::too_many_arguments)]
fn prepare_cell(
    e: &quick_xml::events::BytesStart<'_>,
    row: &mut Vec<RawCell>,
    r: usize,
    next_col: &mut usize,
    extent: &mut DenseExtent,
    row_style: Option<u32>,
    col_styles: &std::collections::HashMap<u32, u32>,
    style_lookup: &std::collections::HashMap<String, u32>,
    occupied: &mut std::collections::HashSet<(usize, usize)>,
) -> Option<RawCell> {
    let col = index_attr(e, b"Index", *next_col + 1)?.checked_sub(1)?;
    let across = index_attr(e, b"MergeAcross", 0)?.checked_add(1)?;
    let down = index_attr(e, b"MergeDown", 0)?.checked_add(1)?;
    if col < *next_col {
        return None;
    }
    extent.include(r.checked_add(down)?, col.checked_add(across)?)?;
    for c in *next_col..col {
        if !occupied.contains(&(r, c)) {
            let filler_style = row_style
                .or_else(|| col_styles.get(&(c as u32)).copied())
                .unwrap_or(0);
            row.push(RawCell {
                style_idx: filler_style,
                ..Default::default()
            });
        }
    }
    if down > 1 {
        for dr in 1..down {
            for dc in 0..across {
                occupied.insert((r + dr, col + dc));
            }
        }
    }
    *next_col = col + across;
    let style_idx = match attr_cow(e, b"StyleID") {
        Some(id) => style_lookup.get(id.as_ref()).copied().unwrap_or(0),
        None => row_style
            .or_else(|| col_styles.get(&(col as u32)).copied())
            .unwrap_or(0),
    };
    Some(RawCell {
        style_idx,
        formula: attr_cow(e, b"Formula").map(|f| r1c1_to_a1(&f, r as u32, col as u32)),
        colspan: across as u32,
        rowspan: down as u32,
        ..Default::default()
    })
}

#[derive(Clone, Default)]
struct StylePatch {
    parent: Option<String>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    double_underline: Option<bool>,
    accounting_underline: Option<bool>,
    strike: Option<bool>,
    font: Option<String>,
    size: Option<f32>,
    color: Option<Option<[u8; 3]>>,
    fill: Option<Option<[u8; 3]>>,
    border_fallback: Option<Option<[u8; 3]>>,
    borders: [Option<Option<[u8; 3]>>; 4],
    border_styles: [u8; 4],
    num_format: Option<String>,
    halign: Option<u8>,
    valign: Option<u8>,
    wrap: Option<bool>,
}

impl StylePatch {
    fn apply_to(&self, st: &mut Style) {
        if let Some(v) = self.bold {
            st.bold = v;
        }
        if let Some(v) = self.italic {
            st.italic = v;
        }
        if let Some(v) = self.underline {
            st.underline = v;
        }
        if let Some(v) = self.double_underline {
            st.double_underline = v;
        }
        if let Some(v) = self.accounting_underline {
            st.accounting_underline = v;
        }
        if let Some(v) = self.strike {
            st.strike = v;
        }
        if let Some(ref f) = self.font {
            st.font = f.clone();
        }
        if let Some(sz) = self.size {
            st.size = sz;
        }
        if let Some(c) = self.color {
            st.color = c;
        }
        if let Some(f) = self.fill {
            st.fill = f;
        }
        for i in 0..4 {
            if let Some(side) = self.borders[i] {
                st.borders[i] = side;
                st.border_styles[i] = if side.is_some() { self.border_styles[i] } else { 0 };
            }
        }
        if let Some(fb) = self.border_fallback {
            st.border = fb;
        }
        if let Some(first_side) = st.borders.iter().copied().flatten().next() {
            if st.border.is_none() || self.borders.iter().any(|b| b.is_some()) {
                st.border = Some(first_side);
            }
        } else if self.borders.iter().any(|b| matches!(b, Some(None)))
            && self.border_fallback.is_none()
        {
            st.border = None;
        }
        if let Some(ref fmt) = self.num_format {
            st.num_format = fmt.clone();
        }
        if let Some(h) = self.halign {
            st.halign = h;
        }
        if let Some(v) = self.valign {
            st.valign = v;
        }
        if let Some(w) = self.wrap {
            st.wrap = w;
        }
    }
}

#[derive(Default)]
struct StyleCollector {
    order: Vec<String>,
    patches: std::collections::HashMap<String, StylePatch>,
    finalized: bool,
}

impl StyleCollector {
    fn insert(&mut self, id: String, patch: StylePatch) {
        if !self.patches.contains_key(&id) {
            self.order.push(id.clone());
        }
        self.patches.insert(id, patch);
    }

    fn finalize(
        &mut self,
        style_table: &mut Vec<Style>,
        style_lookup: &mut std::collections::HashMap<String, u32>,
    ) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        let mut cache: std::collections::HashMap<String, Style> =
            std::collections::HashMap::with_capacity(self.order.len());
        let mut visiting: Vec<&str> = Vec::new();
        for id in &self.order {
            let Some((key, _)) = self.patches.get_key_value(id) else {
                continue;
            };
            let st = resolve_style_patch(key.as_str(), &self.patches, &mut cache, &mut visiting);
            if st == Style::default() {
                style_lookup.insert(id.clone(), 0);
            } else {
                let idx = style_table.len() as u32;
                style_table.push(st);
                style_lookup.insert(id.clone(), idx);
            }
        }
    }
}

fn resolve_style_patch<'a>(
    id: &'a str,
    patches: &'a std::collections::HashMap<String, StylePatch>,
    cache: &mut std::collections::HashMap<String, Style>,
    visiting: &mut Vec<&'a str>,
) -> Style {
    if let Some(found) = cache.get(id) {
        return found.clone();
    }
    if visiting.len() >= 16 || visiting.contains(&id) {
        return Style::default();
    }
    let Some(patch) = patches.get(id) else {
        return Style::default();
    };
    visiting.push(id);
    let mut st = match patch.parent.as_deref() {
        Some(parent_id) if !parent_id.is_empty() && parent_id != id => {
            resolve_style_patch(parent_id, patches, cache, visiting)
        }
        _ => Style::default(),
    };
    visiting.pop();
    patch.apply_to(&mut st);
    cache.insert(id.to_string(), st.clone());
    st
}

fn apply_style_patch_tag(
    tag_local: &[u8],
    e: &quick_xml::events::BytesStart<'_>,
    patch: &mut StylePatch,
) {
    match tag_local {
        b"Font" => {
            if let Some(v) = attr_cow(e, b"Bold") {
                patch.bold = Some(matches!(v.as_ref(), "1" | "true"));
            }
            if let Some(v) = attr_cow(e, b"Italic") {
                patch.italic = Some(matches!(v.as_ref(), "1" | "true"));
            }
            if let Some(v) = attr_cow(e, b"Underline") {
                let kind = v.as_ref();
                let u = !kind.is_empty()
                    && !kind.eq_ignore_ascii_case("None")
                    && kind != "0"
                    && !kind.eq_ignore_ascii_case("false");
                patch.underline = Some(u);
                patch.double_underline = Some(
                    kind.eq_ignore_ascii_case("Double")
                        || kind.eq_ignore_ascii_case("DoubleAccounting"),
                );
                patch.accounting_underline = Some(
                    kind.eq_ignore_ascii_case("SingleAccounting")
                        || kind.eq_ignore_ascii_case("DoubleAccounting"),
                );
            }
            if let Some(v) = attr_cow(e, b"StrikeThrough") {
                patch.strike = Some(matches!(v.as_ref(), "1" | "true"));
            }
            if let Some(v) = attr_cow(e, b"FontName") {
                patch.font = Some(v.into_owned());
            }
            if let Some(sz) = attr_cow(e, b"Size").and_then(|s| s.parse::<f32>().ok()) {
                if sz.is_finite() && sz > 0.0 && sz <= 409.0 {
                    patch.size = Some(sz);
                }
            }
            if let Some(rgb) = attr_cow(e, b"Color").and_then(|c| hex_rgb(&c)) {
                patch.color = Some(Some(rgb));
            }
        }
        b"Interior" => {
            if let Some(pattern) = attr_cow(e, b"Pattern") {
                if pattern.is_empty() || pattern.eq_ignore_ascii_case("None") {
                    patch.fill = Some(None);
                } else if let Some(rgb) = attr_cow(e, b"Color").and_then(|c| hex_rgb(&c)) {
                    patch.fill = Some(Some(rgb));
                }
            } else if attr_cow(e, b"Color").is_none() {
                // A bare `<Interior/>` resets the fill of the parent style.
                patch.fill = Some(None);
            }
        }
        // Callers pass this tag only when it is empty: `<Borders/>` removes the parent's borders.
        b"Borders" => {
            patch.borders = [Some(None); 4];
            patch.border_fallback = Some(None);
        }
        b"Border" => {
            let line_style = attr_cow(e, b"LineStyle");
            let explicit_none = line_style
                .as_deref()
                .is_some_and(|ls| ls.eq_ignore_ascii_case("None"));
            let pos = attr_cow(e, b"Position");
            if explicit_none {
                match pos.as_deref() {
                    Some("Top") => patch.borders[0] = Some(None),
                    Some("Bottom") => patch.borders[1] = Some(None),
                    Some("Left") => patch.borders[2] = Some(None),
                    Some("Right") => patch.borders[3] = Some(None),
                    None => patch.border_fallback = Some(None),
                    Some(_) => {}
                }
                return;
            }
            let color = attr_cow(e, b"Color").and_then(|c| hex_rgb(&c));
            let has_line = line_style.as_deref().is_some_and(|ls| !ls.is_empty())
                || attr_cow(e, b"Weight").is_some();
            if let Some(rgb) = color.or_else(|| has_line.then_some([0, 0, 0])) {
                let weight = attr_cow(e, b"Weight").and_then(|w| w.trim().parse::<u8>().ok());
                let code = xmlss_border_code(line_style.as_deref(), weight);
                match pos.as_deref() {
                    Some(name) => {
                        if let Some(i) = ["Top", "Bottom", "Left", "Right"].iter().position(|p| *p == name) {
                            patch.borders[i] = Some(Some(rgb));
                            patch.border_styles[i] = code;
                        }
                    }
                    None => patch.border_fallback = Some(Some(rgb)),
                }
            }
        }
        b"NumberFormat" => {
            // A bare `<NumberFormat/>` means General, also when the parent style has a format.
            patch.num_format = Some(
                attr_cow(e, b"Format").map_or_else(String::new, |f| normalize_num_format(&f)),
            );
        }
        b"Alignment" => {
            if let Some(h) = attr_cow(e, b"Horizontal") {
                patch.halign = Some(match h.as_ref() {
                    "Left" => 1,
                    "Center" => 2,
                    "Right" => 3,
                    _ => 0,
                });
            }
            if let Some(v) = attr_cow(e, b"Vertical") {
                patch.valign = Some(match v.as_ref() {
                    "Top" => 2,
                    "Center" => 1,
                    _ => 0,
                });
            }
            if let Some(w) = attr_cow(e, b"WrapText") {
                patch.wrap = Some(matches!(w.as_ref(), "1" | "true"));
            }
        }
        _ => {}
    }
}

/// 解析整份 XML Spreadsheet；不是这个格式（没有 Workbook/Worksheet）或截断就返回空
pub fn parse(xml: &str) -> Block {
    let mut style_table: Vec<Style> = vec![Style::default()];
    let mut style_lookup: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut style_collector = StyleCollector::default();
    let mut col_styles: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
    let mut raw_rows: Vec<Vec<RawCell>> = Vec::new();
    let mut row_next_col: Vec<usize> = Vec::new();
    let mut row_styles_by_row: Vec<Option<u32>> = Vec::new();
    let mut has_any_row_style = false;
    let mut occupied: std::collections::HashSet<(usize, usize)> = std::collections::HashSet::new();
    let mut r = Reader::from_str(xml);
    r.config_mut().trim_text(false);

    let mut style_id = String::new();
    let mut cur_patch = StylePatch::default();
    let mut in_style = false;

    let mut saw_workbook = false;
    let mut saw_worksheet = false;
    let mut in_table = false;
    let mut saw_table_end = false;
    let mut in_row = false;
    let mut cur_row_style: Option<u32> = None;

    let mut row: Vec<RawCell> = Vec::new();
    let mut cur: Option<RawCell> = None;
    let mut comment_depth: usize = 0;
    let mut data_type = Kind::Number;
    let mut in_data = false;
    let mut text = String::new();
    let mut extent = DenseExtent::default();
    let (mut col_cursor, mut row_index, mut row_span, mut next_col) = (0usize, 0usize, 1usize, 0usize);

    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => {
                let qname = e.name();
                let n = local_bytes(qname.as_ref().as_bytes());
                match n {
                    b"Workbook" => saw_workbook = true,
                    b"Worksheet" => {
                        style_collector.finalize(&mut style_table, &mut style_lookup);
                        saw_worksheet = true;
                    }
                    b"Style" => {
                        in_style = true;
                        style_id = attr_cow(&e, b"ID").map(|c| c.into_owned()).unwrap_or_default();
                        cur_patch = StylePatch {
                            parent: attr_cow(&e, b"Parent").map(|c| c.into_owned()),
                            ..Default::default()
                        };
                    }
                    b"Font" | b"Interior" | b"Border" | b"NumberFormat" | b"Alignment" if in_style => {
                        apply_style_patch_tag(n, &e, &mut cur_patch);
                    }
                    b"Table" => {
                        style_collector.finalize(&mut style_table, &mut style_lookup);
                        let dims = index_attr(&e, b"ExpandedRowCount", 0)
                            .zip(index_attr(&e, b"ExpandedColumnCount", 0));
                        if dims.and_then(|(rows, cols)| extent.include(rows, cols)).is_none() {
                            return Block::default();
                        }
                        in_table = true;
                    }
                    b"Column" => {
                        if !in_table || in_row {
                            return Block::default();
                        }
                        let Some(c_idx) = index_attr(&e, b"Index", col_cursor + 1).and_then(|v| v.checked_sub(1)) else {
                            return Block::default();
                        };
                        let Some(c_span) = index_attr(&e, b"Span", 0).and_then(|v| v.checked_add(1)) else {
                            return Block::default();
                        };
                        if c_idx < col_cursor
                            || c_idx.checked_add(c_span).and_then(|cols| extent.include(0, cols)).is_none()
                        {
                            return Block::default();
                        }
                        if let Some(sid) = attr_cow(&e, b"StyleID").and_then(|id| style_lookup.get(id.as_ref()).copied())
                            && sid != 0
                        {
                            for cc in c_idx..(c_idx + c_span) {
                                col_styles.insert(cc as u32, sid);
                            }
                        }
                        col_cursor = c_idx + c_span;
                    }
                    b"Row" => {
                        if !in_table || in_row {
                            return Block::default();
                        }
                        let Some((ri, span)) = prepare_row(&e, raw_rows.len(), &mut extent) else {
                            return Block::default();
                        };
                        raw_rows.resize_with(ri, Vec::new);
                        row_next_col.resize(ri, 0);
                        row_styles_by_row.resize(ri, None);
                        cur_row_style = attr_cow(&e, b"StyleID")
                            .and_then(|id| style_lookup.get(id.as_ref()).copied())
                            .filter(|&id| id != 0);
                        if cur_row_style.is_some() {
                            has_any_row_style = true;
                        }
                        (row_index, row_span, next_col) = (ri, span, 0);
                        in_row = true;
                        row.clear();
                    }
                    b"Cell" => {
                        if !in_row || cur.is_some() {
                            return Block::default();
                        }
                        cur = prepare_cell(
                            &e,
                            &mut row,
                            row_index,
                            &mut next_col,
                            &mut extent,
                            cur_row_style,
                            &col_styles,
                            &style_lookup,
                            &mut occupied,
                        );
                        if cur.is_none() {
                            return Block::default();
                        }
                        comment_depth = 0;
                    }
                    b"Comment" => {
                        comment_depth += 1;
                    }
                    b"Data" if comment_depth == 0 => {
                        data_type = match attr_cow(&e, b"Type").as_deref() {
                            Some("String") => Kind::Text,
                            Some("Boolean") => Kind::Bool,
                            Some("DateTime") => Kind::DateTime,
                            Some("Error") => Kind::Error,
                            _ => Kind::Number,
                        };
                        in_data = true;
                        text.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let qname = e.name();
                let n = local_bytes(qname.as_ref().as_bytes());
                if in_style {
                    apply_style_patch_tag(n, &e, &mut cur_patch);
                } else if n == b"Style" {
                    let sid = attr_cow(&e, b"ID").map(|c| c.into_owned()).unwrap_or_default();
                    let patch = StylePatch {
                        parent: attr_cow(&e, b"Parent").map(|c| c.into_owned()),
                        ..Default::default()
                    };
                    style_collector.insert(sid, patch);
                } else if n == b"Worksheet" {
                    style_collector.finalize(&mut style_table, &mut style_lookup);
                    saw_worksheet = true;
                } else if n == b"Table" {
                    style_collector.finalize(&mut style_table, &mut style_lookup);
                    let dims = index_attr(&e, b"ExpandedRowCount", 0)
                        .zip(index_attr(&e, b"ExpandedColumnCount", 0));
                    if dims.and_then(|(rows, cols)| extent.include(rows, cols)).is_none() {
                        return Block::default();
                    }
                    saw_table_end = true;
                } else if n == b"Cell" {
                    if !in_row || cur.is_some() {
                        return Block::default();
                    }
                    let Some(cell) = prepare_cell(
                        &e,
                        &mut row,
                        row_index,
                        &mut next_col,
                        &mut extent,
                        cur_row_style,
                        &col_styles,
                        &style_lookup,
                        &mut occupied,
                    ) else {
                        return Block::default();
                    };
                    row.push(cell);
                } else if n == b"Column" {
                    if !in_table || in_row {
                        return Block::default();
                    }
                    let Some(c_idx) = index_attr(&e, b"Index", col_cursor + 1).and_then(|v| v.checked_sub(1)) else {
                        return Block::default();
                    };
                    let Some(c_span) = index_attr(&e, b"Span", 0).and_then(|v| v.checked_add(1)) else {
                        return Block::default();
                    };
                    if c_idx < col_cursor
                        || c_idx.checked_add(c_span).and_then(|cols| extent.include(0, cols)).is_none()
                    {
                        return Block::default();
                    }
                    if let Some(sid) = attr_cow(&e, b"StyleID").and_then(|id| style_lookup.get(id.as_ref()).copied())
                        && sid != 0
                    {
                        for cc in c_idx..(c_idx + c_span) {
                            col_styles.insert(cc as u32, sid);
                        }
                    }
                    col_cursor = c_idx + c_span;
                } else if n == b"Row" {
                    if !in_table || in_row {
                        return Block::default();
                    }
                    let Some((ri, span)) = prepare_row(&e, raw_rows.len(), &mut extent) else {
                        return Block::default();
                    };
                    raw_rows.resize_with(ri, Vec::new);
                    row_next_col.resize(ri, 0);
                    row_styles_by_row.resize(ri, None);
                    let rsty = attr_cow(&e, b"StyleID")
                        .and_then(|id| style_lookup.get(id.as_ref()).copied())
                        .filter(|&id| id != 0);
                    if rsty.is_some() {
                        has_any_row_style = true;
                    }
                    raw_rows.resize_with(ri + span, Vec::new);
                    row_next_col.resize(ri + span, 0);
                    row_styles_by_row.resize(ri + span, rsty);
                }
            }
            Ok(Event::GeneralRef(r_ref)) => {
                if in_data {
                    if let Ok(Some(ch)) = r_ref.resolve_char_ref() {
                        text.push(ch);
                    } else {
                        match r_ref.as_ref() {
                            "amp" => text.push('&'),
                            "lt" => text.push('<'),
                            "gt" => text.push('>'),
                            "quot" => text.push('"'),
                            "apos" => text.push('\''),
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::Text(t)) => {
                if in_data {
                    let raw = t.as_ref();
                    if raw.contains('&') {
                        match quick_xml::escape::unescape(raw) {
                            Ok(c) => text.push_str(&c),
                            Err(_) => text.push_str(raw),
                        }
                    } else {
                        text.push_str(raw);
                    }
                }
            }
            Ok(Event::CData(cd)) => {
                if in_data {
                    text.push_str(cd.as_ref());
                }
            }
            Ok(Event::End(e)) => {
                let qname = e.name();
                let n = local_bytes(qname.as_ref().as_bytes());
                match n {
                    b"Style" => {
                        in_style = false;
                        style_collector.insert(
                            std::mem::take(&mut style_id),
                            std::mem::take(&mut cur_patch),
                        );
                    }
                    b"Styles" => {
                        style_collector.finalize(&mut style_table, &mut style_lookup);
                    }
                    b"Comment" => {
                        comment_depth = comment_depth.saturating_sub(1);
                    }
                    b"Data" if comment_depth == 0 => {
                        in_data = false;
                        if let Some(c) = cur.as_mut() {
                            c.text = std::mem::take(&mut text);
                            c.kind = data_type;
                        }
                    }
                    b"Cell" => {
                        comment_depth = 0;
                        in_data = false;
                        if let Some(c) = cur.take() {
                            row.push(c);
                        }
                    }
                    b"Row" => {
                        if !in_row || cur.is_some() {
                            return Block::default();
                        }
                        in_row = false;
                        raw_rows.push(std::mem::take(&mut row));
                        row_next_col.push(next_col);
                        row_styles_by_row.push(cur_row_style);
                        if row_span > 1 {
                            raw_rows.resize_with(row_index + row_span, Vec::new);
                            row_next_col.resize(row_index + row_span, 0);
                            row_styles_by_row.resize(row_index + row_span, cur_row_style);
                        }
                        cur_row_style = None;
                    }
                    b"Table" => {
                        if !in_table || in_row || cur.is_some() {
                            return Block::default();
                        }
                        in_table = false;
                        saw_table_end = true;
                    }
                    b"Worksheet" => break,
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => return Block::default(),
            _ => {}
        }
    }

    if !saw_workbook
        || !saw_worksheet
        || !saw_table_end
        || in_table
        || in_row
        || cur.is_some()
        || in_data
        || in_style
    {
        return Block::default();
    }

    if (!col_styles.is_empty() || has_any_row_style) && extent.rows > 0 && extent.cols > 0 {
        if !col_styles.is_empty() && raw_rows.len() < extent.rows {
            raw_rows.resize_with(extent.rows, Vec::new);
            row_next_col.resize(extent.rows, 0);
            row_styles_by_row.resize(extent.rows, None);
        }
        let col_target = col_styles
            .keys()
            .copied()
            .max()
            .map_or(0, |m| m as usize + 1);
        for r_idx in 0..raw_rows.len() {
            let rsty = row_styles_by_row[r_idx];
            let target_cols = if rsty.is_some() {
                extent.cols.max(col_target)
            } else {
                col_target
            };
            let start_c = row_next_col[r_idx];
            if start_c < target_cols {
                for c in start_c..target_cols {
                    if !occupied.contains(&(r_idx, c)) {
                        let sid = rsty
                            .or_else(|| col_styles.get(&(c as u32)).copied())
                            .unwrap_or(0);
                        raw_rows[r_idx].push(RawCell {
                            style_idx: sid,
                            ..Default::default()
                        });
                    }
                }
            }
        }
    }

    let rows = raw_rows
        .into_iter()
        .map(|r_vec| {
            r_vec
                .into_iter()
                .map(|rc| Cell {
                    text: rc.text,
                    kind: rc.kind,
                    formula: rc.formula,
                    style: if rc.style_idx == 0 {
                        Style::default()
                    } else {
                        style_table[rc.style_idx as usize].clone()
                    },
                    colspan: rc.colspan,
                    rowspan: rc.rowspan,
                })
                .collect()
        })
        .collect();
    Block { rows }
}

/// 稀疏解析 XML Spreadsheet：允许 `rows <= 1_048_576`、`cols <= 16_384`（含外部 Excel / 跨实例整列与超 50 万格稀疏区域），
/// 严格校验 `ss:Index` 单调不回退且不越界，并限制实际显式非空/带样式/合并单元格总数 `<= MAX_DENSE_RECT_KEYS`。
pub fn parse_sparse(xml: &str) -> Option<SparseBlock> {
    const MAX_R: usize = 1_048_576;
    const MAX_C: usize = 16_384;

    let mut styles: Vec<Style> = vec![Style::default()];
    let mut style_lookup: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut style_collector = StyleCollector::default();
    let mut col_styles: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
    let mut cells: Vec<SparseCell> = Vec::new();
    let mut row_styles = Vec::<(usize, usize, u32)>::new();

    let mut r = Reader::from_str(xml);
    r.config_mut().trim_text(false);

    let mut style_id = String::new();
    let mut cur_patch = StylePatch::default();
    let mut in_style = false;

    let mut saw_workbook = false;
    let mut saw_worksheet = false;
    let mut saw_table = false;
    let mut in_table = false;
    let mut saw_table_end = false;
    let mut in_row = false;
    let mut full_columns = false;
    let mut date1904 = false;
    let mut max_rows = 0usize;
    let mut max_cols = 0usize;
    let mut col_cursor = 0usize;
    let mut row_cursor = 0usize;
    let mut row_index = 0usize;
    let mut row_span = 1usize;
    let mut row_style_idx: Option<u32> = None;
    let mut next_col = 0usize;

    let mut cur: Option<(SparseCell, bool)> = None;
    let mut comment_depth: usize = 0;
    let mut data_type = Kind::Number;
    let mut in_data = false;
    let mut text = String::new();

    let include_bounds = |rows: usize, cols: usize, mr: &mut usize, mc: &mut usize| -> Option<()> {
        *mr = (*mr).max(rows);
        *mc = (*mc).max(cols);
        (*mr <= MAX_R && *mc <= MAX_C).then_some(())
    };

    let parse_sparse_cell = |e: &quick_xml::events::BytesStart<'_>,
                             r_idx: usize,
                             next_col: &mut usize,
                             mr: &mut usize,
                             mc: &mut usize,
                             row_sty: Option<u32>,
                             col_styles: &std::collections::HashMap<u32, u32>,
                             style_lookup: &std::collections::HashMap<String, u32>|
     -> Option<SparseCell> {
        let col = index_attr(e, b"Index", *next_col + 1)?.checked_sub(1)?;
        let across = index_attr(e, b"MergeAcross", 0)?.checked_add(1)?;
        let down = index_attr(e, b"MergeDown", 0)?.checked_add(1)?;
        if col < *next_col {
            return None;
        }
        include_bounds(r_idx.checked_add(down)?, col.checked_add(across)?, mr, mc)?;
        *next_col = col + across;
        let raw_style = attr_cow(e, b"StyleID");
        let has_explicit_style = raw_style.is_some();
        let style_idx = match raw_style {
            Some(id) => style_lookup.get(id.as_ref()).copied().unwrap_or(0),
            None => row_sty
                .or_else(|| col_styles.get(&(col as u32)).copied())
                .unwrap_or(0),
        };
        Some(SparseCell {
            row: r_idx as u32,
            col: col as u32,
            r1c1_formula: attr_cow(e, b"Formula").map(|f| f.into_owned()),
            style_idx,
            has_explicit_style: has_explicit_style || style_idx != 0,
            colspan: across as u32,
            rowspan: down as u32,
            ..Default::default()
        })
    };

    let push_if_meaningful = |cells: &mut Vec<SparseCell>, cell: SparseCell, had_data: bool| -> Option<()> {
        let meaningful = had_data
            || !cell.text.is_empty()
            || cell.r1c1_formula.is_some()
            || cell.has_explicit_style
            || cell.colspan > 1
            || cell.rowspan > 1;
        if meaningful {
            if cells.len() >= crate::undo::MAX_DENSE_RECT_KEYS {
                return None;
            }
            cells.push(cell);
        }
        Some(())
    };

    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => {
                let qname = e.name();
                let n = local_bytes(qname.as_ref().as_bytes());
                match n {
                    b"Workbook" => saw_workbook = true,
                    b"Worksheet" => {
                        style_collector.finalize(&mut styles, &mut style_lookup);
                        saw_worksheet = true;
                    }
                    b"Date1904" => date1904 = true,
                    b"Style" => {
                        in_style = true;
                        style_id = attr_cow(&e, b"ID").map(|c| c.into_owned()).unwrap_or_default();
                        cur_patch = StylePatch {
                            parent: attr_cow(&e, b"Parent").map(|c| c.into_owned()),
                            ..Default::default()
                        };
                    }
                    b"Font" | b"Interior" | b"Border" | b"NumberFormat" | b"Alignment" if in_style => {
                        apply_style_patch_tag(n, &e, &mut cur_patch);
                    }
                    b"Table" => {
                        style_collector.finalize(&mut styles, &mut style_lookup);
                        saw_table = true;
                        let dims = index_attr(&e, b"ExpandedRowCount", 0)
                            .zip(index_attr(&e, b"ExpandedColumnCount", 0));
                        let (er, ec) = dims?;
                        include_bounds(er, ec, &mut max_rows, &mut max_cols)?;
                        if attr_cow(&e, b"FullColumns").as_deref() == Some("1") || er == MAX_R {
                            full_columns = true;
                        }
                        let table_body_start = r.buffer_position() as usize;
                        let saved_mr = max_rows;
                        let saved_mc = max_cols;
                        match parse_sparse_table_fast(
                            xml,
                            table_body_start,
                            &style_lookup,
                            &mut col_styles,
                            &mut cells,
                            &mut max_rows,
                            &mut max_cols,
                        ) {
                            Ok(_end_pos) => {
                                saw_table_end = true;
                                in_table = false;
                                break;
                            }
                            Err(FastTableErr::Reject) => return None,
                            Err(FastTableErr::Fallback) => {
                                cells.clear();
                                col_styles.clear();
                                max_rows = saved_mr;
                                max_cols = saved_mc;
                                col_cursor = 0;
                                row_cursor = 0;
                                in_row = false;
                                cur = None;
                                comment_depth = 0;
                                in_data = false;
                                in_table = true;
                            }
                        }
                    }
                    b"Column" => {
                        if !in_table || in_row {
                            return None;
                        }
                        let c_idx = index_attr(&e, b"Index", col_cursor + 1)?.checked_sub(1)?;
                        let c_span = index_attr(&e, b"Span", 0)?.checked_add(1)?;
                        if c_idx < col_cursor {
                            return None;
                        }
                        include_bounds(0, c_idx.checked_add(c_span)?, &mut max_rows, &mut max_cols)?;
                        if let Some(sid) = attr_cow(&e, b"StyleID").and_then(|id| style_lookup.get(id.as_ref()).copied()) {
                            if sid != 0 {
                                for cc in c_idx..(c_idx + c_span) {
                                    col_styles.insert(cc as u32, sid);
                                }
                            }
                        }
                        col_cursor = c_idx + c_span;
                    }
                    b"Row" => {
                        if !in_table || in_row {
                            return None;
                        }
                        let ri = index_attr(&e, b"Index", row_cursor + 1)?.checked_sub(1)?;
                        let span = index_attr(&e, b"Span", 0)?.checked_add(1)?;
                        if ri < row_cursor {
                            return None;
                        }
                        include_bounds(ri.checked_add(span)?, 1, &mut max_rows, &mut max_cols)?;
                        row_index = ri;
                        row_span = span;
                        row_style_idx = attr_cow(&e, b"StyleID")
                            .and_then(|id| style_lookup.get(id.as_ref()).copied())
                            .filter(|&id| id != 0);
                        if let Some(sid) = row_style_idx {
                            row_styles.push((ri, span, sid));
                        }
                        next_col = 0;
                        in_row = true;
                    }
                    b"Cell" => {
                        if !in_row || cur.is_some() {
                            return None;
                        }
                        let cell = parse_sparse_cell(
                            &e,
                            row_index,
                            &mut next_col,
                            &mut max_rows,
                            &mut max_cols,
                            row_style_idx,
                            &col_styles,
                            &style_lookup,
                        )?;
                        cur = Some((cell, false));
                        comment_depth = 0;
                    }
                    b"Comment" => {
                        comment_depth += 1;
                    }
                    b"Data" if comment_depth == 0 => {
                        data_type = match attr_cow(&e, b"Type").as_deref() {
                            Some("String") => Kind::Text,
                            Some("Boolean") => Kind::Bool,
                            Some("DateTime") => Kind::DateTime,
                            Some("Error") => Kind::Error,
                            _ => Kind::Number,
                        };
                        in_data = true;
                        text.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let qname = e.name();
                let n = local_bytes(qname.as_ref().as_bytes());
                if in_style {
                    apply_style_patch_tag(n, &e, &mut cur_patch);
                } else {
                    match n {
                        b"Date1904" => date1904 = true,
                        b"Style" => {
                            let sid = attr_cow(&e, b"ID").map(|c| c.into_owned()).unwrap_or_default();
                            let patch = StylePatch {
                                parent: attr_cow(&e, b"Parent").map(|c| c.into_owned()),
                                ..Default::default()
                            };
                            style_collector.insert(sid, patch);
                        }
                        b"Worksheet" => {
                            style_collector.finalize(&mut styles, &mut style_lookup);
                            saw_worksheet = true;
                        }
                        b"Table" => {
                            style_collector.finalize(&mut styles, &mut style_lookup);
                            saw_table = true;
                            saw_table_end = true;
                            let (er, ec) = index_attr(&e, b"ExpandedRowCount", 0)
                                .zip(index_attr(&e, b"ExpandedColumnCount", 0))?;
                            include_bounds(er, ec, &mut max_rows, &mut max_cols)?;
                            if attr_cow(&e, b"FullColumns").as_deref() == Some("1") || er == MAX_R {
                                full_columns = true;
                            }
                        }
                        b"Column" => {
                            if !in_table || in_row {
                                return None;
                            }
                            let c_idx = index_attr(&e, b"Index", col_cursor + 1)?.checked_sub(1)?;
                            let c_span = index_attr(&e, b"Span", 0)?.checked_add(1)?;
                            if c_idx < col_cursor {
                                return None;
                            }
                            include_bounds(0, c_idx.checked_add(c_span)?, &mut max_rows, &mut max_cols)?;
                            if let Some(sid) = attr_cow(&e, b"StyleID").and_then(|id| style_lookup.get(id.as_ref()).copied()) {
                                if sid != 0 {
                                    for cc in c_idx..(c_idx + c_span) {
                                        col_styles.insert(cc as u32, sid);
                                    }
                                }
                            }
                            col_cursor = c_idx + c_span;
                        }
                        b"Row" => {
                            if !in_table || in_row {
                                return None;
                            }
                            let ri = index_attr(&e, b"Index", row_cursor + 1)?.checked_sub(1)?;
                            let span = index_attr(&e, b"Span", 0)?.checked_add(1)?;
                            if ri < row_cursor {
                                return None;
                            }
                            include_bounds(ri.checked_add(span)?, 1, &mut max_rows, &mut max_cols)?;
                            if let Some(sid) = attr_cow(&e, b"StyleID")
                                .and_then(|id| style_lookup.get(id.as_ref()).copied())
                                .filter(|&id| id != 0)
                            {
                                row_styles.push((ri, span, sid));
                            }
                            row_cursor = ri + span;
                        }
                        b"Cell" => {
                            if !in_row || cur.is_some() {
                                return None;
                            }
                            let cell = parse_sparse_cell(
                                &e,
                                row_index,
                                &mut next_col,
                                &mut max_rows,
                                &mut max_cols,
                                row_style_idx,
                                &col_styles,
                                &style_lookup,
                            )?;
                            push_if_meaningful(&mut cells, cell, false)?;
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::GeneralRef(r_ref)) => {
                if in_data {
                    if let Ok(Some(ch)) = r_ref.resolve_char_ref() {
                        text.push(ch);
                    } else {
                        match r_ref.as_ref() {
                            "amp" => text.push('&'),
                            "lt" => text.push('<'),
                            "gt" => text.push('>'),
                            "quot" => text.push('"'),
                            "apos" => text.push('\''),
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::Text(t)) => {
                if in_data {
                    let raw = t.as_ref();
                    if raw.contains('&') {
                        match quick_xml::escape::unescape(raw) {
                            Ok(c) => text.push_str(&c),
                            Err(_) => text.push_str(raw),
                        }
                    } else {
                        text.push_str(raw);
                    }
                }
            }
            Ok(Event::CData(cd)) => {
                if in_data {
                    text.push_str(cd.as_ref());
                }
            }
            Ok(Event::End(e)) => {
                let qname = e.name();
                let n = local_bytes(qname.as_ref().as_bytes());
                match n {
                    b"Style" => {
                        in_style = false;
                        style_collector.insert(
                            std::mem::take(&mut style_id),
                            std::mem::take(&mut cur_patch),
                        );
                    }
                    b"Styles" => {
                        style_collector.finalize(&mut styles, &mut style_lookup);
                    }
                    b"Comment" => {
                        comment_depth = comment_depth.saturating_sub(1);
                    }
                    b"Data" if comment_depth == 0 => {
                        in_data = false;
                        if let Some((c, had_data)) = cur.as_mut() {
                            c.text = std::mem::take(&mut text);
                            c.kind = data_type;
                            *had_data = true;
                        }
                    }
                    b"Cell" => {
                        comment_depth = 0;
                        in_data = false;
                        if let Some((c, had_data)) = cur.take() {
                            push_if_meaningful(&mut cells, c, had_data)?;
                        }
                    }
                    b"Row" => {
                        if !in_row || cur.is_some() {
                            return None;
                        }
                        in_row = false;
                        row_cursor = row_index + row_span;
                        row_style_idx = None;
                    }
                    b"Table" => {
                        if !in_table || in_row || cur.is_some() {
                            return None;
                        }
                        in_table = false;
                        saw_table_end = true;
                    }
                    b"Worksheet" => break,
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
    }

    if !saw_workbook
        || !saw_worksheet
        || !saw_table
        || !saw_table_end
        || in_table
        || in_row
        || cur.is_some()
        || in_data
        || in_style
        || max_rows == 0
        || max_cols == 0
    {
        return None;
    }
    // Uniform runs covering the entire block can use column defaults even
    // for a partial selection. Keep full_columns unchanged so an offset paste
    // stops at the last selected row. Small blocks retain per-cell styles.
    if let Some(&(_, _, sid)) = row_styles.first()
        && (full_columns || max_rows.saturating_mul(max_cols) > crate::undo::MAX_DENSE_RECT_KEYS)
        && row_styles.iter().try_fold(0, |next, &(start, span, id)| {
            (next == start && id == sid).then_some(start + span)
        }) == Some(max_rows)
    {
        col_styles = (0..max_cols as u32).map(|c| (c, sid)).collect();
    } else if !row_styles.is_empty() {
        // Only intervals carrying an explicit row style participate. Never
        // expand a sparse table's declared height or an unbounded pattern.
        let limit=crate::undo::MAX_DENSE_RECT_KEYS;
        let styled=row_styles.iter().try_fold(0usize,|sum,(_,span,_)|
            sum.checked_add(span.checked_mul(max_cols)?))?;
        if styled>limit{return None;}
        let original=cells.len();
        let mut index=0;
        for (first,span,style_idx) in row_styles{
            for row in first..first+span {
                while index<original && cells[index].row<row as u32 {index+=1;}
                let mut next=0;
                for col in 0..max_cols as u32{
                    if col<next{continue;}
                    if index<original && (cells[index].row,cells[index].col)==(row as u32,col){
                        next=col.saturating_add(cells[index].colspan.max(1));
                        index+=1;
                        continue;
                    }
                    if cells.len() >= limit {
                        return None;
                    }
                    cells.push(SparseCell {
                        row: row as u32,
                        col,
                        style_idx,
                        has_explicit_style: true,
                        kind: Kind::Text,
                        colspan: 1,
                        rowspan: 1,
                        ..Default::default()
                    });
                }
            }
        }
        cells.sort_unstable_by_key(|cell| (cell.row, cell.col));
    }
    Some(SparseBlock {
        rows: max_rows as u32,
        cols: max_cols as u32,
        full_columns,
        date1904,
        styles,
        col_styles: sorted_col_styles(col_styles),
        cells,
    })
}

/// Zero-copy borrowed sparse cell (`Cow<'a, str>` avoids per-cell `String` heap allocations
/// when parsing 100k–500k unescaped XMLSS cells).
#[derive(Clone, Debug, Default)]
pub struct BorrowedSparseCell<'a> {
    pub row: u32,
    pub col: u32,
    pub text: std::borrow::Cow<'a, str>,
    pub kind: Kind,
    pub r1c1_formula: Option<std::borrow::Cow<'a, str>>,
    pub style_idx: u32,
    pub has_explicit_style: bool,
    /// A numeric source with a calendar format, retained when values-only strips styles.
    pub calendar_number: bool,
    pub colspan: u32,
    pub rowspan: u32,
}

#[derive(Clone, Debug, Default)]
pub struct BorrowedSparseBlock<'a> {
    pub rows: u32,
    pub cols: u32,
    pub full_columns: bool,
    pub date1904: bool,
    pub styles: Vec<Style>,
    pub col_styles: Vec<(u32, u32)>,
    pub cells: Vec<BorrowedSparseCell<'a>>,
}

// Values-only needs one bit per source style to distinguish serial dates from
// amounts. Resolve inheritance once per style, not once per numeric cell.
fn calendar_styles(styles: &[Style], values_only: bool) -> Vec<bool> {
    if !values_only {
        return Vec::new();
    }
    styles
        .iter()
        .map(|s| {
            let fmt = &s.num_format;
            !fmt.is_empty() && crate::style::is_calendar_format(fmt)
        })
        .collect()
}

fn owned_sparse_to_borrowed<'a>(
    owned: SparseBlock,
    values_only: bool,
) -> BorrowedSparseBlock<'a> {
    let calendar = calendar_styles(&owned.styles, values_only);
    BorrowedSparseBlock {
        rows: owned.rows,
        cols: owned.cols,
        full_columns: owned.full_columns,
        date1904: owned.date1904,
        styles: if values_only {
            vec![Style::default()]
        } else {
            owned.styles
        },
        col_styles: if values_only {
            Vec::new()
        } else {
            owned.col_styles
        },
        cells: owned
            .cells
            .into_iter()
            .map(|c| BorrowedSparseCell {
                row: c.row,
                col: c.col,
                text: std::borrow::Cow::Owned(c.text),
                kind: c.kind,
                r1c1_formula: if values_only {
                    None
                } else {
                    c.r1c1_formula.map(std::borrow::Cow::Owned)
                },
                style_idx: if values_only { 0 } else { c.style_idx },
                calendar_number: c.kind == Kind::Number
                    && calendar.get(c.style_idx as usize).copied().unwrap_or(false),
                has_explicit_style: !values_only && c.has_explicit_style,
                colspan: if values_only { 1 } else { c.colspan },
                rowspan: if values_only { 1 } else { c.rowspan },
            })
            .collect(),
    }
}

/// Values-only retains numeric calendar meaning, without formulas, formats or merges.
pub fn parse_sparse_borrowed<'a>(xml: &'a str, values_only: bool) -> Option<BorrowedSparseBlock<'a>> {
    const MAX_R: usize = 1_048_576;
    const MAX_C: usize = 16_384;

    let mut styles: Vec<Style> = vec![Style::default()];
    let mut style_lookup: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut style_collector = StyleCollector::default();
    let mut col_styles: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();

    let mut r = Reader::from_str(xml);
    r.config_mut().trim_text(false);
    let mut style_id = String::new();
    let mut cur_patch = StylePatch::default();
    let mut in_style = false;
    let mut saw_workbook = false;
    let mut saw_worksheet = false;
    let mut date1904 = false;
    let mut max_rows = 0usize;
    let mut max_cols = 0usize;
    let mut full_columns = false;
    let mut table_body_start: Option<usize> = None;
    let mut empty_table = false;

    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => {
                let qname = e.name();
                let n = local_bytes(qname.as_ref().as_bytes());
                match n {
                    b"Workbook" => saw_workbook = true,
                    b"Worksheet" => {
                        style_collector.finalize(&mut styles, &mut style_lookup);
                        saw_worksheet = true;
                    }
                    b"Date1904" => date1904 = true,
                    b"Style" => {
                        in_style = true;
                        style_id = attr_cow(&e, b"ID").map(|c| c.into_owned()).unwrap_or_default();
                        cur_patch = StylePatch {
                            parent: attr_cow(&e, b"Parent").map(|c| c.into_owned()),
                            ..Default::default()
                        };
                    }
                    b"Font" | b"Interior" | b"Border" | b"NumberFormat" | b"Alignment"
                        if in_style && (!values_only || n == b"NumberFormat") =>
                    {
                        apply_style_patch_tag(n, &e, &mut cur_patch);
                    }
                    b"Table" => {
                        if !saw_workbook || !saw_worksheet {
                            return None;
                        }
                        style_collector.finalize(&mut styles, &mut style_lookup);
                        let (er, ec) = index_attr(&e, b"ExpandedRowCount", 0)
                            .zip(index_attr(&e, b"ExpandedColumnCount", 0))?;
                        max_rows = max_rows.max(er);
                        max_cols = max_cols.max(ec);
                        if max_rows > MAX_R || max_cols > MAX_C {
                            return None;
                        }
                        if attr_cow(&e, b"FullColumns").as_deref() == Some("1") || er == MAX_R {
                            full_columns = true;
                        }
                        table_body_start = Some(r.buffer_position() as usize);
                        break;
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let qname = e.name();
                let n = local_bytes(qname.as_ref().as_bytes());
                if in_style && (!values_only || n == b"NumberFormat") {
                    apply_style_patch_tag(n, &e, &mut cur_patch);
                } else if n == b"Style" {
                    let sid = attr_cow(&e, b"ID").map(|c| c.into_owned()).unwrap_or_default();
                    let patch = StylePatch {
                        parent: attr_cow(&e, b"Parent").map(|c| c.into_owned()),
                        ..Default::default()
                    };
                    style_collector.insert(sid, patch);
                } else if n == b"Date1904" {
                    date1904 = true;
                } else if n == b"Worksheet" {
                        style_collector.finalize(&mut styles, &mut style_lookup);
                    saw_worksheet = true;
                } else if n == b"Table" {
                    if !saw_workbook || !saw_worksheet {
                        return None;
                    }
                        style_collector.finalize(&mut styles, &mut style_lookup);
                    let (er, ec) = index_attr(&e, b"ExpandedRowCount", 0)
                        .zip(index_attr(&e, b"ExpandedColumnCount", 0))?;
                    max_rows = max_rows.max(er);
                    max_cols = max_cols.max(ec);
                    if max_rows > MAX_R || max_cols > MAX_C || max_rows == 0 || max_cols == 0 {
                        return None;
                    }
                    if attr_cow(&e, b"FullColumns").as_deref() == Some("1") || er == MAX_R {
                        full_columns = true;
                    }
                    empty_table = true;
                    break;
                }
            }
            Ok(Event::End(e)) => {
                let qname = e.name();
                let n = local_bytes(qname.as_ref().as_bytes());
                if n == b"Style" {
                    in_style = false;
                    style_collector.insert(
                        std::mem::take(&mut style_id),
                        std::mem::take(&mut cur_patch),
                    );
                } else if n == b"Styles" {
                    style_collector.finalize(&mut styles, &mut style_lookup);
                }
            }
            Ok(Event::Eof) => return None,
            Err(_) => return None,
            _ => {}
        }
    }

    let calendar = calendar_styles(&styles, values_only);
    let need_style_ids = !values_only || calendar.iter().any(|&date| date);
    if values_only {
        styles = vec![Style::default()];
    }

    if empty_table {
        return Some(BorrowedSparseBlock {
            rows: max_rows as u32,
            cols: max_cols as u32,
            full_columns,
            date1904,
            styles,
            col_styles: Vec::new(),
            cells: Vec::new(),
        });
    }

    let start_pos = table_body_start?;
    let b = xml.as_bytes();
    let len = b.len();
    let mut i = start_pos;
    let mut col_cursor = 0usize;
    let mut row_cursor = 0usize;
    let mut in_row = false;
    let mut row_index = 0usize;
    let mut row_span = 1usize;
    let mut row_style_idx: Option<u32> = None;
    let mut next_col = 0usize;
    let est = ((len.saturating_sub(start_pos)) / 48).min(crate::undo::MAX_DENSE_RECT_KEYS);
    let mut cells: Vec<BorrowedSparseCell<'a>> = Vec::with_capacity(est);

    while i < len {
        let Some(lt_rel) = crate::xlsx::sheets::stream::simd_memchr(b'<', &b[i..]) else {
            break;
        };
        i += lt_rel + 1;
        if i >= len {
            break;
        }
        let first = b[i];
        if first == b'!' || first == b'?' {
            return parse_sparse(xml).map(|owned| owned_sparse_to_borrowed(owned, values_only));
        }
        if first == b'/' {
            i += 1;
            let nstart = i;
            while i < len && !matches!(b[i], b'>' | b' ' | b'\t' | b'\r' | b'\n') {
                i += 1;
            }
            let close_local = local_bytes(&b[nstart..i]);
            i = skip_ws(b, i);
            if i >= len || b[i] != b'>' {
                return None;
            }
            i += 1;
            match close_local {
                b"Row" => {
                    if !in_row {
                        return None;
                    }
                    in_row = false;
                    row_cursor = row_index + row_span;
                    row_style_idx = None;
                }
                b"Table" => {
                    if in_row || max_rows == 0 || max_cols == 0 {
                        return None;
                    }
                    return Some(BorrowedSparseBlock {
                        rows: max_rows as u32,
                        cols: max_cols as u32,
                        full_columns,
                        date1904,
                        styles,
                        col_styles: if values_only {
                            Vec::new()
                        } else {
                            sorted_col_styles(col_styles)
                        },
                        cells,
                    });
                }
                _ => return None,
            }
            continue;
        }
        let nstart = i;
        while i < len && !is_name_end(b[i]) {
            i += 1;
        }
        match local_bytes(&b[nstart..i]) {
            b"Row" => {
                if in_row {
                    return None;
                }
                if i < len && b[i] == b'>' {
                    i += 1;
                    let ri = row_cursor;
                    max_rows = max_rows.max(ri.checked_add(1)?);
                    max_cols = max_cols.max(1);
                    if max_rows > MAX_R || max_cols > MAX_C {
                        return None;
                    }
                    in_row = true;
                    row_index = ri;
                    row_span = 1;
                    row_style_idx = None;
                    next_col = 0;
                    continue;
                }
                let mut idx_attr = None;
                let mut span_attr = 0usize;
                let mut sty_attr = None;
                while let Ok(Some((k, v))) = next_attr(b, &mut i) {
                    match k {
                        b"Index" => idx_attr = Some(parse_ascii_usize(v)?),
                        b"Span" => span_attr = parse_ascii_usize(v)?,
                        b"StyleID" if need_style_ids => {
                            if let Ok(s) = std::str::from_utf8(v) {
                                let cow = unescape_cow(std::borrow::Cow::Borrowed(s));
                                sty_attr = style_lookup.get(cow.as_ref()).copied().filter(|&id| id != 0);
                            }
                        }
                        _ => {}
                    }
                }
                let Ok(self_closing) = finish_tag_head(b, &mut i) else {
                    return None;
                };
                let ri = idx_attr.unwrap_or(row_cursor + 1).checked_sub(1)?;
                let span = span_attr.checked_add(1)?;
                if ri < row_cursor {
                    return None;
                }
                max_rows = max_rows.max(ri.checked_add(span)?);
                max_cols = max_cols.max(1);
                if max_rows > MAX_R || max_cols > MAX_C {
                    return None;
                }
                if !values_only && sty_attr.is_some() {
                    return parse_sparse(xml).map(|owned| owned_sparse_to_borrowed(owned, false));
                }
                if self_closing {
                    row_cursor = ri + span;
                } else {
                    in_row = true;
                    row_index = ri;
                    row_span = span;
                    row_style_idx = sty_attr;
                    next_col = 0;
                }
            }
            b"Cell" => {
                if !in_row {
                    return None;
                }
                let mut idx_attr = None;
                let mut across_attr = 0usize;
                let mut down_attr = 0usize;
                let mut raw_style: Option<&'a [u8]> = None;
                let mut raw_formula: Option<&'a [u8]> = None;
                let self_closing = if i < len && b[i] == b'>' {
                    i += 1;
                    false
                } else {
                    while let Ok(Some((k, v))) = next_attr(b, &mut i) {
                        match k {
                            b"Index" => idx_attr = Some(parse_ascii_usize(v)?),
                            b"MergeAcross" => across_attr = parse_ascii_usize(v)?,
                            b"MergeDown" => down_attr = parse_ascii_usize(v)?,
                            b"StyleID" if need_style_ids => raw_style = Some(v),
                            b"Formula" if !values_only => raw_formula = Some(v),
                            _ => {}
                        }
                    }
                    let Ok(sc) = finish_tag_head(b, &mut i) else {
                        return None;
                    };
                    sc
                };
                let col = idx_attr.unwrap_or(next_col + 1).checked_sub(1)?;
                let across = across_attr.checked_add(1)?;
                let down = down_attr.checked_add(1)?;
                if col < next_col {
                    return None;
                }
                max_rows = max_rows.max(row_index.checked_add(down)?);
                max_cols = max_cols.max(col.checked_add(across)?);
                if max_rows > MAX_R || max_cols > MAX_C {
                    return None;
                }
                next_col = col + across;
                let style_idx = if !need_style_ids {
                    0
                } else {
                    match raw_style {
                        Some(v) => std::str::from_utf8(v)
                            .ok()
                            .and_then(|s| {
                                let cow = unescape_cow(std::borrow::Cow::Borrowed(s));
                                style_lookup.get(cow.as_ref()).copied()
                            })
                            .unwrap_or(0),
                        None => row_style_idx
                            .or_else(|| col_styles.get(&(col as u32)).copied())
                            .unwrap_or(0),
                    }
                };
                let has_explicit_style = !values_only && (raw_style.is_some() || style_idx != 0);
                let r1c1_formula = raw_formula
                    .and_then(|v| std::str::from_utf8(v).ok())
                    .map(|s| unescape_cow(std::borrow::Cow::Borrowed(s)));

                let mut text: std::borrow::Cow<'a, str> = std::borrow::Cow::Borrowed("");
                let mut kind = Kind::Number;
                let mut had_data = false;

                if !self_closing {
                    let mut fallback = false;
                    loop {
                        i = skip_ws(b, i);
                        if i >= len || b[i] != b'<' {
                            fallback = true;
                            break;
                        }
                        if i + 1 < len && b[i + 1] == b'/' {
                            i += 2;
                            let es = i;
                            while i < len && !matches!(b[i], b'>' | b' ' | b'\t' | b'\r' | b'\n') {
                                i += 1;
                            }
                            if local_bytes(&b[es..i]) != b"Cell" {
                                fallback = true;
                                break;
                            }
                            i = skip_ws(b, i);
                            if i >= len || b[i] != b'>' {
                                fallback = true;
                                break;
                            }
                            i += 1;
                            break;
                        }
                        i += 1;
                        let cs = i;
                        while i < len && !matches!(b[i], b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n') {
                            i += 1;
                        }
                        let ctag = local_bytes(&b[cs..i]);
                        if ctag == b"Data" {
                            let mut dtype = Kind::Text;
                            let mut attr_err = false;
                            loop {
                                match next_attr(b, &mut i) {
                                    Ok(Some((k, v))) => {
                                        if k == b"Type" {
                                            dtype = match v {
                                                b"Number" => Kind::Number,
                                                b"Boolean" => Kind::Bool,
                                                b"DateTime" => Kind::DateTime,
                                                b"Error" => Kind::Error,
                                                _ => Kind::Text,
                                            };
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(_) => {
                                        attr_err = true;
                                        break;
                                    }
                                }
                            }
                            if attr_err {
                                fallback = true;
                                break;
                            }
                            let Ok(data_sc) = finish_tag_head(b, &mut i) else {
                                fallback = true;
                                break;
                            };
                            if data_sc {
                                kind = dtype;
                                had_data = true;
                                continue;
                            }
                            let tstart = i;
                            let mut scan = tstart;
                            let mut has_amp = false;
                            let val_end = loop {
                                match crate::xlsx::sheets::stream::simd_memchr2(b'<', b'&', &b[scan..]) {
                                    Some(rel) => {
                                        let hit = scan + rel;
                                        if b[hit] == b'<' {
                                            break Some(hit);
                                        }
                                        has_amp = true;
                                        scan = hit + 1;
                                    }
                                    None => break None,
                                }
                            };
                            let Some(vend) = val_end else {
                                fallback = true;
                                break;
                            };
                            if vend + 1 >= len || b[vend + 1] != b'/' {
                                // Rich text `<Font>` / `<B>` inside `<Data>` -> fall back to `parse_sparse`.
                                fallback = true;
                                break;
                            }
                            let mut close_i = vend + 2;
                            let es = close_i;
                            while close_i < len && !matches!(b[close_i], b'>' | b' ' | b'\t' | b'\r' | b'\n') {
                                close_i += 1;
                            }
                            if local_bytes(&b[es..close_i]) != b"Data" {
                                fallback = true;
                                break;
                            }
                            close_i = skip_ws(b, close_i);
                            if close_i >= len || b[close_i] != b'>' {
                                fallback = true;
                                break;
                            }
                            let raw_str = &xml[tstart..vend];
                            text = if has_amp {
                                match quick_xml::escape::unescape(raw_str) {
                                    Ok(c) => std::borrow::Cow::Owned(c.into_owned()),
                                    Err(_) => {
                                        fallback = true;
                                        break;
                                    }
                                }
                            } else {
                                std::borrow::Cow::Borrowed(raw_str)
                            };
                            kind = dtype;
                            had_data = true;
                            i = close_i + 1;
                        } else if ctag == b"NamedCell" || ctag == b"Comment" || ctag == b"PhoneticText" {
                            let skipped = (|| -> Result<(), FastTableErr> {
                                while next_attr(b, &mut i)?.is_some() {}
                                let child_sc = finish_tag_head(b, &mut i)?;
                                if !child_sc {
                                    skip_fast_subtree(b, &mut i)?;
                                }
                                Ok(())
                            })();
                            if skipped.is_err() {
                                fallback = true;
                                break;
                            }
                        } else {
                            fallback = true;
                            break;
                        }
                    }
                    if fallback {
                        return parse_sparse(xml)
                            .map(|owned| owned_sparse_to_borrowed(owned, values_only));
                    }
                }

                let meaningful = had_data
                    || !text.is_empty()
                    || r1c1_formula.is_some()
                    || has_explicit_style
                    || (!values_only && (across > 1 || down > 1));
                if meaningful {
                    if cells.len() >= crate::undo::MAX_DENSE_RECT_KEYS {
                        return None;
                    }
                    cells.push(BorrowedSparseCell {
                        row: row_index as u32,
                        col: col as u32,
                        text,
                        kind,
                        r1c1_formula,
                        calendar_number: kind == Kind::Number
                            && calendar.get(style_idx as usize).copied().unwrap_or(false),
                        style_idx: if values_only { 0 } else { style_idx },
                        has_explicit_style,
                        colspan: if values_only { 1 } else { across as u32 },
                        rowspan: if values_only { 1 } else { down as u32 },
                    });
                }
            }
            b"Column" => {
                if in_row {
                    return None;
                }
                let mut idx_attr = None;
                let mut span_attr = 0usize;
                let mut raw_style: Option<&'a [u8]> = None;
                while let Ok(Some((k, v))) = next_attr(b, &mut i) {
                    match k {
                        b"Index" => idx_attr = Some(parse_ascii_usize(v)?),
                        b"Span" => span_attr = parse_ascii_usize(v)?,
                        b"StyleID" if need_style_ids => raw_style = Some(v),
                        _ => {}
                    }
                }
                let Ok(self_closing) = finish_tag_head(b, &mut i) else {
                    return None;
                };
                if !self_closing {
                    let lt_rel = crate::xlsx::sheets::stream::simd_memchr(b'<', &b[i..])?;
                    i += lt_rel;
                    if !b[i..].starts_with(b"</") {
                        return None;
                    }
                    i += 2;
                    let cs = i;
                    while i < len && !matches!(b[i], b'>' | b' ' | b'\t' | b'\r' | b'\n') {
                        i += 1;
                    }
                    if local_bytes(&b[cs..i]) != b"Column" {
                        return None;
                    }
                    i = skip_ws(b, i);
                    if i >= len || b[i] != b'>' {
                        return None;
                    }
                    i += 1;
                }
                let c_idx = idx_attr.unwrap_or(col_cursor + 1).checked_sub(1)?;
                let c_span = span_attr.checked_add(1)?;
                if c_idx < col_cursor {
                    return None;
                }
                max_cols = max_cols.max(c_idx.checked_add(c_span)?);
                if max_cols > MAX_C {
                    return None;
                }
                if need_style_ids
                    && let Some(sid) = raw_style
                        .and_then(|v| std::str::from_utf8(v).ok())
                        .and_then(|s| {
                            let cow = unescape_cow(std::borrow::Cow::Borrowed(s));
                            style_lookup.get(cow.as_ref()).copied()
                        })
                    && sid != 0
                {
                    for cc in c_idx..(c_idx + c_span) {
                        col_styles.insert(cc as u32, sid);
                    }
                }
                col_cursor = c_idx + c_span;
            }
            _ => return None,
        }
    }
    None
}

/// Values-only strips formats, formulas and merges. Calendar serials retain
/// their source epoch and kind until the destination workbook is known.
pub fn parse_sparse_ext(xml: &str, values_only: bool) -> Option<SparseBlock> {
    if !values_only {
        return parse_sparse(xml);
    }
    let borrowed = parse_sparse_borrowed(xml, true)?;
    Some(SparseBlock {
        rows: borrowed.rows,
        cols: borrowed.cols,
        full_columns: borrowed.full_columns,
        date1904: borrowed.date1904,
        styles: borrowed.styles,
        col_styles: Vec::new(),
        cells: borrowed
            .cells
            .into_iter()
            .map(|c| SparseCell {
                row: c.row,
                col: c.col,
                text: c.text.into_owned(),
                kind: c.kind,
                r1c1_formula: None,
                style_idx: 0,
                has_explicit_style: false,
                calendar_number: c.calendar_number,
                colspan: 1,
                rowspan: 1,
            })
            .collect(),
    })
}

/// Apply a pre-parsed `BorrowedSparseBlock` onto `(wb, sheet_idx)` anchored at `(r0, c0)`
/// using `fast_parse_f64_bytes`, `StringPool` interning, `(base_id, style_idx)` style cache,
/// and column-ordered `(col, row)` `Sheet::set` writes so `ColSlab` appends stay cache-local.
pub fn apply_borrowed_sparse_to_sheet<'a>(
    block: &BorrowedSparseBlock<'a>,
    wb: &mut crate::model::Workbook,
    sheet_idx: usize,
    anchor: (u32, u32),
    values_only: bool,
) -> Option<(u32, u32)> {
    let (r0, c0) = anchor;
    if r0.checked_add(block.rows)? > crate::sync::MAX_ROWS
        || c0.checked_add(block.cols)? > crate::sync::MAX_COLS
    {
        return None;
    }
    let date_sys = wb.date_system;
    let mut default_date_sid: Option<u16> = None;
    let mut style_cache: std::collections::HashMap<(u16, u32), Option<u16>> =
        std::collections::HashMap::new();
    let resolve_xmlss_style = |wb_styles: &mut crate::style::StyleTable,
                               base_id: u16,
                               st: &Style|
     -> Option<u16> {
        let mut cs = wb_styles.get(base_id).clone();
        let mut changed = false;
        if st.bold != cs.bold {
            cs.bold = st.bold;
            changed = true;
        }
        if st.italic != cs.italic {
            cs.italic = st.italic;
            changed = true;
        }
        if (cs.underline, cs.double_underline, cs.accounting_underline)
            != (st.underline, st.double_underline, st.accounting_underline)
        {
            cs.underline = st.underline;
            cs.double_underline = st.double_underline;
            cs.accounting_underline = st.accounting_underline;
            changed = true;
        }
        if st.strike != cs.strikethrough {
            cs.strikethrough = st.strike;
            changed = true;
        }
        if let Some(fill) = st.fill {
            cs.fill = Some(fill);
            changed = true;
        }
        if let Some(color) = st.color {
            cs.color = color;
            changed = true;
        }
        if st.halign != 0 && st.halign != cs.halign {
            cs.halign = st.halign;
            changed = true;
        }
        let mapped_va = match st.valign {
            2 => 1,
            1 => 2,
            _ => 0,
        };
        if mapped_va != 0 && mapped_va != cs.valign {
            cs.valign = mapped_va;
            changed = true;
        }
        if st.wrap != cs.wrap {
            cs.wrap = st.wrap;
            changed = true;
        }
        if st.borders.iter().any(|b| b.is_some()) {
            // st.borders = [Top, Bottom, Left, Right] -> cs.border = [Left, Right, Top, Bottom]
            for (src_i, dst_i) in [(0, 2), (1, 3), (2, 0), (3, 1)] {
                if let Some(bc) = st.borders[src_i] {
                    cs.border[dst_i].style = st.border_styles[src_i].max(1);
                    cs.border[dst_i].color = bc;
                }
            }
            changed = true;
        } else if let Some(bc) = st.border {
            for side in cs.border.iter_mut() {
                if side.style == 0 {
                    side.style = 1;
                    side.color = bc;
                }
            }
            changed = true;
        }
        if !st.font.is_empty() {
            let f = crate::style::normalize_font(&st.font);
            if f != cs.font {
                cs.font = f;
                changed = true;
            }
        }
        if st.size.is_finite() && st.size > 0.0 && (st.size - cs.size).abs() > 0.01 {
            cs.size = st.size;
            changed = true;
        }
        if !st.num_format.is_empty() && st.num_format != cs.format {
            cs.format = st.num_format.clone();
            changed = true;
        }
        changed.then(|| wb_styles.intern(cs))
    };

    let mut styled_cols: std::collections::HashSet<u32> = std::collections::HashSet::new();
    if !values_only && !block.col_styles.is_empty() && block.rows > 0 {
        let r_end = r0 + block.rows - 1;
        for &(rel_col, style_idx) in &block.col_styles {
            if rel_col < block.cols
                && let Some(st) = block.styles.get(style_idx as usize)
                && let Some(col_sid) = resolve_xmlss_style(&mut wb.styles, 0, st)
            {
                styled_cols.insert(rel_col);
                let tc = c0 + rel_col;
                if block.full_columns && r0 == 0 {
                    wb.sheet_mut(sheet_idx).set_col_style(tc, col_sid);
                } else {
                    wb.sheet_mut(sheet_idx).set_style_rect(r0, tc, r_end, tc, col_sid);
                }
            }
        }
    }

    // Sort indices by `(col, row)` so writes hit contiguous 256-row column slabs in cache order.
    let mut order: Vec<usize> = (0..block.cells.len()).collect();
    order.sort_unstable_by_key(|&idx| {
        let c = &block.cells[idx];
        (c.col, c.row)
    });

    let mut str_pool: std::collections::HashMap<&'a str, std::sync::Arc<str>> =
        std::collections::HashMap::new();
    let mut owned_pool: std::collections::HashMap<String, std::sync::Arc<str>> =
        std::collections::HashMap::new();
    let mut intern_cow = |cow: &std::borrow::Cow<'a, str>| -> std::sync::Arc<str> {
        match cow {
            std::borrow::Cow::Borrowed(s) => str_pool
                .entry(s)
                .or_insert_with(|| std::sync::Arc::<str>::from(*s))
                .clone(),
            std::borrow::Cow::Owned(s) => {
                if let Some(found) = owned_pool.get(s.as_str()) {
                    found.clone()
                } else {
                    let arc = std::sync::Arc::<str>::from(s.as_str());
                    owned_pool.insert(s.clone(), arc.clone());
                    arc
                }
            }
        }
    };

    let rebase_date_numbers = block.date1904 != date_sys.is_1904();
    let date_delta = if block.date1904 { 1462.0 } else { -1462.0 };
    let mut incoming_merges: Vec<(u32, u32, u32, u32)> = Vec::new();

    for idx in order {
        let c = &block.cells[idx];
        let tr = r0 + c.row;
        let tc = c0 + c.col;
        let formula = if values_only {
            None
        } else {
            c.r1c1_formula
                .as_deref()
                .map(|f| std::sync::Arc::<str>::from(r1c1_to_a1(f, tr, tc)))
        };
        let mut needs_iso_date_fmt = false;
        let val = match c.kind {
            Kind::Number => {
                let raw_bytes = c.text.as_bytes();
                let parsed = crate::xlsx::sheets::stream::fast_parse_f64_bytes(raw_bytes)
                    .or_else(|| {
                        raw_bytes
                            .contains(&b',')
                            .then(|| c.text.replace(',', "").trim().parse::<f64>().ok())
                            .flatten()
                    })
                    .filter(|n| n.is_finite());
                match parsed {
                    Some(mut n) => {
                        if rebase_date_numbers
                            && formula.is_none()
                            && (c.calendar_number || block.styles.get(c.style_idx as usize).is_some_and(|st| {
                                !st.num_format.is_empty()
                                    && crate::style::is_calendar_format(&st.num_format)
                            }))
                        {
                            let shifted = n + date_delta;
                            if shifted >= 0.0 {
                                n = shifted;
                            }
                        }
                        crate::model::Value::Number(n)
                    }
                    None if c.text.trim().is_empty() => crate::model::Value::Empty,
                    None if formula.is_some() => crate::model::Value::Empty,
                    None => crate::model::Value::text(intern_cow(&c.text)),
                }
            }
            Kind::Text => {
                if c.text.is_empty() {
                    crate::model::Value::Empty
                } else {
                    crate::model::Value::text(intern_cow(&c.text))
                }
            }
            Kind::Bool => {
                let t = c.text.trim();
                if t.is_empty() && formula.is_none() {
                    crate::model::Value::Empty
                } else {
                    crate::model::Value::Bool(t == "1" || t.eq_ignore_ascii_case("true"))
                }
            }
            Kind::DateTime => {
                let t = c.text.trim();
                if t.is_empty() && formula.is_none() {
                    crate::model::Value::Empty
                } else {
                    match iso_to_serial(date_sys, t) {
                        Some((serial, _)) => {
                            if !values_only && formula.is_none() {
                                let has_fmt = block
                                    .styles
                                    .get(c.style_idx as usize)
                                    .is_some_and(|st| !st.num_format.trim().is_empty());
                                if !has_fmt {
                                    needs_iso_date_fmt = true;
                                }
                            }
                            crate::model::Value::Number(serial)
                        }
                        None => crate::model::Value::text(intern_cow(&c.text)),
                    }
                }
            }
            Kind::Error => {
                let t = c.text.trim();
                if t.is_empty() && formula.is_none() {
                    crate::model::Value::Empty
                } else {
                    match crate::formula::ErrKind::from_text(t) {
                        Some(ek) => crate::model::Value::Error(ek),
                        None => crate::model::Value::text(intern_cow(&c.text)),
                    }
                }
            }
        };
        if !matches!(val, crate::model::Value::Empty) || formula.is_some() {
            wb.sheet_mut(sheet_idx)
                .set(tr, tc, crate::model::Cell { value: val, formula });
        }
        if !values_only {
            if needs_iso_date_fmt {
                let sid = *default_date_sid.get_or_insert_with(|| {
                    wb.styles.intern(crate::style::CellStyle {
                        format: "yyyy-mm-dd".into(),
                        ..Default::default()
                    })
                });
                wb.sheet_mut(sheet_idx).set_style(tr, tc, sid);
            }
            let col_has_src = styled_cols.contains(&c.col);
            if c.style_idx != 0 {
                let base_id = if col_has_src && !needs_iso_date_fmt {
                    0
                } else {
                    wb.sheet(sheet_idx).style_of(tr, tc)
                };
                let resolved = *style_cache
                    .entry((base_id, c.style_idx))
                    .or_insert_with(|| {
                        let st = block.styles.get(c.style_idx as usize)?;
                        resolve_xmlss_style(&mut wb.styles, base_id, st)
                    });
                if let Some(sid) = resolved {
                    wb.sheet_mut(sheet_idx).set_style(tr, tc, sid);
                } else if col_has_src && !needs_iso_date_fmt {
                    wb.sheet_mut(sheet_idx).set_style(tr, tc, 0);
                }
            } else if c.has_explicit_style && col_has_src && !needs_iso_date_fmt {
                wb.sheet_mut(sheet_idx).set_style(tr, tc, 0);
            }
            if (c.colspan > 1 || c.rowspan > 1) && c.colspan >= 1 && c.rowspan >= 1 {
                incoming_merges.push((tr, tc, tr + c.rowspan - 1, tc + c.colspan - 1));
            }
        }
    }
    if !incoming_merges.is_empty() {
        let sh = wb.sheet_mut(sheet_idx);
        let safe_merges: Vec<(u32, u32, u32, u32)> = incoming_merges
            .into_iter()
            .filter(|&(mr1, mc1, mr2, mc2)| !sh.merges.any_overlapping_rect(mr1, mc1, mr2, mc2))
            .collect();
        if !safe_merges.is_empty() {
            sh.merge_ranges(safe_merges);
        }
    }
    Some((block.rows, block.cols))
}

/// Apply an XMLSS payload directly onto `(wb, sheet_idx)` anchored at `(r0, c0)` using
/// zero-copy `parse_sparse_borrowed`, `fast_parse_f64_bytes`, `StringPool` interning,
/// and column-ordered `Sheet::set` writes so `ColSlab` appends stay cache-local.
pub fn apply_sparse_xmlss_to_sheet(
    xml: &str,
    wb: &mut crate::model::Workbook,
    sheet_idx: usize,
    anchor: (u32, u32),
    values_only: bool,
) -> Option<(u32, u32)> {
    let block = parse_sparse_borrowed(xml, values_only)?;
    apply_borrowed_sparse_to_sheet(&block, wb, sheet_idx, anchor, values_only)
}

fn hex_rgb(s: &str) -> Option<[u8; 3]> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some([r, g, b])
}

/// XML Spreadsheet 里既有内置格式名（Fixed/Standard/Percent…）也有自定义格式串，
/// 前者要翻成 Excel 的格式代码，后者原样保留
fn normalize_num_format(f: &str) -> String {
    let t = f.trim();
    match t.to_ascii_lowercase().as_str() {
        "" | "general" | "general number" => String::new(),
        "fixed" => "0.00".into(),
        "standard" => "#,##0.00".into(),
        "percent" => "0.00%".into(),
        "scientific" => "0.00E+00".into(),
        "currency" => "¥#,##0.00".into(),
        "euro currency" => "€#,##0.00".into(),
        "short date" | "medium date" => "yyyy-mm-dd".into(),
        "long date" => "yyyy年m月d日".into(),
        "time" | "long time" => "h:mm:ss".into(),
        "short time" | "medium time" => "h:mm".into(),
        "general date" => "yyyy-mm-dd hh:mm:ss".into(),
        "yes/no" | "true/false" | "on/off" => String::new(),
        _ => t.to_string(),
    }
}

// ---------------------------------------------------------------- R1C1 → A1

/// Prepare a workbook formula for cross-workbook XML Spreadsheet (`ss:Formula`) export:
/// expand existing `[N]` links to readable workbook names and qualify local sheet references
/// with the source workbook's title so pasting into another workbook (or Excel/WPS) keeps
/// valid external references instead of broken local sheet names.
pub fn prepare_formula_for_xmlss<'a>(
    wb: &crate::model::Workbook,
    formula: &'a str,
) -> std::borrow::Cow<'a, str> {
    if !formula.as_bytes().contains(&b'!') {
        return std::borrow::Cow::Borrowed(formula);
    }
    let source_sheets: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
    let source_title = wb.title();
    let rewritten = crate::refs::rewrite_cross_workbook_qualifiers(
        formula,
        &source_sheets,
        |book| match book {
            None => {
                if !source_title.is_empty() {
                    crate::refs::CrossBookQualifierTarget::ExternalName(source_title.clone())
                } else {
                    crate::refs::CrossBookQualifierTarget::KeepOriginal
                }
            }
            Some(tok) => match crate::xlinks::resolve_book(wb, tok) {
                Some(li) => crate::refs::CrossBookQualifierTarget::ExternalName(
                    crate::xlinks::label(&wb.links[li]),
                ),
                None => crate::refs::CrossBookQualifierTarget::KeepOriginal,
            },
        },
        |unbracketed| crate::xlinks::resolve_book(wb, unbracketed).is_some(),
    );
    std::borrow::Cow::Owned(rewritten)
}

fn push_r1c1_col(out: &mut String, col1: u32, abs: bool, col0: u32) {
    use std::fmt::Write as _;
    if abs {
        let _ = write!(out, "C{col1}");
    } else if col1 - 1 == col0 {
        out.push('C');
    } else {
        let _ = write!(out, "C[{}]", col1 as i64 - 1 - col0 as i64);
    }
}

fn push_r1c1_row(out: &mut String, row1: u32, abs: bool, row0: u32) {
    use std::fmt::Write as _;
    if abs {
        let _ = write!(out, "R{row1}");
    } else if row1 - 1 == row0 {
        out.push('R');
    } else {
        let _ = write!(out, "R[{}]", row1 as i64 - 1 - row0 as i64);
    }
}

fn parse_col_letters(slice: &[u8]) -> Option<u32> {
    if slice.is_empty() || slice.len() > 3 {
        return None;
    }
    let mut col: u32 = 0;
    for &cb in slice {
        if !cb.is_ascii_alphabetic() {
            return None;
        }
        let d = u32::from(cb.to_ascii_uppercase() - b'A') + 1;
        col = col * 26 + d;
        if col > 16_384 {
            return None;
        }
    }
    Some(col)
}

fn parse_row_digits(slice: &[u8]) -> Option<u32> {
    if slice.is_empty() || slice.len() > 7 {
        return None;
    }
    let mut row: u32 = 0;
    for &rb in slice {
        if !rb.is_ascii_digit() {
            return None;
        }
        row = row.saturating_mul(10).saturating_add(u32::from(rb - b'0'));
    }
    (1..=1_048_576).contains(&row).then_some(row)
}

fn ref_end_boundary_ok(f: &str, bytes: &[u8], k: usize) -> bool {
    if k >= bytes.len() {
        true
    } else if bytes[k] < 0x80 {
        !(bytes[k].is_ascii_alphanumeric()
            || matches!(bytes[k], b'_' | b'(' | b'$' | b'!' | b'.' | b'['))
    } else {
        !f[k..].chars().next().is_some_and(char::is_alphanumeric)
    }
}

/// A1 公式 → R1C1（相对当前格）。给“复制到 Excel”的 XML Spreadsheet 用。
///
/// 只改单元格、整列和整行引用，字符串/单引号表名/方括号工作簿或结构化列名/函数名/数字原样保留；
/// `$` 决定行列是否绝对。支持 `Sheet1!A1`、`'参数 表'!A1:B2`、`'[Book.xlsx]价格表'!A:B`。
pub fn a1_to_r1c1(f: &str, row0: u32, col0: u32) -> String {
    let bytes = f.as_bytes();
    let mut out = String::with_capacity(f.len() + 8);
    let mut i = 0usize;
    let mut prev_ident = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            let end = crate::refs::quoted_end(bytes, i, b'"');
            out.push_str(&f[i..end]);
            prev_ident = false;
            i = end;
            continue;
        }
        if b == b'\'' {
            let end = crate::refs::quoted_end(bytes, i, b'\'');
            out.push_str(&f[i..end]);
            prev_ident = false;
            i = end;
            continue;
        }
        if b == b'[' {
            let start = i;
            let mut depth = 1usize;
            i += 1;
            while i < bytes.len() && depth != 0 {
                match bytes[i] {
                    b'\'' if i + 1 < bytes.len() => i += 1,
                    b'[' => depth += 1,
                    b']' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            out.push_str(&f[start..i]);
            prev_ident = false;
            continue;
        }
        if !prev_ident && (b == b'$' || b.is_ascii_alphabetic()) {
            let start = i;
            let mut j = i;
            let col_abs = bytes[j] == b'$';
            if col_abs {
                j += 1;
            }
            let letters_start = j;
            while j < bytes.len() && bytes[j].is_ascii_alphabetic() && j - letters_start < 3 {
                j += 1;
            }
            let letters_end = j;
            if letters_end > letters_start {
                let row_abs = j < bytes.len() && bytes[j] == b'$';
                let row_start = if row_abs { j + 1 } else { j };
                let mut k = row_start;
                while k < bytes.len() && bytes[k].is_ascii_digit() && k - row_start < 7 {
                    k += 1;
                }
                if k > row_start {
                    if let (Some(col), Some(row)) = (
                        parse_col_letters(&bytes[letters_start..letters_end]),
                        parse_row_digits(&bytes[row_start..k]),
                    ) && ref_end_boundary_ok(f, bytes, k)
                    {
                        push_r1c1_row(&mut out, row, row_abs, row0);
                        push_r1c1_col(&mut out, col, col_abs, col0);
                        prev_ident = true;
                        i = k;
                        continue;
                    }
                } else if !row_abs
                    && bytes.get(j) == Some(&b':')
                    && let Some(col1) = parse_col_letters(&bytes[letters_start..letters_end])
                {
                    // Whole-column range `[$]COL:[$]COL` -> `C1:C2` / `C[-1]:C`.
                    let mut m = j + 1;
                    let col2_abs = bytes.get(m) == Some(&b'$');
                    if col2_abs {
                        m += 1;
                    }
                    let l2_start = m;
                    while m < bytes.len() && bytes[m].is_ascii_alphabetic() && m - l2_start < 3 {
                        m += 1;
                    }
                    if let Some(col2) = parse_col_letters(&bytes[l2_start..m])
                        && ref_end_boundary_ok(f, bytes, m)
                    {
                        push_r1c1_col(&mut out, col1, col_abs, col0);
                        out.push(':');
                        push_r1c1_col(&mut out, col2, col2_abs, col0);
                        prev_ident = true;
                        i = m;
                        continue;
                    }
                }
            }
            // Also check `$1:$10` whole-row range starting with `$`.
            if b == b'$' {
                let r1_start = i + 1;
                let mut k = r1_start;
                while k < bytes.len() && bytes[k].is_ascii_digit() && k - r1_start < 7 {
                    k += 1;
                }
                if bytes.get(k) == Some(&b':')
                    && let Some(row1) = parse_row_digits(&bytes[r1_start..k])
                {
                    let mut m = k + 1;
                    let row2_abs = bytes.get(m) == Some(&b'$');
                    if row2_abs {
                        m += 1;
                    }
                    let r2_start = m;
                    while m < bytes.len() && bytes[m].is_ascii_digit() && m - r2_start < 7 {
                        m += 1;
                    }
                    if let Some(row2) = parse_row_digits(&bytes[r2_start..m])
                        && ref_end_boundary_ok(f, bytes, m)
                    {
                        push_r1c1_row(&mut out, row1, true, row0);
                        out.push(':');
                        push_r1c1_row(&mut out, row2, row2_abs, row0);
                        prev_ident = true;
                        i = m;
                        continue;
                    }
                }
            }
            let ch = f[start..].chars().next().unwrap();
            out.push(ch);
            prev_ident = ch.is_alphanumeric() || ch == '_' || ch == '.';
            i = start + ch.len_utf8();
            continue;
        }
        if !prev_ident && b.is_ascii_digit() {
            let r1_start = i;
            let mut k = i;
            while k < bytes.len() && bytes[k].is_ascii_digit() && k - r1_start < 7 {
                k += 1;
            }
            if bytes.get(k) == Some(&b':')
                && let Some(row1) = parse_row_digits(&bytes[r1_start..k])
            {
                let mut m = k + 1;
                let row2_abs = bytes.get(m) == Some(&b'$');
                if row2_abs {
                    m += 1;
                }
                let r2_start = m;
                while m < bytes.len() && bytes[m].is_ascii_digit() && m - r2_start < 7 {
                    m += 1;
                }
                if let Some(row2) = parse_row_digits(&bytes[r2_start..m])
                    && ref_end_boundary_ok(f, bytes, m)
                {
                    push_r1c1_row(&mut out, row1, false, row0);
                    out.push(':');
                    push_r1c1_row(&mut out, row2, row2_abs, row0);
                    prev_ident = true;
                    i = m;
                    continue;
                }
            }
        }
        if b < 0x80 {
            let ch = b as char;
            out.push(ch);
            prev_ident = ch.is_ascii_alphanumeric() || ch == '_' || ch == '.';
            i += 1;
        } else {
            let ch = f[i..].chars().next().unwrap();
            out.push(ch);
            prev_ident = ch.is_alphanumeric() || ch == '_' || ch == '.';
            i += ch.len_utf8();
        }
    }
    out
}

fn try_parse_r1c1_cell(f: &str, bytes: &[u8], i: usize) -> Option<(usize, Part, Part)> {
    if !matches!(bytes.get(i), Some(b'R' | b'r')) {
        return None;
    }
    let (rend, rpart) = parse_offset_bytes(bytes, i + 1);
    if !matches!(bytes.get(rend), Some(b'C' | b'c')) {
        return None;
    }
    let (cend, cpart) = parse_offset_bytes(bytes, rend + 1);
    if !ref_end_boundary_ok(f, bytes, cend) {
        return None;
    }
    Some((cend, rpart, cpart))
}

fn resolve_r1c1_row(r: &Part, row0: u32) -> Option<u32> {
    let row = if r.abs {
        r.n
    } else {
        i64::from(row0).checked_add(1)?.checked_add(r.n)?
    };
    (1..=1_048_576).contains(&row).then_some(row as u32)
}

fn resolve_r1c1_col(c: &Part, col0: u32) -> Option<u32> {
    let col = if c.abs {
        c.n
    } else {
        i64::from(col0).checked_add(1)?.checked_add(c.n)?
    };
    (1..=16_384).contains(&col).then_some(col as u32)
}

fn push_col_a1(out: &mut String, col1: u32, abs: bool) {
    if abs {
        out.push('$');
    }
    let mut cv = col1;
    let mut col_buf = [0u8; 4];
    let mut clen = 0usize;
    while cv > 0 {
        col_buf[clen] = b'A' + ((cv - 1) % 26) as u8;
        clen += 1;
        cv = (cv - 1) / 26;
    }
    for idx in (0..clen).rev() {
        out.push(col_buf[idx] as char);
    }
}

fn push_row_a1(out: &mut String, row1: u32, abs: bool) {
    use std::fmt::Write as _;
    if abs {
        out.push('$');
    }
    let _ = write!(out, "{row1}");
}

pub fn r1c1_to_a1(f: &str, row0: u32, col0: u32) -> String {
    convert_r1c1(f, row0, col0, true)
}

// ERP HTML and SpreadsheetML can mix R1C1 and A1. Interpret a bare C1 or
// R1 as an A1 cell there, but an explicit bracketed offset identifies an axis.
pub(crate) fn convert_r1c1(f: &str, row0: u32, col0: u32, bare_axes: bool) -> String {
    let bytes = f.as_bytes();
    let [r_is_param, c_is_param] = rc_parameter_names(f);
    let mut out = String::with_capacity(f.len() + 8);
    let mut i = 0usize;
    let mut prev_ident = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            let end = crate::refs::quoted_end(bytes, i, b'"');
            out.push_str(&f[i..end]);
            prev_ident = false;
            i = end;
            continue;
        }
        if b == b'\'' {
            let end = crate::refs::quoted_end(bytes, i, b'\'');
            out.push_str(&f[i..end]);
            prev_ident = false;
            i = end;
            continue;
        }
        if b == b'[' {
            let start = i;
            let mut depth = 1usize;
            i += 1;
            while i < bytes.len() && depth != 0 {
                match bytes[i] {
                    b'\'' if i + 1 < bytes.len() => i += 1,
                    b'[' => depth += 1,
                    b']' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            out.push_str(&f[start..i]);
            prev_ident = false;
            continue;
        }
        if !prev_ident && matches!(b, b'R' | b'r') {
            if let Some((end1, r1, c1)) = try_parse_r1c1_cell(f, bytes, i) {
                if bytes.get(end1) == Some(&b':')
                    && let Some((end2, r2, c2)) = try_parse_r1c1_cell(f, bytes, end1 + 1)
                {
                    match (
                        resolve_r1c1_row(&r1, row0),
                        resolve_r1c1_col(&c1, col0),
                        resolve_r1c1_row(&r2, row0),
                        resolve_r1c1_col(&c2, col0),
                    ) {
                        (Some(ra), Some(ca), Some(rb), Some(cb)) => {
                            push_col_a1(&mut out, ca, c1.abs);
                            push_row_a1(&mut out, ra, r1.abs);
                            out.push(':');
                            push_col_a1(&mut out, cb, c2.abs);
                            push_row_a1(&mut out, rb, r2.abs);
                        }
                        _ => out.push_str("#REF!"),
                    }
                    prev_ident = true;
                    i = end2;
                    continue;
                }
                match (resolve_r1c1_row(&r1, row0), resolve_r1c1_col(&c1, col0)) {
                    (Some(ra), Some(ca)) => {
                        push_col_a1(&mut out, ca, c1.abs);
                        push_row_a1(&mut out, ra, r1.abs);
                    }
                    _ => out.push_str("#REF!"),
                }
                prev_ident = true;
                i = end1;
                continue;
            }
            // Whole-row range `R1:R10` / `R[-1]:R`.
            let (rend1, rpart1) = parse_offset_bytes(bytes, i + 1);
            if bytes.get(rend1) == Some(&b':')
                && matches!(bytes.get(rend1 + 1), Some(b'R' | b'r'))
            {
                let (rend2, rpart2) = parse_offset_bytes(bytes, rend1 + 2);
                if !matches!(bytes.get(rend2), Some(b'C' | b'c'))
                    && (bare_axes || bytes[i..rend2].contains(&b'['))
                    && ref_end_boundary_ok(f, bytes, rend2)
                {
                    match (
                        resolve_r1c1_row(&rpart1, row0),
                        resolve_r1c1_row(&rpart2, row0),
                    ) {
                        (Some(ra), Some(rb)) => {
                            push_row_a1(&mut out, ra, rpart1.abs);
                            out.push(':');
                            push_row_a1(&mut out, rb, rpart2.abs);
                        }
                        _ => out.push_str("#REF!"),
                    }
                    prev_ident = true;
                    i = rend2;
                    continue;
                }
            }
            // Standalone whole-row reference `R1`, `R[-1]`, `R`.
            if !matches!(bytes.get(rend1), Some(b'C' | b'c' | b':'))
                && (bare_axes || bytes.get(i + 1) == Some(&b'['))
                && !(r_is_param && rend1 == i + 1)
                && ref_end_boundary_ok(f, bytes, rend1)
            {
                match resolve_r1c1_row(&rpart1, row0) {
                    Some(ra) => {
                        push_row_a1(&mut out, ra, rpart1.abs);
                        out.push(':');
                        push_row_a1(&mut out, ra, rpart1.abs);
                    }
                    None => out.push_str("#REF!"),
                }
                prev_ident = true;
                i = rend1;
                continue;
            }
        }
        if !prev_ident && matches!(b, b'C' | b'c') {
            // Whole-column range `C1:C2` / `C[-1]:C`.
            let (cend1, cpart1) = parse_offset_bytes(bytes, i + 1);
            if bytes.get(cend1) == Some(&b':')
                && matches!(bytes.get(cend1 + 1), Some(b'C' | b'c'))
            {
                let (cend2, cpart2) = parse_offset_bytes(bytes, cend1 + 2);
                if (bare_axes || bytes[i..cend2].contains(&b'[')) && ref_end_boundary_ok(f, bytes, cend2) {
                    match (
                        resolve_r1c1_col(&cpart1, col0),
                        resolve_r1c1_col(&cpart2, col0),
                    ) {
                        (Some(ca), Some(cb)) => {
                            push_col_a1(&mut out, ca, cpart1.abs);
                            out.push(':');
                            push_col_a1(&mut out, cb, cpart2.abs);
                        }
                        _ => out.push_str("#REF!"),
                    }
                    prev_ident = true;
                    i = cend2;
                    continue;
                }
            }
            // Standalone whole-column reference `C1`, `C[-1]`, `C`.
            if bytes.get(cend1) != Some(&b':')
                && (bare_axes || bytes.get(i + 1) == Some(&b'['))
                && !(c_is_param && cend1 == i + 1)
                && ref_end_boundary_ok(f, bytes, cend1)
            {
                match resolve_r1c1_col(&cpart1, col0) {
                    Some(ca) => {
                        push_col_a1(&mut out, ca, cpart1.abs);
                        out.push(':');
                        push_col_a1(&mut out, ca, cpart1.abs);
                    }
                    None => out.push_str("#REF!"),
                }
                prev_ident = true;
                i = cend1;
                continue;
            }
        }
        if b < 0x80 {
            let ch = b as char;
            out.push(ch);
            prev_ident = ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' || ch == '$';
            i += 1;
        } else {
            let ch = f[i..].chars().next().unwrap();
            out.push(ch);
            prev_ident = ch.is_alphanumeric() || ch == '_' || ch == '.';
            i += ch.len_utf8();
        }
    }
    out
}

/// Whether `LET` or `LAMBDA` declares a parameter named `r` / `c` in this formula. A bare `R` or
/// `C` is then that parameter, as in `LAMBDA(r,c,r*c)`, and not the current row or column.
fn rc_parameter_names(f: &str) -> [bool; 2] {
    let bytes = f.as_bytes();
    let mut found = [false; 2];
    // One entry per open `(` or `{`: the call kind (for `LET`/`LAMBDA`) and current argument index.
    let mut calls: Vec<(Option<bool>, usize)> = Vec::new();
    let (mut i, mut arg_start) = (0usize, 0usize);
    while i < bytes.len() {
        match bytes[i] {
            q @ (b'"' | b'\'') => {
                i = crate::refs::quoted_end(bytes, i, q);
                continue;
            }
            b'[' => {
                let mut depth = 1usize;
                i += 1;
                while i < bytes.len() && depth != 0 {
                    match bytes[i] {
                        b'\'' if i + 1 < bytes.len() => i += 1,
                        b'[' => depth += 1,
                        b']' => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
                continue;
            }
            b'(' => {
                let name_end = bytes[..i]
                    .iter()
                    .rposition(|b| !b.is_ascii_whitespace())
                    .map_or(0, |p| p + 1);
                let name_start = bytes[..name_end]
                    .iter()
                    .rposition(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.')))
                    .map_or(0, |p| p + 1);
                let name = &f[name_start..name_end];
                let name = name.rsplit('.').next().unwrap_or(name);
                let kind = if name.eq_ignore_ascii_case("LAMBDA") {
                    Some(true)
                } else if name.eq_ignore_ascii_case("LET") {
                    Some(false)
                } else {
                    None
                };
                calls.push((kind, 0));
                arg_start = i + 1;
            }
            b'{' => {
                calls.push((None, 0));
                arg_start = i + 1;
            }
            b')' | b'}' => {
                calls.pop();
            }
            b',' => {
                if let Some((kind, index)) = calls.last_mut() {
                    // Every LAMBDA argument but the last is a parameter; LET alternates name, value.
                    if kind.is_some_and(|lambda| lambda || *index % 2 == 0) {
                        match f.get(arg_start..i).map(str::trim) {
                            Some("r" | "R") => found[0] = true,
                            Some("c" | "C") => found[1] = true,
                            _ => {}
                        }
                    }
                    *index += 1;
                }
                arg_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    found
}

/// R/C 后面的偏移：`[±n]` 相对、`n` 绝对、什么都没有就是相对 0
#[derive(Debug, Clone, Copy)]
struct Part {
    abs: bool,
    n: i64,
}

fn parse_offset_bytes(bytes: &[u8], i: usize) -> (usize, Part) {
    let mut j = i;
    if j < bytes.len() && bytes[j] == b'[' {
        let mut k = j + 1;
        let mut sign = 1i64;
        if k < bytes.len() && (bytes[k] == b'-' || bytes[k] == b'+') {
            if bytes[k] == b'-' {
                sign = -1;
            }
            k += 1;
        }
        let start = k;
        let mut acc = 0i64;
        while k < bytes.len() && bytes[k].is_ascii_digit() {
            acc = acc.saturating_mul(10).saturating_add(i64::from(bytes[k] - b'0'));
            k += 1;
        }
        if k > start && k < bytes.len() && bytes[k] == b']' {
            return (k + 1, Part { abs: false, n: acc.saturating_mul(sign) });
        }
        return (j, Part { abs: false, n: 0 });
    }
    let start = j;
    let mut acc = 0i64;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        acc = acc.saturating_mul(10).saturating_add(i64::from(bytes[j] - b'0'));
        j += 1;
    }
    if j > start {
        return (j, Part { abs: true, n: acc });
    }
    (i, Part { abs: false, n: 0 })
}

#[cfg(test)]
mod m5p2d_row_spans;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_relative_and_absolute() {
        // B1（row0=0,col0=1）
        assert_eq!(r1c1_to_a1("=RC[-1]+R[1]C[-1]", 0, 1), "=A1+A2");
        // B2
        assert_eq!(r1c1_to_a1("=R[-1]C[-1]*10", 1, 1), "=A1*10");
        // 绝对
        assert_eq!(r1c1_to_a1("=R1C1+R2C3", 5, 5), "=$A$1+$C$2");
        // 混合
        assert_eq!(r1c1_to_a1("=R3C[-1]", 0, 2), "=B$3");
    }

    #[test]
    fn keeps_strings_and_functions() {
        assert_eq!(r1c1_to_a1("=\"R2C3\"&RC[-1]", 0, 1), "=\"R2C3\"&A1");
        assert_eq!(r1c1_to_a1("=ROUND(RC[-1],2)", 0, 3), "=ROUND(C1,2)");
        assert_eq!(r1c1_to_a1("=SUM(R[-1]C:R[1]C)", 2, 2), "=SUM(C2:C4)");
    }

    #[test]
    fn parses_real_clipboard_sample() {
        let xml = r##"<?xml version="1.0"?>
<?mso-application progid="Excel.Sheet"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
 xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <Styles>
  <Style ss:ID="Default" ss:Name="Normal"><Font ss:FontName="等线" ss:Size="11" ss:Color="#000000"/></Style>
  <Style ss:ID="s63"><Font ss:FontName="等线" ss:Size="11" ss:Color="#000000" ss:Bold="1"/><Interior ss:Color="#FFFF00" ss:Pattern="Solid"/></Style>
 </Styles>
 <Worksheet ss:Name="Sheet1">
  <Table ss:ExpandedColumnCount="2" ss:ExpandedRowCount="2">
   <Row>
    <Cell ss:StyleID="s63"><Data ss:Type="Number">1</Data></Cell>
    <Cell ss:StyleID="s63" ss:Formula="=RC[-1]+R[1]C[-1]"><Data ss:Type="Number">3</Data></Cell>
   </Row>
   <Row>
    <Cell ss:StyleID="s63"><Data ss:Type="Number">2</Data></Cell>
    <Cell ss:StyleID="s63" ss:Formula="=R[-1]C[-1]*10"><Data ss:Type="Number">10</Data></Cell>
   </Row>
  </Table>
 </Worksheet>
</Workbook>"##;
        let b = parse(xml);
        assert_eq!(b.rows.len(), 2);
        assert_eq!(b.rows[0].len(), 2);
        assert_eq!(b.rows[0][1].formula.as_deref(), Some("=A1+A2"));
        assert_eq!(b.rows[0][1].text, "3");
        assert_eq!(b.rows[1][1].formula.as_deref(), Some("=A1*10"));
        assert_eq!(b.rows[0][0].style.bold, true);
        assert_eq!(b.rows[0][0].style.fill, Some([255, 255, 0]));
        assert_eq!(b.rows[0][0].style.font, "等线");
        assert_eq!(b.rows[0][0].style.size, 11.0);
        // 内置格式名要翻成格式代码
        assert_eq!(normalize_num_format("Fixed"), "0.00");
        assert_eq!(normalize_num_format("General"), "");
        assert_eq!(normalize_num_format("#,##0"), "#,##0");
    }

    #[test]
    fn parses_merges_and_text() {
        let xml = r##"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet><Table>
<Row><Cell ss:MergeAcross="1" ss:MergeDown="1"><Data ss:Type="String">合计</Data></Cell><Cell ss:Index="4"><Data ss:Type="Boolean">1</Data></Cell></Row>
</Table></Worksheet></Workbook>"##;
        let b = parse(xml);
        assert_eq!(b.rows[0][0].colspan, 2);
        assert_eq!(b.rows[0][0].rowspan, 2);
        assert_eq!(b.rows[0][0].kind, Kind::Text);
        assert_eq!(b.rows[0][0].text, "合计");
        assert_eq!(b.rows[0].len(), 3, "合并格占两列，D 列之前只补 C 列空格");
        assert_eq!(b.rows[0][2].kind, Kind::Bool);
    }

    #[test]
    fn keeps_char_refs_in_cell_text() {
        let xml = r##"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet><Table>
<Row><Cell><Data ss:Type="String">第一行&#10;第二行 &amp; 结束</Data></Cell></Row>
</Table></Worksheet></Workbook>"##;
        let b = parse(xml);
        assert_eq!(b.rows[0][0].text, "第一行\n第二行 & 结束");
    }

    #[test]
    fn sparse_indices_are_exact_or_the_whole_block_is_rejected() {
        let xml = |table: &str, rows: &str| format!(
            "<Workbook xmlns:ss='urn:schemas-microsoft-com:office:spreadsheet'><Worksheet><Table {table}>{rows}</Table></Worksheet></Workbook>"
        );
        let row = "<Row ss:Index='20001'><Cell ss:Index='3' ss:Formula='=RC[-1]'/></Row>";
        let block = parse(&xml("", row));
        assert_eq!(block.rows.len(), 20001);
        assert_eq!(block.rows[20000][2].formula.as_deref(), Some("=B20001"));
        assert!(parse(&xml("ss:ExpandedRowCount='1048576' ss:ExpandedColumnCount='3'", row)).is_empty());
        for bad in ["<Row ss:Index='1048576'><Cell/></Row>", "<Row><Cell ss:Index='16385'/></Row>",
            "<Row><Cell ss:MergeDown='4294967295'/></Row>", "<Row ss:Index='0'/>"] {
            assert!(parse(&xml("", &format!("<Row><Cell/></Row>{bad}"))).is_empty(), "{bad}");
        }
    }

    #[test]
    fn a1_formula_converts_to_relative_r1c1() {
        assert_eq!(a1_to_r1c1("=B1*2", 1, 1), "=R[-1]C*2");
        assert_eq!(a1_to_r1c1("=SUM(A1:A4)", 3, 0), "=SUM(R[-3]C:RC)");
        assert_eq!(a1_to_r1c1("=$A$1+C2", 0, 1), "=R1C1+R[1]C[1]");
        assert_eq!(a1_to_r1c1("=Sheet1!A1", 0, 0), "=Sheet1!RC");
        assert_eq!(a1_to_r1c1("='参数 表'!B2", 0, 0), "='参数 表'!R[1]C[1]");
        // 字符串里的 A1 不动；A1:B2 两个端点都转
        assert_eq!(a1_to_r1c1("=\"A1\"&A1", 0, 0), "=\"A1\"&RC");
        assert_eq!(a1_to_r1c1("=A1:B2", 0, 0), "=RC:R[1]C[1]");
        // Whole-column, whole-row, bracketed book names, and single-quoted RC sheet names
        assert_eq!(
            a1_to_r1c1("=VLOOKUP(A50,'[A1.xlsx]价格表'!A:B,2,0)", 49, 1),
            "=VLOOKUP(RC[-1],'[A1.xlsx]价格表'!C[-1]:C,2,0)"
        );
        assert_eq!(
            a1_to_r1c1("=VLOOKUP(A50,[A1.xlsx]价格表!$A:$B,2,0)", 49, 1),
            "=VLOOKUP(RC[-1],[A1.xlsx]价格表!C1:C2,2,0)"
        );
        assert_eq!(a1_to_r1c1("=SUM(1:10,$2:$5)", 4, 0), "=SUM(R[-4]:R[5],R2:R5)");
        assert_eq!(
            r1c1_to_a1("=VLOOKUP(RC[-1],'[RC.xlsx]RC表'!C1:C2,2,0)", 1, 1),
            "=VLOOKUP(A2,'[RC.xlsx]RC表'!$A:$B,2,0)"
        );
        assert_eq!(
            r1c1_to_a1("=VLOOKUP(RC[-1],'[Book.xlsx]价格表'!C[-1]:C,2,0)", 1, 1),
            "=VLOOKUP(A2,'[Book.xlsx]价格表'!A:B,2,0)"
        );
        assert_eq!(
            r1c1_to_a1("=SUM(R[-1]:R[1],R1:R10)", 2, 0),
            "=SUM(2:4,$1:$10)"
        );
        assert_eq!(
            r1c1_to_a1("=VLOOKUP(RC[-1],价格表!R[-48]C[-1]:R[50]C,2,0)", 1, 1),
            "=VLOOKUP(A2,价格表!#REF!,2,0)"
        );
        assert_eq!(
            r1c1_to_a1("=SEARCH(\"R1C1\",RC[-1])+PRICE(RC[-1])", 0, 1),
            "=SEARCH(\"R1C1\",A1)+PRICE(A1)"
        );
    }

    #[test]
    fn parse_sparse_handles_full_columns_and_million_cell_sparse_blocks() {
        let mut wb = crate::model::Workbook::new_blank();
        let bold = wb.styles.intern(crate::style::CellStyle {
            bold: true,
            fill: Some([255, 255, 0]),
            ..Default::default()
        });
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, crate::model::Cell {
            value: crate::model::Value::Number(10.0),
            formula: None,
        });
        sh.set_style(0, 0, bold);
        sh.set(900_000, 1, crate::model::Cell {
            value: crate::model::Value::Number(20.0),
            formula: Some("=A$1*2".into()),
        });
        let xml = sparse_column_xmlss(&wb, 0, (0, 0, 1_048_575, 2)).unwrap();
        // Dense `parse` still rejects >500k extent per existing contract
        assert!(parse(&xml).is_empty());
        // Sparse `parse_sparse` parses full-column XMLSS without dense allocation
        let sp = parse_sparse(&xml).expect("parse_sparse should accept 1,048,576-row full columns");
        assert_eq!(sp.rows, 1_048_576);
        assert_eq!(sp.cols, 3);
        assert!(sp.full_columns);
        assert_eq!(sp.cells.len(), 2);
        assert_eq!((sp.cells[0].row, sp.cells[0].col), (0, 0));
        assert!(sp.styles[sp.cells[0].style_idx as usize].bold);
        assert_eq!((sp.cells[1].row, sp.cells[1].col), (900_000, 1));
        assert_eq!(sp.cells[1].r1c1_formula.as_deref(), Some("=R1C[-1]*2"));

        // Invalid / backward / out-of-bounds indices are still strictly rejected
        for bad in [
            "<Workbook xmlns:ss='urn:schemas-microsoft-com:office:spreadsheet'><Worksheet><Table><Row ss:Index='1048577'><Cell/></Row></Table></Worksheet></Workbook>",
            "<Workbook xmlns:ss='urn:schemas-microsoft-com:office:spreadsheet'><Worksheet><Table><Row><Cell ss:Index='16385'/></Row></Table></Worksheet></Workbook>",
            "<Workbook xmlns:ss='urn:schemas-microsoft-com:office:spreadsheet'><Worksheet><Table><Row ss:Index='5'><Cell/></Row><Row ss:Index='3'><Cell/></Row></Table></Worksheet></Workbook>",
        ] {
            assert!(parse_sparse(bad).is_none(), "should reject {bad}");
        }
    }

    #[test]
    fn borrowed_sparse_values_only_and_column_grouped_apply() {
        let xml = r##"<?xml version="1.0"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
 xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <Styles>
  <Style ss:ID="Default" ss:Name="Normal"/>
  <Style ss:ID="s1"><Font ss:Bold="1"/><Interior ss:Color="#00FF00" ss:Pattern="Solid"/></Style>
 </Styles>
 <Worksheet ss:Name="Sheet1">
  <Table ss:ExpandedColumnCount="2" ss:ExpandedRowCount="2">
   <Row>
    <Cell ss:StyleID="s1" ss:MergeAcross="1"><Data ss:Type="String">标题</Data></Cell>
   </Row>
   <Row>
    <Cell ss:StyleID="s1"><Data ss:Type="Number">12.5</Data></Cell>
    <Cell ss:StyleID="s1" ss:Formula="=RC[-1]*2"><Data ss:Type="Number">25</Data></Cell>
   </Row>
  </Table>
 </Worksheet>
</Workbook>"##;

        let borrowed = parse_sparse_borrowed(xml, false).unwrap();
        assert!(matches!(borrowed.cells[0].text, std::borrow::Cow::Borrowed("标题")));
        assert!(matches!(borrowed.cells[1].text, std::borrow::Cow::Borrowed("12.5")));

        // Full apply (formulas + styles + merges + default font/size preservation)
        let mut wb_full = crate::model::Workbook::new_blank();
        assert_eq!(apply_sparse_xmlss_to_sheet(xml, &mut wb_full, 0, (2, 3), false), Some((2, 2)));
        assert_eq!(wb_full.sheets[0].value(2, 3), crate::model::Value::Text("标题".into()));
        assert_eq!(wb_full.sheets[0].merges, vec![(2, 3, 2, 4)]);
        let s33 = wb_full.styles.get(wb_full.sheets[0].style_of(3, 3));
        assert!(s33.bold);
        assert!((s33.size - 11.0).abs() < 0.01, "must keep default 11pt font size, got {}", s33.size);
        assert_eq!(s33.fill, Some([0, 255, 0]));
        assert_eq!(
            wb_full.sheets[0].get(3, 4).unwrap().formula.as_deref(),
            Some("=D4*2")
        );

        // Values-only apply & parse_sparse_ext (skips styles, formulas, and merges)
        let sparse_vo = parse_sparse_ext(xml, true).unwrap();
        assert_eq!(sparse_vo.styles.len(), 1);
        assert!(sparse_vo.cells.iter().all(|c| c.r1c1_formula.is_none() && c.style_idx == 0));

        let mut wb_val = crate::model::Workbook::new_blank();
        assert_eq!(apply_sparse_xmlss_to_sheet(xml, &mut wb_val, 0, (2, 3), true), Some((2, 2)));
        assert_eq!(wb_val.sheets[0].value(3, 3), crate::model::Value::Number(12.5));
        assert_eq!(wb_val.sheets[0].value(3, 4), crate::model::Value::Number(25.0));
        assert!(wb_val.sheets[0].get(3, 4).unwrap().formula.is_none());
        assert_eq!(wb_val.sheets[0].style_of(3, 3), 0);
        assert!(wb_val.sheets[0].merges.is_empty());
    }

    #[test]
    fn sparse_xmlss_preserves_column_styles_and_default_overrides() {
        let xml = r##"<?xml version="1.0"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
 xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <Styles>
  <Style ss:ID="Default" ss:Name="Normal"/>
  <Style ss:ID="sc1"><Font ss:Bold="1"/><Interior ss:Color="#FFF2CC" ss:Pattern="Solid"/></Style>
 </Styles>
 <Worksheet ss:Name="Sheet1">
  <Table ss:ExpandedColumnCount="3" ss:ExpandedRowCount="50">
   <Column ss:Index="2" ss:StyleID="sc1"/>
   <Row ss:Index="1"><Cell ss:Index="2"><Data ss:Type="String">Top</Data></Cell></Row>
   <Row ss:Index="25"><Cell ss:Index="2" ss:StyleID="Default"><Data ss:Type="String">Cleared</Data></Cell></Row>
  </Table>
 </Worksheet>
</Workbook>"##;

        let sparse = parse_sparse(xml).unwrap();
        assert_eq!(sparse.col_styles.len(), 1);
        assert_eq!(sparse.col_styles[0].0, 1);
        assert_eq!(sparse.cells.len(), 2);
        assert_eq!(sparse.cells[1].style_idx, 0);
        assert!(sparse.cells[1].has_explicit_style);

        let borrowed = parse_sparse_borrowed(xml, false).unwrap();
        assert_eq!(borrowed.col_styles, sparse.col_styles);
        assert_eq!(borrowed.cells[1].style_idx, 0);
        assert!(borrowed.cells[1].has_explicit_style);

        let dense = parse(xml);
        assert_eq!(dense.rows.len(), 50);
        assert_eq!(dense.rows[0][1].style.fill, Some([255, 242, 204]));
        assert_eq!(dense.rows[10][1].style.fill, Some([255, 242, 204]));
        assert_eq!(dense.rows[24][1].style.fill, None);

        let mut wb = crate::model::Workbook::new_blank();
        assert_eq!(apply_sparse_xmlss_to_sheet(xml, &mut wb, 0, (1, 1), false), Some((50, 3)));
        assert_eq!(wb.styles.get(wb.sheets[0].style_of(11, 2)).fill, Some([255, 242, 204]));
        assert_eq!(wb.styles.get(wb.sheets[0].style_of(25, 2)).fill, None);
        assert_eq!(wb.sheets[0].style_of(51, 2), 0);
    }

    #[test]
    fn h8_hex_rgb_rejects_six_byte_non_ascii_without_panicking() {
        assert_eq!(hex_rgb("黑色"), None);
        assert_eq!(hex_rgb("#红色"), None);
        assert_eq!(hex_rgb("#自动"), None);
        assert_eq!(hex_rgb("#GGGGGG"), None);
        assert_eq!(hex_rgb("#1a2B3c"), Some([0x1a, 0x2b, 0x3c]));

        let xml = r##"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
<Styles><Style ss:ID="s1">
  <Font ss:Color="黑色" ss:Bold="1"/>
  <Interior ss:Pattern="Solid" ss:Color="#红色"/>
</Style></Styles>
<Worksheet><Table><Row><Cell ss:StyleID="s1"><Data ss:Type="Number">1</Data></Cell></Row></Table></Worksheet>
</Workbook>"##;
        let dense = parse(xml);
        assert_eq!(dense.rows.len(), 1);
        assert!(dense.rows[0][0].style.bold);
        assert_eq!(dense.rows[0][0].style.color, None);
        assert_eq!(dense.rows[0][0].style.fill, None);
        let sparse = parse_sparse(xml).unwrap();
        assert_eq!(sparse.styles[sparse.cells[0].style_idx as usize].color, None);
    }

    #[test]
    fn h9_m10_r1c1_single_whole_row_col_overflow_and_zero_index() {
        // Standalone whole-column references (H9)
        assert_eq!(r1c1_to_a1("=SUM(C1)", 0, 1), "=SUM($A:$A)");
        assert_eq!(r1c1_to_a1("=SUM(C[-1])", 0, 1), "=SUM(A:A)");
        assert_eq!(r1c1_to_a1("=SUM(C)", 0, 1), "=SUM(B:B)");
        assert_eq!(r1c1_to_a1("=SUM(C[2])", 0, 1), "=SUM(D:D)");
        assert_eq!(r1c1_to_a1("=SUM(Sheet1!C1)", 0, 2), "=SUM(Sheet1!$A:$A)");
        assert_eq!(r1c1_to_a1("=SUM(C[-5])", 0, 1), "=SUM(#REF!)");
        assert_eq!(r1c1_to_a1("=SUM(C16385)", 0, 1), "=SUM(#REF!)");

        // Standalone whole-row references (H9)
        assert_eq!(r1c1_to_a1("=SUM(R1)", 3, 0), "=SUM($1:$1)");
        assert_eq!(r1c1_to_a1("=SUM(R[-1])", 3, 0), "=SUM(3:3)");
        assert_eq!(r1c1_to_a1("=SUM(R)", 3, 0), "=SUM(4:4)");
        assert_eq!(r1c1_to_a1("=SUM('表 1'!R[1])", 3, 0), "=SUM('表 1'!5:5)");
        assert_eq!(r1c1_to_a1("=SUM(R[-10])", 3, 0), "=SUM(#REF!)");
        assert_eq!(r1c1_to_a1("=SUM(R1048577)", 3, 0), "=SUM(#REF!)");

        // Non-R1C1 constructs (structured table ref, sheet name, function, A1 $) must stay intact
        assert_eq!(r1c1_to_a1("=SUM(C[Amount])", 0, 1), "=SUM(C[Amount])");
        assert_eq!(r1c1_to_a1("=SUM(R[Total])", 0, 1), "=SUM(R[Total])");
        assert_eq!(r1c1_to_a1("=C!A1+R!B2", 0, 1), "=C!A1+R!B2");
        assert_eq!(r1c1_to_a1("=ROWS(C1)+COLUMNS(R1)", 0, 1), "=ROWS($A:$A)+COLUMNS($1:$1)");

        // M10: i64 overflow and zero absolute indices yield #REF! without panicking
        assert_eq!(r1c1_to_a1("=R[9223372036854775807]C", 0, 0), "=#REF!");
        assert_eq!(r1c1_to_a1("=RC[9223372036854775807]", 0, 0), "=#REF!");
        assert_eq!(r1c1_to_a1("=R[-9223372036854775807]C", 5, 5), "=#REF!");
        assert_eq!(r1c1_to_a1("=R0C1", 0, 0), "=#REF!");
        assert_eq!(r1c1_to_a1("=R1C0", 0, 0), "=#REF!");
        assert_eq!(r1c1_to_a1("=SUM(R0)", 0, 0), "=SUM(#REF!)");
        assert_eq!(r1c1_to_a1("=SUM(C0)", 0, 0), "=SUM(#REF!)");
    }

    #[test]
    fn h10_comment_data_never_overwrites_cell_value_in_dense_or_sparse() {
        // Include an XML comment in <Table> so parse_sparse exercises quick-xml fallback too!
        let xml = r##"<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
 xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <Worksheet ss:Name="S1"><Table>
  <!-- force quick-xml fallback in parse_sparse -->
  <Row>
   <Cell><Data ss:Type="Number">100</Data><Comment ss:Author="A"><ss:Data>Note text</ss:Data></Comment></Cell>
   <Cell><Comment ss:Author="B"><ss:Data>Only comment</ss:Data></Comment></Cell>
   <Cell><Comment ss:Author="C"><ss:Data>Before</ss:Data></Comment><Data ss:Type="String">Real</Data></Cell>
  </Row>
 </Table></Worksheet>
</Workbook>"##;
        let dense = parse(xml);
        assert_eq!(dense.rows.len(), 1);
        assert_eq!(dense.rows[0].len(), 3);
        assert_eq!(dense.rows[0][0].text, "100");
        assert_eq!(dense.rows[0][0].kind, Kind::Number);
        assert_eq!(dense.rows[0][1].text, "");
        assert_eq!(dense.rows[0][2].text, "Real");
        assert_eq!(dense.rows[0][2].kind, Kind::Text);

        let sparse = parse_sparse(xml).unwrap();
        assert_eq!(sparse.cells.len(), 2, "comment-only cell must not produce value cell");
        assert_eq!((sparse.cells[0].col, sparse.cells[0].text.as_str()), (0, "100"));
        assert_eq!((sparse.cells[1].col, sparse.cells[1].text.as_str()), (2, "Real"));

        let borrowed = parse_sparse_borrowed(xml, false).unwrap();
        assert_eq!(borrowed.cells.len(), 2);
        assert_eq!(borrowed.cells[0].text.as_ref(), "100");
        assert_eq!(borrowed.cells[1].text.as_ref(), "Real");
    }

    #[test]
    fn h11_truncated_xmlss_rejected_by_all_parsers() {
        let cases = [
            // Truncated right after </Row> before </Table>
            r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet><Table ss:ExpandedRowCount="1000" ss:ExpandedColumnCount="2"><Row><Cell><Data ss:Type="Number">1</Data></Cell></Row>"#,
            // Truncated mid-row before </Row>
            r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet><Table><Row><Cell><Data ss:Type="Number">1</Data></Cell>"#,
            // Truncated mid-cell before </Cell>
            r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet><Table><Row><Cell><Data ss:Type="Number">1</Data>"#,
            // Missing </Table> before </Worksheet>
            r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet><Table><Row><Cell><Data ss:Type="Number">1</Data></Cell></Row></Worksheet></Workbook>"#,
            // Missing Workbook/Worksheet wrapper
            r#"<Table><Row><Cell><Data ss:Type="Number">1</Data></Cell></Row></Table>"#,
        ];
        for xml in cases {
            assert!(parse(xml).is_empty(), "dense parse must reject truncated/incomplete: {xml}");
            assert!(parse_sparse(xml).is_none(), "parse_sparse must reject truncated/incomplete: {xml}");
            assert!(
                parse_sparse_borrowed(xml, false).is_none(),
                "parse_sparse_borrowed must reject truncated/incomplete: {xml}"
            );
            assert!(
                parse_sparse_borrowed(xml, true).is_none(),
                "parse_sparse_borrowed(values_only) must reject truncated/incomplete: {xml}"
            );
        }
    }

    #[test]
    fn m9_serial_to_iso_d1900_time_only_roundtrips_cleanly() {
        let iso0 = serial_to_iso(crate::model::DateSystem::D1900, 0.0).unwrap();
        assert_eq!(iso0, "1899-12-31T00:00:00.000");
        assert_eq!(
            iso_to_serial(crate::model::DateSystem::D1900, &iso0),
            Some((0.0, (1899, 12, 31)))
        );

        let iso_half = serial_to_iso(crate::model::DateSystem::D1900, 0.5).unwrap();
        assert_eq!(iso_half, "1899-12-31T12:00:00.000");
        let (rt, ymd) = iso_to_serial(crate::model::DateSystem::D1900, &iso_half).unwrap();
        assert_eq!(ymd, (1899, 12, 31));
        assert!((rt - 0.5).abs() < 1e-9);

        // Rounding up across midnight from 0.999999999 moves to 1900-01-01
        assert_eq!(
            serial_to_iso(crate::model::DateSystem::D1900, 0.999_999_999).as_deref(),
            Some("1900-01-01T00:00:00.000")
        );
        // D1904 day 0 stays 1904-01-01
        assert_eq!(
            serial_to_iso(crate::model::DateSystem::D1904, 0.5).as_deref(),
            Some("1904-01-01T12:00:00.000")
        );
    }

    #[test]
    fn m11_dense_parse_handles_mergedown_mergeacross_and_col_row_styles() {
        let xml = r##"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
<Styles>
  <Style ss:ID="sColB"><Interior ss:Pattern="Solid" ss:Color="#112233"/></Style>
  <Style ss:ID="sColD"><Interior ss:Pattern="Solid" ss:Color="#445566"/></Style>
  <Style ss:ID="sRow"><Font ss:Italic="1"/></Style>
</Styles>
<Worksheet><Table ss:ExpandedColumnCount="4" ss:ExpandedRowCount="3">
  <Column ss:Index="2" ss:StyleID="sColB"/>
  <Column ss:Index="4" ss:StyleID="sColD"/>
  <Row>
    <Cell ss:MergeAcross="1" ss:MergeDown="1"><Data ss:Type="String">AB</Data></Cell>
    <Cell><Data ss:Type="String">C1</Data></Cell>
  </Row>
  <Row>
    <Cell ss:Index="3"><Data ss:Type="String">C2</Data></Cell>
  </Row>
  <Row ss:StyleID="sRow">
    <Cell ss:Index="2"><Data ss:Type="String">B3</Data></Cell>
  </Row>
</Table></Worksheet>
</Workbook>"##;
        let b = parse(xml);
        assert_eq!(b.rows.len(), 3);
        // Row 0: [AB(cs=2,rs=2,fill=None), C1(fill=None), trailing D1(fill=#445566)]
        assert_eq!(b.rows[0].len(), 3);
        assert_eq!(b.rows[0][0].text, "AB");
        assert_eq!((b.rows[0][0].colspan, b.rows[0][0].rowspan), (2, 2));
        assert_eq!(b.rows[0][1].text, "C1");
        assert_eq!(b.rows[0][1].style.fill, None, "C1 at logical col 2 must NOT get col B style");
        assert_eq!(b.rows[0][2].style.fill, Some([0x44, 0x55, 0x66]));

        // Row 1: cols 0..=1 covered by MergeDown -> NO blank fillers before C2!
        assert_eq!(b.rows[1].len(), 2);
        assert_eq!(b.rows[1][0].text, "C2");
        assert_eq!(b.rows[1][0].style.fill, None);
        assert_eq!(b.rows[1][1].style.fill, Some([0x44, 0x55, 0x66]));

        // Row 2: row style applies to cells without explicit StyleID and trailing cells
        assert_eq!(b.rows[2].len(), 4);
        assert!(b.rows[2][0].style.italic);
        assert_eq!(b.rows[2][1].text, "B3");
        assert!(b.rows[2][1].style.italic);
        assert!(b.rows[2][3].style.italic);
    }

    #[test]
    fn m12_cdata_inside_data_is_preserved_in_all_parsers() {
        let xml = r##"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
<Worksheet><Table>
  <Row>
    <Cell><Data ss:Type="String"><![CDATA[A < B && C > D]]></Data></Cell>
    <Cell><Data ss:Type="String">prefix<![CDATA[&raw]]>suffix</Data></Cell>
  </Row>
</Table></Worksheet>
</Workbook>"##;
        let dense = parse(xml);
        assert_eq!(dense.rows[0][0].text, "A < B && C > D");
        assert_eq!(dense.rows[0][1].text, "prefix&rawsuffix");

        let sparse = parse_sparse(xml).unwrap();
        assert_eq!(sparse.cells[0].text, "A < B && C > D");
        assert_eq!(sparse.cells[1].text, "prefix&rawsuffix");

        let borrowed = parse_sparse_borrowed(xml, false).unwrap();
        assert_eq!(borrowed.cells[0].text.as_ref(), "A < B && C > D");
        assert_eq!(borrowed.cells[1].text.as_ref(), "prefix&rawsuffix");
    }

    #[test]
    fn m14_normalize_num_format_covers_builtin_xmlss_names() {
        assert_eq!(normalize_num_format("Long Time"), "h:mm:ss");
        assert_eq!(normalize_num_format("Medium Time"), "h:mm");
        assert_eq!(normalize_num_format("General Date"), "yyyy-mm-dd hh:mm:ss");
        assert_eq!(normalize_num_format("General Number"), "");
        assert_eq!(normalize_num_format("Yes/No"), "");
        assert_eq!(normalize_num_format("True/False"), "");
        assert_eq!(normalize_num_format("On/Off"), "");
        assert_eq!(normalize_num_format("Euro Currency"), "€#,##0.00");
    }

    #[test]
    fn m15_style_guards_non_finite_size_and_diagonal_only_borders() {
        let xml = r##"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
<Styles>
  <Style ss:ID="sInf"><Font ss:Size="inf"/></Style>
  <Style ss:ID="sHuge"><Font ss:Size="999"/></Style>
  <Style ss:ID="sDiag">
    <Borders>
      <Border ss:Position="DiagonalLeft" ss:LineStyle="Continuous" ss:Weight="1" ss:Color="#FF0000"/>
      <Border ss:Position="DiagonalRight" ss:LineStyle="Continuous" ss:Weight="1" ss:Color="#00FF00"/>
    </Borders>
  </Style>
</Styles>
<Worksheet><Table>
  <Row>
    <Cell ss:StyleID="sInf"><Data ss:Type="Number">1</Data></Cell>
    <Cell ss:StyleID="sHuge"><Data ss:Type="Number">2</Data></Cell>
    <Cell ss:StyleID="sDiag"><Data ss:Type="Number">3</Data></Cell>
  </Row>
</Table></Worksheet>
</Workbook>"##;
        let dense = parse(xml);
        assert_eq!(dense.rows[0][0].style.size, 0.0);
        assert_eq!(dense.rows[0][1].style.size, 0.0);
        assert_eq!(dense.rows[0][2].style.border, None);
        assert_eq!(dense.rows[0][2].style.borders, [None; 4]);

        let sparse = parse_sparse(xml).unwrap();
        for c in &sparse.cells {
            let st = &sparse.styles[c.style_idx as usize];
            assert_eq!(st.size, 0.0);
            assert_eq!(st.border, None);
            assert_eq!(st.borders, [None; 4]);
        }
    }

    #[test]
    fn l8_apply_borrowed_sparse_applies_full_style_filters_nan_and_guards_merges() {
        let xml = r##"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
<Styles>
  <Style ss:ID="sFull">
    <Alignment ss:Horizontal="Right" ss:Vertical="Top" ss:WrapText="1"/>
    <Borders>
      <Border ss:Position="Top" ss:LineStyle="Continuous" ss:Weight="1" ss:Color="#FF0000"/>
      <Border ss:Position="Left" ss:LineStyle="Continuous" ss:Weight="1" ss:Color="#0000FF"/>
    </Borders>
    <Font ss:StrikeThrough="1"/>
  </Style>
</Styles>
<Worksheet><Table ss:ExpandedColumnCount="3" ss:ExpandedRowCount="2">
  <Row>
    <Cell ss:StyleID="sFull" ss:MergeAcross="1"><Data ss:Type="Number">NaN</Data></Cell>
    <Cell><Data ss:Type="Number">inf</Data></Cell>
  </Row>
  <Row>
    <Cell ss:MergeAcross="1"><Data ss:Type="Number">1,inf</Data></Cell>
    <Cell><Data ss:Type="Number">42.5</Data></Cell>
  </Row>
</Table></Worksheet>
</Workbook>"##;
        let mut wb = crate::model::Workbook::new_blank();
        // Existing merge (0, 1, 0, 2) overlaps incoming (0, 0, 0, 1) -> incoming must be skipped!
        wb.sheets[0].merge_range(0, 1, 0, 2);
        assert_eq!(
            apply_sparse_xmlss_to_sheet(xml, &mut wb, 0, (0, 0), false),
            Some((2, 3))
        );
        let sh = &wb.sheets[0];
        let st = wb.styles.get(sh.style_of(0, 0));
        assert!(st.strikethrough);
        assert_eq!(st.valign, 1, "XMLSS Top(2) must map to CellStyle Top(1)");
        assert!(st.wrap);
        assert_eq!(st.border[2].style, 1); // Top
        assert_eq!(st.border[2].color, [255, 0, 0]);
        assert_eq!(st.border[0].style, 1); // Left
        assert_eq!(st.border[0].color, [0, 0, 255]);
        assert_eq!(st.border[1].style, 0); // Right untouched
        assert_eq!(st.border[3].style, 0); // Bottom untouched

        // Non-finite numeric strings must NEVER become Value::Number(NaN/inf)
        assert_eq!(sh.value(0, 0), crate::model::Value::Text("NaN".into()));
        assert_eq!(sh.value(0, 2), crate::model::Value::Text("inf".into()));
        assert_eq!(sh.value(1, 0), crate::model::Value::Text("1,inf".into()));
        assert_eq!(sh.value(1, 2), crate::model::Value::Number(42.5));

        // Existing merge (0,1,0,2) preserved, overlapping (0,0,0,1) skipped, non-overlapping (1,0,1,1) added
        assert_eq!(sh.merges.as_slice(), &[(0, 1, 0, 2), (1, 0, 1, 1)]);
    }

    #[test]
    fn l9_style_parent_inheritance_and_cycle_guard_across_all_parsers() {
        let xml = r##"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
<Styles>
  <Style ss:ID="sChild" ss:Parent="sBase">
    <Font ss:Italic="1"/>
    <Borders>
      <Border ss:Position="Bottom" ss:LineStyle="Continuous" ss:Weight="1" ss:Color="#00FF00"/>
    </Borders>
  </Style>
  <Style ss:ID="sBase">
    <Font ss:FontName="微软雅黑" ss:Size="12" ss:Bold="1" ss:Color="#FF0000"/>
    <Interior ss:Pattern="Solid" ss:Color="#FFFF00"/>
    <NumberFormat ss:Format="Fixed"/>
    <Alignment ss:Horizontal="Right" ss:Vertical="Top" ss:WrapText="1"/>
    <Borders>
      <Border ss:Position="Top" ss:LineStyle="Continuous" ss:Weight="1" ss:Color="#0000FF"/>
    </Borders>
  </Style>
  <Style ss:ID="sAlias" ss:Parent="sChild"/>
  <Style ss:ID="sCycA" ss:Parent="sCycB"><Font ss:Bold="1"/></Style>
  <Style ss:ID="sCycB" ss:Parent="sCycA"><Font ss:Italic="1"/></Style>
</Styles>
<Worksheet><Table>
  <Row>
    <Cell ss:StyleID="sChild"><Data ss:Type="Number">1</Data></Cell>
    <Cell ss:StyleID="sAlias"><Data ss:Type="Number">2</Data></Cell>
    <Cell ss:StyleID="sCycA"><Data ss:Type="Number">3</Data></Cell>
  </Row>
</Table></Worksheet>
</Workbook>"##;

        let check_child = |st: &Style| {
            assert!(st.bold, "inherited bold");
            assert!(st.italic, "child italic");
            assert_eq!(st.font, "微软雅黑");
            assert_eq!(st.size, 12.0);
            assert_eq!(st.color, Some([255, 0, 0]));
            assert_eq!(st.fill, Some([255, 255, 0]));
            assert_eq!(st.num_format, "0.00");
            assert_eq!(st.halign, 3);
            assert_eq!(st.valign, 2);
            assert!(st.wrap);
            assert_eq!(st.borders[0], Some([0, 0, 255]));
            assert_eq!(st.borders[1], Some([0, 255, 0]));
        };

        let dense = parse(xml);
        check_child(&dense.rows[0][0].style);
        check_child(&dense.rows[0][1].style);
        assert!(dense.rows[0][2].style.bold);

        let sparse = parse_sparse(xml).unwrap();
        check_child(&sparse.styles[sparse.cells[0].style_idx as usize]);
        check_child(&sparse.styles[sparse.cells[1].style_idx as usize]);
        assert!(sparse.styles[sparse.cells[2].style_idx as usize].bold);

        let borrowed = parse_sparse_borrowed(xml, false).unwrap();
        check_child(&borrowed.styles[borrowed.cells[0].style_idx as usize]);
        check_child(&borrowed.styles[borrowed.cells[1].style_idx as usize]);
        assert!(borrowed.styles[borrowed.cells[2].style_idx as usize].bold);
    }

    #[test]
    fn bare_style_elements_reset_what_the_parent_style_set() {
        let xml = r##"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Styles>
<Style ss:ID="s16"><Borders><Border ss:Position="Top" ss:LineStyle="Continuous" ss:Weight="1"/></Borders>
<Font ss:Bold="1"/><Interior ss:Color="#FFFF00" ss:Pattern="Solid"/><NumberFormat ss:Format="#,##0.00"/></Style>
<Style ss:ID="s63" ss:Parent="s16"><Borders/><Interior/><NumberFormat/></Style>
</Styles><Worksheet><Table><Row><Cell ss:StyleID="s63"><Data ss:Type="Number">1234</Data></Cell></Row></Table></Worksheet></Workbook>"##;
        let check = |st: &Style| {
            assert!(st.bold, "what the child does not mention is still inherited");
            assert_eq!((st.fill, st.border, st.borders), (None, None, [None; 4]));
            assert_eq!(st.num_format, "");
        };
        check(&parse(xml).rows[0][0].style);
        let sparse = parse_sparse(xml).unwrap();
        check(&sparse.styles[sparse.cells[0].style_idx as usize]);
        let borrowed = parse_sparse_borrowed(xml, false).unwrap();
        check(&borrowed.styles[borrowed.cells[0].style_idx as usize]);
    }

    #[test]
    fn lambda_and_let_parameters_named_r_and_c_are_not_whole_rows_and_columns() {
        for f in [
            "=MAKEARRAY(2,3,LAMBDA(r,c,r*c))",
            "=BYROW(A1:B2,LAMBDA(r,SUM(r)))",
            "=LET(r,2,c,COUNT(r),r+c)",
            "=_xlfn.LET( R ,2,R*2)",
        ] {
            let back = r1c1_to_a1(&a1_to_r1c1(f, 4, 0), 4, 0);
            assert_eq!(back, f);
        }
        // References next to such parameters, and undeclared bare letters, still convert.
        assert_eq!(r1c1_to_a1("=LAMBDA(r,r*R1*C[-1])(R)", 4, 1), "=LAMBDA(r,r*$1:$1*A:A)(R)");
        assert_eq!(r1c1_to_a1("=SUM(R)+SUM(C)", 4, 1), "=SUM(5:5)+SUM(B:B)");
        assert_eq!(r1c1_to_a1("=LET(x,R,c,1,c+x)", 4, 1), "=LET(x,5:5,c,1,c+x)");
        assert_eq!(r1c1_to_a1("=IF(R,C,1)", 4, 1), "=IF(5:5,B:B,1)");
    }

    #[test]
    fn l10_fast_comment_skipper_handles_gt_in_attrs_xml_comments_and_cdata() {
        // Case 1: `>` and `/>` inside quoted attributes inside <Comment> (stays on fast path!)
        let xml_attr_gt = r##"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
<Worksheet><Table>
  <Row>
    <Cell><Data ss:Type="Number">7</Data><Comment ss:Author="x>y"><ss:Data><Font html:Face="a>b" html:Title='c/>d'>note</Font></ss:Data></Comment></Cell>
    <Cell><Data ss:Type="String">next</Data></Cell>
  </Row>
</Table></Worksheet>
</Workbook>"##;
        let sp1 = parse_sparse(xml_attr_gt).unwrap();
        assert_eq!(sp1.cells.len(), 2);
        assert_eq!(sp1.cells[0].text, "7");
        assert_eq!(sp1.cells[1].text, "next");
        let b1 = parse_sparse_borrowed(xml_attr_gt, false).unwrap();
        assert_eq!(b1.cells.len(), 2);
        assert_eq!(b1.cells[0].text.as_ref(), "7");
        assert_eq!(b1.cells[1].text.as_ref(), "next");

        // Case 2: XML comment and CDATA containing fake `</Comment>` inside <Comment> (falls back cleanly!)
        let xml_cdata_comment = r##"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
<Worksheet><Table>
  <Row>
    <Cell><Data ss:Type="Number">42</Data><Comment><ss:Data><!-- </Comment><Data ss:Type="String">spoof</Data> --><![CDATA[</Comment>]]></ss:Data></Comment></Cell>
    <Cell><Data ss:Type="String">after</Data></Cell>
  </Row>
</Table></Worksheet>
</Workbook>"##;
        let sp2 = parse_sparse(xml_cdata_comment).unwrap();
        assert_eq!(sp2.cells.len(), 2);
        assert_eq!(sp2.cells[0].text, "42");
        assert_eq!(sp2.cells[1].text, "after");
        let b2 = parse_sparse_borrowed(xml_cdata_comment, false).unwrap();
        assert_eq!(b2.cells.len(), 2);
        assert_eq!(b2.cells[0].text.as_ref(), "42");
        assert_eq!(b2.cells[1].text.as_ref(), "after");
    }

    #[test]
    fn calendar_values_survive_borrowed_owned_and_fallback_without_format_transfer() {
        use crate::{Value, Workbook, model::DateSystem};
        for fallback in ["", "<!--force the owned parser-->"] {
            let xml = format!(
                r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"
             xmlns:x="urn:schemas-microsoft-com:office:excel"><x:ExcelWorkbook><x:Date1904/></x:ExcelWorkbook>
             <Styles><Style ss:ID="dt"><NumberFormat ss:Format="yyyy-mm-dd"/></Style>
              <Style ss:ID="child" ss:Parent="dt"><Font ss:Bold="1"/></Style>
              <Style ss:ID="gen" ss:Parent="dt"><NumberFormat/></Style>
              <Style ss:ID="tm"><NumberFormat ss:Format="[h]:mm"/></Style></Styles>
             <Worksheet><Table>{fallback}
              <Column ss:Index="2" ss:StyleID="dt" ss:Span="1"/>
              <Row>
               <Cell ss:StyleID="child" ss:Formula="=RC[2]"><Data ss:Type="Number">43830.25</Data></Cell>
               <Cell><Data ss:Type="Number">43830.25</Data></Cell>
               <Cell ss:StyleID="gen"><Data ss:Type="Number">43830.25</Data></Cell>
               <Cell ss:StyleID="tm"><Data ss:Type="Number">1.25</Data></Cell>
               <Cell ss:StyleID="dt"><Data ss:Type="DateTime">2024-01-01T06:00:00.000</Data></Cell>
              </Row></Table></Worksheet></Workbook>"#
            );
            let b = parse_sparse_borrowed(&xml, true).unwrap();
            let o = parse_sparse_ext(&xml, true).unwrap();
            assert!(b.date1904 && o.date1904);
            assert!(b.col_styles.is_empty() && o.col_styles.is_empty());
            assert_eq!((b.styles.len(), o.styles.len()), (1, 1));
            assert_eq!(b.cells.len(), 5);
            assert_eq!(o.cells.len(), 5);
            for (i, want) in [true, true, false, false, false].into_iter().enumerate() {
                let (bc, oc) = (&b.cells[i], &o.cells[i]);
                assert_eq!(bc.calendar_number, want);
                assert_eq!(oc.calendar_number, want);
                assert_eq!(bc.style_idx, 0);
                assert_eq!(oc.style_idx, 0);
                assert!(!bc.has_explicit_style && !oc.has_explicit_style);
                assert!(bc.r1c1_formula.is_none() && oc.r1c1_formula.is_none());
            }
            for (epoch, n) in [(DateSystem::D1900, 45292.25), (DateSystem::D1904, 43830.25)] {
                let mut w = Workbook::new_blank();
                w.date_system = epoch;
                let id = w.styles.intern(crate::style::CellStyle {
                    format: "0.000".into(),
                    ..Default::default()
                });
                w.sheet_mut(0).set_style(1, 0, id);
                assert_eq!(
                    apply_borrowed_sparse_to_sheet(&b, &mut w, 0, (1, 0), true),
                    Some((1, 5))
                );
                for (c, want) in [n, n, 43830.25, 1.25, n].into_iter().enumerate() {
                    assert_eq!(w.sheet(0).value(1, c as u32), Value::Number(want));
                    assert!(w.sheet(0).formula_of(1, c as u32).is_none());
                }
                assert_eq!(w.sheet(0).style_of(1, 0), id);
                assert_eq!(w.sheet(0).style_of(1, 1), 0);
            }
        }
    }
}
