//! A1 reference picking, highlighting and absolute/relative editing.

use super::byte_index_of_char;
use crate::{debug_flags, parse_a1_ref};
use eframe::egui;
use sheetcore::{cell_name, col_label};
use std::collections::HashMap;

#[cfg(test)]
/// 拖动扩区域时的引用文本：跨表带 `表名!`，同表就是 `A1:B2`
pub(crate) fn pick_range_label(sheet: Option<&str>, a: (u32, u32), b: (u32, u32)) -> String {
    let prefix = sheet.map(sheet_ref_name);
    pick_qualified_range_label(prefix.as_deref(), false, a, b)
}

/// 通用点选区域引用格式化：`prefix` 为已格式化的表/跨工作簿限定符（不含 `!`），`abs` 为真时使用绝对坐标。
pub(crate) fn pick_qualified_range_label(
    prefix: Option<&str>,
    abs: bool,
    a: (u32, u32),
    b: (u32, u32),
) -> String {
    // 单格不写 A1:A1（Excel 也只写 A1）
    let core = if a == b {
        if abs {
            abs_cell_name(a.0, a.1)
        } else {
            cell_name(a.0, a.1)
        }
    } else if abs {
        abs_range_label(a, b)
    } else {
        range_label(a, b)
    };
    match prefix {
        Some(p) => format!("{p}!{core}"),
        None => core,
    }
}

#[cfg(test)]
/// 拖动/Shift 点选列标或行号时的引用文本：同表 `B:D` / `2:5`，跨表 `Sheet2!B:D` / `'Sheet 2'!2:5`。
pub(crate) fn pick_header_label(sheet: Option<&str>, is_col: bool, a: u32, b: u32) -> String {
    let prefix = sheet.map(sheet_ref_name);
    pick_qualified_header_label(prefix.as_deref(), false, is_col, a, b)
}

/// 通用点选整列/整行引用格式化：`prefix` 为已格式化的表/跨工作簿限定符（不含 `!`），`abs` 为真时使用绝对坐标。
pub(crate) fn pick_qualified_header_label(
    prefix: Option<&str>,
    abs: bool,
    is_col: bool,
    a: u32,
    b: u32,
) -> String {
    let (lo, hi) = (a.min(b), a.max(b));
    let core = if is_col {
        if abs {
            format!("${}:${}", col_label(lo), col_label(hi))
        } else {
            format!("{}:{}", col_label(lo), col_label(hi))
        }
    } else if abs {
        format!("${}:${}", lo + 1, hi + 1)
    } else {
        format!("{}:{}", lo + 1, hi + 1)
    };
    match prefix {
        Some(p) => format!("{p}!{core}"),
        None => core,
    }
}

/// 选区 → 「A1」、「A1:B2」、「A:C」或「2:5」（向导拾取用）
pub(crate) fn wiz_range_label(a: (u32, u32), b: (u32, u32)) -> String {
    wiz_range_label_with_abs(a, b, false)
}

/// 向导拾取选区格式化，支持跨工作簿拾取时自动生成绝对坐标（`$A$1` / `$A$1:$B$2` / `$A:$C` / `$2:$5`）。
pub(crate) fn wiz_range_label_with_abs(a: (u32, u32), b: (u32, u32), abs: bool) -> String {
    let (r1, c1) = (a.0.min(b.0), a.1.min(b.1));
    let (r2, c2) = (a.0.max(b.0), a.1.max(b.1));
    if r1 == 0 && r2 == 1_048_575 && !(c1 == 0 && c2 == 16_383) {
        return if abs {
            format!("${}:${}", col_label(c1), col_label(c2))
        } else {
            format!("{}:{}", col_label(c1), col_label(c2))
        };
    }
    if c1 == 0 && c2 == 16_383 && !(r1 == 0 && r2 == 1_048_575) {
        return if abs {
            format!("${}:${}", r1 + 1, r2 + 1)
        } else {
            format!("{}:{}", r1 + 1, r2 + 1)
        };
    }
    let head = if abs {
        abs_cell_name(r1, c1)
    } else {
        sheetcore::model::cell_name(r1, c1)
    };
    if (r1, c1) == (r2, c2) {
        head
    } else {
        let tail = if abs {
            abs_cell_name(r2, c2)
        } else {
            sheetcore::model::cell_name(r2, c2)
        };
        format!("{head}:{tail}")
    }
}

/// 校验 Excel A1 合法列/行范围（列 `A..=XFD` 即 `1..=16_384`，行 `1..=1_048_576` 且不能以 `0` 开头）。
#[inline]
fn valid_a1_col_row(col_bytes: &[u8], row_bytes: &[u8]) -> bool {
    if !(1..=3).contains(&col_bytes.len())
        || row_bytes.is_empty()
        || row_bytes.len() > 7
        || row_bytes[0] == b'0'
    {
        return false;
    }
    let mut col = 0u32;
    for &b in col_bytes {
        if !b.is_ascii_alphabetic() {
            return false;
        }
        col = col * 26 + (b.to_ascii_uppercase() - b'A') as u32 + 1;
    }
    if col == 0 || col > 16_384 {
        return false;
    }
    let mut row = 0u32;
    for &b in row_bytes {
        if !b.is_ascii_digit() {
            return false;
        }
        row = row * 10 + (b - b'0') as u32;
    }
    (1..=1_048_576).contains(&row)
}

/// 解析合法 A1 单元格引用（含可选 `$`），返回 `(col_abs, col_str, row_abs, row_str)`。
fn parse_a1_parts(tok: &str) -> Option<(bool, &str, bool, &str)> {
    let bytes = tok.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut i = 0usize;
    let col_abs = bytes[i] == b'$';
    if col_abs {
        i += 1;
    }
    let cs = i;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    let ce = i;
    let row_abs = i < bytes.len() && bytes[i] == b'$';
    if row_abs {
        i += 1;
    }
    let ds = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i != bytes.len() || !valid_a1_col_row(&bytes[cs..ce], &bytes[ds..i]) {
        return None;
    }
    Some((col_abs, &tok[cs..ce], row_abs, &tok[ds..i]))
}

/// UI-11.3：A1 引用判定（列 `A..=XFD`、行 `1..=1_048_576`，$ 可选）。
pub(super) fn is_a1_ref(s: &str) -> bool {
    parse_a1_parts(s).is_some()
}

/// 引用或 `A1:B2` / `A:C` / `1:5` 范围，可带 `Sheet!` / `'My Sheet'!` 前缀。
fn looks_like_ref(tok: &str) -> bool {
    let tail = match tok.rfind('!') {
        Some(i) => &tok[i + 1..],
        None => tok,
    };
    if axis_pair(tail).is_some() {
        return true;
    }
    let parts: Vec<&str> = tail.split(':').collect();
    !parts.is_empty() && parts.len() <= 2 && parts.iter().all(|p| is_a1_ref(p))
}

/// 从 `pos` 起解析一个 A1 引用（含可选 `$`），返回结束的字符下标。
fn a1_end(chars: &[char], pos: usize) -> Option<usize> {
    let mut i = pos;
    if i < chars.len() && chars[i] == '$' {
        i += 1;
    }
    let cs = i;
    while i < chars.len() && chars[i].is_ascii_alphabetic() {
        i += 1;
    }
    let ce = i;
    if !(1..=3).contains(&(ce - cs)) {
        return None;
    }
    if i < chars.len() && chars[i] == '$' {
        i += 1;
    }
    let ds = i;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    if i == ds || i - ds > 7 || chars[ds] == '0' {
        return None;
    }
    let mut col_buf = [0u8; 3];
    for (idx, &ch) in chars[cs..ce].iter().enumerate() {
        col_buf[idx] = ch as u8;
    }
    let mut row_buf = [0u8; 7];
    for (idx, &ch) in chars[ds..i].iter().enumerate() {
        row_buf[idx] = ch as u8;
    }
    if !valid_a1_col_row(&col_buf[..ce - cs], &row_buf[..i - ds]) {
        return None;
    }
    Some(i)
}

#[inline]
fn is_unquoted_sheet_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(ch, '_' | '.')
        || (ch > '\u{7f}' && sheetcore::formula::is_unicode_ident_continue(ch))
}

/// 从 `i` 起解析「[可选表名!]引用[:引用]」，返回结束下标与原文。
fn parse_ref_token(chars: &[char], i: usize) -> Option<(usize, String)> {
    let mut j = i;
    if i < chars.len() && chars[i] == '\'' {
        let mut k = i + 1;
        while k < chars.len() && chars[k] != '\'' {
            k += 1;
        }
        if k >= chars.len() {
            return None;
        }
        j = k + 1;
        if j >= chars.len() || chars[j] != '!' {
            return None;
        }
    } else {
        let mut k = j;
        while k < chars.len() && is_unquoted_sheet_char(chars[k]) {
            k += 1;
        }
        if k > i && k < chars.len() && chars[k] == '!' {
            j = k;
        }
    }
    if j != i {
        if j >= chars.len() || chars[j] != '!' {
            return None;
        }
        j += 1;
    }
    let mut end = a1_end(chars, j)?;
    if end < chars.len() && chars[end] == ':' {
        if let Some(e2) = a1_end(chars, end + 1) {
            end = e2;
        }
    }
    Some((end, chars[i..end].iter().collect()))
}

/// Whole-column and whole-row A1 ranges, including independent absolute markers.
fn axis_pair(tail: &str) -> Option<(bool,u32,u32)> {
    let (a,b) = tail.split_once(':')?;
    let (a,b) = (a.trim_start_matches('$'),b.trim_start_matches('$'));
    if !a.is_empty() && !b.is_empty() && [a,b].iter().all(|s| s.len()<=3 && s.bytes().all(|c|c.is_ascii_alphabetic())) {
        let (_,a) = parse_a1_ref(&format!("{a}1"))?;
        let (_,b) = parse_a1_ref(&format!("{b}1"))?;
        return (a<16_384 && b<16_384).then_some((true,a,b));
    }
    if [a,b].iter().any(|s|s.starts_with('0') || !s.bytes().all(|c|c.is_ascii_digit())) { return None; }
    let (a,b) = (a.parse::<u32>().ok()?.checked_sub(1)?, b.parse::<u32>().ok()?.checked_sub(1)?);
    (a<1_048_576 && b<1_048_576).then_some((false,a,b))
}

const MAX_REF_ROW: u32 = 1_048_575;
const MAX_REF_COL: u32 = 16_383;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReferenceDragMode {
    Resize {
        fixed: (u32, u32),
    },
    Move {
        origin_rect: (u32, u32, u32, u32),
        start_cell: (u32, u32),
        nudge_bits: (u32, u32),
    },
}

