use crate::model::CellText;

#[cfg(windows)]
fn map(units: &[u16], upper: bool, linguistic: bool) -> Vec<u16> {
    use windows_sys::Win32::Globalization::{
        LCMAP_LINGUISTIC_CASING, LCMAP_LOWERCASE, LCMAP_UPPERCASE, LCMapStringEx,
    };
    if units.is_empty() {
        return Vec::new();
    }
    let mut flags = if upper {
        LCMAP_UPPERCASE
    } else {
        LCMAP_LOWERCASE
    };
    if linguistic {
        flags |= LCMAP_LINGUISTIC_CASING;
    }
    let convert = |out: *mut u16, len| unsafe {
        LCMapStringEx(
            std::ptr::null(),
            flags,
            units.as_ptr(),
            units.len() as i32,
            out,
            len,
            std::ptr::null(),
            std::ptr::null(),
            0,
        )
    };
    let mut out = vec![0; units.len()];
    let mut n = convert(out.as_mut_ptr(), out.len() as i32);
    if n == 0 {
        let needed = convert(std::ptr::null_mut(), 0);
        if needed <= 0 {
            return units.to_vec();
        }
        out.resize(needed as usize, 0);
        n = convert(out.as_mut_ptr(), needed);
        if n == 0 {
            return units.to_vec();
        }
    }
    out.truncate(n as usize);
    out
}

#[cfg(not(windows))]
fn map(units: &[u16], upper: bool, _linguistic: bool) -> Vec<u16> {
    let mut out = Vec::new();
    for item in char::decode_utf16(units.iter().copied()) {
        match item {
            Ok(c) if upper => {
                for c in c.to_uppercase() {
                    out.extend_from_slice(c.encode_utf16(&mut [0; 2]));
                }
            }
            Ok(c) => {
                for c in c.to_lowercase() {
                    out.extend_from_slice(c.encode_utf16(&mut [0; 2]));
                }
            }
            Err(e) => out.push(e.unpaired_surrogate()),
        }
    }
    out
}

fn word_ends(next: Option<&u16>) -> bool {
    let Some(&unit) = next else { return true };
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::{
            C1_CNTRL, C1_PUNCT, C1_SPACE, CT_CTYPE1, GetStringTypeW,
        };
        let mut kind = 0u16;
        unsafe {
            GetStringTypeW(CT_CTYPE1, &unit, 1, &mut kind);
        }
        u32::from(kind) & (C1_SPACE | C1_PUNCT | C1_CNTRL) != 0
    }
    #[cfg(not(windows))]
    char::from_u32(unit.into())
        .is_some_and(|c| c.is_whitespace() || c.is_ascii_punctuation() || c.is_control())
}

pub(super) fn upper(text: &CellText) -> CellText {
    CellText::from_utf16(map(&text.utf16(), true, true))
}

pub(super) fn lower(text: &CellText) -> CellText {
    let original = text.utf16();
    let mut mapped = map(&original, false, false);
    // Office applies contextual final sigma and the locale's one-letter dotted-I
    // mapping. The ordinary Windows map keeps the original code-unit positions.
    if mapped.len() == original.len() {
        for (i, &unit) in original.iter().enumerate() {
            if unit == 0x03a3 && word_ends(original.get(i + 1)) {
                mapped[i] = 0x03c2;
            } else if matches!(unit, 0x0049 | 0x0130) {
                if let [dotted_i] = map(&original[i..i + 1], false, true).as_slice() {
                    mapped[i] = *dotted_i;
                }
            }
        }
    }
    CellText::from_utf16(mapped)
}

pub(super) fn proper(text: &CellText) -> CellText {
    let lower = lower(text);
    let units = lower.utf16();
    let mut out = Vec::with_capacity(units.len());
    let mut start_word = true;
    for item in char::decode_utf16(units.iter().copied()) {
        match item {
            Ok(c) => {
                let mut buf = [0; 2];
                let encoded = c.encode_utf16(&mut buf);
                let letter = c.is_alphabetic();
                if start_word && letter {
                    out.extend(map(encoded, true, true));
                } else {
                    out.extend_from_slice(encoded);
                }
                start_word = !letter;
            }
            Err(e) => {
                out.push(e.unpaired_surrogate());
                start_word = true;
            }
        }
    }
    CellText::from_utf16(out)
}
