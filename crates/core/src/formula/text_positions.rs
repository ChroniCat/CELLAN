use crate::model::CellText;
use std::sync::Arc;

/// Position units for LEN, MID, REPLACE, FIND and SEARCH in this workbook.
pub(super) struct TextPositions {
    utf16: bool,
}

impl TextPositions {
    pub fn new(version: u32) -> Self {
        Self { utf16: version < 2 }
    }

    pub fn len(&self, text: &CellText) -> usize {
        if text.is_ascii() {
            return text.len();
        }
        if let Some(units) = text.unpaired_units() {
            return if self.utf16 {
                units.len()
            } else {
                char::decode_utf16(units.iter().copied()).count()
            };
        }
        if self.utf16 {
            text.encode_utf16().count()
        } else {
            text.chars().count()
        }
    }

    fn units(&self, text: &CellText) -> Vec<u32> {
        if self.utf16 {
            if let Some(units) = text.unpaired_units() {
                return units.iter().copied().map(u32::from).collect();
            }
            return text.encode_utf16().map(u32::from).collect();
        }
        if let Some(units) = text.unpaired_units() {
            return char::decode_utf16(units.iter().copied())
                .map(|unit| match unit {
                    Ok(c) => c as u32,
                    Err(e) => u32::from(e.unpaired_surrogate()),
                })
                .collect();
        }
        text.chars().map(u32::from).collect()
    }

    pub fn mid(&self, text: &CellText, offset: usize, count: usize) -> CellText {
        if count == 0 {
            return CellText::default();
        }
        if text.is_ascii() {
            let s: &str = text.as_ref();
            let start = offset.min(s.len());
            let end = start.saturating_add(count).min(s.len());
            return slice_cell_text(text, start, end);
        }
        if text.unpaired_units().is_none()
            && let Some((start, end)) =
                utf8_position_byte_range(text.as_ref(), self.utf16, offset, count)
        {
            return slice_cell_text(text, start, end);
        }
        let units = self.units(text);
        let start = offset.min(units.len());
        let end = start.saturating_add(count).min(units.len());
        from_units(&units[start..end])
    }

    pub fn replace(
        &self,
        text: &CellText,
        offset: usize,
        count: usize,
        new: &CellText,
    ) -> CellText {
        if text.is_ascii() && new.is_ascii() {
            let s: &str = text.as_ref();
            let start = offset.min(s.len());
            let end = start.saturating_add(count).min(s.len());
            return join_replace(text, start, end, new);
        }
        if text.unpaired_units().is_none()
            && new.unpaired_units().is_none()
            && let Some((start, end)) =
                utf8_position_byte_range(text.as_ref(), self.utf16, offset, count)
        {
            return join_replace(text, start, end, new);
        }
        let mut units = self.units(text);
        let start = offset.min(units.len());
        let end = start.saturating_add(count).min(units.len());
        units.splice(start..end, self.units(new));
        from_units(&units)
    }

    /// UTF-16 length of `replace(text, offset, count, new)` without building it.
    pub fn replace_utf16_len(
        &self,
        text: &CellText,
        offset: usize,
        count: usize,
        new: &CellText,
    ) -> usize {
        let total = text.utf16_len();
        let removed = if self.utf16 || text.is_ascii() {
            let start = offset.min(total);
            start.saturating_add(count).min(total) - start
        } else if let Some(units) = text.unpaired_units() {
            // Same per-position units as `units`/`from_units`: a lone surrogate is one unit.
            char::decode_utf16(units.iter().copied())
                .skip(offset)
                .take(count)
                .map(|u| u.map_or(1, char::len_utf16))
                .sum()
        } else {
            text.chars().skip(offset).take(count).map(char::len_utf16).sum()
        };
        (total - removed).saturating_add(new.utf16_len())
    }

