use super::ansi::position_width;
use super::text_positions::{ascii_case_find, has_wildcard_bytes, join_replace, slice_cell_text};
use crate::model::CellText;
use std::borrow::Cow;

/// DBCS positions are independent of both the LENB encoding and the workbook's
/// compatibility version. A cut through a two-position character yields a space.
pub(super) struct ByteText<'a>(ByteTextInner<'a>);

enum ByteTextInner<'a> {
    /// Every ASCII code point has position_width == 1 and cannot split a wide char.
    Ascii(&'a CellText),
    Wide(WideByteText<'a>),
}

struct WideByteText<'a> {
    units: Cow<'a, [u16]>,
    offsets: Vec<usize>,
}

impl<'a> ByteText<'a> {
    pub fn new(text: &'a CellText) -> Self {
        if text.is_ascii() {
            Self(ByteTextInner::Ascii(text))
        } else {
            Self(ByteTextInner::Wide(WideByteText::new(text)))
        }
    }

    pub fn edge(&self, count: usize, right: bool) -> CellText {
        match &self.0 {
            ByteTextInner::Ascii(text) => {
                let len = text.len();
                if count >= len {
                    return slice_cell_text(text, 0, len);
                }
                if right {
                    slice_cell_text(text, len - count, len)
                } else {
                    slice_cell_text(text, 0, count)
                }
            }
            ByteTextInner::Wide(wide) => wide.edge(count, right),
        }
    }

    pub fn slice(&self, start: usize, count: usize) -> CellText {
        match &self.0 {
            ByteTextInner::Ascii(text) => {
                if count == 0 || start >= text.len() {
                    return CellText::default();
                }
                let end = start.saturating_add(count).min(text.len());
                slice_cell_text(text, start, end)
            }
            ByteTextInner::Wide(wide) => wide.slice(start, count),
        }
    }

    pub fn replace(&self, at: usize, count: usize, replacement: &CellText) -> Option<CellText> {
        match &self.0 {
            ByteTextInner::Ascii(text) => {
                if replacement.unpaired_units().is_none() {
                    let start = at.min(text.len());
                    let end = start.saturating_add(count).min(text.len());
                    let kept = text.len() - (end - start);
                    let bytes = kept.checked_add(replacement.len())?;
                    if !crate::cell_text::within_cell_text_limit(bytes, || {
                        kept.saturating_add(replacement.utf16_len())
                    }) {
                        return None;
                    }
                    return Some(join_replace(text, start, end, replacement));
                }
                WideByteText::new(text).replace(at, count, replacement)
            }
            ByteTextInner::Wide(wide) => wide.replace(at, count, replacement),
        }
    }

    pub fn find(&self, needle: &CellText, start: usize, wildcard: bool) -> Option<usize> {
        match &self.0 {
            ByteTextInner::Ascii(text) => {
                if needle.is_ascii() {
                    let i = start.min(text.len());
                    if needle.is_empty() {
                        return (!wildcard || i < text.len()).then_some(i);
                    }
                    if !wildcard {
                        return text.as_ref()[i..].find(needle.as_ref()).map(|j| i + j);
                    }
                    if !has_wildcard_bytes(needle.as_bytes()) {
                        return ascii_case_find(&text.as_bytes()[i..], needle.as_bytes())
                            .map(|j| i + j);
                    }
                }
                WideByteText::new(text).find(needle, start, wildcard)
            }
            ByteTextInner::Wide(wide) => wide.find(needle, start, wildcard),
        }
    }
}

impl<'a> WideByteText<'a> {
    fn new(text: &'a CellText) -> Self {
        let units = text.utf16();
        let mut offsets = Vec::with_capacity(units.len() + 1);
        offsets.push(0);
        let mut offset = 0;
        for &unit in units.iter() {
            offset += position_width(unit);
            offsets.push(offset);
        }
        Self { units, offsets }
    }

    fn len(&self) -> usize {
        *self.offsets.last().unwrap()
    }

    /// The legacy byte budget determines a UTF-16 unit count first. LEFTB and
    /// RIGHTB then take that many *whole characters*, just like LEFT and RIGHT.
    fn edge(&self, count: usize, right: bool) -> CellText {
        if count >= self.len() {
            return CellText::from_utf16(self.units.to_vec());
        }
        let at = if right { self.len() - count } else { count };
        let i = self.offsets.partition_point(|&offset| offset < at);
        let padding = self.offsets[i] != at;
        let take = if right {
            self.units.len() - i
        } else {
            i - usize::from(padding)
        };
        let chars = char::decode_utf16(self.units.iter().copied());
        let skip = if right {
            chars.clone().count().saturating_sub(take)
        } else {
            0
        };
        let mut out = Vec::new();
        if right && padding {
            out.push(32);
        }
        for ch in chars.skip(skip).take(take) {
            match ch {
                Ok(c) => out.extend_from_slice(c.encode_utf16(&mut [0; 2])),
                Err(e) => out.push(e.unpaired_surrogate()),
            }
        }
        if !right && padding {
            out.push(32);
        }
        CellText::from_utf16(out)
    }

