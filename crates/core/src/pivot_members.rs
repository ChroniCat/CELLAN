use std::borrow::Cow;
use std::collections::HashSet;
use std::hash::BuildHasher;

use super::{GroupBy, group_key};
use crate::{formula::ErrKind, model::Value};

// Settings and drill paths historically held display strings. Prefix only values
// whose display can collide, escaping text that begins with the prefix itself.
const PREFIX: &str = "\u{e000}pt:";
const BLANK: &str = "(空白)";

/// Letter-case folding used to identify members. Excel treats `abc` and `ABC` as one item, while
/// accents and full-width forms stay distinct.
pub fn fold_case(text: &str) -> Cow<'_, str> {
    if text.chars().all(|c| {
        let mut lower = c.to_lowercase();
        lower.next() == Some(c) && lower.next().is_none()
    }) {
        return text.into();
    }
    text.chars().flat_map(char::to_lowercase).collect::<String>().into()
}

fn text_needs_tag(text: &str) -> bool {
    text.is_empty()
        || text == BLANK
        || text.starts_with(PREFIX)
        || matches!(text, "TRUE" | "FALSE")
        || text.parse::<f64>().is_ok()
        || ErrKind::from_text(text).is_some()
}

pub(crate) fn legacy_ambiguous(key: &str) -> bool {
    matches!(tagged(key), Some((b'n', _))) || tagged(key).is_none() && text_needs_tag(key)
}

pub fn member_key(value: &Value, group: &GroupBy) -> String {
    typed_member_key(value, group, false)
}

pub fn typed_member_key(value: &Value, group: &GroupBy, date: bool) -> String {
    if *group != GroupBy::None {
        let label = if let GroupBy::Manual(items) = group {
            let key = typed_member_key(value, &GroupBy::None, date);
            items
                .get(&key)
                .or_else(|| {
                    items
                        .iter()
                        .find(|(saved, _)| member_matches(&key, saved))
                        .map(|(_, v)| v)
                })
                .cloned()
                .unwrap_or_else(|| value.display())
        } else {
            group_key(value, group)
        };
        return if label.is_empty() {
            BLANK.to_owned()
        } else if label.starts_with(PREFIX) {
            format!("{PREFIX}s{label}")
        } else {
            label
        };
    }
    match value {
        Value::Number(n) => {
            let tag = if date { 'd' } else { 'g' };
            format!("{PREFIX}{tag}{}", if *n == 0.0 { 0.0 } else { *n })
        }
        Value::Bool(b) => format!("{PREFIX}b{}", if *b { "TRUE" } else { "FALSE" }),
        Value::Error(e) => format!("{PREFIX}e{}", e.text()),
        Value::Empty => format!("{PREFIX}m"),
        Value::Text(t) if text_needs_tag(t) => format!("{PREFIX}s{t}"),
        Value::Text(t) => t.to_string(),
    }
}

fn tagged(key: &str) -> Option<(u8, &str)> {
    let rest = key.strip_prefix(PREFIX)?;
    let tag = *rest.as_bytes().first()?;
    matches!(tag, b's' | b'b' | b'n' | b'g' | b'd' | b'e' | b'm').then(|| (tag, &rest[1..]))
}

pub fn member_caption(key: &str) -> Cow<'_, str> {
    match tagged(key) {
        Some((b'm', _)) | Some((b's', "")) => BLANK.into(),
        Some((b'n' | b'g' | b'd', raw)) => raw
            .parse::<f64>()
            .ok()
            .map(crate::model::format_number)
            .map(Cow::Owned)
            .unwrap_or_else(|| raw.into()),
        Some((_, raw)) => raw.into(),
        None => key.into(),
    }
}

/// New keys select exactly one source type, while older untagged settings select
/// every member that used to share their caption.
pub fn member_matches(actual: &str, saved: &str) -> bool {
    actual == saved
        || matches!((tagged(actual), tagged(saved)), (Some((b'g' | b'd', a)), Some((b'n', b))) if a == b)
        || (tagged(actual).is_some() && tagged(saved).is_none() && member_caption(actual) == saved)
}

pub fn member_is_selected<S: BuildHasher>(actual: &str, selected: &HashSet<&str, S>) -> bool {
    if selected.is_empty() {
        return false;
    }
    if selected.contains(actual) {
        return true;
    }
    if tagged(actual).is_none() {
        return false;
    }
    if let Some((b'g' | b'd', raw)) = tagged(actual)
        && selected.contains(format!("{PREFIX}n{raw}").as_str())
    {
        return true;
    }
    let caption = member_caption(actual);
    tagged(&caption).is_none() && selected.contains(caption.as_ref())
}

/// Selections outlive the first spelling of a text item in the source.
/// Keep the original keys for legacy captions, and fold only text. In
/// particular a date and a number with the same serial remain distinct.
#[derive(Default)]
pub struct MemberSelection<'a> {
    exact: crate::sort_filter::FxHashSet<&'a str>,
    text: crate::sort_filter::FxHashSet<Cow<'a, str>>,
}

fn text_identity(key: &str) -> Option<Cow<'_, str>> {
    match tagged(key) {
        None => Some(fold_case(key)),
        Some((b's', text)) => Some(fold_case(text)),
        _ => None,
    }
}

impl<'a> FromIterator<&'a str> for MemberSelection<'a> {
    fn from_iter<I: IntoIterator<Item = &'a str>>(iter: I) -> Self {
        let mut out = Self::default();
        for key in iter {
            out.exact.insert(key);
            if let Some(text) = text_identity(key) {
                out.text.insert(text);
            }
        }
        out
    }
}

impl MemberSelection<'_> {
    pub fn is_empty(&self) -> bool {
        self.exact.is_empty()
    }

    pub fn contains(&self, key: &str) -> bool {
        member_is_selected(key, &self.exact)
            || (!self.text.is_empty() && text_identity(key).is_some_and(|t| self.text.contains(&t)))
    }
}

pub fn member_number(key: &str) -> Option<f64> {
    tagged(key).and_then(|(tag, raw)| {
        matches!(tag, b'n' | b'g' | b'd')
            .then(|| raw.parse().ok())
            .flatten()
    })
}

pub fn member_date(key: &str) -> Option<f64> {
    tagged(key).and_then(|(tag, raw)| (tag == b'd').then(|| raw.parse().ok()).flatten())
}

pub(crate) fn legacy_number_key(serial: f64) -> String {
    format!("{PREFIX}n{serial}")
}

pub(crate) fn typed_member_value(key: &str) -> Option<Value> {
    match tagged(key)? {
        (b'n' | b'g' | b'd', raw) => raw.parse().ok().map(Value::Number),
        (b'b', raw) => Some(Value::Bool(raw == "TRUE")),
        (b'e', raw) => ErrKind::from_text(raw).map(Value::Error),
        _ => None,
    }
}

/// WPS sorts numeric members before text, followed by booleans, errors and blanks.
pub(crate) fn member_class(key: &str) -> u8 {
    match tagged(key) {
        Some((b'n' | b'g', _)) => 0,
        Some((b'd', _)) => 1,
        Some((b'b', _)) => 3,
        Some((b'e', _)) => 4,
        Some((b'm', _)) => 5,
        _ => 2,
    }
}