    pub fn find(
        &self,
        text: &CellText,
        pattern: &CellText,
        offset: usize,
        wildcard: bool,
    ) -> Option<usize> {
        if text.is_ascii() && pattern.is_ascii() {
            if !wildcard {
                return text
                    .get(offset..)?
                    .find(pattern.as_ref())
                    .map(|pos| offset + pos);
            }
            let hay = text.as_bytes().get(offset..)?;
            if hay.is_empty() {
                return None;
            }
            let pat = pattern.as_bytes();
            let pos = if !has_wildcard_bytes(pat) {
                ascii_case_find(hay, pat)?
            } else {
                ascii_wildcard_position(hay, pat)?
            };
            return Some(offset + pos);
        }
        if text.unpaired_units().is_none() && pattern.unpaired_units().is_none() {
            if !wildcard {
                return unicode_literal_find(text.as_ref(), pattern.as_ref(), offset, self.utf16);
            }
            if !has_wildcard_bytes(pattern.as_bytes()) {
                if pattern.is_empty() {
                    return (offset < self.len(text)).then_some(offset);
                }
                if !self.utf16 || !pattern.chars().any(|c| c.len_utf16() > 1) {
                    return unicode_case_find(text.as_ref(), pattern.as_ref(), offset, self.utf16);
                }
            }
        }
        let units = self.units(text);
        let hay = units.get(offset..)?;
        let pat = self.units(pattern);
        let pos = if wildcard {
            if hay.is_empty() {
                return None;
            }
            if !pat.iter().any(|&u| matches!(u, 42 | 63 | 126)) {
                units_case_find(hay, &pat)?
            } else {
                wildcard_position(hay, &pat)?
            }
        } else if pat.is_empty() {
            0
        } else {
            hay.windows(pat.len()).position(|window| window == pat)?
        };
        Some(offset + pos)
    }
}

#[inline]
pub(super) fn slice_cell_text(text: &CellText, start: usize, end: usize) -> CellText {
    if start == end {
        return CellText::default();
    }
    let s: &str = text.as_ref();
    if start == 0 && end == s.len() {
        return CellText::from(Arc::clone(text));
    }
    CellText::from_interned(&s[start..end])
}

#[inline]
pub(super) fn join_replace(text: &CellText, start: usize, end: usize, new: &CellText) -> CellText {
    let s: &str = text.as_ref();
    let rep: &str = new.as_ref();
    if start == end && rep.is_empty() {
        return if s.is_empty() {
            CellText::default()
        } else {
            CellText::from(Arc::clone(text))
        };
    }
    if start == 0 && end == s.len() {
        return if rep.is_empty() {
            CellText::default()
        } else {
            CellText::from(Arc::clone(new))
        };
    }
    let prefix = &s[..start];
    let suffix = &s[end..];
    let total = prefix.len() + rep.len() + suffix.len();
    if total <= 256 {
        let mut buf = [0u8; 256];
        buf[..prefix.len()].copy_from_slice(prefix.as_bytes());
        let mid_end = prefix.len() + rep.len();
        buf[prefix.len()..mid_end].copy_from_slice(rep.as_bytes());
        buf[mid_end..total].copy_from_slice(suffix.as_bytes());
        // All three inputs are valid UTF-8 slices.
        let joined = std::str::from_utf8(&buf[..total]).unwrap();
        CellText::from_interned(joined)
    } else {
        let mut out = String::with_capacity(total);
        out.push_str(prefix);
        out.push_str(rep);
        out.push_str(suffix);
        out.into()
    }
}

fn utf8_position_byte_range(
    s: &str,
    utf16: bool,
    offset: usize,
    count: usize,
) -> Option<(usize, usize)> {
    let target_end = offset.saturating_add(count);
    let mut pos = 0usize;
    let mut start_byte = (offset == 0).then_some(0);
    let mut end_byte = (target_end == 0).then_some(0);
    if let (Some(sb), Some(eb)) = (start_byte, end_byte) {
        return Some((sb, eb));
    }
    for (byte_idx, ch) in s.char_indices() {
        if start_byte.is_none() && pos == offset {
            start_byte = Some(byte_idx);
        }
        if end_byte.is_none() && pos == target_end {
            end_byte = Some(byte_idx);
            if let Some(sb) = start_byte {
                return Some((sb, byte_idx));
            }
        }
        pos += if utf16 { ch.len_utf16() } else { 1 };
        if start_byte.is_none() && pos > offset {
            return None;
        }
        if end_byte.is_none() && pos > target_end {
            return None;
        }
    }
    Some((start_byte.unwrap_or(s.len()), end_byte.unwrap_or(s.len())))
}

