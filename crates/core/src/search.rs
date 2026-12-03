//! 稀疏模型上的统一查找匹配器。
//!
//! 只遍历真实存在的格子（稀疏键），不用 16384×1048576 的稠密步进，
//! 因此 A300、XFD1048576 这类远端格子和普通格子一样能被找到。

use crate::model::{Cell, Workbook};
use crate::sort_filter::data_pool;
use crate::store::{ColSlab, PAGE_ROWS, StyleColumn};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchOpts {
    /// 区分大小写
    pub match_case: bool,
    /// 整格匹配（而不是包含）
    pub whole_cell: bool,
    /// 在公式文本里找，而不是在显示值里找
    pub in_formula: bool,
    /// 启用 Excel 通配符（`*` 任意串、`?` 单字符、`~` 转义）
    pub use_wildcards: bool,
    /// 在单元格批注（notes）中查找
    pub in_comments: bool,
    /// 按格式筛选：匹配单元格填充色（`Some(Some(rgb))` = 指定色，`Some(None)` = 无填充，`None` = 不限）
    pub match_fill: Option<Option<[u8; 3]>>,
    /// 按格式筛选：匹配加粗状态（`Some(true/false)` = 必须匹配，`None` = 不限）
    pub match_bold: Option<bool>,
}

/// 搜索推进顺序：行优先（默认）或列优先。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchOrder {
    #[default]
    RowMajor,
    ColumnMajor,
}

fn ordered_key(h: &Hit, order: SearchOrder) -> (usize, u32, u32) {
    match order {
        SearchOrder::RowMajor => (h.sheet, h.row, h.col),
        SearchOrder::ColumnMajor => (h.sheet, h.col, h.row),
    }
}

#[derive(Clone, Copy)]
enum WildTok {
    Star,
    Any,
    Lit(char),
}

#[derive(Clone, Copy)]
enum AsciiWildTok {
    Star,
    Any,
    Lit(u8),
}

struct CompiledWildcard {
    toks: Vec<WildTok>,
    ascii_toks: Option<Vec<AsciiWildTok>>,
    min_chars: usize,
    /// Longest contiguous literal run inside the pattern (pre-lowercased when `!match_case`).
    anchor: String,
    anchor_exact_bytes: bool,
    anchor_ascii_ci: bool,
    match_case: bool,
}

impl CompiledWildcard {
    fn compile(needle: &str, match_case: bool, whole_cell: bool) -> Self {
        let p_owned: String;
        let p_str: &str = if match_case {
            needle
        } else {
            p_owned = needle.to_lowercase();
            &p_owned
        };
        let mut toks: Vec<WildTok> = Vec::with_capacity(p_str.len() + 2);
        if !whole_cell {
            toks.push(WildTok::Star);
        }
        let mut it = p_str.chars();
        while let Some(ch) = it.next() {
            match ch {
                '~' => {
                    if let Some(next) = it.next() {
                        toks.push(WildTok::Lit(next));
                    } else {
                        toks.push(WildTok::Lit('~'));
                    }
                }
                '*' => {
                    if !matches!(toks.last(), Some(WildTok::Star)) {
                        toks.push(WildTok::Star);
                    }
                }
                '?' => toks.push(WildTok::Any),
                other => toks.push(WildTok::Lit(other)),
            }
        }
        if !whole_cell && !matches!(toks.last(), Some(WildTok::Star)) {
            toks.push(WildTok::Star);
        }

        let mut min_chars = 0usize;
        let mut all_ascii = true;
        let mut best_start = 0usize;
        let mut best_len = 0usize;
        let mut cur_start = 0usize;
        let mut cur_len = 0usize;
        for (i, &t) in toks.iter().enumerate() {
            match t {
                WildTok::Star => {
                    cur_len = 0;
                }
                WildTok::Any => {
                    min_chars += 1;
                    cur_len = 0;
                }
                WildTok::Lit(c) => {
                    min_chars += 1;
                    if !c.is_ascii() {
                        all_ascii = false;
                    }
                    if cur_len == 0 {
                        cur_start = i;
                    }
                    cur_len += 1;
                    if cur_len > best_len {
                        best_start = cur_start;
                        best_len = cur_len;
                    }
                }
            }
        }

        let ascii_toks = all_ascii.then(|| {
            toks.iter()
                .map(|&t| match t {
                    WildTok::Star => AsciiWildTok::Star,
                    WildTok::Any => AsciiWildTok::Any,
                    WildTok::Lit(c) => AsciiWildTok::Lit(c as u8),
                })
                .collect()
        });

        let mut anchor = String::new();
        if best_len > 0 {
            for &t in &toks[best_start..best_start + best_len] {
                if let WildTok::Lit(c) = t {
                    anchor.push(c);
                }
            }
        }
        let anchor_exact_bytes = match_case
            || (!anchor.is_empty()
                && anchor.chars().all(|ch| {
                    ('\u{4E00}'..='\u{9FFF}').contains(&ch)
                        || (ch.is_ascii() && !ch.is_ascii_alphabetic())
                }));
        let anchor_ascii_ci = !match_case && !anchor_exact_bytes && anchor.is_ascii();

        Self {
            toks,
            ascii_toks,
            min_chars,
            anchor,
            anchor_exact_bytes,
            anchor_ascii_ci,
            match_case,
        }
    }

    #[inline]
    fn matches(&self, text: &str) -> bool {
        // Every UTF-8 char is at least 1 byte, so `text.len() < min_chars` cannot match.
        if text.len() < self.min_chars {
            return false;
        }
        if !self.anchor.is_empty() {
            if self.anchor_exact_bytes {
                if !text.contains(&self.anchor) {
                    return false;
                }
            } else if self.anchor_ascii_ci && text.is_ascii() {
                if !ascii_contains_ci(text.as_bytes(), self.anchor.as_bytes()) {
                    return false;
                }
            }
        }
        if text.is_ascii()
            && let Some(ref atoks) = self.ascii_toks
        {
            return match_ascii_wildcard(text.as_bytes(), atoks, self.match_case);
        }
        self.matches_unicode(text)
    }