/// One reference occurrence owns the drag until release. Byte offsets are safe even
/// following a non-ASCII sheet name. Resizing keeps the opposite corner fixed; moving
/// shifts the whole reference while keeping its size, sheet prefix, order, and `$` locks.
#[derive(Clone)]
pub(crate) struct ReferenceResize {
    pub span: std::ops::Range<usize>,
    token: String,
    last_label: Option<String>,
    mode: ReferenceDragMode,
    reversed: (bool, bool),
    pub press: egui::Pos2,
    committed: bool,
}

impl ReferenceResize {
    fn parse_reversed(token: &str) -> (bool, bool) {
        let tail = token.rsplit('!').next().unwrap();
        axis_pair(tail)
            .map(|(cols, a, b)| (!cols && a > b, cols && a > b))
            .or_else(|| {
                tail.split_once(':').and_then(|(a, b)| {
                    let a = parse_a1_ref(&a.replace('$', ""))?;
                    let b = parse_a1_ref(&b.replace('$', ""))?;
                    Some((a.0 > b.0, a.1 > b.1))
                })
            })
            .unwrap_or_default()
    }

    pub fn new(
        buf: &str,
        span: std::ops::Range<usize>,
        fixed: (u32, u32),
        press: egui::Pos2,
    ) -> Self {
        let token = buf[span.clone()].to_owned();
        let reversed = Self::parse_reversed(&token);
        Self {
            span,
            token,
            last_label: None,
            mode: ReferenceDragMode::Resize { fixed },
            reversed,
            press,
            committed: false,
        }
    }

    pub fn new_move(
        buf: &str,
        span: std::ops::Range<usize>,
        origin_rect: (u32, u32, u32, u32),
        raw_start_cell: (u32, u32),
        press: egui::Pos2,
        nudge: egui::Vec2,
    ) -> Self {
        let token = buf[span.clone()].to_owned();
        let reversed = Self::parse_reversed(&token);
        let (r1, c1, r2, c2) = (
            origin_rect.0.min(origin_rect.2).min(MAX_REF_ROW),
            origin_rect.1.min(origin_rect.3).min(MAX_REF_COL),
            origin_rect.0.max(origin_rect.2).min(MAX_REF_ROW),
            origin_rect.1.max(origin_rect.3).min(MAX_REF_COL),
        );
        let start_cell = (raw_start_cell.0.clamp(r1, r2), raw_start_cell.1.clamp(c1, c2));
        Self {
            span,
            token,
            last_label: None,
            mode: ReferenceDragMode::Move {
                origin_rect: (r1, c1, r2, c2),
                start_cell,
                nudge_bits: (nudge.x.to_bits(), nudge.y.to_bits()),
            },
            reversed,
            press,
            committed: false,
        }
    }

    pub fn is_move(&self) -> bool {
        matches!(self.mode, ReferenceDragMode::Move { .. })
    }

    /// 拖拽公式引用角柄缩放时返回当前覆盖的闭区间 `(r1, c1, r2, c2)`（平移模式返回 `None`）。
    pub fn resize_rect(&self, point: (u32, u32)) -> Option<(u32, u32, u32, u32)> {
        let ReferenceDragMode::Resize { fixed } = self.mode else {
            return None;
        };
        let point = (point.0.min(MAX_REF_ROW), point.1.min(MAX_REF_COL));
        let tail = self.token.rsplit('!').next().unwrap_or(&self.token);
        match axis_pair(tail) {
            Some((true, _, _)) => Some((0, fixed.1.min(point.1), MAX_REF_ROW, fixed.1.max(point.1))),
            Some((false, _, _)) => Some((fixed.0.min(point.0), 0, fixed.0.max(point.0), MAX_REF_COL)),
            None => Some((
                fixed.0.min(point.0),
                fixed.1.min(point.1),
                fixed.0.max(point.0),
                fixed.1.max(point.1),
            )),
        }
    }

    pub fn should_update(&mut self, pointer: egui::Pos2) -> bool {
        if !self.committed && pointer.distance(self.press) >= 3.0 {
            self.committed = true;
        }
        self.committed
    }

    pub fn effective_pos(&self, pointer: egui::Pos2) -> egui::Pos2 {
        match self.mode {
            ReferenceDragMode::Resize { .. } => pointer,
            ReferenceDragMode::Move { nudge_bits, .. } => {
                pointer + egui::vec2(f32::from_bits(nudge_bits.0), f32::from_bits(nudge_bits.1))
            }
        }
    }

    pub fn still_matches(&self, buf: &str) -> bool {
        buf.get(self.span.clone()) == Some(self.last_label.as_deref().unwrap_or(&self.token))
    }

    /// F4 targets the dragged occurrence. Keep the byte range and the next move's
    /// lock mask in sync with the editor's character-based selection.
    pub fn cycle_locks(&mut self, buf: &mut String) -> Option<usize> {
        if !self.still_matches(buf) {
            return None;
        }
        let span = (buf[..self.span.start].chars().count(), buf[..self.span.end].chars().count());
        let (_, caret) = cycle_formula_ref_span(buf, span)?;
        self.span.end = byte_index_of_char(buf, caret);
        self.token = buf[self.span.clone()].to_owned();
        self.last_label = None;
        Some(caret)
    }

    pub fn update(&mut self, buf: &mut String, point: (u32, u32)) -> usize {
        let point = (point.0.min(MAX_REF_ROW), point.1.min(MAX_REF_COL));
        let prefix = self.token.rfind('!').map_or(0, |i| i + 1);
        let tail = &self.token[prefix..];
        let (a, b) = tail.split_once(':').unwrap_or((tail, tail));
        let axis = axis_pair(tail);
        let (mut top, mut bottom, mut left, mut right, is_range) = match self.mode {
            ReferenceDragMode::Resize { fixed } => (
                fixed.0.min(point.0),
                fixed.0.max(point.0),
                fixed.1.min(point.1),
                fixed.1.max(point.1),
                point != fixed || tail.contains(':'),
            ),
            ReferenceDragMode::Move {
                origin_rect: (r1, c1, r2, c2),
                start_cell,
                ..
            } => {
                let dr = point.0 as i64 - start_cell.0 as i64;
                let dc = point.1 as i64 - start_cell.1 as i64;
                let h = r2 - r1;
                let w = c2 - c1;
                let (nr1, nr2, nc1, nc2) = match axis {
                    Some((true, _, _)) => {
                        let nc1 = (c1 as i64 + dc).clamp(0, (MAX_REF_COL - w) as i64) as u32;
                        (0, MAX_REF_ROW, nc1, nc1 + w)
                    }
                    Some((false, _, _)) => {
                        let nr1 = (r1 as i64 + dr).clamp(0, (MAX_REF_ROW - h) as i64) as u32;
                        (nr1, nr1 + h, 0, MAX_REF_COL)
                    }
                    None => {
                        let nr1 = (r1 as i64 + dr).clamp(0, (MAX_REF_ROW - h) as i64) as u32;
                        let nc1 = (c1 as i64 + dc).clamp(0, (MAX_REF_COL - w) as i64) as u32;
                        (nr1, nr1 + h, nc1, nc1 + w)
                    }
                };
                (nr1, nr2, nc1, nc2, (nr1, nc1) != (nr2, nc2) || tail.contains(':'))
            }
        };
        if self.reversed.0 {
            std::mem::swap(&mut top, &mut bottom);
        }
        if self.reversed.1 {
            std::mem::swap(&mut left, &mut right);
        }
        let endpoint = |mask: &str, row, col| {
            if let Some((columns, _, _)) = axis {
                let lock = if mask.starts_with('$') { "$" } else { "" };
                return if columns {
                    format!("{lock}{}", col_label(col))
                } else {
                    format!("{lock}{}", row + 1u32)
                };
            }
            let col_lock = if mask.starts_with('$') { "$" } else { "" };
            let row_lock = if mask.trim_start_matches('$').contains('$') {
                "$"
            } else {
                ""
            };
            format!("{col_lock}{}{row_lock}{}", col_label(col), row + 1u32)
        };
        let mut label = format!("{}{}", &self.token[..prefix], endpoint(a, top, left));
        if is_range {
            label.push(':');
            label.push_str(&endpoint(b, bottom, right));
        }
        buf.replace_range(self.span.clone(), &label);
        self.span.end = self.span.start + label.len();
        self.last_label = Some(label);
        buf[..self.span.end].chars().count()
    }
}

#[test]
fn reference_drag_cycles_unicode_occurrence_and_rejects_stale_offsets() {
    let mut buf = "=宽度+'价 格'!C3:D4+1".to_owned();
    let start = buf.find('\'').unwrap();
    let end = buf.rfind('+').unwrap();
    let mut drag = ReferenceResize::new(&buf, start..end, (2, 2), egui::Pos2::ZERO);
    drag.update(&mut buf, (9, 4));
    let caret = drag.cycle_locks(&mut buf).unwrap();
    assert_eq!(buf, "=宽度+'价 格'!$C$3:$E$10+1");
    assert_eq!(caret, buf.chars().count() - 2);
    drag.update(&mut buf, (7, 5));
    assert_eq!(buf, "=宽度+'价 格'!$C$3:$F$8+1");
    buf.replace_range(1..1, "形状+");
    assert!(!drag.still_matches(&buf));
    assert_eq!(drag.cycle_locks(&mut buf), None);
    assert_eq!(buf, "=形状+宽度+'价 格'!$C$3:$F$8+1");
}

/// Excel R1C1 风格标识符检测：`R`/`C`/`RC`/`R1`/`C1`/`R1C`/`RC1`/`R1C1`（大小写不敏感）。
fn is_r1c1_like_sheet_name(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() {
        return false;
    }
    let mut i = 0usize;
    if b[i].eq_ignore_ascii_case(&b'R') {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == b.len() {
            return true;
        }
        if b[i].eq_ignore_ascii_case(&b'C') {
            i += 1;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            return i == b.len();
        }
        return false;
    }
    if b[i].eq_ignore_ascii_case(&b'C') {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        return i == b.len();
    }
    false
}

/// UI-11.3：点选单元格建立引用 —— 光标左侧若是引用/正在输入的引用就整段替换，
/// 否则在光标处插入。返回新缓冲与新光标（字符下标）。Excel 同款行为。
/// 工作表名在引用里的写法：名字含空格、标点、以数字/点开头、或形如 A1/R1C1/布尔值时要加单引号（Excel 规则）。
pub(crate) fn sheet_ref_name(name: &str) -> String {
    let plain = !name.is_empty()
        && name.chars().next().is_some_and(|c| {
            c.is_ascii_alphabetic()
                || c == '_'
                || (c > '\u{7f}' && sheetcore::formula::is_unicode_ident_start(c))
        })
        && name.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || c == '_'
                || c == '.'
                || (c > '\u{7f}' && sheetcore::formula::is_unicode_ident_continue(c))
        })
        && !name.eq_ignore_ascii_case("TRUE")
        && !name.eq_ignore_ascii_case("FALSE")
        && sheetcore::formula::parse_a1(name).is_none()
        && !is_r1c1_like_sheet_name(name);
    if plain {
        name.to_string()
    } else {
        format!("'{}'", name.replace('\'', "''"))
    }
}