#[inline]
pub(super) fn has_wildcard_bytes(pat: &[u8]) -> bool {
    pat.iter().any(|&b| matches!(b, b'*' | b'?' | b'~'))
}

#[inline]
pub(super) fn ascii_case_find(hay: &[u8], pat: &[u8]) -> Option<usize> {
    if pat.is_empty() {
        return Some(0);
    }
    if pat.len() > hay.len() {
        return None;
    }
    let first_lo = pat[0].to_ascii_lowercase();
    let first_hi = pat[0].to_ascii_uppercase();
    let rest = &pat[1..];
    let limit = hay.len() - pat.len();
    for i in 0..=limit {
        let b = hay[i];
        if (b == first_lo || b == first_hi)
            && hay[i + 1..i + pat.len()].eq_ignore_ascii_case(rest)
        {
            return Some(i);
        }
    }
    None
}

fn ascii_wildcard_position(hay: &[u8], pat: &[u8]) -> Option<usize> {
    #[derive(Clone, Copy)]
    enum AsciiToken {
        Star,
        Any,
        Literal(u8),
    }

    fn match_tokens(hay: &[u8], tokens: &[AsciiToken]) -> Option<usize> {
        if tokens.is_empty() || matches!(tokens, [AsciiToken::Star]) {
            return Some(0);
        }
        for start in 0..=hay.len() {
            let (mut text, mut pattern) = (start, 0);
            let mut star = None;
            loop {
                #[cfg(test)]
                crate::capacity::expansion_cost::add("wildcard.transitions", 1);
                match tokens.get(pattern) {
                    None => return Some(start),
                    Some(AsciiToken::Star) => {
                        pattern += 1;
                        star = Some((text, pattern));
                        continue;
                    }
                    Some(AsciiToken::Any) if text < hay.len() => {
                        text += 1;
                        pattern += 1;
                        continue;
                    }
                    Some(AsciiToken::Literal(c))
                        if hay.get(text).is_some_and(|t| c.eq_ignore_ascii_case(t)) =>
                    {
                        text += 1;
                        pattern += 1;
                        continue;
                    }
                    _ => {}
                }
                let Some((star_start, after_star)) = star else {
                    break;
                };
                if star_start == hay.len() {
                    // The star already tried every possible suffix for any later start.
                    return None;
                }
                let next = star_start + 1;
                star = Some((next, after_star));
                text = next;
                pattern = after_star;
            }
        }
        None
    }

    if pat.len() <= 64 {
        let mut stack = [AsciiToken::Any; 64];
        let mut len = 0usize;
        let mut iter = pat.iter().copied();
        while let Some(b) = iter.next() {
            match b {
                b'*' => {
                    if len == 0 || !matches!(stack[len - 1], AsciiToken::Star) {
                        stack[len] = AsciiToken::Star;
                        len += 1;
                    }
                }
                b'?' => {
                    stack[len] = AsciiToken::Any;
                    len += 1;
                }
                b'~' => {
                    if let Some(escaped) = iter.next() {
                        stack[len] = AsciiToken::Literal(escaped);
                        len += 1;
                    }
                }
                _ => {
                    stack[len] = AsciiToken::Literal(b);
                    len += 1;
                }
            }
        }
        return match_tokens(hay, &stack[..len]);
    }

    let mut tokens = Vec::with_capacity(pat.len());
    let mut iter = pat.iter().copied();
    while let Some(b) = iter.next() {
        match b {
            b'*' => {
                if !matches!(tokens.last(), Some(AsciiToken::Star)) {
                    tokens.push(AsciiToken::Star);
                }
            }
            b'?' => tokens.push(AsciiToken::Any),
            b'~' => {
                if let Some(escaped) = iter.next() {
                    tokens.push(AsciiToken::Literal(escaped));
                }
            }
            _ => tokens.push(AsciiToken::Literal(b)),
        }
    }
    match_tokens(hay, &tokens)
}

