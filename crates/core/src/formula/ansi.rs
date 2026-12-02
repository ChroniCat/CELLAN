//! CHAR/CODE operate on Windows character codes. UNICHAR/UNICODE use scalar values.
use std::sync::LazyLock;

#[cfg(windows)]
mod zh_sg_width;

struct CodePages {
    ansi: u32,
    legacy: u32,
}

impl CodePages {
    fn dbcs(&self) -> bool {
        matches!(self.legacy, 932 | 936 | 949 | 950 | 1361)
    }

    fn lead(&self, byte: u8) -> bool {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Globalization::IsDBCSLeadByteEx;
            unsafe { IsDBCSLeadByteEx(self.legacy, byte) != 0 }
        }
        #[cfg(not(windows))]
        {
            let _ = byte;
            false
        }
    }

    fn character(&self, code: i64) -> Option<char> {
        let code = u16::try_from(code).ok()?;
        if code == 0 {
            return None;
        }
        if let Ok(byte) = u8::try_from(code) {
            if byte.is_ascii() {
                return Some(char::from(byte));
            }
            if self.dbcs() && self.lead(byte) {
                // A lone DBCS lead byte is a regular space in Excel.
                return Some(' ');
            }
            return Some(decode(self.ansi, &[byte], true).unwrap_or(char::from(byte)));
        }
        // The packed double-byte form starts at 0x8101 in Excel.
        if !self.dbcs() || code <= 0x8100 {
            return None;
        }
        decode(self.ansi, &code.to_be_bytes(), false)
    }

    fn code(&self, first: u16) -> u16 {
        if first < 128 {
            return first;
        }
        if self.dbcs()
            && let Ok(byte) = u8::try_from(first)
        {
            if !self.lead(byte)
                && self.character(i64::from(byte)) == char::from_u32(u32::from(first))
            {
                return first;
            }
            if first < 160 {
                return 0;
            }
        }
        encode(self.ansi, first)
    }
}

#[cfg(windows)]
fn system_pages() -> CodePages {
    use windows_sys::Win32::Globalization::{GetACP, GetLocaleInfoEx, LOCALE_IDEFAULTANSICODEPAGE};
    let ansi = unsafe { GetACP() };
    // With Windows' UTF-8 system option, Excel still uses the regional ANSI
    // repertoire to recognize lone DBCS lead bytes, but encodes text with GetACP().
    let legacy = if ansi == 65001 {
        let mut buf = [0u16; 16];
        let n = unsafe {
            GetLocaleInfoEx(
                std::ptr::null(),
                LOCALE_IDEFAULTANSICODEPAGE,
                buf.as_mut_ptr(),
                buf.len() as i32,
            )
        };
        if n > 1 {
            String::from_utf16_lossy(&buf[..n as usize - 1])
                .parse()
                .unwrap_or(ansi)
        } else {
            ansi
        }
    } else {
        ansi
    };
    CodePages { ansi, legacy }
}

#[cfg(not(windows))]
fn system_pages() -> CodePages {
    CodePages {
        ansi: 1252,
        legacy: 1252,
    }
}

#[cfg(windows)]
fn decode(cp: u32, bytes: &[u8], strict: bool) -> Option<char> {
    use windows_sys::Win32::Globalization::{MB_ERR_INVALID_CHARS, MultiByteToWideChar};
    let mut units = [0u16; 4];
    let n = unsafe {
        MultiByteToWideChar(
            cp,
            if strict { MB_ERR_INVALID_CHARS } else { 0 },
            bytes.as_ptr(),
            bytes.len() as i32,
            units.as_mut_ptr(),
            units.len() as i32,
        )
    };
    if n == 0 {
        return None;
    }
    char::decode_utf16(units[..n as usize].iter().copied())
        .next()?
        .ok()
}