/// 跨工作簿限定名：`[货柜跟踪表.xlsx]Sheet1` 或 `'[货柜 跟踪表.xlsx]Sheet 1'`。
/// 任一部分含空格、标点/特殊字符，或表名以数字/点开头、形如 A1/R1C1/布尔值时统一加单引号。
pub(crate) fn external_sheet_ref_name(book: &str, sheet: &str) -> String {
    let book_plain = !book.is_empty()
        && !book.chars().all(|c| c.is_ascii_digit())
        && book
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.'));
    let sheet_plain = !sheet.is_empty()
        && sheet
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
        && sheet
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.'))
        && !sheet.eq_ignore_ascii_case("TRUE")
        && !sheet.eq_ignore_ascii_case("FALSE")
        && sheetcore::formula::parse_a1(sheet).is_none()
        && !is_r1c1_like_sheet_name(sheet);
    if book_plain && sheet_plain {
        format!("[{book}]{sheet}")
    } else {
        format!(
            "'[{}]{}'",
            book.replace('\'', "''"),
            sheet.replace('\'', "''")
        )
    }
}

fn preceding_ref_start(chars: &[char], caret: usize) -> usize {
    // 1) 先向左扫描尾部引用本体（A1 / $A$1:$B$2 / A:A / $A:$C / 1:5）
    let mut ref_start = caret;
    while ref_start > 0 {
        let ch = chars[ref_start - 1];
        if ch.is_ascii_alphanumeric() || matches!(ch, '$' | ':') {
            ref_start -= 1;
        } else {
            break;
        }
    }
    let tail: String = chars[ref_start..caret].iter().collect();
    if looks_like_ref(&tail) {
        if ref_start > 0 && chars[ref_start - 1] == '!' {
            let bang = ref_start - 1;
            if bang > 0 && chars[bang - 1] == '\'' {
                // 带单引号工作表名（含跨工作簿 `'[Book.xlsx]Sheet 1'!`、空格、标点与 `''` 转义），向前回溯到开引号
                let mut p = bang - 1;
                let mut opened = None;
                while p > 0 {
                    p -= 1;
                    if chars[p] == '\'' {
                        if p > 0 && chars[p - 1] == '\'' {
                            p -= 1;
                        } else {
                            opened = Some(p);
                            break;
                        }
                    }
                }
                opened.unwrap_or(caret)
            } else {
                // 无引号工作表名（或 `[工作簿]工作表!`）
                let mut p = bang;
                while p > 0 && is_unquoted_sheet_char(chars[p - 1]) {
                    p -= 1;
                }
                if p < bang && p > 0 && chars[p - 1] == ']' {
                    let mut q = p - 1;
                    let mut found = None;
                    while q > 0 {
                        q -= 1;
                        if chars[q] == '[' {
                            if q == 0
                                || !(chars[q - 1].is_alphanumeric()
                                    || matches!(chars[q - 1], '_' | '.'))
                            {
                                found = Some(q);
                            }
                            break;
                        }
                    }
                    found.unwrap_or(caret)
                } else if p < bang
                    && (p == 0 || !matches!(chars[p - 1], '\'' | ']'))
                {
                    p
                } else {
                    caret
                }
            }
        } else if ref_start > 0
            && (is_unquoted_sheet_char(chars[ref_start - 1])
                || matches!(chars[ref_start - 1], '\'' | ']' | '?' | '\\'))
        {
            // 紧贴在更长标识符或非本表语法末尾的片段不当作独立引用替换
            caret
        } else {
            ref_start
        }
    } else {
        caret
    }
}

pub(crate) fn insert_reference(buf: &str, caret: usize, label: &str) -> (String, usize) {
    let chars: Vec<char> = buf.chars().collect();
    let caret = caret.min(chars.len());
    let replace_start = preceding_ref_start(&chars, caret);
    let mut out: String = chars[..replace_start].iter().collect();
    out.push_str(label);
    out.extend(chars[caret..].iter());
    (out, replace_start + label.chars().count())
}

// 坐标右侧还跟有 ":B8" 时，Ctrl 追加和整段替换都要越过原终点。
fn right_endpoint_end(buf: &str, caret: usize) -> Option<usize> {
    let suffix = &buf[byte_index_of_char(buf, caret)..];
    let right = suffix.trim_start().strip_prefix(':')?.trim_start();
    let end = a1_end_bytes(right.as_bytes(), 0)?;
    if right[end..].chars().next().is_some_and(is_ref_ident_char) {
        return None;
    }
    Some(caret + suffix[..suffix.len() - right.len() + end].chars().count())
}

/// Ctrl+点选/拖选公式引用：若光标紧跟在已有引用之后，自动补 `,` 追加下一段引用
/// （如 `=SUM(D384:D385` → `=SUM(D384:D385,D388`）；否则与 `insert_reference` 一致。
pub(crate) fn insert_reference_ctrl(buf: &str, caret: usize, label: &str) -> (String, usize) {
    let chars: Vec<char> = buf.chars().collect();
    let caret = caret.min(chars.len());
    let replace_start = preceding_ref_start(&chars, caret);
    let added_comma = replace_start < caret;
    let caret = if added_comma { right_endpoint_end(buf, caret).unwrap_or(caret) } else { caret };
    let mut out: String = chars[..caret].iter().collect();
    if added_comma {
        out.push(',');
    }
    out.push_str(label);
    out.extend(chars[caret..].iter());
    (out, caret + usize::from(added_comma) + label.chars().count())
}

/// UI-11.5：把缓冲里的 [s,e) 换成 text，返回新缓冲与新光标。
pub(crate) fn replace_char_span(buf: &str, span: (usize, usize), text: &str) -> (String, usize) {
    let chars: Vec<char> = buf.chars().collect();
    let s = span.0.min(chars.len());
    let e = span.1.max(s).min(chars.len());
    let mut out: String = chars[..s].iter().collect();
    out.push_str(text);
    out.extend(chars[e..].iter());
    (out, s + text.chars().count())
}

/// 仅接受完整引用、限定符后的完整坐标或区域的一个完整端点。
/// 返回引用起点、坐标起点、引用终点，三者均为字符下标。
pub(super) fn selected_reference(
    buf: &str,
    (s, e): (usize, usize),
) -> Option<(usize, usize, usize)> {
    let (start, end, _) = ref_spans(buf).into_iter().find(|&(a, b, _)| a <= s && e <= b)?;
    let token = &buf[byte_index_of_char(buf, start)..byte_index_of_char(buf, end)];
    let tail = token.rsplit('!').next()?;
    // A1 坐标仅含 ASCII，表名可包含中文和转义单引号。
    let body = end - tail.len();
    let from_left = s == start || s == body;
    let whole = from_left && e == end;
    let endpoint = tail.split_once(':').is_some_and(|(left, right)| {
        is_a1_ref(left) && is_a1_ref(right)
            && ((from_left && e == body + left.len()) || (s == end - right.len() && e == end))
    });
    (whole || endpoint).then_some((start, body, end))
}

// 高亮扫描按连续 token 切分。允许冒号两侧有空格，或一个端点仍在输入中。
fn picked_reference_bounds(buf: &str, span: (usize, usize)) -> Option<(usize, usize, usize)> {
    let (s, e) = span;
    let selected = selected_reference(buf, span);
    if let Some(left) = buf[..byte_index_of_char(buf, s)].trim_end().strip_suffix(':') {
        let chars: Vec<_> = left.trim_end().chars().collect();
        let start = preceding_ref_start(&chars, chars.len());
        if start < chars.len() {
            let body = chars[start..].iter().rposition(|&ch| ch == '!')
                .map_or(start, |i| start + i + 1);
            return Some((start, body, e));
        }
    }
    if let Some(end) = right_endpoint_end(buf, e) {
        let (start, body, _) = selected.unwrap_or((s, s, e));
        return Some((start, body, end));
    }
    selected
}

/// 单格改选只写当前端点。拖动、Shift 扩选、整行列及透视取数等完整表达式替换整个引用。
/// 返回新草稿和下次继续点选时可替换的字符区间。
pub(crate) fn replace_picked_reference(
    buf: &str,
    mut span: (usize, usize),
    label: &str,
) -> (String, (usize, usize)) {
    let mut replacement = std::borrow::Cow::Borrowed(label);
    let mut picked_len = label.chars().count();
    if !is_a1_ref(label)
        && let Some((start, body, end)) = picked_reference_bounds(buf, span)
    {
        if let Some((prefix, cell)) = label.rsplit_once('!').filter(|(_, cell)| is_a1_ref(cell)) {
            // 跨表改选右端点时，整段区域共享新的表名，下一次仍只改右端点。
            if span.0 > body {
                let left = &buf[byte_index_of_char(buf, body)..byte_index_of_char(buf, span.0)];
                replacement = std::borrow::Cow::Owned(format!("{prefix}!{left}{cell}"));
                picked_len = cell.len();
            }
            span.0 = start;
        } else {
            let retain_prefix = span.0 >= body && !label.contains('!') && looks_like_ref(label);
            span = (if retain_prefix { body } else { start }, end);
        }
    }
    let (text, caret) = replace_char_span(buf, span, &replacement);
    (text, (caret - picked_len, caret))
}

/// 绝对单元格引用：`$A$1`。
pub(crate) fn abs_cell_name(r: u32, c: u32) -> String {
    format!("${}${}", col_label(c), r + 1)
}

/// 绝对区域引用：`$A$1:$B$2`（锚点在前，与 `range_label` 一致）。
pub(crate) fn abs_range_label(a: (u32, u32), b: (u32, u32)) -> String {
    format!("{}:{}", abs_cell_name(a.0, a.1), abs_cell_name(b.0, b.1))
}

/// 绝对整列引用：`$A:$A`。
pub(crate) fn abs_whole_col_label(c: u32) -> String {
    let l = col_label(c);
    format!("${l}:${l}")
}

/// 绝对整行引用：`$1:$1`。
pub(crate) fn abs_whole_row_label(r: u32) -> String {
    format!("${}:${}", r + 1, r + 1)
}

/// UI-11.5：两格之间的区域引用，锚点在前（从 B3 拖回 A1 显示 B3:A1，和 Excel 一致）。
pub(crate) fn range_label(a: (u32, u32), b: (u32, u32)) -> String {
    format!("{}:{}", cell_name(a.0, a.1), cell_name(b.0, b.1))
}