fn unicode_literal_find(text: &str, pattern: &str, offset: usize, utf16: bool) -> Option<usize> {
    if pattern.is_empty() {
        let total = if utf16 {
            text.encode_utf16().count()
        } else {
            text.chars().count()
        };
        return (offset <= total).then_some(offset);
    }
    let mut pos = 0usize;
    let mut start_byte = None;
    for (byte_idx, ch) in text.char_indices() {
        if pos >= offset {
            start_byte = Some(byte_idx);
            break;
        }
        pos += if utf16 { ch.len_utf16() } else { 1 };
    }
    let start_byte = start_byte?;
    let rel_byte = text[start_byte..].find(pattern)?;
    let prefix = &text[start_byte..start_byte + rel_byte];
    let rel_pos = if utf16 {
        prefix.encode_utf16().count()
    } else {
        prefix.chars().count()
    };
    Some(pos + rel_pos)
}

fn unicode_case_find(text: &str, pattern: &str, offset: usize, utf16: bool) -> Option<usize> {
    let mut stack = [0u32; 32];
    let mut heap = Vec::new();
    let mut pat_len = 0usize;
    for ch in pattern.chars() {
        let u = u32::from(ch);
        if heap.is_empty() && pat_len < stack.len() {
            stack[pat_len] = u;
            pat_len += 1;
        } else {
            if heap.is_empty() {
                heap.reserve(stack.len() * 2);
                heap.extend_from_slice(&stack[..pat_len]);
            }
            heap.push(u);
        }
    }
    let pat: &[u32] = if heap.is_empty() {
        &stack[..pat_len]
    } else {
        &heap
    };
    if pat.is_empty() {
        return None;
    }

    let mut pos = 0usize;
    let mut start_byte = None;
    for (byte_idx, ch) in text.char_indices() {
        if pos >= offset {
            start_byte = Some(byte_idx);
            break;
        }
        pos += if utf16 { ch.len_utf16() } else { 1 };
    }
    let start_byte = start_byte?;
    let hay = &text[start_byte..];
    let pat0 = pat[0];
    let pat_rest = &pat[1..];
    #[cfg(windows)]
    let bmp_classes = bmp_case_classes();
    #[cfg(windows)]
    let pat0_class = if pat0 < 0x10000 {
        bmp_classes[pat0 as usize]
    } else {
        0
    };

    for (rel_byte, ch) in hay.char_indices() {
        let unit_len = if utf16 { ch.len_utf16() } else { 1 };
        if utf16 && unit_len == 2 {
            pos += 2;
            continue;
        }
        let code = u32::from(ch);
        let first_match = if code == pat0 {
            true
        } else if pat0 < 128 && code < 128 {
            (pat0 as u8).eq_ignore_ascii_case(&(code as u8))
        } else {
            #[cfg(windows)]
            {
                if pat0_class != 0 && code < 0x10000 {
                    bmp_classes[code as usize] == pat0_class
                } else {
                    search_case_equal(pat0, code)
                }
            }
            #[cfg(not(windows))]
            {
                search_case_equal(pat0, code)
            }
        };
        if first_match {
            if pat_rest.is_empty() {
                return Some(pos);
            }
            let mut iter = hay[rel_byte + ch.len_utf8()..].chars();
            let mut matched = true;
            for &p in pat_rest {
                let Some(tc) = iter.next() else {
                    return None;
                };
                if (utf16 && tc.len_utf16() == 2) || !search_case_equal(p, u32::from(tc)) {
                    matched = false;
                    break;
                }
            }
            if matched {
                return Some(pos);
            }
        }
        pos += unit_len;
    }
    None
}