#[cfg(windows)]
fn encode(cp: u32, first: u16) -> u16 {
    use windows_sys::Win32::Globalization::WideCharToMultiByte;
    let mut bytes = [0u8; 8];
    let n = unsafe {
        WideCharToMultiByte(
            cp,
            0,
            &first,
            1,
            bytes.as_mut_ptr(),
            bytes.len() as i32,
            std::ptr::null(),
            std::ptr::null_mut(),
        )
    };
    match n {
        0 => u16::from(b'?'),
        1 => u16::from(bytes[0]),
        _ => u16::from_be_bytes([bytes[0], bytes[1]]),
    }
}

#[cfg(not(windows))]
fn decode(_cp: u32, bytes: &[u8], _strict: bool) -> Option<char> {
    encoding_rs::WINDOWS_1252
        .decode_without_bom_handling(bytes)
        .0
        .chars()
        .next()
}

#[cfg(not(windows))]
fn encode(_cp: u32, first: u16) -> u16 {
    let ch = char::from_u32(u32::from(first)).unwrap_or(char::REPLACEMENT_CHARACTER);
    let mut buf = [0u8; 4];
    let (bytes, _, errors) = encoding_rs::WINDOWS_1252.encode(ch.encode_utf8(&mut buf));
    u16::from(if errors { b'?' } else { bytes[0] })
}

static SYSTEM_PAGES: LazyLock<CodePages> = LazyLock::new(system_pages);

pub(super) fn japanese_width() -> bool {
    SYSTEM_PAGES.legacy == 932
}

pub(super) fn character(code: i64) -> Option<char> {
    SYSTEM_PAGES.character(code)
}

pub(super) fn code(first: u16) -> u16 {
    SYSTEM_PAGES.code(first)
}

/// LENB counts the actual bytes of the whole string in the system ANSI page.
/// This differs from the one/two-position accounting used by the B slice functions.
pub(super) fn byte_length(text: &crate::model::CellText) -> usize {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::WideCharToMultiByte;
        if text.is_empty() || text.is_ascii() || SYSTEM_PAGES.ansi == 65001 {
            // CellText's display encodes each unpaired UTF-16 unit as U+FFFD,
            // exactly as non-strict WideCharToMultiByte(CP_UTF8) does.
            return text.len();
        }
        let units = text.utf16();
        let n = unsafe {
            WideCharToMultiByte(SYSTEM_PAGES.ansi, 0, units.as_ptr(), units.len() as i32,
                std::ptr::null_mut(), 0, std::ptr::null(), std::ptr::null_mut())
        };
        n as usize
    }
    #[cfg(not(windows))]
    text.chars().map(|ch| if ch.is_ascii() { 1 } else { 2 }).sum()
}

/// Whether a BMP code unit occupies two legacy worksheet positions. Both halves
/// of a surrogate pair are single UTF-16 positions for MIDB, FINDB and REPLACEB.
pub(super) fn position_width(unit: u16) -> usize {
    if unit < 0xa0 || (0xd800..=0xdfff).contains(&unit) { return 1; }
    #[cfg(windows)]
    {
        use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
        if !SYSTEM_PAGES.dbcs() { return 1; }
        // The repertoire does not change during a calculation. Avoid repeating
        // native code-page conversions for every occurrence of the same letter.
        static WIDTHS: [AtomicU8; 65536] = [const { AtomicU8::new(0) }; 65536];
        let cached = &WIDTHS[usize::from(unit)];
        let width = cached.load(Relaxed);
        if width != 0 { return usize::from(width); }
        let wide = if *MEASURED_ZH_SG {
            zh_sg_width::wide(unit)
        } else {
            legacy_wide(unit)
        };
        let width = if wide { 2 } else { 1 };
        cached.store(width, Relaxed);
        usize::from(width)
    }
    #[cfg(not(windows))]
    { 2 }
}

