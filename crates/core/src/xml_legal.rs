//! Drop what XML 1.0 forbids from markup copied out of the opened file.
//!
//! Some programs write control characters, or references such as `&#1;`, straight into a sheet.
//! The loader reads such files, but the check on the saved package refuses the characters, so
//! copying the old markup along with an edit would make the workbook impossible to save. Text
//! written from the model already leaves these characters out; this does the same for copied text.
use std::borrow::Cow;
use std::io::{self, Read};
use std::ops::Range;

const CDATA_START: &[u8] = b"<![CDATA[";
/// Longer references are left alone: they are not character references the check would read.
const MAX_REFERENCE: usize = 24;

/// `bytes` without illegal characters. UTF-16 parts are returned as they are.
pub(crate) fn clean(bytes: &[u8]) -> Cow<'_, [u8]> {
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) || bytes.iter().take(4).any(|&b| b == 0) {
        return Cow::Borrowed(bytes);
    }
    let mut cleaner = Cleaner::default();
    let mut out = Vec::new();
    let rest = cleaner.run(bytes, true, &mut out);
    if !cleaner.dropped {
        return Cow::Borrowed(bytes);
    }
    out.extend_from_slice(&bytes[rest]);
    Cow::Owned(out)
}

/// [`clean`] for a package part, which may also be a picture or another binary file.
pub(crate) fn clean_part<'a>(name: &str, body: &'a [u8]) -> Cow<'a, [u8]> {
    let markup = name
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ["xml", "rels", "vml"].iter().any(|known| ext.eq_ignore_ascii_case(known)));
    if markup { clean(body) } else { Cow::Borrowed(body) }
}

/// Streams UTF-8 markup from `R` without illegal characters.
pub(crate) struct LegalXml<R> {
    input: R,
    raw: Vec<u8>,
    filled: usize,
    ready: Vec<u8>,
    given: usize,
    cleaner: Cleaner,
    ended: bool,
}

impl<R: Read> LegalXml<R> {
    pub(crate) fn new(input: R) -> Self {
        Self {
            input,
            raw: vec![0; 64 * 1024],
            filled: 0,
            ready: Vec::with_capacity(64 * 1024),
            given: 0,
            cleaner: Cleaner::default(),
            ended: false,
        }
    }
}

impl<R: Read> Read for LegalXml<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.given == self.ready.len() {
            if self.ended {
                return Ok(0);
            }
            self.ready.clear();
            self.given = 0;
            let n = self.input.read(&mut self.raw[self.filled..])?;
            self.filled += n;
            self.ended = n == 0;
            let rest = self.cleaner.run(&self.raw[..self.filled], self.ended, &mut self.ready);
            let used = rest.end;
            self.ready.extend_from_slice(&self.raw[rest]);
            self.raw.copy_within(used..self.filled, 0);
            self.filled -= used;
        }
        let n = out.len().min(self.ready.len() - self.given);
        out[..n].copy_from_slice(&self.ready[self.given..self.given + n]);
        self.given += n;
        Ok(n)
    }
}

#[derive(Default)]
struct Cleaner {
    /// Inside CDATA `&#1;` is plain text.
    cdata: bool,
    dropped: bool,
}

enum Token {
    Keep(usize),
    Drop(usize),
    /// Cut off by the end of the available bytes.
    Cut,
}

impl Cleaner {
    /// Append the legal part of `src` to `out`, up to the returned range: that is legal as well and
    /// the caller appends it. What follows the range is a token cut off by the end of `src`, to be
    /// passed in again with more input; there is none if this is the last of it.
    fn run(&mut self, src: &[u8], last: bool, out: &mut Vec<u8>) -> Range<usize> {
        let (mut from, mut at) = (0, 0);
        while let Some(found) = next_suspect(&src[at..]) {
            let hit = at + found;
            match self.token(&src[hit..]) {
                Token::Keep(n) => at = hit + n,
                Token::Drop(n) => {
                    out.extend_from_slice(&src[from..hit]);
                    self.dropped = true;
                    at = hit + n;
                    from = at;
                }
                Token::Cut if last => at = hit + 1,
                Token::Cut => return from..hit,
            }
        }
        from..src.len()
    }

    fn token(&mut self, rest: &[u8]) -> Token {
        match rest[0] {
            b'\t' | b'\n' | b'\r' => Token::Keep(1),
            0xEF => match rest {
                [_, 0xBF, 0xBE | 0xBF, ..] => Token::Drop(3),
                [_] | [_, 0xBF] => Token::Cut,
                _ => Token::Keep(1),
            },
            b'&' if self.cdata => Token::Keep(1),
            b'&' => character_reference(rest),
            b'<' if !self.cdata && rest.starts_with(CDATA_START) => {
                self.cdata = true;
                Token::Keep(CDATA_START.len())
            }
            b'<' if !self.cdata && CDATA_START.starts_with(rest) => Token::Cut,
            b']' if self.cdata && rest.starts_with(b"]]>") => {
                self.cdata = false;
                Token::Keep(3)
            }
            b']' if self.cdata && b"]]>".starts_with(rest) => Token::Cut,
            b'<' | b']' => Token::Keep(1),
            _ => Token::Drop(1),
        }
    }
}