fn units_case_find(hay: &[u32], pat: &[u32]) -> Option<usize> {
    if pat.is_empty() {
        return Some(0);
    }
    if pat.len() > hay.len() {
        return None;
    }
    let pat0 = pat[0];
    let pat_rest = &pat[1..];
    #[cfg(windows)]
    let bmp_classes = bmp_case_classes();
    #[cfg(windows)]
    let pat0_class = if pat0 < 0x10000 {
        bmp_classes[pat0 as usize]
    } else {
        0
    };

    let limit = hay.len() - pat.len();
    for i in 0..=limit {
        let first = hay[i];
        let first_ok = if first == pat0 {
            true
        } else if pat0 < 128 && first < 128 {
            (pat0 as u8).eq_ignore_ascii_case(&(first as u8))
        } else {
            #[cfg(windows)]
            {
                if pat0_class != 0 && first < 0x10000 {
                    bmp_classes[first as usize] == pat0_class
                } else {
                    search_case_equal(pat0, first)
                }
            }
            #[cfg(not(windows))]
            {
                search_case_equal(pat0, first)
            }
        };
        if first_ok
            && hay[i + 1..i + pat.len()]
                .iter()
                .zip(pat_rest.iter())
                .all(|(&h, &p)| search_case_equal(p, h))
        {
            return Some(i);
        }
    }
    None
}

fn from_units(units: &[u32]) -> CellText {
    let mut utf16 = Vec::with_capacity(units.len());
    for &unit in units {
        if let Ok(bmp) = u16::try_from(unit) {
            utf16.push(bmp);
        } else {
            utf16.extend_from_slice(char::from_u32(unit).unwrap().encode_utf16(&mut [0; 2]));
        }
    }
    CellText::from_utf16(utf16)
}

/// Exact Win32 `CompareStringEx(NULL, NORM_IGNORECASE)` equivalence class IDs
/// for all 65,536 BMP UTF-16 code units (128 KiB table, initialized lazily on
/// first non-ASCII `SEARCH`).
///
/// - Surrogates (`0xD800..=0xDFFF`) map to `0`.
/// - Every non-surrogate BMP code point maps to a non-zero class ID in
///   `1..=63488` such that `classes[a] == classes[b]` iff
///   `CompareStringEx(NULL, NORM_IGNORECASE, &[a], 1, &[b], 1, ...) == CSTR_EQUAL`.
///
/// Once initialized, all BMP comparisons in `SEARCH` execute zero Win32 FFI calls.
#[cfg(windows)]
fn bmp_case_classes() -> &'static [u16; 65536] {
    use std::sync::LazyLock;
    static TABLE: LazyLock<Box<[u16; 65536]>> = LazyLock::new(build_bmp_case_classes);
    &TABLE
}

#[cfg(windows)]
#[cold]
fn build_bmp_case_classes() -> Box<[u16; 65536]> {
    use std::cmp::Ordering;
    use windows_sys::Win32::Globalization::{
        CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN, CompareStringEx, NORM_IGNORECASE,
    };

    #[inline]
    fn cmp_bmp(a: u16, b: u16) -> i32 {
        unsafe {
            CompareStringEx(
                std::ptr::null(),
                NORM_IGNORECASE,
                &a,
                1,
                &b,
                1,
                std::ptr::null(),
                std::ptr::null(),
                0,
            )
        }
    }

    // Collect all 63,488 non-surrogate BMP code points.
    let mut chars = Vec::with_capacity(63_488);
    for u in 0u16..0xD800 {
        chars.push(u);
    }
    for u in 0xE000u16..=0xFFFF {
        chars.push(u);
    }

    // Sort by true Win32 CompareStringEx(NULL, NORM_IGNORECASE) order so every
    // equivalence class is a contiguous run.
    chars.sort_by(|&a, &b| match cmp_bmp(a, b) {
        CSTR_LESS_THAN => Ordering::Less,
        CSTR_GREATER_THAN => Ordering::Greater,
        _ => Ordering::Equal,
    });

    let mut table = vec![0u16; 65536].into_boxed_slice();
    let mut class_id: u16 = 0;
    let mut i = 0usize;
    while i < chars.len() {
        class_id += 1;
        let rep = chars[i];
        table[usize::from(rep)] = class_id;
        i += 1;
        while i < chars.len() && cmp_bmp(rep, chars[i]) == CSTR_EQUAL {
            table[usize::from(chars[i])] = class_id;
            i += 1;
        }
    }
    table
        .try_into()
        .expect("65536-element BMP case class table")
}