    fn slice(&self, start: usize, count: usize) -> CellText {
        let i = self.offsets.partition_point(|&offset| offset < start);
        if i == self.offsets.len() {
            return CellText::default();
        }
        let mut result = Vec::new();
        if self.offsets[i] != start {
            result.push(32);
        }
        let end = start.saturating_add(count).min(self.len());
        if end >= self.offsets[i] {
            let j = self.offsets.partition_point(|&offset| offset < end);
            if self.offsets[j] == end {
                result.extend_from_slice(&self.units[i..j]);
            } else {
                result.extend_from_slice(&self.units[i..j - 1]);
                result.push(32);
            }
        }
        CellText::from_utf16(result)
    }

    fn slice_utf16_len(&self, start: usize, count: usize) -> usize {
        let i = self.offsets.partition_point(|&offset| offset < start);
        if i == self.offsets.len() {
            return 0;
        }
        let mut len = usize::from(self.offsets[i] != start);
        let end = start.saturating_add(count).min(self.len());
        if end >= self.offsets[i] {
            let j = self.offsets.partition_point(|&offset| offset < end);
            len += j - i;
        }
        len
    }

    fn replace(&self, at: usize, count: usize, replacement: &CellText) -> Option<CellText> {
        let i = self.offsets.partition_point(|&p| p < at);
        let repl_units = replacement.utf16_len();
        if i >= self.units.len() {
            let total = self.units.len().checked_add(repl_units)?;
            if total > crate::cell_text::CELL_TEXT_MAX_UTF16 {
                return None;
            }
            let mut out = Vec::with_capacity(total);
            out.extend_from_slice(&self.units);
            out.extend_from_slice(&replacement.utf16());
            return Some(CellText::from_utf16(out));
        }
        let keep_suffix = count != 0 || self.offsets[i] == at;
        let prefix_len = self.slice_utf16_len(0, at);
        let suffix_len = if keep_suffix {
            self.slice_utf16_len(at.saturating_add(count), usize::MAX)
        } else {
            0
        };
        let total = prefix_len.checked_add(repl_units)?.checked_add(suffix_len)?;
        if total > crate::cell_text::CELL_TEXT_MAX_UTF16 {
            return None;
        }
        let prefix = self.slice(0, at);
        let mut out = prefix.utf16().into_owned();
        out.extend_from_slice(&replacement.utf16());
        // An insertion in the trailing half of a two-position character
        // terminates the remaining text on native Excel. At a boundary it doesn't.
        if keep_suffix {
            let suffix = self.slice(at.saturating_add(count), usize::MAX);
            out.extend_from_slice(&suffix.utf16());
        }
        Some(CellText::from_utf16(out))
    }

    fn find(&self, needle: &CellText, start: usize, wildcard: bool) -> Option<usize> {
        let i = self
            .offsets
            .partition_point(|&p| p < start)
            .min(self.units.len());
        let needle = needle.utf16();
        if needle.is_empty() {
            return (!wildcard || i < self.units.len()).then_some(self.offsets[i]);
        }
        if !wildcard {
            return self.units[i..]
                .windows(needle.len())
                .position(|s| s == needle.as_ref())
                .map(|j| self.offsets[i + j]);
        }
        self.wildcard(&needle, i)
    }

    fn wildcard(&self, needle: &[u16], start: usize) -> Option<usize> {
        const CONT: u32 = 65536;
        const STAR: u32 = 65537;
        const ANY: u32 = 65538;
        let fold = |u: u16| {
            char::from_u32(u.into())
                .and_then(|c| c.to_lowercase().next())
                .map_or(u32::from(u), |c| c as u32)
        };
        let emit = |vec: &mut Vec<u32>, u: u16| {
            vec.push(fold(u));
            // The legacy wildcard matcher counts two slots per extended UTF-16
            // code unit, including each surrogate; returned positions use FINDB's units.
            if u >= 0xa0 {
                vec.push(CONT);
            }
        };
        let mut pat = Vec::new();
        let mut p = needle.iter().copied();
        while let Some(u) = p.next() {
            match u {
                42 => pat.push(STAR),
                63 => pat.push(ANY),
                126 => emit(&mut pat, p.next().unwrap_or(126)),
                _ => emit(&mut pat, u),
            }
        }
        let mut hay = Vec::with_capacity(self.len());
        let mut starts = Vec::with_capacity(self.units.len());
        for &u in self.units.iter() {
            starts.push(hay.len());
            emit(&mut hay, u);
        }
        for (index, &pos) in starts.iter().enumerate().skip(start) {
            let (mut j, mut k) = (pos, 0);
            let mut star = None;
            loop {
                #[cfg(test)]
                crate::capacity::expansion_cost::add("wildcard.transitions", 1);
                match pat.get(k).copied() {
                    None if hay.get(j) != Some(&CONT) => return Some(self.offsets[index]),
                    Some(STAR) => {
                        k += 1;
                        star = Some((j, k));
                        continue;
                    }
                    Some(token) if j < hay.len() && (token == ANY || token == hay[j]) => {
                        j += 1;
                        k += 1;
                        continue;
                    }
                    _ => {}
                }
                let Some((last, suffix)) = star else { break };
                if last == hay.len() {
                    // Every later start would try a subset of these byte suffixes.
                    return None;
                }
                j = last + 1;
                k = suffix;
                star = Some((j, k));
            }
        }
        None
    }
}
