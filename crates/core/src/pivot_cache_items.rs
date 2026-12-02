use crate::model::{CellText, DateSystem, Value};
use crate::pivot::{GroupBy, member_matches, typed_member_key};
use std::collections::HashMap;
use std::fmt::Write;

// WPS pivot caches store OLE calendar dates, even though their source cells and
// native filter operands use worksheet serials. The two 1900 calendars agree from March.
fn cache_date_iso(sys: DateSystem, serial: f64) -> Option<String> {
    let iso = crate::clipboard_xmlss::serial_to_iso(sys, serial)?;
    if sys.is_1904() || serial >= 61. {
        return Some(iso);
    }
    let (_, time) = iso.split_once('T')?;
    let day = ((serial * 86_400_000.).round() / 86_400_000.).floor() as i64;
    let epoch = crate::formula::functions::days_from_civil(1899, 12, 30);
    let (y, m, d) = crate::formula::functions::civil_from_days(epoch + day);
    Some(format!("{y:04}-{m:02}-{d:02}T{time}"))
}

fn cache_date_serial(sys: DateSystem, raw: &str) -> Option<f64> {
    let (serial, date) = crate::clipboard_xmlss::iso_to_serial(sys, raw)?;
    let ole_offset = !sys.is_1904() && date < (1900, 2, 29);
    Some(if ole_offset { serial + 1. } else { serial })
}

#[derive(Eq, Hash, PartialEq)]
enum CacheKey {
    Missing,
    Number(u64),
    Date(u64),
    Text(CellText),
    Bool(bool),
    Error(crate::formula::ErrKind),
}

impl CacheKey {
    fn from_value(value: &Value, is_date: bool) -> Self {
        match value {
            Value::Empty => Self::Missing,
            Value::Number(n) => {
                let bits = if *n == 0.0 { 0 } else { n.to_bits() };
                if is_date {
                    Self::Date(bits)
                } else {
                    Self::Number(bits)
                }
            }
            Value::Text(s) => Self::Text(s.clone()),
            Value::Bool(b) => Self::Bool(*b),
            Value::Error(e) => Self::Error(*e),
        }
    }
}

/// The cache preserves typed source values. Field settings and report paths use their display labels.
#[derive(Default)]
pub(crate) struct CacheItems {
    pub values: Vec<Value>,
    pub member_keys: Vec<String>,
    is_date: Vec<bool>,
    by_value: HashMap<CacheKey, usize>,
    by_key: HashMap<String, usize>,
}

impl CacheItems {
    pub fn insert(&mut self, value: &Value, is_date: bool) {
        let index = self.values.len();
        if let std::collections::hash_map::Entry::Vacant(entry) =
            self.by_value.entry(CacheKey::from_value(value, is_date))
        {
            entry.insert(index);
            let key = typed_member_key(value, &GroupBy::None, is_date);
            self.by_key.entry(key.clone()).or_insert(index);
            self.member_keys.push(key);
            self.is_date.push(is_date);
            self.values.push(value.clone());
        }
    }

    pub fn index(&self, value: &Value, is_date: bool) -> Option<usize> {
        self.by_value
            .get(&CacheKey::from_value(value, is_date))
            .copied()
    }

    pub fn uses_date_format(&self) -> bool {
        self.is_date.contains(&true)
            && self
                .values
                .iter()
                .zip(&self.is_date)
                .all(|(v, &date)| date || !matches!(v, Value::Number(_)))
    }

    pub fn member_index(&self, saved: &str) -> Option<usize> {
        self.by_key.get(saved).copied().or_else(|| {
            self.member_keys
                .iter()
                .position(|actual| member_matches(actual, saved))
        })
    }