#[cfg(windows)]
#[inline]
fn compare_string_ex_ignore_case(a: char, b: char) -> bool {
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringEx, NORM_IGNORECASE};
    let (mut x, mut y) = ([0u16; 2], [0u16; 2]);
    let (x, y) = (a.encode_utf16(&mut x), b.encode_utf16(&mut y));
    unsafe {
        CompareStringEx(
            std::ptr::null(),
            NORM_IGNORECASE,
            x.as_ptr(),
            x.len() as i32,
            y.as_ptr(),
            y.len() as i32,
            std::ptr::null(),
            std::ptr::null(),
            0,
        ) == CSTR_EQUAL
    }
}

fn search_case_equal(left: u32, right: u32) -> bool {
    if left == right {
        return true;
    }
    if left < 128 && right < 128 {
        return (left as u8).eq_ignore_ascii_case(&(right as u8));
    }
    #[cfg(windows)]
    if left < 0x10000 && right < 0x10000 {
        let table = bmp_case_classes();
        let ca = table[left as usize];
        return ca != 0 && ca == table[right as usize];
    }
    let (Some(a), Some(b)) = (char::from_u32(left), char::from_u32(right)) else {
        return false; // Different unpaired UTF-16 units.
    };
    // Excel matches one workbook position at a time, using Windows' case
    // comparison. Thus final sigma matches sigma but dotted I does not match i.
    #[cfg(windows)]
    {
        compare_string_ex_ignore_case(a, b)
    }
    #[cfg(not(windows))]
    {
        a.to_lowercase().eq(b.to_lowercase())
    }
}