#[cfg(test)]
/// UI-11.5：整列引用 `A:A`。
pub(crate) fn whole_col_label(c: u32) -> String {
    let l = col_label(c);
    format!("{l}:{l}")
}

#[cfg(test)]
/// UI-11.5：整行引用 `1:1`。
pub(crate) fn whole_row_label(r: u32) -> String {
    format!("{}:{}", r + 1, r + 1)
}

/// 从字节偏移 `pos` 起解析一个 A1 引用（含可选 `$`），返回结束的字节下标。
#[inline]
fn a1_end_bytes(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut i = pos;
    if i < bytes.len() && bytes[i] == b'$' {
        i += 1;
    }
    let cs = i;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    let ce = i;
    if !(1..=3).contains(&(ce - cs)) {
        return None;
    }
    if i < bytes.len() && bytes[i] == b'$' {
        i += 1;
    }
    let ds = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if !valid_a1_col_row(&bytes[cs..ce], &bytes[ds..i]) {
        return None;
    }
    Some(i)
}

/// 跳过从 `start`（`bytes[start] == b'\''`）开始的单引号表名字面量（支持 `''` 转义），返回闭合引号后的字节偏移。
fn skip_single_quoted_bytes(bytes: &[u8], start: usize) -> usize {
    let mut k = start + 1;
    while k < bytes.len() {
        if bytes[k] == b'\'' {
            if bytes.get(k + 1) == Some(&b'\'') {
                k += 2;
                continue;
            }
            return k + 1;
        }
        k += 1;
    }
    bytes.len()
}

/// 从字节偏移 `i` 起零分配解析「[可选表名!]引用[:引用]」，返回结束字节下标。
fn parse_ref_token_bytes(buf: &str, i: usize) -> Option<usize> {
    let bytes = buf.as_bytes();
    let mut j = i;
    if i < bytes.len() && bytes[i] == b'\'' {
        let mut k = i + 1;
        while k < bytes.len() {
            if bytes[k] == b'\'' {
                if bytes.get(k + 1) == Some(&b'\'') {
                    k += 2;
                    continue;
                }
                break;
            }
            k += 1;
        }
        if k >= bytes.len() {
            return None;
        }
        // 外部工作簿引用（如 `'[Foreign.xlsx]Sheet 1'!B2`）不当作本簿引用高亮
        if bytes[i + 1..k].contains(&b'[') {
            return None;
        }
        j = k + 1;
        if j >= bytes.len() || bytes[j] != b'!' {
            return None;
        }
    } else {
        let mut k = j;
        while k < buf.len() {
            let b = bytes[k];
            if b.is_ascii() {
                if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.') {
                    k += 1;
                } else {
                    break;
                }
            } else {
                let ch = buf[k..].chars().next()?;
                if ch.is_alphanumeric() {
                    k += ch.len_utf8();
                } else {
                    break;
                }
            }
        }
        if k > i && k < bytes.len() && bytes[k] == b'!' {
            j = k;
        }
    }
    if j != i {
        if j >= bytes.len() || bytes[j] != b'!' {
            return None;
        }
        j += 1;
    }
    let Some(mut end) = a1_end_bytes(bytes, j) else {
        let mut end = j;
        while bytes
            .get(end)
            .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'$' | b':'))
        {
            end += 1;
        }
        return axis_pair(&buf[j..end]).map(|_| end);
    };
    if end < bytes.len() && bytes[end] == b':' {
        if let Some(e2) = a1_end_bytes(bytes, end + 1) {
            end = e2;
        }
    }
    Some(end)
}

#[inline]
fn is_ref_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '$' | '.' | '\'')
}

