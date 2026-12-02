//! Width variants of ASCII and Japanese kana. Other compatibility characters retain their spelling.

use crate::model::CellText;

pub(super) fn convert(text: &CellText, wide: bool, japanese: bool) -> CellText {
    #[cfg(windows)]
    if japanese && let Some(mapped) = japanese_width(&text.utf16(), wide) {
        return CellText::from_utf16(mapped);
    }
    let map = |s: &str| if wide { widen(s, japanese) } else { narrow(s, japanese) };
    let Some(units) = text.unpaired_units() else {
        return map(text).into();
    };
    // Keep individual UTF-16 surrogate units produced by legacy text formulas.
    let mut out = Vec::with_capacity(units.len());
    for part in units.split_inclusive(|u| (0xd800..=0xdfff).contains(u)) {
        let (body, tail) = match part.last() {
            Some(0xd800..=0xdfff) => part.split_at(part.len() - 1),
            _ => (part, &[][..]),
        };
        let s = String::from_utf16(body).unwrap();
        out.extend(map(&s).encode_utf16());
        out.extend_from_slice(tail);
    }
    CellText::from_utf16(out)
}

#[cfg(windows)]
fn japanese_width(input: &[u16], wide: bool) -> Option<Vec<u16>> {
    use windows_sys::Win32::Globalization::{LCMapStringEx, LCMAP_FULLWIDTH, LCMAP_HALFWIDTH};
    const JA_JP: [u16; 6] = [b'j' as u16, b'a' as u16, b'-' as u16, b'J' as u16, b'P' as u16, 0];
    let len = i32::try_from(input.len()).ok()?;
    if input.is_empty() { return Some(Vec::new()); }
    let flags = if wide { LCMAP_FULLWIDTH } else { LCMAP_HALFWIDTH };
    // Input length is explicit so embedded NUL and unpaired UTF-16 survive.
    let map = |dst, cap| unsafe {
        LCMapStringEx(JA_JP.as_ptr(), flags, input.as_ptr(), len, dst, cap,
            std::ptr::null(), std::ptr::null(), 0)
    };
    let need = map(std::ptr::null_mut(), 0);
    if need <= 0 { return None; }
    let mut out = vec![0; need as usize];
    (map(out.as_mut_ptr(), need) == need).then_some(out)
}

// Unicode wide counterparts of U+FF61 through U+FF9F in code point order.
const KANA: [char; 63] = [
    '。','「','」','、','・','ヲ','ァ','ィ','ゥ','ェ','ォ','ャ','ュ','ョ','ッ','ー',
    'ア','イ','ウ','エ','オ','カ','キ','ク','ケ','コ','サ','シ','ス','セ','ソ','タ',
    'チ','ツ','テ','ト','ナ','ニ','ヌ','ネ','ノ','ハ','ヒ','フ','ヘ','ホ','マ','ミ',
    'ム','メ','モ','ヤ','ユ','ヨ','ラ','リ','ル','レ','ロ','ワ','ン','\u{3099}','\u{309a}',
];

// Base, precomposed voiced variant, and the corresponding combining mark.
const VOICING: [(char, char, char); 28] = [
    ('カ','ガ','ﾞ'),('キ','ギ','ﾞ'),('ク','グ','ﾞ'),('ケ','ゲ','ﾞ'),('コ','ゴ','ﾞ'),
    ('サ','ザ','ﾞ'),('シ','ジ','ﾞ'),('ス','ズ','ﾞ'),('セ','ゼ','ﾞ'),('ソ','ゾ','ﾞ'),
    ('タ','ダ','ﾞ'),('チ','ヂ','ﾞ'),('ツ','ヅ','ﾞ'),('テ','デ','ﾞ'),('ト','ド','ﾞ'),
    ('ハ','バ','ﾞ'),('ヒ','ビ','ﾞ'),('フ','ブ','ﾞ'),('ヘ','ベ','ﾞ'),('ホ','ボ','ﾞ'),
    ('ハ','パ','ﾟ'),('ヒ','ピ','ﾟ'),('フ','プ','ﾟ'),('ヘ','ペ','ﾟ'),('ホ','ポ','ﾟ'),
    ('ウ','ヴ','ﾞ'),('ワ','ヷ','ﾞ'),('ヲ','ヺ','ﾞ'),
];

fn widen(text: &str, japanese: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut input = text.chars().peekable();
    while let Some(c) = input.next() {
        let half_kana = japanese && ('｡'..='ﾟ').contains(&c);
        let wide = match c {
            ' ' => '\u{3000}',
            '!'..='~' => char::from_u32(c as u32 + 0xfee0).unwrap(),
            _ if half_kana => KANA[c as usize - 0xff61],
            _ => c,
        };
        // A combining mark can also follow an already wide base. Compose only
        // when a width conversion is needed, leaving unrelated Unicode text intact.
        if japanese && let Some(&next) = input.peek() {
            let mark = match next {
                'ﾞ' | 'ﾟ' => Some(next),
                '\u{3099}' if half_kana => Some('ﾞ'),
                '\u{309a}' if half_kana => Some('ﾟ'),
                _ => None,
            };
            if let Some(mark) = mark
                && let Some(&(_, voiced, _)) = VOICING.iter().find(|&&(b, _, m)| b == wide && m == mark)
            {
                out.push(voiced);
                input.next();
                continue;
            }
        }
        out.push(wide);
    }
    out
}

fn half_kana(wide: char) -> Option<char> {
    let index = KANA.iter().position(|&c| c == wide)?;
    char::from_u32(0xff61 + index as u32)
}

fn narrow(text: &str, japanese: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\u{3000}' => out.push(' '),
            '！'..='～' => out.push(char::from_u32(c as u32 - 0xfee0).unwrap()),
            _ if japanese && ('\u{3001}'..='\u{30ff}').contains(&c) => {
                if let Some(&(base, _, mark)) = VOICING.iter().find(|&&(_, v, _)| v == c) {
                    out.push(half_kana(base).unwrap());
                    out.push(mark);
                } else {
                    out.push(half_kana(c).unwrap_or(c));
                }
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kana_width_respects_the_regional_profile_and_composes_voicing() {
        let half = "｢ｶﾀｶﾅ･ﾊﾟｳﾞｶﾞ｣";
        let wide = "「カタカナ・パヴガ」";
        assert_eq!(widen(half, true), wide);
        assert_eq!(narrow(wide, true), half);
        assert_eq!(widen(half, false), half);
        assert_eq!(narrow(wide, false), wide);
        assert_eq!(widen("カﾞｱﾟﾞ", true), "ガア\u{309a}\u{3099}");
        assert_eq!(widen("①㍿汉かな😀 A", true), "①㍿汉かな😀　Ａ");
    }
}