    pub fn append_xml(&self, out: &mut String, sys: DateSystem, grouped_dates: bool) {
        let mut has_blank = false;
        let mut has_text = false;
        let mut has_bool = false;
        let mut has_error = false;
        let mut integers = true;
        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        let mut date_min = f64::INFINITY;
        let mut date_max = f64::NEG_INFINITY;
        for (value, &is_date) in self.values.iter().zip(&self.is_date) {
            match value {
                Value::Empty => has_blank = true,
                Value::Text(_) => has_text = true,
                Value::Bool(_) => has_bool = true,
                Value::Error(_) => has_error = true,
                Value::Number(n) if is_date || grouped_dates => {
                    date_min = date_min.min(*n);
                    date_max = date_max.max(*n);
                }
                Value::Number(n) => {
                    integers &= n.fract() == 0.0;
                    min = min.min(*n);
                    max = max.max(*n);
                }
            }
        }

        out.push_str("<sharedItems");
        let has_numbers = min <= max;
        if date_min <= date_max {
            out.push_str(r#" containsDate="1""#);
            if !has_text && !has_bool && !has_error {
                out.push_str(r#" containsString="0""#);
                if !has_blank {
                    out.push_str(r#" containsSemiMixedTypes="0""#);
                }
            }
            if has_numbers || has_text || has_bool || has_error {
                out.push_str(r#" containsMixedTypes="1""#);
            } else if let (Some(lo), Some(hi)) =
                (cache_date_iso(sys, date_min), cache_date_iso(sys, date_max))
            {
                let _ = write!(out, r#" containsNonDate="0" minDate="{lo}" maxDate="{hi}""#);
            }
        } else {
            let non_numeric = has_text || has_bool || has_error;
            if has_numbers && !non_numeric {
                let _ = write!(
                    out,
                    r#" containsSemiMixedTypes="0" containsString="0" minValue="{min}" maxValue="{max}""#
                );
            } else if [has_numbers, has_text, has_bool, has_error]
                .iter()
                .filter(|&&v| v)
                .count()
                > 1
            {
                out.push_str(r#" containsMixedTypes="1""#);
            }
            if has_numbers {
                let _ = write!(
                    out,
                    r#" containsNumber="1" containsInteger="{}""#,
                    u8::from(integers)
                );
            }
        }
        if has_blank {
            out.push_str(r#" containsBlank="1""#);
        }
        let _ = write!(out, r#" count="{}">"#, self.values.len());
        for (value, &is_date) in self.values.iter().zip(&self.is_date) {
            match value {
                Value::Number(n) => {
                    if (is_date || grouped_dates)
                        && let Some(date) = cache_date_iso(sys, *n)
                    {
                        let _ = write!(out, r#"<d v="{date}"/>"#);
                    } else {
                        let _ = write!(out, r#"<n v="{n}"/>"#);
                    }
                }
                Value::Text(s) => {
                    out.push_str("<s v=\"");
                    super::push_esc(out, s);
                    out.push_str("\"/>");
                }
                Value::Empty => out.push_str("<m/>"),
                Value::Bool(b) => {
                    let _ = write!(out, r#"<b v="{}"/>"#, u8::from(*b));
                }
                Value::Error(e) => {
                    let _ = write!(out, r#"<e v="{}"/>"#, e.text());
                }
            }
        }
        out.push_str("</sharedItems>");
    }
}

pub(crate) fn parse_cache_value(tag: &str, raw: &str, sys: DateSystem) -> Option<Value> {
    Some(match tag {
        "s" => Value::text(raw),
        "n" => raw
            .parse()
            .ok()
            .map(Value::Number)
            .unwrap_or_else(|| Value::text(raw)),
        "d" => cache_date_serial(sys, raw)
            .map(Value::Number)
            .unwrap_or_else(|| Value::text(raw)),
        "b" => Value::Bool(matches!(raw, "1" | "true")),
        "e" => crate::formula::ErrKind::from_text(raw)
            .map(Value::Error)
            .unwrap_or_else(|| Value::text(raw)),
        "m" => Value::Empty,
        _ => return None,
    })
}

pub(crate) fn parse_member(tag: &str, raw: &str, sys: DateSystem) -> Option<String> {
    let value = parse_cache_value(tag, raw, sys)?;
    Some(typed_member_key(&value, &GroupBy::None, tag == "d"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_wps_cache_dates_use_the_ole_calendar() {
        for (serial, iso) in [
            (0., "1899-12-30"),
            (1., "1899-12-31"),
            (2., "1900-01-01"),
            (59., "1900-02-27"),
            (60., "1900-02-28"),
            (61., "1900-03-01"),
        ] {
            let s = format!("{iso}T12:00:00.000");
            assert_eq!(
                cache_date_iso(DateSystem::D1900, serial + 0.5),
                Some(s.clone())
            );
            assert_eq!(cache_date_serial(DateSystem::D1900, &s), Some(serial + 0.5));
        }
        assert_eq!(
            cache_date_iso(DateSystem::D1904, 0.).as_deref(),
            Some("1904-01-01T00:00:00.000")
        );
    }
}
