//! 公式里的引用改写：插行删行之后，公式里的 A1、$B$2、A1:C5、A:A、1:3 要跟着动。
//!
//! 这不是简单的字符串替换——必须跳过字符串字面量（`"A1"` 不能动）、
//! 跳过函数名（`LOG10(` 不是单元格）、认出引号包着的表名（`'我的 表'!A1`）。
//!
//! 插删行列时绝对引用也平移（`$A$1` 插行后变 `$A$2`）；复制时则分别遵守
//! 行、列的 `$` 锁定。引用落进被删掉的区域或复制后越界时变成 `#REF!`。

use crate::model::col_label;
mod pivot_move;
pub use pivot_move::relocate_pivot_report;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Row,
    Col,
}

/// 一次平移
#[derive(Clone, Debug)]
pub struct Shift {
    pub axis: Axis,
    /// 起始下标（0 基）
    pub at: u32,
    pub n: u32,
    pub delete: bool,
    /// 被改的工作表名（用于判断带表名的引用要不要动）
    pub target_sheet: String,
    /// 公式所在的工作表名
    pub own_sheet: String,
    /// 平移模式（复制粘贴用）：(行偏移, 列偏移)，设了就忽略 at/n/delete
    pub translate: Option<(i64, i64)>,
    /// 只影响这些行（插入/删除单元格用）
    pub row_filter: Option<(u32, u32)>,
    /// 只影响这些列（插入/删除单元格用）
    pub col_filter: Option<(u32, u32)>,
}

impl Default for Shift {
    fn default() -> Self {
        Self {
            axis: Axis::Row,
            at: 0,
            n: 0,
            delete: false,
            target_sheet: String::new(),
            own_sheet: String::new(),
            translate: None,
            row_filter: None,
            col_filter: None,
        }
    }
}

impl Shift {
    #[inline]
    pub fn axis_limit(&self) -> u32 {
        match self.axis {
            Axis::Row => crate::sync::MAX_ROWS,
            Axis::Col => crate::sync::MAX_COLS,
        }
    }

    /// 区间平移：删除时区间会「收缩」而不是整体报废（A:C 删掉 A 列 → A:B）
    pub fn map_range(&self, a: u32, b: u32) -> Option<(u32, u32)> {
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        if !self.delete {
            return Some((self.map(a)?, self.map(b)?));
        }
        let del_end = self.at.saturating_add(self.n); // 不含
        // 完全在被删区之前
        if b < self.at {
            return Some((a, b));
        }
        // 完全在被删区之后
        if a >= del_end {
            return Some((a - self.n, b - self.n));
        }
        // at=0 时不能靠 at-1 判断是否还有剩余：饱和减法会把空区间变成第 1 行。
        if a >= self.at && b < del_end {
            return None;
        }
        // 被删掉之后剩下的最小/最大下标
        let new_a = if a < self.at { a } else { self.at };
        let new_b = if b >= del_end { b - self.n } else { self.at.saturating_sub(1) };
        if new_a > new_b {
            return None;
        }
        Some((new_a, new_b))
    }

    /// Bounded coordinate map aligned with `CoordTransform::map_index` (`< MAX_ROWS` / `< MAX_COLS`).
    pub fn map_bounded(&self, v: u32) -> Option<u32> {
        let limit = self.axis_limit();
        if v >= limit {
            return None;
        }
        if self.delete {
            if v < self.at {
                Some(v)
            } else if v < self.at.saturating_add(self.n) {
                None
            } else {
                Some(v - self.n)
            }
        } else if v >= self.at {
            v.checked_add(self.n).filter(|&nv| nv < limit)
        } else {
            Some(v)
        }
    }

    /// Bounded inclusive range map aligned with `CoordTransform::map_range` (`< MAX_ROWS` / `< MAX_COLS`).
    pub fn map_range_bounded(&self, a: u32, b: u32) -> Option<(u32, u32)> {
        let limit = self.axis_limit();
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        if b >= limit {
            return None;
        }
        if !self.delete {
            return Some((self.map_bounded(a)?, self.map_bounded(b)?));
        }
        self.map_range(a, b).filter(|&(_, hi)| hi < limit)
    }

    /// 一个下标平移到哪；None 表示落进被删的区间
    pub fn map(&self, v: u32) -> Option<u32> {
        if self.delete {
            if v < self.at {
                Some(v)
            } else if v < self.at.saturating_add(self.n) {
                None
            } else {
                Some(v - self.n)
            }
        } else if v >= self.at {
            Some(v + self.n)
        } else {
            Some(v)
        }
    }
}

/// A sorted list of insertions is expressed in the original row coordinates.
pub(crate) struct MappedShift<'a> {
    pub shift: &'a Shift,
    pub insertions: &'a [u32],
}

impl std::ops::Deref for MappedShift<'_> {
    type Target = Shift;
    fn deref(&self) -> &Shift { self.shift }
}

impl MappedShift<'_> {
    pub fn map(&self, pos: u32) -> Option<u32> {
        if self.insertions.is_empty() { return self.shift.map(pos); }
        pos.checked_add(self.insertions.partition_point(|&at| at <= pos) as u32)
    }

    pub fn map_range(&self, a: u32, b: u32) -> Option<(u32, u32)> {
        if self.insertions.is_empty() { return self.shift.map_range(a, b); }
        Some((self.map(a.min(b))?, self.map(a.max(b))?))
    }

    /// Bounded coordinate map aligned with `CoordTransform::map_index` (`< MAX_ROWS` / `< MAX_COLS`).
    pub fn map_bounded(&self, pos: u32) -> Option<u32> {
        if self.insertions.is_empty() {
            return self.shift.map_bounded(pos);
        }
        let limit = self.shift.axis_limit();
        if pos >= limit {
            return None;
        }
        let delta = self.insertions.partition_point(|&at| at <= pos) as u32;
        pos.checked_add(delta).filter(|&v| v < limit)
    }

    /// Bounded inclusive range map aligned with `CoordTransform::map_range` (`< MAX_ROWS` / `< MAX_COLS`).
    pub fn map_range_bounded(&self, a: u32, b: u32) -> Option<(u32, u32)> {
        if self.insertions.is_empty() {
            return self.shift.map_range_bounded(a, b);
        }
        Some((self.map_bounded(a.min(b))?, self.map_bounded(a.max(b))?))
    }
    fn last_index(&self) -> u32 {
        match self.axis { Axis::Row => 1_048_575, Axis::Col => 16_383 }
    }

    fn map_reference(&self, index: u32) -> Option<u32> {
        self.map(index).filter(|&r| r <= self.last_index())
    }

    fn map_reference_range(&self, a: u32, b: u32) -> Option<(u32, u32)> {
        let (first, last) = self.map_range(a, b)?;
        (first <= self.last_index()).then_some((first, last.min(self.last_index())))
    }
}

/// 匹配外部工作簿引用限定符里的工作簿标识（`[1]`、`[货柜追踪.xlsx]`、路径等）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExternalBookMatcher {
    /// 目标工作簿在当前工作簿 `wb.links` 中对应的 1 基链接序号（`ExternalBook::index`）。
    pub indices: Vec<usize>,
    /// 对应外部链接的 `target`、`file_name` 与 `abs`（用于公式中直接写文件名/路径的引用）。
    pub targets: Vec<String>,
    pub file_names: Vec<String>,
    pub abs_urls: Vec<String>,
}

impl ExternalBookMatcher {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.indices.is_empty()
            && self.targets.is_empty()
            && self.file_names.is_empty()
            && self.abs_urls.is_empty()
    }

    fn norm_book_path(s: &str) -> String {
        let mut t = s.trim();
        if let Some(rest) = t.strip_prefix("file:///") {
            t = rest;
        } else if let Some(rest) = t.strip_prefix("file://") {
            t = rest;
        }
        t.replace('/', "\\")
    }

    /// 判断公式限定符中解码后的工作簿标识（如 `"1"`、`"货柜追踪.xlsx"`、`"D:\\dir\\a.xlsx"`）
    /// 是否命中当前源工作簿。
    pub fn matches(&self, book_tok: &str) -> bool {
        let n = book_tok.trim();
        if n.is_empty() {
            return false;
        }
        if let Ok(idx) = n.parse::<usize>() {
            return self.indices.contains(&idx);
        }
        let n_norm = Self::norm_book_path(n);
        if self.targets.iter().any(|t| {
            crate::path_norm::eq_nfc_case_insensitive(t, n)
                || crate::path_norm::eq_nfc_case_insensitive(&Self::norm_book_path(t), &n_norm)
        }) || self.abs_urls.iter().any(|a| {
            crate::path_norm::eq_nfc_case_insensitive(a, n)
                || crate::path_norm::eq_nfc_case_insensitive(&Self::norm_book_path(a), &n_norm)
        }) {
            return true;
        }
        if !n.contains('/') && !n.contains('\\') {
            return self
                .file_names
                .iter()
                .any(|f| crate::path_norm::eq_nfc_case_insensitive(f, n));
        }
        false
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExtSheetPart {
    WorkbookScoped,
    Single(String),
    ThreeD(String, String),
}

pub(crate) struct ParsedExtQualifier {
    pub(crate) after_bang: usize,
    pub(crate) book_tok: String,
    pub(crate) sheet_part: ExtSheetPart,
    pub(crate) whole_quoted: bool,
    pub(crate) raw_book_prefix: String,
}

#[derive(Clone, Copy, Debug)]
enum QualRef<'a> {
    Own,
    LocalSheet(&'a str),
    ExternalSheet(&'a str, &'a str),
    ExternalOr3D,
}

/// 内部轴映射器：统一支持普通结构位移、批量插入，以及整行/整列移动的区间置换。
enum AxisMapperKind<'a> {
    Mapped(&'a MappedShift<'a>),
    Biff8RowInsert(&'a MappedShift<'a>),
    Permute {
        shift: &'a Shift,
        from: u32,
        n: u32,
        at: u32,
    },
    LiftBiff8Bottom {
        shift: &'a Shift,
        extra: u32,
    },
}

struct AxisMapper<'a> {
    kind: AxisMapperKind<'a>,
    ext_book: Option<&'a ExternalBookMatcher>,
    translate_target_only: bool,
    /// Only `$` positions follow the edit. Relative ones keep their distance to the formula.
    locked_only: bool,
}

impl<'a> AxisMapper<'a> {
    #[inline]
    fn mapped(ms: &'a MappedShift<'a>) -> Self {
        Self { kind: AxisMapperKind::Mapped(ms), ext_book: None, translate_target_only: false, locked_only: false }
    }

    #[inline]
    fn mapped_ext(ms: &'a MappedShift<'a>, ext_book: Option<&'a ExternalBookMatcher>) -> Self {
        Self { kind: AxisMapperKind::Mapped(ms), ext_book, translate_target_only: false, locked_only: false }
    }

    #[inline]
    fn biff8_row_insert(ms: &'a MappedShift<'a>) -> Self {
        Self { kind: AxisMapperKind::Biff8RowInsert(ms), ext_book: None, translate_target_only: false, locked_only: false }
    }

    #[inline]
    fn permute(
        shift: &'a Shift,
        from: u32,
        n: u32,
        at: u32,
        ext_book: Option<&'a ExternalBookMatcher>,
    ) -> Self {
        Self { kind: AxisMapperKind::Permute { shift, from, n, at }, ext_book, translate_target_only: false, locked_only: false }
    }

    #[inline]
    fn lift_biff8_bottom(shift: &'a Shift, extra: u32) -> Self {
        Self { kind: AxisMapperKind::LiftBiff8Bottom { shift, extra }, ext_book: None, translate_target_only: false, locked_only: false }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AxisMove {
    pub axis: Axis,
    pub from: u32,
    pub n: u32,
    pub at: u32,
}

impl AxisMove {
    /// Convert the UI insertion line (in the original sheet) to a final coordinate.
    pub fn from_drop(axis: Axis, from: u32, n: u32, drop: u32) -> Option<Self> {
        let limit = match axis { Axis::Row => crate::sync::MAX_ROWS, Axis::Col => crate::sync::MAX_COLS };
        let end = from.checked_add(n)?;
        if n == 0 || end > limit || drop > limit || (from..=end).contains(&drop) { return None; }
        Some(Self { axis, from, n, at: if drop > from { drop - n } else { drop } })
    }

    pub fn inverse(self) -> Self { Self { from: self.at, at: self.from, ..self } }

    pub fn rewrite(self, text: &str, target: &str, owner: &str) -> String {
        permute_axis(text, self.axis, self.from, self.n, self.at, target, owner)
    }

    /// Map the complete set, including interior breakpoints. Separated pieces cannot
    /// serve as one rectangular external-data binding.
    pub fn contiguous_range(self, first: u32, last: u32) -> Option<(u32, u32)> {
        let map = |v| permute_index(v, self.from, self.n, self.at);
        let mut lo = map(first).min(map(last));
        let mut hi = map(first).max(map(last));
        for edge in [self.from.min(self.at), self.from, self.from + self.n, self.from.max(self.at) + self.n] {
            if first < edge && edge <= last {
                for point in [map(edge - 1), map(edge)] {
                    lo = lo.min(point);
                    hi = hi.max(point);
                }
            }
        }
        (hi - lo == last - first).then_some((lo, hi))
    }
}

pub(crate) fn permute_index(pos: u32, from: u32, n: u32, at: u32) -> u32 {
    let lo = from.min(at);
    let hi = (from + n).max(at + n);
    if pos < lo || pos >= hi {
        pos
    } else if pos >= from && pos < from + n {
        at + (pos - from)
    } else if at > from {
        pos - n
    } else {
        pos + n
    }
}

impl std::ops::Deref for AxisMapper<'_> {
    type Target = Shift;
    fn deref(&self) -> &Shift {
        match &self.kind {
            AxisMapperKind::Mapped(ms) | AxisMapperKind::Biff8RowInsert(ms) => ms.shift,
            AxisMapperKind::Permute { shift, .. } | AxisMapperKind::LiftBiff8Bottom { shift, .. } => shift,
        }
    }
}

impl AxisMapper<'_> {
    fn map_reference(&self, index: u32) -> Option<u32> {
        match &self.kind {
            AxisMapperKind::Mapped(ms) | AxisMapperKind::Biff8RowInsert(ms) => ms.map_reference(index),
            AxisMapperKind::Permute { from, n, at, .. } => Some(permute_index(index, *from, *n, *at)),
            AxisMapperKind::LiftBiff8Bottom { .. } => Some(index),
        }
    }

    /// Map a range `[a, b]` along the active axis. Returns `(mapped_a, mapped_b, swapped)` where
    /// `swapped == true` indicates the returned pair inverted the original `(a, b)` endpoint order
    /// (e.g. normalizing a reversed range `5:2` -> `2:5`, or a permutation moving `a` past `b`),
    /// so callers MUST swap the corresponding axis `$` absolute flags to keep locks on their
    /// original endpoints.
    fn map_reference_range(&self, a: u32, b: u32) -> Option<(u32, u32, bool)> {
        match &self.kind {
            AxisMapperKind::Mapped(ms) => {
                let (lo, hi) = ms.map_reference_range(a, b)?;
                Some((lo, hi, a > b))
            }
            AxisMapperKind::Biff8RowInsert(ms) => {
                let (first, last) = ms.map_reference_range(a, b)?;
                let bottom = u32::from(u16::MAX);
                // Only an existing range ending at the BIFF8 grid edge is pinned.
                // Never project a typed overflow or silently move an off-grid start.
                let (lo, hi) = if a.min(b) == 0 && a.max(b) == bottom {
                    (0, bottom)
                } else if a.max(b) == bottom && first <= bottom {
                    (first, last.min(bottom))
                } else {
                    (first, last)
                };
                Some((lo, hi, a > b))
            }
            AxisMapperKind::Permute { from, n, at, .. } => {
                let (rlo, rhi) = if a <= b { (a, b) } else { (b, a) };
                let lo = (*from).min(*at);
                let hi = (*from + *n).max(*at + *n);
                if rhi < lo || rlo >= hi {
                    // 完全落在置换区间外：保持原序不变
                    return Some((a, b, false));
                }
                if rlo <= lo && rhi >= hi - 1 {
                    // 完整覆盖整个置换区间：包含的行列集合不变，保持原序不变
                    return Some((a, b, false));
                }
                let na = permute_index(a, *from, *n, *at);
                let nb = permute_index(b, *from, *n, *at);
                if na <= nb {
                    Some((na, nb, false))
                } else {
                    Some((nb, na, true))
                }
            }
            AxisMapperKind::LiftBiff8Bottom { extra, .. } => {
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                let nhi = if hi == u32::from(u16::MAX) {
                    hi.saturating_add(*extra).min(crate::sync::MAX_ROWS - 1)
                } else {
                    hi
                };
                Some(if a <= b { (lo, nhi, false) } else { (nhi, lo, false) })
            }
        }
    }
}

#[inline]
fn is_ascii_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'\\' | b'?')
}

#[inline]
fn utf8_char_at(b: &[u8], i: usize) -> Option<(char, usize)> {
    let b0 = *b.get(i)?;
    if b0 < 0x80 {
        return Some((b0 as char, 1));
    }
    let len = if (b0 & 0xE0) == 0xC0 {
        2
    } else if (b0 & 0xF0) == 0xE0 {
        3
    } else if (b0 & 0xF8) == 0xF0 {
        4
    } else {
        return None;
    };
    let slice = b.get(i..i + len)?;
    let s = std::str::from_utf8(slice).ok()?;
    s.chars().next().map(|ch| (ch, len))
}

#[inline]
fn utf8_char_before(b: &[u8], i: usize) -> Option<char> {
    if i == 0 || i > b.len() {
        return None;
    }
    let last = b[i - 1];
    if last < 0x80 {
        return Some(last as char);
    }
    let mut start = i - 1;
    let min_start = i.saturating_sub(4);
    while start > min_start && (b[start] & 0xC0) == 0x80 {
        start -= 1;
    }
    let s = std::str::from_utf8(&b[start..i]).ok()?;
    let mut chars = s.chars();
    let ch = chars.next()?;
    if chars.next().is_none() {
        Some(ch)
    } else {
        None
    }
}

#[inline]
fn ident_char_len_at(b: &[u8], i: usize) -> Option<usize> {
    let c = *b.get(i)?;
    if c < 0x80 {
        is_ascii_ident_byte(c).then_some(1)
    } else {
        let (ch, len) = utf8_char_at(b, i)?;
        crate::formula::is_unicode_ident_continue(ch).then_some(len)
    }
}

#[inline]
fn bare_sheet_char_len_at(b: &[u8], i: usize) -> Option<usize> {
    let c = *b.get(i)?;
    if c < 0x80 {
        (c.is_ascii_alphanumeric() || c == b'_' || c == b'.').then_some(1)
    } else {
        let (ch, len) = utf8_char_at(b, i)?;
        crate::formula::is_unicode_ident_continue(ch).then_some(len)
    }
}

#[inline]
fn is_ident_start_at(b: &[u8], i: usize) -> bool {
    let Some(&c) = b.get(i) else {
        return false;
    };
    if c < 0x80 {
        c.is_ascii_alphabetic() || c == b'_'
    } else {
        utf8_char_at(b, i).is_some_and(|(ch, _)| crate::formula::is_unicode_ident_start(ch))
    }
}

#[inline]
fn is_ident_at(b: &[u8], i: usize) -> bool {
    ident_char_len_at(b, i).is_some()
}

#[inline]
fn is_ident_before(b: &[u8], i: usize) -> bool {
    if i == 0 {
        return false;
    }
    let prev = b[i - 1];
    if prev < 0x80 {
        is_ascii_ident_byte(prev)
    } else {
        utf8_char_before(b, i).is_some_and(crate::formula::is_unicode_ident_continue)
    }
}

#[inline]
fn skip_ident_chars(b: &[u8], mut i: usize) -> usize {
    while let Some(len) = ident_char_len_at(b, i) {
        i += len;
    }
    i
}

#[inline]
fn skip_ident_or_dollar_chars(b: &[u8], mut i: usize) -> usize {
    while let Some(&c) = b.get(i) {
        if c == b'$' {
            i += 1;
        } else if let Some(len) = ident_char_len_at(b, i) {
            i += len;
        } else {
            break;
        }
    }
    i
}

fn col_index(letters: &[u8]) -> Option<u32> {
    let mut v: u32 = 0;
    for b in letters {
        let d = b.to_ascii_uppercase();
        if !d.is_ascii_uppercase() {
            return None;
        }
        v = v.checked_mul(26)?.checked_add((d - b'A') as u32 + 1)?;
        if v > 16_384 {
            return None;
        }
    }
    Some(v - 1)
}

#[inline]
fn row_index(digits: &[u8]) -> Option<u32> {
    if digits.is_empty() {
        return None;
    }
    let mut v: u32 = 0;
    for &d in digits {
        if !d.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((d - b'0') as u32)?;
        if v > 1_048_576 {
            return None;
        }
    }
    v.checked_sub(1)
}

/// Stack buffer for formatted cell/range/row/col references (max `$XFD$1048576:$XFD$1048576` = 25 B).
struct RefBuf {
    buf: [u8; 32],
    len: u8,
}

impl RefBuf {
    #[inline]
    fn new() -> Self {
        Self {
            buf: [0; 32],
            len: 0,
        }
    }

    #[inline]
    fn push_byte(&mut self, b: u8) {
        let idx = self.len as usize;
        debug_assert!(idx < self.buf.len());
        self.buf[idx] = b;
        self.len = (idx + 1) as u8;
    }

    #[inline]
    fn push_bytes(&mut self, s: &[u8]) {
        let idx = self.len as usize;
        debug_assert!(idx + s.len() <= self.buf.len());
        self.buf[idx..idx + s.len()].copy_from_slice(s);
        self.len = (idx + s.len()) as u8;
    }

    #[inline]
    fn push_col(&mut self, col: u32) {
        let mut n = col + 1;
        let mut tmp = [0u8; 4];
        let mut k = 0usize;
        while n > 0 {
            n -= 1;
            tmp[k] = b'A' + (n % 26) as u8;
            n /= 26;
            k += 1;
        }
        while k > 0 {
            k -= 1;
            self.push_byte(tmp[k]);
        }
    }

    #[inline]
    fn push_u32(&mut self, mut v: u32) {
        let mut tmp = [0u8; 10];
        let mut idx = 10usize;
        loop {
            idx -= 1;
            tmp[idx] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        self.push_bytes(&tmp[idx..]);
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len as usize]
    }
}

enum RefChange {
    Unchanged,
    Replaced(RefBuf),
    ReplacedRangeWithQual {
        lhs: RefBuf,
        repeated_qual: (usize, usize),
        rhs: RefBuf,
    },
}

struct ParsedRef {
    /// 结束位置（不含）
    end: usize,
    change: RefChange,
}

impl ParsedRef {
    #[inline]
    fn unchanged(end: usize) -> Self {
        Self {
            end,
            change: RefChange::Unchanged,
        }
    }

    #[inline]
    fn from_buf(b: &[u8], start: usize, end: usize, rb: RefBuf) -> Self {
        if rb.as_bytes() == &b[start..end] {
            Self::unchanged(end)
        } else {
            Self {
                end,
                change: RefChange::Replaced(rb),
            }
        }
    }

    #[inline]
    fn from_range_with_qual(
        b: &[u8],
        start: usize,
        colon: usize,
        qual_end: usize,
        end: usize,
        lhs: RefBuf,
        rhs: RefBuf,
    ) -> Self {
        if lhs.as_bytes() == &b[start..colon] && rhs.as_bytes() == &b[qual_end..end] {
            Self::unchanged(end)
        } else {
            Self {
                end,
                change: RefChange::ReplacedRangeWithQual {
                    lhs,
                    repeated_qual: (colon, qual_end),
                    rhs,
                },
            }
        }
    }
}

/// If `qual` is a sheet qualifier and `b[q..]` begins with an identical sheet qualifier
/// terminated by `!`, return the byte offset immediately after `!`.
fn match_repeated_qualifier(
    b: &[u8],
    formula: &str,
    q: usize,
    qual: QualRef<'_>,
) -> Option<usize> {
    match qual {
        QualRef::LocalSheet(ref_sheet) => {
            let end = consume_sheet_atom(b, q)?;
            if b.get(end) != Some(&b'!') {
                return None;
            }
            let raw = &formula[q..end];
            let unquoted = raw
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
                .map(|s| s.replace("''", "'"));
            let name = unquoted.as_deref().unwrap_or(raw);
            name.eq_ignore_ascii_case(ref_sheet).then_some(end + 1)
        }
        QualRef::ExternalSheet(book, ref_sheet) => {
            let p = parse_quoted_ext_qualifier(b, formula, q)
                .or_else(|| parse_ext_qualifier(b, formula, q))?;
            if p.book_tok.eq_ignore_ascii_case(book)
                && matches!(&p.sheet_part, ExtSheetPart::Single(s) if s.eq_ignore_ascii_case(ref_sheet))
            {
                Some(p.after_bang)
            } else {
                None
            }
        }
        QualRef::Own | QualRef::ExternalOr3D => None,
    }
}

/// Advance past a balanced `[...]` group starting at `b[i] == b'['`, honoring
/// Excel's single-quote escape (`'x`) inside structured references with full UTF-8 safety.
/// Returns `(end_offset, closed)`.
pub(crate) fn skip_bracket_group_checked(b: &[u8], s: &str, mut i: usize) -> (usize, bool) {
    let mut depth = 0usize;
    while i < b.len() {
        if b[i] == b'\'' {
            i += 1;
            if i < b.len() {
                i += s[i..].chars().next().map_or(1, char::len_utf8);
            }
            continue;
        }
        match b[i] {
            b'[' => depth += 1,
            b']' => depth -= 1,
            _ => {}
        }
        i += 1;
        if depth == 0 {
            return (i, true);
        }
    }
    (i, depth == 0)
}

/// Advance past a balanced `[...]` group starting at `b[i] == b'['`, honoring
/// Excel's single-quote escape (`'x`) inside structured references with full UTF-8 safety.
pub(crate) fn skip_bracket_group(b: &[u8], s: &str, i: usize) -> usize {
    skip_bracket_group_checked(b, s, i).0
}

fn translated_axis(value: u32, offset: i64, absolute: bool, limit: i64) -> Option<u32> {
    let value = (value as i64).checked_add(if absolute { 0 } else { offset })?;
    (0..limit).contains(&value).then_some(value as u32)
}

/// 整行引用也保留每一端自己的锁定标记；列方向偏移不影响它。
fn parse_row_ref(
    b: &[u8],
    formula: &str,
    start: usize,
    sh: &AxisMapper,
    qualified: QualRef<'_>,
) -> Option<ParsedRef> {
    let mut i = start;
    let abs1 = b.get(i) == Some(&b'$');
    i += usize::from(abs1);
    let first = i;
    while b.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let r1 = row_index(&b[first..i])?;
    if b.get(i) != Some(&b':') {
        return None;
    }
    let colon = i;
    let repeated_end = match_repeated_qualifier(b, formula, colon + 1, qualified);
    i = repeated_end.unwrap_or(colon + 1);
    let abs2 = b.get(i) == Some(&b'$');
    i += usize::from(abs2);
    let second = i;
    while b.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let r2 = row_index(&b[second..i])?;
    if b.get(i).is_some_and(|c| *c == b'$' || *c == b'!') || is_ident_at(b, i) {
        return None;
    }
    if !mapper_applies(sh, qualified)
        || (sh.translate.is_none()
            && (sh.axis != Axis::Row
                || sh.col_filter.is_some_and(|(a, b)| a > 0 || b < crate::sync::MAX_COLS - 1)))
    {
        return Some(ParsedRef::unchanged(i));
    }
    let mapped = match sh.translate {
        Some((dr, _)) => translated_axis(r1, dr, abs1, 1_048_576)
            .zip(translated_axis(r2, dr, abs2, 1_048_576))
            .map(|(a, b)| (a, b, false)),
        None if sh.locked_only => {
            let end = |r, locked| if locked { sh.map_reference(r) } else { Some(r) };
            end(r1, abs1).zip(end(r2, abs2)).map(|(a, b)| (a, b, false))
        }
        None => sh.map_reference_range(r1, r2),
    };
    match mapped {
        Some((nr1, nr2, swapped)) => {
            let (out_abs1, out_abs2) = if swapped { (abs2, abs1) } else { (abs1, abs2) };
            if let Some(q_end) = repeated_end {
                let mut lhs = RefBuf::new();
                if out_abs1 {
                    lhs.push_byte(b'$');
                }
                lhs.push_u32(nr1 + 1);
                let mut rhs = RefBuf::new();
                if out_abs2 {
                    rhs.push_byte(b'$');
                }
                rhs.push_u32(nr2 + 1);
                Some(ParsedRef::from_range_with_qual(b, start, colon, q_end, i, lhs, rhs))
            } else {
                let mut rb = RefBuf::new();
                if out_abs1 {
                    rb.push_byte(b'$');
                }
                rb.push_u32(nr1 + 1);
                rb.push_byte(b':');
                if out_abs2 {
                    rb.push_byte(b'$');
                }
                rb.push_u32(nr2 + 1);
                Some(ParsedRef::from_buf(b, start, i, rb))
            }
        }
        None => {
            let mut end = i;
            if b.get(end) == Some(&b'#') {
                end += 1;
            }
            let mut rb = RefBuf::new();
            rb.push_bytes(b"#REF!");
            Some(ParsedRef::from_buf(b, start, end, rb))
        }
    }
}

/// Skip whitespace on both sides of a colon, without consuming an
/// intersection space in formulas without the range operator.
fn range_rhs(formula: &str, after_left: usize) -> Option<(usize, usize)> {
    let tail = formula[after_left..].trim_start();
    let after = tail.strip_prefix(':')?.trim_start();
    Some((formula.len() - tail.len(), formula.len() - after.len()))
}

/// 解析一个单元格引用或区域；识别但不需改动的引用也返回 `Unchanged`，以消费表名限定符。
fn parse_ref(
    b: &[u8],
    formula: &str,
    start: usize,
    sh: &AxisMapper,
    qualified_sheet: QualRef<'_>,
) -> Option<ParsedRef> {
    let mut i = start;
    let d1 = if b.get(i) == Some(&b'$') {
        i += 1;
        true
    } else {
        false
    };
    let ls = i;
    while i < b.len() && b[i].is_ascii_alphabetic() {
        i += 1;
    }
    let letters = &b[ls..i];
    if letters.is_empty() {
        return parse_row_ref(b, formula, start, sh, qualified_sheet);
    }
    if letters.len() > 3 {
        return None;
    }
    let d2 = if b.get(i) == Some(&b'$') {
        i += 1;
        true
    } else {
        false
    };
    let ds = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let digits = &b[ds..i];

    // 整列引用 A:C
    if digits.is_empty() {
        if b.get(i) == Some(&b':') {
            let colon = i;
            let repeated_end = match_repeated_qualifier(b, formula, colon + 1, qualified_sheet);
            let mut j = repeated_end.unwrap_or(colon + 1);
            let d3 = b.get(j) == Some(&b'$');
            j += usize::from(d3);
            let ls2 = j;
            while j < b.len() && b[j].is_ascii_alphabetic() {
                j += 1;
            }
            if j > ls2 && j - ls2 <= 3 {
                if b.get(j).is_some_and(|c| *c == b'$' || *c == b'!') || is_ident_at(b, j) {
                    return None;
                }
                if let (Some(c1), Some(c2)) = (col_index(letters), col_index(&b[ls2..j])) {
                    if (sh.translate.is_none()
                        && (sh.axis != Axis::Col
                            || sh.row_filter.is_some_and(|(a, b)| a > 0 || b < crate::sync::MAX_ROWS - 1)))
                        || !mapper_applies(sh, qualified_sheet)
                    {
                        return Some(ParsedRef::unchanged(j));
                    }
                    let mapped = match sh.translate {
                        Some((_, dc)) => translated_axis(c1, dc, d1, 16_384)
                            .zip(translated_axis(c2, dc, d3, 16_384))
                            .map(|(a, b)| (a, b, false)),
                        None => sh.map_reference_range(c1, c2),
                    };
                    return match mapped {
                        Some((x, y, swapped)) => {
                            let (out_d1, out_d3) = if swapped { (d3, d1) } else { (d1, d3) };
                            if let Some(q_end) = repeated_end {
                                let mut lhs = RefBuf::new();
                                if out_d1 {
                                    lhs.push_byte(b'$');
                                }
                                lhs.push_col(x);
                                let mut rhs = RefBuf::new();
                                if out_d3 {
                                    rhs.push_byte(b'$');
                                }
                                rhs.push_col(y);
                                Some(ParsedRef::from_range_with_qual(
                                    b, start, colon, q_end, j, lhs, rhs,
                                ))
                            } else {
                                let mut rb = RefBuf::new();
                                if out_d1 {
                                    rb.push_byte(b'$');
                                }
                                rb.push_col(x);
                                rb.push_byte(b':');
                                if out_d3 {
                                    rb.push_byte(b'$');
                                }
                                rb.push_col(y);
                                Some(ParsedRef::from_buf(b, start, j, rb))
                            }
                        }
                        None => {
                            let mut end = j;
                            if b.get(end) == Some(&b'#') {
                                end += 1;
                            }
                            let mut rb = RefBuf::new();
                            rb.push_bytes(b"#REF!");
                            Some(ParsedRef::from_buf(b, start, end, rb))
                        }
                    };
                }
            }
        }
        return None;
    }

    // 函数名（LOG10( 之类）或表名限定（Q1! 之类）不是单元格引用
    if crate::call_follows(&formula[i..]) || matches!(b.get(i), Some(b'$' | b'!')) || is_ident_at(b, i) {
        return None;
    }
    // 前面紧挨着字母/数字说明是更长标识符的一部分
    if is_ident_before(b, start) {
        return None;
    }

    let c1 = col_index(letters)?;
    let r1 = row_index(digits)?;
    // 区域：A1:B2 或 Sheet2!A1:Sheet2!B5；若 `:` 后不是有效单元格终点（如 `A1:INDEX(...)`），
    // 回落到独立处理左侧单元格 `A1` 而不是直接放弃。
    if let Some((colon, rhs)) = range_rhs(formula, i) {
        let repeated_end = match_repeated_qualifier(b, formula, rhs, qualified_sheet);
        let mut j = repeated_end.unwrap_or(rhs);
        let d3 = if b.get(j) == Some(&b'$') {
            j += 1;
            true
        } else {
            false
        };
        let ls2 = j;
        while j < b.len() && b[j].is_ascii_alphabetic() {
            j += 1;
        }
        let letters2 = &b[ls2..j];
        let d4 = if b.get(j) == Some(&b'$') {
            j += 1;
            true
        } else {
            false
        };
        let ds2 = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if !letters2.is_empty()
            && !b[ds2..j].is_empty()
            && !crate::call_follows(&formula[j..])
            && !matches!(b.get(j), Some(b'$' | b'!'))
            && !is_ident_at(b, j)
            && let (Some(c2), Some(r2)) = (col_index(letters2), row_index(&b[ds2..j]))
        {
            if !mapper_applies(sh, qualified_sheet) {
                return Some(ParsedRef::unchanged(j));
            }
            let none2 = (None::<u32>, None::<u32>);
            if sh.translate.is_none() && (!allowed(sh, r1, c1) || !allowed(sh, r2, c2)) {
                return Some(ParsedRef::unchanged(j));
            }
            let (p1, p2, out_d1, out_d2, out_d3, out_d4) = if sh.translate.is_some() || sh.locked_only {
                (
                    apply(sh, r1, c1, d2, d1),
                    apply(sh, r2, c2, d4, d3),
                    d1,
                    d2,
                    d3,
                    d4,
                )
            } else if sh.axis == Axis::Row {
                // 已经 map 过了，不能再走 apply（否则平移两次）
                match sh.map_reference_range(r1, r2) {
                    Some((x, y, swapped)) => {
                        let (nd2, nd4) = if swapped { (d4, d2) } else { (d2, d4) };
                        ((Some(x), Some(c1)), (Some(y), Some(c2)), d1, nd2, d3, nd4)
                    }
                    None => (none2, none2, d1, d2, d3, d4),
                }
            } else {
                match sh.map_reference_range(c1, c2) {
                    Some((x, y, swapped)) => {
                        let (nd1, nd3) = if swapped { (d3, d1) } else { (d1, d3) };
                        ((Some(r1), Some(x)), (Some(r2), Some(y)), nd1, d2, nd3, d4)
                    }
                    None => (none2, none2, d1, d2, d3, d4),
                }
            };
            let (nr1, nc1) = p1;
            let (nr2, nc2) = p2;
            return match (nr1, nc1, nr2, nc2) {
                (Some(a), Some(b1), Some(c), Some(d)) => {
                    if let Some(q_end) = repeated_end.or_else(|| (i != colon || rhs != colon + 1).then_some(rhs)) {
                        let mut lhs = RefBuf::new();
                        if out_d1 {
                            lhs.push_byte(b'$');
                        }
                        lhs.push_col(b1);
                        if out_d2 {
                            lhs.push_byte(b'$');
                        }
                        lhs.push_u32(a + 1);
                        let mut rhs = RefBuf::new();
                        if out_d3 {
                            rhs.push_byte(b'$');
                        }
                        rhs.push_col(d);
                        if out_d4 {
                            rhs.push_byte(b'$');
                        }
                        rhs.push_u32(c + 1);
                        Some(ParsedRef::from_range_with_qual(
                            b, start, i, q_end, j, lhs, rhs,
                        ))
                    } else {
                        let mut rb = RefBuf::new();
                        if out_d1 {
                            rb.push_byte(b'$');
                        }
                        rb.push_col(b1);
                        if out_d2 {
                            rb.push_byte(b'$');
                        }
                        rb.push_u32(a + 1);
                        rb.push_byte(b':');
                        if out_d3 {
                            rb.push_byte(b'$');
                        }
                        rb.push_col(d);
                        if out_d4 {
                            rb.push_byte(b'$');
                        }
                        rb.push_u32(c + 1);
                        Some(ParsedRef::from_buf(b, start, j, rb))
                    }
                }
                _ => {
                    let mut end = j;
                    if b.get(end) == Some(&b'#') {
                        end += 1;
                    }
                    let mut rb = RefBuf::new();
                    rb.push_bytes(b"#REF!");
                    Some(ParsedRef::from_buf(b, start, end, rb))
                }
            };
        }
    }

    if !mapper_applies(sh, qualified_sheet) || !allowed(sh, r1, c1) {
        return Some(ParsedRef::unchanged(i));
    }
    let (nr, nc) = apply(sh, r1, c1, d2, d1);
    let mut rb = RefBuf::new();
    let mut end = i;
    match (nr, nc) {
        (Some(r), Some(c)) => {
            if d1 {
                rb.push_byte(b'$');
            }
            rb.push_col(c);
            if d2 {
                rb.push_byte(b'$');
            }
            rb.push_u32(r + 1);
        }
        _ => {
            if b.get(end) == Some(&b'#') {
                end += 1;
            }
            rb.push_bytes(b"#REF!");
        }
    }
    Some(ParsedRef::from_buf(b, start, end, rb))
}

