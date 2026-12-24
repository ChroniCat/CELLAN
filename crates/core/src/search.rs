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
    /// 仅搜索可见单元格，跳过筛选隐藏行和手动隐藏的行、列。
    pub skip_hidden: bool,
    /// 按格式筛选：匹配单元格填充色（`Some(Some(rgb))` = 指定色，`Some(None)` = 无填充，`None` = 不限）
    pub match_fill: Option<Option<[u8; 3]>>,
    /// 按格式筛选：匹配单元格字体颜色（`Some(rgb)` = 指定色，`None` = 不限）
    pub match_font_color: Option<[u8; 3]>,
    /// 按格式筛选：匹配加粗状态（`Some(true/false)` = 必须匹配，`None` = 不限）
    pub match_bold: Option<bool>,
}

impl SearchOpts {
    /// 是否启用了任意格式筛选条件（填充色 / 字体色 / 加粗）。
    #[inline]
    pub fn has_format_filter(&self) -> bool {
        self.match_fill.is_some()
            || self.match_font_color.is_some()
            || self.match_bold.is_some()
    }

    /// 搭配指定查询词时，是否包含“仅按具体填充色查找显式样式空白格”的语义。
    #[inline]
    pub fn includes_styled_blanks(&self, needle: &str) -> bool {
        needle.is_empty()
            && !self.in_formula
            && !self.in_comments
            && self.match_fill.is_some_and(|f| f.is_some())
    }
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

struct PreparedSearch {
    needle: String,
    needle_lower: String,
    opts: SearchOpts,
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

#[inline]
fn style_matches_format(st: &crate::style::CellStyle, opts: &SearchOpts) -> bool {
    opts.match_fill.is_none_or(|f| st.fill == f)
        && opts.match_font_color.is_none_or(|c| st.color == c)
        && opts.match_bold.is_none_or(|b| st.bold == b)
}

#[derive(Clone, Copy)]
struct CellStyleInfo {
    text_verbatim: bool,
    is_general: bool,
    pure_ascii_numeric_fmt: bool,
    matches_format: bool,
}

impl CellStyleInfo {
    #[inline]
    fn for_style(st: &crate::style::CellStyle, opts: &SearchOpts) -> Self {
        let is_general = is_general_format(&st.format);
        Self {
            text_verbatim: style_text_is_verbatim(&st.format),
            is_general,
            pure_ascii_numeric_fmt: is_general || style_is_pure_ascii_numeric_fmt(&st.format),
            matches_format: style_matches_format(st, opts),
        }
    }
}

#[cfg(test)]
thread_local! {
    static STYLE_CACHE_BUILD_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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
        #[cfg(test)]
        STYLE_CACHE_BUILD_COUNT.with(|c| c.set(c.get() + 1));

        let len = styles.len().max(1);
        let has_fmt = opts.has_format_filter();
        let mut text_verbatim = Vec::with_capacity(len);
        let mut is_general = Vec::with_capacity(len);
        let mut pure_ascii_numeric_fmt = Vec::with_capacity(len);
        let mut matches_format = if has_fmt { Vec::with_capacity(len) } else { Vec::new() };
        let mut all_text_verbatim = true;
        let mut any_matches_format = !has_fmt;
        for id in 0..len {
            let info = CellStyleInfo::for_style(styles.get(id as u16), opts);
            all_text_verbatim &= info.text_verbatim;
            text_verbatim.push(info.text_verbatim);
            is_general.push(info.is_general);
            pure_ascii_numeric_fmt.push(info.pure_ascii_numeric_fmt);
            if has_fmt {
                any_matches_format |= info.matches_format;
                matches_format.push(info.matches_format);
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
    fn unfiltered_stub() -> Self {
        Self {
            text_verbatim: Vec::new(),
            all_text_verbatim: false,
            is_general: Vec::new(),
            pure_ascii_numeric_fmt: Vec::new(),
            matches_format: Vec::new(),
            any_matches_format: true,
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

    #[inline]
    fn matches_format_for(&self, wb: &Workbook, id: u16, opts: &SearchOpts) -> bool {
        if !opts.has_format_filter() {
            return true;
        }
        let idx = usize::from(id);
        if idx < self.matches_format.len() {
            self.matches_format[idx]
        } else {
            style_matches_format(wb.styles.get(id), opts)
        }
    }

    #[inline]
    fn cell_info(&self, wb: &Workbook, id: u16, opts: &SearchOpts) -> CellStyleInfo {
        let idx = usize::from(id);
        if idx < self.is_general.len() {
            CellStyleInfo {
                text_verbatim: self.text_verbatim[idx],
                is_general: self.is_general[idx],
                pure_ascii_numeric_fmt: self.pure_ascii_numeric_fmt[idx],
                matches_format: self.matches_format.is_empty() || self.matches_format[idx],
            }
        } else {
            CellStyleInfo::for_style(wb.styles.get(id), opts)
        }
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

impl PreparedSearch {
    fn new(needle: &str, opts: &SearchOpts) -> Self {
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
            needle: needle.to_owned(),
            needle_lower,
            opts: opts.clone(),
            ascii_ci,
            uncased_utf8_needle,
            wildcard,
            can_match_pure_ascii_numeric,
        }
    }

    #[inline]
    fn is_empty_query(&self) -> bool {
        self.needle.is_empty() && !self.has_format_filter()
    }

    #[inline]
    fn has_format_filter(&self) -> bool {
        self.opts.has_format_filter()
    }

    #[inline]
    fn needs_style_table_cache(&self) -> bool {
        !self.is_empty_query()
            && ((!self.opts.in_formula && !self.opts.in_comments) || self.has_format_filter())
    }

    #[inline]
    fn includes_styled_blanks(&self) -> bool {
        self.opts.includes_styled_blanks(&self.needle)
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
                text.contains(&self.needle)
            };
        }
        if self.ascii_ci && text.is_ascii() {
            return if self.opts.whole_cell {
                text.eq_ignore_ascii_case(&self.needle)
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
    fn matches_cell_with_info(
        &self,
        wb: &Workbook,
        sid: u16,
        info: CellStyleInfo,
        all_text_verbatim: bool,
        cell: crate::store::CellView<'_>,
    ) -> bool {
        if !info.matches_format {
            return false;
        }
        if self.opts.in_formula {
            let Some(f) = cell.formula() else {
                return false;
            };
            return self.matches_str(f);
        }
        let val_cow = cell.value();
        if self.needle.is_empty() {
            return match val_cow.as_ref() {
                crate::model::Value::Empty => self.includes_styled_blanks(),
                _ => self.has_format_filter(),
            };
        }
        match val_cow.as_ref() {
            crate::model::Value::Empty => false,
            crate::model::Value::Text(s) => {
                if all_text_verbatim || info.text_verbatim {
                    return self.matches_str(s);
                }
                let fmt = &wb.styles.get(sid).format;
                let formatted = crate::style::format_value(val_cow.as_ref(), fmt);
                self.matches_str(&formatted)
            }
            v => {
                if info.is_general {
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
                    && info.pure_ascii_numeric_fmt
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
    #[allow(clippy::too_many_arguments)]
    fn matches_cell_with_sid(
        &self,
        wb: &Workbook,
        style_cache: &StyleSearchCache,
        sid: u16,
        cell: crate::store::CellView<'_>,
    ) -> bool {
        let info = style_cache.cell_info(wb, sid, &self.opts);
        self.matches_cell_with_info(wb, sid, info, style_cache.all_text_verbatim, cell)
    }

    #[inline]
    fn matches_comment_at(
        &self,
        wb: &Workbook,
        style_cache: Option<&StyleSearchCache>,
        sh: &crate::model::Sheet,
        row: u32,
        col: u32,
    ) -> bool {
        if self.has_format_filter() {
            let sid = sh.style_of(row, col);
            let fmt_ok = match style_cache {
                Some(sc) => sc.matches_format_for(wb, sid, &self.opts),
                None => style_matches_format(wb.styles.get(sid), &self.opts),
            };
            if !fmt_ok {
                return false;
            }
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

#[inline]
fn normalize_scope_rects(rects: &[(u32, u32, u32, u32)]) -> Vec<(u32, u32, u32, u32)> {
    if rects.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<(u32, u32, u32, u32)> = rects
        .iter()
        .map(|&(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

#[inline]
fn rects_contain(norm_rects: &[(u32, u32, u32, u32)], row: u32, col: u32) -> bool {
    norm_rects
        .iter()
        .any(|&(r1, c1, r2, c2)| r1 <= row && row <= r2 && c1 <= col && col <= c2)
}

/// 供单格查找、邻近扫描、查找全部与单格/批量替换复用的编译后查询对象。
///
/// 统一封装：
/// - 预编译文本/通配符匹配器（`PreparedSearch`）
/// - 一次性构建的工作簿样式缓存（`StyleSearchCache`），避免逐格或批量路径反复重建
/// - 归一化后的工作表与多选区作用域（`scope_sheet` + `scope_rects`）
pub struct CompiledSearch {
    prep: PreparedSearch,
    style_cache: Option<StyleSearchCache>,
    scope_sheet: Option<usize>,
    scope_rects: Vec<(u32, u32, u32, u32)>,
}

impl CompiledSearch {
    /// 针对工作簿一次性编译查询对象（在需要时仅构建一次 `StyleSearchCache`）。
    ///
    /// 适用于批量扫描（`scoped_hits`）以及会对同一工作簿重复调用 `matches_cell`
    /// 的路径（如邻近查找 `nearby`、逐格核验等），避免在大样式表下逐格重建缓存。
    pub fn new(
        wb: &Workbook,
        scope_sheet: Option<usize>,
        scope_rects: &[(u32, u32, u32, u32)],
        needle: &str,
        opts: &SearchOpts,
    ) -> Self {
        let prep = PreparedSearch::new(needle, opts);
        let style_cache = prep
            .needs_style_table_cache()
            .then(|| StyleSearchCache::build(&wb.styles, &prep.opts));
        Self {
            prep,
            style_cache,
            scope_sheet,
            scope_rects: normalize_scope_rects(scope_rects),
        }
    }

    /// 轻量编译（不扫描全表 `wb.styles`）：用于单格检查（如 `cell_matches` / `replace_current`），
    /// 在高样式数工作簿上以 O(1) 成本对目标格自身样式求值，同时与 `CompiledSearch::new` 共享同一套命中判定。
    pub fn without_style_cache(
        scope_sheet: Option<usize>,
        scope_rects: &[(u32, u32, u32, u32)],
        needle: &str,
        opts: &SearchOpts,
    ) -> Self {
        Self {
            prep: PreparedSearch::new(needle, opts),
            style_cache: None,
            scope_sheet,
            scope_rects: normalize_scope_rects(scope_rects),
        }
    }

    /// 查询是否既无文本关键词也无格式筛选条件。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.prep.is_empty_query()
    }

    /// 查询是否允许参与文本替换（仅格式查找且搜索词为空时禁止替换）。
    #[inline]
    pub fn is_replaceable(&self) -> bool {
        !self.prep.needle.is_empty()
    }

    /// 是否包含“仅按具体填充色查找显式样式空白格”的语义。
    #[inline]
    pub fn includes_styled_blanks(&self) -> bool {
        self.prep.includes_styled_blanks()
    }

    #[inline]
    pub fn needle(&self) -> &str {
        &self.prep.needle
    }

    #[inline]
    pub fn opts(&self) -> &SearchOpts {
        &self.prep.opts
    }

    #[inline]
    pub fn scope_sheet(&self) -> Option<usize> {
        self.scope_sheet
    }

    #[inline]
    pub fn scope_rects(&self) -> &[(u32, u32, u32, u32)] {
        &self.scope_rects
    }

    /// 坐标 `(sheet, row, col)` 是否落在本查询的工作表与多选区作用域内。
    #[inline]
    pub fn in_scope(&self, sheet: usize, row: u32, col: u32) -> bool {
        if self.scope_sheet.is_some_and(|only| only != sheet) {
            return false;
        }
        self.scope_rects.is_empty() || rects_contain(&self.scope_rects, row, col)
    }

    /// 统一单格命中判定：与 `scoped_hits` 共享同一套作用域、行列可见性、格式、批注/公式/显示值与空白底色语义。
    pub fn matches_cell(&self, wb: &Workbook, sheet: usize, row: u32, col: u32) -> bool {
        if self.is_empty() || !self.in_scope(sheet, row, col) {
            return false;
        }
        let Some(sh) = wb.sheets.get(sheet) else {
            return false;
        };
        if self.prep.opts.skip_hidden && cell_is_hidden(sh, row, col) {
            return false;
        }
        if self.prep.has_format_filter()
            && self
                .style_cache
                .as_ref()
                .is_some_and(|sc| !sc.any_matches_format)
        {
            return false;
        }
        if self.prep.opts.in_comments {
            return self
                .prep
                .matches_comment_at(wb, self.style_cache.as_ref(), sh, row, col);
        }
        if self.prep.opts.in_formula && sh.is_formula_hidden(&wb.styles, row, col) {
            return false;
        }
        if let Some(cell) = sh.get(row, col) {
            let sid = sh.style_of(row, col);
            let (info, all_verbatim) = match self.style_cache.as_ref() {
                Some(sc) => (sc.cell_info(wb, sid, &self.prep.opts), sc.all_text_verbatim),
                None => (
                    if self.prep.opts.in_formula && !self.prep.has_format_filter() {
                        CellStyleInfo {
                            text_verbatim: true,
                            is_general: true,
                            pure_ascii_numeric_fmt: true,
                            matches_format: true,
                        }
                    } else {
                        CellStyleInfo::for_style(wb.styles.get(sid), &self.prep.opts)
                    },
                    false,
                ),
            };
            return crate::formula::with_date_system(wb.date_system, || {
                self.prep.matches_cell_with_info(
                    wb,
                    sid,
                    info,
                    all_verbatim,
                    crate::store::CellView::Cell(cell.as_ref()),
                )
            });
        }
        if self.prep.includes_styled_blanks()
            && let Some(&sid) = sh.styles.get(&crate::model::CellRef::new(row, col))
        {
            return match self.style_cache.as_ref() {
                Some(sc) => sc.matches_format_for(wb, sid, &self.prep.opts),
                None => style_matches_format(wb.styles.get(sid), &self.prep.opts),
            };
        }
        false
    }

    /// 使用本编译查询对象执行批量作用域查找（支持可取消令牌与行/列优先排序）。
    pub fn scoped_hits(
        &self,
        wb: &Workbook,
        order: SearchOrder,
        cancelled: &AtomicBool,
    ) -> Vec<Hit> {
        if self.is_empty() {
            return Vec::new();
        }
        if self.prep.has_format_filter()
            && self
                .style_cache
                .as_ref()
                .is_some_and(|sc| !sc.any_matches_format)
        {
            return Vec::new();
        }
        if self.prep.opts.in_comments {
            let mut hits = Vec::new();
            for (si, sh) in wb.sheets.iter().enumerate() {
                if self.scope_sheet.is_some_and(|only| only != si) {
                    continue;
                }
                let Some(comment_hits) = search_comments_on_sheet(
                    wb,
                    si,
                    sh,
                    &self.scope_rects,
                    &self.prep,
                    self.style_cache.as_ref(),
                    Some(cancelled),
                ) else {
                    return Vec::new();
                };
                hits.extend(comment_hits);
            }
            hits.sort_unstable_by_key(|h| ordered_key(h, order));
            return hits;
        }
        let owned_cache;
        let style_cache = match self.style_cache.as_ref() {
            Some(sc) => sc,
            None => {
                owned_cache = if self.prep.needs_style_table_cache() {
                    StyleSearchCache::build(&wb.styles, &self.prep.opts)
                } else {
                    StyleSearchCache::unfiltered_stub()
                };
                &owned_cache
            }
        };
        search_workbook_pages(
            wb,
            self.scope_sheet,
            &self.scope_rects,
            &self.prep,
            style_cache,
            order,
            Some(cancelled),
        )
        .unwrap_or_default()
    }

    /// 不可取消便捷版本，等价于 `scoped_hits(wb, order, &AtomicBool::new(false))`。
    pub fn all_hits(&self, wb: &Workbook, order: SearchOrder) -> Vec<Hit> {
        let never = AtomicBool::new(false);
        self.scoped_hits(wb, order, &never)
    }
}

#[inline]
fn cell_is_hidden(sh: &crate::model::Sheet, row: u32, col: u32) -> bool {
    sh.hidden_cols.contains(&col)
        || sh.hidden_rows.contains(&row)
        || sh.hidden_rows_user.contains(&row)
}

enum PageHidden {
    None,
    Partial([u64; 4]),
    All,
}

fn fill_hidden_mask(ivs: &[(u32, u32)], base: u32, mask: &mut [u64; 4]) {
    if ivs.is_empty() {
        return;
    }
    let page_hi = base + PAGE_ROWS - 1;
    let mut idx = ivs.partition_point(|&(_, hi)| hi < base);
    while idx < ivs.len() {
        let (lo, hi) = ivs[idx];
        if lo > page_hi {
            break;
        }
        let a = lo.saturating_sub(base) as usize;
        let b = (hi.min(page_hi) - base) as usize;
        let wa = a / 64;
        let wb = b / 64;
        if wa == wb {
            let count = b - a + 1;
            let bits = if count == 64 {
                !0u64
            } else {
                ((1u64 << count) - 1) << (a % 64)
            };
            mask[wa] |= bits;
        } else {
            mask[wa] |= !0u64 << (a % 64);
            for w in (wa + 1)..wb {
                mask[w] = !0u64;
            }
            let rem = (b % 64) + 1;
            let end_bits = if rem == 64 { !0u64 } else { (1u64 << rem) - 1 };
            mask[wb] |= end_bits;
        }
        idx += 1;
    }
}

fn page_hidden_mask(sh: &crate::model::Sheet, base: u32) -> PageHidden {
    if sh.hidden_rows.is_empty() && sh.hidden_rows_user.is_empty() {
        return PageHidden::None;
    }
    let mut mask = [0u64; 4];
    fill_hidden_mask(sh.hidden_rows.intervals(), base, &mut mask);
    fill_hidden_mask(sh.hidden_rows_user.intervals(), base, &mut mask);
    if mask == [0u64; 4] {
        PageHidden::None
    } else if mask == [!0u64; 4] {
        PageHidden::All
    } else {
        PageHidden::Partial(mask)
    }
}

fn search_comments_on_sheet(
    wb: &Workbook,
    si: usize,
    sh: &crate::model::Sheet,
    norm_rects: &[(u32, u32, u32, u32)],
    prep: &PreparedSearch,
    style_cache: Option<&StyleSearchCache>,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> Option<Vec<Hit>> {
    if sh.notes.is_empty() && sh.threads.is_empty() {
        return Some(Vec::new());
    }
    if prep.has_format_filter() && style_cache.is_some_and(|sc| !sc.any_matches_format) {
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
        if prep.opts.skip_hidden && cell_is_hidden(sh, k.row, k.col) {
            continue;
        }
        if !norm_rects.is_empty() && !rects_contain(norm_rects, k.row, k.col) {
            continue;
        }
        if prep.matches_comment_at(wb, style_cache, sh, k.row, k.col) {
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
    prep: &PreparedSearch,
    style_cache: &StyleSearchCache,
    has_any_styles: bool,
    has_row_styles: bool,
    pi: u32,
    base: u32,
    col: u32,
    slab: &ColSlab,
    hidden_mask: Option<&[u64; 4]>,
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

    let sheet_protected = sh.protection.as_ref().is_some_and(|p| p.sheet);
    if prep.opts.in_formula
        && sheet_protected
        && let Some(sid) = uniform_sid
        && wb.styles.get(sid).hidden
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
        let empty_needle = prep.needle.is_empty();
        let is_gen = style_cache.is_general(sid);
        let fmt = if is_gen || empty_needle { "" } else { wb.styles.get(sid).format.as_str() };
        for w in start_w..=end_w {
            let mut bits = ns.present[w];
            if let Some(hm) = hidden_mask {
                bits &= !hm[w];
            }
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
                    let matched = if empty_needle {
                        true
                    } else {
                        let n = ns.get_present(r_off);
                        if is_gen {
                            crate::model::with_formatted_number(n, |s| prep.matches_str(s))
                        } else {
                            let formatted =
                                crate::style::format_value(&crate::model::Value::Number(n), fmt);
                            prep.matches_str(&formatted)
                        }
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
        let mut dict_hit = [false; crate::store::DICT_TEXT_TABLE_LEN];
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
                let r_off = start + off;
                if let Some(hm) = hidden_mask
                    && (hm[r_off >> 6] & (1u64 << (r_off & 63))) != 0
                {
                    continue;
                }
                let row = base + r_off as u32;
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
        if let Some(hm) = hidden_mask {
            bits &= !hm[w];
        }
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
                if prep.opts.in_formula && !prep.has_format_filter() {
                    if sheet_protected {
                        let sid = if let Some(u) = uniform_sid {
                            u
                        } else {
                            sparse_sc
                                .and_then(|sc| sc.get(r_off).copied())
                                .or_else(|| has_row_styles.then(|| sh.row_styles.get(&row).copied()).flatten())
                                .unwrap_or(col_fb)
                        };
                        if wb.styles.get(sid).hidden {
                            continue;
                        }
                    }
                    if cell.formula().is_some_and(|f| prep.matches_str(f)) {
                        out.push(Hit { sheet: si, row, col });
                    }
                    continue;
                }
                let sid = if let Some(u) = uniform_sid {
                    u
                } else {
                    sparse_sc
                        .and_then(|sc| sc.get(r_off).copied())
                        .or_else(|| has_row_styles.then(|| sh.row_styles.get(&row).copied()).flatten())
                        .unwrap_or(col_fb)
                };
                if prep.opts.in_formula && sheet_protected && wb.styles.get(sid).hidden {
                    continue;
                }
                if prep.matches_cell_with_sid(wb, style_cache, sid, cell) {
                    out.push(Hit { sheet: si, row, col });
                }
            }
        }
    }
    true
}

/// Upper bound on styled-blank hits returned by format-only searches so a sheet with
/// whole-column / whole-sheet `Uniform` fill styles cannot materialize millions of hits.
pub const MAX_STYLED_BLANK_SEARCH_HITS: usize = 50_000;

/// Scan explicit styled blank cells (cells with an explicit `sh.styles` entry but no stored
/// entry in `sh.cells()`) when running a format-only search with a concrete non-empty fill color.
/// Cells already present in `sh.cells()` are masked out via `occupied_mask` to prevent duplicates.
#[inline]
#[allow(clippy::too_many_arguments)]
fn scan_styled_blanks_in_range(
    si: usize,
    style_cache: &StyleSearchCache,
    base: u32,
    col: u32,
    scol: &StyleColumn,
    occupied_mask: [u64; 4],
    hidden_mask: Option<&[u64; 4]>,
    r_lo: u32,
    r_hi: u32,
    prior_rects: &[(u32, u32, u32, u32)],
    visited: &mut usize,
    styled_blank_hits: &AtomicUsize,
    cancelled: Option<&AtomicBool>,
    out: &mut Vec<Hit>,
) -> bool {
    if styled_blank_hits.load(Ordering::Relaxed) >= MAX_STYLED_BLANK_SEARCH_HITS {
        return true;
    }
    let start = r_lo as usize;
    let end = (r_hi as usize + 1).min(PAGE_ROWS as usize);
    if start >= end {
        return true;
    }
    let hi = end - 1;
    let start_w = start / 64;
    let end_w = hi / 64;
    match scol {
        StyleColumn::Uniform(sid) => {
            if !style_cache.matches_format(*sid) {
                return true;
            }
            for w in start_w..=end_w {
                if styled_blank_hits.load(Ordering::Relaxed) >= MAX_STYLED_BLANK_SEARCH_HITS {
                    return true;
                }
                let mut bits = !occupied_mask[w];
                if let Some(hm) = hidden_mask {
                    bits &= !hm[w];
                }
                if w == start_w {
                    bits &= !0u64 << (start % 64);
                }
                if w == end_w && (hi % 64) < 63 {
                    bits &= (1u64 << ((hi % 64) + 1)) - 1;
                }
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let row = base + (w * 64 + tz) as u32;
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
                        if styled_blank_hits.fetch_add(1, Ordering::Relaxed)
                            >= MAX_STYLED_BLANK_SEARCH_HITS
                        {
                            return true;
                        }
                        out.push(Hit { sheet: si, row, col });
                    }
                }
            }
        }
        StyleColumn::Sparse { rows, ids } => {
            let mut rank: usize = rows[..start_w].iter().map(|m| m.count_ones() as usize).sum();
            for w in start_w..=end_w {
                if styled_blank_hits.load(Ordering::Relaxed) >= MAX_STYLED_BLANK_SEARCH_HITS {
                    return true;
                }
                let word = rows[w];
                if word == 0 {
                    continue;
                }
                if w == start_w && (start % 64) != 0 {
                    let below_mask = (1u64 << (start % 64)) - 1;
                    rank += (word & below_mask).count_ones() as usize;
                }
                let mut bits = word;
                if w == start_w {
                    bits &= !0u64 << (start % 64);
                }
                if w == end_w && (hi % 64) < 63 {
                    bits &= (1u64 << ((hi % 64) + 1)) - 1;
                }
                let occ = occupied_mask[w];
                let hid = hidden_mask.map_or(0, |hm| hm[w]);
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let sid = ids[rank];
                    rank += 1;
                    let bit = 1u64 << tz;
                    if (occ & bit) != 0 || (hid & bit) != 0 || !style_cache.matches_format(sid) {
                        continue;
                    }
                    let row = base + (w * 64 + tz) as u32;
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
                        if styled_blank_hits.fetch_add(1, Ordering::Relaxed)
                            >= MAX_STYLED_BLANK_SEARCH_HITS
                        {
                            return true;
                        }
                        out.push(Hit { sheet: si, row, col });
                    }
                }
            }
        }
    }
    true
}

struct SheetStyleFlags {
    has_any_styles: bool,
    has_row_styles: bool,
    skip_hidden_rows: bool,
}

fn search_workbook_pages(
    wb: &Workbook,
    sheet: Option<usize>,
    norm_rects: &[(u32, u32, u32, u32)],
    prep: &PreparedSearch,
    style_cache: &StyleSearchCache,
    order: SearchOrder,
    cancelled: Option<&AtomicBool>,
) -> Option<Vec<Hit>> {
    if prep.has_format_filter() && !style_cache.any_matches_format {
        return Some(Vec::new());
    }
    let include_styled_blanks = prep.includes_styled_blanks();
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
            skip_hidden_rows: prep.opts.skip_hidden
                && (!sh.hidden_rows.is_empty() || !sh.hidden_rows_user.is_empty()),
        })
        .collect();

    // Collect all `(sheet_idx, page_idx, Option<&Page>, Option<&StylePage>)` work items
    // in strictly ascending `(si, pi)` order.
    let mut work: Vec<(
        usize,
        u32,
        Option<&Arc<crate::store::Page>>,
        Option<&Arc<crate::store::StylePage>>,
    )> = Vec::new();
    let mut total_cells = 0usize;
    for (si, sh) in wb.sheets.iter().enumerate() {
        if sheet.is_some_and(|only| only != si) {
            continue;
        }
        if sh.is_empty() && (!include_styled_blanks || sh.styles.is_empty()) {
            continue;
        }
        total_cells += sh.len();
        if include_styled_blanks && !sh.styles.is_empty() {
            total_cells += sh.styles.len();
            let mut pis: Vec<u32> = Vec::new();
            if norm_rects.is_empty() {
                for (pi, _) in sh.cells().iter_pages() {
                    pis.push(pi);
                }
                for (pi, _) in sh.styles.iter_pages() {
                    pis.push(pi);
                }
            } else {
                for (pi, _) in sh.cells().iter_pages_in(min_p, max_p) {
                    pis.push(pi);
                }
                for (pi, _) in sh.styles.iter_pages_in(min_p, max_p) {
                    pis.push(pi);
                }
            }
            pis.sort_unstable();
            pis.dedup();
            for pi in pis {
                work.push((si, pi, sh.cells().page(pi), sh.styles.page(pi)));
            }
        } else if norm_rects.is_empty() {
            for (pi, page) in sh.cells().iter_pages() {
                if prep.opts.in_formula && !page.may_have_formula {
                    continue;
                }
                work.push((si, pi, Some(page), None));
            }
        } else {
            for (pi, page) in sh.cells().iter_pages_in(min_p, max_p) {
                if prep.opts.in_formula && !page.may_have_formula {
                    continue;
                }
                work.push((si, pi, Some(page), None));
            }
        }
    }
    if work.is_empty() {
        return Some(Vec::new());
    }

    let sort_page_row_major = order == SearchOrder::RowMajor;
    let styled_blank_hits = AtomicUsize::new(0);
    let scan_one_page = |si: usize,
                         pi: u32,
                         page_opt: Option<&crate::store::Page>,
                         style_page_opt: Option<&crate::store::StylePage>,
                         visited: &mut usize,
                         out: &mut Vec<Hit>|
     -> bool {
        let sh = &wb.sheets[si];
        let fl = &sheet_flags[si];
        let base = pi * PAGE_ROWS;
        let hidden_buf: [u64; 4];
        let hidden_mask: Option<&[u64; 4]> = if fl.skip_hidden_rows {
            match page_hidden_mask(sh, base) {
                PageHidden::None => None,
                PageHidden::All => return true,
                PageHidden::Partial(m) => {
                    hidden_buf = m;
                    Some(&hidden_buf)
                }
            }
        } else {
            None
        };
        // Skip an entire column slab before scanning values or explicit styles on blank cells.
        let include_col = |col: &u32| !prep.opts.skip_hidden || !sh.hidden_cols.contains(col);
        let page_start = out.len();
        if norm_rects.is_empty() {
            if let Some(page) = page_opt {
                for (col, slab) in page.cols.iter_entries().filter(|(col, _)| include_col(col)) {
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
                        hidden_mask,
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
            }
            if let Some(sp) = style_page_opt
                && styled_blank_hits.load(Ordering::Relaxed) < MAX_STYLED_BLANK_SEARCH_HITS
            {
                for col in sp.iter_nonempty_cols(0, u32::MAX).filter(include_col) {
                    if styled_blank_hits.load(Ordering::Relaxed) >= MAX_STYLED_BLANK_SEARCH_HITS {
                        break;
                    }
                    let Some(scol) = sp.get_col(col) else {
                        continue;
                    };
                    let occ = page_opt
                        .and_then(|p| p.cols.get(col))
                        .map_or([0u64; 4], |slab| slab.row_mask());
                    if !scan_styled_blanks_in_range(
                        si,
                        style_cache,
                        base,
                        col,
                        scol,
                        occ,
                        hidden_mask,
                        0,
                        PAGE_ROWS - 1,
                        &[],
                        visited,
                        &styled_blank_hits,
                        cancelled,
                        out,
                    ) {
                        return false;
                    }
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
                if let Some(page) = page_opt {
                    for (col, slab) in page.cols.iter_entries_in(c1, c2).filter(|(col, _)| include_col(col)) {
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
                            hidden_mask,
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
                if let Some(sp) = style_page_opt
                    && styled_blank_hits.load(Ordering::Relaxed) < MAX_STYLED_BLANK_SEARCH_HITS
                {
                    for col in sp.iter_nonempty_cols(c1, c2).filter(include_col) {
                        if styled_blank_hits.load(Ordering::Relaxed) >= MAX_STYLED_BLANK_SEARCH_HITS {
                            break;
                        }
                        let Some(scol) = sp.get_col(col) else {
                            continue;
                        };
                        let occ = page_opt
                            .and_then(|p| p.cols.get(col))
                            .map_or([0u64; 4], |slab| slab.row_mask());
                        if !scan_styled_blanks_in_range(
                            si,
                            style_cache,
                            base,
                            col,
                            scol,
                            occ,
                            hidden_mask,
                            r_lo,
                            r_hi,
                            prior,
                            visited,
                            &styled_blank_hits,
                            cancelled,
                            out,
                        ) {
                            return false;
                        }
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
            for &(si, pi, page_opt, sp_opt) in &work {
                if cancelled.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return false;
                }
                if !scan_one_page(
                    si,
                    pi,
                    page_opt.map(Arc::as_ref),
                    sp_opt.map(Arc::as_ref),
                    &mut visited,
                    &mut out,
                ) {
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
                    for &(si, pi, page_opt, sp_opt) in &work[start..end] {
                        if aborted.load(Ordering::Relaxed)
                            || cancelled.is_some_and(|c| c.load(Ordering::Relaxed))
                        {
                            aborted.store(true, Ordering::Relaxed);
                            return;
                        }
                        if !scan_one_page(
                            si,
                            pi,
                            page_opt.map(Arc::as_ref),
                            sp_opt.map(Arc::as_ref),
                            &mut visited,
                            &mut local,
                        ) {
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
///
/// Format-only search (`needle.is_empty() && opts.has_format_filter()`):
/// - Always matches non-empty cells whose effective style satisfies `match_fill`,
///   `match_font_color`, and `match_bold` (respecting `opts.skip_hidden`).
/// - When searching by a concrete fill color (`opts.match_fill == Some(Some(rgb))`) outside
///   formula/comment mode, also matches blank cells that carry an explicit matching cell style
///   in `sh.styles` (and stored `Value::Empty` cells with matching style), without enumerating
///   unbounded blank rows/columns.
pub fn scoped_hits(
    wb: &Workbook, sheet: Option<usize>, rects: &[(u32, u32, u32, u32)],
    needle: &str, opts: &SearchOpts, order: SearchOrder,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Vec<Hit> {
    CompiledSearch::new(wb, sheet, rects, needle, opts).scoped_hits(wb, order, cancelled)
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

/// 单格是否命中；内部委托给 `CompiledSearch::without_style_cache(...).matches_cell(...)`，
/// 不重建全表 `StyleSearchCache`，与 `scoped_hits` 保持严格一致：
/// - `opts.skip_hidden` 为 `true` 时，位于筛选隐藏行或手动隐藏行、列的单元格直接返回 `false`；
/// - 仅格式查找（`needle.is_empty() && opts.has_format_filter()`）时，非空格按有效样式匹配；
///   指定具体填充色（`opts.match_fill == Some(Some(rgb))`）且非公式/批注模式下，
///   带有显式单元格样式（`sh.styles`）的空白格同样命中。
pub fn cell_matches(
    wb: &Workbook,
    sheet: usize,
    row: u32,
    col: u32,
    needle: &str,
    opts: &SearchOpts,
) -> bool {
    CompiledSearch::without_style_cache(None, &[], needle, opts).matches_cell(wb, sheet, row, col)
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

fn parse_wild_toks_unanchored(needle: &str, match_case: bool) -> Vec<WildTok> {
    let p_owned: String;
    let p_str: &str = if match_case {
        needle
    } else {
        p_owned = needle.to_lowercase();
        &p_owned
    };
    let mut toks = Vec::with_capacity(p_str.len());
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
    toks
}

/// Reusable scratch buffers for [`CompiledReplace`] to avoid per-cell allocations
/// across bulk replacement loops.
#[derive(Default)]
pub struct ReplaceScratch {
    chars: Vec<char>,
    orig_spans: Vec<(usize, usize)>,
    lower: String,
    byte_map: Vec<usize>,
}

/// Precompiled text / Excel-wildcard replacer matching [`replace_with_opts`] semantics.
///
/// Compiles wildcard tokens, literal anchors, and case-folding metadata once outside the
/// per-cell loop, and performs non-whole-cell wildcard replacement in `O(L · M)` worst-case
/// time (eliminating `O(L² · M)` rescanning for patterns containing `*`).
pub struct CompiledReplace {
    with: String,
    mode: CompiledReplaceMode,
}

enum CompiledReplaceMode {
    EmptyNeedle,
    WholeCellExact {
        needle: String,
        needle_lower: String,
        match_case: bool,
        ascii_ci: bool,
    },
    WholeCellWildcard(CompiledWildcard),
    PlainLiteral {
        needle: String,
        needle_lower: String,
        match_case: bool,
        ascii_ci: bool,
        uncased_utf8: bool,
    },
    WildStarAll,
    WildNoStar {
        seg: Vec<WildTok>,
        ascii_seg: Option<Vec<AsciiWildTok>>,
        match_case: bool,
    },
    WildWithStar {
        leading_star: bool,
        trailing_star: bool,
        seg_toks: Vec<WildTok>,
        seg_ranges: Vec<(usize, usize)>,
        ascii_seg_toks: Option<Vec<AsciiWildTok>>,
        min_chars: usize,
        match_case: bool,
    },
}

#[inline]
fn is_uncased_utf8_needle(s: &str) -> bool {
    s.chars().all(|ch| {
        ('\u{4E00}'..='\u{9FFF}').contains(&ch) || (ch.is_ascii() && !ch.is_ascii_alphabetic())
    })
}

#[inline]
fn lower_with_map_into(s: &str, lower: &mut String, map: &mut Vec<usize>) {
    lower.clear();
    map.clear();
    lower.reserve(s.len());
    map.reserve(s.len() + 1);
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
}

fn fill_folded_chars_into(
    text: &str,
    match_case: bool,
    chars: &mut Vec<char>,
    orig_spans: &mut Vec<(usize, usize)>,
    lower_buf: &mut String,
) {
    chars.clear();
    orig_spans.clear();
    if match_case {
        for (byte_idx, ch) in text.char_indices() {
            chars.push(ch);
            orig_spans.push((byte_idx, byte_idx + ch.len_utf8()));
        }
    } else if !text.contains('Σ') {
        for (byte_idx, ch) in text.char_indices() {
            let end_byte = byte_idx + ch.len_utf8();
            for lc in ch.to_lowercase() {
                chars.push(lc);
                orig_spans.push((byte_idx, end_byte));
            }
        }
    } else {
        lower_buf.clear();
        lower_buf.push_str(&text.to_lowercase());
        let mut l_chars = lower_buf.chars();
        for (byte_idx, ch) in text.char_indices() {
            let end_byte = byte_idx + ch.len_utf8();
            let cnt = ch.to_lowercase().count();
            for _ in 0..cnt {
                if let Some(lc) = l_chars.next() {
                    chars.push(lc);
                    orig_spans.push((byte_idx, end_byte));
                }
            }
        }
    }
}

#[inline]
fn ascii_seg_matches_at(hay: &[u8], pos: usize, seg: &[AsciiWildTok], match_case: bool) -> bool {
    if pos + seg.len() > hay.len() {
        return false;
    }
    for (j, &tok) in seg.iter().enumerate() {
        if let AsciiWildTok::Lit(c) = tok {
            let b = if match_case {
                hay[pos + j]
            } else {
                hay[pos + j].to_ascii_lowercase()
            };
            if b != c {
                return false;
            }
        }
    }
    true
}

#[inline]
fn char_seg_matches_at(chars: &[char], pos: usize, seg: &[WildTok]) -> bool {
    if pos + seg.len() > chars.len() {
        return false;
    }
    for (j, &tok) in seg.iter().enumerate() {
        if let WildTok::Lit(c) = tok
            && chars[pos + j] != c
        {
            return false;
        }
    }
    true
}

#[inline]
fn is_orig_boundary(orig_spans: &[(usize, usize)], pos: usize) -> bool {
    pos == 0 || pos == orig_spans.len() || orig_spans[pos - 1].0 != orig_spans[pos].0
}

#[inline]
fn replace_ascii_ci_if_changed(text: &str, needle: &str, with: &str) -> Option<String> {
    let tb = text.as_bytes();
    let nb = needle.as_bytes();
    if tb.len() < nb.len() {
        return None;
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
        return None;
    }
    out.push_str(&text[copied..]);
    (out != text).then_some(out)
}

impl CompiledReplace {
    pub fn new(needle: &str, with: &str, opts: &SearchOpts) -> Self {
        let with_owned = with.to_owned();
        if needle.is_empty() {
            return Self {
                with: with_owned,
                mode: CompiledReplaceMode::EmptyNeedle,
            };
        }
        let has_wild_syntax = opts.use_wildcards
            && (needle.contains('*') || needle.contains('?') || needle.contains('~'));
        if opts.whole_cell {
            let mode = if has_wild_syntax {
                CompiledReplaceMode::WholeCellWildcard(CompiledWildcard::compile(
                    needle,
                    opts.match_case,
                    true,
                ))
            } else {
                let ascii_ci = !opts.match_case && needle.is_ascii();
                let needle_lower = if opts.match_case {
                    String::new()
                } else if ascii_ci {
                    needle.to_ascii_lowercase()
                } else {
                    needle.to_lowercase()
                };
                CompiledReplaceMode::WholeCellExact {
                    needle: needle.to_owned(),
                    needle_lower,
                    match_case: opts.match_case,
                    ascii_ci,
                }
            };
            return Self {
                with: with_owned,
                mode,
            };
        }
        if !has_wild_syntax {
            return Self {
                with: with_owned,
                mode: Self::compile_plain_literal(needle.to_owned(), opts.match_case),
            };
        }

        let toks = parse_wild_toks_unanchored(needle, opts.match_case);
        if toks.is_empty() {
            return Self {
                with: with_owned,
                mode: CompiledReplaceMode::EmptyNeedle,
            };
        }
        if toks.len() == 1 && matches!(toks[0], WildTok::Star) {
            return Self {
                with: with_owned,
                mode: CompiledReplaceMode::WildStarAll,
            };
        }
        if toks.iter().all(|t| matches!(t, WildTok::Lit(_))) {
            let mut lit = String::with_capacity(needle.len());
            let mut it = needle.chars();
            while let Some(ch) = it.next() {
                if ch == '~' {
                    lit.push(it.next().unwrap_or('~'));
                } else {
                    lit.push(ch);
                }
            }
            return Self {
                with: with_owned,
                mode: Self::compile_plain_literal(lit, opts.match_case),
            };
        }

        let leading_star = matches!(toks.first(), Some(WildTok::Star));
        let trailing_star = matches!(toks.last(), Some(WildTok::Star));
        let mut seg_toks: Vec<WildTok> = Vec::with_capacity(toks.len());
        let mut seg_ranges: Vec<(usize, usize)> = Vec::new();
        let mut all_ascii = true;
        let mut i = 0usize;
        while i < toks.len() {
            if matches!(toks[i], WildTok::Star) {
                i += 1;
                continue;
            }
            let start = seg_toks.len();
            while i < toks.len() && !matches!(toks[i], WildTok::Star) {
                if let WildTok::Lit(c) = toks[i]
                    && !c.is_ascii()
                {
                    all_ascii = false;
                }
                seg_toks.push(toks[i]);
                i += 1;
            }
            seg_ranges.push((start, seg_toks.len()));
        }
        let ascii_seg_toks = all_ascii.then(|| {
            seg_toks
                .iter()
                .map(|&t| match t {
                    WildTok::Star => AsciiWildTok::Star,
                    WildTok::Any => AsciiWildTok::Any,
                    WildTok::Lit(c) => AsciiWildTok::Lit(c as u8),
                })
                .collect::<Vec<_>>()
        });
        let min_chars = seg_toks.len();
        let mode = if !leading_star && !trailing_star && seg_ranges.len() == 1 {
            CompiledReplaceMode::WildNoStar {
                seg: seg_toks,
                ascii_seg: ascii_seg_toks,
                match_case: opts.match_case,
            }
        } else {
            CompiledReplaceMode::WildWithStar {
                leading_star,
                trailing_star,
                seg_toks,
                seg_ranges,
                ascii_seg_toks,
                min_chars,
                match_case: opts.match_case,
            }
        };
        Self {
            with: with_owned,
            mode,
        }
    }

    fn compile_plain_literal(needle: String, match_case: bool) -> CompiledReplaceMode {
        let uncased_utf8 = !match_case && is_uncased_utf8_needle(&needle);
        let ascii_ci = !match_case && !uncased_utf8 && needle.is_ascii();
        let needle_lower = if match_case || uncased_utf8 {
            String::new()
        } else if ascii_ci {
            needle.to_ascii_lowercase()
        } else {
            needle.to_lowercase()
        };
        CompiledReplaceMode::PlainLiteral {
            needle,
            needle_lower,
            match_case,
            ascii_ci,
            uncased_utf8,
        }
    }

    /// Execute replacement, returning `Some(next)` only when the output differs from `text`.
    pub fn replace_if_changed(&self, text: &str, scratch: &mut ReplaceScratch) -> Option<String> {
        match &self.mode {
            CompiledReplaceMode::EmptyNeedle => None,
            CompiledReplaceMode::WholeCellExact {
                needle,
                needle_lower,
                match_case,
                ascii_ci,
            } => {
                let matched = if *match_case {
                    text == needle
                } else if *ascii_ci && text.is_ascii() {
                    text.eq_ignore_ascii_case(needle)
                } else {
                    text.to_lowercase() == *needle_lower
                };
                (matched && text != self.with).then(|| self.with.clone())
            }
            CompiledReplaceMode::WholeCellWildcard(w) => {
                (w.matches(text) && text != self.with).then(|| self.with.clone())
            }
            CompiledReplaceMode::PlainLiteral {
                needle,
                needle_lower,
                match_case,
                ascii_ci,
                uncased_utf8,
            } => {
                if *match_case || *uncased_utf8 {
                    if !text.contains(needle.as_str()) {
                        return None;
                    }
                    let next = text.replace(needle.as_str(), &self.with);
                    return (next != text).then_some(next);
                }
                if *ascii_ci && text.is_ascii() {
                    return replace_ascii_ci_if_changed(text, needle, &self.with);
                }
                if needle_lower.is_empty() {
                    return None;
                }
                lower_with_map_into(text, &mut scratch.lower, &mut scratch.byte_map);
                let hay = scratch.lower.as_str();
                let map = scratch.byte_map.as_slice();
                let Some(first_found) = hay.find(needle_lower.as_str()) else {
                    return None;
                };
                let mut out = String::with_capacity(text.len());
                let mut pos = 0usize;
                let mut copied = 0usize;
                let mut next_rel = Some(first_found);
                while let Some(found) = next_rel {
                    let at = pos + found;
                    let end = at + needle_lower.len();
                    let (Some(&start_orig), Some(&end_orig)) = (map.get(at), map.get(end)) else {
                        break;
                    };
                    if start_orig < copied || end_orig < start_orig || end_orig > text.len() {
                        break;
                    }
                    out.push_str(&text[copied..start_orig]);
                    out.push_str(&self.with);
                    copied = end_orig;
                    pos = end;
                    if pos >= hay.len() {
                        break;
                    }
                    next_rel = hay[pos..].find(needle_lower.as_str());
                }
                out.push_str(&text[copied..]);
                (out != text).then_some(out)
            }
            CompiledReplaceMode::WildStarAll => (text != self.with).then(|| self.with.clone()),
            CompiledReplaceMode::WildNoStar {
                seg,
                ascii_seg,
                match_case,
            } => {
                let d = seg.len();
                if text.is_ascii()
                    && let Some(aseg) = ascii_seg.as_deref()
                {
                    let tb = text.as_bytes();
                    if tb.len() < d {
                        return None;
                    }
                    let mut out = String::new();
                    let mut copied = 0usize;
                    let mut pos = 0usize;
                    let mut matched_any = false;
                    while pos + d <= tb.len() {
                        if ascii_seg_matches_at(tb, pos, aseg, *match_case) {
                            if !matched_any {
                                out.reserve(text.len() + self.with.len());
                                matched_any = true;
                            }
                            out.push_str(&text[copied..pos]);
                            out.push_str(&self.with);
                            pos += d;
                            copied = pos;
                        } else {
                            pos += 1;
                        }
                    }
                    if !matched_any {
                        return None;
                    }
                    out.push_str(&text[copied..]);
                    return (out != text).then_some(out);
                }

                if text.is_empty() {
                    return None;
                }
                fill_folded_chars_into(
                    text,
                    *match_case,
                    &mut scratch.chars,
                    &mut scratch.orig_spans,
                    &mut scratch.lower,
                );
                let chars = scratch.chars.as_slice();
                let orig_spans = scratch.orig_spans.as_slice();
                let n = chars.len();
                if n < d {
                    return None;
                }
                let mut out = String::new();
                let mut copied = 0usize;
                let mut pos = 0usize;
                let mut matched_any = false;
                while pos + d <= n {
                    if !is_orig_boundary(orig_spans, pos) {
                        pos += 1;
                        continue;
                    }
                    if is_orig_boundary(orig_spans, pos + d) && char_seg_matches_at(chars, pos, seg)
                    {
                        if !matched_any {
                            out.reserve(text.len() + self.with.len());
                            matched_any = true;
                        }
                        let start_byte = orig_spans[pos].0;
                        let end_byte = orig_spans[pos + d - 1].1;
                        out.push_str(&text[copied..start_byte]);
                        out.push_str(&self.with);
                        copied = end_byte;
                        pos += d;
                    } else {
                        pos += 1;
                    }
                }
                if !matched_any {
                    return None;
                }
                out.push_str(&text[copied..]);
                (out != text).then_some(out)
            }
            CompiledReplaceMode::WildWithStar {
                leading_star,
                trailing_star,
                seg_toks,
                seg_ranges,
                ascii_seg_toks,
                min_chars,
                match_case,
            } => {
                // Any pattern containing `*` (with at least one non-`*` token) has at most
                // ONE greedy leftmost-longest match `[start..end]` in the entire string:
                // - earliest valid `start` matching `seg_0` (or `0` when `leading_star`),
                // - greedy earliest placement of middle segments in order,
                // - latest valid `end` matching the final segment (or `n` when `trailing_star`).
                if text.is_ascii()
                    && let Some(asegs) = ascii_seg_toks.as_deref()
                {
                    let tb = text.as_bytes();
                    let n = tb.len();
                    if n < *min_chars {
                        return None;
                    }
                    let s_cnt = seg_ranges.len();
                    let (start, mut cur, first_mid) = if *leading_star {
                        (0usize, 0usize, 0usize)
                    } else {
                        let (lo, hi) = seg_ranges[0];
                        let seg0 = &asegs[lo..hi];
                        let limit = n - *min_chars;
                        let mut found = None;
                        for s in 0..=limit {
                            if ascii_seg_matches_at(tb, s, seg0, *match_case) {
                                found = Some(s);
                                break;
                            }
                        }
                        let s = found?;
                        (s, s + seg0.len(), 1usize)
                    };
                    let end = if *trailing_star {
                        for &(lo, hi) in &seg_ranges[first_mid..s_cnt] {
                            let seg = &asegs[lo..hi];
                            if cur + seg.len() > n {
                                return None;
                            }
                            let mut placed = None;
                            for p in cur..=n - seg.len() {
                                if ascii_seg_matches_at(tb, p, seg, *match_case) {
                                    placed = Some(p + seg.len());
                                    break;
                                }
                            }
                            cur = placed?;
                        }
                        n
                    } else {
                        let (last_lo, last_hi) = seg_ranges[s_cnt - 1];
                        let last_seg = &asegs[last_lo..last_hi];
                        let d_last = last_seg.len();
                        for &(lo, hi) in &seg_ranges[first_mid..s_cnt - 1] {
                            let seg = &asegs[lo..hi];
                            if cur + seg.len() + d_last > n {
                                return None;
                            }
                            let mut placed = None;
                            for p in cur..=n - d_last - seg.len() {
                                if ascii_seg_matches_at(tb, p, seg, *match_case) {
                                    placed = Some(p + seg.len());
                                    break;
                                }
                            }
                            cur = placed?;
                        }
                        let min_end = cur + d_last;
                        if min_end > n {
                            return None;
                        }
                        let mut found_end = None;
                        for e in (min_end..=n).rev() {
                            if ascii_seg_matches_at(tb, e - d_last, last_seg, *match_case) {
                                found_end = Some(e);
                                break;
                            }
                        }
                        found_end?
                    };
                    if &text[start..end] == self.with {
                        return None;
                    }
                    let mut out = String::with_capacity(text.len() - (end - start) + self.with.len());
                    out.push_str(&text[..start]);
                    out.push_str(&self.with);
                    out.push_str(&text[end..]);
                    return Some(out);
                }

                if text.is_empty() {
                    return None;
                }
                fill_folded_chars_into(
                    text,
                    *match_case,
                    &mut scratch.chars,
                    &mut scratch.orig_spans,
                    &mut scratch.lower,
                );
                let chars = scratch.chars.as_slice();
                let orig_spans = scratch.orig_spans.as_slice();
                let n = chars.len();
                if n < *min_chars {
                    return None;
                }
                let s_cnt = seg_ranges.len();
                let (start, mut cur, first_mid) = if *leading_star {
                    (0usize, 0usize, 0usize)
                } else {
                    let (lo, hi) = seg_ranges[0];
                    let seg0 = &seg_toks[lo..hi];
                    let limit = n - *min_chars;
                    let mut found = None;
                    for s in 0..=limit {
                        if is_orig_boundary(orig_spans, s) && char_seg_matches_at(chars, s, seg0) {
                            found = Some(s);
                            break;
                        }
                    }
                    let s = found?;
                    (s, s + seg0.len(), 1usize)
                };
                let end = if *trailing_star {
                    for &(lo, hi) in &seg_ranges[first_mid..s_cnt] {
                        let seg = &seg_toks[lo..hi];
                        if cur + seg.len() > n {
                            return None;
                        }
                        let mut placed = None;
                        for p in cur..=n - seg.len() {
                            if char_seg_matches_at(chars, p, seg) {
                                placed = Some(p + seg.len());
                                break;
                            }
                        }
                        cur = placed?;
                    }
                    n
                } else {
                    let (last_lo, last_hi) = seg_ranges[s_cnt - 1];
                    let last_seg = &seg_toks[last_lo..last_hi];
                    let d_last = last_seg.len();
                    for &(lo, hi) in &seg_ranges[first_mid..s_cnt - 1] {
                        let seg = &seg_toks[lo..hi];
                        if cur + seg.len() + d_last > n {
                            return None;
                        }
                        let mut placed = None;
                        for p in cur..=n - d_last - seg.len() {
                            if char_seg_matches_at(chars, p, seg) {
                                placed = Some(p + seg.len());
                                break;
                            }
                        }
                        cur = placed?;
                    }
                    let min_end = cur + d_last;
                    if min_end > n {
                        return None;
                    }
                    let mut found_end = None;
                    for e in (min_end..=n).rev() {
                        if is_orig_boundary(orig_spans, e)
                            && char_seg_matches_at(chars, e - d_last, last_seg)
                        {
                            found_end = Some(e);
                            break;
                        }
                    }
                    found_end?
                };
                let start_byte = orig_spans[start].0;
                let end_byte = orig_spans[end - 1].1;
                if &text[start_byte..end_byte] == self.with {
                    return None;
                }
                let mut out = String::with_capacity(
                    text.len() - (end_byte - start_byte) + self.with.len(),
                );
                out.push_str(&text[..start_byte]);
                out.push_str(&self.with);
                out.push_str(&text[end_byte..]);
                Some(out)
            }
        }
    }

    /// Execute replacement reusing caller-owned scratch buffers.
    pub fn replace_with_scratch(&self, text: &str, scratch: &mut ReplaceScratch) -> String {
        self.replace_if_changed(text, scratch)
            .unwrap_or_else(|| text.to_owned())
    }

    /// Execute replacement with a fresh temporary scratch buffer.
    pub fn replace(&self, text: &str) -> String {
        let mut scratch = ReplaceScratch::default();
        self.replace_with_scratch(text, &mut scratch)
    }
}

/// 按完整查找选项执行文本替换（支持 `whole_cell`、`match_case` 与 Excel 通配符 `*` / `?` / `~` 转义）。
///
/// - `opts.whole_cell == true`：整格匹配成功时返回 `with`，否则原样返回 `text`；
/// - `!opts.whole_cell && !opts.use_wildcards`：直接委托 `replace_in_text`；
/// - `!opts.whole_cell && opts.use_wildcards`：按 Excel 通配符进行从左到右不重叠贪婪替换，
///   全链路保证 UTF-8 / CJK / Unicode 字符边界安全且绝不死循环。
pub fn replace_with_opts(text: &str, needle: &str, with: &str, opts: &SearchOpts) -> String {
    CompiledReplace::new(needle, with, opts).replace(text)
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

    #[test]
    fn skip_hidden_skips_filter_and_user_hidden_rows_across_all_paths() {
        let mut wb = Workbook::new_blank();
        let cats: [Arc<str>; 4] = ["华东".into(), "华南".into(), "华北".into(), "西南".into()];
        // Populate 600 rows across 3 pages:
        // - Col 0: DictText strings
        // - Col 1: Pure Numbers slab
        // - Col 2: Mixed slab (formulas + text)
        for r in 0..600u32 {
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
                    value: Value::Number(if r % 4 == 0 { 888.0 } else { 100.0 }),
                    formula: None,
                },
            );
            wb.sheets[0].set(
                r,
                2,
                Cell {
                    value: Value::Text(if r % 4 == 0 { "MIX-HIT".into() } else { "OTHER".into() }),
                    formula: (r % 2 == 0).then(|| "=1+1".into()),
                },
            );
        }
        // Comments on rows 0, 4, 8, 12
        for r in [0u32, 4, 8, 12] {
            wb.sheets[0].notes.insert(
                crate::model::CellRef::new(r, 0),
                crate::notes::Note {
                    r,
                    c: 0,
                    author: "A".into(),
                    text: "复核备注".into(),
                },
            );
        }
        // Hide row 0 & entire page 1 (256..=511) via AutoFilter `hidden_rows`,
        // and hide rows 4 and 520 via user `hidden_rows_user`.
        wb.sheets[0].hidden_rows = crate::layout::HiddenIndices::from_intervals([(0, 0), (256, 511)]);
        wb.sheets[0].hidden_rows_user = crate::layout::HiddenIndices::from_intervals([(4, 4), (520, 520)]);

        let is_hidden = |r: u32| r == 0 || r == 4 || (256..=511).contains(&r) || r == 520;
        let expected_rows: Vec<u32> = (0..600u32).filter(|&r| r % 4 == 0 && !is_hidden(r)).collect();

        // 1. DictText fast path
        let opts_vis = SearchOpts { skip_hidden: true, ..Default::default() };
        let opts_all = SearchOpts::default();
        let hits_txt_vis = hits_in_rect(&wb, 0, (0, 0, 599, 0), "华东", &opts_vis, SearchOrder::RowMajor);
        let rows_txt_vis: Vec<u32> = hits_txt_vis.iter().map(|h| h.row).collect();
        assert_eq!(rows_txt_vis, expected_rows);
        assert_eq!(hits_in_rect(&wb, 0, (0, 0, 599, 0), "华东", &opts_all, SearchOrder::RowMajor).len(), 150);

        // 2. Numbers fast path
        let hits_num_vis = hits_in_rect(&wb, 0, (0, 1, 599, 1), "888", &opts_vis, SearchOrder::RowMajor);
        let rows_num_vis: Vec<u32> = hits_num_vis.iter().map(|h| h.row).collect();
        assert_eq!(rows_num_vis, expected_rows);

        // 3. Mixed slab path
        let hits_mix_vis = hits_in_rect(&wb, 0, (0, 2, 599, 2), "MIX-HIT", &opts_vis, SearchOrder::RowMajor);
        let rows_mix_vis: Vec<u32> = hits_mix_vis.iter().map(|h| h.row).collect();
        assert_eq!(rows_mix_vis, expected_rows);

        // 4. Comments path
        let opts_cmt_vis = SearchOpts {
            in_comments: true,
            skip_hidden: true,
            ..Default::default()
        };
        let hits_cmt = hits_in_sheet(&wb, 0, "复核", &opts_cmt_vis, SearchOrder::RowMajor);
        let rows_cmt: Vec<u32> = hits_cmt.iter().map(|h| h.row).collect();
        assert_eq!(rows_cmt, vec![8, 12], "row 0 (filter) and row 4 (user) comments must be skipped");

        // 5. cell_matches consistency
        assert!(!cell_matches(&wb, 0, 0, 0, "华东", &opts_vis));
        assert!(!cell_matches(&wb, 0, 4, 0, "华东", &opts_vis));
        assert!(!cell_matches(&wb, 0, 260, 0, "华东", &opts_vis));
        assert!(!cell_matches(&wb, 0, 520, 0, "华东", &opts_vis));
        assert!(cell_matches(&wb, 0, 8, 0, "华东", &opts_vis));
        assert!(cell_matches(&wb, 0, 0, 0, "华东", &opts_all));
        assert!(!cell_matches(&wb, 0, 0, 0, "复核", &opts_cmt_vis));
        assert!(cell_matches(&wb, 0, 8, 0, "复核", &opts_cmt_vis));
    }

    #[test]
    fn visible_only_skips_hidden_columns_for_values_formulas_formats_and_comments() {
        use crate::model::{CellRef, Sheet};
        use crate::notes::Note;

        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Other"));
        let yellow = [255, 255, 0];
        let fill = wb.styles.intern(crate::style::CellStyle {
            fill: Some(yellow),
            ..Default::default()
        });
        // No hidden rows. Each sheet hides a different column, with a styled blank on
        // a page that has no stored values and a note outside the used cell bounds.
        for (sheet, hidden) in [(0, 1), (1, 0)] {
            let sh = &mut wb.sheets[sheet];
            sh.hidden_cols.insert(hidden);
            for c in 0..=1 {
                sh.set(0, c, Cell { value: Value::Text("match".into()), formula: None });
                sh.set(1, c, Cell { value: Value::Number(42.0), formula: Some("=40+2".into()) });
                sh.set_style(300, c, fill);
                sh.notes.insert(CellRef::new(600, c), Note {
                    r: 600, c, author: "A".into(), text: "review".into(),
                });
            }
        }
        let overlap = [(0, 0, 600, 1), (1, 1, 600, 1)];
        for (needle, row, mut opts) in [
            ("match", 0, SearchOpts::default()),
            ("40+2", 1, SearchOpts { in_formula: true, ..Default::default() }),
            ("", 300, SearchOpts { match_fill: Some(Some(yellow)), ..Default::default() }),
            ("review", 600, SearchOpts { in_comments: true, ..Default::default() }),
        ] {
            let expected = [Hit { sheet: 0, row, col: 0 }, Hit { sheet: 1, row, col: 1 }];
            for rects in [&[][..], &overlap[..]] {
                for visible_only in [false, true] {
                    opts.skip_hidden = visible_only;
                    let query = CompiledSearch::new(&wb, None, rects, needle, &opts);
                    for order in [SearchOrder::RowMajor, SearchOrder::ColumnMajor] {
                        let hits = query.all_hits(&wb, order);
                        if visible_only {
                            assert_eq!(hits, expected, "query {opts:?}, scope {rects:?}");
                        } else {
                            assert_eq!(hits.len(), 4);
                        }
                    }
                    for sheet in 0..=1 {
                        for col in 0..=1 {
                            let found = !visible_only || col == sheet as u32;
                            assert_eq!(query.matches_cell(&wb, sheet, row, col), found);
                            assert_eq!(cell_matches(&wb, sheet, row, col, needle, &opts), found);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn format_only_search_fill_font_color_and_bold_including_styled_blanks() {
        let mut wb = Workbook::new_blank();
        let yellow = [255u8, 255, 0];
        let red = [220u8, 20, 20];
        let yellow_sid = wb.styles.intern(crate::style::CellStyle {
            fill: Some(yellow),
            ..Default::default()
        });
        let red_bold_sid = wb.styles.intern(crate::style::CellStyle {
            color: red,
            bold: true,
            ..Default::default()
        });
        let yellow_red_sid = wb.styles.intern(crate::style::CellStyle {
            fill: Some(yellow),
            color: red,
            bold: true,
            ..Default::default()
        });

        let sh = &mut wb.sheets[0];
        sh.set(0, 0, Cell { value: Value::Text("普通".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("黄底".into()), formula: None });
        sh.set_style(1, 0, yellow_sid);
        // Blank cell with explicit yellow fill (not in sh.cells())
        sh.set_style(2, 0, yellow_sid);
        // Hidden blank cell with explicit yellow fill
        sh.set_style(3, 0, yellow_sid);
        // Non-empty cell with red bold font
        sh.set(4, 0, Cell { value: Value::Number(99.0), formula: None });
        sh.set_style(4, 0, red_bold_sid);
        // Non-empty cell with yellow fill + red bold font
        sh.set(5, 0, Cell { value: Value::Text("警告".into()), formula: None });
        sh.set_style(5, 0, yellow_red_sid);
        sh.hidden_rows.insert(3);

        // 1. Format-only fill search (includes styled blank row 2, skips hidden blank row 3 when skip_hidden)
        let opts_fill = SearchOpts {
            match_fill: Some(Some(yellow)),
            skip_hidden: true,
            ..Default::default()
        };
        let fill_hits = hits_in_sheet(&wb, 0, "", &opts_fill, SearchOrder::RowMajor);
        assert_eq!(
            fill_hits,
            vec![
                Hit { sheet: 0, row: 1, col: 0 },
                Hit { sheet: 0, row: 2, col: 0 },
                Hit { sheet: 0, row: 5, col: 0 },
            ]
        );
        assert!(cell_matches(&wb, 0, 2, 0, "", &opts_fill));
        assert!(!cell_matches(&wb, 0, 3, 0, "", &opts_fill));
        assert!(!cell_matches(&wb, 0, 0, 0, "", &opts_fill));

        // 2. Format-only font color search (non-empty cells with red font)
        let opts_fc = SearchOpts {
            match_font_color: Some(red),
            ..Default::default()
        };
        let fc_hits = hits_in_sheet(&wb, 0, "", &opts_fc, SearchOrder::RowMajor);
        assert_eq!(
            fc_hits,
            vec![
                Hit { sheet: 0, row: 4, col: 0 },
                Hit { sheet: 0, row: 5, col: 0 },
            ]
        );
        assert!(cell_matches(&wb, 0, 4, 0, "", &opts_fc));
        assert!(!cell_matches(&wb, 0, 1, 0, "", &opts_fc));

        // 3. Combined fill + font color + bold
        let opts_combo = SearchOpts {
            match_fill: Some(Some(yellow)),
            match_font_color: Some(red),
            match_bold: Some(true),
            ..Default::default()
        };
        let combo_hits = hits_in_sheet(&wb, 0, "", &opts_combo, SearchOrder::RowMajor);
        assert_eq!(combo_hits, vec![Hit { sheet: 0, row: 5, col: 0 }]);

        // 4. Format-only "no fill" (`Some(None)`) only returns non-empty cells (never infinite blanks)
        let opts_nofill = SearchOpts {
            match_fill: Some(None),
            ..Default::default()
        };
        let nofill_hits = hits_in_sheet(&wb, 0, "", &opts_nofill, SearchOrder::RowMajor);
        assert_eq!(
            nofill_hits,
            vec![
                Hit { sheet: 0, row: 0, col: 0 },
                Hit { sheet: 0, row: 4, col: 0 },
            ]
        );
        assert!(!cell_matches(&wb, 0, 10, 10, "", &opts_nofill));

        // 5. Sheet with ZERO cell values and ONLY a styled blank cell still finds it by fill!
        wb.sheets.push(crate::model::Sheet::new("BlanksOnly"));
        wb.sheets[1].set_style(7, 3, yellow_sid);
        let blank_sheet_hits = hits_in_sheet(&wb, 1, "", &opts_fill, SearchOrder::RowMajor);
        assert_eq!(blank_sheet_hits, vec![Hit { sheet: 1, row: 7, col: 3 }]);
        assert!(cell_matches(&wb, 1, 7, 3, "", &opts_fill));
    }

    #[test]
    fn replace_with_opts_wildcards_unicode_cjk_and_escapes() {
        let wc_ci = SearchOpts {
            use_wildcards: true,
            ..Default::default()
        };
        let wc_cs = SearchOpts {
            use_wildcards: true,
            match_case: true,
            ..Default::default()
        };
        let wc_whole = SearchOpts {
            use_wildcards: true,
            whole_cell: true,
            ..Default::default()
        };

        // 1. `*` / `**` replaces once without infinite loop
        assert_eq!(replace_with_opts("hello", "*", "X", &wc_ci), "X");
        assert_eq!(replace_with_opts("hello", "**", "X", &wc_ci), "X");
        assert_eq!(replace_with_opts("", "*", "X", &wc_ci), "X");

        // 2. Partial wildcard spans & non-overlapping leftmost replacement
        assert_eq!(replace_with_opts("CE2868-A", "CE*", "NEW", &wc_ci), "NEW");
        assert_eq!(replace_with_opts("foo_bar_baz", "*bar", "X", &wc_ci), "X_baz");
        assert_eq!(replace_with_opts("foo bar FOO baz", "f??", "Z", &wc_ci), "Z bar Z baz");
        assert_eq!(replace_with_opts("foo bar FOO baz", "f??", "Z", &wc_cs), "Z bar FOO baz");
        assert_eq!(replace_with_opts("hello", "z*", "X", &wc_ci), "hello");

        // 3. CJK and tilde escapes (`~*`, `~?`, `~~`)
        assert_eq!(replace_with_opts("项目甲，项目乙", "项目?", "合同", &wc_ci), "合同，合同");
        assert_eq!(replace_with_opts("价格*100元", "~*100", "×200", &wc_ci), "价格×200元");
        assert_eq!(replace_with_opts("为什么?", "~?", "!", &wc_ci), "为什么!");
        assert_eq!(replace_with_opts("a~b~c", "~~", "-", &wc_ci), "a-b-c");
        assert_eq!(replace_with_opts("*a *b", "~*?", "X", &wc_ci), "X X");

        // 4. Whole-cell mode (wildcard & non-wildcard)
        assert_eq!(replace_with_opts("华东研发中心", "华东*中心", "上海总部", &wc_whole), "上海总部");
        assert_eq!(replace_with_opts("华南研发中心", "华东*中心", "上海总部", &wc_whole), "华南研发中心");
        let exact_whole = SearchOpts { whole_cell: true, match_case: false, ..Default::default() };
        assert_eq!(replace_with_opts("ABC", "abc", "DEF", &exact_whole), "DEF");
        assert_eq!(replace_with_opts("ABCD", "abc", "DEF", &exact_whole), "ABCD");

        // 5. Non-wildcard delegation
        let plain = SearchOpts::default();
        assert_eq!(replace_with_opts("a*b A*B", "a*b", "X", &plain), "X X");

        // 6. Unicode case-folding char-boundary safety (Turkish İ, Greek Σ, Emoji) & no ReDoS
        assert_eq!(replace_with_opts("İSTANBUL", "i*b?l", "CITY", &wc_ci), "CITY");
        assert_eq!(replace_with_opts("İabc", "i?", "X", &wc_ci), "Xabc");
        let _ = replace_with_opts("aİb", "?i", "X", &wc_ci); // must never panic on mid-char fold
        assert_eq!(replace_with_opts("ΟΔΥΣΣΕΥΣ", "*ΕΥΣ", "GREEK", &wc_ci), "GREEK");
        assert_eq!(replace_with_opts("ΟΔΥΣΣΕΥΣ", "*Σ", "GREEK", &wc_ci), "GREEKΕΥΣ");
        assert_eq!(replace_with_opts("🚀A🎯B", "🚀?", "X", &wc_ci), "X🎯B");
        assert_eq!(
            replace_with_opts("aaaaaaaaaaaaaaaaaaaaaaaaa", "a*a*a*a*a*a*b", "X", &wc_ci),
            "aaaaaaaaaaaaaaaaaaaaaaaaa"
        );
    }

    #[test]
    fn compiled_search_matches_cell_and_scoped_hits_agree_across_modes_and_scopes() {
        use crate::formula::ErrKind;
        use crate::model::{CellRef, DateSystem, Sheet};
        use crate::notes::{Note, ThreadEntry, ThreadedComment};
        use std::collections::BTreeSet;

        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Sheet2"));

        let yellow = [255u8, 250, 160];
        let red = [210u8, 30, 30];
        let yellow_sid = wb.styles.intern(crate::style::CellStyle {
            fill: Some(yellow),
            ..Default::default()
        });
        let yellow_red_bold_sid = wb.styles.intern(crate::style::CellStyle {
            fill: Some(yellow),
            color: red,
            bold: true,
            ..Default::default()
        });
        let pct_sid = wb.styles.intern(crate::style::CellStyle {
            format: "0.00%".into(),
            bold: true,
            ..Default::default()
        });
        let date_sid = wb.styles.intern(crate::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let custom_text_sid = wb.styles.intern(crate::style::CellStyle {
            format: "0;-0;0;\"PRE-\"@".into(),
            ..Default::default()
        });

        // Sheet 0 data (rows 0..10, cols 0..4)
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Alpha-CE2868".into()), formula: None });
            sh.set_style(0, 0, yellow_red_bold_sid);
            sh.set(1, 1, Cell { value: Value::Text("alpha-ce2869".into()), formula: None });
            sh.set_style(1, 1, yellow_sid);
            sh.set(2, 2, Cell { value: Value::Text("CE*literal".into()), formula: None });
            sh.set(3, 0, Cell { value: Value::Number(0.5), formula: None });
            sh.set_style(3, 0, pct_sid);
            sh.set(4, 1, Cell { value: Value::Number(50.0), formula: Some("=SUM(A1:A2)".into()) });
            sh.set_style(4, 1, yellow_red_bold_sid);
            sh.set(5, 2, Cell { value: Value::Bool(true), formula: None });
            sh.set(6, 0, Cell { value: Value::Error(ErrKind::Div0), formula: None });
            sh.set(6, 3, Cell { value: Value::Text("TAG".into()), formula: None });
            sh.set_style(6, 3, custom_text_sid);
            sh.set(7, 1, Cell { value: Value::Number(1.0), formula: None });
            sh.set_style(7, 1, date_sid);
            // Explicit styled blank at (8, 0)
            sh.set_style(8, 0, yellow_sid);
            // Row style on row 9: non-empty cell at (9, 1) inherits yellow fill,
            // while blank (9, 2) must NOT be treated as an explicit styled blank.
            sh.row_styles.insert(9, yellow_sid);
            sh.set(9, 1, Cell { value: Value::Text("RowStyled-CE2860".into()), formula: None });

            // Hidden rows: row 1 (filter) & row 5 (user)
            sh.hidden_rows.insert(1);
            sh.hidden_rows_user.insert(5);

            // Traditional note & threaded comment (with summary note)
            sh.notes.insert(
                CellRef::new(0, 0),
                Note { r: 0, c: 0, author: "张审核".into(), text: "复核CE2868".into() },
            );
            sh.notes.insert(
                CellRef::new(1, 1),
                Note { r: 1, c: 1, author: "张审核".into(), text: "隐藏行CE2869".into() },
            );
            let tc = ThreadedComment {
                r: 4,
                c: 1,
                resolved: false,
                entries: vec![ThreadEntry {
                    id: "t1".into(),
                    author: "王复核".into(),
                    timestamp: String::new(),
                    text: "已核对SUM公式".into(),
                }],
            };
            sh.notes.insert(CellRef::new(4, 1), tc.summary_note());
            sh.threads.insert(CellRef::new(4, 1), tc);
        }

        // Sheet 1 data (cross-sheet)
        {
            let sh = &mut wb.sheets[1];
            sh.set(0, 0, Cell { value: Value::Text("Sheet2-CE2868".into()), formula: None });
            sh.set_style(0, 0, yellow_red_bold_sid);
            sh.set(2, 2, Cell { value: Value::Number(0.5), formula: Some("=SUM(B1:B3)".into()) });
            sh.set_style(2, 2, pct_sid);
            sh.set_style(3, 1, yellow_sid); // styled blank on sheet 1
            sh.notes.insert(
                CellRef::new(0, 0),
                Note { r: 0, c: 0, author: "王复核".into(), text: "跨表批注".into() },
            );
        }

        let overlapping_reversed_rects: &[(u32, u32, u32, u32)] = &[(4, 2, 0, 0), (2, 1, 8, 3)];
        let scopes: &[(Option<usize>, &[(u32, u32, u32, u32)])] = &[
            (None, &[]),
            (Some(0), &[]),
            (Some(1), &[]),
            (Some(0), overlapping_reversed_rects),
        ];

        let queries: &[(&str, SearchOpts)] = &[
            ("ce286", SearchOpts::default()),
            ("CE286", SearchOpts { match_case: true, ..Default::default() }),
            ("alpha-ce2868", SearchOpts { whole_cell: true, ..Default::default() }),
            ("ce286?", SearchOpts { use_wildcards: true, skip_hidden: true, ..Default::default() }),
            ("ce~*literal", SearchOpts { use_wildcards: true, whole_cell: true, ..Default::default() }),
            ("50.00%", SearchOpts { match_bold: Some(true), ..Default::default() }),
            ("PRE-TAG", SearchOpts::default()),
            ("SUM", SearchOpts { in_formula: true, ..Default::default() }),
            ("SUM", SearchOpts { in_formula: true, match_fill: Some(Some(yellow)), ..Default::default() }),
            ("CE286?", SearchOpts { in_comments: true, use_wildcards: true, skip_hidden: true, ..Default::default() }),
            ("王复核", SearchOpts { in_comments: true, match_bold: Some(true), ..Default::default() }),
            ("", SearchOpts { match_fill: Some(Some(yellow)), skip_hidden: true, ..Default::default() }),
            ("", SearchOpts { match_fill: Some(None), skip_hidden: true, ..Default::default() }),
            ("", SearchOpts { match_font_color: Some(red), match_bold: Some(true), ..Default::default() }),
            ("", SearchOpts { match_fill: Some(Some(yellow)), in_formula: true, ..Default::default() }),
            ("", SearchOpts { match_fill: Some(Some(yellow)), in_comments: true, ..Default::default() }),
        ];

        let cancel = AtomicBool::new(false);
        for (needle, opts) in queries {
            for &(scope_sheet, scope_rects) in scopes {
                let compiled = CompiledSearch::new(&wb, scope_sheet, scope_rects, needle, opts);
                let light = CompiledSearch::without_style_cache(scope_sheet, scope_rects, needle, opts);
                assert_eq!(compiled.is_replaceable(), !needle.is_empty());

                let hits_row = compiled.all_hits(&wb, SearchOrder::RowMajor);
                let hits_col = compiled.all_hits(&wb, SearchOrder::ColumnMajor);
                let hits_fn = scoped_hits(&wb, scope_sheet, scope_rects, needle, opts, SearchOrder::RowMajor, &cancel);
                assert_eq!(hits_row, hits_fn, "CompiledSearch::all_hits 必须与 scoped_hits 一致");

                let set_row: BTreeSet<Hit> = hits_row.iter().copied().collect();
                let set_col: BTreeSet<Hit> = hits_col.iter().copied().collect();
                assert_eq!(set_row.len(), hits_row.len(), "结果不得包含重复命中");
                assert_eq!(set_row, set_col, "按行与按列查找命中集合必须完全一致");

                for si in 0..wb.sheets.len() {
                    for r in 0..10u32 {
                        for c in 0..4u32 {
                            let expected = set_row.contains(&Hit { sheet: si, row: r, col: c });
                            let got_compiled = compiled.matches_cell(&wb, si, r, c);
                            let got_light = light.matches_cell(&wb, si, r, c);
                            assert_eq!(
                                got_compiled, expected,
                                "CompiledSearch::matches_cell 与 scoped_hits 不一致: needle={needle:?} opts={opts:?} scope=({scope_sheet:?}, {scope_rects:?}) at ({si},{r},{c})"
                            );
                            assert_eq!(
                                got_light, expected,
                                "without_style_cache::matches_cell 与 scoped_hits 不一致: needle={needle:?} opts={opts:?} at ({si},{r},{c})"
                            );
                            if scope_sheet.is_none() && scope_rects.is_empty() {
                                assert_eq!(
                                    cell_matches(&wb, si, r, c, needle, opts),
                                    expected,
                                    "cell_matches 与 scoped_hits 不一致: needle={needle:?} opts={opts:?} at ({si},{r},{c})"
                                );
                            }
                        }
                    }
                }
            }
        }

        // Verify 1904 date system consistency across CompiledSearch::all_hits, matches_cell and cell_matches
        wb.date_system = DateSystem::D1904;
        let date_opts = SearchOpts::default();
        let compiled_date = CompiledSearch::new(&wb, Some(0), &[], "1904-01-02", &date_opts);
        assert_eq!(compiled_date.all_hits(&wb, SearchOrder::RowMajor), vec![Hit { sheet: 0, row: 7, col: 1 }]);
        assert!(compiled_date.matches_cell(&wb, 0, 7, 1));
        assert!(cell_matches(&wb, 0, 7, 1, "1904-01-02", &date_opts));
    }

    #[test]
    fn compiled_search_and_cell_matches_avoid_style_cache_rebuild_on_3000_styles() {
        let mut wb = Workbook::new_blank();
        let mut target_sid = 0u16;
        for i in 1..=3_000u32 {
            let sid = wb.styles.intern(crate::style::CellStyle {
                fill: Some([((i >> 8) & 0xFF) as u8, (i & 0xFF) as u8, ((i * 7) & 0xFF) as u8]),
                bold: i == 3_000,
                ..Default::default()
            });
            if i == 3_000 {
                target_sid = sid;
            }
        }
        assert!(wb.styles.len() >= 3_001);
        let target_fill = wb.styles.get(target_sid).fill;

        for r in 0..1_500u32 {
            let is_hit = r % 150 == 0;
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Text(if r % 30 == 0 { "TARGET-ITEM".into() } else { "other".into() }),
                    formula: None,
                },
            );
            wb.sheets[0].set_style(r, 0, if is_hit { target_sid } else { ((r % 2_900) + 1) as u16 });
            wb.sheets[0].set(
                r,
                1,
                Cell {
                    value: Value::Number(r as f64),
                    formula: (r % 500 == 0).then(|| "=SUM(A1:A5)".into()),
                },
            );
        }

        let opts = SearchOpts {
            match_fill: Some(target_fill),
            match_bold: Some(true),
            ..Default::default()
        };

        // 1. CompiledSearch::new builds StyleSearchCache ONCE and reuses it across 3,000 matches_cell + all_hits
        STYLE_CACHE_BUILD_COUNT.with(|c| c.set(0));
        let started = std::time::Instant::now();
        let compiled = CompiledSearch::new(&wb, Some(0), &[(0, 0, 1_499, 1)], "target", &opts);
        assert_eq!(STYLE_CACHE_BUILD_COUNT.with(|c| c.get()), 1);

        let mut per_cell_hits = Vec::new();
        for r in 0..1_500u32 {
            for c in 0..2u32 {
                if compiled.matches_cell(&wb, 0, r, c) {
                    per_cell_hits.push(Hit { sheet: 0, row: r, col: c });
                }
            }
        }
        let batch_hits = compiled.all_hits(&wb, SearchOrder::RowMajor);
        let compiled_elapsed = started.elapsed();
        assert_eq!(
            STYLE_CACHE_BUILD_COUNT.with(|c| c.get()),
            1,
            "复用 CompiledSearch 期间绝不能重复重建 StyleSearchCache"
        );
        assert_eq!(per_cell_hits, batch_hits);
        assert_eq!(batch_hits.len(), 10);

        // 2. Standalone cell_matches (1,500 calls) must build StyleSearchCache ZERO times
        STYLE_CACHE_BUILD_COUNT.with(|c| c.set(0));
        let started_single = std::time::Instant::now();
        let mut standalone_hits = Vec::new();
        for r in 0..1_500u32 {
            if cell_matches(&wb, 0, r, 0, "target", &opts) {
                standalone_hits.push(Hit { sheet: 0, row: r, col: 0 });
            }
        }
        let single_elapsed = started_single.elapsed();
        assert_eq!(
            STYLE_CACHE_BUILD_COUNT.with(|c| c.get()),
            0,
            "单格 cell_matches 不得反复扫描全表构建 StyleSearchCache"
        );
        assert_eq!(standalone_hits, batch_hits);

        // 3. Unfiltered formula & comment modes skip StyleSearchCache::build completely
        STYLE_CACHE_BUILD_COUNT.with(|c| c.set(0));
        let f_compiled = CompiledSearch::new(
            &wb,
            Some(0),
            &[],
            "SUM",
            &SearchOpts { in_formula: true, ..Default::default() },
        );
        assert_eq!(f_compiled.all_hits(&wb, SearchOrder::RowMajor).len(), 3);
        let c_compiled = CompiledSearch::new(
            &wb,
            Some(0),
            &[],
            "note",
            &SearchOpts { in_comments: true, ..Default::default() },
        );
        assert!(c_compiled.all_hits(&wb, SearchOrder::RowMajor).is_empty());
        assert_eq!(STYLE_CACHE_BUILD_COUNT.with(|c| c.get()), 0);

        let budget = if cfg!(debug_assertions) {
            std::time::Duration::from_secs(10)
        } else {
            std::time::Duration::from_secs(1)
        };
        assert!(
            compiled_elapsed < budget && single_elapsed < budget,
            "3000 样式表查询不应退化: compiled={compiled_elapsed:?}, single={single_elapsed:?}, budget={budget:?}"
        );
    }

    /// Reference implementation of the previous O(L²·M) NFA DP wildcard replacer,
    /// kept solely in tests to prove 100% behavioral equivalence of the O(L·M) `CompiledReplace`.
    fn reference_replace_with_opts_dp(
        text: &str,
        needle: &str,
        with: &str,
        opts: &SearchOpts,
    ) -> String {
        if needle.is_empty() {
            return text.to_owned();
        }
        let has_wild_syntax = opts.use_wildcards
            && (needle.contains('*') || needle.contains('?') || needle.contains('~'));
        if opts.whole_cell {
            let matched = if has_wild_syntax {
                CompiledWildcard::compile(needle, opts.match_case, true).matches(text)
            } else if opts.match_case {
                text == needle
            } else if text.is_ascii() && needle.is_ascii() {
                text.eq_ignore_ascii_case(needle)
            } else {
                text.to_lowercase() == needle.to_lowercase()
            };
            return if matched {
                with.to_owned()
            } else {
                text.to_owned()
            };
        }
        if !has_wild_syntax {
            return replace_in_text(text, needle, with, opts.match_case);
        }
        let toks = parse_wild_toks_unanchored(needle, opts.match_case);
        if toks.is_empty() {
            return text.to_owned();
        }
        if toks.len() == 1 && matches!(toks[0], WildTok::Star) {
            return with.to_owned();
        }
        if toks.iter().all(|t| matches!(t, WildTok::Lit(_))) {
            let mut lit = String::with_capacity(needle.len());
            let mut it = needle.chars();
            while let Some(ch) = it.next() {
                if ch == '~' {
                    lit.push(it.next().unwrap_or('~'));
                } else {
                    lit.push(ch);
                }
            }
            return replace_in_text(text, &lit, with, opts.match_case);
        }

        let mut chars = Vec::new();
        let mut orig_spans = Vec::new();
        let mut lower_buf = String::new();
        fill_folded_chars_into(text, opts.match_case, &mut chars, &mut orig_spans, &mut lower_buf);

        let close_stars = |states: &mut [bool]| {
            for p in 0..toks.len() {
                if states[p] && matches!(toks[p], WildTok::Star) {
                    states[p + 1] = true;
                }
            }
        };
        let n = chars.len();
        let m = toks.len();
        let mut cur = vec![false; m + 1];
        let mut next = vec![false; m + 1];
        let mut out = String::new();
        let mut copied = 0usize;
        let mut pos = 0usize;
        let mut matched_any = false;
        while pos < n {
            if pos > 0 && orig_spans[pos].0 == orig_spans[pos - 1].0 {
                pos += 1;
                continue;
            }
            cur.fill(false);
            cur[0] = true;
            close_stars(&mut cur);
            let mut best_end = None;
            for i in pos..n {
                next.fill(false);
                let mut any = false;
                let ch = chars[i];
                for p in 0..m {
                    if !cur[p] {
                        continue;
                    }
                    match toks[p] {
                        WildTok::Star => {
                            next[p] = true;
                            any = true;
                        }
                        WildTok::Any => {
                            next[p + 1] = true;
                            any = true;
                        }
                        WildTok::Lit(c) if c == ch => {
                            next[p + 1] = true;
                            any = true;
                        }
                        _ => {}
                    }
                }
                if !any {
                    break;
                }
                close_stars(&mut next);
                cur.copy_from_slice(&next);
                if cur[m] {
                    let end = i + 1;
                    if end == n || orig_spans[end - 1].0 != orig_spans[end].0 {
                        best_end = Some(end);
                    }
                }
            }
            if let Some(end) = best_end {
                if !matched_any {
                    out.reserve(text.len() + with.len());
                    matched_any = true;
                }
                let start_byte = orig_spans[pos].0;
                let end_byte = orig_spans[end - 1].1;
                out.push_str(&text[copied..start_byte]);
                out.push_str(with);
                copied = end_byte;
                pos = end;
            } else {
                pos += 1;
            }
        }
        if !matched_any {
            return text.to_owned();
        }
        out.push_str(&text[copied..]);
        out
    }

    #[test]
    fn compiled_wildcard_replace_matches_dp_exhaustively_and_avoids_quadratic_blowup() {
        let patterns = [
            "", "*", "**", "***", "?", "??", "*?", "?*", "*a", "a*", "*a*",
            "a*b", "*a*b*", "a*b*c", "a*a*b", "a?b", "a?*?b", "a?*", "?*a",
            "~*", "~?", "~~", "~", "a~", "~*?", "~~*", "*~~", "i?", "?i",
            "a*i", "\u{0307}*a", "*Σ", "*ΕΥΣ", "项目?", "华东*中心", "🚀?",
            "a*a*a*a*a*b",
        ];
        let texts = [
            "", "a", "aa", "aaa", "aaaa", "ab", "baab", "ab ab", "aAbBaA",
            "foo_bar_baz", "*a *b", "a~b~c", "价格*100元", "为什么?",
            "项目甲，项目乙", "华东研发中心", "İSTANBUL", "İabc", "aİb",
            "aİ", "İ", "İa", "ΟΔΥΣΣΕΥΣ", "🚀A🎯B",
        ];
        let mut scratch = ReplaceScratch::default();
        for &match_case in &[false, true] {
            for &whole_cell in &[false, true] {
                for &use_wildcards in &[false, true] {
                    let opts = SearchOpts {
                        match_case,
                        whole_cell,
                        use_wildcards,
                        ..Default::default()
                    };
                    for &pat in &patterns {
                        let compiled = CompiledReplace::new(pat, "[R]", &opts);
                        for &txt in &texts {
                            let expected = reference_replace_with_opts_dp(txt, pat, "[R]", &opts);
                            let actual_scratch = compiled.replace_with_scratch(txt, &mut scratch);
                            let actual_direct = replace_with_opts(txt, pat, "[R]", &opts);
                            assert_eq!(
                                actual_scratch, expected,
                                "mismatch (scratch): pat={pat:?} txt={txt:?} opts={opts:?}"
                            );
                            assert_eq!(
                                actual_direct, expected,
                                "mismatch (direct): pat={pat:?} txt={txt:?} opts={opts:?}"
                            );
                        }
                    }
                }
            }
        }

        // Deterministic pseudo-random fuzzing across ASCII + tricky Unicode (`İ`, `Σ`) + escapes.
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_u64 = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            seed
        };
        let txt_alpha = ['a', 'A', 'b', 'B', 'c', '*', '?', '~', 'İ', 'Σ', '中'];
        let pat_alpha = ['a', 'A', 'b', '*', '*', '?', '~', 'i', 'Σ', '中'];
        for case_i in 0..400usize {
            let match_case = (case_i & 1) != 0;
            let whole_cell = (case_i & 2) != 0;
            let opts = SearchOpts {
                match_case,
                whole_cell,
                use_wildcards: true,
                ..Default::default()
            };
            let plen = (next_u64() % 8) as usize;
            let mut pat = String::new();
            for _ in 0..plen {
                let idx = (next_u64() as usize) % pat_alpha.len();
                pat.push(pat_alpha[idx]);
            }
            let compiled = CompiledReplace::new(&pat, "<X>", &opts);
            for _ in 0..5 {
                let tlen = (next_u64() % 18) as usize;
                let mut txt = String::new();
                for _ in 0..tlen {
                    let idx = (next_u64() as usize) % txt_alpha.len();
                    txt.push(txt_alpha[idx]);
                }
                let expected = reference_replace_with_opts_dp(&txt, &pat, "<X>", &opts);
                let actual = compiled.replace_with_scratch(&txt, &mut scratch);
                assert_eq!(
                    actual, expected,
                    "fuzz case {case_i}: pat={pat:?} txt={txt:?} match_case={match_case} whole_cell={whole_cell}"
                );
            }
        }

        // Anti-O(L²·M) regression on 60,000-char adversarial input (would stall under DP).
        let long_a = "a".repeat(60_000);
        let wc_ci = SearchOpts {
            use_wildcards: true,
            ..Default::default()
        };
        let started = std::time::Instant::now();
        for pat in ["a*a*a*a*a*a*b", "*b", "a*b", "a*a*a*a*a*a*a"] {
            let compiled = CompiledReplace::new(pat, "X", &wc_ci);
            let res = compiled.replace_with_scratch(&long_a, &mut scratch);
            if pat.ends_with('b') {
                assert_eq!(res.len(), long_a.len());
            } else {
                assert_eq!(res, "X");
            }
        }
        let elapsed = started.elapsed();
        let budget = if cfg!(debug_assertions) {
            std::time::Duration::from_secs(2)
        } else {
            std::time::Duration::from_millis(200)
        };
        assert!(
            elapsed < budget,
            "60k-char wildcard replacement must be O(L·M), took {elapsed:?} (budget {budget:?})"
        );
    }

    #[test]
    fn h9_search_in_formula_skips_hidden_formulas_on_protected_sheet() {
        let mut wb = Workbook::new_blank();
        let hidden_bold = wb.styles.intern(crate::style::CellStyle {
            hidden: true,
            bold: true,
            ..Default::default()
        });
        let visible_bold = wb.styles.intern(crate::style::CellStyle {
            hidden: false,
            bold: true,
            ..Default::default()
        });
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Number(6.0), formula: None });
            sh.set(
                0,
                1,
                Cell {
                    value: Value::Number(1005.0),
                    formula: Some("=SECRET_TAG+999".into()),
                },
            );
            sh.set_style(0, 1, hidden_bold);
            sh.set(
                1,
                1,
                Cell {
                    value: Value::Number(1005.0),
                    formula: Some("=SECRET_TAG+999".into()),
                },
            );
            sh.set_style(1, 1, visible_bold);
            sh.protection = Some(crate::protection::SheetProtection::default());
        }

        // 1. Formula search skips hidden formula on protected sheet (both fast & format-filtered paths)
        let cancel = AtomicBool::new(false);
        let f_opts = SearchOpts {
            in_formula: true,
            ..Default::default()
        };
        let cs = CompiledSearch::new(&wb, Some(0), &[], "SECRET_TAG", &f_opts);
        let hits = cs.scoped_hits(&wb, SearchOrder::RowMajor, &cancel);
        assert_eq!(hits, vec![Hit { sheet: 0, row: 1, col: 1 }]);
        assert!(!cs.matches_cell(&wb, 0, 0, 1));
        assert!(cs.matches_cell(&wb, 0, 1, 1));

        let mut fmt_opts = f_opts.clone();
        fmt_opts.match_bold = Some(true);
        let cs_fmt = CompiledSearch::new(&wb, Some(0), &[], "SECRET_TAG", &fmt_opts);
        let fmt_hits = cs_fmt.scoped_hits(&wb, SearchOrder::RowMajor, &cancel);
        assert_eq!(fmt_hits, vec![Hit { sheet: 0, row: 1, col: 1 }]);

        // 2. Value search still matches cached value on hidden-formula cells
        let v_opts = SearchOpts {
            in_formula: false,
            ..Default::default()
        };
        let v_hits = CompiledSearch::new(&wb, Some(0), &[], "1005", &v_opts).scoped_hits(
            &wb,
            SearchOrder::RowMajor,
            &cancel,
        );
        assert_eq!(v_hits.len(), 2);

        // 3. Unprotecting restores formula search hits on B1
        wb.sheets[0].protection = None;
        let unprotected_hits = cs.scoped_hits(&wb, SearchOrder::RowMajor, &cancel);
        assert_eq!(unprotected_hits.len(), 2);
    }
}