#[cfg(windows)]
static MEASURED_ZH_SG: LazyLock<bool> = LazyLock::new(|| {
    use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;
    if SYSTEM_PAGES.ansi != 65001 || SYSTEM_PAGES.legacy != 936 {
        return false;
    }
    let mut locale = [0u16; 85];
    let n = unsafe { GetUserDefaultLocaleName(locale.as_mut_ptr(), locale.len() as i32) };
    n > 1 && String::from_utf16_lossy(&locale[..n as usize - 1]).eq_ignore_ascii_case("zh-SG")
});

#[cfg(windows)]
fn legacy_wide(unit: u16) -> bool {
    use windows_sys::Win32::Globalization::{GetStringTypeW, CT_CTYPE3, C3_IDEOGRAPH, MultiByteToWideChar, WideCharToMultiByte};
    // The historical width repertoire includes the BMP unified ideograph blocks;
    // supplementary ideographs are processed as surrogate pairs.
    if matches!(unit, 0x3400..=0x4dbf | 0x4e00..=0x9fff) { return true; }
    let mut kind = 0u16;
    unsafe { GetStringTypeW(CT_CTYPE3, &unit, 1, &mut kind); }
    if u32::from(kind) & C3_IDEOGRAPH != 0 { return true; }
    // Characters present in the legacy Western and East Asian code sets use two
    // positions on our DBCS Excel profile. Best-fit transliterations do not qualify.
    for page in [1252, 936, 932, 949, 950, 1361, 54936] {
        let mut bytes = [0; 4];
        let n = unsafe { WideCharToMultiByte(page, 0, &unit, 1, bytes.as_mut_ptr(), 4,
            std::ptr::null(), std::ptr::null_mut()) };
        if !(1..=2).contains(&n) { continue; }
        let mut decoded = 0;
        let len = unsafe { MultiByteToWideChar(page, 0, bytes.as_ptr(), n, &mut decoded, 1) };
        if len == 1 && decoded == unit { return true; }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn western_ansi_codes_round_trip_printable_characters() {
        let pages = CodePages {
            ansi: 1252,
            legacy: 1252,
        };
        for (byte, ch) in [
            (128, '€'),
            (133, '…'),
            (147, '“'),
            (148, '”'),
            (151, '—'),
            (153, '™'),
            (160, '\u{a0}'),
        ] {
            assert_eq!(pages.character(byte), Some(ch));
            assert_eq!(pages.code(ch as u16), byte as u16);
        }
        assert_eq!(pages.character(256), None);
    }

    #[test]
    #[cfg(windows)]
    fn chinese_dbcs_and_utf8_ansi_use_their_actual_windows_bytes() {
        let gbk = CodePages {
            ansi: 936,
            legacy: 936,
        };
        assert_eq!(gbk.character(160), Some(' '));
        assert_eq!(gbk.character(0xD6D0), Some('中'));
        assert_eq!(gbk.code('中' as u16), 0xD6D0);

        // Excel 16.0.20326, Simplified Chinese with the Windows UTF-8 option.
        let utf8 = CodePages {
            ansi: 65001,
            legacy: 936,
        };
        for (n, ch) in [
            (128, '\u{80}'),
            (129, ' '),
            (160, ' '),
            (255, 'ÿ'),
            (0xC2A0, '\u{A0}'),
            (0xE4B8, '\u{FFFD}'),
        ] {
            assert_eq!(utf8.character(n), Some(ch));
        }
        for (ch, code) in [
            ('ÿ', 255),
            ('\u{81}', 0),
            ('\u{A0}', 0xC2A0),
            ('€', 0xE282),
            ('中', 0xE4B8),
        ] {
            assert_eq!(utf8.code(ch as u16), code);
        }
        assert_eq!(utf8.code(0xd83d), 0xefbf); // first UTF-16 unit of a supplementary character
        assert_eq!(utf8.character(0), None);
        assert_eq!(utf8.character(256), None);
        assert_eq!(utf8.character(0x8100), None);
        assert_eq!(utf8.character(65536), None);
    }
}