fn wildcard_position(hay: &[u32], pat: &[u32]) -> Option<usize> {
    #[derive(Clone, Copy)]
    enum Token {
        Star,
        Any,
        Literal(u32),
    }
    let mut tokens = Vec::with_capacity(pat.len());
    let mut pattern = pat.iter().copied();
    while let Some(unit) = pattern.next() {
        match char::from_u32(unit) {
            Some('*') => {
                if !matches!(tokens.last(), Some(Token::Star)) {
                    tokens.push(Token::Star);
                }
            }
            Some('?') => tokens.push(Token::Any),
            Some('~') => {
                if let Some(escaped) = pattern.next() {
                    tokens.push(Token::Literal(escaped));
                }
            }
            _ => tokens.push(Token::Literal(unit)),
        }
    }
    if tokens.is_empty() || matches!(tokens.as_slice(), [Token::Star]) {
        return Some(0);
    }

    for start in 0..=hay.len() {
        let (mut text, mut pattern) = (start, 0);
        let mut star = None;
        loop {
            #[cfg(test)]
            crate::capacity::expansion_cost::add("wildcard.transitions", 1);
            match tokens.get(pattern) {
                None => return Some(start),
                Some(Token::Star) => {
                    pattern += 1;
                    star = Some((text, pattern));
                    continue;
                }
                Some(Token::Any) if text < hay.len() => {
                    text += 1;
                    pattern += 1;
                    continue;
                }
                Some(Token::Literal(c))
                    if hay.get(text).is_some_and(|&t| search_case_equal(*c, t)) =>
                {
                    text += 1;
                    pattern += 1;
                    continue;
                }
                _ => {}
            }
            let Some((star_start, after_star)) = star else {
                break;
            };
            if star_start == hay.len() {
                // The star already tried every possible suffix for any later start.
                return None;
            }
            let next = star_start + 1;
            star = Some((next, after_star));
            text = next;
            pattern = after_star;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_bmp_case_table_matches_compare_string_ex_exhaustively() {
        use std::cmp::Ordering;
        use std::collections::BTreeMap;
        use windows_sys::Win32::Globalization::{
            CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN, CompareStringEx, NORM_IGNORECASE,
        };

        let cmp_win = |a: u16, b: u16| -> i32 {
            unsafe {
                CompareStringEx(
                    std::ptr::null(),
                    NORM_IGNORECASE,
                    &a,
                    1,
                    &b,
                    1,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                )
            }
        };

        let table = bmp_case_classes();

        // 1. Verify surrogates map to 0 and all 63,488 non-surrogate BMP chars map to non-zero IDs.
        let mut by_class: BTreeMap<u16, Vec<u16>> = BTreeMap::new();
        for u in 0u16..=u16::MAX {
            let id = table[usize::from(u)];
            if (0xD800..=0xDFFF).contains(&u) {
                assert_eq!(id, 0, "surrogate U+{u:04X} must map to class 0");
            } else {
                assert_ne!(id, 0, "BMP U+{u:04X} must map to non-zero class");
                by_class.entry(id).or_default().push(u);
            }
        }

        // 2. Verify EVERY class member matches its representative via real CompareStringEx,
        // and verify all pairs inside every non-trivial small class (transitivity check).
        let mut reps = Vec::with_capacity(by_class.len());
        let mut equal_members = 0usize;
        for members in by_class.values() {
            let rep = members[0];
            reps.push(rep);
            for &m in &members[1..] {
                equal_members += 1;
                assert_eq!(
                    cmp_win(rep, m),
                    CSTR_EQUAL,
                    "class member U+{rep:04X} vs U+{m:04X} must be CSTR_EQUAL"
                );
                if rep >= 128 || m >= 128 {
                    assert!(search_case_equal(u32::from(rep), u32::from(m)));
                    assert!(search_case_equal(u32::from(m), u32::from(rep)));
                }
            }
            if members.len() <= 32 {
                for &a in members {
                    for &b in members {
                        assert_eq!(cmp_win(a, b), CSTR_EQUAL);
                    }
                }
            }
        }

        // 3. Verify strict CompareStringEx total order across EVERY adjacent pair of classes.
        // Because class IDs were assigned in CompareStringEx order, adjacent representatives
        // must be strictly increasing (`CSTR_LESS_THAN`), proving zero cross-class false negatives
        // across all ~4 billion BMP pairs.
        for pair in reps.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            assert_eq!(
                cmp_win(a, b),
                CSTR_LESS_THAN,
                "adjacent classes U+{a:04X} < U+{b:04X} must be strictly ordered"
            );
            assert!(!search_case_equal(u32::from(a), u32::from(b)));
            assert!(!search_case_equal(u32::from(b), u32::from(a)));
        }

        // 4. Independent sort check: verify representatives are globally strictly sorted too.
        let mut sorted_reps = reps.clone();
        sorted_reps.sort_by(|&a, &b| match cmp_win(a, b) {
            CSTR_LESS_THAN => Ordering::Less,
            CSTR_GREATER_THAN => Ordering::Greater,
            _ => Ordering::Equal,
        });
        assert_eq!(sorted_reps, reps);

        // 5. Exhaustive pairwise matrix on tricky Unicode/CJK/Greek/Turkish/Korean/Arabic/
        // supplementary/surrogate probes (including U+321D vs U+321E, U+0614 vs U+FC5E,
        // U+1101 vs U+AE4B).
        let probes: &[u32] = &[
            0x0000, 0x0020, 0x002D, 0x0041, 0x0061, 0x0069, 0x00DF, 0x00E6, 0x00BC,
            0x0130, 0x0131, 0x03A3, 0x03C2, 0x03C3, 0x0614, 0x064B, 0x1101, 0x200B,
            0x321D, 0x321E, 0x4E00, 0x6536, 0x5165, 0x9FFF, 0xAE4B, 0xFB00, 0xFB30,
            0x05D0, 0xFC5E, 0xFE71, 0xFF21, 0xFF41, 0x10400, 0x10428, 0x1F600, 0x20000,
        ];
        for &a in probes {
            for &b in probes {
                let expected = if a == b {
                    true
                } else if a < 128 && b < 128 {
                    (a as u8).eq_ignore_ascii_case(&(b as u8))
                } else {
                    compare_string_ex_ignore_case(
                        char::from_u32(a).unwrap(),
                        char::from_u32(b).unwrap(),
                    )
                };
                assert_eq!(
                    search_case_equal(a, b),
                    expected,
                    "mismatch for U+{a:04X} vs U+{b:04X}"
                );
            }
        }
        assert!(search_case_equal(0xD83D, 0xD83D));
        assert!(!search_case_equal(0xD83D, 0xDE00));
        assert!(!search_case_equal(0xD83D, u32::from('收')));
        assert!(by_class.len() > 50_000 && equal_members > 1_000);
    }
}