/// O(L) 字节级引用扫描（跳过 `"..."` 字符串、`[...]` 结构化/外部引用及非局部引用 `'...'` 表名，零 `Vec<char>` 分配）。
pub(crate) fn ref_byte_spans(buf: &str) -> Vec<(usize, usize, usize)> {
    let mut out: Vec<(usize, usize, usize)> = Vec::new();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let bytes = buf.as_bytes();
    let mut i = 0usize;
    let mut prev_ident = false;
    while i < buf.len() {
        if bytes[i] == b'"' {
            // 跳过整个字符串字面量（含 `""` 转义），绝不把 `"B2"` 当作单元格引用着色
            i += 1;
            while i < buf.len() {
                if bytes[i] == b'"' {
                    if i + 1 < buf.len() && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            prev_ident = false;
            continue;
        }
        if bytes[i] == b'[' {
            let mut depth = 1;
            i += 1;
            while i < bytes.len() && depth > 0 {
                match bytes[i] {
                    b'\'' if i + 1 < bytes.len() => {
                        i += 2;
                        continue;
                    }
                    b'[' => depth += 1,
                    b']' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            // An immediately following sheet qualifier belongs to an external workbook.
            if let Some(end) = parse_ref_token_bytes(buf, i)
                && buf[i..end].contains('!')
            {
                i = end;
            }
            prev_ident = false;
            continue;
        }
        if bytes[i] == b'\'' {
            if !prev_ident
                && let Some(end) = parse_ref_token_bytes(buf, i)
            {
                let right_ok = end == buf.len() || {
                    let rc = buf[end..].chars().next().unwrap();
                    !is_ref_ident_char(rc) && rc != '[' && !buf[end..].trim_start().starts_with('(')
                };
                if right_ok {
                    let slice = &buf[i..end];
                    let next_idx = seen.len();
                    let ci = *seen.entry(slice).or_insert(next_idx);
                    out.push((i, end, ci));
                    prev_ident = buf[..end]
                        .chars()
                        .next_back()
                        .is_some_and(is_ref_ident_char);
                    i = end;
                    continue;
                }
            }
            // 非有效本簿单元格引用的单引号表名（如 `='Q1 B2'!MyName` 或 `='[Book.xlsx]Sheet 1'!B2`）：
            // 整段跳过单引号内部，绝不把表名里的 `B2`/`Q1` 误着色。
            let after = skip_single_quoted_bytes(bytes, i);
            let has_ext_book = after > i + 1 && bytes[i + 1..after - 1].contains(&b'[');
            if has_ext_book && bytes.get(after) == Some(&b'!') {
                if let Some(end) = parse_ref_token_bytes(buf, after + 1) {
                    i = end;
                } else {
                    i = after + 1;
                }
            } else {
                i = after;
            }
            prev_ident = false;
            continue;
        }
        let ch = buf[i..].chars().next().unwrap();
        if !prev_ident {
            if let Some(end) = parse_ref_token_bytes(buf, i) {
                let right_ok = end == buf.len() || {
                    let rc = buf[end..].chars().next().unwrap();
                    !is_ref_ident_char(rc) && rc != '[' && !buf[end..].trim_start().starts_with('(')
                };
                if right_ok {
                    let slice = &buf[i..end];
                    let next_idx = seen.len();
                    let ci = *seen.entry(slice).or_insert(next_idx);
                    out.push((i, end, ci));
                    prev_ident = buf[..end]
                        .chars()
                        .next_back()
                        .is_some_and(is_ref_ident_char);
                    i = end;
                    continue;
                }
            }
        }
        prev_ident = is_ref_ident_char(ch);
        i += ch.len_utf8();
    }
    out
}

/// UI-11.3：公式里的引用片段（字符区间 + 调色序号），同一文本共用同色。
pub(crate) fn ref_spans(buf: &str) -> Vec<(usize, usize, usize)> {
    let bspans = ref_byte_spans(buf);
    if bspans.is_empty() {
        return Vec::new();
    }
    if buf.is_ascii() {
        return bspans;
    }
    let mut out = Vec::with_capacity(bspans.len());
    let mut char_idx = 0usize;
    let mut byte_idx = 0usize;
    for (bs, be, ci) in bspans {
        while byte_idx < bs {
            byte_idx += buf[byte_idx..].chars().next().unwrap().len_utf8();
            char_idx += 1;
        }
        let cs = char_idx;
        while byte_idx < be {
            byte_idx += buf[byte_idx..].chars().next().unwrap().len_utf8();
            char_idx += 1;
        }
        out.push((cs, char_idx, ci));
    }
    out
}

/// 主题感知的引用配色（亮色沿用 Excel 经典多引用循环并确保在浅色/护眼纸面上均达 WCAG AA；暗色与高对比度使用高亮度高对比色）。
pub(crate) fn ref_color_for_theme(idx: usize, theme: crate::theme::AppTheme) -> egui::Color32 {
    const LIGHT_PALETTE: [egui::Color32; 6] = [
        egui::Color32::from_rgb(31, 111, 208),
        egui::Color32::from_rgb(20, 122, 50),
        egui::Color32::from_rgb(138, 63, 176),
        egui::Color32::from_rgb(161, 92, 0),
        egui::Color32::from_rgb(201, 55, 86),
        egui::Color32::from_rgb(11, 118, 128),
    ];
    const DARK_PALETTE: [egui::Color32; 6] = [
        egui::Color32::from_rgb(96, 165, 250),
        egui::Color32::from_rgb(74, 222, 128),
        egui::Color32::from_rgb(192, 132, 252),
        egui::Color32::from_rgb(251, 191, 36),
        egui::Color32::from_rgb(251, 113, 133),
        egui::Color32::from_rgb(34, 211, 238),
    ];
    const HIGH_CONTRAST_PALETTE: [egui::Color32; 6] = [
        egui::Color32::from_rgb(110, 210, 255),
        egui::Color32::from_rgb(95, 255, 145),
        egui::Color32::from_rgb(230, 150, 255),
        egui::Color32::from_rgb(255, 225, 70),
        egui::Color32::from_rgb(255, 120, 145),
        egui::Color32::from_rgb(90, 255, 255),
    ];
    let pal = match theme.resolve() {
        crate::theme::AppTheme::Dark => &DARK_PALETTE,
        crate::theme::AppTheme::HighContrast => &HIGH_CONTRAST_PALETTE,
        crate::theme::AppTheme::Light
        | crate::theme::AppTheme::EyeCare
        | crate::theme::AppTheme::System => &LIGHT_PALETTE,
    };
    pal[idx % pal.len()]
}

/// 按具体目标表面调色板解析引用色（支持 `paper_canvas_in_dark` 下白纸画布采用高对比亮色引用色）。
pub(crate) fn ref_color_for_palette(idx: usize, pal: crate::theme::ThemePalette) -> egui::Color32 {
    ref_color_for_theme(idx, pal.canvas_ui_palette().theme)
}

/// 引用配色（按当前主题自动适配 Excel 习惯的多引用颜色循环）。
pub(crate) fn ref_color(idx: usize) -> egui::Color32 {
    ref_color_for_theme(idx, crate::theme::current_theme())
}

/// 解析引用尾部（`A1`、`$A$1:$C$10`、`A:C`、`$2:$5`）为 `(r1, c1, r2, c2)`。
fn parse_ref_tail(tail: &str) -> Option<(u32, u32, u32, u32)> {
    if let Some((columns, a, b)) = axis_pair(tail) {
        return Some(if columns {
            (0, a.min(b), 1_048_575, a.max(b))
        } else {
            (a.min(b), 0, a.max(b), 16_383)
        });
    }
    let parse_one = |part: &str| -> Option<(u32, u32)> {
        let clean: String = part.bytes().filter(|&b| b != b'$').map(char::from).collect();
        let (r, c) = parse_a1_ref(&clean)?;
        (r < 1_048_576 && c < 16_384).then_some((r, c))
    };
    if let Some((a, b)) = tail.split_once(':') {
        let (r1, c1) = parse_one(a)?;
        let (r2, c2) = parse_one(b)?;
        Some((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
    } else {
        let (r, c) = parse_one(tail)?;
        Some((r, c, r, c))
    }
}

/// 解析本表引用 token（支持 `A1`、`$A$1:$C$10`、`Sheet1!B2:D4`、`'工作表 1'!A1`）为 `(r1, c1, r2, c2)`。
pub(crate) fn parse_local_ref_token(tok: &str, cur_sheet_name: &str) -> Option<(u32, u32, u32, u32)> {
    let tail = if let Some(bang) = tok.rfind('!') {
        let raw_sh = &tok[..bang];
        let unquoted = if raw_sh.starts_with('\'') && raw_sh.ends_with('\'') && raw_sh.len() >= 2 {
            std::borrow::Cow::Owned(raw_sh[1..raw_sh.len() - 1].replace("''", "'"))
        } else {
            std::borrow::Cow::Borrowed(raw_sh)
        };
        if !unquoted.eq_ignore_ascii_case(cur_sheet_name) {
            return None;
        }
        &tok[bang + 1..]
    } else {
        tok
    };
    parse_ref_tail(tail)
}

/// 从 `pos` 起解析引用尾部（`A1` / `A1:B2` / `$A:$C` / `2:5`），返回结束字节偏移。
fn parse_ref_tail_end_bytes(buf: &str, pos: usize) -> Option<usize> {
    let bytes = buf.as_bytes();
    if let Some(mut end) = a1_end_bytes(bytes, pos) {
        if end < bytes.len() && bytes[end] == b':' {
            if let Some(e2) = a1_end_bytes(bytes, end + 1) {
                end = e2;
            }
        }
        return Some(end);
    }
    let mut end = pos;
    while bytes
        .get(end)
        .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'$' | b':'))
    {
        end += 1;
    }
    axis_pair(&buf[pos..end]).map(|_| end)
}

/// 扫描公式中指向当前所查看外部工作簿+工作表的引用（用于跨工作簿拾取时在目标工作簿上绘制彩色选框）。
/// 返回 `((r1, c1, r2, c2), byte_start, byte_end, color_idx)`。
pub(crate) fn foreign_ref_highlights(
    buf: &str,
    cur_sheet_name: &str,
    mut book_matches: impl FnMut(&str) -> bool,
) -> Vec<((u32, u32, u32, u32), usize, usize, usize)> {
    let mut out = Vec::new();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let bytes = buf.as_bytes();
    let mut i = 0usize;
    let mut prev_ident = false;
    while i < buf.len() {
        if bytes[i] == b'"' {
            i += 1;
            while i < buf.len() {
                if bytes[i] == b'"' {
                    if i + 1 < buf.len() && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            prev_ident = false;
            continue;
        }
        if bytes[i] == b'\'' {
            let after = skip_single_quoted_bytes(bytes, i);
            if !prev_ident
                && after >= i + 2
                && bytes[after - 1] == b'\''
                && bytes.get(after) == Some(&b'!')
            {
                let inner = &buf[i + 1..after - 1];
                let unquoted = if inner.contains("''") {
                    std::borrow::Cow::Owned(inner.replace("''", "'"))
                } else {
                    std::borrow::Cow::Borrowed(inner)
                };
                if let Some(close) = unquoted.rfind(']')
                    && let Some(open) = unquoted[..close].rfind('[')
                {
                    let book = &unquoted[open + 1..close];
                    let sheet = &unquoted[close + 1..];
                    if !book.is_empty()
                        && let Some(end) = parse_ref_tail_end_bytes(buf, after + 1)
                    {
                        let right_ok = end == buf.len() || {
                            let rc = buf[end..].chars().next().unwrap();
                            !is_ref_ident_char(rc) && rc != '[' && !buf[end..].trim_start().starts_with('(')
                        };
                        if right_ok {
                            if book_matches(book)
                                && sheet.eq_ignore_ascii_case(cur_sheet_name)
                                && let Some(rect) = parse_ref_tail(&buf[after + 1..end])
                            {
                                let slice = &buf[i..end];
                                let next_idx = seen.len();
                                let ci = *seen.entry(slice).or_insert(next_idx);
                                out.push((rect, i, end, ci));
                            }
                            prev_ident = buf[..end]
                                .chars()
                                .next_back()
                                .is_some_and(is_ref_ident_char);
                            i = end;
                            continue;
                        }
                    }
                }
            }
            i = after;
            prev_ident = false;
            continue;
        }
        if bytes[i] == b'[' {
            let mut close = i + 1;
            let mut depth = 1usize;
            while close < bytes.len() && depth > 0 {
                match bytes[close] {
                    b'[' => depth += 1,
                    b']' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                close += 1;
            }
            if !prev_ident && depth == 0 && close > i + 1 {
                let book = &buf[i + 1..close];
                let sh_start = close + 1;
                let (sheet_cow, bang) = if bytes.get(sh_start) == Some(&b'\'') {
                    let after_q = skip_single_quoted_bytes(bytes, sh_start);
                    if after_q >= sh_start + 2
                        && bytes[after_q - 1] == b'\''
                        && bytes.get(after_q) == Some(&b'!')
                    {
                        let raw = &buf[sh_start + 1..after_q - 1];
                        let s = if raw.contains("''") {
                            std::borrow::Cow::Owned(raw.replace("''", "'"))
                        } else {
                            std::borrow::Cow::Borrowed(raw)
                        };
                        (Some(s), after_q)
                    } else {
                        (None, sh_start)
                    }
                } else {
                    let mut k = sh_start;
                    while k < buf.len() {
                        let ch = buf[k..].chars().next().unwrap();
                        if ch.is_alphanumeric() || matches!(ch, '_' | '.') {
                            k += ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                    if k > sh_start && bytes.get(k) == Some(&b'!') {
                        (Some(std::borrow::Cow::Borrowed(&buf[sh_start..k])), k)
                    } else {
                        (None, k)
                    }
                };
                if let Some(sheet) = sheet_cow
                    && let Some(end) = parse_ref_tail_end_bytes(buf, bang + 1)
                {
                    let right_ok = end == buf.len() || {
                        let rc = buf[end..].chars().next().unwrap();
                        !is_ref_ident_char(rc) && rc != '[' && !buf[end..].trim_start().starts_with('(')
                    };
                    if right_ok {
                        if book_matches(book)
                            && sheet.eq_ignore_ascii_case(cur_sheet_name)
                            && let Some(rect) = parse_ref_tail(&buf[bang + 1..end])
                        {
                            let slice = &buf[i..end];
                            let next_idx = seen.len();
                            let ci = *seen.entry(slice).or_insert(next_idx);
                            out.push((rect, i, end, ci));
                        }
                        prev_ident = buf[..end]
                            .chars()
                            .next_back()
                            .is_some_and(is_ref_ident_char);
                        i = end;
                        continue;
                    }
                }
            }
            i = (close + 1).min(buf.len());
            prev_ident = false;
            continue;
        }
        let ch = buf[i..].chars().next().unwrap();
        prev_ident = is_ref_ident_char(ch);
        i += ch.len_utf8();
    }
    out
}

/// UI-11.3：编辑框的着色版排版 —— 公式里的引用按出现顺序上色，其余部分正常色（O(L) 字节切片零中间数组分配）。
pub(crate) fn formula_layout_job(
    text: &str,
    font: egui::FontId,
    normal: egui::Color32,
) -> egui::text::LayoutJob {
    formula_layout_job_in(text, font, normal, crate::theme::palette())
}

/// 按指定承载表面调色板排版的公式着色（用于格内白纸编辑与暗色公式栏各自保证对比度）。
pub(crate) fn formula_layout_job_in(
    text: &str,
    font: egui::FontId,
    normal: egui::Color32,
    surface_pal: crate::theme::ThemePalette,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    if !text.starts_with('=') {
        job.append(
            text,
            0.0,
            egui::TextFormat { font_id: font, color: normal, ..Default::default() },
        );
        return job;
    }
    let mut last = 0usize;
    for (bs, be, ci) in ref_byte_spans(text) {
        if bs < last || be > text.len() {
            continue;
        }
        if bs > last {
            job.append(
                &text[last..bs],
                0.0,
                egui::TextFormat { font_id: font.clone(), color: normal, ..Default::default() },
            );
        }
        job.append(
            &text[bs..be],
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: ref_color_for_palette(ci, surface_pal),
                ..Default::default()
            },
        );
        last = be;
    }
    if last < text.len() {
        job.append(
            &text[last..],
            0.0,
            egui::TextFormat { font_id: font, color: normal, ..Default::default() },
        );
    }
    if debug_flags::formula_log() {
        let cs: Vec<String> = job
            .sections
            .iter()
            .map(|s| format!("{:?}={:?}", s.byte_range, s.format.color))
            .collect();
        eprintln!("[lay] text={text:?} secs={cs:?}");
    }
    job
}

/// Caret-aware formula layout job: highlights A1 references (same palette as `formula_layout_job`),
/// emphasizes the matched parenthesis pair adjacent to `caret_chars`, and flags unmatched parentheses.
pub(crate) fn formula_layout_job_with_caret(
    text: &str,
    caret_chars: Option<usize>,
    font: egui::FontId,
    normal: egui::Color32,
) -> egui::text::LayoutJob {
    formula_layout_job_with_caret_in(text, caret_chars, font, normal, crate::theme::palette())
}

/// Caret-aware formula layout job with explicit surface palette (supports Dark + white paper cell editor).
pub(crate) fn formula_layout_job_with_caret_in(
    text: &str,
    caret_chars: Option<usize>,
    font: egui::FontId,
    normal: egui::Color32,
    surface_pal: crate::theme::ThemePalette,
) -> egui::text::LayoutJob {
    if !text.starts_with('=') {
        return formula_layout_job_in(text, font, normal, surface_pal);
    }
    let parens = match caret_chars {
        Some(c) => super::smart::analyze_formula_parens(text, c),
        None => {
            let mut p = super::smart::analyze_formula_parens(text, usize::MAX);
            p.active_pair = None;
            p
        }
    };
    if parens.active_pair.is_none() && parens.unmatched.is_empty() {
        return formula_layout_job_in(text, font, normal, surface_pal);
    }

    #[derive(Clone, Copy)]
    enum SpanKind {
        Ref(usize),
        MatchedParen,
        UnmatchedParen,
    }

    let refs = ref_byte_spans(text);
    let mut spans: Vec<(usize, usize, SpanKind)> =
        Vec::with_capacity(refs.len() + parens.unmatched.len() + 2);
    for (bs, be, ci) in refs {
        if bs < be && be <= text.len() {
            spans.push((bs, be, SpanKind::Ref(ci)));
        }
    }
    if let Some((op, cl)) = parens.active_pair {
        if op + 1 <= text.len() {
            spans.push((op, op + 1, SpanKind::MatchedParen));
        }
        if cl + 1 <= text.len() {
            spans.push((cl, cl + 1, SpanKind::MatchedParen));
        }
    }
    for u in parens.unmatched {
        if u + 1 <= text.len() {
            spans.push((u, u + 1, SpanKind::UnmatchedParen));
        }
    }
    spans.sort_by_key(|&(s, e, _)| (s, e));

    let pal = surface_pal.canvas_ui_palette();
    let mut job = egui::text::LayoutJob::default();
    let mut last = 0usize;
    for (bs, be, kind) in spans {
        if bs < last || be > text.len() {
            continue;
        }
        if bs > last {
            job.append(
                &text[last..bs],
                0.0,
                egui::TextFormat {
                    font_id: font.clone(),
                    color: normal,
                    ..Default::default()
                },
            );
        }
        let fmt = match kind {
            SpanKind::Ref(ci) => egui::TextFormat {
                font_id: font.clone(),
                color: ref_color_for_palette(ci, pal),
                ..Default::default()
            },
            SpanKind::MatchedParen => egui::TextFormat {
                font_id: font.clone(),
                color: pal.accent,
                background: pal.accent_tint,
                underline: egui::Stroke::new(1.5_f32, pal.accent),
                ..Default::default()
            },
            SpanKind::UnmatchedParen => egui::TextFormat {
                font_id: font.clone(),
                color: pal.err_fg,
                background: pal.err_bg,
                underline: egui::Stroke::new(1.5_f32, pal.err_fg),
                ..Default::default()
            },
        };
        job.append(&text[bs..be], 0.0, fmt);
        last = be;
    }
    if last < text.len() {
        job.append(
            &text[last..],
            0.0,
            egui::TextFormat {
                font_id: font,
                color: normal,
                ..Default::default()
            },
        );
    }
    job
}

/// 判断字节位置 `byte_pos` 是否位于不可按 F4 改写的上下文中：`"..."` 字符串、`'...'` 单引号表名或 `[...]` 结构化/外部引用。
fn is_inside_non_ref_context(buf: &str, byte_pos: usize) -> bool {
    let bytes = buf.as_bytes();
    let lim = byte_pos.min(bytes.len());
    let mut i = 0usize;
    let mut in_str = false;
    let mut in_quote = false;
    let mut bracket_depth = 0i32;
    while i < lim {
        let b = bytes[i];
        if in_str {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    if i + 1 < lim {
                        i += 2;
                        continue;
                    }
                    return true;
                }
                in_str = false;
            }
            i += 1;
            continue;
        }
        if in_quote {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    if i + 1 < lim {
                        i += 2;
                        continue;
                    }
                    return true;
                }
                in_quote = false;
            }
            i += 1;
            continue;
        }
        if bracket_depth > 0 {
            match b {
                b'\'' if i + 1 < bytes.len() => {
                    if i + 1 < lim {
                        i += 2;
                        continue;
                    }
                    return true;
                }
                b'[' => bracket_depth += 1,
                b']' => bracket_depth -= 1,
                _ => {}
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'\'' => in_quote = true,
            b'[' => bracket_depth = 1,
            _ => {}
        }
        i += 1;
    }
    in_str || in_quote || bracket_depth > 0
}

#[inline]
fn next_a1_abs(col_abs: bool, row_abs: bool) -> (bool, bool) {
    match (col_abs, row_abs) {
        (false, false) => (true, true),
        (true, true) => (false, true),
        (false, true) => (true, false),
        (true, false) => (false, false),
    }
}

fn format_a1_with_abs(col: &str, row: &str, col_abs: bool, row_abs: bool) -> String {
    let mut out = String::with_capacity(col.len() + row.len() + 2);
    if col_abs {
        out.push('$');
    }
    out.push_str(col);
    if row_abs {
        out.push('$');
    }
    out.push_str(row);
    out
}

/// F4 整列/整行引用循环：`A:A ↔ $A:$A`、`B:D ↔ $B:$D`、`1:1 ↔ $1:$1`、`2:5 ↔ $2:$5`。
fn try_cycle_axis_ref_at(buf: &mut String, caret: usize) -> Option<usize> {
    if !buf.starts_with('=') {
        return None;
    }
    let bytes = buf.as_bytes();
    let is_axis_b = |b: u8| b.is_ascii_alphanumeric() || b == b'$' || b == b':';
    let (start, end) = if caret < bytes.len() && is_axis_b(bytes[caret])
        || (caret > 0 && is_axis_b(bytes[caret - 1]))
    {
        let mut s = caret;
        while s > 0 && is_axis_b(bytes[s - 1]) {
            s -= 1;
        }
        let mut e = caret;
        while e < bytes.len() && is_axis_b(bytes[e]) {
            e += 1;
        }
        (s, e)
    } else {
        let mut e = caret;
        while e > 0 && !is_axis_b(bytes[e - 1]) {
            e -= 1;
        }
        if e == 0 || is_inside_non_ref_context(buf, e) {
            return None;
        }
        let mut s = e;
        while s > 0 && is_axis_b(bytes[s - 1]) {
            s -= 1;
        }
        (s, e)
    };
    if start >= end || is_inside_non_ref_context(buf, start) {
        return None;
    }
    if start > 0 {
        let prev = buf[..start].chars().next_back().unwrap_or(' ');
        if prev.is_alphanumeric() || prev == '_' || prev == '.' {
            return None;
        }
    }
    if end < buf.len() {
        let next = buf[end..].chars().next().unwrap_or(' ');
        if is_ref_ident_char(next) || matches!(next, '!' | '[') || buf[end..].trim_start().starts_with('(') {
            return None;
        }
    }
    let token = &buf[start..end];
    let _ = axis_pair(token)?;
    let (a, b) = token.split_once(':')?;
    let both_abs = a.starts_with('$') && b.starts_with('$');
    let a_raw = a.trim_start_matches('$');
    let b_raw = b.trim_start_matches('$');
    let out = if both_abs {
        format!("{a_raw}:{b_raw}")
    } else {
        format!("${a_raw}:${b_raw}")
    };
    let prefix_chars = buf[..start].chars().count();
    let new_caret = prefix_chars + out.chars().count();
    buf.replace_range(start..end, &out);
    Some(new_caret)
}

/// F4 在点选引用模式（存在 `pick_span`）下循环整个点选引用（含区域两端点与整行/整列引用）：
/// `A1:C10 → $A$1:$C$10 → A$1:C$10 → $A1:$C10 → A1:C10`、`A1 → $A$1 → ...`、`A:C ↔ $A:$C`。
/// 返回更新后的字符区间 `(start, new_end)`，供调用方同步更新 `pick_span` 与光标。
pub(crate) fn cycle_formula_ref_span(
    buf: &mut String,
    span: (usize, usize),
) -> Option<(usize, usize)> {
    if !buf.starts_with('=') || span.0 >= span.1 {
        return None;
    }
    let bs = byte_index_of_char(buf, span.0);
    let be = byte_index_of_char(buf, span.1);
    if bs >= be || be > buf.len() || is_inside_non_ref_context(buf, bs) {
        return None;
    }
    let slice = &buf[bs..be];
    let (prefix, tail) = match slice.rfind('!') {
        Some(bang) => (&slice[..=bang], &slice[bang + 1..]),
        None => ("", slice),
    };
    let new_tail = if axis_pair(tail).is_some() {
        let (a, b) = tail.split_once(':')?;
        let both_abs = a.starts_with('$') && b.starts_with('$');
        let a_raw = a.trim_start_matches('$');
        let b_raw = b.trim_start_matches('$');
        if both_abs {
            format!("{a_raw}:{b_raw}")
        } else {
            format!("${a_raw}:${b_raw}")
        }
    } else if let Some((left, right)) = tail.split_once(':') {
        let (l_ca, l_col, l_ra, l_row) = parse_a1_parts(left)?;
        let (r_ca, r_col, r_ra, r_row) = parse_a1_parts(right)?;
        let (nc, nr) = if (l_ca, l_ra) == (r_ca, r_ra) {
            next_a1_abs(l_ca, l_ra)
        } else {
            (true, true)
        };
        format!(
            "{}:{}",
            format_a1_with_abs(l_col, l_row, nc, nr),
            format_a1_with_abs(r_col, r_row, nc, nr)
        )
    } else {
        let (ca, col, ra, row) = parse_a1_parts(tail)?;
        let (nc, nr) = next_a1_abs(ca, ra);
        format_a1_with_abs(col, row, nc, nr)
    };
    let replacement = format!("{prefix}{new_tail}");
    let new_end = span.0 + replacement.chars().count();
    buf.replace_range(bs..be, &replacement);
    Some((span.0, new_end))
}

/// F4 按光标位置循环所在 A1 引用或整列/整行引用的绝对/相对形式（跳过字符串、引号表名与结构化引用）：
/// `A1 → $A$1 → A$1 → $A1 → A1`、`A:A ↔ $A:$A`、`1:5 ↔ $1:$5`。返回更新后的光标字符下标。
pub(crate) fn cycle_formula_ref_at(buf: &mut String, caret_chars: usize) -> Option<usize> {
    if !buf.starts_with('=') {
        return None;
    }
    let caret = byte_index_of_char(buf, caret_chars);
    if is_inside_non_ref_context(buf, caret) {
        return None;
    }
    let bytes = buf.as_bytes();
    let is_ref_b = |b: u8| b.is_ascii_alphanumeric() || b == b'$';
    // 1) 优先定位直接包含或紧邻光标的 A1 token
    let (start, end) = if caret < bytes.len() && is_ref_b(bytes[caret])
        || (caret > 0 && is_ref_b(bytes[caret - 1]))
    {
        let mut s = caret;
        while s > 0 && is_ref_b(bytes[s - 1]) {
            s -= 1;
        }
        let mut e = caret;
        while e < bytes.len() && is_ref_b(bytes[e]) {
            e += 1;
        }
        (s, e)
    } else {
        // 2) 若光标在运算符/右括号后，向左跳过非引用字符找最近一个不在字符串/括号内的 A1 token
        let mut e = caret;
        while e > 0 && !is_ref_b(bytes[e - 1]) {
            e -= 1;
        }
        if e == 0 || is_inside_non_ref_context(buf, e) {
            return None;
        }
        let mut s = e;
        while s > 0 && is_ref_b(bytes[s - 1]) {
            s -= 1;
        }
        (s, e)
    };
    if start >= end || is_inside_non_ref_context(buf, start) {
        return try_cycle_axis_ref_at(buf, caret);
    }
    if start > 0 {
        let prev = buf[..start].chars().next_back().unwrap_or(' ');
        if prev.is_alphanumeric() || prev == '_' || prev == '.' {
            return try_cycle_axis_ref_at(buf, caret);
        }
    }
    if end < buf.len() {
        let next = buf[end..].chars().next().unwrap_or(' ');
        if is_ref_ident_char(next) || matches!(next, '!' | '[') || buf[end..].trim_start().starts_with('(') {
            return try_cycle_axis_ref_at(buf, caret);
        }
    }
    // 严格校验合法 Excel A1 范围（列 A..=XFD、行 1..=1_048_576），拒绝函数名与 ZZZ1 等非法标识符
    let token = &buf[start..end];
    let Some((col_abs, col, row_abs, row)) = parse_a1_parts(token) else {
        return try_cycle_axis_ref_at(buf, caret);
    };
    let (nc, nr) = next_a1_abs(col_abs, row_abs);
    let out = format_a1_with_abs(col, row, nc, nr);
    let prefix_chars = buf[..start].chars().count();
    let new_caret = prefix_chars + out.chars().count();
    buf.replace_range(start..end, &out);
    Some(new_caret)
}

/// F4 循环当前末尾的 A1 引用（兼容旧单参调用）。
#[cfg(test)]
pub(crate) fn cycle_formula_ref(buf: &mut String) -> bool {
    cycle_formula_ref_at(buf, buf.chars().count()).is_some()
}


#[test]
fn dragging_a_formula_corner_rewrites_only_its_locked_qualified_occurrence() {
    let mut buf = r#"=SUM('Q''1 表'!$B2:C$7,A1,"A1",A1)"#.to_string();
    let spans = ref_byte_spans(&buf);
    assert_eq!(spans.len(),3);
    let (start,end,_) = spans[0];
    assert_eq!(parse_local_ref_token(&buf[start..end],"Q'1 表"),Some((1,1,6,2)));
    let mut drag = ReferenceResize::new(&buf,start..end,(1,1),egui::Pos2::ZERO);
    drag.update(&mut buf,(10,5));
    assert_eq!(buf,r#"=SUM('Q''1 表'!$B2:F$11,A1,"A1",A1)"#);
    drag.update(&mut buf,(0,0));
    assert_eq!(buf,r#"=SUM('Q''1 表'!$A1:B$2,A1,"A1",A1)"#);
    let (start,end,_) = *ref_byte_spans(&buf).last().unwrap();
    ReferenceResize::new(&buf,start..end,(0,0),egui::Pos2::ZERO).update(&mut buf,(2,3));
    assert!(buf.ends_with(r#",A1,"A1",A1:D3)"#));
}

#[test]
fn whole_row_and_column_frames_keep_axis_and_omit_foreign_workbooks() {
    let mut text="=SUM($A:$C,2:5,[Foreign.xlsx]Sheet1!B2,表1[C3])".to_owned();
    let references=ref_byte_spans(&text);
    assert_eq!(references.len(),2);
    let (start,end,_) = references[1];
    assert_eq!(parse_local_ref_token(&text[start..end],"Sheet1"),Some((1,0,4,16_383)));
    ReferenceResize::new(&text,start..end,(1,0),egui::Pos2::ZERO).update(&mut text,(8,2));
    let (start,end,_) = references[0];
    assert_eq!(parse_local_ref_token(&text[start..end],"Sheet1"),Some((0,0,1_048_575,2)));
    ReferenceResize::new(&text,start..end,(0,0),egui::Pos2::ZERO).update(&mut text,(8,5));
    assert!(text.starts_with("=SUM($A:$F,2:9,"));
}

#[test]
fn local_ref_tokens_reject_coordinates_that_used_to_wrap_into_the_sheet() {
    for bad in ["MWLQKWW1", "A4294967297", "XFE1", "A1048577", "A0", "A+5"] {
        assert_eq!(parse_a1_ref(bad), None, "{bad}");
        assert_eq!(parse_local_ref_token(bad, "Sheet1"), None, "{bad}");
        assert_eq!(parse_local_ref_token(&format!("A1:{bad}"), "Sheet1"), None, "{bad}");
    }
    assert_eq!(parse_a1_ref("$B$2"), Some((1, 1)));
    assert_eq!(parse_local_ref_token("$XFD$1048576", "Sheet1"), Some((1_048_575, 16_383, 1_048_575, 16_383)));
}

#[test]
fn insert_reference_replaces_whole_axis_and_quoted_sheet_refs_cleanly() {
    // 整列/整行连续点选应整段替换，不能拼成 A:AB:B
    assert_eq!(insert_reference("=XLOOKUP(E2,A:A", 15, "B:B"), ("=XLOOKUP(E2,B:B".into(), 15));
    assert_eq!(insert_reference("=XLOOKUP(E2,$A:$C", 17, "D:D"), ("=XLOOKUP(E2,D:D".into(), 15));
    assert_eq!(insert_reference("=XLOOKUP(E2,1:1", 15, "2:2"), ("=XLOOKUP(E2,2:2".into(), 15));
    // 带空格与转义单引号的表名必须整段替换，不残留 `'Sheet ` 碎片
    let s1 = "=XLOOKUP(E2,'Sheet 2'!A1";
    assert_eq!(
        insert_reference(s1, s1.chars().count(), "'Sheet 2'!B2"),
        ("=XLOOKUP(E2,'Sheet 2'!B2".into(), 24)
    );
    let s2 = "=XLOOKUP(E2,'Q''1 表'!$A:$C";
    assert_eq!(
        insert_reference(s2, s2.chars().count(), "'Q''1 表'!D:D"),
        ("=XLOOKUP(E2,'Q''1 表'!D:D".into(), 24)
    );
    // 非引用标识符末尾不能误替换
    assert_eq!(insert_reference("=表A1", 4, "B2"), ("=表A1B2".into(), 6));
    assert_eq!(pick_header_label(None, true, 3, 1), "B:D");
    assert_eq!(pick_header_label(Some("Sheet 2"), true, 1, 3), "'Sheet 2'!B:D");
    assert_eq!(pick_header_label(Some("Sheet2"), false, 4, 1), "Sheet2!2:5");
}

#[test]
fn insert_reference_ctrl_appends_comma_after_refs_only() {
    assert_eq!(insert_reference_ctrl("=SUM(", 5, "D384"), ("=SUM(D384".into(), 9));
    assert_eq!(
        insert_reference_ctrl("=SUM(D384", 9, "D386"),
        ("=SUM(D384,D386".into(), 14)
    );
    assert_eq!(
        insert_reference_ctrl("=SUM(D384:D385", 14, "D388"),
        ("=SUM(D384:D385,D388".into(), 19)
    );
    assert_eq!(
        insert_reference_ctrl("=SUM(D384,)", 9, "D386"),
        ("=SUM(D384,D386,)".into(), 14)
    );
    assert_eq!(
        insert_reference_ctrl("=SUM(D384,", 10, "D386"),
        ("=SUM(D384,D386".into(), 14)
    );
    assert_eq!(
        insert_reference_ctrl("=SUM(A:A", 8, "C:C"),
        ("=SUM(A:A,C:C".into(), 12)
    );
}

#[test]
fn f4_cycles_whole_column_and_row_refs_while_preserving_a1_range_tail() {
    let mut c = "=XLOOKUP(E2,A:A".to_string();
    let len = c.chars().count();
    let caret = cycle_formula_ref_at(&mut c, len).unwrap();
    assert_eq!(c, "=XLOOKUP(E2,$A:$A");
    assert_eq!(caret, c.chars().count());
    let caret = cycle_formula_ref_at(&mut c, caret).unwrap();
    assert_eq!(c, "=XLOOKUP(E2,A:A");
    assert_eq!(caret, c.chars().count());

    let mut q = "=XLOOKUP(E2,'Sheet 2'!B:D,C:C)".to_string();
    let pos_in_bd = "=XLOOKUP(E2,'Sheet 2'!B:".chars().count();
    let new_pos = cycle_formula_ref_at(&mut q, pos_in_bd).unwrap();
    assert_eq!(q, "=XLOOKUP(E2,'Sheet 2'!$B:$D,C:C)");
    assert_eq!(new_pos, "=XLOOKUP(E2,'Sheet 2'!$B:$D".chars().count());

    let mut r = "=SUM(2:5)".to_string();
    assert!(cycle_formula_ref(&mut r));
    assert_eq!(r, "=SUM($2:$5)");
    assert!(cycle_formula_ref(&mut r));
    assert_eq!(r, "=SUM(2:5)");

    // 原有行为不变：=SUM(B2:C3) 在末尾按 F4 只循环 C3
    let mut a1 = "=SUM(B2:C3)".to_string();
    assert!(cycle_formula_ref(&mut a1));
    assert_eq!(a1, "=SUM(B2:$C$3)");
}

#[test]
fn formula_layout_job_with_caret_highlights_refs_matched_and_unmatched_parens() {
    let font = egui::FontId::proportional(13.0);
    let pal = crate::theme::palette();

    // Matched parens around caret + colored ref
    let src = "=SUM(A1:B2)";
    let job = formula_layout_job_with_caret(src, Some(5), font.clone(), pal.text);
    assert_eq!(job.text, src);
    let open_sec = job.sections.iter().find(|s| s.byte_range == (4..5)).expect("open paren");
    let close_sec = job.sections.iter().find(|s| s.byte_range == (10..11)).expect("close paren");
    let ref_sec = job.sections.iter().find(|s| s.byte_range == (5..10)).expect("A1:B2 ref");
    assert_eq!(open_sec.format.color, pal.accent);
    assert_eq!(open_sec.format.background, pal.accent_tint);
    assert_eq!(close_sec.format.color, pal.accent);
    assert_eq!(close_sec.format.background, pal.accent_tint);
    assert_eq!(ref_sec.format.color, ref_color(0));

    // Unmatched paren gets error highlight
    let bad = "=SUM(A1:B2";
    let bad_job = formula_layout_job_with_caret(bad, Some(5), font, pal.text);
    let bad_open = bad_job.sections.iter().find(|s| s.byte_range == (4..5)).expect("unmatched open");
    assert_eq!(bad_open.format.color, pal.err_fg);
    assert_eq!(bad_open.format.background, pal.err_bg);
}

#[test]
fn cross_workbook_ref_formatting_replacement_f4_and_highlights() {
    assert_eq!(
        external_sheet_ref_name("货柜跟踪表.xlsx", "Sheet1"),
        "[货柜跟踪表.xlsx]Sheet1"
    );
    assert_eq!(
        external_sheet_ref_name("货柜 跟踪表.xlsx", "Sheet1"),
        "'[货柜 跟踪表.xlsx]Sheet1'"
    );
    assert_eq!(
        external_sheet_ref_name("货柜跟踪表.xlsx", "2026明细"),
        "'[货柜跟踪表.xlsx]2026明细'"
    );
    assert_eq!(
        external_sheet_ref_name("货柜跟踪表.xlsx", "明细（1）"),
        "'[货柜跟踪表.xlsx]明细（1）'"
    );
    assert_eq!(
        external_sheet_ref_name("Tom's.xlsx", "Q'1"),
        "'[Tom''s.xlsx]Q''1'"
    );
    assert_eq!(sheet_ref_name("明细（1）"), "'明细（1）'");
    assert_eq!(sheet_ref_name("表，1"), "'表，1'");
    assert_eq!(sheet_ref_name("表\u{3000}1"), "'表\u{3000}1'");
    assert_eq!(sheet_ref_name("表\u{201D}1"), "表\u{201D}1");

    assert_eq!(
        pick_qualified_range_label(Some("[货柜跟踪表.xlsx]Sheet1"), true, (1, 0), (9, 3)),
        "[货柜跟踪表.xlsx]Sheet1!$A$2:$D$10"
    );
    assert_eq!(
        pick_qualified_header_label(Some("[货柜跟踪表.xlsx]Sheet1"), true, true, 0, 2),
        "[货柜跟踪表.xlsx]Sheet1!$A:$C"
    );

    // 连续点选无引号与带单引号的跨工作簿引用都能整段替换
    let u1 = "=XLOOKUP(F2,[货柜跟踪表.xlsx]Sheet1!$A:$A";
    assert_eq!(
        insert_reference(u1, u1.chars().count(), "[货柜跟踪表.xlsx]Sheet1!$C:$C"),
        ("=XLOOKUP(F2,[货柜跟踪表.xlsx]Sheet1!$C:$C".into(), "=XLOOKUP(F2,[货柜跟踪表.xlsx]Sheet1!$C:$C".chars().count())
    );
    let q1 = "=XLOOKUP(F2,'[货柜 跟踪表.xlsx]Sheet 1'!$A$2:$A$50";
    assert_eq!(
        insert_reference(q1, q1.chars().count(), "'[货柜 跟踪表.xlsx]Sheet 1'!$C$2:$C$50"),
        (
            "=XLOOKUP(F2,'[货柜 跟踪表.xlsx]Sheet 1'!$C$2:$C$50".into(),
            "=XLOOKUP(F2,'[货柜 跟踪表.xlsx]Sheet 1'!$C$2:$C$50".chars().count()
        )
    );

    // F4 循环跨工作簿引用
    let mut f4 = "=XLOOKUP(F2,[货柜跟踪表.xlsx]Sheet1!$A$2:$A$10".to_string();
    let start = "=XLOOKUP(F2,".chars().count();
    let end = f4.chars().count();
    let span = cycle_formula_ref_span(&mut f4, (start, end)).unwrap();
    assert_eq!(f4, "=XLOOKUP(F2,[货柜跟踪表.xlsx]Sheet1!A$2:A$10");
    assert_eq!(span, (start, f4.chars().count()));

    let mut f4_col = "=XLOOKUP(F2,'[货柜 跟踪表.xlsx]Sheet 1'!$A:$A".to_string();
    let f4_col_len = f4_col.chars().count();
    let caret = cycle_formula_ref_at(&mut f4_col, f4_col_len).unwrap();
    assert_eq!(f4_col, "=XLOOKUP(F2,'[货柜 跟踪表.xlsx]Sheet 1'!A:A");
    assert_eq!(caret, f4_col.chars().count());

    // 跨工作簿高亮只命中目标工作簿与工作表，不误伤来源工作簿本地引用与字符串/结构化引用
    let expr = r#"=XLOOKUP(F2,[货柜跟踪表.xlsx]Sheet1!$A:$A,'[货柜跟踪表.xlsx]Sheet1'!$C$2:$C$50,"[货柜跟踪表.xlsx]Sheet1!$D$1")+SUM(Table1[Col])"#;
    let hi = foreign_ref_highlights(expr, "Sheet1", |b| b.eq_ignore_ascii_case("货柜跟踪表.xlsx"));
    assert_eq!(hi.len(), 2);
    assert_eq!(hi[0].0, (0, 0, 1_048_575, 0));
    assert_eq!(&expr[hi[0].1..hi[0].2], "[货柜跟踪表.xlsx]Sheet1!$A:$A");
    assert_eq!(hi[1].0, (1, 2, 49, 2));
    assert_eq!(&expr[hi[1].1..hi[1].2], "'[货柜跟踪表.xlsx]Sheet1'!$C$2:$C$50");
    assert!(foreign_ref_highlights(expr, "Sheet2", |b| b.eq_ignore_ascii_case("货柜跟踪表.xlsx")).is_empty());
}

#[test]
fn ref_color_for_theme_uses_bright_high_contrast_hues_on_dark_themes() {
    use crate::theme::AppTheme;
    let luma = |c: egui::Color32| {
        0.2126 * c.r() as f32 + 0.7152 * c.g() as f32 + 0.0722 * c.b() as f32
    };
    for idx in 0..6 {
        let light = ref_color_for_theme(idx, AppTheme::Light);
        let dark = ref_color_for_theme(idx, AppTheme::Dark);
        let hc = ref_color_for_theme(idx, AppTheme::HighContrast);
        assert_ne!(light, dark, "dark theme ref color {idx} must be brighter than light palette");
        assert!(
            luma(dark) >= 135.0,
            "dark theme ref color {idx} ({dark:?}) must stay luminous on dark grid"
        );
        assert!(
            luma(hc) >= 150.0,
            "high-contrast ref color {idx} ({hc:?}) must stay vivid on black grid"
        );
    }
}

#[test]
fn reference_move_preserves_shape_locks_prefix_axis_and_clamps_bounds() {
    // 1. Move multi-row range inside multi-ref formula & return to origin after crossing deadzone
    let mut buf = "=SUM(C10:C13,C15:C19,C22*C11:C16)".to_string();
    let s = buf.find("C10:C13").unwrap();
    let e = s + "C10:C13".len();
    let press = egui::pos2(200.0, 220.0);
    let mut drag = ReferenceResize::new_move(
        &buf,
        s..e,
        (9, 2, 12, 2),
        (9, 2),
        press,
        egui::vec2(0.0, 2.0),
    );
    assert!(drag.is_move());
    assert!(!drag.should_update(egui::pos2(201.0, 221.0)));
    assert!(drag.should_update(egui::pos2(272.0, 264.0)));
    let caret = drag.update(&mut buf, (11, 3)); // dr=+2, dc=+1
    assert_eq!(buf, "=SUM(D12:D15,C15:C19,C22*C11:C16)");
    assert_eq!(caret, "=SUM(D12:D15".chars().count());
    // Drag back onto original press point: once committed, still updates back to C10:C13
    assert!(drag.should_update(press));
    let caret_back = drag.update(&mut buf, (9, 2));
    assert_eq!(buf, "=SUM(C10:C13,C15:C19,C22*C11:C16)");
    assert_eq!(caret_back, "=SUM(C10:C13".chars().count());

    // 2. Single cell stays single cell and preserves `$` locks
    let mut single = "=SUM(C10:C13,$C$22*C11:C16)".to_string();
    let s = single.find("$C$22").unwrap();
    let e = s + "$C$22".len();
    let mut drag = ReferenceResize::new_move(
        &single,
        s..e,
        (21, 2, 21, 2),
        (21, 2),
        press,
        egui::Vec2::ZERO,
    );
    drag.update(&mut single, (19, 4)); // dr=-2, dc=+2
    assert_eq!(single, "=SUM(C10:C13,$E$20*C11:C16)");

    // 3. Reversed endpoints, UTF-8 sheet prefix, and mixed locks
    let mut mixed = "=SUM('销售明细'!$D$5:B$2)+1".to_string();
    let tok = "'销售明细'!$D$5:B$2";
    let s = mixed.find(tok).unwrap();
    let e = s + tok.len();
    let mut drag = ReferenceResize::new_move(
        &mixed,
        s..e,
        (1, 1, 4, 3),
        (2, 2),
        press,
        egui::Vec2::ZERO,
    );
    drag.update(&mut mixed, (4, 3)); // dr=+2, dc=+1
    assert_eq!(mixed, "=SUM('销售明细'!$E$7:C$4)+1");
    // Clamp at top-left without shrinking 4x3 shape
    drag.update(&mut mixed, (0, 0)); // dr=-2, dc=-2 -> clamps to r=0..3, c=0..2
    assert_eq!(mixed, "=SUM('销售明细'!$C$4:A$1)+1");
    // Clamp at bottom-right without shrinking 4x3 shape
    drag.update(&mut mixed, (MAX_REF_ROW, MAX_REF_COL));
    assert_eq!(mixed, "=SUM('销售明细'!$XFD$1048576:XFB$1048573)+1");

    // 4. Whole-column moves horizontally only & clamps cleanly
    let mut wcol = "=SUM($C:$D)".to_string();
    let s = wcol.find("$C:$D").unwrap();
    let e = s + "$C:$D".len();
    let mut drag = ReferenceResize::new_move(
        &wcol,
        s..e,
        (0, 2, MAX_REF_ROW, 3),
        (50, 2),
        press,
        egui::Vec2::ZERO,
    );
    drag.update(&mut wcol, (99, 4)); // dr=+49 ignored, dc=+2
    assert_eq!(wcol, "=SUM($E:$F)");
    drag.update(&mut wcol, (99, MAX_REF_COL));
    assert_eq!(wcol, "=SUM($XFC:$XFD)");

    // 5. Whole-row moves vertically only & clamps cleanly
    let mut wrow = "=SUM(2:$5)".to_string();
    let s = wrow.find("2:$5").unwrap();
    let e = s + "2:$5".len();
    let mut drag = ReferenceResize::new_move(
        &wrow,
        s..e,
        (1, 0, 4, MAX_REF_COL),
        (2, 10),
        press,
        egui::Vec2::ZERO,
    );
    drag.update(&mut wrow, (4, 99)); // dr=+2, dc=+89 ignored
    assert_eq!(wrow, "=SUM(4:$7)");
    drag.update(&mut wrow, (MAX_REF_ROW, 99));
    assert_eq!(wrow, "=SUM(1048573:$1048576)");
}