    fn matches_unicode(&self, text: &str) -> bool {
        let mut stack_buf = ['\0'; 64];
        let heap_buf: Vec<char>;
        let t: &[char] = if self.match_case {
            let mut n = 0usize;
            let mut overflow = false;
            for ch in text.chars() {
                if n < 64 {
                    stack_buf[n] = ch;
                    n += 1;
                } else {
                    overflow = true;
                    break;
                }
            }
            if !overflow {
                &stack_buf[..n]
            } else {
                heap_buf = text.chars().collect();
                &heap_buf
            }
        } else if !text.contains('Σ') {
            let mut n = 0usize;
            let mut overflow = false;
            'fill: for ch in text.chars() {
                for lc in ch.to_lowercase() {
                    if n < 64 {
                        stack_buf[n] = lc;
                        n += 1;
                    } else {
                        overflow = true;
                        break 'fill;
                    }
                }
            }
            if !overflow {
                &stack_buf[..n]
            } else {
                heap_buf = text.to_lowercase().chars().collect();
                &heap_buf
            }
        } else {
            heap_buf = text.to_lowercase().chars().collect();
            &heap_buf
        };
        match_char_wildcard(t, &self.toks)
    }
}

#[inline]
fn match_ascii_wildcard(hay: &[u8], toks: &[AsciiWildTok], match_case: bool) -> bool {
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    let hlen = hay.len();
    let plen = toks.len();
    while ti < hlen {
        if pi < plen {
            match toks[pi] {
                AsciiWildTok::Star => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                AsciiWildTok::Any => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                AsciiWildTok::Lit(c) => {
                    let b = if match_case {
                        hay[ti]
                    } else {
                        hay[ti].to_ascii_lowercase()
                    };
                    if b == c {
                        ti += 1;
                        pi += 1;
                        continue;
                    }
                }
            }
        }
        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < plen && matches!(toks[pi], AsciiWildTok::Star) {
        pi += 1;
    }
    pi == plen
}

#[inline]
fn match_char_wildcard(t: &[char], toks: &[WildTok]) -> bool {
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < toks.len() {
            match toks[pi] {
                WildTok::Star => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                WildTok::Any => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                WildTok::Lit(c) if c == t[ti] => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < toks.len() && matches!(toks[pi], WildTok::Star) {
        pi += 1;
    }
    pi == toks.len()
}

#[inline]
fn is_pure_ascii_numeric_char(ch: char) -> bool {
    ch.is_ascii()
        && matches!(
            ch as u8,
            b'0'..=b'9'
                | b'.'
                | b','
                | b'-'
                | b'+'
                | b'%'
                | b'/'
                | b':'
                | b'('
                | b')'
                | b' '
                | b'E'
                | b'e'
                | b'#'
                | b'N'
                | b'n'
                | b'U'
                | b'u'
                | b'M'
                | b'm'
                | b'!'
        )
}

struct PreparedSearch<'a> {
    needle: &'a str,
    needle_lower: String,
    opts: &'a SearchOpts,
    ascii_ci: bool,
    uncased_utf8_needle: bool,
    wildcard: Option<CompiledWildcard>,
    /// False when `needle` contains a character that can NEVER be emitted by General
    /// or pure numeric/date formats, allowing O(1) skipping of `ColSlab::Numbers`.
    can_match_pure_ascii_numeric: bool,
}

#[inline]
fn style_text_is_verbatim(fmt: &str) -> bool {
    if is_general_format(fmt) {
        return true;
    }
    // Text values render verbatim unless the format has a 4th section (`a;b;c;text`)
    // or a `@` placeholder in the first section.
    !fmt.contains('@') && fmt.bytes().filter(|&b| b == b';').count() < 3
}

/// True if formatting a `Value::Number` under `fmt` can ONLY emit characters in
/// `is_pure_ascii_numeric_char` (no month/weekday words, no currency symbols, no literals).
fn style_is_pure_ascii_numeric_fmt(fmt: &str) -> bool {
    if is_general_format(fmt) {
        return true;
    }
    let bytes = fmt.as_bytes();
    let mut m_run = 0usize;
    let mut d_run = 0usize;
    for &b in bytes {
        match b {
            b'0'..=b'9'
            | b'#'
            | b'?'
            | b'.'
            | b','
            | b'-'
            | b'+'
            | b'%'
            | b'/'
            | b':'
            | b'('
            | b')'
            | b' '
            | b';'
            | b'E'
            | b'e'
            | b'y'
            | b'Y'
            | b'h'
            | b'H'
            | b's'
            | b'S' => {
                m_run = 0;
                d_run = 0;
            }
            b'm' | b'M' => {
                m_run += 1;
                d_run = 0;
                if m_run >= 3 {
                    // `mmm` / `mmmm` emits alphabetic month names
                    return false;
                }
            }
            b'd' | b'D' => {
                d_run += 1;
                m_run = 0;
                if d_run >= 3 {
                    // `ddd` / `dddd` emits alphabetic weekday names
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

struct StyleSearchCache {
    text_verbatim: Vec<bool>,
    all_text_verbatim: bool,
    is_general: Vec<bool>,
    pure_ascii_numeric_fmt: Vec<bool>,
    matches_format: Vec<bool>,
    any_matches_format: bool,
}

impl StyleSearchCache {
    fn build(styles: &crate::style::StyleTable, opts: &SearchOpts) -> Self {
        let len = styles.len().max(1);
        let has_fmt = opts.match_fill.is_some() || opts.match_bold.is_some();
        let mut text_verbatim = Vec::with_capacity(len);
        let mut is_general = Vec::with_capacity(len);
        let mut pure_ascii_numeric_fmt = Vec::with_capacity(len);
        let mut matches_format = if has_fmt { Vec::with_capacity(len) } else { Vec::new() };
        let mut all_text_verbatim = true;
        let mut any_matches_format = !has_fmt;
        for id in 0..len {
            let st = styles.get(id as u16);
            let tv = style_text_is_verbatim(&st.format);
            all_text_verbatim &= tv;
            text_verbatim.push(tv);
            let is_gen = is_general_format(&st.format);
            is_general.push(is_gen);
            pure_ascii_numeric_fmt.push(is_gen || style_is_pure_ascii_numeric_fmt(&st.format));
            if has_fmt {
                let ok = opts.match_fill.is_none_or(|f| st.fill == f)
                    && opts.match_bold.is_none_or(|b| st.bold == b);
                any_matches_format |= ok;
                matches_format.push(ok);
            }
        }
        Self {
            text_verbatim,
            all_text_verbatim,
            is_general,
            pure_ascii_numeric_fmt,
            matches_format,
            any_matches_format,
        }
    }

    #[inline]
    fn is_text_verbatim(&self, id: u16) -> bool {
        self.text_verbatim
            .get(usize::from(id))
            .copied()
            .unwrap_or(true)
    }

    #[inline]
    fn is_general(&self, id: u16) -> bool {
        self.is_general
            .get(usize::from(id))
            .copied()
            .unwrap_or(true)
    }

    #[inline]
    fn is_pure_ascii_numeric_fmt(&self, id: u16) -> bool {
        self.pure_ascii_numeric_fmt
            .get(usize::from(id))
            .copied()
            .unwrap_or(true)
    }

    #[inline]
    fn matches_format(&self, id: u16) -> bool {
        if self.matches_format.is_empty() {
            return true;
        }
        self.matches_format
            .get(usize::from(id))
            .copied()
            .unwrap_or(false)
    }
}

#[inline]
fn ascii_contains_ci(hay: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if hay.len() < needle_lower.len() {
        return false;
    }
    let b0 = needle_lower[0];
    let end = hay.len() - needle_lower.len();
    for i in 0..=end {
        if hay[i].to_ascii_lowercase() == b0
            && hay[i..i + needle_lower.len()].eq_ignore_ascii_case(needle_lower)
        {
            return true;
        }
    }
    false
}

#[inline]
fn is_general_format(fmt: &str) -> bool {
    fmt.is_empty() || fmt.eq_ignore_ascii_case("General")
}

impl<'a> PreparedSearch<'a> {
    fn new(needle: &'a str, opts: &'a SearchOpts) -> Self {
        let use_wild = opts.use_wildcards
            && !needle.is_empty()
            && (needle.contains('*') || needle.contains('?') || needle.contains('~'));
        let wildcard = use_wild.then(|| {
            CompiledWildcard::compile(needle, opts.match_case, opts.whole_cell)
        });
        let ascii_ci = !opts.match_case && needle.is_ascii();
        // Pure CJK ideographs + ASCII digits/symbols cannot be matched via case-folding of any other codepoint.
        let uncased_utf8_needle = !opts.match_case
            && !ascii_ci
            && needle.chars().all(|ch| {
                ('\u{4E00}'..='\u{9FFF}').contains(&ch)
                    || (ch.is_ascii() && !ch.is_ascii_alphabetic())
            });
        let needle_lower = if use_wild || opts.match_case || uncased_utf8_needle {
            String::new()
        } else if ascii_ci {
            needle.to_ascii_lowercase()
        } else {
            needle.to_lowercase()
        };
        let can_match_pure_ascii_numeric = if needle.is_empty() {
            true
        } else if let Some(ref w) = wildcard {
            w.anchor.is_empty() || w.anchor.chars().all(is_pure_ascii_numeric_char)
        } else {
            needle.chars().all(is_pure_ascii_numeric_char)
        };
        Self {
            needle,
            needle_lower,
            opts,
            ascii_ci,
            uncased_utf8_needle,
            wildcard,
            can_match_pure_ascii_numeric,
        }
    }

    #[inline]
    fn has_format_filter(&self) -> bool {
        self.opts.match_fill.is_some() || self.opts.match_bold.is_some()
    }

    #[inline]
    fn matches_format(&self, wb: &Workbook, sh: &crate::model::Sheet, row: u32, col: u32) -> bool {
        if !self.has_format_filter() {
            return true;
        }
        let st = wb.styles.get(sh.style_of(row, col));
        if let Some(want_fill) = self.opts.match_fill
            && st.fill != want_fill
        {
            return false;
        }
        if let Some(want_bold) = self.opts.match_bold
            && st.bold != want_bold
        {
            return false;
        }
        true
    }

    #[inline]
    fn matches_str(&self, text: &str) -> bool {
        if self.needle.is_empty() {
            return self.has_format_filter();
        }
        if let Some(ref w) = self.wildcard {
            return w.matches(text);
        }
        if self.opts.match_case || self.uncased_utf8_needle {
            return if self.opts.whole_cell {
                text == self.needle
            } else {
                text.contains(self.needle)
            };
        }
        if self.ascii_ci && text.is_ascii() {
            return if self.opts.whole_cell {
                text.eq_ignore_ascii_case(self.needle)
            } else {
                ascii_contains_ci(text.as_bytes(), self.needle_lower.as_bytes())
            };
        }
        let hay = text.to_lowercase();
        if self.opts.whole_cell {
            hay == self.needle_lower
        } else {
            hay.contains(&self.needle_lower)
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn matches_cell_with_sid(
        &self,
        wb: &Workbook,
        style_cache: &StyleSearchCache,
        sid: u16,
        cell: crate::store::CellView<'_>,
    ) -> bool {
        if !style_cache.matches_format(sid) {
            return false;
        }
        if self.opts.in_formula {
            let Some(f) = cell.formula() else {
                return false;
            };
            return self.matches_str(f);
        }
        let val_cow = cell.value();
        match val_cow.as_ref() {
            crate::model::Value::Empty => false,
            crate::model::Value::Text(s) => {
                if style_cache.all_text_verbatim || style_cache.is_text_verbatim(sid) {
                    return self.matches_str(s);
                }
                let fmt = &wb.styles.get(sid).format;
                let formatted = crate::style::format_value(val_cow.as_ref(), fmt);
                self.matches_str(&formatted)
            }
            v => {
                if style_cache.is_general(sid) {
                    match v {
                        crate::model::Value::Text(s) => return self.matches_str(s),
                        crate::model::Value::Bool(b) => {
                            return self.matches_str(if *b { "TRUE" } else { "FALSE" });
                        }
                        crate::model::Value::Error(e) => return self.matches_str(e.text()),
                        crate::model::Value::Number(n) => {
                            if !self.can_match_pure_ascii_numeric {
                                return false;
                            }
                            return crate::model::with_formatted_number(*n, |s| {
                                self.matches_str(s)
                            });
                        }
                        crate::model::Value::Empty => return false,
                    }
                }
                if matches!(v, crate::model::Value::Number(_))
                    && !self.can_match_pure_ascii_numeric
                    && style_cache.is_pure_ascii_numeric_fmt(sid)
                {
                    return false;
                }
                let fmt = &wb.styles.get(sid).format;
                let formatted = crate::style::format_value(v, fmt);
                self.matches_str(&formatted)
            }
        }
    }

    #[inline]
    fn matches_comment_at(
        &self,
        wb: &Workbook,
        sh: &crate::model::Sheet,
        row: u32,
        col: u32,
    ) -> bool {
        if !self.matches_format(wb, sh, row, col) {
            return false;
        }
        let key = crate::model::CellRef::new(row, col);
        if let Some(note) = sh.notes.get(&key) {
            if self.matches_str(&note.text)
                || (!note.author.is_empty() && self.matches_str(&note.author))
            {
                return true;
            }
        }
        if let Some(tc) = sh.threads.get(&key) {
            if tc.entries.iter().any(|e| {
                self.matches_str(&e.text)
                    || (!e.author.is_empty() && self.matches_str(&e.author))
            }) {
                return true;
            }
        }
        false
    }
}

fn search_comments_on_sheet(
    wb: &Workbook,
    si: usize,
    sh: &crate::model::Sheet,
    rects: &[(u32, u32, u32, u32)],
    prep: &PreparedSearch<'_>,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> Option<Vec<Hit>> {
    if sh.notes.is_empty() && sh.threads.is_empty() {
        return Some(Vec::new());
    }
    let mut keys: Vec<crate::model::CellRef> =
        Vec::with_capacity(sh.notes.len() + sh.threads.len());
    keys.extend(sh.notes.keys().copied());
    keys.extend(sh.threads.keys().copied());
    keys.sort_unstable();
    keys.dedup();
    let mut out = Vec::new();
    for (idx, k) in keys.into_iter().enumerate() {
        if (idx & 255) == 0
            && cancelled.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
        {
            return None;
        }
        if !rects.is_empty()
            && !rects.iter().any(|&(r1, c1, r2, c2)| {
                let (a, b, c, d) = (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2));
                k.row >= a && k.row <= c && k.col >= b && k.col <= d
            })
        {
            continue;
        }
        if prep.matches_comment_at(wb, sh, k.row, k.col) {
            out.push(Hit {
                sheet: si,
                row: k.row,
                col: k.col,
            });
        }
    }
    Some(out)
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn scan_slab_in_range(
    wb: &Workbook,
    si: usize,
    sh: &crate::model::Sheet,
    prep: &PreparedSearch<'_>,
    style_cache: &StyleSearchCache,
    has_any_styles: bool,
    has_row_styles: bool,
    pi: u32,
    base: u32,
    col: u32,
    slab: &ColSlab,
    r_lo: u32,
    r_hi: u32,
    prior_rects: &[(u32, u32, u32, u32)],
    visited: &mut usize,
    cancelled: Option<&AtomicBool>,
    out: &mut Vec<Hit>,
) -> bool {
    if prep.opts.in_formula {
        match slab {
            ColSlab::Mixed(cs) if cs.has_formulas() => {}
            _ => return true,
        }
    }
    let start = r_lo as usize;
    let end = (r_hi as usize + 1).min(slab.len());
    if start >= end {
        return true;
    }

    // Resolve style once per (page, col) slab instead of per cell.
    let col_fb = if has_any_styles {
        sh.col_styles.get(&col).copied().unwrap_or(0)
    } else {
        0
    };
    let page_sc = if has_any_styles {
        sh.styles.page_col(pi, col)
    } else {
        None
    };
    let uniform_sid: Option<u16> = if !has_any_styles {
        Some(0)
    } else {
        match page_sc.map(Arc::as_ref) {
            Some(StyleColumn::Uniform(sid)) => Some(*sid),
            None if !has_row_styles => Some(col_fb),
            _ => None,
        }
    };

    if let Some(sid) = uniform_sid
        && prep.has_format_filter()
        && !style_cache.matches_format(sid)
    {
        return true;
    }

    // Fast path 1: pure `ColSlab::Numbers` (covers >50% of cells in large financial sheets).
    if !prep.opts.in_formula
        && let ColSlab::Numbers(ns) = slab
        && let Some(sid) = uniform_sid
    {
        if !prep.can_match_pure_ascii_numeric && style_cache.is_pure_ascii_numeric_fmt(sid) {
            *visited += end - start;
            if *visited >= 512 {
                *visited &= 511;
                if cancelled.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return false;
                }
            }
            return true;
        }
        let hi = end - 1;
        let start_w = start / 64;
        let end_w = hi / 64;
        let is_gen = style_cache.is_general(sid);
        let fmt = if is_gen { "" } else { wb.styles.get(sid).format.as_str() };
        for w in start_w..=end_w {
            let mut bits = ns.present[w];
            if w == start_w {
                bits &= !0u64 << (start % 64);
            }
            if w == end_w && (hi % 64) < 63 {
                bits &= (1u64 << ((hi % 64) + 1)) - 1;
            }
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let r_off = w * 64 + tz;
                let row = base + r_off as u32;
                if !prior_rects
                    .iter()
                    .any(|&(pr1, pc1, pr2, pc2)| pr1 <= row && row <= pr2 && pc1 <= col && col <= pc2)
                {
                    *visited += 1;
                    if (*visited & 511) == 0
                        && cancelled.is_some_and(|c| c.load(Ordering::Relaxed))
                    {
                        return false;
                    }
                    let n = ns.values[r_off];
                    let matched = if is_gen {
                        crate::model::with_formatted_number(n, |s| prep.matches_str(s))
                    } else {
                        let formatted =
                            crate::style::format_value(&crate::model::Value::Number(n), fmt);
                        prep.matches_str(&formatted)
                    };
                    if matched {
                        out.push(Hit { sheet: si, row, col });
                    }
                }
            }
        }
        return true;
    }

    // Fast path 2: DictText columns (whenever style renders text verbatim and format matches):
    // evaluate `matches_str` at most once per unique dictionary entry (<= 128) instead of 256 rows!
    if !prep.opts.in_formula
        && (style_cache.all_text_verbatim
            || uniform_sid.is_some_and(|sid| style_cache.is_text_verbatim(sid)))
        && (!prep.has_format_filter() || uniform_sid.is_some())
        && let ColSlab::Values(vs) = slab
        && let Some((codes, dict)) = vs.dict_text()
    {
        let mut dict_hit = [false; 129];
        let mut any_hit = false;
        for (idx, item) in dict.iter().enumerate().skip(1) {
            if let crate::model::Value::Text(s) = item
                && prep.matches_str(s)
            {
                dict_hit[idx] = true;
                any_hit = true;
            }
        }
        *visited += end - start;
        if *visited >= 512 {
            *visited &= 511;
            if cancelled.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return false;
            }
        }
        if !any_hit {
            return true;
        }
        for (off, &code) in codes[start..end].iter().enumerate() {
            if dict_hit[code as usize] {
                let row = base + (start + off) as u32;
                if !prior_rects
                    .iter()
                    .any(|&(pr1, pc1, pr2, pc2)| pr1 <= row && row <= pr2 && pc1 <= col && col <= pc2)
                {
                    out.push(Hit { sheet: si, row, col });
                }
            }
        }
        return true;
    }

    let hi = end - 1;
    let start_w = start / 64;
    let end_w = hi / 64;
    let mask = slab.row_mask();
    let sparse_sc = page_sc.map(Arc::as_ref);
    for w in start_w..=end_w {
        let mut bits = mask[w];
        if w == start_w {
            bits &= !0u64 << (start % 64);
        }
        if w == end_w && (hi % 64) < 63 {
            bits &= (1u64 << ((hi % 64) + 1)) - 1;
        }
        while bits != 0 {
            let tz = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let r_off = (w * 64 + tz) as u32;
            let row = base + r_off;
            if !prior_rects
                .iter()
                .any(|&(pr1, pc1, pr2, pc2)| pr1 <= row && row <= pr2 && pc1 <= col && col <= pc2)
                && let Some(cell) = slab.get_view(r_off)
            {
                *visited += 1;
                if (*visited & 511) == 0
                    && cancelled.is_some_and(|c| c.load(Ordering::Relaxed))
                {
                    return false;
                }
                let sid = if let Some(u) = uniform_sid {
                    u
                } else {
                    sparse_sc
                        .and_then(|sc| sc.get(r_off).copied())
                        .or_else(|| has_row_styles.then(|| sh.row_styles.get(&row).copied()).flatten())
                        .unwrap_or(col_fb)
                };
                if prep.matches_cell_with_sid(wb, style_cache, sid, cell) {
                    out.push(Hit { sheet: si, row, col });
                }
            }
        }
    }
    true
}

struct SheetStyleFlags {
    has_any_styles: bool,
    has_row_styles: bool,
}

fn search_workbook_pages(
    wb: &Workbook,
    sheet: Option<usize>,
    rects: &[(u32, u32, u32, u32)],
    prep: &PreparedSearch<'_>,
    style_cache: &StyleSearchCache,
    order: SearchOrder,
    cancelled: Option<&AtomicBool>,
) -> Option<Vec<Hit>> {
    if prep.has_format_filter() && !style_cache.any_matches_format {
        return Some(Vec::new());
    }
    let norm_rects: Vec<(u32, u32, u32, u32)> = rects
        .iter()
        .map(|&(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
        .collect();
    let min_p = norm_rects.iter().map(|r| r.0 / PAGE_ROWS).min().unwrap_or(0);
    let max_p = norm_rects.iter().map(|r| r.2 / PAGE_ROWS).max().unwrap_or(0);

    let sheet_flags: Vec<SheetStyleFlags> = wb
        .sheets
        .iter()
        .map(|sh| SheetStyleFlags {
            has_any_styles: !sh.styles.is_empty()
                || !sh.row_styles.is_empty()
                || !sh.col_styles.is_empty(),
            has_row_styles: !sh.row_styles.is_empty(),
        })
        .collect();

    // Collect all `(sheet_idx, page_idx, &Page)` work items in strictly ascending `(si, pi)` order.
    let mut work: Vec<(usize, u32, &Arc<crate::store::Page>)> = Vec::new();
    let mut total_cells = 0usize;
    for (si, sh) in wb.sheets.iter().enumerate() {
        if sheet.is_some_and(|only| only != si) {
            continue;
        }
        if sh.is_empty() {
            continue;
        }
        total_cells += sh.len();
        if norm_rects.is_empty() {
            for (pi, page) in sh.cells().iter_pages() {
                if prep.opts.in_formula && !page.may_have_formula {
                    continue;
                }
                work.push((si, pi, page));
            }
        } else {
            for (pi, page) in sh.cells().iter_pages_in(min_p, max_p) {
                if prep.opts.in_formula && !page.may_have_formula {
                    continue;
                }
                work.push((si, pi, page));
            }
        }
    }
    if work.is_empty() {
        return Some(Vec::new());
    }

    let sort_page_row_major = order == SearchOrder::RowMajor;
    let scan_one_page = |si: usize,
                         pi: u32,
                         page: &crate::store::Page,
                         visited: &mut usize,
                         out: &mut Vec<Hit>|
     -> bool {
        let sh = &wb.sheets[si];
        let fl = &sheet_flags[si];
        let base = pi * PAGE_ROWS;
        let page_start = out.len();
        if norm_rects.is_empty() {
            for (col, slab) in page.cols.iter_entries() {
                if !scan_slab_in_range(
                    wb,
                    si,
                    sh,
                    prep,
                    style_cache,
                    fl.has_any_styles,
                    fl.has_row_styles,
                    pi,
                    base,
                    col,
                    slab,
                    0,
                    PAGE_ROWS - 1,
                    &[],
                    visited,
                    cancelled,
                    out,
                ) {
                    return false;
                }
            }
        } else {
            let page_hi = base + PAGE_ROWS - 1;
            for (i, &(r1, c1, r2, c2)) in norm_rects.iter().enumerate() {
                if r2 < base || r1 > page_hi {
                    continue;
                }
                let r_lo = r1.saturating_sub(base);
                let r_hi = (r2 - base).min(PAGE_ROWS - 1);
                let prior = &norm_rects[..i];
                for (col, slab) in page.cols.iter_entries_in(c1, c2) {
                    if !scan_slab_in_range(
                        wb,
                        si,
                        sh,
                        prep,
                        style_cache,
                        fl.has_any_styles,
                        fl.has_row_styles,
                        pi,
                        base,
                        col,
                        slab,
                        r_lo,
                        r_hi,
                        prior,
                        visited,
                        cancelled,
                        out,
                    ) {
                        return false;
                    }
                }
            }
        }
        // Within a single 256-row page, sorting hits into row-major order fits in L1 cache
        // and guarantees globally sorted `(sheet, row, col)` output without any global sort!
        if sort_page_row_major && out.len() - page_start > 1 {
            out[page_start..].sort_unstable_by_key(|h| (h.row, h.col));
        }
        true
    };

    let workers = data_pool::max_workers().min(work.len());
    let use_parallel = workers >= 2 && work.len() >= 4 && total_cells >= 8_192;

    let mut merged = if !use_parallel {
        let mut out = Vec::new();
        let mut visited = 0usize;
        let ok = crate::formula::with_date_system(wb.date_system, || {
            for &(si, pi, page) in &work {
                if cancelled.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return false;
                }
                if !scan_one_page(si, pi, page, &mut visited, &mut out) {
                    return false;
                }
            }
            true
        });
        if !ok {
            return None;
        }
        out
    } else {
        let n_chunks = (workers * 4).min(work.len());
        let chunk_len = work.len().div_ceil(n_chunks);
        let mut partial: Vec<Vec<Hit>> = vec![Vec::new(); n_chunks];
        let partial_ptr = partial.as_mut_ptr() as usize;
        let next_ci = AtomicUsize::new(0);
        let aborted = AtomicBool::new(false);
        data_pool::run_parallel(workers, |_| {
            crate::formula::with_date_system(wb.date_system, || {
                let mut visited = 0usize;
                loop {
                    if aborted.load(Ordering::Relaxed)
                        || cancelled.is_some_and(|c| c.load(Ordering::Relaxed))
                    {
                        aborted.store(true, Ordering::Relaxed);
                        break;
                    }
                    let ci = next_ci.fetch_add(1, Ordering::Relaxed);
                    if ci >= n_chunks {
                        break;
                    }
                    let start = ci * chunk_len;
                    if start >= work.len() {
                        continue;
                    }
                    let end = (start + chunk_len).min(work.len());
                    let mut local = Vec::new();
                    for &(si, pi, page) in &work[start..end] {
                        if aborted.load(Ordering::Relaxed)
                            || cancelled.is_some_and(|c| c.load(Ordering::Relaxed))
                        {
                            aborted.store(true, Ordering::Relaxed);
                            return;
                        }
                        if !scan_one_page(si, pi, page, &mut visited, &mut local) {
                            aborted.store(true, Ordering::Relaxed);
                            return;
                        }
                    }
                    // Safety: each chunk index `ci` is claimed by at most one worker.
                    unsafe {
                        *(partial_ptr as *mut Vec<Hit>).add(ci) = local;
                    }
                }
            });
        });
        if aborted.load(Ordering::Relaxed) {
            return None;
        }
        let total: usize = partial.iter().map(Vec::len).sum();
        let mut out = Vec::with_capacity(total);
        for v in partial {
            out.extend(v);
        }
        out
    };

    if order == SearchOrder::ColumnMajor {
        merged.sort_unstable_by_key(|h| (h.sheet, h.col, h.row));
    }
    Some(merged)
}

/// A snapshot search can stop when its query or document has been superseded.
/// Overlapping selection rectangles are tested in one pass, so a cell is counted once.
pub fn scoped_hits(
    wb: &Workbook, sheet: Option<usize>, rects: &[(u32, u32, u32, u32)],
    needle: &str, opts: &SearchOpts, order: SearchOrder,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Vec<Hit> {
    let has_fmt = opts.match_fill.is_some() || opts.match_bold.is_some();
    if needle.is_empty() && !has_fmt {
        return Vec::new();
    }
    let prep = PreparedSearch::new(needle, opts);
    if opts.in_comments {
        let mut hits = Vec::new();
        for (si, sh) in wb.sheets.iter().enumerate() {
            if sheet.is_some_and(|only| only != si) {
                continue;
            }
            let Some(comment_hits) =
                search_comments_on_sheet(wb, si, sh, rects, &prep, Some(cancelled))
            else {
                return Vec::new();
            };
            hits.extend(comment_hits);
        }
        hits.sort_unstable_by_key(|h| ordered_key(h, order));
        return hits;
    }
    let style_cache = StyleSearchCache::build(&wb.styles, opts);
    search_workbook_pages(wb, sheet, rects, &prep, &style_cache, order, Some(cancelled))
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Hit {
    pub sheet: usize,
    pub row: u32,
    pub col: u32,
}

/// 参与匹配的文本；空值/没有公式的格子不参与。
/// 值模式必须按网格显示格式取文本：日期、百分比、千分位屏幕上是啥就查啥。
pub fn cell_text_at(
    wb: &Workbook,
    sheet: usize,
    row: u32,
    col: u32,
    cell: &Cell,
    in_formula: bool,
) -> Option<String> {
    if in_formula {
        return cell.formula.as_deref().map(|f| f.to_string());
    }
    match &cell.value {
        crate::model::Value::Empty => None,
        v => {
            let Some(sh) = wb.sheets.get(sheet) else {
                return Some(v.display());
            };
            let id = sh.style_of(row, col);
            let st = wb.styles.get(id);
            Some(crate::style::format_value_in(wb.date_system, v, &st.format))
        }
    }
}

/// 把 needle 按选项归一（大小写）。
pub fn normalize_needle(needle: &str, opts: &SearchOpts) -> String {
    if opts.match_case {
        needle.to_string()
    } else {
        needle.to_lowercase()
    }
}

/// 单格是否命中；needle 必须已经 normalize。
pub fn cell_matches(
    wb: &Workbook,
    sheet: usize,
    row: u32,
    col: u32,
    needle: &str,
    opts: &SearchOpts,
) -> bool {
    let has_fmt = opts.match_fill.is_some() || opts.match_bold.is_some();
    if needle.is_empty() && !has_fmt {
        return false;
    }
    let Some(sh) = wb.sheets.get(sheet) else {
        return false;
    };
    if opts.in_comments {
        let prep = PreparedSearch::new(needle, opts);
        return prep.matches_comment_at(wb, sh, row, col);
    }
    let Some(cell) = sh.get(row, col) else {
        return false;
    };
    matches_at(wb, sheet, row, col, cell.as_ref(), needle, opts)
}

fn matches_at(wb: &Workbook, sheet: usize, row: u32, col: u32, cell: &Cell,
              needle: &str, opts: &SearchOpts) -> bool {
    let prep = PreparedSearch::new(needle, opts);
    if let Some(sh) = wb.sheets.get(sheet) {
        let style_cache = StyleSearchCache::build(&wb.styles, opts);
        let sid = sh.style_of(row, col);
        return crate::formula::with_date_system(wb.date_system, || {
            prep.matches_cell_with_sid(wb, &style_cache, sid, crate::store::CellView::Cell(cell))
        });
    }
    let Some(text) = cell_text_at(wb, sheet, row, col, cell, opts.in_formula) else {
        return false;
    };
    prep.matches_str(&text)
}

/// 一张表内全部命中，按指定顺序排序。
pub fn hits_in_sheet(
    wb: &Workbook,
    sheet: usize,
    needle: &str,
    opts: &SearchOpts,
    order: SearchOrder,
) -> Vec<Hit> {
    if sheet >= wb.sheets.len() {
        return Vec::new();
    }
    let never = AtomicBool::new(false);
    scoped_hits(wb, Some(sheet), &[], needle, opts, order, &never)
}

/// 一张表某个矩形内的命中（稀疏页块过滤），按指定顺序排序。
pub fn hits_in_rect(
    wb: &Workbook,
    sheet: usize,
    rect: (u32, u32, u32, u32),
    needle: &str,
    opts: &SearchOpts,
    order: SearchOrder,
) -> Vec<Hit> {
    if sheet >= wb.sheets.len() {
        return Vec::new();
    }
    let never = AtomicBool::new(false);
    scoped_hits(wb, Some(sheet), &[rect], needle, opts, order, &never)
}

/// 工作表（Some）或整个工作簿（None）的命中，按 (表, 行, 列) 升序。
pub fn hits(
    wb: &Workbook,
    sheet: Option<usize>,
    needle: &str,
    opts: &SearchOpts,
    order: SearchOrder,
) -> Vec<Hit> {
    let never = AtomicBool::new(false);
    scoped_hits(wb, sheet, &[], needle, opts, order, &never)
}

/// 循环取下一处；`cur` 为当前活动格。forward=false 时反向。
pub fn next_hit(
    hits: &[Hit],
    cur: Hit,
    forward: bool,
    order: SearchOrder,
) -> Option<(Hit, bool)> {
    next_index(hits, cur, forward, order).map(|(i, wrapped)| (hits[i], wrapped))
}

pub fn next_index(hits: &[Hit], cur: Hit, forward: bool, order: SearchOrder) -> Option<(usize, bool)> {
    if hits.is_empty() {
        return None;
    }
    let cur_key = ordered_key(&cur, order);
    if forward {
        let i = hits.partition_point(|h| ordered_key(h, order) <= cur_key);
        Some(if i == hits.len() { (0, true) } else { (i, false) })
    } else {
        let i = hits.partition_point(|h| ordered_key(h, order) < cur_key);
        Some(if i == 0 { (hits.len() - 1, true) } else { (i - 1, false) })
    }
}

pub fn position(hits: &[Hit], hit: Hit, order: SearchOrder) -> Option<usize> {
    hits.binary_search_by_key(&ordered_key(&hit, order), |h| ordered_key(h, order)).ok()
}

/// 小写文本 + 每个小写字节位置对应的原串字节位置。
/// Unicode 小写化会改变字节长度（`İ` → `i` + 组合点），直接拿小写索引切原串会 panic。
fn lower_with_map(s: &str) -> (String, Vec<usize>) {
    let mut lower = String::with_capacity(s.len());
    let mut map: Vec<usize> = Vec::with_capacity(s.len() + 1);
    for (idx, ch) in s.char_indices() {
        map.resize(lower.len(), idx);
        let prev_len = lower.len();
        for lc in ch.to_lowercase() {
            lower.push(lc);
        }
        let added = lower.len() - prev_len;
        map.resize(map.len() + added, idx);
    }
    map.resize(lower.len() + 1, s.len());
    (lower, map)
}

#[inline]
fn replace_ascii_ci(text: &str, needle: &str, with: &str) -> String {
    let tb = text.as_bytes();
    let nb = needle.as_bytes();
    if tb.len() < nb.len() {
        return text.to_string();
    }
    let b0 = nb[0].to_ascii_lowercase();
    let limit = tb.len() - nb.len();
    let mut out = String::new();
    let mut copied = 0usize;
    let mut i = 0usize;
    while i <= limit {
        if tb[i].to_ascii_lowercase() == b0 && tb[i..i + nb.len()].eq_ignore_ascii_case(nb) {
            if out.is_empty() {
                out.reserve(text.len() + with.len());
            }
            out.push_str(&text[copied..i]);
            out.push_str(with);
            i += nb.len();
            copied = i;
        } else {
            i += 1;
        }
    }
    if copied == 0 {
        return text.to_string();
    }
    out.push_str(&text[copied..]);
    out
}

/// 大小写不敏感替换：按原串边界切，不按小写串索引切。
pub fn replace_in_text(text: &str, needle: &str, with: &str, match_case: bool) -> String {
    if needle.is_empty() {
        return text.to_string();
    }
    if match_case {
        return text.replace(needle, with);
    }
    if text.is_ascii() && needle.is_ascii() {
        return replace_ascii_ci(text, needle, with);
    }
    if needle.chars().all(|ch| {
        ('\u{4E00}'..='\u{9FFF}').contains(&ch) || (ch.is_ascii() && !ch.is_ascii_alphabetic())
    }) {
        return text.replace(needle, with);
    }
    let (hay, map) = lower_with_map(text);
    let pat = needle.to_lowercase();
    if pat.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut pos = 0usize; // hay 中的搜索起点（字节）
    let mut copied = 0usize; // text 中已复制的字节
    while let Some(found) = hay[pos..].find(&pat) {
        let at = pos + found;
        let end = at + pat.len();
        let (Some(&start_orig), Some(&end_orig)) = (map.get(at), map.get(end)) else {
            break;
        };
        if start_orig < copied || end_orig < start_orig || end_orig > text.len() {
            break;
        }
        out.push_str(&text[copied..start_orig]);
        out.push_str(with);
        copied = end_orig;
        pos = end;
        if pos >= hay.len() {
            break;
        }
    }
    out.push_str(&text[copied..]);
    out
}

#[cfg(test)]
mod wave5_search_tests {
    use super::*;
    use crate::model::{Cell, Value, Workbook};
    use std::sync::{Arc, atomic::AtomicBool};

    #[test]
    fn parallel_rect_search_handles_dict_text_overlapping_rects_and_zero_alloc_replace() {
        let mut wb = Workbook::new_blank();
        let cats: [Arc<str>; 4] = ["华东中心".into(), "华南中心".into(), "华北分部".into(), "西南分部".into()];
        // 5,000 rows (~20 pages >= 8 parallel rect threshold)
        for r in 0..5_000u32 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::text(cats[(r as usize) % 4].clone()),
                    formula: None,
                },
            );
            wb.sheets[0].set(
                r,
                1,
                Cell {
                    value: Value::Number((r as f64) + 0.25),
                    formula: None,
                },
            );
        }
        let cancelled = AtomicBool::new(false);
        let opts = SearchOpts::default();
        // Overlapping selection rects: [100..=3000] and [2000..=4500] must deduplicate [2000..=3000]
        let hits = scoped_hits(
            &wb,
            Some(0),
            &[(100, 0, 3_000, 0), (2_000, 0, 4_500, 0)],
            "华东",
            &opts,
            SearchOrder::RowMajor,
            &cancelled,
        );
        let expected_count = (100u32..=4_500).filter(|r| r % 4 == 0).count();
        assert_eq!(hits.len(), expected_count);
        assert_eq!(hits.first().unwrap().row, 100);
        assert_eq!(hits.last().unwrap().row, 4_500);

        // Decimal number search via stack-formatted `with_formatted_number`
        let num_hits = hits_in_rect(&wb, 0, (0, 1, 4_999, 1), "4321.25", &opts, SearchOrder::RowMajor);
        assert_eq!(num_hits, vec![Hit { sheet: 0, row: 4321, col: 1 }]);

        // Case-insensitive ASCII & CJK replace_in_text
        assert_eq!(
            replace_in_text("abCDefAbc_ABC", "abc", "XYZ", false),
            "XYZDefXYZ_XYZ"
        );
        assert_eq!(
            replace_in_text("华东A区-华东a区", "华东a", "华南B", false),
            "华南B区-华南B区"
        );
    }

    #[test]
    fn uppercase_ascii_ci_and_styled_dict_text_search() {
        let mut wb = Workbook::new_blank();
        let num_fmt_sid = wb.styles.intern(crate::style::CellStyle {
            format: "#,##0.00".into(),
            ..Default::default()
        });
        let custom_text_sid = wb.styles.intern(crate::style::CellStyle {
            format: "0.00;-0.00;0;\"PRE-\"@".into(),
            ..Default::default()
        });
        let cats: [Arc<str>; 4] = ["xyzabc".into(), "fooBAR".into(), "hello".into(), "world".into()];
        for r in 0..400u32 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::text(cats[(r as usize) % 4].clone()),
                    formula: None,
                },
            );
            wb.sheets[0].set_style(r, 0, num_fmt_sid);
        }
        // Cell with custom 4th text section must still format its text for search.
        wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Text("TAG".into()),
                formula: None,
            },
        );
        wb.sheets[0].set_style(0, 1, custom_text_sid);

        let opts = SearchOpts::default(); // case-insensitive
        // Uppercase ASCII needle must match lowercase haystack (regression for ascii_contains_ci).
        let hits = hits_in_sheet(&wb, 0, "ABC", &opts, SearchOrder::RowMajor);
        assert_eq!(hits.len(), 100);
        assert_eq!(hits[0], Hit { sheet: 0, row: 0, col: 0 });
        assert!(cell_matches(&wb, 0, 0, 0, "ABC", &opts));
        assert!(cell_matches(&wb, 0, 1, 0, "BAR", &opts));

        // Custom 4th text section ("PRE-TAG") must still match "pre-tag".
        let fmt_hits = hits_in_sheet(&wb, 0, "PRE-TAG", &opts, SearchOrder::RowMajor);
        assert_eq!(fmt_hits, vec![Hit { sheet: 0, row: 0, col: 1 }]);
        assert!(cell_matches(&wb, 0, 0, 1, "PRE-TAG", &opts));
    }
}
