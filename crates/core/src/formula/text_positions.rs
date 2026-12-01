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

fn fold(unit: u32, mut push: impl FnMut(u32)) {
    if let Some(c) = char::from_u32(unit) {
        for lower in c.to_lowercase() {
            push(lower as u32);
        }
    } else {
        push(unit); // A UTF-16 surrogate has no case mapping.
    }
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
                    fold(escaped, |c| tokens.push(Token::Literal(c)));
                }
            }
            _ => fold(unit, |c| tokens.push(Token::Literal(c))),
        }
    }
    if tokens.is_empty() || matches!(tokens.as_slice(), [Token::Star]) {
        return Some(0);
    }

    let mut folded = Vec::with_capacity(hay.len());
    let mut boundaries = Vec::with_capacity(hay.len() + 1);
    for &unit in hay {
        boundaries.push(folded.len());
        fold(unit, |c| folded.push(c));
    }
    boundaries.push(folded.len());
    let next_unit = |index: usize| {
        boundaries
            .get(boundaries.partition_point(|&pos| pos <= index))
            .copied()
    };
    for (start, &offset) in boundaries.iter().enumerate() {
        let (mut text, mut pattern) = (offset, 0);
        let mut star = None;
        loop {
            match tokens.get(pattern) {
                None => return Some(start),
                Some(Token::Star) => {
                    pattern += 1;
                    star = Some((text, pattern));
                    continue;
                }
                Some(Token::Any) if text < folded.len() => {
                    text = next_unit(text).unwrap();
                    pattern += 1;
                    continue;
                }
                Some(Token::Literal(c)) if folded.get(text) == Some(c) => {
                    text += 1;
                    pattern += 1;
                    continue;
                }
                _ => {}
            }
            let Some((star_start, after_star)) = star else {
                break;
            };
            let Some(next) = next_unit(star_start) else {
                break;
            };
            star = Some((next, after_star));
            text = next;
            pattern = after_star;
        }
    }
    None
}
