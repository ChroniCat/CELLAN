use crate::model::{DateSystem, Value};
use crate::pivot::{GroupBy, fold_case, member_matches, typed_member_key};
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
    Text(String),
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
            Value::Text(s) => Self::Text(fold_case(s).into_owned()),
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
    /// Calculated items follow the source items from this index on.
    calculated_from: Option<usize>,
}

impl CacheItems {
    /// Returns the item index; text that differs only in letter case shares one item, as in Excel.
    pub fn insert(&mut self, value: &Value, is_date: bool) -> usize {
        let index = self.values.len();
        match self.by_value.entry(CacheKey::from_value(value, is_date)) {
            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(index);
                let key = typed_member_key(value, &GroupBy::None, is_date);
                self.by_key.entry(fold_case(&key).into_owned()).or_insert(index);
                self.member_keys.push(key);
                self.is_date.push(is_date);
                self.values.push(value.clone());
                index
            }
        }
    }

    pub fn insert_calculated(&mut self, name: &str) -> usize {
        let index = self.insert(&Value::text(name), false);
        self.calculated_from.get_or_insert(index);
        index
    }

    pub fn is_calculated(&self, index: usize) -> bool {
        self.calculated_from.is_some_and(|first| index >= first)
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
        self.by_key.get(fold_case(saved).as_ref()).copied().or_else(|| {
            self.member_keys
                .iter()
                .position(|actual| member_matches(actual, saved))
        })
    }

    pub fn append_xml(&self, out: &mut String, sys: DateSystem, grouped_dates: bool) {
        let mut kinds = Kinds::default();
        for (value, &is_date) in self.values.iter().zip(&self.is_date) {
            let as_date = match value {
                Value::Number(n) => (is_date || grouped_dates) && cache_date_iso(sys, *n).is_some(),
                _ => false,
            };
            kinds.add(value, as_date);
        }
        out.push_str("<sharedItems");
        kinds.append_attributes(out, sys);
        let _ = write!(out, r#" count="{}">"#, self.values.len());
        for (index, (value, &is_date)) in self.values.iter().zip(&self.is_date).enumerate() {
            match value {
                Value::Number(n) => {
                    if (is_date || grouped_dates)
                        && let Some(date) = cache_date_iso(sys, *n)
                    {
                        let _ = write!(out, r#"<d v="{date}"/>"#);
                    } else {
                        out.push_str("<n v=\"");
                        super::push_number(out, *n);
                        out.push_str("\"/>");
                    }
                }
                Value::Text(s) => {
                    out.push_str("<s v=\"");
                    super::push_esc(out, s);
                    out.push_str(if self.is_calculated(index) { "\" f=\"1\"/>" } else { "\"/>" });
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

/// Content flags of `<sharedItems>`. Excel rejects the whole workbook when they contradict the
/// items: booleans and errors count as strings, and any blank or string rules out
/// `containsSemiMixedTypes="0"`.
#[derive(Default)]
struct Kinds {
    blank: bool,
    string: bool,
    long_text: bool,
    fraction: bool,
    numbers: Option<(f64, f64)>,
    dates: Option<(f64, f64)>,
}

impl Kinds {
    fn add(&mut self, value: &Value, is_date: bool) {
        let widen = |range: &mut Option<(f64, f64)>, n: f64| {
            *range = Some(range.map_or((n, n), |(lo, hi)| (lo.min(n), hi.max(n))));
        };
        match value {
            Value::Empty => self.blank = true,
            Value::Text(text) => {
                self.string = true;
                self.long_text |= text.len() > 255 && text.encode_utf16().count() > 255;
            }
            Value::Bool(_) | Value::Error(_) => self.string = true,
            Value::Number(n) if is_date => widen(&mut self.dates, *n),
            Value::Number(n) => {
                self.fraction |= n.fract() != 0.0;
                widen(&mut self.numbers, *n);
            }
        }
    }

    fn append_attributes(&self, out: &mut String, sys: DateSystem) {
        let (numbers, dates) = (self.numbers.is_some(), self.dates.is_some());
        if !self.string && !self.blank && (numbers || dates) {
            out.push_str(r#" containsSemiMixedTypes="0""#);
        }
        if !self.string && !numbers && (dates || self.blank) {
            out.push_str(r#" containsNonDate="0""#);
        }
        if dates {
            out.push_str(r#" containsDate="1""#);
        }
        if !self.string && (numbers || dates || self.blank) {
            out.push_str(r#" containsString="0""#);
        }
        if self.blank {
            out.push_str(r#" containsBlank="1""#);
        }
        if [self.string, numbers, dates].iter().filter(|&&kind| kind).count() > 1 {
            out.push_str(r#" containsMixedTypes="1""#);
        }
        if let Some((lo, hi)) = self.dates
            && !numbers
            && let (Some(lo), Some(hi)) = (cache_date_iso(sys, lo), cache_date_iso(sys, hi))
        {
            let _ = write!(out, r#" minDate="{lo}" maxDate="{hi}""#);
        }
        if let Some((lo, hi)) = self.numbers {
            out.push_str(r#" containsNumber="1""#);
            if !self.fraction {
                out.push_str(r#" containsInteger="1""#);
            }
            out.push_str(r#" minValue=""#);
            super::push_number(out, lo);
            out.push_str(r#"" maxValue=""#);
            super::push_number(out, hi);
            out.push('"');
        }
        if self.long_text {
            out.push_str(r#" longText="1""#);
        }
    }
}

/// A column used only for values keeps its numbers in the records.
pub(crate) fn append_numeric_xml(
    out: &mut String, bounds: Option<(f64, f64)>, has_blank: bool, sys: DateSystem,
) {
    let kinds = Kinds { blank: has_blank, numbers: bounds, fraction: true, ..Kinds::default() };
    out.push_str("<sharedItems");
    kinds.append_attributes(out, sys);
    out.push_str("/>");
}

pub(crate) fn parse_cache_value(tag: &str, raw: &str, sys: DateSystem) -> Option<Value> {
    Some(match tag {
        "s" => Value::text(crate::xlsx::decode_xstring(raw).as_ref()),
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

    #[test]
    fn pivot_m15_mixed_date_and_number_and_out_of_range_date_attrs() {
        // 1) Mixed valid date + plain integer emits BOTH containsDate="1" AND containsNumber/minValue/maxValue
        let mut mixed = CacheItems::default();
        mixed.insert(&Value::Number(45658.0), true); // 2025-01-01
        mixed.insert(&Value::Number(42.0), false);
        let mut xml = String::new();
        mixed.append_xml(&mut xml, DateSystem::D1900, false);
        assert!(xml.contains(r#"<d v="2025-01-01T00:00:00.000"/>"#), "{xml}");
        assert!(xml.contains(r#"<n v="42"/>"#), "{xml}");
        assert!(xml.contains(r#"containsDate="1""#), "{xml}");
        assert!(xml.contains(r#"containsMixedTypes="1""#), "{xml}");
        assert!(xml.contains(r#"containsNumber="1""#), "{xml}");
        assert!(xml.contains(r#"containsInteger="1""#), "{xml}");
        assert!(xml.contains(r#"minValue="42""#), "{xml}");
        assert!(xml.contains(r#"maxValue="42""#), "{xml}");
        assert!(!xml.contains(r#"containsNonDate="0""#), "{xml}");

        // 2) Out-of-range date-formatted serial (-5.0) falls back to <n>, so attributes must NOT claim containsDate/containsNonDate="0"
        let mut bad_date = CacheItems::default();
        bad_date.insert(&Value::Number(-5.0), true);
        let mut xml_bad = String::new();
        bad_date.append_xml(&mut xml_bad, DateSystem::D1900, false);
        assert!(xml_bad.contains(r#"<n v="-5"/>"#), "{xml_bad}");
        assert!(!xml_bad.contains("<d "), "{xml_bad}");
        assert!(!xml_bad.contains(r#"containsDate="1""#), "{xml_bad}");
        assert!(!xml_bad.contains(r#"containsNonDate="0""#), "{xml_bad}");
        assert!(xml_bad.contains(r#"containsNumber="1""#), "{xml_bad}");
        assert!(xml_bad.contains(r#"minValue="-5""#), "{xml_bad}");
        assert!(xml_bad.contains(r#"maxValue="-5""#), "{xml_bad}");

        // 3) Mixed valid date + out-of-range date-formatted fraction (-5.5) emits both without containsInteger
        let mut mixed_bad = CacheItems::default();
        mixed_bad.insert(&Value::Number(45658.0), true);
        mixed_bad.insert(&Value::Number(-5.5), true);
        let mut xml_mb = String::new();
        mixed_bad.append_xml(&mut xml_mb, DateSystem::D1900, false);
        assert!(xml_mb.contains(r#"<d v="2025-01-01T00:00:00.000"/>"#), "{xml_mb}");
        assert!(xml_mb.contains(r#"<n v="-5.5"/>"#), "{xml_mb}");
        assert!(xml_mb.contains(r#"containsDate="1""#), "{xml_mb}");
        assert!(xml_mb.contains(r#"containsMixedTypes="1""#), "{xml_mb}");
        assert!(xml_mb.contains(r#"containsNumber="1""#), "{xml_mb}");
        assert!(!xml_mb.contains(r#"containsInteger="1""#), "{xml_mb}");
        assert!(xml_mb.contains(r#"minValue="-5.5""#), "{xml_mb}");
        assert!(xml_mb.contains(r#"maxValue="-5.5""#), "{xml_mb}");
    }
}