fn character_reference(rest: &[u8]) -> Token {
    match rest {
        [_] => return Token::Cut,
        [_, b'#', ..] => {}
        _ => return Token::Keep(1),
    }
    let window = &rest[..rest.len().min(MAX_REFERENCE)];
    let Some(end) = window.iter().position(|&b| b == b';') else {
        let cut = rest.len() < MAX_REFERENCE && window[2..].iter().all(|b| b.is_ascii_alphanumeric());
        return if cut { Token::Cut } else { Token::Keep(1) };
    };
    let digits = &window[2..end];
    let (digits, radix) = match digits.strip_prefix(b"x") {
        Some(hex) => (hex, 16),
        None => (digits, 10),
    };
    if digits.is_empty() || !digits.iter().all(|b| char::from(*b).is_digit(radix)) {
        return Token::Keep(1); // Not a reference at all; the check reports the damaged markup.
    }
    let code = std::str::from_utf8(digits).ok().and_then(|d| u32::from_str_radix(d, radix).ok());
    if code.is_some_and(crate::xlsx::is_legal_xml_char_codepoint) {
        Token::Keep(end + 1)
    } else {
        Token::Drop(end + 1)
    }
}

/// The next byte that may start something illegal, or a CDATA boundary.
fn next_suspect(bytes: &[u8]) -> Option<usize> {
    #[inline(always)]
    fn suspect(bytes: &[u8], i: usize) -> bool {
        match bytes[i] {
            b'<' => matches!(bytes.get(i + 1), None | Some(b'!')),
            b => b < 0x20 || matches!(b, 0xEF | b'&' | b']'),
        }
    }
    let mut i = 0;
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        while i + 16 <= bytes.len() {
            // SAFETY: SSE2 is part of x86_64, and the 16 bytes at `i` are inside `bytes`.
            let mut hits = unsafe {
                let chunk = _mm_loadu_si128(bytes.as_ptr().add(i).cast());
                let is = |b: u8| _mm_cmpeq_epi8(chunk, _mm_set1_epi8(b as i8));
                let control = _mm_cmpeq_epi8(_mm_min_epu8(chunk, _mm_set1_epi8(0x1F)), chunk);
                let any = _mm_or_si128(
                    _mm_or_si128(control, is(0xEF)),
                    _mm_or_si128(is(b'&'), _mm_or_si128(is(b'<'), is(b']'))),
                );
                _mm_movemask_epi8(any) as u32
            };
            while hits != 0 {
                let at = i + hits.trailing_zeros() as usize;
                if suspect(bytes, at) {
                    return Some(at);
                }
                hits &= hits - 1;
            }
            i += 16;
        }
    }
    (i..bytes.len()).find(|&at| suspect(bytes, at))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hands out the input a few bytes at a time, so every token gets cut somewhere.
    struct Bits<'a>(&'a [u8], usize);
    impl Read for Bits<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let n = self.1.min(self.0.len()).min(out.len());
            out[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    #[test]
    fn copied_markup_loses_only_what_xml_forbids() {
        let long = "，中文；".repeat(20);
        let cases = [
            ("<c><t>a\u{1}b\u{b}c</t></c>".to_string(), "<c><t>abc</t></c>".to_string()),
            ("<t>a&#1;b&#x0B;c&#xFFFF;d&#99999999999;</t>".into(), "<t>abcd</t>".into()),
            ("<t>a&#10;b&#x4E2D;&amp;&lt;\t\r\n</t>".into(), "<t>a&#10;b&#x4E2D;&amp;&lt;\t\r\n</t>".into()),
            ("<t><![CDATA[&#1; \u{2}x]]>&#1;y]]</t>".into(), "<t><![CDATA[&#1; x]]>y]]</t>".into()),
            (format!("<t>{long}\u{FFFE}{long}\u{FFFF}\u{FFFD}</t>"), format!("<t>{long}{long}\u{FFFD}</t>")),
            ("<t>&#zz; &# &".into(), "<t>&#zz; &# &".into()),
            ("<!-- a --><t v=\"&#2;1\"/>".into(), "<!-- a --><t v=\"1\"/>".into()),
        ];
        for (dirty, want) in &cases {
            assert_eq!(std::str::from_utf8(&clean(dirty.as_bytes())).unwrap(), want);
            assert!(matches!(clean(want.as_bytes()), Cow::Borrowed(_)), "{want}");
            for step in 1..40 {
                let mut out = String::new();
                LegalXml::new(Bits(dirty.as_bytes(), step)).read_to_string(&mut out).unwrap();
                assert_eq!(&out, want, "read {step} bytes at a time");
            }
        }
        let utf16: Vec<u8> = "\u{FEFF}<t>a</t>".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(&*clean(&utf16), utf16.as_slice());
    }
}
