//! A bracketed identifier is an optional parameter only in a LAMBDA
//! declaration. All other brackets retain their table/external-name meanings.
use super::{formula_call_args, formula_code_mask, formula_id_char, formula_id_start};
use std::borrow::Cow;

pub(crate) fn unprefix<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
    name.get(..prefix.len())
        .filter(|p| p.eq_ignore_ascii_case(prefix))?;
    Some(&name[prefix.len()..])
}

pub(crate) fn declarations(chars: &[char], mask: &[bool]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !mask[i]
            || !formula_id_start(chars[i])
            || (i > 0 && (formula_id_char(chars[i - 1]) || matches!(chars[i - 1], '$' | '!')))
        {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < chars.len() && mask[i] && formula_id_char(chars[i]) {
            i += 1;
        }
        if !matches!(i - start, 6 | 12) {
            continue;
        }
        let token = chars[start..i].iter().collect::<String>();
        if !unprefix(&token, "_xlfn.")
            .unwrap_or(&token)
            .eq_ignore_ascii_case("LAMBDA")
        {
            continue;
        }
        let mut open = i;
        while open < chars.len() && chars[open].is_whitespace() {
            open += 1;
        }
        if chars.get(open) != Some(&'(') {
            continue;
        }
        let args = formula_call_args(chars, mask, open);
        for &(mut s, mut e) in args.iter().take(args.len().saturating_sub(1)) {
            while s < e && chars[s].is_whitespace() {
                s += 1;
            }
            while s < e && chars[e - 1].is_whitespace() {
                e -= 1;
            }
            if s < e {
                ranges.push((s, e));
            }
        }
    }
    ranges.sort_unstable();
    ranges
}

/// Byte ranges of syntactically bracketed parameters, excluding every table column.
pub(crate) fn bracket_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    if !text.contains('[')
        || !text
            .as_bytes()
            .windows(6)
            .any(|w| w.eq_ignore_ascii_case(b"lambda"))
    {
        return Vec::new();
    }
    let chars: Vec<_> = text.chars().collect();
    let offsets: Vec<_> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()))
        .collect();
    declarations(&chars, &formula_code_mask(&chars))
        .into_iter()
        .filter_map(|(s, e)| {
            if e - s < 3 || chars[s] != '[' || chars[e - 1] != ']' {
                return None;
            }
            let name = &chars[s + 1..e - 1];
            (formula_id_start(name[0]) && name.iter().all(|&c| formula_id_char(c)))
                .then_some(offsets[s]..offsets[e])
        })
        .collect()
}

pub(crate) fn encode(text: &str) -> Cow<'_, str> {
    let ranges = bracket_ranges(text);
    if ranges.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 4 * ranges.len());
    let mut copied = 0;
    for range in ranges {
        out.push_str(&text[copied..range.start]);
        out.push_str("_xlop.");
        out.push_str(&text[range.start + 1..range.end - 1]);
        copied = range.end;
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}