/// 平移或结构位移的统一出口
fn allowed(sh: &Shift, r: u32, c: u32) -> bool {
    sh.row_filter.is_none_or(|(a, b)| r >= a && r <= b)
        && sh.col_filter.is_none_or(|(a, b)| c >= a && c <= b)
}

fn apply(sh: &AxisMapper, r: u32, c: u32, row_absolute: bool, col_absolute: bool) -> (Option<u32>, Option<u32>) {
    if let Some((dr, dc)) = sh.translate {
        return (
            translated_axis(r, dr, row_absolute, 1_048_576),
            translated_axis(c, dc, col_absolute, 16_384),
        );
    }
    match sh.axis {
        Axis::Row if sh.locked_only && !row_absolute => (Some(r), Some(c)),
        Axis::Col if sh.locked_only && !col_absolute => (Some(r), Some(c)),
        Axis::Row => (sh.map_reference(r), Some(c)),
        Axis::Col => (Some(r), sh.map_reference(c)),
    }
}

fn mapper_applies(sh: &AxisMapper<'_>, qualified: QualRef<'_>) -> bool {
    // 复制时带表名的相对引用也要移动；只有结构编辑（或定向反平移）才受目标表/目标工作簿限制。
    if sh.translate.is_some() && !sh.translate_target_only {
        return true;
    }
    match sh.ext_book {
        None => match qualified {
            QualRef::Own => sh.own_sheet.eq_ignore_ascii_case(&sh.target_sheet),
            QualRef::LocalSheet(s) => s.eq_ignore_ascii_case(&sh.target_sheet),
            QualRef::ExternalSheet(_, _) | QualRef::ExternalOr3D => false,
        },
        Some(ext) => match qualified {
            QualRef::ExternalSheet(book, sheet) => {
                ext.matches(book) && sheet.eq_ignore_ascii_case(&sh.target_sheet)
            }
            QualRef::Own | QualRef::LocalSheet(_) | QualRef::ExternalOr3D => false,
        },
    }
}

fn shift_applies(sh: &Shift, qualified: Option<&str>) -> bool {
    if sh.translate.is_some() {
        return true;
    }
    match qualified {
        Some(s) => s.eq_ignore_ascii_case(&sh.target_sheet),
        None => sh.own_sheet.eq_ignore_ascii_case(&sh.target_sheet),
    }
}

/// 复制粘贴时按 (dr, dc) 平移相对引用，分别保留被 `$` 锁定的行和列。
pub fn translate(formula: &str, dr: i64, dc: i64, _sheet: &str) -> String {
    // Copy shifts apply equally to qualified references, regardless of sheet name.
    let sh = Shift { translate: Some((dr, dc)), ..Default::default() };
    rewrite(formula, &sh)
}

/// 仅对指向 `target_sheet` 的相对引用按 `(dr, dc)` 平移（保留绝对锁定及跨表引用不变），
/// 用于整行/整列条件格式与数据验证规则在首行/首列插入后反平移锚点偏移。
pub(crate) fn translate_for_target_sheet(
    formula: &str,
    dr: i64,
    dc: i64,
    target_sheet: &str,
    own_sheet: &str,
) -> String {
    if (dr == 0 && dc == 0) || formula.is_empty() {
        return formula.to_string();
    }
    let sh = Shift {
        translate: Some((dr, dc)),
        target_sheet: target_sheet.to_string(),
        own_sheet: own_sheet.to_string(),
        ..Default::default()
    };
    let ms = MappedShift { shift: &sh, insertions: &[] };
    let mapper = AxisMapper {
        kind: AxisMapperKind::Mapped(&ms),
        ext_book: None,
        translate_target_only: true,
        locked_only: false,
    };
    let mut out = Vec::with_capacity(formula.len());
    if rewrite_with_into(formula, &mapper, &mut out) {
        String::from_utf8(out).unwrap_or_else(|_| formula.to_string())
    } else {
        formula.to_string()
    }
}

/// Both endpoints of every reference in `formula` that reads `target`, each as
/// `((row, absolute), (col, absolute))`. Whole rows and columns span the full grid.
pub(crate) fn sheet_reference_slots(
    formula: &str,
    own: &str,
    target: &str,
) -> Vec<[((u32, bool), (u32, bool)); 2]> {
    let last_row = (crate::sync::MAX_ROWS - 1, true);
    let last_col = (crate::sync::MAX_COLS - 1, true);
    SharedFormulaTemplate::compile_normalized(formula)
        .slots
        .iter()
        .filter(|slot| match &slot.qual {
            SlotQual::Own => own.eq_ignore_ascii_case(target),
            SlotQual::Sheet(s) => s.eq_ignore_ascii_case(target),
            SlotQual::External { .. } | SlotQual::ExternalOr3D => false,
        })
        .map(|slot| match slot.kind {
            SharedSlotKind::Cell { row, col, row_abs, col_abs, .. } => {
                [((row, row_abs), (col, col_abs)); 2]
            }
            SharedSlotKind::Range { r1, c1, r1_abs, c1_abs, r2, c2, r2_abs, c2_abs } => {
                [((r1, r1_abs), (c1, c1_abs)), ((r2, r2_abs), (c2, c2_abs))]
            }
            SharedSlotKind::ColRange { c1, c1_abs, c2, c2_abs } => {
                [((0, true), (c1, c1_abs)), (last_row, (c2, c2_abs))]
            }
            SharedSlotKind::RowRange { r1, r1_abs, r2, r2_abs } => {
                [((r1, r1_abs), (0, true)), ((r2, r2_abs), last_col)]
            }
        })
        .collect()
}

/// 整行/整列移动（把 `[from, from+n)` 移至最终起始下标 `at`）时，按真实坐标置换重写公式中
/// 指向 `target_sheet` 的单元格与区域引用：
/// - 落在置换带 `[min(from,at), max(from+n,at+n))` 之外及指向其他工作表的引用保持原目标；
/// - 指向被移动行/列或被挤动行/列的引用（含绝对/混合引用）随真实坐标置换更新。
pub fn permute_axis(
    formula: &str,
    axis: Axis,
    from: u32,
    n: u32,
    at: u32,
    target_sheet: &str,
    own_sheet: &str,
) -> String {
    if n == 0 || from == at {
        return formula.to_string();
    }
    let lo = from.min(at);
    let hi = (from + n).max(at + n);
    let sh = Shift {
        axis,
        at: lo,
        n: hi - lo,
        delete: false,
        target_sheet: target_sheet.to_string(),
        own_sheet: own_sheet.to_string(),
        ..Default::default()
    };
    rewrite_with(formula, &AxisMapper::permute(&sh, from, n, at, None))
}

/// Lift BIFF8 bottom-pinned range endpoints (`r2 == 65535`, Excel row `65536`)
/// referencing `target_sheet` by `extra` rows before replaying `DeleteRows` in
/// OOXML coordinates so `replay_row_ops` matches BIFF8 `pin_bottom_on_delete`.
pub(crate) fn lift_biff8_bottom_ranges(
    formula: &str,
    own_sheet: &str,
    target_sheet: &str,
    extra: u32,
) -> String {
    if extra == 0 || !formula.contains("65536") {
        return formula.to_string();
    }
    let sh = Shift {
        axis: Axis::Row,
        at: u32::from(u16::MAX),
        n: extra,
        delete: false,
        target_sheet: target_sheet.to_string(),
        own_sheet: own_sheet.to_string(),
        ..Default::default()
    };
    rewrite_with(formula, &AxisMapper::lift_biff8_bottom(&sh, extra))
}

struct CopyReference {
    span: std::ops::Range<usize>,
    row: u32,
    col: u32,
    row_abs: bool,
    col_abs: bool,
}

/// Pre-tokenize ordinary A1 expressions for a fill operation. Keep literal
/// slices verbatim, including function names, operators and number spelling.
fn copy_references(src: &str) -> Option<Vec<CopyReference>> {
    let b = src.as_bytes();
    let (mut i, mut last_ref, mut need_ref) = (0, false, false);
    let mut refs = Vec::new();
    while i < b.len() {
        let start = i;
        if b[i].is_ascii_alphanumeric() || matches!(b[i], b'$' | b'_' | b'.') {
            i += 1;
            while b.get(i).is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'$' | b'_' | b'.')) {
                i += 1;
            }
            let word = &src[start..i];
            if !crate::call_follows(&src[i..]) && let Some(r) = crate::formula::parse_a1(word) {
                if r.row >= 1_048_576 || r.col >= 16_384 { return None; }
                refs.push(CopyReference {
                    span: start..i, row: r.row as u32, col: r.col as u32,
                    row_abs: r.row_abs, col_abs: r.col_abs,
                });
                last_ref = true;
                need_ref = false;
                continue;
            }
            let function = crate::call_follows(&src[i..]) && !word.contains('$') && b[start].is_ascii_alphabetic();
            if need_ref || (!function && !word.bytes().all(|c| c.is_ascii_digit() || c == b'.')) {
                return None;
            }
        } else {
            if need_ref { return None; }
            match b[i] {
                b':' if last_ref => need_ref = true,
                b'+' | b'-' | b'*' | b'/' | b'^' | b'&' | b'%' | b'=' | b'>' | b'<' | b',' | b'(' | b')' => {}
                _ => return None,
            }
            i += 1;
        }
        last_ref = false;
    }
    (!need_ref).then_some(refs)
}

fn append_copy_column(out: &mut String, col: u32) {
    if col >= 26 { append_copy_column(out, col / 26 - 1); }
    out.push((b'A' + (col % 26) as u8) as char);
}

