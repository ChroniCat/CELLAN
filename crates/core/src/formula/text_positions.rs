use crate::model::CellText;

/// Position units for LEN, MID, REPLACE, FIND and SEARCH in this workbook.
pub(super) struct TextPositions {
    utf16: bool,
}

impl TextPositions {
    pub fn new(version: u32) -> Self {
        Self { utf16: version < 2 }
    }

    pub fn len(&self, text: &CellText) -> usize {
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
        if text.is_ascii() {
            let start = offset.min(text.len());
            let end = start.saturating_add(count).min(text.len());
            return CellText::from_interned(&text[start..end]);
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
        let mut units = self.units(text);
        let start = offset.min(units.len());
        let end = start.saturating_add(count).min(units.len());
        units.splice(start..end, self.units(new));
        from_units(&units)
    }

    pub fn find(
        &self,
        text: &CellText,
        pattern: &CellText,
        offset: usize,
        wildcard: bool,
    ) -> Option<usize> {
        // Keep ordinary literal searches on the optimized UTF-8 substring path.
        if !wildcard && text.is_ascii() && pattern.is_ascii() {
            return text
                .get(offset..)?
                .find(pattern.as_ref())
                .map(|pos| offset + pos);
        }
        let units = self.units(text);
        let hay = units.get(offset..)?;
        let pat = self.units(pattern);
        let pos = if wildcard {
            if hay.is_empty() {
                return None;
            }
            wildcard_position(hay, &pat)?
        } else if pat.is_empty() {
            0
        } else {
            hay.windows(pat.len()).position(|window| window == pat)?
        };
        Some(offset + pos)
    }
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

fn search_case_equal(left: u32, right: u32) -> bool {
    if left == right { return true; }
    if left < 128 && right < 128 {
        return (left as u8).eq_ignore_ascii_case(&(right as u8));
    }
    let (Some(a), Some(b)) = (char::from_u32(left), char::from_u32(right)) else {
        return false; // Different unpaired UTF-16 units.
    };
    // Excel matches one workbook position at a time, using Windows' case
    // comparison. Thus final sigma matches sigma but dotted I does not match i.
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringEx, NORM_IGNORECASE};
        let (mut x, mut y) = ([0; 2], [0; 2]);
        let (x, y) = (a.encode_utf16(&mut x), b.encode_utf16(&mut y));
        unsafe {
            CompareStringEx(
                std::ptr::null(), NORM_IGNORECASE, x.as_ptr(), x.len() as i32,
                y.as_ptr(), y.len() as i32, std::ptr::null(), std::ptr::null(), 0,
            ) == CSTR_EQUAL
        }
    }
    #[cfg(not(windows))]
    { a.to_lowercase().eq(b.to_lowercase()) }
}

fn wildcard_position(hay: &[u32], pat: &[u32]) -> Option<usize> {
    #[derive(Clone, Copy)]
    enum Token {
        Star,
        Any,
        Literal(u32),
    }
    let mut tokens = Vec::new();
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
                Some(Token::Literal(c)) if hay.get(text).is_some_and(|&t| search_case_equal(*c, t)) => {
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
                break;
            }
            let next = star_start + 1;
            star = Some((next, after_star));
            text = next;
            pattern = after_star;
        }
    }
    None
}
