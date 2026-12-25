//! The one place that escapes and unescapes XML text.
//!
//! Pick a function by where the value goes:
//!
//! | Destination | Function |
//! |---|---|
//! | Element text | [`text`] |
//! | Element text full of quotes, such as cell formulas and embedded JSON | [`text_keep_quotes`] |
//! | Attribute written together with its double quotes | [`attr`] |
//! | Attribute value replaced inside an existing file, whose quotes may be single | [`attr_any_quote`] |
//! | Element text of type `ST_Xstring`, such as cell text | [`xstring_text`] |
//! | Attribute of type `ST_Xstring`, such as table column names | [`xstring_attr`] |
//! | The same, replaced inside an existing file | [`xstring_attr_any_quote`] |
//!
//! Attributes differ from text because an XML parser replaces a literal tab or line break inside an
//! attribute with a space. A literal carriage return becomes a line feed everywhere, so it is always
//! escaped. `ST_Xstring` differs because it can carry characters XML forbids, spelled
//! `_xHHHH_`; [`crate::xlsx::decode_xstring`] reverses it. Elsewhere those characters are dropped.

use std::borrow::Cow;

pub(crate) trait Sink {
    fn put(&mut self, s: &str);
}

impl Sink for String {
    #[inline]
    fn put(&mut self, s: &str) {
        self.push_str(s);
    }
}

impl Sink for Vec<u8> {
    #[inline]
    fn put(&mut self, s: &str) {
        self.extend_from_slice(s.as_bytes());
    }
}

#[derive(Clone, Copy)]
struct Rule {
    /// Escape tabs and line breaks, which attributes cannot hold literally.
    breaks: bool,
    double_quote: bool,
    single_quote: bool,
    xstring: bool,
}

const TEXT_KEEP_QUOTES: Rule = Rule { breaks: false, double_quote: false, single_quote: false, xstring: false };
const TEXT: Rule = Rule { double_quote: true, ..TEXT_KEEP_QUOTES };
const ATTR: Rule = Rule { breaks: true, ..TEXT };
const ATTR_ANY_QUOTE: Rule = Rule { single_quote: true, ..ATTR };
const XSTRING_TEXT: Rule = Rule { xstring: true, ..TEXT_KEEP_QUOTES };
const XSTRING_ATTR: Rule = Rule { xstring: true, ..ATTR };
const XSTRING_ATTR_ANY_QUOTE: Rule = Rule { xstring: true, ..ATTR_ANY_QUOTE };