/// Reuse the source reference locations across destinations of one fill. The
/// cache is bounded even when the user fills a column from many distinct formulas.
#[derive(Default)]
pub struct FillFormulas {
    sources: std::collections::HashMap<Box<str>, Option<Vec<CopyReference>>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SlotQual {
    Own,
    Sheet(std::sync::Arc<str>),
    External {
        book: std::sync::Arc<str>,
        sheet: std::sync::Arc<str>,
    },
    ExternalOr3D,
}

impl SlotQual {
    #[inline]
    fn as_qual_ref(&self) -> QualRef<'_> {
        match self {
            Self::Own => QualRef::Own,
            Self::Sheet(s) => QualRef::LocalSheet(s.as_ref()),
            Self::External { book, sheet } => {
                QualRef::ExternalSheet(book.as_ref(), sheet.as_ref())
            }
            Self::ExternalOr3D => QualRef::ExternalOr3D,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SharedSlotKind {
    Cell {
        row: u32,
        col: u32,
        row_abs: bool,
        col_abs: bool,
        has_spill_hash: bool,
    },
    Range {
        r1: u32,
        c1: u32,
        r1_abs: bool,
        c1_abs: bool,
        r2: u32,
        c2: u32,
        r2_abs: bool,
        c2_abs: bool,
    },
    ColRange {
        c1: u32,
        c1_abs: bool,
        c2: u32,
        c2_abs: bool,
    },
    RowRange {
        r1: u32,
        r1_abs: bool,
        r2: u32,
        r2_abs: bool,
    },
}

impl SharedSlotKind {
    #[inline]
    fn is_fully_abs(&self) -> bool {
        match *self {
            Self::Cell { row_abs, col_abs, .. } => row_abs && col_abs,
            Self::Range {
                r1_abs,
                c1_abs,
                r2_abs,
                c2_abs,
                ..
            } => r1_abs && c1_abs && r2_abs && c2_abs,
            Self::ColRange { c1_abs, c2_abs, .. } => c1_abs && c2_abs,
            Self::RowRange { r1_abs, r2_abs, .. } => r1_abs && r2_abs,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SharedSlot {
    lit_end: usize,
    kind: SharedSlotKind,
    qual: SlotQual,
    repeated_qual: Option<std::sync::Arc<str>>,
}

/// Pre-tokenized shared-formula template compiled once and reused across all cells in a
/// dragged/shared formula range. Keeps ALL reference slots (including fully-absolute `$A$1`
/// and sheet qualifiers) so both copy-translation AND structural row/col insert/delete/permute
/// rewrite the template once instead of re-lexing every cell string.
#[derive(Debug)]
pub struct SharedFormulaTemplate {
    literals: String,
    slots: Vec<SharedSlot>,
    static_arc: Option<std::sync::Arc<str>>,
    master_cache: std::sync::OnceLock<std::sync::Arc<str>>,
    has_relative: bool,
    has_relative_col_range: bool,
    has_mixed_range: bool,
    has_qualified: bool,
    has_3d_qual: bool,
    has_bracket: bool,
    has_external_qual: bool,
}

impl Clone for SharedFormulaTemplate {
    fn clone(&self) -> Self {
        Self {
            literals: self.literals.clone(),
            slots: self.slots.clone(),
            static_arc: self.static_arc.clone(),
            master_cache: std::sync::OnceLock::new(),
            has_relative: self.has_relative,
            has_relative_col_range: self.has_relative_col_range,
            has_mixed_range: self.has_mixed_range,
            has_qualified: self.has_qualified,
            has_3d_qual: self.has_3d_qual,
            has_bracket: self.has_bracket,
            has_external_qual: self.has_external_qual,
        }
    }
}

impl PartialEq for SharedFormulaTemplate {
    fn eq(&self, other: &Self) -> bool {
        self.literals == other.literals && self.slots == other.slots
    }
}

impl Eq for SharedFormulaTemplate {}

#[inline]
fn push_u32_decimal(out: &mut String, mut v: u32) {
    let mut tmp = [0u8; 10];
    let mut idx = 10usize;
    loop {
        idx -= 1;
        tmp[idx] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    // SAFETY: digits are valid ASCII UTF-8.
    out.push_str(unsafe { std::str::from_utf8_unchecked(&tmp[idx..]) });
}

fn parse_row_ref_slot(
    b: &[u8],
    formula: &str,
    start: usize,
    qual: QualRef<'_>,
) -> Option<(usize, SharedSlotKind, Option<std::sync::Arc<str>>)> {
    let mut i = start;
    let abs1 = b.get(i) == Some(&b'$');
    i += usize::from(abs1);
    let first = i;
    while b.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let r1 = row_index(&b[first..i])?;
    if b.get(i) != Some(&b':') {
        return None;
    }
    let colon = i;
    let repeated_end = match_repeated_qualifier(b, formula, colon + 1, qual);
    i = repeated_end.unwrap_or(colon + 1);
    let abs2 = b.get(i) == Some(&b'$');
    i += usize::from(abs2);
    let second = i;
    while b.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let r2 = row_index(&b[second..i])?;
    if b.get(i).is_some_and(|c| *c == b'$' || *c == b'!') || is_ident_at(b, i) {
        return None;
    }
    Some((
        i,
        SharedSlotKind::RowRange {
            r1,
            r1_abs: abs1,
            r2,
            r2_abs: abs2,
        },
        repeated_end.map(|end| std::sync::Arc::from(&formula[colon + 1..end])),
    ))
}

fn parse_ref_slot(
    b: &[u8],
    formula: &str,
    start: usize,
    qual: QualRef<'_>,
) -> Option<(usize, SharedSlotKind, Option<std::sync::Arc<str>>)> {
    let mut i = start;
    let d1 = b.get(i) == Some(&b'$');
    i += usize::from(d1);
    let ls = i;
    while i < b.len() && b[i].is_ascii_alphabetic() {
        i += 1;
    }
    let letters = &b[ls..i];
    if letters.is_empty() {
        return parse_row_ref_slot(b, formula, start, qual);
    }
    if letters.len() > 3 {
        return None;
    }
    let d2 = b.get(i) == Some(&b'$');
    i += usize::from(d2);
    let ds = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let digits = &b[ds..i];

    // Whole-column range A:C
    if digits.is_empty() {
        if b.get(i) == Some(&b':') {
            let colon = i;
            let repeated_end = match_repeated_qualifier(b, formula, colon + 1, qual);
            let mut j = repeated_end.unwrap_or(colon + 1);
            let d3 = b.get(j) == Some(&b'$');
            j += usize::from(d3);
            let ls2 = j;
            while j < b.len() && b[j].is_ascii_alphabetic() {
                j += 1;
            }
            if j > ls2 && j - ls2 <= 3 {
                if b.get(j).is_some_and(|c| *c == b'$' || *c == b'!') || is_ident_at(b, j) {
                    return None;
                }
                if let (Some(c1), Some(c2)) = (col_index(letters), col_index(&b[ls2..j])) {
                    return Some((
                        j,
                        SharedSlotKind::ColRange {
                            c1,
                            c1_abs: d1,
                            c2,
                            c2_abs: d3,
                        },
                        repeated_end.map(|end| std::sync::Arc::from(&formula[colon + 1..end])),
                    ));
                }
            }
        }
        return None;
    }

    if crate::call_follows(&formula[i..]) || matches!(b.get(i), Some(b'$' | b'!')) || is_ident_at(b, i) {
        return None;
    }
    if is_ident_before(b, start) {
        return None;
    }
    let c1 = col_index(letters)?;
    let r1 = row_index(digits)?;
    if let Some((colon, rhs)) = range_rhs(formula, i) {
        let repeated_end = match_repeated_qualifier(b, formula, rhs, qual);
        let mut j = repeated_end.unwrap_or(rhs);
        let d3 = b.get(j) == Some(&b'$');
        j += usize::from(d3);
        let ls2 = j;
        while j < b.len() && b[j].is_ascii_alphabetic() {
            j += 1;
        }
        let letters2 = &b[ls2..j];
        let d4 = b.get(j) == Some(&b'$');
        j += usize::from(d4);
        let ds2 = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if !letters2.is_empty()
            && !b[ds2..j].is_empty()
            && !crate::call_follows(&formula[j..])
            && !matches!(b.get(j), Some(b'$' | b'!'))
            && !is_ident_at(b, j)
            && let (Some(c2), Some(r2)) = (col_index(letters2), row_index(&b[ds2..j]))
        {
            return Some((
                j,
                SharedSlotKind::Range {
                    r1,
                    c1,
                    r1_abs: d2,
                    c1_abs: d1,
                    r2,
                    c2,
                    r2_abs: d4,
                    c2_abs: d3,
                },
                repeated_end.map(|end| std::sync::Arc::from(&formula[colon + 1..end])),
            ));
        }
    }
    let has_spill_hash = b.get(i) == Some(&b'#');
    if has_spill_hash {
        i += 1;
    }
    Some((
        i,
        SharedSlotKind::Cell {
            row: r1,
            col: c1,
            row_abs: d2,
            col_abs: d1,
            has_spill_hash,
        },
        None,
    ))
}

fn consume_sheet_atom(b: &[u8], i: usize) -> Option<usize> {
    if b.get(i) == Some(&b'\'') {
        let end = quoted_end(b, i, b'\'');
        if end > i + 1 && b.get(end - 1) == Some(&b'\'') {
            return Some(end);
        }
        return None;
    }
    let end = skip_ident_chars(b, i);
    (end > i).then_some(end)
}

/// `A1:Sheet2!B5` is a range whose right end names a sheet, matching the parser.
/// `Q1:Q4!A1` stays a 3D reference: both ends look like sheets named after quarters.
fn starts_cell_range(first: &[u8], second: &[u8]) -> bool {
    let is_cell = |atom: &[u8]| {
        std::str::from_utf8(atom).is_ok_and(|raw| crate::formula::parse_a1(raw).is_some())
    };
    is_cell(first) && !is_cell(second)
}

pub(crate) fn consume_3d_qualifier(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && (matches!(b[i - 1], b'!' | b':' | b'$' | b'#') || is_ident_before(b, i)) {
        return None;
    }
    let ea = consume_sheet_atom(b, i)?;
    if b.get(ea) != Some(&b':') {
        return None;
    }
    let ez = consume_sheet_atom(b, ea + 1)?;
    (b.get(ez) == Some(&b'!') && !starts_cell_range(&b[i..ea], &b[ea + 1..ez])).then_some(ez + 1)
}

impl SharedFormulaTemplate {
    fn from_parts(literals: String, slots: Vec<SharedSlot>, has_3d_qual: bool) -> Self {
        let has_relative = slots.iter().any(|s| !s.kind.is_fully_abs());
        let has_relative_col_range = slots.iter().any(|s| {
            matches!(
                s.kind,
                SharedSlotKind::ColRange { c1_abs, c2_abs, .. } if !c1_abs || !c2_abs
            )
        });
        let has_mixed_range = slots.iter().any(|s| match s.kind {
            SharedSlotKind::Range {
                r1_abs,
                c1_abs,
                r2_abs,
                c2_abs,
                ..
            } => r1_abs != r2_abs || c1_abs != c2_abs,
            SharedSlotKind::ColRange { c1_abs, c2_abs, .. } => c1_abs != c2_abs,
            SharedSlotKind::RowRange { r1_abs, r2_abs, .. } => r1_abs != r2_abs,
            SharedSlotKind::Cell { .. } => false,
        });
        let has_qualified = literals.as_bytes().contains(&b'!');
        let has_bracket = literals.as_bytes().contains(&b'[');
        let has_external_qual = slots
            .iter()
            .any(|s| matches!(s.qual, SlotQual::External { .. }));
        let static_arc = if !has_relative {
            let mut buf = String::with_capacity(literals.len() + slots.len() * 10);
            Self::render_parts(&literals, &slots, 0, 0, &mut buf);
            Some(std::sync::Arc::<str>::from(buf.as_str()))
        } else {
            None
        };
        Self {
            literals,
            slots,
            static_arc,
            master_cache: std::sync::OnceLock::new(),
            has_relative,
            has_relative_col_range,
            has_mixed_range,
            has_qualified,
            has_3d_qual,
            has_bracket,
            has_external_qual,
        }
    }

    pub(crate) fn compile(master_ooxml: &str) -> Self {
        let body = master_ooxml.trim_start_matches('=');
        let mut with_eq = String::with_capacity(body.len() + 1);
        with_eq.push('=');
        with_eq.push_str(body);
        let norm = crate::formula_from_ooxml(&with_eq);
        Self::compile_normalized(&norm)
    }

    pub(crate) fn compile_normalized(norm: &str) -> Self {
        let b = norm.as_bytes();
        let mut literals = String::with_capacity(norm.len());
        let mut slots = Vec::new();
        let mut qual = SlotQual::Own;
        let mut has_3d_qual = false;
        let mut i = 0usize;
        while i < b.len() {
            let c = b[i];
            if c == b'"' {
                let start = i;
                i += 1;
                while i < b.len() {
                    if b[i] == b'"' {
                        if b.get(i + 1) == Some(&b'"') {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                literals.push_str(&norm[start..i]);
                continue;
            }
            if matches!(qual, SlotQual::Own)
                && let Some(ext_q) = parse_quoted_ext_qualifier(b, norm, i)
            {
                literals.push_str(&norm[i..ext_q.after_bang]);
                qual = match ext_q.sheet_part {
                    ExtSheetPart::Single(sheet) => SlotQual::External {
                        book: std::sync::Arc::from(ext_q.book_tok),
                        sheet: std::sync::Arc::from(sheet),
                    },
                    ExtSheetPart::ThreeD(_, _) => {
                        has_3d_qual = true;
                        SlotQual::ExternalOr3D
                    }
                    ExtSheetPart::WorkbookScoped => SlotQual::ExternalOr3D,
                };
                i = ext_q.after_bang;
                continue;
            }
            if matches!(qual, SlotQual::Own)
                && let Some(after_bang) = consume_3d_qualifier(b, i)
            {
                literals.push_str(&norm[i..after_bang]);
                qual = SlotQual::ExternalOr3D;
                has_3d_qual = true;
                i = after_bang;
                continue;
            }
            if c == b'\'' {
                let start = i;
                i += 1;
                let ns = i;
                while i < b.len() {
                    if b[i] == b'\'' {
                        if b.get(i + 1) == Some(&b'\'') {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                let name = &norm[ns..i];
                if i < b.len() {
                    i += 1;
                }
                if b.get(i) == Some(&b'!') {
                    i += 1;
                    if name.contains(':') {
                        qual = SlotQual::ExternalOr3D;
                        has_3d_qual = true;
                    } else if name.contains("''") {
                        qual = SlotQual::Sheet(std::sync::Arc::from(name.replace("''", "'")));
                    } else {
                        qual = SlotQual::Sheet(std::sync::Arc::from(name));
                    }
                }
                literals.push_str(&norm[start..i]);
                continue;
            }
            if let Some(ext_q) = parse_ext_qualifier(b, norm, i) {
                literals.push_str(&norm[i..ext_q.after_bang]);
                qual = match ext_q.sheet_part {
                    ExtSheetPart::Single(sheet) => SlotQual::External {
                        book: std::sync::Arc::from(ext_q.book_tok),
                        sheet: std::sync::Arc::from(sheet),
                    },
                    ExtSheetPart::ThreeD(_, _) => {
                        has_3d_qual = true;
                        SlotQual::ExternalOr3D
                    }
                    ExtSheetPart::WorkbookScoped => SlotQual::ExternalOr3D,
                };
                i = ext_q.after_bang;
                continue;
            }
            if c == b'[' {
                let start = i;
                i = skip_bracket_group(b, norm, i);
                literals.push_str(&norm[start..i]);
                continue;
            }
            if is_ident_start_at(b, i) && !is_ident_before(b, i) {
                let start = i;
                let mut j = i;
                while let Some(len) = bare_sheet_char_len_at(b, j) {
                    j += len;
                }
                if b.get(j) == Some(&b'!') {
                    qual = SlotQual::Sheet(std::sync::Arc::from(&norm[start..j]));
                    literals.push_str(&norm[start..=j]);
                    i = j + 1;
                    continue;
                }
            }
            if c == b'$' || c.is_ascii_alphabetic() || c.is_ascii_digit() {
                let boundary = !is_ident_before(b, i);
                if boundary
                    && let Some((end, kind, repeated_qual)) =
                        parse_ref_slot(b, norm, i, qual.as_qual_ref())
                {
                    slots.push(SharedSlot {
                        lit_end: literals.len(),
                        kind,
                        qual: std::mem::replace(&mut qual, SlotQual::Own),
                        repeated_qual,
                    });
                    i = end;
                    continue;
                }
            }
            if matches!(
                c,
                b'!' | b'+' | b'-' | b'*' | b'/' | b'^' | b'&' | b',' | b';' | b'(' | b')'
                    | b'=' | b'<' | b'>'
            ) {
                qual = SlotQual::Own;
            }
            let ch = norm[i..].chars().next().unwrap();
            literals.push(ch);
            i += ch.len_utf8();
        }
        Self::from_parts(literals, slots, has_3d_qual)
    }

    #[inline]
    pub(crate) fn static_arc(&self) -> Option<&std::sync::Arc<str>> {
        self.static_arc.as_ref()
    }

    #[inline]
    pub(crate) fn master_arc(&self) -> &std::sync::Arc<str> {
        if let Some(arc) = &self.static_arc {
            return arc;
        }
        self.master_cache.get_or_init(|| {
            let mut buf = String::with_capacity(self.literals.len() + self.slots.len() * 12);
            Self::render_parts(&self.literals, &self.slots, 0, 0, &mut buf);
            std::sync::Arc::<str>::from(buf.as_str())
        })
    }

    #[inline]
    pub(crate) fn has_relative(&self) -> bool {
        self.has_relative
    }

    #[inline]
    pub(crate) fn has_relative_col_range(&self) -> bool {
        self.has_relative_col_range
    }

    #[inline]
    pub(crate) fn has_mixed_range(&self) -> bool {
        self.has_mixed_range
    }

    #[inline]
    pub(crate) fn has_qualified(&self) -> bool {
        self.has_qualified
    }

    #[inline]
    pub(crate) fn has_3d_qual(&self) -> bool {
        self.has_3d_qual
    }

    #[inline]
    pub(crate) fn has_bracket(&self) -> bool {
        self.has_bracket
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn has_external_qual(&self) -> bool {
        self.has_external_qual
    }

    /// True if this template has any slot targeting an external `(book, sheet)` matching `(ext, sheet)`.
    pub(crate) fn targets_external_sheet(&self, ext: &ExternalBookMatcher, target_sheet: &str) -> bool {
        self.has_external_qual
            && self.slots.iter().any(|s| match &s.qual {
                SlotQual::External { book, sheet } => {
                    ext.matches(book) && sheet.eq_ignore_ascii_case(target_sheet)
                }
                _ => false,
            })
    }

    /// True if all slots targeting external `(ext, target_sheet)` are fully absolute, so
    /// uniform relocation (e.g. cut/move of `$T:$T` or `$B$2:$D$5`) produces the same
    /// rewritten template for every row in the run.
    pub(crate) fn external_slots_fully_abs(&self, ext: &ExternalBookMatcher, target_sheet: &str) -> bool {
        self.slots.iter().all(|s| match &s.qual {
            SlotQual::External { book, sheet }
                if ext.matches(book) && sheet.eq_ignore_ascii_case(target_sheet) =>
            {
                s.kind.is_fully_abs()
            }
            _ => true,
        })
    }

    #[inline]
    pub fn literals(&self) -> &str {
        &self.literals
    }

    #[inline]
    pub(crate) fn payload_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.literals.capacity()
            + self.slots.capacity() * std::mem::size_of::<SharedSlot>()
            + self.static_arc.as_ref().map_or(0, |a| a.len())
            + self.master_cache.get().map_or(0, |a| a.len())
    }

    #[inline]
    pub(crate) fn in_bounds(&self, dr: i64, dc: i64) -> bool {
        if !self.has_relative {
            return true;
        }
        for slot in &self.slots {
            let ok = match slot.kind {
                SharedSlotKind::Cell {
                    row,
                    col,
                    row_abs,
                    col_abs,
                    ..
                } => {
                    translated_axis(row, dr, row_abs, 1_048_576).is_some()
                        && translated_axis(col, dc, col_abs, 16_384).is_some()
                }
                SharedSlotKind::Range {
                    r1,
                    c1,
                    r1_abs,
                    c1_abs,
                    r2,
                    c2,
                    r2_abs,
                    c2_abs,
                } => {
                    translated_axis(r1, dr, r1_abs, 1_048_576).is_some()
                        && translated_axis(c1, dc, c1_abs, 16_384).is_some()
                        && translated_axis(r2, dr, r2_abs, 1_048_576).is_some()
                        && translated_axis(c2, dc, c2_abs, 16_384).is_some()
                }
                SharedSlotKind::ColRange {
                    c1,
                    c1_abs,
                    c2,
                    c2_abs,
                } => {
                    translated_axis(c1, dc, c1_abs, 16_384).is_some()
                        && translated_axis(c2, dc, c2_abs, 16_384).is_some()
                }
                SharedSlotKind::RowRange {
                    r1,
                    r1_abs,
                    r2,
                    r2_abs,
                } => {
                    translated_axis(r1, dr, r1_abs, 1_048_576).is_some()
                        && translated_axis(r2, dr, r2_abs, 1_048_576).is_some()
                }
            };
            if !ok {
                return false;
            }
        }
        true
    }

    /// True if shifting all relative slots by `(dr, dc)` stays strictly within BIFF8 `.xls`
    /// grid bounds (`0..65536` rows, `0..256` cols) without 16-bit/8-bit wrap-around.
    #[inline]
    pub(crate) fn in_bounds_biff8(&self, dr: i64, dc: i64) -> bool {
        for slot in &self.slots {
            let ok = match slot.kind {
                SharedSlotKind::Cell {
                    row,
                    col,
                    row_abs,
                    col_abs,
                    ..
                } => {
                    translated_axis(row, dr, row_abs, 65_536).is_some()
                        && translated_axis(col, dc, col_abs, 256).is_some()
                }
                SharedSlotKind::Range {
                    r1,
                    c1,
                    r1_abs,
                    c1_abs,
                    r2,
                    c2,
                    r2_abs,
                    c2_abs,
                } => {
                    translated_axis(r1, dr, r1_abs, 65_536).is_some()
                        && translated_axis(c1, dc, c1_abs, 256).is_some()
                        && translated_axis(r2, dr, r2_abs, 65_536).is_some()
                        && translated_axis(c2, dc, c2_abs, 256).is_some()
                }
                SharedSlotKind::ColRange {
                    c1,
                    c1_abs,
                    c2,
                    c2_abs,
                } => {
                    translated_axis(c1, dc, c1_abs, 256).is_some()
                        && translated_axis(c2, dc, c2_abs, 256).is_some()
                }
                SharedSlotKind::RowRange {
                    r1,
                    r1_abs,
                    r2,
                    r2_abs,
                } => {
                    translated_axis(r1, dr, r1_abs, 65_536).is_some()
                        && translated_axis(r2, dr, r2_abs, 65_536).is_some()
                }
            };
            if !ok {
                return false;
            }
        }
        true
    }

    #[inline]
    fn render_parts(literals: &str, slots: &[SharedSlot], dr: i64, dc: i64, buf: &mut String) {
        buf.clear();
        let cap = literals.len() + slots.len() * 12;
        if buf.capacity() < cap {
            buf.reserve(cap - buf.len());
        }
        let mut prev = 0usize;
        for slot in slots {
            buf.push_str(&literals[prev..slot.lit_end]);
            Self::emit_slot(&slot.kind, slot.repeated_qual.as_deref(), dr, dc, buf);
            prev = slot.lit_end;
        }
        buf.push_str(&literals[prev..]);
    }

    #[inline]
    pub(crate) fn render_into(&self, dr: i64, dc: i64, buf: &mut String) {
        if let Some(arc) = &self.static_arc {
            buf.clear();
            buf.push_str(arc);
            return;
        }
        Self::render_parts(&self.literals, &self.slots, dr, dc, buf);
    }

    #[inline]
    pub(crate) fn render_cow(&self, dr: i64, dc: i64) -> std::borrow::Cow<'_, str> {
        if let Some(arc) = &self.static_arc {
            return std::borrow::Cow::Borrowed(arc.as_ref());
        }
        if dr == 0 && dc == 0 && let Some(arc) = self.master_cache.get() {
            return std::borrow::Cow::Borrowed(arc.as_ref());
        }
        let mut buf = String::with_capacity(self.literals.len() + self.slots.len() * 12);
        Self::render_parts(&self.literals, &self.slots, dr, dc, &mut buf);
        std::borrow::Cow::Owned(buf)
    }

    #[inline]
    pub(crate) fn matches_str(&self, dr: i64, dc: i64, other: &str) -> bool {
        if let Some(arc) = &self.static_arc {
            return arc.as_ref() == other;
        }
        thread_local! {
            static CMP_BUF: std::cell::RefCell<String> = std::cell::RefCell::new(String::with_capacity(128));
        }
        CMP_BUF.with(|cell| {
            let mut buf = cell.borrow_mut();
            self.render_into(dr, dc, &mut buf);
            buf.as_str() == other
        })
    }

    #[inline]
    fn emit_slot(
        kind: &SharedSlotKind,
        repeated_qual: Option<&str>,
        dr: i64,
        dc: i64,
        out: &mut String,
    ) {
        match *kind {
            SharedSlotKind::Cell {
                row,
                col,
                row_abs,
                col_abs,
                has_spill_hash,
            } => {
                if let (Some(nr), Some(nc)) = (
                    translated_axis(row, dr, row_abs, 1_048_576),
                    translated_axis(col, dc, col_abs, 16_384),
                ) {
                    if col_abs {
                        out.push('$');
                    }
                    append_copy_column(out, nc);
                    if row_abs {
                        out.push('$');
                    }
                    push_u32_decimal(out, nr + 1);
                    if has_spill_hash {
                        out.push('#');
                    }
                } else {
                    out.push_str("#REF!");
                }
            }
            SharedSlotKind::Range {
                r1,
                c1,
                r1_abs,
                c1_abs,
                r2,
                c2,
                r2_abs,
                c2_abs,
            } => {
                if let (Some(nr1), Some(nc1), Some(nr2), Some(nc2)) = (
                    translated_axis(r1, dr, r1_abs, 1_048_576),
                    translated_axis(c1, dc, c1_abs, 16_384),
                    translated_axis(r2, dr, r2_abs, 1_048_576),
                    translated_axis(c2, dc, c2_abs, 16_384),
                ) {
                    if c1_abs {
                        out.push('$');
                    }
                    append_copy_column(out, nc1);
                    if r1_abs {
                        out.push('$');
                    }
                    push_u32_decimal(out, nr1 + 1);
                    out.push(':');
                    if let Some(rq) = repeated_qual {
                        out.push_str(rq);
                    }
                    if c2_abs {
                        out.push('$');
                    }
                    append_copy_column(out, nc2);
                    if r2_abs {
                        out.push('$');
                    }
                    push_u32_decimal(out, nr2 + 1);
                } else {
                    out.push_str("#REF!");
                }
            }
            SharedSlotKind::ColRange {
                c1,
                c1_abs,
                c2,
                c2_abs,
            } => {
                if let (Some(nc1), Some(nc2)) = (
                    translated_axis(c1, dc, c1_abs, 16_384),
                    translated_axis(c2, dc, c2_abs, 16_384),
                ) {
                    if c1_abs {
                        out.push('$');
                    }
                    append_copy_column(out, nc1);
                    out.push(':');
                    if let Some(rq) = repeated_qual {
                        out.push_str(rq);
                    }
                    if c2_abs {
                        out.push('$');
                    }
                    append_copy_column(out, nc2);
                } else {
                    out.push_str("#REF!");
                }
            }
            SharedSlotKind::RowRange {
                r1,
                r1_abs,
                r2,
                r2_abs,
            } => {
                if let (Some(nr1), Some(nr2)) = (
                    translated_axis(r1, dr, r1_abs, 1_048_576),
                    translated_axis(r2, dr, r2_abs, 1_048_576),
                ) {
                    if r1_abs {
                        out.push('$');
                    }
                    push_u32_decimal(out, nr1 + 1);
                    out.push(':');
                    if let Some(rq) = repeated_qual {
                        out.push_str(rq);
                    }
                    if r2_abs {
                        out.push('$');
                    }
                    push_u32_decimal(out, nr2 + 1);
                } else {
                    out.push_str("#REF!");
                }
            }
        }
    }

    #[inline]
    pub(crate) fn render_arc(&self, dr: i64, dc: i64, buf: &mut String) -> std::sync::Arc<str> {
        if let Some(arc) = &self.static_arc {
            return std::sync::Arc::clone(arc);
        }
        Self::render_parts(&self.literals, &self.slots, dr, dc, buf);
        std::sync::Arc::<str>::from(buf.as_str())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SharedRunSpec {
    pub(crate) template: std::sync::Arc<SharedFormulaTemplate>,
    pub(crate) dr0: i32,
    pub(crate) dc: i32,
    pub(crate) mask: [u64; 4],
}

#[derive(Debug)]
pub(crate) enum TemplateRewriteResult {
    Unchanged,
    Uniform {
        template: std::sync::Arc<SharedFormulaTemplate>,
        dr0: i32,
        dc: i32,
    },
    Split {
        runs: Vec<SharedRunSpec>,
        overrides: Vec<(u8, std::sync::Arc<str>)>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum SlotEdit {
    Keep,
    ToRefError,
    Replace(SharedSlotKind),
}

/// Strong pointer-identity key for `TemplateRewriteCache` maps. Holding an `Arc`
/// guarantees cached source addresses cannot be freed and reused (pointer-ABA)
/// while this worker's rewrite pass is still running.
#[derive(Clone, Debug)]
struct TplPtrKey(std::sync::Arc<SharedFormulaTemplate>);

impl PartialEq for TplPtrKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for TplPtrKey {}

impl std::hash::Hash for TplPtrKey {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (std::sync::Arc::as_ptr(&self.0) as usize).hash(state);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TemplateCacheKey {
    tpl: TplPtrKey,
    edits: Vec<SlotEdit>,
}

/// Per-worker reusable cache & scratch buffers for O(1)-per-template structural rewrites.
#[derive(Default)]
pub(crate) struct TemplateRewriteCache {
    by_edits: std::collections::HashMap<TemplateCacheKey, std::sync::Arc<SharedFormulaTemplate>>,
    sheet_rewrites:
        std::collections::HashMap<TplPtrKey, Option<std::sync::Arc<SharedFormulaTemplate>>>,
    render_buf: String,
    rewrite_buf: Vec<u8>,
    breaks: Vec<u16>,
}

impl TemplateRewriteCache {
    pub(crate) fn new() -> Self {
        Self {
            by_edits: Default::default(),
            sheet_rewrites: Default::default(),
            render_buf: String::with_capacity(128),
            rewrite_buf: Vec::with_capacity(128),
            breaks: Vec::with_capacity(16),
        }
    }

    pub(crate) fn rewrite_buf(&mut self) -> &mut Vec<u8> {
        &mut self.rewrite_buf
    }

    fn build_or_cached(
        &mut self,
        tpl: &std::sync::Arc<SharedFormulaTemplate>,
        edits: Vec<SlotEdit>,
    ) -> std::sync::Arc<SharedFormulaTemplate> {
        let key = TemplateCacheKey {
            tpl: TplPtrKey(std::sync::Arc::clone(tpl)),
            edits,
        };
        if let Some(hit) = self.by_edits.get(&key) {
            return std::sync::Arc::clone(hit);
        }
        let mut new_literals = String::with_capacity(tpl.literals.len() + 16);
        let mut new_slots = Vec::with_capacity(tpl.slots.len());
        let mut prev_lit = 0usize;
        for (slot, edit) in tpl.slots.iter().zip(&key.edits) {
            new_literals.push_str(&tpl.literals[prev_lit..slot.lit_end]);
            prev_lit = slot.lit_end;
            match edit {
                SlotEdit::Keep => {
                    new_slots.push(SharedSlot {
                        lit_end: new_literals.len(),
                        kind: slot.kind,
                        qual: slot.qual.clone(),
                        repeated_qual: slot.repeated_qual.clone(),
                    });
                }
                SlotEdit::ToRefError => {
                    new_literals.push_str("#REF!");
                }
                SlotEdit::Replace(kind) => {
                    new_slots.push(SharedSlot {
                        lit_end: new_literals.len(),
                        kind: *kind,
                        qual: slot.qual.clone(),
                        repeated_qual: slot.repeated_qual.clone(),
                    });
                }
            }
        }
        new_literals.push_str(&tpl.literals[prev_lit..]);
        let built = std::sync::Arc::new(SharedFormulaTemplate::from_parts(
            new_literals,
            new_slots,
            tpl.has_3d_qual,
        ));
        if self.by_edits.len() < 4096 {
            self.by_edits.insert(key, std::sync::Arc::clone(&built));
        }
        built
    }
}

#[inline]
fn slot_qual_applies(qual: &SlotQual, mapper: &AxisMapper<'_>) -> bool {
    let sh: &Shift = mapper;
    if sh.translate.is_some() {
        return true;
    }
    match mapper.ext_book {
        None => match qual {
            SlotQual::Own => sh.own_sheet.eq_ignore_ascii_case(&sh.target_sheet),
            SlotQual::Sheet(s) => s.eq_ignore_ascii_case(&sh.target_sheet),
            SlotQual::External { .. } | SlotQual::ExternalOr3D => false,
        },
        Some(ext) => match qual {
            SlotQual::External { book, sheet } => {
                ext.matches(book) && sheet.eq_ignore_ascii_case(&sh.target_sheet)
            }
            SlotQual::Own | SlotQual::Sheet(_) | SlotQual::ExternalOr3D => false,
        },
    }
}

#[inline]
fn mask_first_last(mask: &[u64; 4]) -> Option<(u32, u32)> {
    let mut first = None;
    for w in 0..4 {
        if mask[w] != 0 {
            first = Some(w as u32 * 64 + mask[w].trailing_zeros());
            break;
        }
    }
    let first = first?;
    for w in (0..4).rev() {
        if mask[w] != 0 {
            return Some((first, w as u32 * 64 + (63 - mask[w].leading_zeros())));
        }
    }
    Some((first, first))
}

#[inline]
fn mask_intersect_range(mask: &[u64; 4], lo: u32, hi_incl: u32) -> [u64; 4] {
    let rm = crate::store::row_range_mask(lo, hi_incl);
    [
        mask[0] & rm[0],
        mask[1] & rm[1],
        mask[2] & rm[2],
        mask[3] & rm[3],
    ]
}

#[inline]
fn push_break_if_inside(breaks: &mut Vec<u16>, cut: i64, base_plus_dr0: i64, ro_min: u32, ro_max: u32) {
    let bp = cut - base_plus_dr0;
    if bp > i64::from(ro_min) && bp <= i64::from(ro_max) {
        breaks.push(bp as u16);
    }
}

fn oracle_rewrite_mask(
    tpl: &SharedFormulaTemplate,
    dr0: i32,
    dc: i32,
    mask: [u64; 4],
    mapper: &AxisMapper<'_>,
    cache: &mut TemplateRewriteCache,
    overrides: &mut Vec<(u8, std::sync::Arc<str>)>,
    any_changed: &mut bool,
    keep_unchanged_as_mask: &mut [u64; 4],
) {
    for w in 0..4 {
        let mut bits = mask[w];
        while bits != 0 {
            let tz = bits.trailing_zeros();
            let bit = 1u64 << tz;
            bits &= bits - 1;
            let ro = w as u32 * 64 + tz;
            tpl.render_into(i64::from(dr0) + i64::from(ro), i64::from(dc), &mut cache.render_buf);
            if rewrite_with_into(&cache.render_buf, mapper, &mut cache.rewrite_buf) {
                let s = std::str::from_utf8(&cache.rewrite_buf).expect("valid UTF-8");
                overrides.push((ro as u8, std::sync::Arc::<str>::from(s)));
                *any_changed = true;
            } else {
                keep_unchanged_as_mask[w] |= bit;
            }
        }
    }
}

/// Rewrite a shared formula run using `AxisMapper` (for `MappedShift`, `Biff8RowInsert`, or `Permute`).
/// Computes exact breakpoints once per 256-row run, rewriting uniform segments in O(slots) with
/// template sharing via `cache`, and falling back to the exact per-cell oracle ONLY for boundary
/// rows whose formula structure diverges (e.g. range endpoints shrinking inside a deleted band).
fn rewrite_shared_run_with_mapper(
    tpl: &std::sync::Arc<SharedFormulaTemplate>,
    dr0: i32,
    dc: i32,
    mask: [u64; 4],
    mapper: &AxisMapper<'_>,
    cache: &mut TemplateRewriteCache,
) -> TemplateRewriteResult {
    let Some((ro_min, ro_max)) = mask_first_last(&mask) else {
        return TemplateRewriteResult::Unchanged;
    };
    let sh: &Shift = mapper;
    if mapper.ext_book.is_some() && !tpl.has_external_qual {
        return TemplateRewriteResult::Unchanged;
    }
    if sh.translate.is_some() || tpl.has_3d_qual {
        let mut overrides = Vec::new();
        let mut any_changed = false;
        let mut unchanged_mask = [0u64; 4];
        oracle_rewrite_mask(tpl, dr0, dc, mask, mapper, cache, &mut overrides, &mut any_changed, &mut unchanged_mask);
        if !any_changed {
            return TemplateRewriteResult::Unchanged;
        }
        let mut runs = Vec::new();
        if unchanged_mask != [0; 4] {
            runs.push(SharedRunSpec {
                template: std::sync::Arc::clone(tpl),
                dr0,
                dc,
                mask: unchanged_mask,
            });
        }
        return TemplateRewriteResult::Split { runs, overrides };
    }

    // Fast O(slots) no-op check: skip entire 256-row run if no slot targets `target_sheet` on `sh.axis`.
    let any_slot_applicable = tpl.slots.iter().any(|slot| {
        if !slot_qual_applies(&slot.qual, mapper) {
            return false;
        }
        match (&slot.kind, sh.axis) {
            (SharedSlotKind::ColRange { .. }, Axis::Row) => false,
            (SharedSlotKind::RowRange { .. }, Axis::Col) => false,
            (SharedSlotKind::ColRange { .. }, Axis::Col) => {
                !sh.row_filter.is_some_and(|(a, b)| a > 0 || b < crate::sync::MAX_ROWS - 1)
            }
            (SharedSlotKind::RowRange { .. }, Axis::Row) => {
                !sh.col_filter.is_some_and(|(a, b)| a > 0 || b < crate::sync::MAX_COLS - 1)
            }
            _ => true,
        }
    });
    if !any_slot_applicable {
        return TemplateRewriteResult::Unchanged;
    }

    // Collect exact `ro` breakpoints inside `(ro_min..=ro_max]` across all slots.
    cache.breaks.clear();
    cache.breaks.push(ro_min as u16);
    cache.breaks.push(ro_max as u16 + 1);

    let add_rel_row_cuts = |breaks: &mut Vec<u16>, r_base: u32, applicable: bool| {
        let b = i64::from(r_base) + i64::from(dr0);
        // Pre-rewrite bounds: `< 0` vs `0..1_048_576` vs `>= 1_048_576`.
        push_break_if_inside(breaks, 0, b, ro_min, ro_max);
        push_break_if_inside(breaks, 1_048_576, b, ro_min, ro_max);
        if !applicable {
            return;
        }
        let r_lo = b + i64::from(ro_min);
        let r_hi = b + i64::from(ro_max);
        if r_hi < 0 || r_lo >= 1_048_576 {
            return;
        }
        if let Some((rf_lo, rf_hi)) = sh.row_filter {
            push_break_if_inside(breaks, i64::from(rf_lo), b, ro_min, ro_max);
            push_break_if_inside(breaks, i64::from(rf_hi) + 1, b, ro_min, ro_max);
        }
        match sh.axis {
            Axis::Col => {}
            Axis::Row => match &mapper.kind {
                AxisMapperKind::Mapped(ms) | AxisMapperKind::Biff8RowInsert(ms) => {
                    let is_biff8 = matches!(&mapper.kind, AxisMapperKind::Biff8RowInsert(_));
                    if ms.insertions.is_empty() {
                        if ms.delete {
                            push_break_if_inside(breaks, i64::from(ms.at), b, ro_min, ro_max);
                            push_break_if_inside(
                                breaks,
                                i64::from(ms.at.saturating_add(ms.n)),
                                b,
                                ro_min,
                                ro_max,
                            );
                        } else {
                            push_break_if_inside(breaks, i64::from(ms.at), b, ro_min, ro_max);
                            let ovf = 1_048_576i64 - i64::from(ms.n);
                            push_break_if_inside(breaks, ovf, b, ro_min, ro_max);
                            if is_biff8 {
                                push_break_if_inside(breaks, 65_535, b, ro_min, ro_max);
                                push_break_if_inside(breaks, 65_536, b, ro_min, ro_max);
                            }
                        }
                    } else {
                        let lo_u = r_lo.max(0) as u32;
                        let hi_u = r_hi.min(1_048_575) as u32;
                        let start_idx = ms.insertions.partition_point(|&p| p <= lo_u);
                        let end_idx = ms.insertions.partition_point(|&p| p <= hi_u);
                        let mut prev_p = u32::MAX;
                        for &p in &ms.insertions[start_idx..end_idx] {
                            if p != prev_p {
                                push_break_if_inside(breaks, i64::from(p), b, ro_min, ro_max);
                                prev_p = p;
                            }
                        }
                        if r_hi + ms.insertions.len() as i64 >= 1_048_576 {
                            // Binary-search exact overflow row where `r + partition_point(<= r) >= 1_048_576`.
                            let mut lo_b = lo_u;
                            let mut hi_b = hi_u.saturating_add(1);
                            while lo_b < hi_b {
                                let mid = lo_b + (hi_b - lo_b) / 2;
                                if ms.map_reference(mid).is_some() {
                                    lo_b = mid + 1;
                                } else {
                                    hi_b = mid;
                                }
                            }
                            push_break_if_inside(breaks, i64::from(lo_b), b, ro_min, ro_max);
                        }
                        if is_biff8 {
                            push_break_if_inside(breaks, 65_535, b, ro_min, ro_max);
                            push_break_if_inside(breaks, 65_536, b, ro_min, ro_max);
                        }
                    }
                }
                AxisMapperKind::Permute { from, n, at, .. } => {
                    let lo = (*from).min(*at);
                    let hi = (*from + *n).max(*at + *n);
                    for cut in [
                        i64::from(lo),
                        i64::from(lo) + 1,
                        i64::from(*from),
                        i64::from(*from + *n),
                        i64::from(hi) - 1,
                        i64::from(hi),
                    ] {
                        push_break_if_inside(breaks, cut, b, ro_min, ro_max);
                    }
                }
                AxisMapperKind::LiftBiff8Bottom { .. } => {
                    push_break_if_inside(breaks, 65_535, b, ro_min, ro_max);
                    push_break_if_inside(breaks, 65_536, b, ro_min, ro_max);
                }
            },
        }
    };

    for slot in &tpl.slots {
        let app = slot_qual_applies(&slot.qual, mapper);
        match slot.kind {
            SharedSlotKind::Cell { row, row_abs, .. } => {
                if !row_abs {
                    add_rel_row_cuts(&mut cache.breaks, row, app);
                }
            }
            SharedSlotKind::Range {
                r1,
                r1_abs,
                r2,
                r2_abs,
                ..
            }
            | SharedSlotKind::RowRange {
                r1,
                r1_abs,
                r2,
                r2_abs,
            } => {
                if !r1_abs {
                    add_rel_row_cuts(&mut cache.breaks, r1, app);
                }
                if !r2_abs {
                    add_rel_row_cuts(&mut cache.breaks, r2, app);
                }
                // Mixed abs/rel range: split where ordering `r1 <= r2` vs `r1 > r2` could cross.
                if app && r1_abs != r2_abs {
                    if !r1_abs {
                        let b = i64::from(r1) + i64::from(dr0);
                        push_break_if_inside(&mut cache.breaks, i64::from(r2), b, ro_min, ro_max);
                        push_break_if_inside(&mut cache.breaks, i64::from(r2) + 1, b, ro_min, ro_max);
                    } else {
                        let b = i64::from(r2) + i64::from(dr0);
                        push_break_if_inside(&mut cache.breaks, i64::from(r1), b, ro_min, ro_max);
                        push_break_if_inside(&mut cache.breaks, i64::from(r1) + 1, b, ro_min, ro_max);
                    }
                }
            }
            SharedSlotKind::ColRange { .. } => {}
        }
    }

    cache.breaks.sort_unstable();
    cache.breaks.dedup();
    let breaks_copy: Vec<u16> = cache.breaks.clone();

    let mut out_runs: Vec<SharedRunSpec> = Vec::new();
    let mut out_overrides: Vec<(u8, std::sync::Arc<str>)> = Vec::new();
    let mut any_changed = false;

    for win in breaks_copy.windows(2) {
        let seg_lo = u32::from(win[0]);
        let seg_hi_incl = u32::from(win[1] - 1);
        let seg_mask = mask_intersect_range(&mask, seg_lo, seg_hi_incl);
        let Some((s_lo, s_hi)) = mask_first_last(&seg_mask) else {
            continue;
        };
        let dr_lo = i64::from(dr0) + i64::from(s_lo);
        let dr_hi = i64::from(dr0) + i64::from(s_hi);
        let dc64 = i64::from(dc);

        // Verify all slots are pre-rewrite in-bounds across `[s_lo..=s_hi]` and compute exact uniform edits.
        if !tpl.in_bounds(dr_lo, dc64) || !tpl.in_bounds(dr_hi, dc64) {
            let mut unchanged_mask = [0u64; 4];
            oracle_rewrite_mask(
                tpl,
                dr0,
                dc,
                seg_mask,
                mapper,
                cache,
                &mut out_overrides,
                &mut any_changed,
                &mut unchanged_mask,
            );
            if unchanged_mask != [0; 4] {
                out_runs.push(SharedRunSpec {
                    template: std::sync::Arc::clone(tpl),
                    dr0,
                    dc,
                    mask: unchanged_mask,
                });
            }
            continue;
        }

        // Compute per-slot uniform action on `[s_lo..=s_hi]`.
        enum UniformSlot {
            Unchanged,
            ToRefError,
            RelRowShift {
                r1_delta: i64,
                r2_delta: i64,
                r1_new_abs: Option<u32>,
                r2_new_abs: Option<u32>,
            },
            ColUpdate {
                c1_new: u32,
                c2_new: Option<u32>,
            },
        }

        let mut actions: Vec<UniformSlot> = Vec::with_capacity(tpl.slots.len());
        let mut uniform_ok = true;
        let mut seg_changed = false;
        let mut has_any_rel_row_slot = false;
        let mut min_rel_row_delta = i64::MAX;
        let mut max_rel_row_delta = i64::MIN;
        let mut any_non_rel_row_change = false;

        for slot in &tpl.slots {
            let app = slot_qual_applies(&slot.qual, mapper);
            // Track untouched relative-row slots too so `min_rel_row_delta` accounts for their `0` delta!
            if !app {
                match slot.kind {
                    SharedSlotKind::Cell { row_abs: false, .. } => {
                        has_any_rel_row_slot = true;
                        min_rel_row_delta = min_rel_row_delta.min(0);
                        max_rel_row_delta = max_rel_row_delta.max(0);
                    }
                    SharedSlotKind::Range { r1_abs, r2_abs, .. }
                    | SharedSlotKind::RowRange { r1_abs, r2_abs, .. } => {
                        if !r1_abs || !r2_abs {
                            has_any_rel_row_slot = true;
                            min_rel_row_delta = min_rel_row_delta.min(0);
                            max_rel_row_delta = max_rel_row_delta.max(0);
                        }
                    }
                    _ => {}
                }
                actions.push(UniformSlot::Unchanged);
                continue;
            }

            match slot.kind {
                SharedSlotKind::Cell {
                    row,
                    col,
                    row_abs,
                    col_abs,
                    ..
                } => {
                    let r_lo = translated_axis(row, dr_lo, row_abs, 1_048_576).unwrap();
                    let r_hi = translated_axis(row, dr_hi, row_abs, 1_048_576).unwrap();
                    let c_eff = translated_axis(col, dc64, col_abs, 16_384).unwrap();
                    if !allowed(sh, r_lo, c_eff) {
                        if !row_abs {
                            has_any_rel_row_slot = true;
                            min_rel_row_delta = min_rel_row_delta.min(0);
                            max_rel_row_delta = max_rel_row_delta.max(0);
                        }
                        actions.push(UniformSlot::Unchanged);
                        continue;
                    }
                    match sh.axis {
                        Axis::Row => {
                            let m_lo = mapper.map_reference(r_lo);
                            let m_hi = mapper.map_reference(r_hi);
                            match (m_lo, m_hi) {
                                (None, None) => {
                                    seg_changed = true;
                                    any_non_rel_row_change = true;
                                    actions.push(UniformSlot::ToRefError);
                                }
                                (Some(a), Some(b)) => {
                                    if row_abs {
                                        if a != b {
                                            uniform_ok = false;
                                            break;
                                        }
                                        if a == r_lo {
                                            actions.push(UniformSlot::Unchanged);
                                        } else {
                                            seg_changed = true;
                                            any_non_rel_row_change = true;
                                            actions.push(UniformSlot::RelRowShift {
                                                r1_delta: 0,
                                                r2_delta: 0,
                                                r1_new_abs: Some(a),
                                                r2_new_abs: None,
                                            });
                                        }
                                    } else {
                                        if i64::from(b) - i64::from(a) != i64::from(r_hi) - i64::from(r_lo) {
                                            uniform_ok = false;
                                            break;
                                        }
                                        let delta = i64::from(a) - i64::from(r_lo);
                                        has_any_rel_row_slot = true;
                                        min_rel_row_delta = min_rel_row_delta.min(delta);
                                        max_rel_row_delta = max_rel_row_delta.max(delta);
                                        if delta == 0 {
                                            actions.push(UniformSlot::Unchanged);
                                        } else {
                                            seg_changed = true;
                                            actions.push(UniformSlot::RelRowShift {
                                                r1_delta: delta,
                                                r2_delta: 0,
                                                r1_new_abs: None,
                                                r2_new_abs: None,
                                            });
                                        }
                                    }
                                }
                                _ => {
                                    uniform_ok = false;
                                    break;
                                }
                            }
                        }
                        Axis::Col => {
                            if !row_abs {
                                has_any_rel_row_slot = true;
                                min_rel_row_delta = min_rel_row_delta.min(0);
                                max_rel_row_delta = max_rel_row_delta.max(0);
                            }
                            match mapper.map_reference(c_eff) {
                                None => {
                                    seg_changed = true;
                                    any_non_rel_row_change = true;
                                    actions.push(UniformSlot::ToRefError);
                                }
                                Some(nc) if nc == c_eff => {
                                    actions.push(UniformSlot::Unchanged);
                                }
                                Some(nc) => {
                                    seg_changed = true;
                                    any_non_rel_row_change = true;
                                    actions.push(UniformSlot::ColUpdate {
                                        c1_new: nc,
                                        c2_new: None,
                                    });
                                }
                            }
                        }
                    }
                }
                SharedSlotKind::Range {
                    r1,
                    c1,
                    r1_abs,
                    c1_abs,
                    r2,
                    c2,
                    r2_abs,
                    c2_abs,
                } => {
                    let r1_lo = translated_axis(r1, dr_lo, r1_abs, 1_048_576).unwrap();
                    let r1_hi = translated_axis(r1, dr_hi, r1_abs, 1_048_576).unwrap();
                    let r2_lo = translated_axis(r2, dr_lo, r2_abs, 1_048_576).unwrap();
                    let r2_hi = translated_axis(r2, dr_hi, r2_abs, 1_048_576).unwrap();
                    let c1_eff = translated_axis(c1, dc64, c1_abs, 16_384).unwrap();
                    let c2_eff = translated_axis(c2, dc64, c2_abs, 16_384).unwrap();
                    if !allowed(sh, r1_lo, c1_eff) || !allowed(sh, r2_lo, c2_eff) {
                        if !r1_abs || !r2_abs {
                            has_any_rel_row_slot = true;
                            min_rel_row_delta = min_rel_row_delta.min(0);
                            max_rel_row_delta = max_rel_row_delta.max(0);
                        }
                        actions.push(UniformSlot::Unchanged);
                        continue;
                    }
                    match sh.axis {
                        Axis::Row => {
                            if r1_lo > r2_lo || r1_hi > r2_hi {
                                uniform_ok = false;
                                break;
                            }
                            let m_lo = mapper.map_reference_range(r1_lo, r2_lo);
                            let m_hi = mapper.map_reference_range(r1_hi, r2_hi);
                            match (m_lo, m_hi) {
                                (None, None) => {
                                    seg_changed = true;
                                    any_non_rel_row_change = true;
                                    actions.push(UniformSlot::ToRefError);
                                }
                                (Some((a1, a2, false)), Some((b1, b2, false))) => {
                                    let ok1 = if r1_abs {
                                        a1 == b1
                                    } else {
                                        i64::from(b1) - i64::from(a1)
                                            == i64::from(r1_hi) - i64::from(r1_lo)
                                    };
                                    let ok2 = if r2_abs {
                                        a2 == b2
                                    } else {
                                        i64::from(b2) - i64::from(a2)
                                            == i64::from(r2_hi) - i64::from(r2_lo)
                                    };
                                    if !ok1 || !ok2 {
                                        uniform_ok = false;
                                        break;
                                    }
                                    let d1 = if r1_abs { 0 } else { i64::from(a1) - i64::from(r1_lo) };
                                    let d2 = if r2_abs { 0 } else { i64::from(a2) - i64::from(r2_lo) };
                                    if !r1_abs {
                                        has_any_rel_row_slot = true;
                                        min_rel_row_delta = min_rel_row_delta.min(d1);
                                        max_rel_row_delta = max_rel_row_delta.max(d1);
                                    }
                                    if !r2_abs {
                                        has_any_rel_row_slot = true;
                                        min_rel_row_delta = min_rel_row_delta.min(d2);
                                        max_rel_row_delta = max_rel_row_delta.max(d2);
                                    }
                                    let abs1_chg = r1_abs && a1 != r1_lo;
                                    let abs2_chg = r2_abs && a2 != r2_lo;
                                    if !abs1_chg && !abs2_chg && d1 == 0 && d2 == 0 {
                                        actions.push(UniformSlot::Unchanged);
                                    } else {
                                        seg_changed = true;
                                        if abs1_chg || abs2_chg {
                                            any_non_rel_row_change = true;
                                        }
                                        actions.push(UniformSlot::RelRowShift {
                                            r1_delta: d1,
                                            r2_delta: d2,
                                            r1_new_abs: r1_abs.then_some(a1),
                                            r2_new_abs: r2_abs.then_some(a2),
                                        });
                                    }
                                }
                                _ => {
                                    uniform_ok = false;
                                    break;
                                }
                            }
                        }
                        Axis::Col => {
                            if c1_eff > c2_eff {
                                uniform_ok = false;
                                break;
                            }
                            if !r1_abs || !r2_abs {
                                has_any_rel_row_slot = true;
                                min_rel_row_delta = min_rel_row_delta.min(0);
                                max_rel_row_delta = max_rel_row_delta.max(0);
                            }
                            match mapper.map_reference_range(c1_eff, c2_eff) {
                                None => {
                                    seg_changed = true;
                                    any_non_rel_row_change = true;
                                    actions.push(UniformSlot::ToRefError);
                                }
                                Some((nc1, nc2, false)) if nc1 == c1_eff && nc2 == c2_eff => {
                                    actions.push(UniformSlot::Unchanged);
                                }
                                Some((nc1, nc2, false)) => {
                                    seg_changed = true;
                                    any_non_rel_row_change = true;
                                    actions.push(UniformSlot::ColUpdate {
                                        c1_new: nc1,
                                        c2_new: Some(nc2),
                                    });
                                }
                                Some((_, _, true)) => {
                                    uniform_ok = false;
                                    break;
                                }
                            }
                        }
                    }
                }
                SharedSlotKind::ColRange {
                    c1,
                    c1_abs,
                    c2,
                    c2_abs,
                } => {
                    if sh.axis != Axis::Col
                        || sh.row_filter.is_some_and(|(a, b)| a > 0 || b < crate::sync::MAX_ROWS - 1)
                    {
                        actions.push(UniformSlot::Unchanged);
                        continue;
                    }
                    let c1_eff = translated_axis(c1, dc64, c1_abs, 16_384).unwrap();
                    let c2_eff = translated_axis(c2, dc64, c2_abs, 16_384).unwrap();
                    if c1_eff > c2_eff {
                        uniform_ok = false;
                        break;
                    }
                    match mapper.map_reference_range(c1_eff, c2_eff) {
                        None => {
                            seg_changed = true;
                            any_non_rel_row_change = true;
                            actions.push(UniformSlot::ToRefError);
                        }
                        Some((nc1, nc2, false)) if nc1 == c1_eff && nc2 == c2_eff => {
                            actions.push(UniformSlot::Unchanged);
                        }
                        Some((nc1, nc2, false)) => {
                            seg_changed = true;
                            any_non_rel_row_change = true;
                            actions.push(UniformSlot::ColUpdate {
                                c1_new: nc1,
                                c2_new: Some(nc2),
                            });
                        }
                        Some((_, _, true)) => {
                            uniform_ok = false;
                            break;
                        }
                    }
                }
                SharedSlotKind::RowRange {
                    r1,
                    r1_abs,
                    r2,
                    r2_abs,
                } => {
                    if sh.axis != Axis::Row
                        || sh.col_filter.is_some_and(|(a, b)| a > 0 || b < crate::sync::MAX_COLS - 1)
                    {
                        if !r1_abs || !r2_abs {
                            has_any_rel_row_slot = true;
                            min_rel_row_delta = min_rel_row_delta.min(0);
                            max_rel_row_delta = max_rel_row_delta.max(0);
                        }
                        actions.push(UniformSlot::Unchanged);
                        continue;
                    }
                    let r1_lo = translated_axis(r1, dr_lo, r1_abs, 1_048_576).unwrap();
                    let r1_hi = translated_axis(r1, dr_hi, r1_abs, 1_048_576).unwrap();
                    let r2_lo = translated_axis(r2, dr_lo, r2_abs, 1_048_576).unwrap();
                    let r2_hi = translated_axis(r2, dr_hi, r2_abs, 1_048_576).unwrap();
                    if r1_lo > r2_lo || r1_hi > r2_hi {
                        uniform_ok = false;
                        break;
                    }
                    let m_lo = mapper.map_reference_range(r1_lo, r2_lo);
                    let m_hi = mapper.map_reference_range(r1_hi, r2_hi);
                    match (m_lo, m_hi) {
                        (None, None) => {
                            seg_changed = true;
                            any_non_rel_row_change = true;
                            actions.push(UniformSlot::ToRefError);
                        }
                        (Some((a1, a2, false)), Some((b1, b2, false))) => {
                            let ok1 = if r1_abs {
                                a1 == b1
                            } else {
                                i64::from(b1) - i64::from(a1) == i64::from(r1_hi) - i64::from(r1_lo)
                            };
                            let ok2 = if r2_abs {
                                a2 == b2
                            } else {
                                i64::from(b2) - i64::from(a2) == i64::from(r2_hi) - i64::from(r2_lo)
                            };
                            if !ok1 || !ok2 {
                                uniform_ok = false;
                                break;
                            }
                            let d1 = if r1_abs { 0 } else { i64::from(a1) - i64::from(r1_lo) };
                            let d2 = if r2_abs { 0 } else { i64::from(a2) - i64::from(r2_lo) };
                            if !r1_abs {
                                has_any_rel_row_slot = true;
                                min_rel_row_delta = min_rel_row_delta.min(d1);
                                max_rel_row_delta = max_rel_row_delta.max(d1);
                            }
                            if !r2_abs {
                                has_any_rel_row_slot = true;
                                min_rel_row_delta = min_rel_row_delta.min(d2);
                                max_rel_row_delta = max_rel_row_delta.max(d2);
                            }
                            let abs1_chg = r1_abs && a1 != r1_lo;
                            let abs2_chg = r2_abs && a2 != r2_lo;
                            if !abs1_chg && !abs2_chg && d1 == 0 && d2 == 0 {
                                actions.push(UniformSlot::Unchanged);
                            } else {
                                seg_changed = true;
                                if abs1_chg || abs2_chg {
                                    any_non_rel_row_change = true;
                                }
                                actions.push(UniformSlot::RelRowShift {
                                    r1_delta: d1,
                                    r2_delta: d2,
                                    r1_new_abs: r1_abs.then_some(a1),
                                    r2_new_abs: r2_abs.then_some(a2),
                                });
                            }
                        }
                        _ => {
                            uniform_ok = false;
                            break;
                        }
                    }
                }
            }
        }

        if !uniform_ok {
            let mut unchanged_mask = [0u64; 4];
            oracle_rewrite_mask(
                tpl,
                dr0,
                dc,
                seg_mask,
                mapper,
                cache,
                &mut out_overrides,
                &mut any_changed,
                &mut unchanged_mask,
            );
            if unchanged_mask != [0; 4] {
                out_runs.push(SharedRunSpec {
                    template: std::sync::Arc::clone(tpl),
                    dr0,
                    dc,
                    mask: unchanged_mask,
                });
            }
            continue;
        }

        if !seg_changed {
            out_runs.push(SharedRunSpec {
                template: std::sync::Arc::clone(tpl),
                dr0,
                dc,
                mask: seg_mask,
            });
            continue;
        }

        any_changed = true;

        // Zero-alloc super-fast path: EVERY relative-row slot shifted by the exact same `D`
        // and no abs/col/RefError edit occurred -> reuse exact `Arc<SharedFormulaTemplate>` with `dr0 + D`!
        if !any_non_rel_row_change
            && has_any_rel_row_slot
            && min_rel_row_delta == max_rel_row_delta
            && let Ok(new_dr0) = i32::try_from(i64::from(dr0) + min_rel_row_delta)
        {
            out_runs.push(SharedRunSpec {
                template: std::sync::Arc::clone(tpl),
                dr0: new_dr0,
                dc,
                mask: seg_mask,
            });
            continue;
        }

        // General uniform template rewrite path: build (or fetch cached) rewritten template!
        let dr0_delta = if has_any_rel_row_slot {
            min_rel_row_delta
        } else {
            0
        };
        let bake_dc = sh.axis == Axis::Col;
        let new_dc = if bake_dc { 0 } else { dc };
        let Ok(new_dr0) = i32::try_from(i64::from(dr0) + dr0_delta) else {
            let mut unchanged_mask = [0u64; 4];
            oracle_rewrite_mask(
                tpl,
                dr0,
                dc,
                seg_mask,
                mapper,
                cache,
                &mut out_overrides,
                &mut any_changed,
                &mut unchanged_mask,
            );
            if unchanged_mask != [0; 4] {
                out_runs.push(SharedRunSpec {
                    template: std::sync::Arc::clone(tpl),
                    dr0,
                    dc,
                    mask: unchanged_mask,
                });
            }
            continue;
        };

        let mut edits = Vec::with_capacity(tpl.slots.len());
        let mut build_ok = true;
        for (slot, action) in tpl.slots.iter().zip(&actions) {
            let mut kind = slot.kind;
            // First bake `dc` into column coords when rewriting on `Axis::Col` so all columns are canonical.
            if bake_dc {
                match &mut kind {
                    SharedSlotKind::Cell { col, col_abs, .. } => {
                        *col = translated_axis(*col, dc64, *col_abs, 16_384).unwrap();
                    }
                    SharedSlotKind::Range {
                        c1,
                        c1_abs,
                        c2,
                        c2_abs,
                        ..
                    }
                    | SharedSlotKind::ColRange {
                        c1,
                        c1_abs,
                        c2,
                        c2_abs,
                    } => {
                        *c1 = translated_axis(*c1, dc64, *c1_abs, 16_384).unwrap();
                        *c2 = translated_axis(*c2, dc64, *c2_abs, 16_384).unwrap();
                    }
                    SharedSlotKind::RowRange { .. } => {}
                }
            }
            // Apply relative-row compensation `(slot_delta - dr0_delta) >= 0` + explicit action.
            match action {
                UniformSlot::ToRefError => {
                    edits.push(SlotEdit::ToRefError);
                    continue;
                }
                UniformSlot::Unchanged => {
                    if dr0_delta != 0 {
                        match &mut kind {
                            SharedSlotKind::Cell { row, row_abs: false, .. } => {
                                let nr = i64::from(*row) - dr0_delta;
                                if !(0..1_048_576).contains(&nr) {
                                    build_ok = false;
                                    break;
                                }
                                *row = nr as u32;
                            }
                            SharedSlotKind::Range {
                                r1,
                                r1_abs,
                                r2,
                                r2_abs,
                                ..
                            }
                            | SharedSlotKind::RowRange {
                                r1,
                                r1_abs,
                                r2,
                                r2_abs,
                            } => {
                                if !*r1_abs {
                                    let nr = i64::from(*r1) - dr0_delta;
                                    if !(0..1_048_576).contains(&nr) {
                                        build_ok = false;
                                        break;
                                    }
                                    *r1 = nr as u32;
                                }
                                if !*r2_abs {
                                    let nr = i64::from(*r2) - dr0_delta;
                                    if !(0..1_048_576).contains(&nr) {
                                        build_ok = false;
                                        break;
                                    }
                                    *r2 = nr as u32;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                UniformSlot::RelRowShift {
                    r1_delta,
                    r2_delta,
                    r1_new_abs,
                    r2_new_abs,
                } => match &mut kind {
                    SharedSlotKind::Cell { row, row_abs, .. } => {
                        if *row_abs {
                            *row = r1_new_abs.unwrap();
                        } else {
                            let nr = i64::from(*row) + (*r1_delta - dr0_delta);
                            if !(0..1_048_576).contains(&nr) {
                                build_ok = false;
                                break;
                            }
                            *row = nr as u32;
                        }
                    }
                    SharedSlotKind::Range {
                        r1,
                        r1_abs,
                        r2,
                        r2_abs,
                        ..
                    }
                    | SharedSlotKind::RowRange {
                        r1,
                        r1_abs,
                        r2,
                        r2_abs,
                    } => {
                        if *r1_abs {
                            *r1 = r1_new_abs.unwrap();
                        } else {
                            let nr = i64::from(*r1) + (*r1_delta - dr0_delta);
                            if !(0..1_048_576).contains(&nr) {
                                build_ok = false;
                                break;
                            }
                            *r1 = nr as u32;
                        }
                        if *r2_abs {
                            *r2 = r2_new_abs.unwrap();
                        } else {
                            let nr = i64::from(*r2) + (*r2_delta - dr0_delta);
                            if !(0..1_048_576).contains(&nr) {
                                build_ok = false;
                                break;
                            }
                            *r2 = nr as u32;
                        }
                    }
                    SharedSlotKind::ColRange { .. } => {}
                },
                UniformSlot::ColUpdate { c1_new, c2_new } => match &mut kind {
                    SharedSlotKind::Cell { col, .. } => {
                        *col = *c1_new;
                    }
                    SharedSlotKind::Range { c1, c2, .. } | SharedSlotKind::ColRange { c1, c2, .. } => {
                        *c1 = *c1_new;
                        *c2 = c2_new.unwrap();
                    }
                    SharedSlotKind::RowRange { .. } => {}
                },
            }
            if kind == slot.kind {
                edits.push(SlotEdit::Keep);
            } else {
                edits.push(SlotEdit::Replace(kind));
            }
        }

        if !build_ok {
            let mut unchanged_mask = [0u64; 4];
            oracle_rewrite_mask(
                tpl,
                dr0,
                dc,
                seg_mask,
                mapper,
                cache,
                &mut out_overrides,
                &mut any_changed,
                &mut unchanged_mask,
            );
            if unchanged_mask != [0; 4] {
                out_runs.push(SharedRunSpec {
                    template: std::sync::Arc::clone(tpl),
                    dr0,
                    dc,
                    mask: unchanged_mask,
                });
            }
            continue;
        }

        let new_tpl = if edits.iter().all(|e| matches!(e, SlotEdit::Keep)) {
            std::sync::Arc::clone(tpl)
        } else {
            cache.build_or_cached(tpl, edits)
        };
        out_runs.push(SharedRunSpec {
            template: new_tpl,
            dr0: new_dr0,
            dc: new_dc,
            mask: seg_mask,
        });
    }

    if !any_changed {
        return TemplateRewriteResult::Unchanged;
    }

    // Coalesce runs that share identical `(template_ptr, dr0, dc)`!
    let mut coalesced: Vec<SharedRunSpec> = Vec::with_capacity(out_runs.len());
    for run in out_runs {
        if let Some(prev) = coalesced.iter_mut().find(|r| {
            std::sync::Arc::ptr_eq(&r.template, &run.template)
                && r.dr0 == run.dr0
                && r.dc == run.dc
        }) {
            for w in 0..4 {
                prev.mask[w] |= run.mask[w];
            }
        } else {
            coalesced.push(run);
        }
    }

    if out_overrides.is_empty() && coalesced.len() == 1 {
        let one = coalesced.pop().unwrap();
        return TemplateRewriteResult::Uniform {
            template: one.template,
            dr0: one.dr0,
            dc: one.dc,
        };
    }

    TemplateRewriteResult::Split {
        runs: coalesced,
        overrides: out_overrides,
    }
}

pub(crate) fn rewrite_shared_run_mapped_shift(
    tpl: &std::sync::Arc<SharedFormulaTemplate>,
    dr0: i32,
    dc: i32,
    mask: [u64; 4],
    ms: &MappedShift<'_>,
    biff8: bool,
    cache: &mut TemplateRewriteCache,
) -> TemplateRewriteResult {
    let mapper = if biff8
        && ms.axis == Axis::Row
        && !ms.delete
        && ms.col_filter.is_none()
        && ms.translate.is_none()
    {
        AxisMapper::biff8_row_insert(ms)
    } else {
        AxisMapper::mapped(ms)
    };
    rewrite_shared_run_with_mapper(tpl, dr0, dc, mask, &mapper, cache)
}

pub(crate) fn rewrite_shared_run_external_mapped_shift(
    tpl: &std::sync::Arc<SharedFormulaTemplate>,
    dr0: i32,
    dc: i32,
    mask: [u64; 4],
    ms: &MappedShift<'_>,
    ext: &ExternalBookMatcher,
    cache: &mut TemplateRewriteCache,
) -> TemplateRewriteResult {
    if ext.is_empty() || !tpl.has_external_qual {
        return TemplateRewriteResult::Unchanged;
    }
    let mapper = AxisMapper::mapped_ext(ms, Some(ext));
    rewrite_shared_run_with_mapper(tpl, dr0, dc, mask, &mapper, cache)
}

pub(crate) fn rewrite_shared_run_permute(
    tpl: &std::sync::Arc<SharedFormulaTemplate>,
    dr0: i32,
    dc: i32,
    mask: [u64; 4],
    sh: &Shift,
    from: u32,
    n: u32,
    at: u32,
    cache: &mut TemplateRewriteCache,
) -> TemplateRewriteResult {
    if n == 0 || from == at {
        return TemplateRewriteResult::Unchanged;
    }
    let mapper = AxisMapper::permute(sh, from, n, at, None);
    rewrite_shared_run_with_mapper(tpl, dr0, dc, mask, &mapper, cache)
}

pub(crate) fn rewrite_shared_run_external_permute(
    tpl: &std::sync::Arc<SharedFormulaTemplate>,
    dr0: i32,
    dc: i32,
    mask: [u64; 4],
    sh: &Shift,
    from: u32,
    n: u32,
    at: u32,
    ext: &ExternalBookMatcher,
    cache: &mut TemplateRewriteCache,
) -> TemplateRewriteResult {
    if n == 0 || from == at || ext.is_empty() || !tpl.has_external_qual {
        return TemplateRewriteResult::Unchanged;
    }
    let mapper = AxisMapper::permute(sh, from, n, at, Some(ext));
    rewrite_shared_run_with_mapper(tpl, dr0, dc, mask, &mapper, cache)
}

/// Template-level rewrite for multi-interval row deletion (`DeleteRows` across sorted disjoint
/// closed intervals `intervals` with cumulative `prefix_deleted`).
/// Collapses all deleted intervals strictly below a slab's referenced rows into ONE bulk step.
/// `col_band` limits the deletion to those columns (`None` = whole rows), with the same
/// reference rules as a partial `CellShift`.
pub(crate) fn rewrite_shared_run_delete_intervals(
    tpl: &std::sync::Arc<SharedFormulaTemplate>,
    dr0: i32,
    dc: i32,
    mask: [u64; 4],
    own_sheet: &str,
    target_sheet: &str,
    intervals: &[(u32, u32)],
    prefix_deleted: &[u32],
    col_band: Option<(u32, u32)>,
    biff8: bool,
    cache: &mut TemplateRewriteCache,
) -> TemplateRewriteResult {
    rewrite_shared_run_delete_intervals_inner(
        tpl,
        dr0,
        dc,
        mask,
        own_sheet,
        target_sheet,
        intervals,
        prefix_deleted,
        col_band,
        biff8,
        None,
        cache,
    )
}

pub(crate) fn rewrite_shared_run_external_delete_intervals(
    tpl: &std::sync::Arc<SharedFormulaTemplate>,
    dr0: i32,
    dc: i32,
    mask: [u64; 4],
    target_sheet: &str,
    intervals: &[(u32, u32)],
    prefix_deleted: &[u32],
    col_band: Option<(u32, u32)>,
    ext: &ExternalBookMatcher,
    cache: &mut TemplateRewriteCache,
) -> TemplateRewriteResult {
    if ext.is_empty() || !tpl.has_external_qual {
        return TemplateRewriteResult::Unchanged;
    }
    rewrite_shared_run_delete_intervals_inner(
        tpl,
        dr0,
        dc,
        mask,
        "",
        target_sheet,
        intervals,
        prefix_deleted,
        col_band,
        false,
        Some(ext),
        cache,
    )
}

fn rewrite_shared_run_delete_intervals_inner(
    tpl: &std::sync::Arc<SharedFormulaTemplate>,
    dr0: i32,
    dc: i32,
    mask: [u64; 4],
    own_sheet: &str,
    target_sheet: &str,
    intervals: &[(u32, u32)],
    prefix_deleted: &[u32],
    col_band: Option<(u32, u32)>,
    biff8: bool,
    ext: Option<&ExternalBookMatcher>,
    cache: &mut TemplateRewriteCache,
) -> TemplateRewriteResult {
    let Some((ro_lo, ro_hi)) = mask_first_last(&mask) else {
        return TemplateRewriteResult::Unchanged;
    };
    if intervals.is_empty() {
        return TemplateRewriteResult::Unchanged;
    }
    if ext.is_some() {
        if !tpl.has_external_qual {
            return TemplateRewriteResult::Unchanged;
        }
    } else {
        let is_own = own_sheet.eq_ignore_ascii_case(target_sheet);
        if !is_own && !tpl.has_qualified {
            return TemplateRewriteResult::Unchanged;
        }
    }
    let min_del = intervals[0].0;
    let dr_lo = i64::from(dr0) + i64::from(ro_lo);
    let dr_hi = i64::from(dr0) + i64::from(ro_hi);
    let dc64 = i64::from(dc);
    let tmp_sh = Shift {
        axis: Axis::Row,
        at: min_del,
        n: 1,
        delete: true,
        col_filter: col_band,
        own_sheet: own_sheet.to_string(),
        target_sheet: target_sheet.to_string(),
        ..Default::default()
    };
    let tmp_ms = MappedShift {
        shift: &tmp_sh,
        insertions: &[],
    };
    let tmp_mapper = AxisMapper::mapped_ext(&tmp_ms, ext);

    // Determine exact row spans touched by slots targeting `target_sheet`.
    let mut spans: Vec<(u32, u32)> = Vec::with_capacity(tpl.slots.len());
    let mut need_exact_steps = if ext.is_some() {
        tpl.has_3d_qual
    } else {
        tpl.has_3d_qual || tpl.has_bracket
    };
    let mut biff8_pin_risk = false;
    for slot in &tpl.slots {
        if !slot_qual_applies(&slot.qual, &tmp_mapper) {
            continue;
        }
        match slot.kind {
            SharedSlotKind::Cell {
                row,
                col,
                row_abs,
                col_abs,
                ..
            } => {
                let (Some(a), Some(b), Some(_)) = (
                    translated_axis(row, dr_lo, row_abs, 1_048_576),
                    translated_axis(row, dr_hi, row_abs, 1_048_576),
                    translated_axis(col, dc64, col_abs, 16_384),
                ) else {
                    need_exact_steps = true;
                    break;
                };
                spans.push((a.min(b), a.max(b)));
            }
            SharedSlotKind::Range {
                r1,
                c1,
                r1_abs,
                c1_abs,
                r2,
                c2,
                r2_abs,
                c2_abs,
            } => {
                let (Some(a1), Some(b1), Some(a2), Some(b2), Some(_), Some(_)) = (
                    translated_axis(r1, dr_lo, r1_abs, 1_048_576),
                    translated_axis(r1, dr_hi, r1_abs, 1_048_576),
                    translated_axis(r2, dr_lo, r2_abs, 1_048_576),
                    translated_axis(r2, dr_hi, r2_abs, 1_048_576),
                    translated_axis(c1, dc64, c1_abs, 16_384),
                    translated_axis(c2, dc64, c2_abs, 16_384),
                ) else {
                    need_exact_steps = true;
                    break;
                };
                let lo_r = a1.min(b1).min(a2).min(b2);
                let hi_r = a1.max(b1).max(a2).max(b2);
                if biff8 && hi_r >= u32::from(u16::MAX) {
                    biff8_pin_risk = true;
                }
                spans.push((lo_r, hi_r));
            }
            SharedSlotKind::RowRange {
                r1,
                r1_abs,
                r2,
                r2_abs,
            } => {
                let (Some(a1), Some(b1), Some(a2), Some(b2)) = (
                    translated_axis(r1, dr_lo, r1_abs, 1_048_576),
                    translated_axis(r1, dr_hi, r1_abs, 1_048_576),
                    translated_axis(r2, dr_lo, r2_abs, 1_048_576),
                    translated_axis(r2, dr_hi, r2_abs, 1_048_576),
                ) else {
                    need_exact_steps = true;
                    break;
                };
                let lo_r = a1.min(b1).min(a2).min(b2);
                let hi_r = a1.max(b1).max(a2).max(b2);
                if biff8 && hi_r >= u32::from(u16::MAX) {
                    biff8_pin_risk = true;
                }
                spans.push((lo_r, hi_r));
            }
            SharedSlotKind::ColRange { .. } => {}
        }
    }

    if !need_exact_steps && spans.is_empty() {
        return TemplateRewriteResult::Unchanged;
    }

    let steps: Vec<(u32, u32)> = if need_exact_steps || biff8_pin_risk {
        intervals.iter().map(|&(lo, hi)| (lo, hi - lo + 1)).collect()
    } else {
        spans.sort_unstable();
        let mut merged_spans: Vec<(u32, u32)> = Vec::with_capacity(spans.len());
        for (a, b) in spans {
            if let Some(last) = merged_spans.last_mut()
                && a <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(b);
            } else {
                merged_spans.push((a, b));
            }
        }
        let max_ref = merged_spans.last().unwrap().1;
        if max_ref < min_del {
            return TemplateRewriteResult::Unchanged;
        }
        // Only deleted intervals with `lo <= max_ref` can affect any slot in this run.
        let end_idx = intervals.partition_point(|&(lo, _)| lo <= max_ref);
        let mut out_steps: Vec<(u32, u32)> = Vec::new();
        let mut cur_idx = 0usize;
        let mut span_i = 0usize;
        while cur_idx < end_idx && span_i < merged_spans.len() {
            let (s_lo, s_hi) = merged_spans[span_i];
            let before_span = cur_idx
                + intervals[cur_idx..end_idx].partition_point(|&(_, hi)| hi < s_lo);
            if before_span > cur_idx {
                let at = intervals[cur_idx].0;
                let n = prefix_deleted[before_span] - prefix_deleted[cur_idx];
                out_steps.push((at, n));
                cur_idx = before_span;
            }
            while cur_idx < end_idx && intervals[cur_idx].0 <= s_hi {
                let (lo, hi) = intervals[cur_idx];
                out_steps.push((lo, hi - lo + 1));
                cur_idx += 1;
            }
            span_i += 1;
        }
        if cur_idx < end_idx {
            let at = intervals[cur_idx].0;
            let n = prefix_deleted[end_idx] - prefix_deleted[cur_idx];
            out_steps.push((at, n));
        }
        out_steps
    };

    if steps.is_empty() {
        return TemplateRewriteResult::Unchanged;
    }

    let mut cur_runs: Vec<SharedRunSpec> = vec![SharedRunSpec {
        template: std::sync::Arc::clone(tpl),
        dr0,
        dc,
        mask,
    }];
    let mut cur_overrides: Vec<(u8, std::sync::Arc<str>)> = Vec::new();
    let mut any_changed = false;

    let mut sh = tmp_sh;
    for &(at, n) in steps.iter().rev() {
        sh.at = at;
        sh.n = n;
        let ms = MappedShift {
            shift: &sh,
            insertions: &[],
        };
        let mut next_runs: Vec<SharedRunSpec> = Vec::with_capacity(cur_runs.len());
        let mut step_overrides: Vec<(u8, std::sync::Arc<str>)> = Vec::new();
        for run in cur_runs {
            let res = if let Some(ext_matcher) = ext {
                rewrite_shared_run_external_mapped_shift(
                    &run.template,
                    run.dr0,
                    run.dc,
                    run.mask,
                    &ms,
                    ext_matcher,
                    cache,
                )
            } else {
                rewrite_shared_run_mapped_shift(
                    &run.template,
                    run.dr0,
                    run.dc,
                    run.mask,
                    &ms,
                    biff8,
                    cache,
                )
            };
            match res {
                TemplateRewriteResult::Unchanged => next_runs.push(run),
                TemplateRewriteResult::Uniform { template, dr0, dc } => {
                    any_changed = true;
                    next_runs.push(SharedRunSpec {
                        template,
                        dr0,
                        dc,
                        mask: run.mask,
                    });
                }
                TemplateRewriteResult::Split { runs, overrides } => {
                    any_changed = true;
                    next_runs.extend(runs);
                    step_overrides.extend(overrides);
                }
            }
        }
        for (_, f) in &mut cur_overrides {
            let changed_ov = if let Some(ext_matcher) = ext {
                rewrite_external_mapped_into(f, &ms, ext_matcher, &mut cache.rewrite_buf)
            } else {
                rewrite_mapped_cell_for_source_into(f, &ms, biff8, &mut cache.rewrite_buf)
            };
            if changed_ov {
                *f = std::sync::Arc::from(
                    std::str::from_utf8(&cache.rewrite_buf).expect("valid UTF-8"),
                );
                any_changed = true;
            }
        }
        cur_overrides.extend(step_overrides);
        cur_runs = next_runs;
    }

    if !any_changed {
        return TemplateRewriteResult::Unchanged;
    }

    let mut coalesced: Vec<SharedRunSpec> = Vec::with_capacity(cur_runs.len());
    for run in cur_runs {
        if let Some(prev) = coalesced.iter_mut().find(|r| {
            std::sync::Arc::ptr_eq(&r.template, &run.template)
                && r.dr0 == run.dr0
                && r.dc == run.dc
        }) {
            for w in 0..4 {
                prev.mask[w] |= run.mask[w];
            }
        } else {
            coalesced.push(run);
        }
    }
    if cur_overrides.is_empty() && coalesced.len() == 1 {
        let one = coalesced.pop().unwrap();
        return TemplateRewriteResult::Uniform {
            template: one.template,
            dr0: one.dr0,
            dc: one.dc,
        };
    }
    TemplateRewriteResult::Split {
        runs: coalesced,
        overrides: cur_overrides,
    }
}

/// 单个改名与整批的源到目标绑定都走同一套公式页和共享模板缓存。
#[derive(Clone, Copy)]
pub(crate) enum SheetTransform<'a> {
    Rename {
        old: &'a str,
        new: Option<&'a str>,
        order: Option<&'a [String]>,
    },
    Place(&'a crate::sheet_ops::TransferBindings),
}

impl<'a> SheetTransform<'a> {
    pub(crate) fn hint(self) -> Option<&'a str> {
        match self {
            Self::Rename { old, .. } => Some(old),
            Self::Place(b) => b.single_sheet_hint(),
        }
    }

    fn has_tables(self) -> bool {
        matches!(self, Self::Place(b) if b.changed_tables())
    }

    pub(crate) fn rewrite(self, text: &str) -> String {
        match self {
            Self::Rename { old, new, order: Some(order) } => {
                rewrite_sheet(&retarget_3d_endpoint(text, old, order), old, new)
            }
            Self::Rename { old, new, .. } => rewrite_sheet(text, old, new),
            Self::Place(b) => b.rewrite(text),
        }
    }
}

/// Rewrite a sheet qualifier rename or deletion once on a `SharedFormulaTemplate`
/// (caching by template pointer in `cache` so all 256-row slabs share one rewritten template).
pub(crate) fn rewrite_shared_template_sheet(
    tpl: &std::sync::Arc<SharedFormulaTemplate>,
    transform: SheetTransform<'_>,
    cache: &mut TemplateRewriteCache,
) -> Option<std::sync::Arc<SharedFormulaTemplate>> {
    if !tpl.has_qualified && !transform.has_tables() {
        return None;
    }
    let key = TplPtrKey(std::sync::Arc::clone(tpl));
    if let Some(hit) = cache.sheet_rewrites.get(&key) {
        return hit.clone();
    }
    let master = tpl.master_arc();
    let rewritten = transform.rewrite(master);
    let out = if rewritten == **master {
        None
    } else {
        Some(std::sync::Arc::new(SharedFormulaTemplate::compile_normalized(
            &rewritten,
        )))
    };
    if cache.sheet_rewrites.len() < 4096 {
        cache.sheet_rewrites.insert(key, out.clone());
    }
    out
}

/// Rewrite an external sheet rename or deletion once on a `SharedFormulaTemplate`.
pub(crate) fn rewrite_shared_template_external_sheet(
    tpl: &std::sync::Arc<SharedFormulaTemplate>,
    old_sheet: &str,
    new_sheet: Option<&str>,
    three_d_order: Option<&[String]>,
    ext: &ExternalBookMatcher,
    cache: &mut TemplateRewriteCache,
) -> Option<std::sync::Arc<SharedFormulaTemplate>> {
    if ext.is_empty() || !tpl.has_bracket || !tpl.has_qualified {
        return None;
    }
    let key = TplPtrKey(std::sync::Arc::clone(tpl));
    if let Some(hit) = cache.sheet_rewrites.get(&key) {
        return hit.clone();
    }
    let master = tpl.master_arc();
    let rewritten = rewrite_external_sheet(master, old_sheet, new_sheet, three_d_order, ext);
    let out = if rewritten == **master {
        None
    } else {
        Some(std::sync::Arc::new(SharedFormulaTemplate::compile_normalized(
            &rewritten,
        )))
    };
    if cache.sheet_rewrites.len() < 4096 {
        cache.sheet_rewrites.insert(key, out.clone());
    }
    out
}

impl FillFormulas {
    pub fn translate(&mut self, src: &str, dr: i64, dc: i64) -> String {
        use std::fmt::Write;
        let refs = match self.sources.get(src) {
            Some(cached) => cached,
            None if self.sources.len() >= 1024 => return translate(src, dr, dc, ""),
            None => self.sources.entry(src.into()).or_insert_with(|| copy_references(src)),
        };
        let Some(refs) = refs else { return translate(src, dr, dc, ""); };
        let mut out = String::with_capacity(src.len() + refs.len() * 3);
        let mut end = 0;
        for r in refs {
            let Some(row) = translated_axis(r.row, dr, r.row_abs, 1_048_576) else { return translate(src, dr, dc, ""); };
            let Some(col) = translated_axis(r.col, dc, r.col_abs, 16_384) else { return translate(src, dr, dc, ""); };
            out.push_str(&src[end..r.span.start]);
            if r.col_abs { out.push('$'); }
            append_copy_column(&mut out, col);
            if r.row_abs { out.push('$'); }
            write!(out, "{}", row + 1).unwrap();
            end = r.span.end;
        }
        out.push_str(&src[end..]);
        out
    }
}

pub(crate) fn parse_ext_qualifier(
    b: &[u8],
    formula: &str,
    i: usize,
) -> Option<ParsedExtQualifier> {
    if b.get(i) != Some(&b'[') {
        return None;
    }
    let mut j = i;
    let mut depth = 0usize;
    while j < b.len() {
        if b[j] == b'[' {
            depth += 1;
        } else if b[j] == b']' {
            depth -= 1;
        }
        j += 1;
        if depth == 0 {
            break;
        }
    }
    if depth != 0 || j <= i + 1 {
        return None;
    }
    let book_end = j;
    let book_tok = formula[i + 1..book_end - 1].to_owned();
    let raw_book_prefix = formula[i..book_end].to_owned();
    if b.get(j) == Some(&b'!') {
        return Some(ParsedExtQualifier {
            after_bang: j + 1,
            book_tok,
            sheet_part: ExtSheetPart::WorkbookScoped,
            whole_quoted: false,
            raw_book_prefix,
        });
    }
    let skip_sheet = |idx: usize| -> usize {
        if b.get(idx) == Some(&b'\'') {
            quoted_end(b, idx, b'\'')
        } else {
            skip_ident_chars(b, idx)
        }
    };
    let s1_end = skip_sheet(j);
    if s1_end == j {
        return None;
    }
    let s1_unquoted = unquote_sheet_endpoint(&formula[j..s1_end]);
    if b.get(s1_end) == Some(&b':') {
        let s2_start = s1_end + 1;
        let s2_end = skip_sheet(s2_start);
        if s2_end > s2_start && b.get(s2_end) == Some(&b'!') {
            let s2_unquoted = unquote_sheet_endpoint(&formula[s2_start..s2_end]);
            return Some(ParsedExtQualifier {
                after_bang: s2_end + 1,
                book_tok,
                sheet_part: ExtSheetPart::ThreeD(s1_unquoted, s2_unquoted),
                whole_quoted: false,
                raw_book_prefix,
            });
        }
        return None;
    }
    if b.get(s1_end) != Some(&b'!') {
        return None;
    }
    let sheet_part = if let Some((a, z)) = s1_unquoted.split_once(':') {
        ExtSheetPart::ThreeD(a.to_owned(), z.to_owned())
    } else {
        ExtSheetPart::Single(s1_unquoted)
    };
    Some(ParsedExtQualifier {
        after_bang: s1_end + 1,
        book_tok,
        sheet_part,
        whole_quoted: false,
        raw_book_prefix,
    })
}

/// Locate the outer `[book]` byte range `(open, close)` inside an unquoted
/// external qualifier (such as `[报表[终稿].xlsx]Sheet1`, `[[2026]预算.xlsx]Sheet1`,
/// or `C:\[2026]项目\[报表[终稿].xlsx]Sheet1`).
pub(crate) fn find_book_brackets(s: &str) -> Option<(usize, usize)> {
    let close = s.rfind(']')?;
    let before = &s[..close];
    let after_sep = before.rfind(['/', '\\']).map(|p| p + 1).unwrap_or(0);
    if before.as_bytes().get(after_sep) == Some(&b'[') {
        return Some((after_sep, close));
    }
    if before.starts_with('[') {
        return Some((0, close));
    }
    let bytes = before.as_bytes();
    let mut depth = 1usize;
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b']' => depth += 1,
            b'[' => {
                depth -= 1;
                if depth == 0 {
                    return Some((i, close));
                }
            }
            _ => {}
        }
    }
    before.rfind('[').map(|open| (open, close))
}

pub(crate) fn parse_quoted_ext_qualifier(
    b: &[u8],
    formula: &str,
    i: usize,
) -> Option<ParsedExtQualifier> {
    if b.get(i) != Some(&b'\'') {
        return None;
    }
    let qe = quoted_end(b, i, b'\'');
    if qe <= i + 1 || b.get(qe - 1) != Some(&b'\'') {
        return None;
    }
    let inner_raw = &formula[i + 1..qe - 1];
    if !inner_raw.contains('[') {
        return None;
    }
    let (after_bang, second_endpoint) = if b.get(qe) == Some(&b'!') {
        (qe + 1, None)
    } else if b.get(qe) == Some(&b':') {
        let mut j = qe + 1;
        if b.get(j) == Some(&b'\'') {
            j = quoted_end(b, j, b'\'');
        } else {
            j = skip_ident_chars(b, j);
        }
        if b.get(j) != Some(&b'!') {
            return None;
        }
        let sec = unquote_sheet_endpoint(&formula[qe + 1..j]);
        (j + 1, Some(sec))
    } else {
        return None;
    };
    let inner = if inner_raw.contains("''") {
        std::borrow::Cow::Owned(inner_raw.replace("''", "'"))
    } else {
        std::borrow::Cow::Borrowed(inner_raw)
    };
    let (open, close) = find_book_brackets(&inner)?;
    let book_tok = if open > 0 {
        format!("{}{}", &inner[..open], &inner[open + 1..close])
    } else {
        inner[open + 1..close].to_owned()
    };
    let raw_book_prefix = inner[..=close].to_owned();
    let sheet_rest = &inner[close + 1..];
    let sheet_part = if let Some(sec) = second_endpoint {
        ExtSheetPart::ThreeD(sheet_rest.to_owned(), sec)
    } else if sheet_rest.is_empty() {
        ExtSheetPart::WorkbookScoped
    } else if let Some((a, z)) = sheet_rest.split_once(':') {
        ExtSheetPart::ThreeD(a.to_owned(), z.to_owned())
    } else {
        ExtSheetPart::Single(sheet_rest.to_owned())
    };
    Some(ParsedExtQualifier {
        after_bang,
        book_tok,
        sheet_part,
        whole_quoted: true,
        raw_book_prefix,
    })
}

fn needs_ext_quotes(raw_book_prefix: &str, sheet: &str) -> bool {
    if !is_unquoted_local_sheet(sheet) {
        return true;
    }
    let Some(inner) = raw_book_prefix
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
    else {
        return true;
    };
    inner.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '\'' | '!' | ':' | ';' | ',' | '+' | '-' | '*' | '/' | '(' | ')' | '=' | '<'
                    | '>' | '&' | '^' | '\\' | '[' | ']'
            )
    })
}

fn format_ext_sheet_qualifier(
    raw_book_prefix: &str,
    new_sheet: &str,
    was_whole_quoted: bool,
) -> String {
    if !was_whole_quoted && !needs_ext_quotes(raw_book_prefix, new_sheet) {
        format!("{raw_book_prefix}{new_sheet}!")
    } else {
        format!(
            "'{}{}'!",
            raw_book_prefix.replace('\'', "''"),
            new_sheet.replace('\'', "''")
        )
    }
}

fn format_ext_3d_qualifier(
    raw_book_prefix: &str,
    a: &str,
    z: &str,
    was_whole_quoted: bool,
) -> String {
    if !was_whole_quoted
        && !needs_ext_quotes(raw_book_prefix, a)
        && !needs_ext_quotes(raw_book_prefix, z)
    {
        format!("{raw_book_prefix}{a}:{z}!")
    } else {
        format!(
            "'{}{}:{}'!",
            raw_book_prefix.replace('\'', "''"),
            a.replace('\'', "''"),
            z.replace('\'', "''")
        )
    }
}

/// 跳过 `[Book]...` 外部限定符（含 `[1]!`、`[1]Sheet!`、`[1]First:Third!`、`[1]'First':'Third'!`），
/// 只有结尾确实跟 `!` 才返回 bang 后的位置；否则可能是结构化表列引用（`Table1[Col]`），返回 `None`。
pub(crate) fn consume_ext_qualifier(b: &[u8], i: usize) -> Option<usize> {
    if b.get(i) != Some(&b'[') {
        return None;
    }
    let mut j = i;
    let mut depth = 0usize;
    while j < b.len() {
        if b[j] == b'[' {
            depth += 1;
        } else if b[j] == b']' {
            depth -= 1;
        }
        j += 1;
        if depth == 0 {
            break;
        }
    }
    if depth != 0 {
        return None;
    }
    if b.get(j) == Some(&b'!') {
        return Some(j + 1);
    }
    let skip_sheet = |idx: usize| -> usize {
        if b.get(idx) == Some(&b'\'') {
            quoted_end(b, idx, b'\'')
        } else {
            skip_ident_chars(b, idx)
        }
    };
    j = skip_sheet(j);
    if b.get(j) == Some(&b':') {
        j = skip_sheet(j + 1);
    }
    (b.get(j) == Some(&b'!')).then_some(j + 1)
}

/// 跳过单引号包住书名/表名的外部限定符（如 `'[1]First:Third'!` 或 `'[1]First 1':'Third 3'!`）。
pub(crate) fn consume_quoted_ext_qualifier(b: &[u8], formula: &str, i: usize) -> Option<usize> {
    if b.get(i) != Some(&b'\'') {
        return None;
    }
    let qe = quoted_end(b, i, b'\'');
    if qe <= i + 1 || b.get(qe - 1) != Some(&b'\'') {
        return None;
    }
    if !formula[i + 1..qe - 1].contains('[') {
        return None;
    }
    if b.get(qe) == Some(&b'!') {
        return Some(qe + 1);
    }
    if b.get(qe) == Some(&b':') {
        let mut j = qe + 1;
        if b.get(j) == Some(&b'\'') {
            j = quoted_end(b, j, b'\'');
        } else {
            j = skip_ident_chars(b, j);
        }
        if b.get(j) == Some(&b'!') {
            return Some(j + 1);
        }
    }
    None
}

/// 剪切/拖动源块 `src_rect = (r1, c1, r2, c2)` 从 `src_sheet` 平移 `(dr, dc)` 到 `dst_sheet` 后，
/// 重写任意公式中指向 `src_rect` 内部的单元格与区域引用（包括 `$A$1` 绝对引用，与 Excel 剪切/拖拽一致）。
pub fn relocate_moved_rect(
    formula: &str,
    own_sheet: &str,
    src_sheet: &str,
    src_rect: (u32, u32, u32, u32),
    dst_sheet: &str,
    dr: i64,
    dc: i64,
) -> String {
    relocate_moved_rows(formula, own_sheet, src_sheet, src_rect, dst_sheet, dr, dc, None, false)
}

/// A filtered cut compacts its sorted, visible source rows into contiguous destination rows.
/// Rewrite each token once so overlapping source and destination addresses cannot cascade.
pub fn relocate_moved_rows(
    formula: &str, own_sheet: &str, src_sheet: &str, src_rect: (u32,u32,u32,u32),
    dst_sheet: &str, dr: i64, dc: i64, rows: Option<&[u32]>, formula_moves: bool,
) -> String {
    relocate_mapped_rows(formula, own_sheet, src_sheet, src_rect, dst_sheet, dr, dc, rows, None, formula_moves, false)
}

/// The two sorted row lists describe the physical coordinates of each compact clipboard row.
pub fn relocate_mapped_rows(
    formula: &str, own_sheet: &str, src_sheet: &str, src_rect: (u32,u32,u32,u32),
    dst_sheet: &str, dr: i64, dc: i64, rows: Option<&[u32]>, dest_rows: Option<&[u32]>, formula_moves: bool, qualify: bool,
) -> String {
    relocate_cut_references(formula, own_sheet, src_sheet, src_rect, dst_sheet, dr, dc,
        rows, dest_rows, formula_moves, qualify, None)
}

pub(crate) fn relocate_inserted_axis(
    formula: &str,
    own_sheet: &str,
    src_sheet: &str,
    dst_sheet: &str,
    indices: &[u32],
    target: u32,
    columns: bool,
    formula_moves: bool,
) -> String {
    let first = indices[0];
    let last = indices[indices.len() - 1];
    let delta = i64::from(target) - i64::from(first);
    let sparse = (last - first + 1 != indices.len() as u32).then_some(indices);
    let (rect, dr, dc, rows, cols) = if columns {
        ((0, first, crate::sync::MAX_ROWS - 1, last), 0, delta, None, sparse)
    } else {
        ((first, 0, last, crate::sync::MAX_COLS - 1), delta, 0, sparse, None)
    };
    relocate_axis_cut(
        formula,
        own_sheet,
        src_sheet,
        rect,
        dst_sheet,
        dr,
        dc,
        rows,
        None,
        cols,
        formula_moves,
        false,
        None,
    )
}

fn relocate_cut_references(
    formula: &str, own_sheet: &str, src_sheet: &str, src_rect: (u32,u32,u32,u32),
    dst_sheet: &str, dr: i64, dc: i64, rows: Option<&[u32]>, dest_rows: Option<&[u32]>,
    formula_moves: bool, qualify: bool, report: Option<&pivot_move::Geometry>,
) -> String {
    relocate_axis_cut(formula, own_sheet, src_sheet, src_rect, dst_sheet, dr, dc,
                      rows, dest_rows, None, formula_moves, qualify, report)
}

/// A compact column list has the same semantics as a compact row list.
/// New cut-insert callers never supply both (mixed 2-D holes are not representable).
fn relocate_axis_cut(
    formula: &str, own_sheet: &str, src_sheet: &str, src_rect: (u32,u32,u32,u32),
    dst_sheet: &str, dr: i64, dc: i64, rows: Option<&[u32]>, dest_rows: Option<&[u32]>,
    columns: Option<&[u32]>,
    formula_moves: bool, qualify: bool, report: Option<&pivot_move::Geometry>,
) -> String {
    let same_sheet = src_sheet.eq_ignore_ascii_case(dst_sheet);
    if columns.is_none() && rows.is_none() && dest_rows.is_none() && same_sheet && dr == 0 && dc == 0 {
        return formula.to_string();
    }
    let (sr1, sc1, sr2, sc2) = (
        src_rect.0.min(src_rect.2),
        src_rect.1.min(src_rect.3),
        src_rect.0.max(src_rect.2),
        src_rect.1.max(src_rect.3),
    );
    let in_rect = |r: u32, c: u32| r >= sr1 && r <= sr2 && c >= sc1 && c <= sc2
        && rows.is_none_or(|visible| visible.binary_search(&r).is_ok())
        && columns.is_none_or(|visible| visible.binary_search(&c).is_ok());
    let complete = |mapped: Option<&[u32]>, a: u32, b: u32| mapped.is_none_or(|visible| {
        let lo = a.min(b);
        let hi = a.max(b);
        visible.partition_point(|&r| r <= hi) - visible.partition_point(|&r| r < lo)
            == (hi - lo + 1) as usize
    });
    let map_pt = |r: u32, c: u32| -> Option<(u32, u32)> {
        let offset_row = match rows {
            Some(visible) => sr1 + visible.binary_search(&r).ok()? as u32,
            None => r,
        };
        let nr = match dest_rows {
            Some(physical) => i64::from(*physical.get((offset_row - sr1) as usize)?),
            None => i64::from(offset_row).checked_add(dr)?,
        };
        let offset_col = match columns {
            Some(actual) => sc1 + actual.binary_search(&c).ok()? as u32,
            None => c,
        };
        let nc = i64::from(offset_col).checked_add(dc)?;
        if (0..1_048_576).contains(&nr) && (0..16_384).contains(&nc) {
            Some((nr as u32, nc as u32))
        } else {
            None
        }
    };
    let fmt_qual = |name: &str| -> String {
        if is_unquoted_local_sheet(name) {
            format!("{name}!")
        } else {
            format!("'{}'!", name.replace('\'', "''"))
        }
    };
    let write_destination = |out: &mut Vec<u8>, qual: &mut Option<(String, usize)>| {
        if !same_sheet || qualify {
            if let Some((_, qstart)) = qual.take() {
                out.truncate(qstart);
            }
            if qualify || !formula_moves && !own_sheet.eq_ignore_ascii_case(dst_sheet) {
                out.extend_from_slice(fmt_qual(dst_sheet).as_bytes());
            }
        }
    };
    let full_rows = sc1 == 0 && sc2 == crate::sync::MAX_COLS - 1;
    let full_cols = sr1 == 0 && sr2 == crate::sync::MAX_ROWS - 1;

    let b = formula.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(formula.len() + 16);
    let mut i = 0usize;
    let mut qual: Option<(String, usize)> = None; // (sheet_name, start_in_out)
    while i < b.len() {
        let c = b[i];
        if c == b'"' {
            let start = i;
            i += 1;
            while i < b.len() {
                if b[i] == b'"' {
                    if b.get(i + 1) == Some(&b'"') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.extend_from_slice(&b[start..i]);
            qual = None;
            continue;
        }
        // Jan:Mar!B2 is a 3D span. In Mar!B2:Mar!C3 the first qualifier
        // has already been consumed, so B2:Mar! is not a sheet span.
        if qual.is_none()
            && let Some(after_bang) = consume_quoted_ext_qualifier(b, formula, i)
                .or_else(|| consume_3d_qualifier(b, i))
        {
            out.extend_from_slice(&b[i..after_bang]);
            qual = Some(("\0EXT".into(), out.len()));
            i = after_bang;
            continue;
        }
        if c == b'\'' {
            let start = i;
            let out_start = out.len();
            i += 1;
            let ns = i;
            while i < b.len() {
                if b[i] == b'\'' {
                    if b.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            let name = &formula[ns..i];
            if i < b.len() {
                i += 1;
            }
            out.extend_from_slice(&b[start..i]);
            if b.get(i) == Some(&b'!') {
                qual = Some((name.replace("''", "'"), out_start));
                out.push(b'!');
                i += 1;
            }
            continue;
        }
        if let Some(after_bang) = consume_ext_qualifier(b, i) {
            out.extend_from_slice(&b[i..after_bang]);
            qual = Some(("\0EXT".into(), out.len()));
            i = after_bang;
            continue;
        }
        if c == b'[' {
            let start = i;
            i = skip_bracket_group(b, formula, i);
            out.extend_from_slice(&b[start..i]);
            qual = None;
            continue;
        }
        if is_ident_start_at(b, i) && !is_ident_before(b, i) {
            let start = i;
            let mut j = i;
            while let Some(len) = bare_sheet_char_len_at(b, j) {
                j += len;
            }
            if b.get(j) == Some(&b'!') {
                let out_start = out.len();
                out.extend_from_slice(&b[start..=j]);
                qual = Some((formula[start..j].to_string(), out_start));
                i = j + 1;
                continue;
            }
        }
        // A whole axis follows a cut only when every referenced cell moves together.
        // Otherwise a formula changing sheets must keep reading the original sheet.
        if (full_rows || full_cols || formula_moves && !same_sheet)
            && (c == b'$' || c.is_ascii_alphanumeric())
            && !is_ident_before(b, i)
            && let Some((
                end,
                mut axis @ (SharedSlotKind::RowRange { .. } | SharedSlotKind::ColRange { .. }),
                _,
            )) = parse_ref_slot(b, formula, i, QualRef::Own)
        {
            let ref_sheet = qual.as_ref().map_or(own_sheet, |(s, _)| s.as_str());
            let moved = ref_sheet.eq_ignore_ascii_case(src_sheet) && match &mut axis {
                SharedSlotKind::RowRange { r1, r2, .. }
                    if full_rows && in_rect(*r1, 0) && in_rect(*r2, 0) && complete(rows, *r1, *r2) =>
                {
                    map_pt(*r1, 0).zip(map_pt(*r2, 0)).is_some_and(|((a, _), (b, _))| {
                        if a.abs_diff(b) != r1.abs_diff(*r2) { return false; }
                        (*r1, *r2) = (a, b);
                        true
                    })
                }
                SharedSlotKind::ColRange { c1, c2, .. }
                    if full_cols && in_rect(0, *c1) && in_rect(0, *c2) && complete(rows, sr1, sr2) && complete(columns, *c1, *c2) =>
                {
                    map_pt(0, *c1).zip(map_pt(0, *c2)).is_some_and(|((_, a), (_, b))| {
                        (*c1, *c2) = (a, b);
                        true
                    })
                }
                _ => false,
            };
            if moved {
                write_destination(&mut out, &mut qual);
                let mut text = String::new();
                SharedFormulaTemplate::emit_slot(&axis, None, 0, 0, &mut text);
                out.extend_from_slice(text.as_bytes());
            } else {
                if formula_moves && !same_sheet && qual.is_none() {
                    out.extend_from_slice(fmt_qual(src_sheet).as_bytes());
                }
                out.extend_from_slice(&b[i..end]);
            }
            i = end;
            qual = None;
            continue;
        }
        if (c == b'$' || c.is_ascii_alphabetic())
            && !is_ident_before(b, i)
        {
            let mut p = i;
            let d1 = if b.get(p) == Some(&b'$') { p += 1; true } else { false };
            let ls = p;
            while p < b.len() && b[p].is_ascii_alphabetic() { p += 1; }
            let letters = &b[ls..p];
            if !letters.is_empty() && letters.len() <= 3 {
                let d2 = if b.get(p) == Some(&b'$') { p += 1; true } else { false };
                let ds = p;
                while p < b.len() && b[p].is_ascii_digit() { p += 1; }
                let digits = &b[ds..p];
                if !digits.is_empty()
                    && !b.get(p).is_some_and(|x| *x == b'(' || *x == b'$')
                    && !is_ident_at(b, p)
                    && let (Some(c1), Some(r1)) = (col_index(letters), row_index(digits))
                {
                    let ref_sheet = qual.as_ref().map_or(own_sheet, |(s, _)| s.as_str());
                    let targets_src = ref_sheet.eq_ignore_ascii_case(src_sheet);
                    // Check range A1:B2
                    if b.get(p) == Some(&b':') {
                        let mut q = p + 1;
                        // Parse both endpoints as one range even when the second
                        // repeats the sheet name. A partial cut must not split it.
                        if qual.is_some()
                            && let Some(end) = consume_sheet_atom(b, q)
                            && b.get(end) == Some(&b'!')
                        {
                            let name = &formula[q..end];
                            let name = name.strip_prefix('\'').and_then(|s| s.strip_suffix('\''))
                                .map(|s| s.replace("''", "'"));
                            if name.as_deref().unwrap_or(&formula[q..end]).eq_ignore_ascii_case(ref_sheet) {
                                q = end + 1;
                            }
                        }
                        let repeated_qualifier = &formula[p + 1..q];
                        let d3 = if b.get(q) == Some(&b'$') { q += 1; true } else { false };
                        let ls2 = q;
                        while q < b.len() && b[q].is_ascii_alphabetic() { q += 1; }
                        let letters2 = &b[ls2..q];
                        let d4 = if b.get(q) == Some(&b'$') { q += 1; true } else { false };
                        let ds2 = q;
                        while q < b.len() && b[q].is_ascii_digit() { q += 1; }
                        let digits2 = &b[ds2..q];
                        if !letters2.is_empty()
                            && !digits2.is_empty()
                            && !b.get(q).is_some_and(|x| *x == b'(' || *x == b'$')
                            && !is_ident_at(b, q)
                            && let (Some(c2), Some(r2)) = (col_index(letters2), row_index(digits2))
                        {
                            let covered = targets_src && r1.min(r2)>=sr1 && r1.max(r2)<=sr2
                                && c1.min(c2)>=sc1 && c1.max(c2)<=sc2;
                            let all_moved = covered && complete(rows, r1, r2) && complete(columns, c1, c2);
                            let split_destination = all_moved && dest_rows.is_some()
                                && map_pt(r1,c1).zip(map_pt(r2,c2))
                                    .is_some_and(|(a,b)| a.0.abs_diff(b.0)>r1.abs_diff(r2));
                            if covered && (!all_moved || split_destination) {
                                // A filtered cut can split a range into source and destination areas.
                                // Keep hidden source rows in place and preserve the order of the areas.
                                let (start, end, actual) = if columns.is_some() {
                                    (c1, c2, columns)
                                } else {
                                    (r1, r2, rows)
                                };
                                let lo = start.min(end);
                                let hi = start.max(end);
                                let visible = actual.map(|rs| &rs[rs.partition_point(|&r|r<lo)..rs.partition_point(|&r|r<=hi)]);
                                if visible.is_none_or(|rs| !rs.is_empty()) {
                                    let mut bands: Vec<(bool,u32,u32)> = Vec::new();
                                    let mut push = |moved: bool,first: u32,last: u32| {
                                        if let Some((prev,_,end))=bands.last_mut() && *prev==moved && *end+1==first { *end=last; }
                                        else { bands.push((moved,first,last)); }
                                    };
                                    let mut next = lo;
                                    let mut record = |r| {
                                        if next<r { push(false,next,r-1); }
                                        let mapped = if columns.is_some() {
                                            map_pt(r1,r).map(|p| p.1)
                                        } else {
                                            map_pt(r,c1).map(|p| p.0)
                                        };
                                        if let Some(nr) = mapped { push(true,nr,nr); }
                                        next=r+1;
                                    };
                                    match visible {
                                        Some(actual) => actual.iter().copied().for_each(&mut record),
                                        None => (lo..=hi).for_each(&mut record),
                                    }
                                    if next<=hi { push(false,next,hi); }
                                    if start>end { bands.reverse(); }
                                    let explicit=qual.is_some();
                                    if let Some((_,start))=qual.take() { out.truncate(start); }
                                    let context=if formula_moves {dst_sheet} else {own_sheet};
                                    let mut areas=Vec::with_capacity(bands.len());
                                    for (moved,mut a,mut z) in bands {
                                        if start>end { std::mem::swap(&mut a,&mut z); }
                                        let sh=if moved {dst_sheet} else {src_sheet};
                                        let prefix=if qualify || !sh.eq_ignore_ascii_case(context) || (same_sheet && explicit) { fmt_qual(sh) } else { String::new() };
                                        let (x,y,p,q) = if columns.is_some() {
                                            (a, z, r1, r2)
                                        } else {
                                            let col=|c:u32| if moved {(i64::from(c)+dc) as u32} else {c};
                                            (col(c1), col(c2), a, z)
                                        };
                                        areas.push(format!("{prefix}{}{}{}{}:{}{}{}{}",
                                            if d1 {"$"} else {""},col_label(x),if d2 {"$"} else {""},p+1,
                                            if d3 {"$"} else {""},col_label(y),if d4 {"$"} else {""},q+1));
                                    }
                                    out.push(b'(');
                                    out.extend_from_slice(areas.join(",").as_bytes());
                                    out.push(b')');
                                    i=q;
                                    continue;
                                }
                            }
                            if all_moved {
                                write_destination(&mut out, &mut qual);
                                let rhs = if repeated_qualifier.is_empty() || (same_sheet && !qualify) {
                                    std::borrow::Cow::Borrowed(repeated_qualifier)
                                } else if qualify || !formula_moves && !own_sheet.eq_ignore_ascii_case(dst_sheet) {
                                    std::borrow::Cow::Owned(fmt_qual(dst_sheet))
                                } else {
                                    std::borrow::Cow::Borrowed("")
                                };
                                let txt = match (map_pt(r1, c1), map_pt(r2, c2)) {
                                    (Some((nr1, nc1)), Some((nr2, nc2))) => format!(
                                        "{}{}{}{}:{rhs}{}{}{}{}",
                                        if d1 { "$" } else { "" }, col_label(nc1),
                                        if d2 { "$" } else { "" }, nr1 + 1,
                                        if d3 { "$" } else { "" }, col_label(nc2),
                                        if d4 { "$" } else { "" }, nr2 + 1,
                                    ),
                                    _ => {
                                        if b.get(q) == Some(&b'#') {
                                            q += 1;
                                        }
                                        "#REF!".to_string()
                                    }
                                };
                                out.extend_from_slice(txt.as_bytes());
                            } else {
                                if formula_moves && !same_sheet && qual.is_none() {
                                    out.extend_from_slice(fmt_qual(src_sheet).as_bytes());
                                }
                                let adjusted = report.and_then(|movement| movement.remaining_range(
                                    targets_src, ref_sheet.eq_ignore_ascii_case(dst_sheet),
                                    (r1, c1, r2, c2), (d1, d2, d3, d4),
                                ));
                                out.extend_from_slice(adjusted.as_deref().map_or(&b[i..q], str::as_bytes));
                            }
                            i = q;
                            qual = None;
                            continue;
                        }
                    }
                    if targets_src && in_rect(r1, c1) {
                        write_destination(&mut out, &mut qual);
                        let txt = match map_pt(r1, c1) {
                            Some((nr, nc)) => format!(
                                "{}{}{}{}",
                                if d1 { "$" } else { "" }, col_label(nc),
                                if d2 { "$" } else { "" }, nr + 1,
                            ),
                            None => {
                                if b.get(p) == Some(&b'#') {
                                    p += 1;
                                }
                                "#REF!".to_string()
                            }
                        };
                        out.extend_from_slice(txt.as_bytes());
                    } else {
                        if formula_moves && !same_sheet && qual.is_none() {
                            out.extend_from_slice(fmt_qual(src_sheet).as_bytes());
                        }
                        if report.is_some_and(|m| ref_sheet.eq_ignore_ascii_case(dst_sheet) && m.overwrites(r1, c1)) {
                            if b.get(p) == Some(&b'#') {
                                p += 1;
                            }
                            out.extend_from_slice(b"#REF!");
                        } else {
                            out.extend_from_slice(&b[i..p]);
                        }
                    }
                    i = p;
                    qual = None;
                    continue;
                }
            }
        }
        if matches!(c, b'!' | b'+' | b'-' | b'*' | b'/' | b'^' | b'&' | b',' | b';' | b'(' | b')' | b'=' | b'<' | b'>') {
            qual = None;
        }
        out.push(c);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 当外部源工作簿把 `src_sheet` 上的 `src_rect` 剪切/拖动平移 `(dr, dc)` 到 `dst_sheet` 后，
/// 重写当前公式里指向该外部工作簿 `src_sheet` 且落在 `src_rect` 内的单元格、区域与整行/整列引用。
pub fn relocate_external_moved_range(
    formula: &str,
    src_sheet: &str,
    src_rect: (u32, u32, u32, u32),
    dst_sheet: &str,
    dr: i64,
    dc: i64,
    rows: Option<&[u32]>,
    dest_rows: Option<&[u32]>,
    ext: &ExternalBookMatcher,
) -> String {
    let same_sheet = src_sheet.eq_ignore_ascii_case(dst_sheet);
    if ext.is_empty()
        || !formula.as_bytes().contains(&b'[')
        || (rows.is_none() && dest_rows.is_none() && same_sheet && dr == 0 && dc == 0)
    {
        return formula.to_string();
    }
    let (sr1, sc1, sr2, sc2) = (
        src_rect.0.min(src_rect.2),
        src_rect.1.min(src_rect.3),
        src_rect.0.max(src_rect.2),
        src_rect.1.max(src_rect.3),
    );
    let in_rect = |r: u32, c: u32| {
        r >= sr1
            && r <= sr2
            && c >= sc1
            && c <= sc2
            && rows.is_none_or(|visible| visible.binary_search(&r).is_ok())
    };
    let whole_range_moved = |a: u32, b: u32| {
        rows.is_none_or(|visible| {
            let lo = a.min(b);
            let hi = a.max(b);
            visible.partition_point(|&r| r <= hi) - visible.partition_point(|&r| r < lo)
                == (hi - lo + 1) as usize
        })
    };
    let map_pt = |r: u32, c: u32| -> Option<(u32, u32)> {
        let offset_row = match rows {
            Some(visible) => sr1 + visible.binary_search(&r).ok()? as u32,
            None => r,
        };
        let nr = match dest_rows {
            Some(physical) => i64::from(*physical.get((offset_row - sr1) as usize)?),
            None => i64::from(offset_row).checked_add(dr)?,
        };
        let nc = (c as i64).checked_add(dc)?;
        if (0..1_048_576).contains(&nr) && (0..16_384).contains(&nc) {
            Some((nr as u32, nc as u32))
        } else {
            None
        }
    };
    let full_rows = sc1 == 0 && sc2 == crate::sync::MAX_COLS - 1;
    let full_cols = sr1 == 0 && sr2 == crate::sync::MAX_ROWS - 1;

    let b = formula.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(formula.len() + 16);
    let mut i = 0usize;
    let mut ext_qual: Option<(ParsedExtQualifier, usize)> = None;
    while i < b.len() {
        let c = b[i];
        if c == b'"' {
            let start = i;
            i = quoted_end(b, i, b'"');
            out.extend_from_slice(&b[start..i]);
            ext_qual = None;
            continue;
        }
        if ext_qual.is_none()
            && let Some(p) = parse_quoted_ext_qualifier(b, formula, i)
        {
            let out_start = out.len();
            out.extend_from_slice(&b[i..p.after_bang]);
            let after = p.after_bang;
            if ext.matches(&p.book_tok)
                && matches!(&p.sheet_part, ExtSheetPart::Single(s) if s.eq_ignore_ascii_case(src_sheet))
            {
                ext_qual = Some((p, out_start));
            }
            i = after;
            continue;
        }
        if let Some(p) = parse_ext_qualifier(b, formula, i) {
            let out_start = out.len();
            out.extend_from_slice(&b[i..p.after_bang]);
            let after = p.after_bang;
            if ext.matches(&p.book_tok)
                && matches!(&p.sheet_part, ExtSheetPart::Single(s) if s.eq_ignore_ascii_case(src_sheet))
            {
                ext_qual = Some((p, out_start));
            } else {
                ext_qual = None;
            }
            i = after;
            continue;
        }
        if c == b'\'' {
            let start = i;
            i = quoted_end(b, i, b'\'');
            if b.get(i) == Some(&b'!') {
                i += 1;
            }
            out.extend_from_slice(&b[start..i]);
            ext_qual = None;
            continue;
        }
        if c == b'[' {
            let start = i;
            i = skip_bracket_group(b, formula, i);
            out.extend_from_slice(&b[start..i]);
            ext_qual = None;
            continue;
        }
        if is_ident_start_at(b, i) && !is_ident_before(b, i) {
            let start = i;
            let mut j = i;
            while let Some(len) = bare_sheet_char_len_at(b, j) {
                j += len;
            }
            if b.get(j) == Some(&b'!') {
                out.extend_from_slice(&b[start..=j]);
                ext_qual = None;
                i = j + 1;
                continue;
            }
        }
        if let Some((ref active_p, qstart)) = ext_qual {
            // Whole-row or whole-column reference following matching external qualifier.
            if (full_rows || full_cols)
                && (c == b'$' || c.is_ascii_alphanumeric())
                && !is_ident_before(b, i)
                && let Some((
                    end,
                    mut axis @ (SharedSlotKind::RowRange { .. } | SharedSlotKind::ColRange { .. }),
                    _,
                )) = parse_ref_slot(b, formula, i, QualRef::Own)
            {
                let moved = match &mut axis {
                    SharedSlotKind::RowRange { r1, r2, .. }
                        if full_rows
                            && in_rect(*r1, 0)
                            && in_rect(*r2, 0)
                            && whole_range_moved(*r1, *r2) =>
                    {
                        map_pt(*r1, 0)
                            .zip(map_pt(*r2, 0))
                            .is_some_and(|((a, _), (b, _))| {
                                if a.abs_diff(b) != r1.abs_diff(*r2) {
                                    return false;
                                }
                                (*r1, *r2) = (a, b);
                                true
                            })
                    }
                    SharedSlotKind::ColRange { c1, c2, .. }
                        if full_cols
                            && in_rect(0, *c1)
                            && in_rect(0, *c2)
                            && whole_range_moved(sr1, sr2) =>
                    {
                        map_pt(0, *c1)
                            .zip(map_pt(0, *c2))
                            .is_some_and(|((_, a), (_, b))| {
                                (*c1, *c2) = (a, b);
                                true
                            })
                    }
                    _ => false,
                };
                if moved {
                    if !same_sheet {
                        let repl = format_ext_sheet_qualifier(
                            &active_p.raw_book_prefix,
                            dst_sheet,
                            active_p.whole_quoted,
                        );
                        out.truncate(qstart);
                        out.extend_from_slice(repl.as_bytes());
                    }
                    let mut text = String::new();
                    SharedFormulaTemplate::emit_slot(&axis, None, 0, 0, &mut text);
                    out.extend_from_slice(text.as_bytes());
                } else {
                    out.extend_from_slice(&b[i..end]);
                }
                i = end;
                ext_qual = None;
                continue;
            }
            if (c == b'$' || c.is_ascii_alphabetic()) && !is_ident_before(b, i) {
                let mut p = i;
                let d1 = if b.get(p) == Some(&b'$') { p += 1; true } else { false };
                let ls = p;
                while p < b.len() && b[p].is_ascii_alphabetic() { p += 1; }
                let letters = &b[ls..p];
                if !letters.is_empty() && letters.len() <= 3 {
                    let d2 = if b.get(p) == Some(&b'$') { p += 1; true } else { false };
                    let ds = p;
                    while p < b.len() && b[p].is_ascii_digit() { p += 1; }
                    let digits = &b[ds..p];
                    if !digits.is_empty()
                        && !b.get(p).is_some_and(|x| *x == b'(' || *x == b'$')
                        && !is_ident_at(b, p)
                        && let (Some(c1), Some(r1)) = (col_index(letters), row_index(digits))
                    {
                        if b.get(p) == Some(&b':') {
                            let mut q = p + 1;
                            let mut rhs_ext: Option<ParsedExtQualifier> = None;
                            if let Some(p2) = parse_quoted_ext_qualifier(b, formula, q)
                                .or_else(|| parse_ext_qualifier(b, formula, q))
                                && ext.matches(&p2.book_tok)
                                && matches!(&p2.sheet_part, ExtSheetPart::Single(s) if s.eq_ignore_ascii_case(src_sheet))
                            {
                                q = p2.after_bang;
                                rhs_ext = Some(p2);
                            }
                            let repeated_qualifier = &formula[p + 1..q];
                            let d3 = if b.get(q) == Some(&b'$') { q += 1; true } else { false };
                            let ls2 = q;
                            while q < b.len() && b[q].is_ascii_alphabetic() { q += 1; }
                            let letters2 = &b[ls2..q];
                            let d4 = if b.get(q) == Some(&b'$') { q += 1; true } else { false };
                            let ds2 = q;
                            while q < b.len() && b[q].is_ascii_digit() { q += 1; }
                            let digits2 = &b[ds2..q];
                            if !letters2.is_empty()
                                && !digits2.is_empty()
                                && !b.get(q).is_some_and(|x| *x == b'(' || *x == b'$')
                                && !is_ident_at(b, q)
                                && let (Some(c2), Some(r2)) = (col_index(letters2), row_index(digits2))
                            {
                                let covered = r1.min(r2) >= sr1
                                    && r1.max(r2) <= sr2
                                    && c1.min(c2) >= sc1
                                    && c1.max(c2) <= sc2;
                                let all_moved = covered && whole_range_moved(r1, r2);
                                let split_destination = all_moved
                                    && dest_rows.is_some()
                                    && map_pt(r1, c1)
                                        .zip(map_pt(r2, c2))
                                        .is_some_and(|(a, b)| a.0.abs_diff(b.0) > r1.abs_diff(r2));
                                if covered && (!all_moved || split_destination) {
                                    let lo = r1.min(r2);
                                    let hi = r1.max(r2);
                                    let visible = rows.map(|rs| {
                                        &rs[rs.partition_point(|&r| r < lo)
                                            ..rs.partition_point(|&r| r <= hi)]
                                    });
                                    if visible.is_none_or(|rs| !rs.is_empty()) {
                                        let mut bands: Vec<(bool, u32, u32)> = Vec::new();
                                        let mut push = |moved: bool, first: u32, last: u32| {
                                            if let Some((prev, _, end)) = bands.last_mut()
                                                && *prev == moved
                                                && *end + 1 == first
                                            {
                                                *end = last;
                                            } else {
                                                bands.push((moved, first, last));
                                            }
                                        };
                                        let mut next = lo;
                                        let mut record = |r| {
                                            if next < r {
                                                push(false, next, r - 1);
                                            }
                                            if let Some((nr, _)) = map_pt(r, c1) {
                                                push(true, nr, nr);
                                            }
                                            next = r + 1;
                                        };
                                        match visible {
                                            Some(actual) => actual.iter().copied().for_each(&mut record),
                                            None => (lo..=hi).for_each(&mut record),
                                        }
                                        if next <= hi {
                                            push(false, next, hi);
                                        }
                                        if r1 > r2 {
                                            bands.reverse();
                                        }
                                        let prefix_book = active_p.raw_book_prefix.clone();
                                        let whole_q = active_p.whole_quoted;
                                        out.truncate(qstart);
                                        let mut areas = Vec::with_capacity(bands.len());
                                        for (moved, mut a, mut z) in bands {
                                            if r1 > r2 {
                                                std::mem::swap(&mut a, &mut z);
                                            }
                                            let sh_name = if moved { dst_sheet } else { src_sheet };
                                            let prefix = format_ext_sheet_qualifier(
                                                &prefix_book,
                                                sh_name,
                                                whole_q,
                                            );
                                            let col = |c: u32| {
                                                col_label(if moved {
                                                    (i64::from(c) + dc) as u32
                                                } else {
                                                    c
                                                })
                                            };
                                            areas.push(format!(
                                                "{prefix}{}{}{}{}:{}{}{}{}",
                                                if d1 { "$" } else { "" },
                                                col(c1),
                                                if d2 { "$" } else { "" },
                                                a + 1,
                                                if d3 { "$" } else { "" },
                                                col(c2),
                                                if d4 { "$" } else { "" },
                                                z + 1
                                            ));
                                        }
                                        out.push(b'(');
                                        out.extend_from_slice(areas.join(",").as_bytes());
                                        out.push(b')');
                                        i = q;
                                        ext_qual = None;
                                        continue;
                                    }
                                }
                                if all_moved {
                                    if !same_sheet {
                                        let repl = format_ext_sheet_qualifier(
                                            &active_p.raw_book_prefix,
                                            dst_sheet,
                                            active_p.whole_quoted,
                                        );
                                        out.truncate(qstart);
                                        out.extend_from_slice(repl.as_bytes());
                                    }
                                    let rhs = if let Some(ref p2) = rhs_ext
                                        && !same_sheet
                                    {
                                        std::borrow::Cow::Owned(format_ext_sheet_qualifier(
                                            &p2.raw_book_prefix,
                                            dst_sheet,
                                            p2.whole_quoted,
                                        ))
                                    } else {
                                        std::borrow::Cow::Borrowed(repeated_qualifier)
                                    };
                                    let txt = match (map_pt(r1, c1), map_pt(r2, c2)) {
                                        (Some((nr1, nc1)), Some((nr2, nc2))) => format!(
                                            "{}{}{}{}:{rhs}{}{}{}{}",
                                            if d1 { "$" } else { "" },
                                            col_label(nc1),
                                            if d2 { "$" } else { "" },
                                            nr1 + 1,
                                            if d3 { "$" } else { "" },
                                            col_label(nc2),
                                            if d4 { "$" } else { "" },
                                            nr2 + 1,
                                        ),
                                        _ => {
                                            if b.get(q) == Some(&b'#') {
                                                q += 1;
                                            }
                                            "#REF!".to_string()
                                        }
                                    };
                                    out.extend_from_slice(txt.as_bytes());
                                } else {
                                    out.extend_from_slice(&b[i..q]);
                                }
                                i = q;
                                ext_qual = None;
                                continue;
                            }
                        }
                        if in_rect(r1, c1) {
                            if !same_sheet {
                                let repl = format_ext_sheet_qualifier(
                                    &active_p.raw_book_prefix,
                                    dst_sheet,
                                    active_p.whole_quoted,
                                );
                                out.truncate(qstart);
                                out.extend_from_slice(repl.as_bytes());
                            }
                            let txt = match map_pt(r1, c1) {
                                Some((nr, nc)) => format!(
                                    "{}{}{}{}",
                                    if d1 { "$" } else { "" },
                                    col_label(nc),
                                    if d2 { "$" } else { "" },
                                    nr + 1,
                                ),
                                None => {
                                    if b.get(p) == Some(&b'#') {
                                        p += 1;
                                    }
                                    "#REF!".to_string()
                                }
                            };
                            out.extend_from_slice(txt.as_bytes());
                        } else {
                            out.extend_from_slice(&b[i..p]);
                        }
                        i = p;
                        ext_qual = None;
                        continue;
                    }
                }
            }
        }
        if matches!(
            c,
            b'!' | b'+' | b'-' | b'*' | b'/' | b'^' | b'&' | b',' | b';' | b'(' | b')' | b'='
                | b'<' | b'>'
        ) {
            ext_qual = None;
        }
        if c >= 0x80 {
            let ch = formula[i..].chars().next().expect("valid UTF-8");
            let n = ch.len_utf8();
            out.extend_from_slice(&b[i..i + n]);
            i += n;
        } else {
            out.push(c);
            i += 1;
        }
    }
    String::from_utf8(out).expect("external move rewriting preserves UTF-8")
}

pub(crate) fn permute_axis_with_shift_into(
    formula: &str,
    sh: &Shift,
    from: u32,
    n: u32,
    at: u32,
    out: &mut Vec<u8>,
) -> bool {
    if n == 0 || from == at {
        return false;
    }
    rewrite_with_into(formula, &AxisMapper::permute(sh, from, n, at, None), out)
}

pub(crate) fn rewrite_external_permute_into(
    formula: &str,
    sh: &Shift,
    from: u32,
    n: u32,
    at: u32,
    ext: &ExternalBookMatcher,
    out: &mut Vec<u8>,
) -> bool {
    if n == 0 || from == at || ext.is_empty() {
        return false;
    }
    rewrite_with_into(formula, &AxisMapper::permute(sh, from, n, at, Some(ext)), out)
}

pub fn rewrite_external_permute(
    formula: &str,
    axis: Axis,
    from: u32,
    n: u32,
    at: u32,
    target_sheet: &str,
    ext: &ExternalBookMatcher,
) -> String {
    if n == 0 || from == at || ext.is_empty() {
        return formula.to_owned();
    }
    let lo = from.min(at);
    let hi = (from + n).max(at + n);
    let sh = Shift {
        axis,
        at: lo,
        n: hi - lo,
        delete: false,
        target_sheet: target_sheet.to_owned(),
        own_sheet: String::new(),
        ..Default::default()
    };
    rewrite_with(formula, &AxisMapper::permute(&sh, from, n, at, Some(ext)))
}

/// A formula copied from beside a new row: its `$` rows moved with the insertion, while its
/// relative rows are still counted from the formula itself.
pub(crate) fn rewrite_locked_rows(formula: &str, sheet: &str, at: u32, n: u32) -> String {
    let shift = Shift {
        at,
        n,
        own_sheet: sheet.to_owned(),
        target_sheet: sheet.to_owned(),
        ..Default::default()
    };
    let mapped = MappedShift { shift: &shift, insertions: &[] };
    rewrite_with(formula, &AxisMapper { locked_only: true, ..AxisMapper::mapped(&mapped) })
}

/// 改写一条公式（不带前导 `=` 也可以）
pub fn rewrite(formula: &str, sh: &Shift) -> String {
    rewrite_mapped(formula, &MappedShift { shift: sh, insertions: &[] })
}

pub(crate) fn rewrite_mapped(formula: &str, sh: &MappedShift) -> String {
    rewrite_with(formula, &AxisMapper::mapped(sh))
}

pub(crate) fn rewrite_external_mapped_into(
    formula: &str,
    sh: &MappedShift,
    ext: &ExternalBookMatcher,
    out: &mut Vec<u8>,
) -> bool {
    if ext.is_empty() {
        return false;
    }
    rewrite_with_into(formula, &AxisMapper::mapped_ext(sh, Some(ext)), out)
}

pub(crate) fn rewrite_external_mapped(
    formula: &str,
    sh: &MappedShift,
    ext: &ExternalBookMatcher,
) -> String {
    if ext.is_empty() {
        return formula.to_owned();
    }
    rewrite_with(formula, &AxisMapper::mapped_ext(sh, Some(ext)))
}

pub fn rewrite_external(formula: &str, sh: &Shift, ext: &ExternalBookMatcher) -> String {
    rewrite_external_mapped(formula, &MappedShift { shift: sh, insertions: &[] }, ext)
}

pub(crate) fn rewrite_cell_for_source(formula: &str, sh: &Shift, biff8: bool) -> String {
    rewrite_mapped_cell_for_source(formula, &MappedShift { shift: sh, insertions: &[] }, biff8)
}

pub(crate) fn rewrite_mapped_cell_for_source(formula: &str, sh: &MappedShift, biff8: bool) -> String {
    if biff8 && sh.axis == Axis::Row && !sh.delete && sh.col_filter.is_none()
        && sh.translate.is_none()
    {
        rewrite_with(formula, &AxisMapper::biff8_row_insert(sh))
    } else {
        rewrite_mapped(formula, sh)
    }
}

pub(crate) fn rewrite_mapped_cell_for_source_into(
    formula: &str,
    sh: &MappedShift,
    biff8: bool,
    out: &mut Vec<u8>,
) -> bool {
    if biff8 && sh.axis == Axis::Row && !sh.delete && sh.col_filter.is_none()
        && sh.translate.is_none()
    {
        rewrite_with_into(formula, &AxisMapper::biff8_row_insert(sh), out)
    } else {
        rewrite_with_into(formula, &AxisMapper::mapped(sh), out)
    }
}

#[cfg(test)]
pub(crate) fn rewrite_mapped_cell_for_source_opt(
    formula: &str,
    sh: &MappedShift,
    biff8: bool,
) -> Option<String> {
    if biff8 && sh.axis == Axis::Row && !sh.delete && sh.col_filter.is_none()
        && sh.translate.is_none()
    {
        rewrite_with_opt(formula, &AxisMapper::biff8_row_insert(sh))
    } else {
        rewrite_with_opt(formula, &AxisMapper::mapped(sh))
    }
}

fn rewrite_with(formula: &str, sh: &AxisMapper) -> String {
    rewrite_with_opt(formula, sh).unwrap_or_else(|| formula.to_owned())
}

fn rewrite_with_opt(formula: &str, sh: &AxisMapper) -> Option<String> {
    let mut out = Vec::new();
    if !rewrite_with_into(formula, sh, &mut out) {
        return None;
    }
    Some(
        String::from_utf8(out)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
    )
}

enum QualState<'a> {
    Own,
    LocalSheet(std::borrow::Cow<'a, str>),
    ExternalSheet(String, String),
    ExternalOr3D,
}

impl<'a> QualState<'a> {
    #[inline]
    fn as_ref(&self) -> QualRef<'_> {
        match self {
            Self::Own => QualRef::Own,
            Self::LocalSheet(s) => QualRef::LocalSheet(s.as_ref()),
            Self::ExternalSheet(b, s) => QualRef::ExternalSheet(b.as_str(), s.as_str()),
            Self::ExternalOr3D => QualRef::ExternalOr3D,
        }
    }
}

/// Rewrite references in `formula` into `out`, returning `true` iff at least one
/// reference changed. When returning `false`, `out` is untouched (zero allocations!).
fn rewrite_with_into(formula: &str, sh: &AxisMapper, out: &mut Vec<u8>) -> bool {
    rewrite_references(formula, sh, out, None)
}

/// Called only on an already parsed, sheetless A1 reference. CELLAN names
/// select a sheet at evaluation time, but positions within it are fixed.
/// In Excel an unanchored !A1 in a NAME is an offset from the calling cell.
fn name_missing_anchor(reference: &[u8], index: usize) -> bool {
    let ch = reference[index];
    let prev = index.checked_sub(1).map_or(0, |p| reference[p]);
    prev != b'$' && ((ch.is_ascii_alphabetic() && !prev.is_ascii_alphabetic())
        || (ch.is_ascii_digit() && !prev.is_ascii_digit()))
}

pub(crate) enum NameAnchors<'a> {
    /// Byte positions of generated caller qualifiers and inserted dollar signs.
    Save(&'a mut Vec<usize>),
    /// Positions validated against the exact serialized expression.
    Load(&'a [usize]),
    /// Resolve a complete, fixed pair for consumers which require an address.
    Address,
}

// Excel 16 can resolve a bare !$A$1 in the active sheet or return #REF! until
// a full rebuild. INDIRECT uses the caller, but WPS 12 needs the direct
// reference as a dependency when another sheet is edited. CHOOSE returns the
// first reference without coercing ranges or blank cells into scalar values.
const CALLER_PREFIX: &str = "CHOOSE(1,INDIRECT(\"";
const CALLER_SEPARATOR: &[u8] = b"\"),";

/// Match only an exact reference pair around the argument the scanner located.
/// An external save may have removed our hint. Preserve such a CHOOSE as an
/// ordinary formula and avoid nesting another one on subsequent writes.
fn caller_choice_start(bytes: &[u8], separator_end: usize, address: &[u8], end: usize) -> Option<usize> {
    let start = separator_end.checked_sub(CALLER_PREFIX.len() + address.len() + CALLER_SEPARATOR.len())?;
    let text = &bytes[start..separator_end];
    (bytes.get(end) == Some(&b')')
        && !is_ident_before(bytes, start)
        && text.strip_prefix(CALLER_PREFIX.as_bytes())?.strip_suffix(CALLER_SEPARATOR)? == address)
        .then_some(start)
}

fn write_caller_reference(
    bytes: &[u8], start: usize, end: usize, out: &mut Vec<u8>, added: &mut Vec<usize>,
) {
    let address = &bytes[start..end];
    let existing = caller_choice_start(bytes, start, address, end).is_some()
        && !(0..address.len()).any(|j| name_missing_anchor(address, j));
    if !existing {
        out.extend_from_slice(CALLER_PREFIX.as_bytes());
        for (j, &byte) in address.iter().enumerate() {
            if name_missing_anchor(address, j) {
                out.push(b'$');
            }
            out.push(byte);
        }
        out.extend_from_slice(CALLER_SEPARATOR);
        added.push(out.len());
    }
    out.push(b'!');
    for (j, &byte) in address.iter().enumerate() {
        if name_missing_anchor(address, j) {
            added.push(out.len());
            out.push(b'$');
        }
        out.push(byte);
    }
    if !existing {
        out.push(b')');
    }
}

/// F5 and spill syntax need an address, not the original expression. A host
/// can retain the reference pair but drop the attributes which identify the
/// authored formula. Never apply this projection to the stored definition.
pub fn name_reference_targets(text: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    if text.contains(CALLER_PREFIX)
        && let Some(body) = defined_name_refs(text, NameAnchors::Address)
    {
        return Cow::Owned(body);
    }
    Cow::Borrowed(text)
}

/// OOXML defined names use an empty sheet qualifier for references
/// relative to the calling sheet. Share the structural reference scanner:
/// never edit quoted text, structured selectors or a qualified range's RHS.
pub(crate) fn defined_name_refs(body: &str, anchors: NameAnchors<'_>) -> Option<String> {
    if matches!(anchors, NameAnchors::Load(_)) && !body.contains('!') {
        return None;
    }
    let shift = Shift::default();
    let ms = MappedShift { shift: &shift, insertions: &[] };
    let mut out = Vec::new();
    rewrite_references(body, &AxisMapper::mapped(&ms), &mut out, Some(anchors))
        .then(|| String::from_utf8(out).expect("formula slices preserve UTF-8"))
}

fn rewrite_references(
    formula: &str, sh: &AxisMapper, out: &mut Vec<u8>, mut name_anchors: Option<NameAnchors<'_>>
) -> bool {
    let b = formula.as_bytes();
    if sh.ext_book.is_some() && !b.contains(&b'[') {
        return false;
    }
    let mut i = 0usize;
    let mut qual = QualState::Own;
    let mut changed = false;
    let mut copied_until = 0usize;
    while i < b.len() {
        let c = b[i];
        // 字符串字面量：原样搬，内部的 "" 是转义
        if c == b'"' {
            i += 1;
            while i < b.len() {
                if b[i] == b'"' {
                    if b.get(i + 1) == Some(&b'"') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // 带引号的外部限定符：'[1]Sheet1'! / '[1]First:Third'!
        if sh.ext_book.is_some() {
            if let Some(p) = parse_quoted_ext_qualifier(b, formula, i) {
                qual = match p.sheet_part {
                    ExtSheetPart::Single(s) => QualState::ExternalSheet(p.book_tok, s),
                    ExtSheetPart::WorkbookScoped | ExtSheetPart::ThreeD(_, _) => {
                        QualState::ExternalOr3D
                    }
                };
                i = p.after_bang;
                continue;
            }
        } else if let Some(after_bang) = consume_quoted_ext_qualifier(b, formula, i) {
            qual = QualState::ExternalOr3D;
            i = after_bang;
            continue;
        }
        // 本地三维限定符：`Sheet1:Sheet3!` / `'Sheet 1':'Sheet 3'!` / `Q1:Q4!`
        if matches!(qual, QualState::Own)
            && let Some(after_bang) = consume_3d_qualifier(b, i)
        {
            qual = QualState::ExternalOr3D;
            i = after_bang;
            continue;
        }
        // 带引号的表名：'Sheet 1'! 或整段引号三维区间 'S1:S3'!
        if c == b'\'' {
            i += 1;
            let ns = i;
            while i < b.len() {
                if b[i] == b'\'' {
                    if b.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            let name = &formula[ns..i];
            if i < b.len() {
                i += 1; // 收尾引号
            }
            // 后跟 ! 才算表名限定（顺手把这个 ! 吃掉，否则下面会被当成
            // 新的限定符起点，把刚记下的表名清掉）
            if b.get(i) == Some(&b'!') {
                if name.contains(':') {
                    qual = QualState::ExternalOr3D;
                } else {
                    qual = QualState::LocalSheet(if name.contains("''") {
                        std::borrow::Cow::Owned(name.replace("''", "'"))
                    } else {
                        std::borrow::Cow::Borrowed(name)
                    });
                }
                i += 1;
            }
            continue;
        }
        // 外部限定符 `[1]First:Third!` / `[1]Sheet1!`：复制粘贴平移其后的 A1，结构 edits 仅按 ext_book 匹配改写。
        if sh.ext_book.is_some() {
            if let Some(p) = parse_ext_qualifier(b, formula, i) {
                qual = match p.sheet_part {
                    ExtSheetPart::Single(s) => QualState::ExternalSheet(p.book_tok, s),
                    ExtSheetPart::WorkbookScoped | ExtSheetPart::ThreeD(_, _) => {
                        QualState::ExternalOr3D
                    }
                };
                i = p.after_bang;
                continue;
            }
        } else if let Some(after_bang) = consume_ext_qualifier(b, i) {
            qual = QualState::ExternalOr3D;
            i = after_bang;
            continue;
        }
        // 表格列名和外部工作簿名中的 A1 等字样不是单元格引用。
        if c == b'[' {
            i = skip_bracket_group(b, formula, i);
            continue;
        }
        // 裸表名：Sheet2!A1 / _Data!A1 / 数据!A1（表名可含下划线与中文）
        if is_ident_start_at(b, i) && !is_ident_before(b, i) {
            let start = i;
            let mut j = i;
            while let Some(len) = bare_sheet_char_len_at(b, j) {
                j += len;
            }
            if b.get(j) == Some(&b'!') {
                qual = QualState::LocalSheet(std::borrow::Cow::Borrowed(&formula[start..j]));
                i = j + 1;
                continue;
            }
        }
        // 引用
        if c == b'$' || c.is_ascii_alphabetic() || c.is_ascii_digit() {
            let boundary = !is_ident_before(b, i);
            if boundary {
                if let Some(r) = parse_ref(b, formula, i, sh, qual.as_ref()) {
                    if let Some(anchors) = &mut name_anchors && matches!(qual, QualState::Own) {
                        // A leading '!' is consumed as a standalone separator
                        // above; qualified sheets keep their QualState.
                        let marked = i > 0 && b[i - 1] == b'!';
                        let reference = &b[i..r.end];
                        if let NameAnchors::Save(added) = anchors && !marked {
                            out.extend_from_slice(&b[copied_until..i]);
                            write_caller_reference(b, i, r.end, out, added);
                            copied_until = r.end;
                            changed = true;
                        } else if let NameAnchors::Address = anchors
                            && !(0..reference.len()).any(|j| name_missing_anchor(reference, j))
                            && let Some(start) = caller_choice_start(b, i - usize::from(marked), reference, r.end)
                            && start >= copied_until
                        {
                            out.extend_from_slice(&b[copied_until..start]);
                            out.extend_from_slice(reference);
                            copied_until = r.end + 1;
                            changed = true;
                        } else if let NameAnchors::Load(added) = anchors && marked
                            && !(0..reference.len()).any(|j| name_missing_anchor(reference, j))
                        {
                            // Only remove the empty sheet qualifier for a fixed
                            // address. Preserve imported Excel-relative names.
                            let wrapper = if added.first() == Some(&(i - 1)) {
                                *added = &added[1..];
                                caller_choice_start(b, i - 1, reference, r.end)
                                    .filter(|&start| start >= copied_until)
                            } else {
                                None
                            };
                            out.extend_from_slice(&b[copied_until..wrapper.unwrap_or(i - 1)]);
                            copied_until = i;
                            while let Some((&pos, rest)) = added.split_first()
                                && (i..r.end).contains(&pos) && b[pos] == b'$'
                            {
                                out.extend_from_slice(&b[copied_until..pos]);
                                copied_until = pos + 1;
                                *added = rest;
                            }
                            if wrapper.is_some() {
                                out.extend_from_slice(&b[copied_until..r.end]);
                                copied_until = r.end + 1;
                            }
                            changed = true;
                        }
                        i = r.end;
                        continue;
                    }
                    match r.change {
                        RefChange::Unchanged => {}
                        RefChange::Replaced(rb) => {
                            if !changed {
                                changed = true;
                                out.clear();
                                if out.capacity() < b.len() + 16 {
                                    out.reserve(b.len() + 16);
                                }
                            }
                            out.extend_from_slice(&b[copied_until..i]);
                            out.extend_from_slice(rb.as_bytes());
                            copied_until = r.end;
                        }
                        RefChange::ReplacedRangeWithQual {
                            lhs,
                            repeated_qual: (qs, qe),
                            rhs,
                        } => {
                            if !changed {
                                changed = true;
                                out.clear();
                                if out.capacity() < b.len() + 16 {
                                    out.reserve(b.len() + 16);
                                }
                            }
                            out.extend_from_slice(&b[copied_until..i]);
                            out.extend_from_slice(lhs.as_bytes());
                            out.extend_from_slice(&b[qs..qe]);
                            out.extend_from_slice(rhs.as_bytes());
                            copied_until = r.end;
                        }
                    }
                    i = r.end;
                    qual = QualState::Own;
                    continue;
                }
            }
        }
        if matches!(c, b'!' | b'+' | b'-' | b'*' | b'/' | b'^' | b'&' | b',' | b';' | b'(' | b')' | b'=' | b'<' | b'>') {
            qual = QualState::Own;
        }
        i += 1;
    }
    if !changed {
        return false;
    }
    out.extend_from_slice(&b[copied_until..]);
    true
}

/// 改写公式中指向外部工作簿 `ext` 的工作表名（重命名或删除，支持单表与外部三维区间）。
pub fn rewrite_external_sheet(
    formula: &str,
    old: &str,
    new: Option<&str>,
    three_d_order: Option<&[String]>,
    ext: &ExternalBookMatcher,
) -> String {
    let b = formula.as_bytes();
    if ext.is_empty() || !b.contains(&b'[') || !b.contains(&b'!') {
        return formula.to_owned();
    }
    let identity = Shift::default();
    let mut out = Vec::with_capacity(b.len() + 16);
    let mut i = 0usize;
    while i < b.len() {
        let start = i;
        if b[i] == b'"' {
            i = quoted_end(b, i, b'"');
            out.extend_from_slice(&b[start..i]);
            continue;
        }
        if let Some(p) = parse_quoted_ext_qualifier(b, formula, i)
            .or_else(|| parse_ext_qualifier(b, formula, i))
        {
            if !ext.matches(&p.book_tok) {
                out.extend_from_slice(&b[i..p.after_bang]);
                i = p.after_bang;
                continue;
            }
            match &p.sheet_part {
                ExtSheetPart::WorkbookScoped => {
                    out.extend_from_slice(&b[i..p.after_bang]);
                    i = p.after_bang;
                }
                ExtSheetPart::Single(s) => {
                    if s.eq_ignore_ascii_case(old) {
                        if let Some(new_name) = new {
                            let repl = format_ext_sheet_qualifier(
                                &p.raw_book_prefix,
                                new_name,
                                p.whole_quoted,
                            );
                            out.extend_from_slice(repl.as_bytes());
                            i = p.after_bang;
                        } else {
                            out.extend_from_slice(b"#REF!");
                            i = consume_ref_after(b, formula, p.after_bang, &identity);
                        }
                    } else {
                        out.extend_from_slice(&b[i..p.after_bang]);
                        i = p.after_bang;
                    }
                }
                ExtSheetPart::ThreeD(a, z) => {
                    let hit_a = a.eq_ignore_ascii_case(old);
                    let hit_z = z.eq_ignore_ascii_case(old);
                    if !hit_a && !hit_z {
                        out.extend_from_slice(&b[i..p.after_bang]);
                        i = p.after_bang;
                    } else if let Some(new_name) = new {
                        let sa = if hit_a { new_name } else { a.as_str() };
                        let sz = if hit_z { new_name } else { z.as_str() };
                        let repl = format_ext_3d_qualifier(
                            &p.raw_book_prefix,
                            sa,
                            sz,
                            p.whole_quoted,
                        );
                        out.extend_from_slice(repl.as_bytes());
                        i = p.after_bang;
                    } else if let Some(order) = three_d_order {
                        let sa = if hit_a {
                            neighbor_name(order, old, a, a, z, true)
                        } else {
                            Some(a.clone())
                        };
                        let sz = if hit_z {
                            neighbor_name(order, old, z, a, z, false)
                        } else {
                            Some(z.clone())
                        };
                        match (sa, sz) {
                            (Some(sa), Some(sz)) => {
                                let repl = if sa.eq_ignore_ascii_case(&sz) {
                                    format_ext_sheet_qualifier(
                                        &p.raw_book_prefix,
                                        &sa,
                                        p.whole_quoted,
                                    )
                                } else {
                                    format_ext_3d_qualifier(
                                        &p.raw_book_prefix,
                                        &sa,
                                        &sz,
                                        p.whole_quoted,
                                    )
                                };
                                out.extend_from_slice(repl.as_bytes());
                                i = p.after_bang;
                            }
                            _ => {
                                out.extend_from_slice(b"#REF!");
                                i = consume_ref_after(b, formula, p.after_bang, &identity);
                            }
                        }
                    } else {
                        out.extend_from_slice(b"#REF!");
                        i = consume_ref_after(b, formula, p.after_bang, &identity);
                    }
                }
            }
            continue;
        }
        if b[i] == b'\'' {
            i = quoted_end(b, i, b'\'');
            out.extend_from_slice(&b[start..i]);
            continue;
        }
        if b[i] == b'[' {
            i = skip_bracket_group(b, formula, i);
            out.extend_from_slice(&b[start..i]);
            continue;
        }
        if b[i] >= 0x80 {
            let ch = formula[i..].chars().next().expect("valid UTF-8");
            let n = ch.len_utf8();
            out.extend_from_slice(&b[i..i + n]);
            i += n;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).expect("external sheet rewriting preserves UTF-8")
}

/// Rename a local sheet qualifier, or replace a deleted sheet reference with
/// `#REF!`. Strings, structured column names and external workbook references
/// are copied intact. Coordinates keep their original spelling and `$` flags.
/// 从 `i` 读一个表名（引号表名或裸标识符），返回 (名字, 结尾)。
fn name_at(b: &[u8], formula: &str, i: usize) -> Option<(String, usize)> {
    if b.get(i) == Some(&b'\'') {
        let end = quoted_end(b, i, b'\'');
        if end <= i + 1 || b.get(end - 1) != Some(&b'\'') {
            return None;
        }
        return Some((formula[i + 1..end - 1].replace("''", "'"), end));
    }
    let end = skip_ident_chars(b, i);
    (end > i).then(|| (formula[i..end].to_owned(), end))
}

fn is_valid_unquoted_3d_atom(raw: &str) -> bool {
    !raw.is_empty() && !raw.bytes().all(|c| c.is_ascii_digit())
}

/// 识别 `Sheet1:Sheet3!` 的三维限定符。返回：
/// (bang 之后的位置, 起始表名, 结束表名, 起始名结束, 结束名结束)。
fn scan_3d(b: &[u8], formula: &str, i: usize) -> Option<(usize, String, String, usize, usize)> {
    if i > 0 && (matches!(b[i - 1], b'!' | b':' | b'$' | b'#') || is_ident_before(b, i)) {
        return None;
    }
    let a_quoted = b.get(i) == Some(&b'\'');
    let (a, ea) = name_at(b, formula, i)?;
    if !a_quoted && !is_valid_unquoted_3d_atom(&a) {
        return None;
    }
    if b.get(ea) != Some(&b':') {
        return None;
    }
    let z_quoted = b.get(ea + 1) == Some(&b'\'');
    let (z, ez) = name_at(b, formula, ea + 1)?;
    if (!z_quoted && !is_valid_unquoted_3d_atom(&z))
        || starts_cell_range(&b[i..ea], &b[ea + 1..ez])
    {
        return None;
    }
    (b.get(ez) == Some(&b'!')).then_some((ez + 1, a, z, ea, ez))
}

/// 识别整段引号的三维区间：`'Start 1:End 3'!`。
/// 返回 (bang 后位置, 起始名, 结束名, 结束引号后位置)。
fn scan_quoted_3d(b: &[u8], formula: &str, i: usize) -> Option<(usize, String, String, usize)> {
    if b.get(i) != Some(&b'\'') {
        return None;
    }
    let qe = quoted_end(b, i, b'\'');
    if qe <= i + 2 || b.get(qe) != Some(&b'!') || b.get(qe - 1) != Some(&b'\'') {
        return None;
    }
    let content = &formula[i + 1..qe - 1];
    let (a, z) = content.split_once(':')?;
    if a.is_empty() || z.is_empty() || a.contains('[') || z.contains('[') {
        return None;
    }
    Some((qe + 1, a.replace("''", "'"), z.replace("''", "'"), qe))
}

fn whole_3d_quote(a: &str, z: &str) -> String {
    format!("'{}:{}'!", a.replace('\'', "''"), z.replace('\'', "''"))
}

/// 三维表名在公式里的显示形式；不满足裸表名规则（含空格、引号、纯数字、A1/R1C1、布尔）时加单引号。
fn quote_3d_sheet(s: &str) -> String {
    if is_unquoted_local_sheet(s) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "''"))
    }
}

/// 删除端点时沿用原公式的引号风格，避免合法名被改写成另一种形式；需要引号时自动加引号。
fn render_endpoint(name: &str, was_quoted: bool) -> String {
    if was_quoted {
        format!("'{}'", name.replace('\'', "''"))
    } else {
        quote_3d_sheet(name)
    }
}

/// Turns `Data!B2` and `'Data'!B2` into `B2` for a formula that moves with its sheet `own`.
pub(crate) fn drop_sheet_qualifier(formula: &str, own: &str) -> String {
    if !formula.contains('!') {
        return formula.to_owned();
    }
    rewrite_sheet_parts(formula, own, None, true)
}

pub fn rewrite_sheet(formula: &str, old: &str, new: Option<&str>) -> String {
    rewrite_sheet_parts(formula, old, new, false)
}

fn rewrite_sheet_parts(formula: &str, old: &str, new: Option<&str>, strip_local: bool) -> String {
    let b = formula.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    let identity = Shift {
        axis: Axis::Row, at: 0, n: 0, delete: false,
        target_sheet: String::new(), own_sheet: String::new(), translate: None,
        row_filter: None,
        col_filter: None,
    };
    while i < b.len() {
        let start = i;
        if b[i] == b'"' {
            i = quoted_end(b, i, b'"');
            out.extend_from_slice(&b[start..i]);
            continue;
        }
        if let Some(after_bang) = consume_quoted_ext_qualifier(b, formula, i) {
            out.extend_from_slice(&b[i..after_bang]);
            i = after_bang;
            continue;
        }
        if let Some(after_bang) = consume_ext_qualifier(b, i) {
            out.extend_from_slice(&b[i..after_bang]);
            i = after_bang;
            continue;
        }
        if b[i] == b'[' {
            // A nested table selector, or the workbook part of [Book]Sheet!A1.
            i = skip_bracket_group(b, formula, i);
            // Consume an external sheet qualifier too, so it cannot be renamed
            // merely because it shares the local sheet's name.
            let mut end = i;
            if b.get(end) == Some(&b'\'') {
                end = quoted_end(b, end, b'\'');
            } else {
                end = skip_ident_chars(b, end);
            }
            if b.get(end) == Some(&b'!') { i = end + 1; }
            out.extend_from_slice(&b[start..i]);
            continue;
        }
        if let Some((after_bang, a, z, _qe)) = scan_quoted_3d(b, formula, i) {
            let hit_a = a.eq_ignore_ascii_case(old);
            let hit_z = z.eq_ignore_ascii_case(old);
            if let Some(new) = new {
                let sa = if hit_a { new } else { a.as_str() };
                let sz = if hit_z { new } else { z.as_str() };
                out.extend_from_slice(whole_3d_quote(sa, sz).as_bytes());
                i = after_bang;
            } else if !strip_local && (hit_a || hit_z) {
                out.extend_from_slice(b"#REF!");
                i = consume_ref_after(b, formula, after_bang, &identity);
            } else {
                out.extend_from_slice(&b[i..after_bang]);
                i = after_bang;
            }
            continue;
        }
        if let Some((after_bang, a, z, ea, ez)) = scan_3d(b, formula, i) {
            let hit_a = a.eq_ignore_ascii_case(old);
            let hit_z = z.eq_ignore_ascii_case(old);
            if (hit_a || hit_z) && let Some(new) = new {
                let sa = if hit_a { new } else { a.as_str() };
                let sz = if hit_z { new } else { z.as_str() };
                if (!is_unquoted_local_sheet(sa) && (hit_a || b.get(i) != Some(&b'\'')))
                    || (!is_unquoted_local_sheet(sz) && (hit_z || b.get(ea + 1) != Some(&b'\'')))
                {
                    out.extend_from_slice(whole_3d_quote(sa, sz).as_bytes());
                } else {
                    if hit_a {
                        out.extend_from_slice(quote_3d_sheet(new).as_bytes());
                    } else {
                        out.extend_from_slice(&b[i..ea]);
                    }
                    out.push(b':');
                    if hit_z {
                        out.extend_from_slice(quote_3d_sheet(new).as_bytes());
                    } else {
                        out.extend_from_slice(&b[ea + 1..ez]);
                    }
                    out.push(b'!');
                }
                i = after_bang;
            } else if !strip_local && (hit_a || hit_z) {
                // 删除三维区间端点：整个三维引用失去端点，按 Excel 的
                // 失败方式写成 #REF!，并吞掉后面的单元格/区域。
                out.extend_from_slice(b"#REF!");
                i = consume_ref_after(b, formula, after_bang, &identity);
            } else {
                out.extend_from_slice(&b[i..after_bang]);
                i = after_bang;
            }
            continue;
        }
        let name = if b[i] == b'\'' {
            i = quoted_end(b, i, b'\'');
            if i > start + 1 && b[i - 1] == b'\'' {
                Some(formula[start + 1..i - 1].replace("''", "'"))
            } else { None }
        } else if is_ident_at(b, i) {
            i = skip_ident_chars(b, i);
            Some(formula[start..i].to_owned())
        } else {
            if b[i] >= 0x80 {
                let ch = formula[i..].chars().next().expect("valid UTF-8");
                let n = ch.len_utf8();
                out.extend_from_slice(&b[i..i + n]);
                i += n;
                continue;
            }
            i += 1;
            None
        };
        if b.get(i) == Some(&b'!') && name.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(old))
            && (start == 0 || b[start - 1] != b'#')
        {
            if strip_local {
                // Strip only this token. A literal may contain any candidate placeholder.
                i += 1;
            } else if let Some(new) = new {
                out.extend_from_slice(format!("'{}'!", new.replace('\'', "''")).as_bytes());
                i += 1;
            } else {
                i += 1;
                // Consume a complete A1/range reference (including whole rows,
                // columns, and matching repeated sheet qualifiers), or a sheet-scoped name.
                let id_ms = MappedShift { shift: &identity, insertions: &[] };
                let id_mapper = AxisMapper::mapped(&id_ms);
                if b[i..].starts_with(b"#REF!") {
                    i += 5;
                } else if let Some(reference) = parse_ref(b, formula, i, &id_mapper, QualRef::LocalSheet(old)) {
                    i = reference.end;
                } else {
                    i = skip_ident_or_dollar_chars(b, i);
                }
                if b.get(i) == Some(&b'#') { i += 1; }
                out.extend_from_slice(b"#REF!");
            }
        } else {
            out.extend_from_slice(&b[start..i]);
        }
    }
    String::from_utf8(out).expect("reference rewriting preserves UTF-8")
}

/// 删除表格时，三维区间的端点要收缩到**删前区间内的相邻表**。
/// 不能拿全局 next/prev：`Third:First` 的 end 在低索引侧，
/// `Second:Second` 删掉唯一成员必须整段 `#REF!`，不能写半截。
pub fn retarget_3d_endpoint(formula: &str, old: &str, order: &[String]) -> String {
    let b = formula.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0usize;
    let identity = Shift {
        axis: Axis::Row,
        at: 0,
        n: 0,
        delete: false,
        target_sheet: String::new(),
        own_sheet: String::new(),
        translate: None,
        row_filter: None,
        col_filter: None,
    };
    while i < b.len() {
        let start = i;
        if b[i] == b'"' {
            i = quoted_end(b, i, b'"');
            out.extend_from_slice(&b[start..i]);
            continue;
        }
        if let Some(after_bang) = consume_quoted_ext_qualifier(b, formula, i) {
            out.extend_from_slice(&b[i..after_bang]);
            i = after_bang;
            continue;
        }
        if let Some(after_bang) = consume_ext_qualifier(b, i) {
            out.extend_from_slice(&b[i..after_bang]);
            i = after_bang;
            continue;
        }
        if b[i] == b'[' {
            i = skip_bracket_group(b, formula, i);
            out.extend_from_slice(&b[start..i]);
            continue;
        }
        if let Some((after_bang, a, z, _qe)) = scan_quoted_3d(b, formula, i) {
            let hit_a = a.eq_ignore_ascii_case(old);
            let hit_z = z.eq_ignore_ascii_case(old);
            if hit_a || hit_z {
                let sa = if hit_a {
                    neighbor_name(order, old, &a, &a, &z, true)
                } else {
                    Some(a.clone())
                };
                let sz = if hit_z {
                    neighbor_name(order, old, &z, &a, &z, false)
                } else {
                    Some(z.clone())
                };
                match (sa, sz) {
                    (Some(sa), Some(sz)) => {
                        out.extend_from_slice(whole_3d_quote(&sa, &sz).as_bytes());
                        i = after_bang;
                    }
                    _ => {
                        out.extend_from_slice(b"#REF!");
                        i = consume_ref_after(b, formula, after_bang, &identity);
                    }
                }
            } else {
                out.extend_from_slice(&b[i..after_bang]);
                i = after_bang;
            }
            continue;
        }
        if let Some((after_bang, a, z, ea, ez)) = scan_3d(b, formula, i) {
            let hit_a = a.eq_ignore_ascii_case(old);
            let hit_z = z.eq_ignore_ascii_case(old);
            if hit_a || hit_z {
                let sa = if hit_a {
                    neighbor_name(order, old, &a, &a, &z, true)
                } else {
                    Some(a.clone())
                };
                let sz = if hit_z {
                    neighbor_name(order, old, &z, &a, &z, false)
                } else {
                    Some(z.clone())
                };
                let (Some(sa), Some(sz)) = (sa, sz) else {
                    out.extend_from_slice(b"#REF!");
                    i = consume_ref_after(b, formula, after_bang, &identity);
                    continue;
                };
                if (!is_unquoted_local_sheet(&sa) && (hit_a || b.get(i) != Some(&b'\'')))
                    || (!is_unquoted_local_sheet(&sz) && (hit_z || b.get(ea + 1) != Some(&b'\'')))
                {
                    out.extend_from_slice(whole_3d_quote(&sa, &sz).as_bytes());
                } else {
                    if hit_a {
                        out.extend_from_slice(
                            render_endpoint(&sa, b.get(i) == Some(&b'\'')).as_bytes(),
                        );
                    } else {
                        out.extend_from_slice(&b[i..ea]);
                    }
                    out.push(b':');
                    if hit_z {
                        out.extend_from_slice(
                            render_endpoint(&sz, b.get(ea + 1) == Some(&b'\'')).as_bytes(),
                        );
                    } else {
                        out.extend_from_slice(&b[ea + 1..ez]);
                    }
                    out.push(b'!');
                }
                i = after_bang;
            } else {
                out.extend_from_slice(&b[i..after_bang]);
                i = after_bang;
            }
            continue;
        }
        if b[i] >= 0x80 {
            // UTF-8 字符必须整字前进；否则下一轮会从第二字节调用
            // name_at/scan_3d，formula[i..end] 直接 panic。
            let ch = formula[i..].chars().next().expect("valid UTF-8");
            let n = ch.len_utf8();
            out.extend_from_slice(&b[i..i + n]);
            i += n;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).expect("reference rewriting preserves UTF-8")
}

/// 删除 `endpoint` 时的收缩目标。返回 None 表示区间已无剩余成员，
/// 整个三维引用必须变成 `#REF!`。
fn neighbor_name(
    order: &[String],
    old: &str,
    endpoint: &str,
    a: &str,
    z: &str,
    start: bool,
) -> Option<String> {
    if !endpoint.eq_ignore_ascii_case(old) {
        return Some(endpoint.to_owned());
    }
    let (Some(po), Some(pa), Some(pz)) = (
        order.iter().position(|s| s.eq_ignore_ascii_case(old)),
        order.iter().position(|s| s.eq_ignore_ascii_case(a)),
        order.iter().position(|s| s.eq_ignore_ascii_case(z)),
    ) else {
        // 外部表或缺失端点：没有本地顺序可调整，保持原文更安全。
        return Some(endpoint.to_owned());
    };
    let lo = pa.min(pz);
    let hi = pa.max(pz);
    if po < lo || po > hi {
        return Some(endpoint.to_owned());
    }
    let candidates: Vec<usize> = (lo..=hi).filter(|p| *p != po).collect();
    if candidates.is_empty() {
        return None;
    }
    let pick = if start {
        if pa < pz {
            candidates.iter().copied().filter(|p| *p > po).min()
        } else {
            candidates.iter().copied().filter(|p| *p < po).max()
        }
    } else if pz > pa {
        candidates.iter().copied().filter(|p| *p < pz).max()
    } else {
        candidates.iter().copied().filter(|p| *p > pz).min()
    };
    pick.map(|p| order[p].clone())
}

fn consume_ref_after(b: &[u8], formula: &str, mut j: usize, identity: &Shift) -> usize {
    if b[j..].starts_with(b"#REF!") {
        return j + 5;
    }
    let id_ms = MappedShift { shift: identity, insertions: &[] };
    let id_mapper = AxisMapper::mapped(&id_ms);
    if let Some(reference) = parse_ref(b, formula, j, &id_mapper, QualRef::Own) {
        j = reference.end;
        if b.get(j) == Some(&b':') {
            if let Some(second) = parse_ref(b, formula, j + 1, &id_mapper, QualRef::Own) {
                j = second.end;
            }
        }
    } else {
        j = skip_ident_or_dollar_chars(b, j);
    }
    if b.get(j) == Some(&b'#') {
        j += 1;
    }
    j
}

pub(crate) fn quoted_end(b: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < b.len() {
        if b[i] == quote {
            i += 1;
            if b.get(i) != Some(&quote) { return i; }
        }
        i += 1;
    }
    i
}

/// Target mapping for a workbook/sheet qualifier during cross-workbook formula paste or export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CrossBookQualifierTarget {
    /// Rewrite to an external workbook link index (`'[idx]Sheet'!` or `[idx]!`).
    ExternalIndex(usize),
    /// Rewrite to an external workbook display name (`'[Book.xlsx]Sheet'!` or `'[Book.xlsx]'!`).
    ExternalName(String),
    /// Unqualify back to a local sheet reference in the target workbook.
    LocalSheet,
    /// Leave the original qualifier untouched.
    KeepOriginal,
}

fn format_external_qualifier(book: &str, sheet_part: &str, numeric_book: bool) -> String {
    if sheet_part.is_empty() {
        if numeric_book {
            format!("[{book}]!")
        } else {
            format!("'[{}]'!", book.replace('\'', "''"))
        }
    } else {
        format!(
            "'[{}]{}'!",
            book.replace('\'', "''"),
            sheet_part.replace('\'', "''")
        )
    }
}

fn is_r1c1_like_sheet(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() {
        return false;
    }
    if b[0].eq_ignore_ascii_case(&b'R') {
        let mut i = 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == b.len() {
            true
        } else if b[i].eq_ignore_ascii_case(&b'C') {
            i += 1;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            i == b.len()
        } else {
            false
        }
    } else if b[0].eq_ignore_ascii_case(&b'C') {
        let mut i = 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        i == b.len()
    } else {
        false
    }
}

pub(crate) fn is_unquoted_local_sheet(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let Some(first) = name.chars().next() else {
        return false;
    };
    if !(first.is_alphabetic() || first == '_') {
        return false;
    }
    if !name
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.'))
    {
        return false;
    }
    // Avoid unquoted names that look like A1 cell refs or R1C1 tokens (e.g. `R1C1`, `R`, `C`, `A1`).
    if crate::formula::parse_a1(name).is_some()
        || is_r1c1_like_sheet(name)
        || name.eq_ignore_ascii_case("TRUE")
        || name.eq_ignore_ascii_case("FALSE")
    {
        return false;
    }
    true
}

fn format_local_sheet_qualifier(sheet_part: &str) -> String {
    if sheet_part.is_empty() {
        return String::new();
    }
    if let Some((a, z)) = sheet_part.split_once(':') {
        if is_unquoted_local_sheet(a) && is_unquoted_local_sheet(z) {
            format!("{a}:{z}!")
        } else {
            whole_3d_quote(a, z)
        }
    } else if is_unquoted_local_sheet(sheet_part) {
        format!("{sheet_part}!")
    } else {
        format!("'{}'!", sheet_part.replace('\'', "''"))
    }
}

fn unquote_sheet_endpoint(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        raw[1..raw.len() - 1].replace("''", "'")
    } else {
        raw.to_owned()
    }
}

pub(crate) fn split_unquoted_ext_sheet_part(rest: &str) -> String {
    if rest.is_empty() {
        return String::new();
    }
    let bytes = rest.as_bytes();
    let end_first = if bytes[0] == b'\'' {
        quoted_end(bytes, 0, b'\'')
    } else {
        let mut k = 0;
        while k < bytes.len() && bytes[k] != b':' {
            k += 1;
        }
        k
    };
    let first = unquote_sheet_endpoint(&rest[..end_first]);
    if bytes.get(end_first) == Some(&b':') {
        let second = unquote_sheet_endpoint(&rest[end_first + 1..]);
        format!("{first}:{second}")
    } else {
        first
    }
}

fn emit_cross_book_target(
    out: &mut Vec<u8>,
    original: &[u8],
    sheet_part: &str,
    target: CrossBookQualifierTarget,
) {
    match target {
        CrossBookQualifierTarget::ExternalIndex(idx) => {
            let s = format_external_qualifier(&idx.to_string(), sheet_part, true);
            out.extend_from_slice(s.as_bytes());
        }
        CrossBookQualifierTarget::ExternalName(name) => {
            let s = format_external_qualifier(&name, sheet_part, false);
            out.extend_from_slice(s.as_bytes());
        }
        CrossBookQualifierTarget::LocalSheet => {
            let s = format_local_sheet_qualifier(sheet_part);
            out.extend_from_slice(s.as_bytes());
        }
        CrossBookQualifierTarget::KeepOriginal => {
            out.extend_from_slice(original);
        }
    }
}

/// Rewrite sheet qualifiers and external-workbook qualifiers inside `formula` when copying
/// from a source workbook into a different workbook (or exporting cross-workbook XMLSS).
///
/// - Unqualified local references (`A1`, `$B$2:C10`) stay untouched.
/// - Double-quoted string literals (`"Sheet2!A1"`), structured table selectors (`Table1[Col]`),
///   and error literals (`#REF!`) stay untouched.
/// - Existing external qualifiers (`[1]Sheet!`, `'[1]Sheet 1'!`, `'[Book.xlsx]S1:S3'!`,
///   `'[1]'!Name`, and unbracketed `'Book.xlsx'!Name` recognized by `is_source_external_unbracketed`)
///   call `resolve_book(Some(book_token))`.
/// - Source-workbook sheet qualifiers (`Sheet2!`, `'Sheet 2'!`, `Sheet1:Sheet3!`, `'S 1:S 3'!`)
///   call `resolve_book(None)`.
pub fn rewrite_cross_workbook_qualifiers(
    formula: &str,
    source_sheets: &[String],
    resolve_book: impl FnMut(Option<&str>) -> CrossBookQualifierTarget,
    is_source_external_unbracketed: impl Fn(&str) -> bool,
) -> String {
    rewrite_transfer_tokens(formula, source_sheets, resolve_book, is_source_external_unbracketed, None)
}

pub(crate) fn rewrite_placed_references(
    formula: &str, bindings: &crate::sheet_ops::TransferBindings,
) -> String {
    rewrite_transfer_tokens(formula, &[], |_| CrossBookQualifierTarget::KeepOriginal, |_| false, Some(bindings))
}

#[derive(Default)]
struct TableNameScopes<'a> {
    // (declaration stride, argument index, argument start, local names at entry)
    calls: Vec<(usize, usize, usize, usize)>,
    names: Vec<(usize, usize, &'a str)>,
}

impl<'a> TableNameScopes<'a> {
    fn delimiter(&mut self, text: &str, pos: usize) {
        match text.as_bytes()[pos] {
            b'(' | b'{' => {
                let f = text[..pos].trim_end().rsplit(|c: char| !c.is_ascii_alphabetic())
                    .next().unwrap_or_default();
                let stride = if f.eq_ignore_ascii_case("LET") { 2 }
                    else if f.eq_ignore_ascii_case("LAMBDA") { 1 }
                    else { 0 };
                self.calls.push((stride, 0, pos + 1, self.names.len()));
            }
            b',' | b';' => {
                if let Some((_, idx, begin, _)) = self.calls.last_mut() {
                    *idx += 1;
                    *begin = pos + 1;
                }
            }
            b')' | b'}' => {
                if let Some((_, _, _, count)) = self.calls.pop() {
                    self.names.truncate(count);
                }
            }
            _ => {}
        }
    }

    fn local(&mut self, text: &'a str, start: usize, end: usize) -> bool {
        let name = &text[start..end];
        if let Some(&(stride, idx, begin, _)) = self.calls.last()
            && stride != 0 && idx % stride == 0
            && text[begin..start].trim().is_empty()
            && text[end..].trim_start().starts_with([',', ';'])
        {
            // The value expression of a LET variable still sees the outer binding.
            self.names.push((self.calls.len() - 1, idx + stride, name));
            return true;
        }
        self.names.iter().any(|&(depth, active, local)| {
            self.calls[depth].1 >= active && local.eq_ignore_ascii_case(name)
        })
    }
}

/// Puts `range` where a formula names a whole table, as in `SUM(Table1)`. `names` are the names
/// the table goes by. References with brackets, sheets, functions and names of other workbooks
/// are not touched, neither is a LET or LAMBDA name spelled like the table.
pub(crate) fn replace_plain_table_name(formula: &str, names: &[&str], range: &str) -> Option<String> {
    let b = formula.as_bytes();
    let mut scopes = TableNameScopes::default();
    let mut out = String::new();
    let (mut copied, mut i) = (0usize, 0usize);
    while i < b.len() {
        let start = i;
        if b[i] == b'"' {
            i = quoted_end(b, i, b'"');
            continue;
        }
        if let Some(end) =
            consume_quoted_ext_qualifier(b, formula, i).or_else(|| consume_ext_qualifier(b, i))
        {
            i = end;
            continue;
        }
        if b[i] == b'[' {
            i = skip_bracket_group(b, formula, i);
            continue;
        }
        let after_name = start > 0 && matches!(b[start - 1], b'!' | b':' | b'#');
        let span = scan_quoted_3d(b, formula, i).map(|s| s.0).or_else(|| {
            (!after_name).then(|| scan_3d(b, formula, i)).flatten().map(|s| s.0)
        });
        if let Some(end) = span {
            i = end;
            continue;
        }
        scopes.delimiter(formula, start);
        if b[i] == b'\'' {
            i = quoted_end(b, i, b'\'');
            continue;
        }
        if !is_ident_at(b, i) {
            i += formula[i..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        i = skip_ident_chars(b, i);
        if is_ident_start_at(b, start)
            && (start == 0 || !matches!(b[start - 1], b'!' | b']' | b'#' | b'$'))
            && b.get(i) != Some(&b'[')
            && !formula[i..].trim_start().starts_with(['!', '('])
            && names.iter().any(|n| n.eq_ignore_ascii_case(&formula[start..i]))
            && !scopes.local(formula, start, i)
        {
            out.push_str(&formula[copied..start]);
            out.push_str(range);
            copied = i;
        }
    }
    (copied > 0).then(|| out + &formula[copied..])
}

fn rewrite_transfer_tokens(
    formula: &str,
    source_sheets: &[String],
    mut resolve_book: impl FnMut(Option<&str>) -> CrossBookQualifierTarget,
    is_source_external_unbracketed: impl Fn(&str) -> bool,
    bindings: Option<&crate::sheet_ops::TransferBindings>,
) -> String {
    let tables = bindings.filter(|b| b.changed_tables());
    let emit_local = |out: &mut Vec<u8>, original: &[u8], part: &str, target| {
        let Some(map) = bindings else {
            emit_cross_book_target(out, original, part, target);
            return;
        };
        let (left, right) = part.split_once(':').map_or((part, None), |(a, z)| (a, Some(z)));
        // A placed 3-D span must have both endpoints. Do not retarget external books.
        if let Some(a) = map.sheet(left) {
            match right {
                Some(old) => {
                    if let Some(z) = map.sheet(old)
                        && (!left.eq_ignore_ascii_case(a) || !old.eq_ignore_ascii_case(z))
                    {
                        out.extend_from_slice(format_local_sheet_qualifier(&format!("{a}:{z}")).as_bytes());
                        return;
                    }
                }
                None if !left.eq_ignore_ascii_case(a) => {
                    out.extend_from_slice(format_local_sheet_qualifier(a).as_bytes());
                    return;
                }
                _ => {}
            }
        }
        out.extend_from_slice(original);
    };
    let b = formula.as_bytes();
    if !b.contains(&b'!') && tables.is_none() {
        return formula.to_owned();
    }
    let has_source_sheet = |name: &str| {
        bindings.is_some_and(|map| map.sheet(name).is_some()) || source_sheets
            .iter()
            .any(|s| s.eq_ignore_ascii_case(name))
    };
    let mut scopes = TableNameScopes::default();
    let mut out = Vec::with_capacity(b.len() + 16);
    let mut i = 0usize;
    while i < b.len() {
        let start = i;
        if b[i] == b'"' {
            i = quoted_end(b, i, b'"');
            out.extend_from_slice(&b[start..i]);
            continue;
        }
        if let Some(after_bang) = consume_quoted_ext_qualifier(b, formula, i) {
            let qe = quoted_end(b, i, b'\'');
            let inner = formula[i + 1..qe - 1].replace("''", "'");
            if let Some((open, close)) = find_book_brackets(&inner) {
                let book_tok = if open > 0 {
                    format!("{}{}", &inner[..open], &inner[open + 1..close])
                } else {
                    inner[open + 1..close].to_owned()
                };
                let sheet1 = &inner[close + 1..];
                let sheet_part = if b.get(qe) == Some(&b':') {
                    let second = unquote_sheet_endpoint(&formula[qe + 1..after_bang - 1]);
                    format!("{sheet1}:{second}")
                } else {
                    sheet1.to_owned()
                };
                let target = resolve_book(Some(&book_tok));
                emit_cross_book_target(&mut out, &b[start..after_bang], &sheet_part, target);
            } else {
                out.extend_from_slice(&b[start..after_bang]);
            }
            i = after_bang;
            continue;
        }
        if let Some(after_bang) = consume_ext_qualifier(b, i) {
            // Find matching `]` for `[book]`.
            let mut j = i;
            let mut depth = 0usize;
            while j < after_bang {
                if b[j] == b'[' {
                    depth += 1;
                } else if b[j] == b']' {
                    depth -= 1;
                }
                j += 1;
                if depth == 0 {
                    break;
                }
            }
            if depth == 0 && j > i + 1 {
                let book_tok = &formula[i + 1..j - 1];
                let rest = &formula[j..after_bang - 1];
                let sheet_part = split_unquoted_ext_sheet_part(rest);
                let target = resolve_book(Some(book_tok));
                emit_cross_book_target(&mut out, &b[start..after_bang], &sheet_part, target);
            } else {
                out.extend_from_slice(&b[start..after_bang]);
            }
            i = after_bang;
            continue;
        }
        if b[i] == b'[' {
            // Structured table selector (e.g. `Table1[Amount]`, `Table1[[#This Row],[Price]]`).
            i = skip_bracket_group(b, formula, i);
            out.extend_from_slice(&b[start..i]);
            continue;
        }
        if let Some((after_bang, a, z, _qe)) = scan_quoted_3d(b, formula, i) {
            let sheet_part = format!("{a}:{z}");
            let target = resolve_book(None);
            emit_local(&mut out, &b[start..after_bang], &sheet_part, target);
            i = after_bang;
            continue;
        }
        if (start == 0 || !matches!(b[start - 1], b'!' | b':' | b'#'))
            && let Some((after_bang, a, z, _ea, _ez)) = scan_3d(b, formula, i)
            && (crate::formula::parse_a1(&a).is_none() || has_source_sheet(&a))
        {
            let sheet_part = format!("{a}:{z}");
            let target = resolve_book(None);
            emit_local(&mut out, &b[start..after_bang], &sheet_part, target);
            i = after_bang;
            continue;
        }
        if tables.is_some() { scopes.delimiter(formula, start); }
        let name = if b[i] == b'\'' {
            i = quoted_end(b, i, b'\'');
            if i > start + 1 && b[i - 1] == b'\'' {
                Some((formula[start + 1..i - 1].replace("''", "'"), true))
            } else {
                None
            }
        } else if is_ident_at(b, i) {
            i = skip_ident_chars(b, i);
            let raw = &formula[start..i];
            if !raw.bytes().all(|c| c.is_ascii_digit()) {
                Some((raw.to_owned(), false))
            } else {
                None
            }
        } else {
            if b[i] >= 0x80 {
                let ch = formula[i..].chars().next().expect("valid UTF-8");
                let n = ch.len_utf8();
                out.extend_from_slice(&b[i..i + n]);
                i += n;
                continue;
            }
            i += 1;
            None
        };
        let structured = b.get(i) == Some(&b'[');
        if b.get(i) == Some(&b'!')
            && (start == 0 || b[start - 1] != b'#')
            && let Some((sheet_name, _was_quoted)) = name
        {
            let after_bang = i + 1;
            if !has_source_sheet(&sheet_name) && is_source_external_unbracketed(&sheet_name) {
                let target = resolve_book(Some(&sheet_name));
                emit_cross_book_target(&mut out, &b[start..after_bang], "", target);
            } else {
                let target = resolve_book(None);
                emit_local(&mut out, &b[start..after_bang], &sheet_name, target);
            }
            i = after_bang;
        } else if let Some(map) = tables
            && is_ident_start_at(b, start)
            && (start == 0 || !matches!(b[start - 1], b'!' | b']' | b'#' | b'$'))
            && !formula[i..].trim_start().starts_with(['!', '('])
            && (structured || (b.get(i) != Some(&b':') && (start == 0 || b[start - 1] != b':')))
            && let Some(next) = map.table(&formula[start..i], structured)
            && (structured || !scopes.local(formula, start, i))
        {
            out.extend_from_slice(next.as_bytes());
        } else {
            out.extend_from_slice(&b[start..i]);
        }
    }
    String::from_utf8(out).expect("cross-workbook reference rewriting preserves UTF-8")
}

/// 整行引用 1:3
pub fn rewrite_row_range(text: &str, sh: &Shift) -> String {
    // 只处理形如 "3:7" 的裸行区间（放在 rewrite 之后兜底用）
    let t = text.trim();
    if let Some((a, b)) = t.split_once(':') {
        if let (Ok(x), Ok(y)) = (a.parse::<u32>(), b.parse::<u32>()) {
            if sh.axis == Axis::Row && shift_applies(sh, None) {
                return match (sh.map(x - 1), sh.map(y - 1)) {
                    (Some(p), Some(q)) => format!("{}:{}", p + 1, q + 1),
                    _ => "#REF!".into(),
                };
            }
        }
    }
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert_row(at: u32, n: u32) -> Shift {
        Shift {
            axis: Axis::Row,
            at,
            n,
            delete: false,
            target_sheet: "S".into(),
            own_sheet: "S".into(),
            translate: None,
            row_filter: None,
            col_filter: None,
        }
    }
    fn delete_row(at: u32, n: u32) -> Shift {
        Shift { delete: true, ..insert_row(at, n) }
    }
    fn insert_col(at: u32, n: u32) -> Shift {
        Shift { axis: Axis::Col, ..insert_row(at, n) }
    }
    fn delete_col(at: u32, n: u32) -> Shift {
        Shift { axis: Axis::Col, delete: true, ..insert_row(at, n) }
    }

    #[test]
    fn cut_repeated_sheet_endpoints_are_one_range_and_not_a_3d_span() {
        let formula = "=SUM(Mar!B2:Mar!C3)+SUM(Jan:Mar!B2)";
        assert_eq!(
            relocate_moved_rect(formula, "Summary", "Mar", (1, 1, 2, 2), "Mar", 1, 1),
            "=SUM(Mar!C3:Mar!D4)+SUM(Jan:Mar!B2)"
        );
        assert_eq!(
            relocate_moved_rect(formula, "Summary", "Mar", (1, 1, 1, 1), "New", 1, 1),
            formula
        );
        assert_eq!(
            relocate_moved_rect(
                "=SUM('O''Brien'!$B2:'O''Brien'!C$3)", "Summary", "O'Brien",
                (1, 1, 2, 2), "New Tab", 1, 1,
            ),
            "=SUM('New Tab'!$C3:'New Tab'!D$4)"
        );
    }

    #[test]
    fn cut_whole_axes_follow_only_complete_moves_and_keep_other_qualifiers() {
        let rows = (1, 0, 3, crate::sync::MAX_COLS - 1);
        let cols = (0, 1, crate::sync::MAX_ROWS - 1, 3);
        assert_eq!(
            relocate_moved_rect("=SUM(Ledger!$4:2,Ledger!1:2,Other!3:4,3:3)",
                "Summary", "Ledger", rows, "New Tab", 3, 0),
            "=SUM('New Tab'!$7:5,Ledger!1:2,Other!3:4,3:3)"
        );
        assert_eq!(
            relocate_moved_rect("=SUM(B:$D,A:B,$1:2,[1]Ledger!C:D)",
                "Ledger", "Ledger", cols, "Ledger", 0, 2),
            "=SUM(D:$F,A:B,$1:2,[1]Ledger!C:D)"
        );
        assert_eq!(
            relocate_moved_rows(
                "=SUM(A:$C,$1:4,'Other Tab'!B:C,Dest!1:2)+B2+Z9+LEN(\"A:A\")",
                "O'Brien", "O'Brien", (1, 1, 4, 3), "Dest", 1, 1, None, true,
            ),
            "=SUM('O''Brien'!A:$C,'O''Brien'!$1:4,'Other Tab'!B:C,Dest!1:2)+C3+'O''Brien'!Z9+LEN(\"A:A\")"
        );
        assert_eq!(
            relocate_moved_rect(
                "=SUM(Jan:Mar!B2,'Jan 1':'Mar'!B2,'Jan:Mar'!B2,[1]Jan:Mar!B2)+Mar!B2",
                "Summary", "Mar", (1, 1, 1, 1), "Dest", 1, 1,
            ),
            "=SUM(Jan:Mar!B2,'Jan 1':'Mar'!B2,'Jan:Mar'!B2,[1]Jan:Mar!B2)+Dest!C3"
        );
    }

    #[test]
    fn insert_row_moves_refs() {
        assert_eq!(rewrite("=A1+1", &insert_row(0, 1)), "=A2+1");
        assert_eq!(rewrite("=A5*2", &insert_row(0, 2)), "=A7*2");
        assert_eq!(rewrite("=A1+B9", &insert_row(3, 1)), "=A1+B10");
    }

    #[test]
    fn absolute_refs_move_too() {
        assert_eq!(rewrite("=$A$1+$B2", &insert_row(0, 1)), "=$A$2+$B3");
    }

    #[test]
    fn delete_row_gives_ref_error() {
        assert_eq!(rewrite("=A2+1", &delete_row(1, 1)), "=#REF!+1");
        assert_eq!(rewrite("=A3+1", &delete_row(1, 1)), "=A2+1");
        assert_eq!(rewrite("=A1+1", &delete_row(1, 1)), "=A1+1");
    }

    #[test]
    fn ranges_shift_on_both_ends() {
        assert_eq!(rewrite("=SUM(A1:A5)", &insert_row(0, 1)), "=SUM(A2:A6)");
        assert_eq!(rewrite("=SUM($A$1:$A$5)", &insert_row(2, 1)), "=SUM($A$1:$A$6)");
        // 区间收缩：只删掉一部分时保留活下来的那一格
        assert_eq!(rewrite("=SUM(A1:A5)", &delete_row(1, 4)), "=SUM(A1:A1)");
        // 整段都被删掉才是 #REF!
        assert_eq!(rewrite("=SUM(A2:A5)", &delete_row(1, 4)), "=SUM(#REF!)");
    }

    #[test]
    fn columns_and_whole_columns() {
        assert_eq!(rewrite("=B1*2", &insert_col(1, 1)), "=C1*2");
        assert_eq!(rewrite("=SUM(B:B)", &insert_col(1, 1)), "=SUM(C:C)");
        assert_eq!(rewrite("=SUM(A:C)", &delete_col(0, 1)), "=SUM(A:B)");
        // 行方向的改动不该动列引用
        assert_eq!(rewrite("=B1*2", &insert_row(0, 3)), "=B4*2");
    }

    #[test]
    fn strings_and_functions_untouched() {
        assert_eq!(rewrite("=\"A1 不是引用\"&A1", &insert_row(0, 1)), "=\"A1 不是引用\"&A2");
        assert_eq!(rewrite("=LOG10(A1)", &insert_row(0, 1)), "=LOG10(A2)");
        assert_eq!(rewrite("=LOG10(100)", &insert_row(0, 1)), "=LOG10(100)");
        assert_eq!(rewrite("=IF(A1>0,\"A1\",\"\")", &insert_row(0, 1)), "=IF(A2>0,\"A1\",\"\")");
    }

    #[test]
    fn sheet_qualifiers_respected() {
        let sh = Shift {
            axis: Axis::Row,
            at: 0,
            n: 1,
            delete: false,
            target_sheet: "数据".into(),
            own_sheet: "汇总".into(),
            translate: None,
            row_filter: None,
            col_filter: None,
        };
        // 指着被改的表 → 跟着动
        assert_eq!(rewrite("=数据!A1", &sh), "=数据!A2");
        assert_eq!(rewrite("='数据'!A1", &sh), "='数据'!A2");
        // 指着别的表 → 不动
        assert_eq!(rewrite("=别处!A1", &sh), "=别处!A1");
        // 不带表名 = 本表（汇总），不是被改的表 → 不动
        assert_eq!(rewrite("=A1", &sh), "=A1");
    }

    #[test]
    fn leaves_plain_numbers_alone() {
        assert_eq!(rewrite("=1+2*3", &insert_row(0, 1)), "=1+2*3");
        assert_eq!(rewrite("=SUM(1,2)", &insert_row(0, 1)), "=SUM(1,2)");
    }
}

#[cfg(test)]
mod cell_shift_tests {
    use super::*;

    #[test]
    fn cell_insert_only_moves_refs_in_the_selected_columns() {
        let sh = Shift {
            axis: Axis::Row,
            at: 2,
            n: 1,
            delete: false,
            target_sheet: "Sheet1".into(),
            own_sheet: "Sheet1".into(),
            col_filter: Some((0, 0)),
            ..Default::default()
        };
        assert_eq!(rewrite("A5+A1+B5", &sh), "A6+A1+B5");
        let del = Shift { delete: true, ..sh };
        assert_eq!(rewrite("A1+A3+A9", &del), "A1+#REF!+A8");
    }

    #[test]
    fn cell_insert_horizontal_moves_refs_in_the_selected_rows() {
        let sh = Shift {
            axis: Axis::Col,
            at: 1,
            n: 1,
            delete: false,
            target_sheet: "Sheet1".into(),
            own_sheet: "Sheet1".into(),
            row_filter: Some((0, 0)),
            ..Default::default()
        };
        assert_eq!(rewrite("B1+C1+B2", &sh), "C1+D1+B2");
    }

    #[test]
    fn shared_formula_template_matches_translate_and_normalize() {
        let cases = [
            ("B1+C$1+$D1+$E$1", 5, 2),
            ("SUM(A1:B$5,$C1:$D$5)", 10, 3),
            ("SUM(A:B)+SUM($C:D)+SUM(1:2)+SUM($3:4)", 4, 2),
            ("'财务 2026'!A1+明细!B2+\"A1:B2\"&Table1[A1]", 7, 1),
            ("_xlfn.XLOOKUP(A2,$B$2:$B$100,_xlfn.ANCHORARRAY(C$2))", 15, 0),
            ("A2+B1", -1, 0),  // B1 shifted by dr=-1 -> #REF!
            ("A1+B1", 0, -1),  // A1 shifted by dc=-1 -> #REF!
            ("$A$1+$B$2*10", 50, 10),
        ];
        let mut buf = String::new();
        for (raw, dr, dc) in cases {
            let tpl = SharedFormulaTemplate::compile(raw);
            let got = tpl.render_arc(dr, dc, &mut buf);
            let norm = crate::formula_from_ooxml(&format!("={}", raw.trim_start_matches('=')));
            let expected = translate(&norm, dr, dc, "Sheet1");
            assert_eq!(got.as_ref(), expected, "mismatch for {raw} ({dr},{dc})");
        }
        // Fully-absolute template reuses one static Arc<str> across all children.
        let static_tpl = SharedFormulaTemplate::compile("SUM($A$1:$B$10)+1");
        let a = static_tpl.render_arc(1, 0, &mut buf);
        let b = static_tpl.render_arc(999, 5, &mut buf);
        assert!(std::sync::Arc::ptr_eq(&a, &b));
        assert_eq!(a.as_ref(), "=SUM($A$1:$B$10)+1");

        // 3D sheet ranges (including cell-like names Q1:Q3 and numeric 2024:2025) and
        // apostrophe-escaped brackets in structured references must not corrupt shifts.
        let t_3d = SharedFormulaTemplate::compile("SUM(Q1:Q3!A1)+SUM(2024:2025!B2)+SUM('Start 1':'End 3'!C3)+'Start 1:End 3'!D4");
        assert_eq!(
            t_3d.render_arc(3, 2, &mut buf).as_ref(),
            "=SUM(Q1:Q3!C4)+SUM(2024:2025!D5)+SUM('Start 1':'End 3'!E6)+'Start 1:End 3'!F7"
        );
        let t_struct = SharedFormulaTemplate::compile("Table1[Col '[1]+B1+Table1[A']B]+C2");
        assert_eq!(
            t_struct.render_arc(2, 1, &mut buf).as_ref(),
            "=Table1[Col '[1]+C3+Table1[A']B]+D4"
        );
        let t_cell_sheet = SharedFormulaTemplate::compile("Q1!A1+A1:B2!C3+A:C!D4+一月:三月!E5");
        assert_eq!(
            t_cell_sheet.render_arc(1, 1, &mut buf).as_ref(),
            "=Q1!B2+A1:B2!D4+A:C!E5+一月:三月!F6"
        );
    }

    #[test]
    fn rewrite_with_zero_alloc_noop_and_exact_edge_cases() {
        let ins_row = Shift {
            axis: Axis::Row,
            at: 10,
            n: 5,
            delete: false,
            target_sheet: "Sheet1".into(),
            own_sheet: "Sheet1".into(),
            ..Default::default()
        };
        let del_row = Shift {
            delete: true,
            ..ins_row.clone()
        };
        let ins_col = Shift {
            axis: Axis::Col,
            at: 3,
            n: 2,
            delete: false,
            target_sheet: "Sheet1".into(),
            own_sheet: "Sheet1".into(),
            ..Default::default()
        };
        let del_col = Shift {
            delete: true,
            ..ins_col.clone()
        };

        // 1) Zero-alloc no-op check: `out` stays at capacity 0 whenever nothing changes.
        let noop_cases = [
            ("=SUM(A1:B5)+100", &ins_row),
            ("=IF(A1=\"yes\",B2,\"A20\")", &ins_row),
            ("=Sheet2!A20+'Other Sheet'!$B$50+[1]Sheet1!A30", &ins_row),
            ("=Table1[Amount]+SUM(1:5)", &ins_row),
            ("=SUM(A:C)+A1+B100+C500", &ins_col),
            ("=SUM(Sheet1!A1:C100)+IF(A1=\"ok\",B2,C3)", &del_col),
            ("='O''Brien'!$A$20:$Z$30+SUM(1:5)", &del_row),
        ];
        for (formula, sh) in noop_cases {
            let ms = MappedShift { shift: sh, insertions: &[] };
            let mut out = Vec::new();
            let changed = rewrite_mapped_cell_for_source_into(formula, &ms, false, &mut out);
            assert!(!changed, "expected no-op for {formula}");
            assert_eq!(out.capacity(), 0, "no-op must not allocate for {formula}");
            assert_eq!(rewrite_mapped_cell_for_source_opt(formula, &ms, false), None);
            assert_eq!(rewrite(formula, sh), formula);
        }

        // 2) Exact rewrite parity across `$A$1`, ranges, whole rows/cols, `#REF!`,
        //    bottom-clamp, BIFF8, non-canonical spelling, quotes, and 3D refs.
        assert_eq!(rewrite("=$A$11+$XFD$1048575", &ins_row), "=$A$16+#REF!");
        assert_eq!(rewrite("=SUM(A1:A1048576)", &ins_row), "=SUM(A1:A1048576)");
        assert_eq!(rewrite("=SUM(A10:A1048576)", &ins_row), "=SUM(A10:A1048576)");
        assert_eq!(rewrite("=SUM(A11:A1048576)", &ins_row), "=SUM(A16:A1048576)");
        assert_eq!(rewrite("=SUM(A11:B15)", &del_row), "=SUM(#REF!)");
        assert_eq!(rewrite("=SUM(A8:B15)", &del_row), "=SUM(A8:B10)");
        assert_eq!(rewrite("=SUM($11:$20)+SUM(1:5)", &ins_row), "=SUM($16:$25)+SUM(1:5)");
        assert_eq!(rewrite("=SUM($D:$F)+SUM(A:C)", &ins_col), "=SUM($F:$H)+SUM(A:C)");
        assert_eq!(rewrite("=SUM(D1:E10)", &del_col), "=SUM(#REF!)");
        assert_eq!(rewrite("=SUM(C1:F10)", &del_col), "=SUM(C1:D10)");
        // Non-canonical spelling canonicalization when shift applies
        assert_eq!(rewrite("=sum(a1:b5)", &ins_row), "=sum(A1:B5)");
        assert_eq!(rewrite("=A001+B005", &ins_row), "=A1+B5");
        assert_eq!(rewrite("=SUM(A5:A1)", &ins_row), "=SUM(A1:A5)");
        // Quoted sheet with escaped apostrophe
        let obrien = Shift {
            target_sheet: "O'Brien".into(),
            own_sheet: "Summary".into(),
            ..ins_row.clone()
        };
        assert_eq!(
            rewrite("='O''Brien'!$A$12+'Other'!$A$12", &obrien),
            "='O''Brien'!$A$17+'Other'!$A$12"
        );
        // BIFF8 65536 bottom-pin on row insert
        let ms_ins = MappedShift { shift: &ins_row, insertions: &[] };
        assert_eq!(
            rewrite_mapped_cell_for_source("=SUM(A1:A65536)", &ms_ins, true),
            "=SUM(A1:A65536)"
        );
        assert_eq!(
            rewrite_mapped_cell_for_source("=SUM(A15:A65536)", &ms_ins, true),
            "=SUM(A20:A65536)"
        );
        assert_eq!(
            rewrite_mapped_cell_for_source("=SUM(A15:A65536)", &ms_ins, false),
            "=SUM(A20:A65541)"
        );
        // 3D refs: keep 3D qualifier untouched while rewriting cells if target matches endpoint
        assert_eq!(
            rewrite("=SUM(Sheet1:Sheet3!A12)+A12", &ins_row),
            "=SUM(Sheet1:Sheet3!A12)+A17"
        );
        // Permute scratch helper matches `permute_axis`
        let p_sh = Shift {
            axis: Axis::Row,
            at: 2,
            n: 6,
            delete: false,
            target_sheet: "Sheet1".into(),
            own_sheet: "Sheet1".into(),
            ..Default::default()
        };
        let mut scratch = Vec::new();
        assert!(permute_axis_with_shift_into("=A3+A8+A1", &p_sh, 2, 2, 6, &mut scratch));
        assert_eq!(
            std::str::from_utf8(&scratch).unwrap(),
            permute_axis("=A3+A8+A1", Axis::Row, 2, 2, 6, "Sheet1", "Sheet1")
        );
        let mut scratch_noop = Vec::new();
        assert!(!permute_axis_with_shift_into("=A1+B2", &p_sh, 2, 2, 6, &mut scratch_noop));
        assert_eq!(scratch_noop.capacity(), 0);
    }

    #[test]
    fn unquoted_underscore_sheet_qualifiers_shift_and_permute_accurately() {
        let render_shared = |res: &TemplateRewriteResult,
                             tpl: &std::sync::Arc<SharedFormulaTemplate>,
                             row_offset: u8|
         -> String {
            let mut buf = String::new();
            match res {
                TemplateRewriteResult::Unchanged => {
                    tpl.render_into(i64::from(row_offset), 0, &mut buf);
                    buf
                }
                TemplateRewriteResult::Uniform { template, dr0, dc } => {
                    template.render_into(
                        i64::from(*dr0) + i64::from(row_offset),
                        i64::from(*dc),
                        &mut buf,
                    );
                    buf
                }
                TemplateRewriteResult::Split { runs, overrides } => {
                    if let Some((_, s)) = overrides.iter().find(|(r, _)| *r == row_offset) {
                        return s.to_string();
                    }
                    let bit = 1u64 << (row_offset % 64);
                    let w = (row_offset / 64) as usize;
                    for run in runs {
                        if (run.mask[w] & bit) != 0 {
                            run.template.render_into(
                                i64::from(run.dr0) + i64::from(row_offset),
                                i64::from(run.dc),
                                &mut buf,
                            );
                            return buf;
                        }
                    }
                    panic!("row {row_offset} missing from split rewrite result");
                }
            }
        };

        // 1) SharedFormulaTemplate::compile_normalized must capture full `_`-prefixed qualifiers.
        let formula = "=_Data!B2+_1!B2+_!B2+Data!B2+B2";
        let tpl = std::sync::Arc::new(SharedFormulaTemplate::compile_normalized(formula));
        assert_eq!(tpl.slots.len(), 5);
        assert_eq!(tpl.slots[0].qual, SlotQual::Sheet(std::sync::Arc::from("_Data")));
        assert_eq!(tpl.slots[1].qual, SlotQual::Sheet(std::sync::Arc::from("_1")));
        assert_eq!(tpl.slots[2].qual, SlotQual::Sheet(std::sync::Arc::from("_")));
        assert_eq!(tpl.slots[3].qual, SlotQual::Sheet(std::sync::Arc::from("Data")));
        assert_eq!(tpl.slots[4].qual, SlotQual::Own);

        let mask = [0b11u64, 0, 0, 0]; // rows 0 and 1 (dr=0 -> B2, dr=1 -> B3)
        let targets = ["_Data", "_1", "_", "Data", "Own"];
        let own = "Own";

        // 2) Row/Col insert & delete: both legacy `rewrite` and `rewrite_shared_run_mapped_shift`
        //    must agree across every target sheet (no cross-contamination between `_Data`, `Data`,
        //    `_1`, `_`, and `Own`).
        let shift_cases: &[(Axis, u32, u32, bool)] = &[
            (Axis::Row, 0, 2, false), // insert 2 rows before row 1: B2->B4, B3->B5
            (Axis::Row, 1, 1, true),  // delete row 2: B2->#REF!, B3->B2
            (Axis::Col, 0, 2, false), // insert 2 cols before col A: B2->D2, B3->D3
            (Axis::Col, 1, 1, true),  // delete col B: B2->#REF!, B3->#REF!
        ];
        for &target in &targets {
            for &(axis, at, n, delete) in shift_cases {
                let sh = Shift {
                    axis,
                    at,
                    n,
                    delete,
                    target_sheet: target.into(),
                    own_sheet: own.into(),
                    ..Default::default()
                };
                let ms = MappedShift { shift: &sh, insertions: &[] };
                let mut cache = TemplateRewriteCache::default();
                let shared_res = rewrite_shared_run_mapped_shift(&tpl, 0, 0, mask, &ms, false, &mut cache);

                let expected_cell = |row_off: u8, matches_target: bool| -> &'static str {
                    if !matches_target {
                        return if row_off == 0 { "B2" } else { "B3" };
                    }
                    match (axis, delete, row_off) {
                        (Axis::Row, false, 0) => "B4",
                        (Axis::Row, false, 1) => "B5",
                        (Axis::Row, true, 0) => "#REF!",
                        (Axis::Row, true, 1) => "B2",
                        (Axis::Col, false, 0) => "D2",
                        (Axis::Col, false, 1) => "D3",
                        (Axis::Col, true, _) => "#REF!",
                        _ => unreachable!(),
                    }
                };

                for row_off in 0..=1u8 {
                    let row_formula = if row_off == 0 {
                        "=_Data!B2+_1!B2+_!B2+Data!B2+B2"
                    } else {
                        "=_Data!B3+_1!B3+_!B3+Data!B3+B3"
                    };
                    let want = format!(
                        "=_Data!{}+_1!{}+_!{}+Data!{}+{}",
                        expected_cell(row_off, target == "_Data"),
                        expected_cell(row_off, target == "_1"),
                        expected_cell(row_off, target == "_"),
                        expected_cell(row_off, target == "Data"),
                        expected_cell(row_off, target == "Own"),
                    );
                    assert_eq!(
                        rewrite(row_formula, &sh),
                        want,
                        "rewrite mismatch target={target} axis={axis:?} delete={delete} row_off={row_off}"
                    );
                    assert_eq!(
                        render_shared(&shared_res, &tpl, row_off),
                        want,
                        "shared rewrite mismatch target={target} axis={axis:?} delete={delete} row_off={row_off}"
                    );
                }
            }
        }

        // 3) Row & Col permute across `_Data`, `_1`, `_`, `Data`, and `Own`.
        for &target in &targets {
            for axis in [Axis::Row, Axis::Col] {
                let (from, n, at) = (1u32, 1u32, 3u32); // move row/col 2 (idx 1) to idx 3 (4th)
                let sh = Shift {
                    axis,
                    at: from.min(at),
                    n: (from + n).max(at + n) - from.min(at),
                    delete: false,
                    target_sheet: target.into(),
                    own_sheet: own.into(),
                    ..Default::default()
                };
                let mut cache = TemplateRewriteCache::default();
                let shared_res = rewrite_shared_run_permute(&tpl, 0, 0, [1, 0, 0, 0], &sh, from, n, at, &mut cache);
                let moved = match axis {
                    Axis::Row => "B4",
                    Axis::Col => "D2",
                };
                let pick = |matches_target: bool| if matches_target { moved } else { "B2" };
                let want = format!(
                    "=_Data!{}+_1!{}+_!{}+Data!{}+{}",
                    pick(target == "_Data"),
                    pick(target == "_1"),
                    pick(target == "_"),
                    pick(target == "Data"),
                    pick(target == "Own"),
                );
                assert_eq!(
                    permute_axis(formula, axis, from, n, at, target, own),
                    want,
                    "permute_axis mismatch target={target} axis={axis:?}"
                );
                assert_eq!(
                    render_shared(&shared_res, &tpl, 0),
                    want,
                    "shared permute mismatch target={target} axis={axis:?}"
                );
            }
        }

        // 4) Cut/move relocation (`relocate_moved_rect`) on `_Data`, `_1`, `_`, `Data`, `Own`.
        for &target in &targets {
            let got = relocate_moved_rect(formula, own, target, (1, 1, 1, 1), target, 3, 2);
            let pick = |matches_target: bool| if matches_target { "D5" } else { "B2" };
            let want = format!(
                "=_Data!{}+_1!{}+_!{}+Data!{}+{}",
                pick(target == "_Data"),
                pick(target == "_1"),
                pick(target == "_"),
                pick(target == "Data"),
                pick(target == "Own"),
            );
            assert_eq!(got, want, "relocate_moved_rect mismatch target={target}");
        }
    }

    #[test]
    fn shift_preserves_curly_quote_and_question_mark_identifiers() {
        let f = "=IF(SUMIF(A:A,A2,F:F)=0,\u{201D}\u{201D},A2+foo?A2+bar\\B2)";
        assert_eq!(
            translate(f, 1, 0, "Sheet1"),
            "=IF(SUMIF(A:A,A3,F:F)=0,\u{201D}\u{201D},A3+foo?A2+bar\\B2)"
        );
        let sh = Shift {
            axis: Axis::Row,
            at: 0,
            n: 1,
            delete: false,
            target_sheet: "Sheet1".into(),
            own_sheet: "Sheet1".into(),
            ..Default::default()
        };
        assert_eq!(
            rewrite(f, &sh),
            "=IF(SUMIF(A:A,A3,F:F)=0,\u{201D}\u{201D},A3+foo?A2+bar\\B2)"
        );
    }

    #[test]
    fn cross_workbook_qualifier_rewriting_covers_sheets_3d_external_and_literals() {
        let sheets = vec![
            "明细".to_string(),
            "价格表".to_string(),
            "价格 表".to_string(),
            "Bob's".to_string(),
            "Sheet2".to_string(),
            "Sheet4".to_string(),
        ];
        let rewrite_idx = |f: &str| {
            rewrite_cross_workbook_qualifiers(
                f,
                &sheets,
                |book| match book {
                    None => CrossBookQualifierTarget::ExternalIndex(1),
                    Some("1" | "外部库.xlsx") => CrossBookQualifierTarget::ExternalIndex(2),
                    Some("2" | "目标簿.xlsx") => CrossBookQualifierTarget::LocalSheet,
                    Some(_) => CrossBookQualifierTarget::KeepOriginal,
                },
                |unbracketed| unbracketed.eq_ignore_ascii_case("外部库.xlsx"),
            )
        };

        // Cross-sheet absolute, whole-column, quoted, apostrophe, and explicit self-sheet VLOOKUP
        assert_eq!(
            rewrite_idx("=VLOOKUP(A2,价格表!$A$1:$B$100,2,0)"),
            "=VLOOKUP(A2,'[1]价格表'!$A$1:$B$100,2,0)"
        );
        assert_eq!(
            rewrite_idx("=VLOOKUP(A2,价格表!A:B,2,0)"),
            "=VLOOKUP(A2,'[1]价格表'!A:B,2,0)"
        );
        assert_eq!(
            rewrite_idx("=VLOOKUP(A2,'价格 表'!$A$1:$B$100,2,0)"),
            "=VLOOKUP(A2,'[1]价格 表'!$A$1:$B$100,2,0)"
        );
        assert_eq!(
            rewrite_idx("=VLOOKUP(A2,'Bob''s'!$A$1:$B$100,2,0)"),
            "=VLOOKUP(A2,'[1]Bob''s'!$A$1:$B$100,2,0)"
        );
        assert_eq!(
            rewrite_idx("=VLOOKUP(A2,明细!$E$1:$F$100,2,0)"),
            "=VLOOKUP(A2,'[1]明细'!$E$1:$F$100,2,0)"
        );

        // 3D sheet refs and colon-separated qualified ranges
        assert_eq!(
            rewrite_idx("=SUM(Sheet2:Sheet4!$A$1)"),
            "=SUM('[1]Sheet2:Sheet4'!$A$1)"
        );
        assert_eq!(
            rewrite_idx("=SUM('价格 表:Sheet4'!$A$1)"),
            "=SUM('[1]价格 表:Sheet4'!$A$1)"
        );
        assert_eq!(
            rewrite_idx("=SUM(价格表!A1:价格表!B2)"),
            "=SUM('[1]价格表'!A1:'[1]价格表'!B2)"
        );
        assert_eq!(
            rewrite_idx("=SUM('价格 表'!A1:'价格 表'!B2)"),
            "=SUM('[1]价格 表'!A1:'[1]价格 表'!B2)"
        );

        // Existing external links remap index; link pointing to target workbook unqualifies locally
        assert_eq!(
            rewrite_idx("=VLOOKUP(A2,[1]报价!$A$1:$B$100,2,0)"),
            "=VLOOKUP(A2,'[2]报价'!$A$1:$B$100,2,0)"
        );
        assert_eq!(
            rewrite_idx("=VLOOKUP(A2,'[1]报价 单'!A:B,2,0)"),
            "=VLOOKUP(A2,'[2]报价 单'!A:B,2,0)"
        );
        assert_eq!(
            rewrite_idx("=SUM('[1]一月':'三月'!A1)"),
            "=SUM('[2]一月:三月'!A1)"
        );
        assert_eq!(
            rewrite_idx("=[1]!GlobalRate+'外部库.xlsx'!Tax"),
            "=[2]!GlobalRate+[2]!Tax"
        );
        assert_eq!(
            rewrite_idx("=VLOOKUP(A2,'[2]Sheet2'!$A$1:$B$100,2,0)"),
            "=VLOOKUP(A2,Sheet2!$A$1:$B$100,2,0)"
        );
        assert_eq!(
            rewrite_idx("=VLOOKUP(A2,'[2]价格 表'!$A$1:$B$100,2,0)"),
            "=VLOOKUP(A2,'价格 表'!$A$1:$B$100,2,0)"
        );

        // Untouched: unqualified local refs, strings, structured table refs, and error literals
        assert_eq!(
            rewrite_idx("=VLOOKUP(A2,$E$1:$F$100,2,0)"),
            "=VLOOKUP(A2,$E$1:$F$100,2,0)"
        );
        assert_eq!(
            rewrite_idx("=IFERROR(VLOOKUP(A2,价格表!$A$1:$B$100,2,0)+\"价格表!A1\"+Table1[金额],#REF!)"),
            "=IFERROR(VLOOKUP(A2,'[1]价格表'!$A$1:$B$100,2,0)+\"价格表!A1\"+Table1[金额],#REF!)"
        );
    }

    #[test]
    fn external_ref_structural_insert_delete_permute_and_matcher_isolation() {
        let ext = ExternalBookMatcher {
            indices: vec![1],
            targets: vec!["货柜追踪_20261218_2217.xlsx".into()],
            file_names: vec!["货柜追踪_20261218_2217.xlsx".into()],
            abs_urls: vec![r"D:\logistics\货柜追踪_20261218_2217.xlsx".into()],
        };
        // Exact user repro: insert 1 column at col F (index 5), between C (2) and T (19) -> T:T shifts to U:U while C:C and local C4 stay intact.
        let ins_col = Shift {
            axis: Axis::Col,
            at: 5,
            n: 1,
            delete: false,
            target_sheet: "货柜追踪".into(),
            own_sheet: String::new(),
            ..Default::default()
        };
        assert_eq!(
            rewrite_external(
                "=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)",
                &ins_col,
                &ext,
            ),
            "=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$U:$U)"
        );
        assert_eq!(
            rewrite_external(
                "=XLOOKUP(C4,'[1]货柜追踪'!$C:$C,'[1]货柜追踪'!$T:$T)",
                &ins_col,
                &ext,
            ),
            "=XLOOKUP(C4,'[1]货柜追踪'!$C:$C,'[1]货柜追踪'!$U:$U)"
        );
        assert_eq!(
            rewrite_external(
                "=XLOOKUP(C4,[货柜追踪_20261218_2217.xlsx]货柜追踪!$C:$C,[货柜追踪_20261218_2217.xlsx]货柜追踪!$T:$T)",
                &ins_col,
                &ext,
            ),
            "=XLOOKUP(C4,[货柜追踪_20261218_2217.xlsx]货柜追踪!$C:$C,[货柜追踪_20261218_2217.xlsx]货柜追踪!$U:$U)"
        );
        assert_eq!(
            rewrite_external(
                "=XLOOKUP(C4,'D:\\logistics\\[货柜追踪_20261218_2217.xlsx]货柜追踪'!$C:$C,'D:\\logistics\\[货柜追踪_20261218_2217.xlsx]货柜追踪'!$T:$T)",
                &ins_col,
                &ext,
            ),
            "=XLOOKUP(C4,'D:\\logistics\\[货柜追踪_20261218_2217.xlsx]货柜追踪'!$C:$C,'D:\\logistics\\[货柜追踪_20261218_2217.xlsx]货柜追踪'!$U:$U)"
        );

        // Matcher isolation: different book index `[2]`, different directory with same filename,
        // different sheet, local refs, string literals, and structured table refs MUST NOT move.
        let isolated = concat!(
            "=XLOOKUP(T4,[2]货柜追踪!$T:$T,'C:\\other\\[货柜追踪_20261218_2217.xlsx]货柜追踪'!$T:$T)",
            "+[1]其他表!$T:$T+货柜追踪!$T:$T+\"[1]货柜追踪!$T:$T\"+SUM(Table1[T:T])"
        );
        assert_eq!(rewrite_external(isolated, &ins_col, &ext), isolated);

        // Delete column T (index 19) -> `#REF!`, while shrinking range `$S:$U` -> `$S:$T`.
        let del_t = Shift {
            axis: Axis::Col,
            at: 19,
            n: 1,
            delete: true,
            target_sheet: "货柜追踪".into(),
            own_sheet: String::new(),
            ..Default::default()
        };
        assert_eq!(
            rewrite_external("=SUM([1]货柜追踪!$T:$T,[1]货柜追踪!$S:$U,[1]货柜追踪!$T$5)", &del_t, &ext),
            "=SUM([1]货柜追踪!#REF!,[1]货柜追踪!$S:$T,[1]货柜追踪!#REF!)"
        );

        // Row insert / delete / MultiInsert / partial CellShift (`row_filter`)
        let ins_row = Shift {
            axis: Axis::Row,
            at: 2,
            n: 3,
            delete: false,
            target_sheet: "货柜追踪".into(),
            own_sheet: String::new(),
            ..Default::default()
        };
        assert_eq!(
            rewrite_external("=SUM([1]货柜追踪!$A$1:$T$10,[1]货柜追踪!2:5)", &ins_row, &ext),
            "=SUM([1]货柜追踪!$A$1:$T$13,[1]货柜追踪!2:8)"
        );
        let partial_shift = Shift {
            axis: Axis::Col,
            at: 5,
            n: 1,
            delete: false,
            target_sheet: "货柜追踪".into(),
            own_sheet: String::new(),
            row_filter: Some((0, 4)),
            ..Default::default()
        };
        assert_eq!(
            rewrite_external("=[1]货柜追踪!$T$3+[1]货柜追踪!$T$8+[1]货柜追踪!$T:$T", &partial_shift, &ext),
            "=[1]货柜追踪!$U$3+[1]货柜追踪!$T$8+[1]货柜追踪!$T:$T"
        );
        let multi_sh = Shift {
            axis: Axis::Row,
            at: 1,
            n: 2,
            delete: false,
            target_sheet: "货柜追踪".into(),
            own_sheet: String::new(),
            ..Default::default()
        };
        let ms = MappedShift { shift: &multi_sh, insertions: &[1, 4] };
        assert_eq!(
            rewrite_external_mapped("=[1]货柜追踪!$A$1+[1]货柜追踪!$A$3+[1]货柜追踪!$A$6", &ms, &ext),
            "=[1]货柜追踪!$A$1+[1]货柜追踪!$A$4+[1]货柜追踪!$A$8"
        );

        // AxisPermute: move column T (19) to column F (5)
        assert_eq!(
            rewrite_external_permute(
                "=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)+[1]货柜追踪!$G$2",
                Axis::Col,
                19,
                1,
                5,
                "货柜追踪",
                &ext,
            ),
            "=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$F:$F)+[1]货柜追踪!$H$2"
        );
    }

    #[test]
    fn external_ref_sheet_rename_delete_3d_and_move_range() {
        let ext = ExternalBookMatcher {
            indices: vec![1],
            targets: vec!["货柜追踪.xlsx".into()],
            file_names: vec!["货柜追踪.xlsx".into()],
            abs_urls: Vec::new(),
        };
        // Rename to a name with space -> auto-wraps single quotes; unrelated book `[2]` stays intact.
        assert_eq!(
            rewrite_external_sheet(
                "=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)+[2]货柜追踪!$T:$T",
                "货柜追踪",
                Some("货柜 明细"),
                None,
                &ext,
            ),
            "=XLOOKUP(C4,'[1]货柜 明细'!$C:$C,'[1]货柜 明细'!$T:$T)+[2]货柜追踪!$T:$T"
        );
        // Rename with apostrophe -> escapes `''`
        assert_eq!(
            rewrite_external_sheet("='[1]货柜 明细'!$T:$T", "货柜 明细", Some("Bob's 表"), None, &ext),
            "='[1]Bob''s 表'!$T:$T"
        );
        // Delete single sheet -> `#REF!`, and 3D endpoint shrinks to surviving neighbor.
        let order = vec!["一月".to_string(), "二月".to_string(), "三月".to_string()];
        assert_eq!(
            rewrite_external_sheet(
                "=SUM('[1]一月:三月'!$A$1)+[1]一月!$B$2",
                "一月",
                None,
                Some(&order),
                &ext,
            ),
            "=SUM('[1]二月:三月'!$A$1)+#REF!"
        );
        // Delete last surviving sheet in 2-sheet 3D collapses to single sheet, and deleting single -> `#REF!`.
        let order2 = vec!["二月".to_string(), "三月".to_string()];
        assert_eq!(
            rewrite_external_sheet("=SUM('[1]二月:三月'!$A$1)", "三月", None, Some(&order2), &ext),
            "=SUM('[1]二月'!$A$1)"
        );

        // MoveRange: move whole col T (19) -> col W (22), and cross-sheet move of range B2:C5 -> dst sheet
        assert_eq!(
            relocate_external_moved_range(
                "=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)",
                "货柜追踪",
                (0, 19, crate::sync::MAX_ROWS - 1, 19),
                "货柜追踪",
                0,
                3,
                None,
                None,
                &ext,
            ),
            "=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$W:$W)"
        );
        assert_eq!(
            relocate_external_moved_range(
                "=SUM([1]货柜追踪!$B$2:$C$5,[1]货柜追踪!$B$2,[2]货柜追踪!$B$2)",
                "货柜追踪",
                (1, 1, 4, 2),
                "归档 表",
                10,
                2,
                None,
                None,
                &ext,
            ),
            "=SUM('[1]归档 表'!$D$12:$E$15,'[1]归档 表'!$D$12,[2]货柜追踪!$B$2)"
        );
    }

    #[test]
    fn external_ref_shared_formula_template_matches_per_cell_oracle() {
        let ext = ExternalBookMatcher {
            indices: vec![1],
            targets: vec!["货柜追踪_20261218_2217.xlsx".into()],
            file_names: vec!["货柜追踪_20261218_2217.xlsx".into()],
            abs_urls: Vec::new(),
        };
        let master = "=XLOOKUP(C4,[1]货柜追踪!$C:$C,[1]货柜追踪!$T:$T)+[1]货柜追踪!A2";
        let tpl = std::sync::Arc::new(SharedFormulaTemplate::compile_normalized(master));
        assert!(tpl.has_external_qual());
        assert!(tpl.targets_external_sheet(&ext, "货柜追踪"));
        assert!(!tpl.targets_external_sheet(&ext, "其他表"));

        let mask = [0xFFFFu64, 0, 0, 0]; // 16 dragged rows (dr = 0..16)
        let sh = Shift {
            axis: Axis::Col,
            at: 5,
            n: 1,
            delete: false,
            target_sheet: "货柜追踪".into(),
            own_sheet: String::new(),
            ..Default::default()
        };
        let ms = MappedShift { shift: &sh, insertions: &[] };
        let mut cache = TemplateRewriteCache::default();
        let res = rewrite_shared_run_external_mapped_shift(&tpl, 0, 0, mask, &ms, &ext, &mut cache);
        match res {
            TemplateRewriteResult::Uniform { template, dr0, dc } => {
                for r in 0..16i64 {
                    let got = template.render_cow(i64::from(dr0) + r, i64::from(dc));
                    let orig = tpl.render_cow(r, 0);
                    let want = rewrite_external(&orig, &sh, &ext);
                    assert_eq!(got.as_ref(), want.as_str(), "row offset {r} mismatch");
                }
            }
            other => panic!("expected Uniform external column shift, got {other:?}"),
        }

        // Delete rows 4..=5 in source sheet splits the shared run across relative external ref `[1]货柜追踪!A2`
        let mut cache2 = TemplateRewriteCache::default();
        let intervals = [(4u32, 5u32)];
        let prefix = [0u32, 2u32];
        let del_res = rewrite_shared_run_external_delete_intervals(
            &tpl,
            0,
            0,
            mask,
            "货柜追踪",
            &intervals,
            &prefix,
            None,
            &ext,
            &mut cache2,
        );
        let del_sh = Shift {
            axis: Axis::Row,
            at: 4,
            n: 2,
            delete: true,
            target_sheet: "货柜追踪".into(),
            own_sheet: String::new(),
            ..Default::default()
        };
        let mut rendered = vec![String::new(); 16];
        match del_res {
            TemplateRewriteResult::Uniform { template, dr0, dc } => {
                for r in 0..16 {
                    rendered[r] = template.render_cow(i64::from(dr0) + r as i64, i64::from(dc)).into_owned();
                }
            }
            TemplateRewriteResult::Split { runs, overrides } => {
                for run in runs {
                    for r in 0..16 {
                        if (run.mask[0] & (1u64 << r)) != 0 {
                            rendered[r] = run.template.render_cow(i64::from(run.dr0) + r as i64, i64::from(run.dc)).into_owned();
                        }
                    }
                }
                for (ro, ov) in overrides {
                    rendered[ro as usize] = ov.to_string();
                }
            }
            TemplateRewriteResult::Unchanged => panic!("expected row deletion to rewrite external shared run"),
        }
        for r in 0..16 {
            let orig = tpl.render_cow(r as i64, 0);
            let want = rewrite_external(&orig, &del_sh, &ext);
            assert_eq!(rendered[r], want, "delete row oracle mismatch at offset {r}");
        }

        // Sheet rename on shared template preserves shared run and matches oracle
        let mut cache3 = TemplateRewriteCache::default();
        let renamed_tpl = rewrite_shared_template_external_sheet(
            &tpl,
            "货柜追踪",
            Some("货柜 明细"),
            None,
            &ext,
            &mut cache3,
        )
        .expect("template sheet rename");
        assert_eq!(
            renamed_tpl.render_cow(3, 0).as_ref(),
            "=XLOOKUP(C7,'[1]货柜 明细'!$C:$C,'[1]货柜 明细'!$T:$T)+'[1]货柜 明细'!A5"
        );
    }

    #[test]
    fn fullwidth_space_u3000_boundary_allows_ref_shifting_and_preserves_cjk_idents() {
        let ins_row = Shift {
            axis: Axis::Row,
            at: 0,
            n: 1,
            delete: false,
            target_sheet: "Sheet1".into(),
            own_sheet: "Sheet1".into(),
            ..Default::default()
        };
        // Full-width ideographic space U+3000 before & after refs behaves like ASCII whitespace.
        assert_eq!(rewrite("=SUM(\u{3000}A1:A10)", &ins_row), "=SUM(\u{3000}A2:A11)");
        assert_eq!(rewrite("=A1\u{3000}+\u{3000}B2", &ins_row), "=A2\u{3000}+\u{3000}B3");
        assert_eq!(
            rewrite("=SUM(\u{3000}Sheet1!A1:A10\u{3000})", &ins_row),
            "=SUM(\u{3000}Sheet1!A2:A11\u{3000})"
        );
        // Real CJK identifier characters remain part of identifiers and must NOT falsely match A1.
        assert_eq!(rewrite("=数A1+A1数+数据!A1", &ins_row), "=数A1+A1数+数据!A1");

        // Shared formula template path also respects U+3000 boundary.
        let tpl = std::sync::Arc::new(SharedFormulaTemplate::compile("=SUM(\u{3000}A1:A10\u{3000})"));
        let ms = MappedShift { shift: &ins_row, insertions: &[] };
        let mut cache = TemplateRewriteCache::default();
        match rewrite_shared_run_mapped_shift(&tpl, 0, 0, [1u64, 0, 0, 0], &ms, false, &mut cache) {
            TemplateRewriteResult::Uniform { template, dr0, dc } => {
                assert_eq!(
                    template.render_cow(i64::from(dr0), i64::from(dc)).as_ref(),
                    "=SUM(\u{3000}A2:A11\u{3000})"
                );
            }
            other => panic!("expected Uniform template shift, got {other:?}"),
        }

        // Move-range relocation & sheet rename also respect U+3000 boundaries.
        assert_eq!(
            relocate_moved_rect(
                "=SUM(\u{3000}A1:A5\u{3000})",
                "Sheet1",
                "Sheet1",
                (0, 0, 4, 0),
                "Sheet1",
                2,
                1,
            ),
            "=SUM(\u{3000}B3:B7\u{3000})"
        );
        assert_eq!(
            rewrite_sheet("=SUM(\u{3000}OldSheet!A1)", "OldSheet", Some("NewSheet")),
            "=SUM(\u{3000}'NewSheet'!A1)"
        );
    }

    #[test]
    fn r1c1_like_sheet_names_are_always_quoted_by_cross_book_unqualify() {
        for must_quote in [
            "R", "C", "r", "c", "RC", "rc", "R1C1", "r12c34", "R1C", "RC1", "R1", "C1", "A1",
            "TRUE", "FALSE",
        ] {
            assert!(
                !is_unquoted_local_sheet(must_quote),
                "sheet name `{must_quote}` must require quoting"
            );
            let f = format!("='[1]{must_quote}'!A1");
            let rewritten = rewrite_cross_workbook_qualifiers(
                &f,
                &[],
                |_| CrossBookQualifierTarget::LocalSheet,
                |_| false,
            );
            assert_eq!(
                rewritten,
                format!("='{must_quote}'!A1"),
                "sheet name `{must_quote}` must remain quoted after unqualifying"
            );
        }
        for plain in ["Sheet1", "Data_2026", "R1C1_Data", "Revenue", "报表1"] {
            assert!(
                is_unquoted_local_sheet(plain),
                "normal sheet name `{plain}` should not need quoting"
            );
        }
    }

    fn assert_shared_parity_mapped(formula: &str, ms: &MappedShift<'_>) {
        let tpl = std::sync::Arc::new(SharedFormulaTemplate::compile(formula));
        let mut cache = TemplateRewriteCache::default();
        let mask = [0b111u64, 0, 0, 0];
        let res = rewrite_shared_run_mapped_shift(&tpl, 0, 0, mask, ms, false, &mut cache);
        for dr in 0..3u32 {
            let rendered_before = tpl.render_cow(i64::from(dr), 0).into_owned();
            let expected = rewrite_mapped(&rendered_before, ms);
            let actual = match &res {
                TemplateRewriteResult::Unchanged => rendered_before,
                TemplateRewriteResult::Uniform { template, dr0, dc } => {
                    template.render_cow(i64::from(*dr0) + i64::from(dr), i64::from(*dc)).into_owned()
                }
                TemplateRewriteResult::Split { runs, overrides } => {
                    if let Some((_, f)) = overrides.iter().find(|(ro, _)| *ro == dr as u8) {
                        f.to_string()
                    } else if let Some(run) = runs.iter().find(|r| (r.mask[(dr / 64) as usize] & (1u64 << (dr % 64))) != 0) {
                        run.template
                            .render_cow(i64::from(run.dr0) + i64::from(dr), i64::from(run.dc))
                            .into_owned()
                    } else {
                        rendered_before
                    }
                }
            };
            assert_eq!(
                actual, expected,
                "SharedFormulaTemplate mismatch vs per-cell oracle for `{formula}` at dr={dr}"
            );
        }
    }

    fn assert_shared_parity_permute(
        formula: &str,
        axis: Axis,
        from: u32,
        n: u32,
        at: u32,
        target: &str,
        own: &str,
    ) {
        let tpl = std::sync::Arc::new(SharedFormulaTemplate::compile(formula));
        let mut cache = TemplateRewriteCache::default();
        let mask = [0b111u64, 0, 0, 0];
        let sh = Shift {
            axis,
            target_sheet: target.to_string(),
            own_sheet: own.to_string(),
            ..Default::default()
        };
        let res = rewrite_shared_run_permute(&tpl, 0, 0, mask, &sh, from, n, at, &mut cache);
        for dr in 0..3u32 {
            let rendered_before = tpl.render_cow(i64::from(dr), 0).into_owned();
            let expected = permute_axis(&rendered_before, axis, from, n, at, target, own);
            let actual = match &res {
                TemplateRewriteResult::Unchanged => rendered_before,
                TemplateRewriteResult::Uniform { template, dr0, dc } => {
                    template.render_cow(i64::from(*dr0) + i64::from(dr), i64::from(*dc)).into_owned()
                }
                TemplateRewriteResult::Split { runs, overrides } => {
                    if let Some((_, f)) = overrides.iter().find(|(ro, _)| *ro == dr as u8) {
                        f.to_string()
                    } else if let Some(run) = runs.iter().find(|r| (r.mask[(dr / 64) as usize] & (1u64 << (dr % 64))) != 0) {
                        run.template
                            .render_cow(i64::from(run.dr0) + i64::from(dr), i64::from(run.dc))
                            .into_owned()
                    } else {
                        rendered_before
                    }
                }
            };
            assert_eq!(
                actual, expected,
                "SharedFormulaTemplate permute mismatch for `{formula}` at dr={dr}"
            );
        }
    }

    #[test]
    fn ocr_c5_3d_qualifiers_a1_sheet_names_and_colon_rhs_with_shared_template_parity() {
        let ins_s3 = Shift {
            axis: Axis::Row,
            at: 0,
            n: 1,
            delete: false,
            target_sheet: "Sheet3".into(),
            own_sheet: "Summary".into(),
            ..Default::default()
        };
        let ins_s3_q = Shift {
            target_sheet: "S3".into(),
            ..ins_s3.clone()
        };
        // (a) 3D qualifiers (unquoted and quoted) must NOT shift when an endpoint sheet shifts.
        assert_eq!(rewrite("=SUM(Sheet1:Sheet3!A1)", &ins_s3), "=SUM(Sheet1:Sheet3!A1)");
        assert_eq!(rewrite("=SUM('S1:S3'!A1)", &ins_s3_q), "=SUM('S1:S3'!A1)");
        assert_shared_parity_mapped("=SUM(Sheet1:Sheet3!A1)", &MappedShift { shift: &ins_s3, insertions: &[] });
        assert_shared_parity_mapped("=SUM('S1:S3'!A1)", &MappedShift { shift: &ins_s3_q, insertions: &[] });

        // (b) A1-shaped sheet names (Q1, Q4) must never be parsed as cell refs.
        let ins_own = Shift {
            axis: Axis::Row,
            at: 0,
            n: 1,
            delete: false,
            target_sheet: "Sheet1".into(),
            own_sheet: "Sheet1".into(),
            ..Default::default()
        };
        assert_eq!(rewrite("=SUM(Q1:Q4!A1)", &ins_own), "=SUM(Q1:Q4!A1)");
        assert_eq!(rewrite("=SUM(Q1!A1:Q1!B5)", &ins_own), "=SUM(Q1!A1:Q1!B5)");
        let ins_q1 = Shift {
            target_sheet: "Q1".into(),
            own_sheet: "Sheet1".into(),
            ..ins_own.clone()
        };
        assert_eq!(rewrite("=SUM(Q1!A1:Q1!B5)", &ins_q1), "=SUM(Q1!A2:Q1!B6)");
        assert_shared_parity_mapped("=SUM(Q1:Q4!A1)", &MappedShift { shift: &ins_own, insertions: &[] });
        assert_shared_parity_mapped("=SUM(Q1!A1:Q1!B5)", &MappedShift { shift: &ins_q1, insertions: &[] });

        // (c) Colon with non-cell RHS (INDEX) and repeated sheet qualifier (Sheet2!A1:Sheet2!B5).
        assert_eq!(
            rewrite("=SUM(A1:INDEX(A1:A10,5))", &ins_own),
            "=SUM(A2:INDEX(A2:A11,5))"
        );
        let del_own = Shift { delete: true, ..ins_own.clone() };
        assert_eq!(
            rewrite("=SUM(A1:INDEX(A1:A10,5))", &del_own),
            "=SUM(#REF!:INDEX(A1:A9,5))"
        );
        assert_shared_parity_mapped(
            "=SUM(A1:INDEX(A1:A10,5))",
            &MappedShift { shift: &ins_own, insertions: &[] },
        );
        assert_shared_parity_mapped(
            "=SUM(A1:INDEX(A1:A10,5))",
            &MappedShift { shift: &del_own, insertions: &[] },
        );

        let ins_s2 = Shift { target_sheet: "Sheet2".into(), own_sheet: "Sheet1".into(), ..ins_own.clone() };
        let del_s2_r1 = Shift { delete: true, ..ins_s2.clone() };
        let del_s2_all = Shift { n: 5, ..del_s2_r1.clone() };
        assert_eq!(rewrite("=SUM(Sheet2!A1:Sheet2!B5)", &ins_s2), "=SUM(Sheet2!A2:Sheet2!B6)");
        assert_eq!(
            rewrite("=SUM(Sheet2!A1:Sheet2!B5)", &del_s2_r1),
            "=SUM(Sheet2!A1:Sheet2!B4)",
            "deleting top row of repeated-qualifier range must shrink it as one range"
        );
        assert_eq!(rewrite("=SUM(Sheet2!A1:Sheet2!B5)", &del_s2_all), "=SUM(Sheet2!#REF!)");
        assert_shared_parity_mapped(
            "=SUM(Sheet2!A1:Sheet2!B5)",
            &MappedShift { shift: &ins_s2, insertions: &[] },
        );
        assert_shared_parity_mapped(
            "=SUM(Sheet2!A1:Sheet2!B5)",
            &MappedShift { shift: &del_s2_r1, insertions: &[] },
        );
    }

    #[test]
    fn range_ending_on_a_named_sheet_moves_both_ends() {
        let ins = Shift {
            axis: Axis::Row,
            at: 0,
            n: 1,
            delete: false,
            target_sheet: "Sheet1".into(),
            own_sheet: "Sheet1".into(),
            ..Default::default()
        };
        assert_eq!(rewrite("=SUM(A1:Sheet1!B5)", &ins), "=SUM(A2:Sheet1!B6)");
        assert_eq!(rewrite("=SUM(A1:'Sheet1'!B5)", &ins), "=SUM(A2:'Sheet1'!B6)");
        let foreign = Shift { target_sheet: "Sheet2".into(), ..ins.clone() };
        assert_eq!(rewrite("=SUM(A1:Sheet2!B5)", &foreign), "=SUM(A1:Sheet2!B6)");
        assert_shared_parity_mapped("=SUM(A1:Sheet1!B5)", &MappedShift { shift: &ins, insertions: &[] });
    }

    #[test]
    fn ocr_c6_dynamic_array_spill_hash_dropped_on_ref_error_across_all_paths() {
        let del_r1 = Shift {
            axis: Axis::Row,
            at: 0,
            n: 1,
            delete: true,
            target_sheet: "Sheet1".into(),
            own_sheet: "Sheet1".into(),
            ..Default::default()
        };
        let rw = rewrite("=IFERROR(A1#,0)", &del_r1);
        assert_eq!(rw, "=IFERROR(#REF!,0)");
        assert!(crate::formula::parse(rw.trim_start_matches('=')).is_ok(), "rewritten `{rw}` must parse cleanly");

        // Shift OOB drops trailing `#` too.
        let ins_r1 = Shift { delete: false, ..del_r1.clone() };
        let oob = rewrite("=A1048576#", &ins_r1);
        assert_eq!(oob, "=#REF!");
        assert!(crate::formula::parse(oob.trim_start_matches('=')).is_ok());

        // Cut-move OOB and pivot-report overwrite both drop `#`, while valid move keeps `#`.
        let cut_oob = relocate_moved_rect("=IFERROR(A1#,0)", "Sheet1", "Sheet1", (0, 0, 0, 0), "Sheet1", -1, 0);
        assert_eq!(cut_oob, "=IFERROR(#REF!,0)");
        assert!(crate::formula::parse(cut_oob.trim_start_matches('=')).is_ok());
        let cut_overwrite = relocate_pivot_report("=IFERROR(A1#,0)", "Sheet1", "Sheet1", (5, 0, 5, 0), "Sheet1", -5, 0, false, false);
        assert_eq!(cut_overwrite, "=IFERROR(#REF!,0)");
        assert!(crate::formula::parse(cut_overwrite.trim_start_matches('=')).is_ok());
        let cut_valid = relocate_moved_rect("=IFERROR(A1#,0)", "Sheet1", "Sheet1", (0, 0, 0, 0), "Sheet1", 4, 2);
        assert_eq!(cut_valid, "=IFERROR(C5#,0)");

        // External move OOB drops `#`, while valid move keeps `#`.
        let ext_matcher = ExternalBookMatcher {
            indices: vec![1],
            targets: vec!["other.xlsx".into()],
            file_names: vec!["other.xlsx".into()],
            abs_urls: Vec::new(),
        };
        let ext_oob = relocate_external_moved_range(
            "=IFERROR([1]Sheet1!A1048576#,0)",
            "Sheet1",
            (1_048_575, 0, 1_048_575, 0),
            "Sheet1",
            1,
            0,
            None,
            None,
            &ext_matcher,
        );
        assert_eq!(ext_oob, "=IFERROR([1]Sheet1!#REF!,0)");
        assert!(crate::formula::parse(ext_oob.trim_start_matches('=')).is_ok());
        let ext_ok = relocate_external_moved_range(
            "=IFERROR([1]Sheet1!A1#,0)",
            "Sheet1",
            (0, 0, 0, 0),
            "Sheet1",
            2,
            1,
            None,
            None,
            &ext_matcher,
        );
        assert_eq!(ext_ok, "=IFERROR([1]Sheet1!B3#,0)");

        // SharedFormulaTemplate parity: row 0 becomes #REF! without `#`, rows 1..2 keep `#`.
        assert_shared_parity_mapped("=IFERROR(A1#,0)", &MappedShift { shift: &del_r1, insertions: &[] });
        assert_shared_parity_mapped("=A1#", &MappedShift { shift: &ins_r1, insertions: &[] });
    }

    #[test]
    fn ocr_c7_sheet_rename_delete_colon_repeated_3d_guard_and_quoting() {
        // (a) Qualifier preceded by `:` must be renamed and deleted.
        assert_eq!(
            rewrite_sheet("=INDEX(Sheet2!A:A,1):Sheet2!B5", "Sheet2", Some("Data")),
            "=INDEX('Data'!A:A,1):'Data'!B5"
        );
        assert_eq!(
            rewrite_sheet("=Sheet2!A1:Sheet2!B2", "Sheet2", Some("Data")),
            "='Data'!A1:'Data'!B2"
        );
        assert_eq!(
            rewrite_sheet("=INDEX(Sheet2!A:A,1):Sheet2!B5", "Sheet2", None),
            "=INDEX(#REF!,1):#REF!"
        );
        assert_eq!(
            rewrite_sheet("=Sheet2!A1:Sheet2!B2", "Sheet2", None),
            "=#REF!"
        );

        // (b) `scan_3d` must not swallow `$A$1:Sheet2!` or `A1:Q1!` as 3D spans.
        assert_eq!(
            rewrite_sheet("=Sheet1!$A$1:Sheet2!$B$2", "Sheet2", None),
            "=Sheet1!$A$1:#REF!"
        );
        assert_eq!(
            rewrite_sheet("=Q1!A1:Q1!B2", "Q1", None),
            "=#REF!"
        );
        assert_eq!(
            rewrite_sheet("=Q1!A1+Q1!B2", "Q1", None),
            "=#REF!+#REF!"
        );

        // (c) Numeric / A1 / R1C1 / bool sheet names must be quoted in 3D and cut relocation.
        for special in ["2026", "Q1", "R1C1", "TRUE", "FALSE", "Sheet 1"] {
            assert_eq!(
                rewrite_sheet("=SUM(Sheet1:Sheet3!A1)", "Sheet1", Some(special)),
                format!("=SUM('{special}:Sheet3'!A1)")
            );
            assert_eq!(
                rewrite_sheet("=SUM(Sheet1:Sheet3!A1)", "Sheet3", Some(special)),
                format!("=SUM('Sheet1:{special}'!A1)")
            );
            let order = vec!["Sheet1".to_string(), special.to_string(), "Sheet3".to_string()];
            assert_eq!(
                retarget_3d_endpoint("=SUM(Sheet1:Sheet3!A1)", "Sheet1", &order),
                format!("=SUM('{special}:Sheet3'!A1)")
            );
            assert_eq!(
                relocate_moved_rect("=SUM(Sheet1!A1:A2)", "Other", "Sheet1", (0, 0, 1, 0), special, 0, 0),
                format!("=SUM('{special}'!A1:A2)")
            );
        }
    }

    #[test]
    fn ocr_h8_reversed_ranges_and_permute_preserve_dollar_locks() {
        let ins_r10 = Shift {
            axis: Axis::Row,
            at: 9,
            n: 1,
            delete: false,
            target_sheet: "Sheet1".into(),
            own_sheet: "Sheet1".into(),
            ..Default::default()
        };
        let ins_c10 = Shift { axis: Axis::Col, ..ins_r10.clone() };
        // Unrelated inserts canonicalize reversed ranges while swapping `$` to the matching endpoint.
        assert_eq!(rewrite("=SUM($A$5:A2)", &ins_r10), "=SUM($A2:A$5)");
        assert_eq!(rewrite("=SUM($B1:A2)", &ins_c10), "=SUM(A1:$B2)");
        assert_eq!(rewrite("=SUM($5:2)", &ins_r10), "=SUM(2:$5)");
        assert_eq!(rewrite("=SUM($C:A)", &ins_c10), "=SUM(A:$C)");

        // Related insert row 1 shifts both ends and keeps `$` locked to the original endpoint.
        let ins_r1 = Shift { at: 0, ..ins_r10.clone() };
        assert_eq!(rewrite("=SUM($A$5:A2)", &ins_r1), "=SUM($A3:A$6)");
        // BIFF8 row insert path preserves `$` lock on reversed range too.
        assert_eq!(rewrite_cell_for_source("=SUM($A$5:A2)", &ins_r1, true), "=SUM($A3:A$6)");

        // Permute inverting endpoints (`$A$1:A3` with row 1 moved to row 4 -> rows 0->3, 2->1) swaps row `$`.
        assert_eq!(
            permute_axis("=SUM($A$1:A3)", Axis::Row, 0, 1, 3, "Sheet1", "Sheet1"),
            "=SUM($A2:A$4)"
        );

        // SharedFormulaTemplate parity on reversed ranges & inverting permutation.
        assert_shared_parity_mapped("=SUM($A$5:A2)", &MappedShift { shift: &ins_r1, insertions: &[] });
        assert_shared_parity_mapped("=SUM($5:2)", &MappedShift { shift: &ins_r1, insertions: &[] });
        assert_shared_parity_permute("=SUM($A$1:A3)", Axis::Row, 0, 1, 3, "Sheet1", "Sheet1");
    }

    #[test]
    fn ocr_h9_escaped_apostrophe_brackets_across_all_scanners() {
        let ins_r1 = Shift {
            axis: Axis::Row,
            at: 0,
            n: 1,
            delete: false,
            target_sheet: "Sheet1".into(),
            own_sheet: "Sheet1".into(),
            ..Default::default()
        };
        assert_eq!(rewrite("=Table1[A1']B1]+C1", &ins_r1), "=Table1[A1']B1]+C2");
        assert_eq!(rewrite("=Table1[Qty'[A1]+B5", &ins_r1), "=Table1[Qty'[A1]+B6");
        assert_eq!(rewrite("=Table1[单价']A1]+B5", &ins_r1), "=Table1[单价']A1]+B6");
        assert_shared_parity_mapped("=Table1[A1']B1]+C1", &MappedShift { shift: &ins_r1, insertions: &[] });
        assert_shared_parity_mapped("=Table1[Qty'[A1]+B5", &MappedShift { shift: &ins_r1, insertions: &[] });

        // Cut-move, external move, sheet rename, and 3D retarget all honor escaped quotes in `[...]`.
        assert_eq!(
            relocate_moved_rect("=Table1[Qty'[A1]+B5", "Sheet1", "Sheet1", (4, 1, 4, 1), "Sheet1", 2, 0),
            "=Table1[Qty'[A1]+B7"
        );
        let ext = ExternalBookMatcher {
            indices: vec![1],
            targets: vec!["other.xlsx".into()],
            file_names: vec!["other.xlsx".into()],
            abs_urls: Vec::new(),
        };
        assert_eq!(
            relocate_external_moved_range(
                "=Table1[Qty'[A1]+[1]Sheet1!B5",
                "Sheet1",
                (4, 1, 4, 1),
                "Sheet1",
                2,
                0,
                None,
                None,
                &ext,
            ),
            "=Table1[Qty'[A1]+[1]Sheet1!B7"
        );
        assert_eq!(
            rewrite_sheet("=Table1[Sheet1'!A1]+Sheet1!B5", "Sheet1", Some("Renamed")),
            "=Table1[Sheet1'!A1]+'Renamed'!B5"
        );
        assert_eq!(
            rewrite_external_sheet("=Table1['[1']Sheet1'!A1]+[1]Sheet1!B5", "Sheet1", Some("New Tab"), None, &ext),
            "=Table1['[1']Sheet1'!A1]+'[1]New Tab'!B5"
        );
        let order = vec!["Sheet1".to_string(), "Sheet2".to_string(), "Sheet3".to_string()];
        assert_eq!(
            retarget_3d_endpoint("=Table1[Sheet1:Sheet3'!A1]+SUM(Sheet1:Sheet3!B1)", "Sheet1", &order),
            "=Table1[Sheet1:Sheet3'!A1]+SUM(Sheet2:Sheet3!B1)"
        );
        let q_order = vec!["S1".to_string(), "S2".to_string(), "S3".to_string()];
        assert_eq!(
            retarget_3d_endpoint("=Table1['S1:S3'!A1]+SUM('S1:S3'!B1)", "S1", &q_order),
            "=Table1['S1:S3'!A1]+SUM('S2:S3'!B1)"
        );
        assert!(crate::transform::formula_may_be_affected_from("=TABLE1[QTY'[A1]+B10", Axis::Row, 5));
        assert!(!crate::transform::formula_may_be_affected_from("=TABLE1[A99']B99]+C1", Axis::Row, 5));
    }
}