enum Replacement {
    Str(&'static str),
    /// Written as `_xHHHH_`.
    Unit(u16),
}

/// Finds the first character at or after `from` that needs escaping: its position, byte length and
/// replacement. Every such character is ASCII except U+FFFE and U+FFFF.
#[inline(always)]
fn next_escape(bytes: &[u8], from: usize, rule: Rule) -> Option<(usize, usize, Replacement)> {
    use Replacement::{Str, Unit};
    let mut i = from;
    loop {
        // Most text needs no escaping, so skip to the next byte that any rule could match.
        i += bytes[i..].iter().position(|&b| b < b' ' || matches!(b, b'&' | b'<' | b'>' | b'"' | b'\'' | b'_' | 0xef))?;
        let b = bytes[i];
        let found = match b {
            b'&' => Some(Str("&amp;")),
            b'<' => Some(Str("&lt;")),
            b'>' => Some(Str("&gt;")),
            b'"' if rule.double_quote => Some(Str("&quot;")),
            b'\'' if rule.single_quote => Some(Str("&apos;")),
            b'_' if rule.xstring && is_xstring_escape(&bytes[i..]) => Some(Str("_x005F_")),
            b'\t' | b'\n' if !rule.breaks => None,
            0..=0x1f if rule.xstring => Some(Unit(b.into())),
            b'\t' => Some(Str("&#9;")),
            b'\n' => Some(Str("&#10;")),
            b'\r' => Some(Str("&#13;")),
            0..=0x1f => Some(Str("")),
            0xef => match bytes.get(i + 1..i + 3) {
                Some(&[0xbf, last @ (0xbe | 0xbf)]) => {
                    let unit = if last == 0xbe { 0xfffe } else { 0xffff };
                    return Some((i, 3, if rule.xstring { Unit(unit) } else { Str("") }));
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(replacement) = found {
            return Some((i, 1, replacement));
        }
        i += 1;
    }
}

/// Whether `bytes` starts with a literal `_xHHHH_`, which a reader would otherwise decode.
#[inline]
fn is_xstring_escape(bytes: &[u8]) -> bool {
    bytes.len() >= 7 && bytes[1] == b'x' && bytes[6] == b'_' && bytes[2..6].iter().all(u8::is_ascii_hexdigit)
}

#[inline(always)]
fn push(out: &mut impl Sink, s: &str, rule: Rule) {
    let mut copied = 0;
    while let Some((at, len, replacement)) = next_escape(s.as_bytes(), copied, rule) {
        out.put(&s[copied..at]);
        match replacement {
            Replacement::Str(text) => out.put(text),
            Replacement::Unit(unit) => out.put(&format!("_x{unit:04X}_")),
        }
        copied = at + len;
    }
    out.put(&s[copied..]);
}

#[inline(always)]
fn escaped(s: &str, rule: Rule) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    push(&mut out, s, rule);
    out
}

pub(crate) fn text(s: &str) -> String {
    escaped(s, TEXT)
}

pub(crate) fn text_keep_quotes(s: &str) -> String {
    escaped(s, TEXT_KEEP_QUOTES)
}

pub(crate) fn push_text_keep_quotes(out: &mut impl Sink, s: &str) {
    push(out, s, TEXT_KEEP_QUOTES);
}

pub(crate) fn attr(s: &str) -> String {
    escaped(s, ATTR)
}

pub(crate) fn attr_any_quote(s: &str) -> String {
    escaped(s, ATTR_ANY_QUOTE)
}

pub(crate) fn xstring_text(s: &str) -> Cow<'_, str> {
    match next_escape(s.as_bytes(), 0, XSTRING_TEXT) {
        None => Cow::Borrowed(s),
        Some(_) => Cow::Owned(escaped(s, XSTRING_TEXT)),
    }
}

pub(crate) fn push_xstring_text(out: &mut impl Sink, s: &str) {
    push(out, s, XSTRING_TEXT);
}

pub(crate) fn xstring_attr(s: &str) -> String {
    escaped(s, XSTRING_ATTR)
}

pub(crate) fn push_xstring_attr(out: &mut impl Sink, s: &str) {
    push(out, s, XSTRING_ATTR);
}

pub(crate) fn xstring_attr_any_quote(s: &str) -> String {
    escaped(s, XSTRING_ATTR_ANY_QUOTE)
}

/// Decodes the named entities and character references. Anything else stays as written.
pub(crate) fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        // The longest reference is `&#x10FFFF;`.
        let end = rest.bytes().take(10).position(|b| b == b';');
        match end.and_then(|end| Some((end, reference(&rest[1..end])?))) {
            Some((end, ch)) => {
                out.push(ch);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn reference(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        _ => {
            let digits = name.strip_prefix('#')?;
            let (digits, radix) = match digits.strip_prefix(['x', 'X']) {
                Some(hex) => (hex, 16),
                None => (digits, 10),
            };
            // `from_str_radix` accepts a sign, which a reference cannot have.
            if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            char::from_u32(u32::from_str_radix(digits, radix).ok()?).filter(|&c| c != '\0')?
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HARD: &str = "列_x000A_\0\x0b\x1f\u{fffe}\u{ffff}\t\n\r&<>\"'金额🀄_x41_";
    /// `HARD` without the characters XML cannot carry.
    const LEGAL: &str = "列_x000A_\t\n\r&<>\"'金额🀄_x41_";

    #[test]
    fn each_destination_reads_back_what_was_written() {
        for quote in ['"', '\''] {
            let mut attrs = vec![(attr_any_quote(HARD), LEGAL, false), (xstring_attr_any_quote(HARD), HARD, true)];
            if quote == '"' {
                attrs.extend([(attr(HARD), LEGAL, false), (xstring_attr(HARD), HARD, true)]);
            }
            for (value, want, xstring) in attrs {
                let xml = format!("<a v={quote}{value}{quote}/>");
                let doc = roxmltree::Document::parse(&xml).unwrap();
                let parsed = doc.root_element().attribute("v").unwrap();
                let read = |s| if xstring { crate::xlsx::decode_xstring(s).into_owned() } else { String::from(s) };
                assert_eq!(read(parsed), want, "{xml}");
                // Many readers take the raw attribute and unescape it here.
                assert_eq!(read(&unescape(&value)), want, "{xml}");
            }
        }
        for (value, want, xstring) in [
            (text(HARD), LEGAL, false),
            (text_keep_quotes(HARD), LEGAL, false),
            (xstring_text(HARD).into_owned(), HARD, true),
        ] {
            let xml = format!("<a>{value}</a>");
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let parsed = doc.root_element().text().unwrap();
            let read = if xstring { crate::xlsx::decode_xstring(parsed) } else { parsed.into() };
            assert_eq!(read, want, "{xml}");
        }
    }

    #[test]
    fn escaped_spelling_of_each_destination() {
        let s = "\t\n\r\x01'\"_x0041_";
        assert_eq!(text(s), "\t\n&#13;'&quot;_x0041_");
        assert_eq!(text_keep_quotes(s), "\t\n&#13;'\"_x0041_");
        assert_eq!(attr(s), "&#9;&#10;&#13;'&quot;_x0041_");
        assert_eq!(attr_any_quote(s), "&#9;&#10;&#13;&apos;&quot;_x0041_");
        assert_eq!(xstring_text(s), "\t\n_x000D__x0001_'\"_x005F_x0041_");
        assert_eq!(xstring_attr(s), "_x0009__x000A__x000D__x0001_'&quot;_x005F_x0041_");
        assert_eq!(xstring_attr_any_quote(s), "_x0009__x000A__x000D__x0001_&apos;&quot;_x005F_x0041_");
        assert!(matches!(xstring_text("普通 \"文本\"\n_x"), Cow::Borrowed(_)));
    }

    #[test]
    fn unescape_decodes_references_once_and_keeps_anything_else() {
        assert_eq!(unescape("&#9;&#10;&#13;&#xA;&#X4e2d;&lt;&gt;&quot;&apos;&amp;"), "\t\n\r\n中<>\"'&");
        assert_eq!(unescape("&amp;lt; &amp;#10;"), "&lt; &#10;");
        for literal in ["a & b", "&", "&;", "&#;", "&#x;", "&#+9;", "&#0;", "&#xD800;", "&nbsp;", "&没有分号"] {
            assert_eq!(unescape(literal), literal);
        }
    }

    /// A private copy is how table names lost their line breaks while other parts kept them.
    #[test]
    fn no_other_module_escapes_xml_on_its_own() {
        // Excel's XML Spreadsheet 2003 clipboard writes control characters as decimal references.
        const OWN_FORMAT: &str = "clipboard_xmlss/columns.rs";
        fn visit(dir: &std::path::Path, root: &std::path::Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, root, found);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let name = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                    let source = std::fs::read_to_string(&path).unwrap();
                    if name != "xml_text.rs"
                        && name != OWN_FORMAT
                        && source.lines().any(|l| l.contains("'&'") && l.contains("&amp;"))
                    {
                        found.push(name);
                    }
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = Vec::new();
        visit(&root, &root, &mut found);
        assert!(found.is_empty(), "use crate::xml_text instead of a private escape function: {found:?}");
    }
}
