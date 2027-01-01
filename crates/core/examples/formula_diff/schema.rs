use anyhow::{Context, Result, anyhow, bail};
use serde::de::{self, Deserializer};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use sheetcore::formula::ErrKind;
use sheetcore::model::Value;
use std::collections::BTreeMap;

pub const ENGINE_NAME: &str = "cellan";
pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Canonical Excel error codes accepted across CELLAN / Excel / WPS / compare_recalculated.py.
pub fn canonical_error_code(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "#NULL!" | "#NULL" => Some("#NULL!"),
        "#DIV/0!" | "#DIV0" => Some("#DIV/0!"),
        "#VALUE!" | "#VALUE" => Some("#VALUE!"),
        "#REF!" | "#REF" => Some("#REF!"),
        "#NAME?" | "#NAME" => Some("#NAME?"),
        "#NUM!" | "#NUM" => Some("#NUM!"),
        "#N/A" | "#NA" => Some("#N/A"),
        "#SPILL!" | "#SPILL" => Some("#SPILL!"),
        "#CALC!" | "#CALC" => Some("#CALC!"),
        "#FIELD!" | "#FIELD" => Some("#FIELD!"),
        "#GETTING_DATA" | "#GETTINGDATA" => Some("#GETTING_DATA"),
        "#BLOCKED!" | "#BLOCKED" => Some("#BLOCKED!"),
        "#CONNECT!" | "#CONNECT" => Some("#CONNECT!"),
        "#UNKNOWN!" | "#UNKNOWN" => Some("#UNKNOWN!"),
        "#BUSY!" | "#BUSY" => Some("#BUSY!"),
        "#TIMEOUT!" | "#TIMEOUT" => Some("#TIMEOUT!"),
        _ => None,
    }
}

/// Unified typed cell/formula value matching Schema v1 (#7/#8/#9/#13).
#[derive(Clone, Debug, PartialEq)]
pub enum ValueObj {
    Blank,
    Number(f64),
    NonFinite(String),
    String(String),
    Boolean(bool),
    Error {
        value: String,
        detail: Option<String>,
    },
    Lambda(String),
    Uncalculated,
    Array {
        rows: usize,
        cols: usize,
        value: Vec<Vec<ValueObj>>,
    },
}

impl ValueObj {
    pub fn number(n: f64) -> Self {
        if n.is_nan() {
            Self::NonFinite("NaN".to_string())
        } else if n.is_infinite() {
            Self::NonFinite(if n.is_sign_positive() {
                "Inf".to_string()
            } else {
                "-Inf".to_string()
            })
        } else if n == 0.0 {
            Self::Number(0.0)
        } else {
            Self::Number(n)
        }
    }

    pub fn from_model_value(val: &Value, is_circular: bool) -> Self {
        match val {
            Value::Empty => Self::Blank,
            Value::Number(n) => Self::number(*n),
            Value::Text(s) => Self::String(s.to_string()),
            Value::Bool(b) => Self::Boolean(*b),
            Value::Error(e) => {
                let detail = if is_circular || matches!(e, ErrKind::Circular) {
                    Some("circular".to_string())
                } else {
                    None
                };
                Self::Error {
                    value: e.text().to_string(),
                    detail,
                }
            }
        }
    }

    /// Convert a pre-recalc cached value from a formula cell.
    /// `Value::Empty` on a formula cell loaded from XLSX/XLS means no cached `<v>` was present.
    pub fn from_cached_formula_value(val: &Value) -> Self {
        match val {
            Value::Empty => Self::Uncalculated,
            other => Self::from_model_value(other, false),
        }
    }

    pub fn to_model_value(&self) -> Result<Value> {
        match self {
            ValueObj::Blank | ValueObj::Uncalculated => Ok(Value::Empty),
            ValueObj::Number(n) => Ok(Value::Number(if *n == 0.0 { 0.0 } else { *n })),
            ValueObj::NonFinite(_) => Ok(Value::Error(ErrKind::Num)),
            ValueObj::String(s) => Ok(Value::Text(s.as_str().into())),
            ValueObj::Boolean(b) => Ok(Value::Bool(*b)),
            ValueObj::Error { value, .. } => {
                let canon = canonical_error_code(value).unwrap_or(value.as_str());
                let kind = ErrKind::from_text(canon)
                    .ok_or_else(|| anyhow!("unsupported sheetcore ErrKind literal: {value}"))?;
                Ok(Value::Error(kind))
            }
            ValueObj::Lambda(_) => Ok(Value::Error(ErrKind::Calc)),
            ValueObj::Array { .. } => bail!("cannot store array ValueObj directly in a single scalar cell"),
        }
    }

    #[allow(dead_code)]
    pub fn type_name(&self) -> &'static str {
        match self {
            ValueObj::Blank => "blank",
            ValueObj::Number(_) => "number",
            ValueObj::NonFinite(_) => "nonfinite",
            ValueObj::String(_) => "string",
            ValueObj::Boolean(_) => "boolean",
            ValueObj::Error { .. } => "error",
            ValueObj::Lambda(_) => "lambda",
            ValueObj::Uncalculated => "uncalculated",
            ValueObj::Array { .. } => "array",
        }
    }

    pub fn short_tag(&self) -> String {
        match self {
            ValueObj::Blank => "blank".to_string(),
            ValueObj::Number(_) => "number".to_string(),
            ValueObj::NonFinite(s) => format!("nonfinite({s})"),
            ValueObj::String(s) if s.is_empty() => "string(\"\")".to_string(),
            ValueObj::String(_) => "string".to_string(),
            ValueObj::Boolean(b) => format!("boolean({b})"),
            ValueObj::Error { value, .. } => format!("error({value})"),
            ValueObj::Lambda(_) => "lambda".to_string(),
            ValueObj::Uncalculated => "uncalculated".to_string(),
            ValueObj::Array { rows, cols, .. } => format!("array({rows}x{cols})"),
        }
    }

    /// Normalize 1x1 array to scalar; multi-cell arrays remain `ValueObj::Array`.
    #[allow(dead_code)]
    pub fn from_matrix(matrix: Vec<Vec<ValueObj>>) -> Self {
        let rows = matrix.len();
        let cols = matrix.first().map_or(0, Vec::len);
        if rows == 1 && cols == 1 {
            matrix
                .into_iter()
                .next()
                .and_then(|r| r.into_iter().next())
                .unwrap_or(ValueObj::Blank)
        } else {
            ValueObj::Array {
                rows,
                cols,
                value: matrix,
            }
        }
    }
}

impl Serialize for ValueObj {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            ValueObj::Blank => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "blank")?;
                map.serialize_entry("value", &Option::<()>::None)?;
                map.end()
            }
            ValueObj::Number(n) => {
                let norm = if *n == 0.0 { 0.0 } else { *n };
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "number")?;
                map.serialize_entry("value", &norm)?;
                map.end()
            }
            ValueObj::NonFinite(s) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "nonfinite")?;
                map.serialize_entry("value", s)?;
                map.end()
            }
            ValueObj::String(s) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "string")?;
                map.serialize_entry("value", s)?;
                map.end()
            }
            ValueObj::Boolean(b) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "boolean")?;
                map.serialize_entry("value", b)?;
                map.end()
            }
            ValueObj::Error { value, detail } => {
                let len = if detail.is_some() { 3 } else { 2 };
                let mut map = serializer.serialize_map(Some(len))?;
                map.serialize_entry("type", "error")?;
                map.serialize_entry("value", value)?;
                if let Some(d) = detail {
                    map.serialize_entry("detail", d)?;
                }
                map.end()
            }
            ValueObj::Lambda(s) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "lambda")?;
                map.serialize_entry("value", s)?;
                map.end()
            }
            ValueObj::Uncalculated => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "uncalculated")?;
                map.serialize_entry("value", &Option::<()>::None)?;
                map.end()
            }
            ValueObj::Array { rows, cols, value } => {
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry("type", "array")?;
                map.serialize_entry("rows", rows)?;
                map.serialize_entry("cols", cols)?;
                map.serialize_entry("value", value)?;
                map.end()
            }
        }
    }
}

#[derive(Deserialize)]
struct RawValueObj {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    value: serde_json::Value,
    #[serde(default)]
    rows: Option<usize>,
    #[serde(default)]
    cols: Option<usize>,
    #[serde(default)]
    detail: Option<String>,
}

impl<'de> Deserialize<'de> for ValueObj {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = RawValueObj::deserialize(deserializer)?;
        match raw.kind.as_str() {
            "blank" => Ok(ValueObj::Blank),
            "uncalculated" => Ok(ValueObj::Uncalculated),
            "number" => {
                let n = raw
                    .value
                    .as_f64()
                    .ok_or_else(|| de::Error::custom("number value must be numeric"))?;
                Ok(ValueObj::number(n))
            }
            "nonfinite" => {
                let s = raw
                    .value
                    .as_str()
                    .unwrap_or("NaN")
                    .to_string();
                Ok(ValueObj::NonFinite(s))
            }
            "string" => {
                let s = raw
                    .value
                    .as_str()
                    .ok_or_else(|| de::Error::custom("string value must be a JSON string"))?
                    .to_string();
                Ok(ValueObj::String(s))
            }
            "boolean" => {
                let b = raw
                    .value
                    .as_bool()
                    .ok_or_else(|| de::Error::custom("boolean value must be true/false"))?;
                Ok(ValueObj::Boolean(b))
            }
            "error" => {
                let s = raw
                    .value
                    .as_str()
                    .ok_or_else(|| de::Error::custom("error value must be a string"))?;
                let canon = canonical_error_code(s)
                    .map(str::to_string)
                    .unwrap_or_else(|| s.trim().to_ascii_uppercase());
                Ok(ValueObj::Error {
                    value: canon,
                    detail: raw.detail,
                })
            }
            "lambda" => {
                let s = raw
                    .value
                    .as_str()
                    .unwrap_or("<LAMBDA>")
                    .to_string();
                Ok(ValueObj::Lambda(s))
            }
            "array" => {
                let matrix: Vec<Vec<ValueObj>> = serde_json::from_value(raw.value)
                    .map_err(|e| de::Error::custom(format!("invalid array matrix: {e}")))?;
                let rows = raw.rows.unwrap_or(matrix.len());
                let cols = raw
                    .cols
                    .unwrap_or_else(|| matrix.first().map_or(0, Vec::len));
                Ok(ValueObj::Array {
                    rows,
                    cols,
                    value: matrix,
                })
            }
            other => Err(de::Error::custom(format!("unknown ValueObj type: {other}"))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompareOutcome {
    ExactMatch,
    TolMatch,
    NonFinite(String),
    TypeDiff(String),
    ErrorDiff(String),
    ValueDiff(String),
}

impl CompareOutcome {
    pub fn is_match(&self) -> bool {
        matches!(self, Self::ExactMatch | Self::TolMatch)
    }

    pub fn status_str(&self) -> &'static str {
        match self {
            Self::ExactMatch => "exact_match",
            Self::TolMatch => "tol_match",
            Self::NonFinite(_) => "nonfinite",
            Self::TypeDiff(_) => "type_diff",
            Self::ErrorDiff(_) => "error_diff",
            Self::ValueDiff(_) => "value_diff",
        }
    }

    pub fn diff_pattern(&self) -> Option<&str> {
        match self {
            Self::ExactMatch | Self::TolMatch => None,
            Self::NonFinite(p)
            | Self::TypeDiff(p)
            | Self::ErrorDiff(p)
            | Self::ValueDiff(p) => Some(p.as_str()),
        }
    }
}

pub fn compare_values(
    expected: &ValueObj,
    actual: &ValueObj,
    abs_tol: f64,
    rel_tol: f64,
) -> CompareOutcome {
    if matches!(expected, ValueObj::NonFinite(_)) || matches!(actual, ValueObj::NonFinite(_)) {
        return CompareOutcome::NonFinite(format!(
            "{}_vs_{}",
            expected.short_tag(),
            actual.short_tag()
        ));
    }
    match (expected, actual) {
        (ValueObj::Blank, ValueObj::Blank) => CompareOutcome::ExactMatch,
        (ValueObj::Boolean(a), ValueObj::Boolean(b)) => {
            if a == b {
                CompareOutcome::ExactMatch
            } else {
                CompareOutcome::ValueDiff(format!("bool({a}_vs_{b})"))
            }
        }
        (ValueObj::String(a), ValueObj::String(b)) => {
            if a == b {
                CompareOutcome::ExactMatch
            } else if a.is_empty() || b.is_empty() {
                CompareOutcome::ValueDiff("empty_string_vs_nonempty".to_string())
            } else if a.eq_ignore_ascii_case(b) {
                CompareOutcome::ValueDiff("string_case_diff".to_string())
            } else if a.trim() == b.trim() {
                CompareOutcome::ValueDiff("string_whitespace_diff".to_string())
            } else {
                CompareOutcome::ValueDiff("string_content_diff".to_string())
            }
        }
        (ValueObj::Error { value: a, .. }, ValueObj::Error { value: b, .. }) => {
            if a.eq_ignore_ascii_case(b) {
                CompareOutcome::ExactMatch
            } else {
                CompareOutcome::ErrorDiff(format!("{a}_vs_{b}"))
            }
        }
        (ValueObj::Number(a), ValueObj::Number(b)) => {
            let na = if *a == 0.0 { 0.0 } else { *a };
            let nb = if *b == 0.0 { 0.0 } else { *b };
            if na.to_bits() == nb.to_bits() {
                return CompareOutcome::ExactMatch;
            }
            let diff = (na - nb).abs();
            let scale = na.abs().max(nb.abs());
            let limit = abs_tol.max(rel_tol * scale);
            if diff <= limit {
                CompareOutcome::TolMatch
            } else {
                let bucket = if (na == 0.0) != (nb == 0.0) {
                    "number_zero_vs_nonzero"
                } else if na.signum() != nb.signum() && na != 0.0 && nb != 0.0 {
                    "number_sign_flip"
                } else if scale > 0.0 && diff / scale <= 1e-4 {
                    "number_small_rel_diff"
                } else if scale > 0.0 && diff / scale <= 1e-1 {
                    "number_medium_rel_diff"
                } else {
                    "number_large_diff"
                };
                CompareOutcome::ValueDiff(bucket.to_string())
            }
        }
        (ValueObj::Lambda(_), ValueObj::Lambda(_)) => CompareOutcome::ExactMatch,
        (
            ValueObj::Array {
                rows: r1,
                cols: c1,
                value: m1,
            },
            ValueObj::Array {
                rows: r2,
                cols: c2,
                value: m2,
            },
        ) => {
            if r1 != r2 || c1 != c2 {
                return CompareOutcome::ValueDiff(format!("array_shape({r1}x{c1}_vs_{r2}x{c2})"));
            }
            let mut had_tol = false;
            for ri in 0..*r1 {
                for ci in 0..*c1 {
                    let v1 = m1.get(ri).and_then(|r| r.get(ci)).unwrap_or(&ValueObj::Blank);
                    let v2 = m2.get(ri).and_then(|r| r.get(ci)).unwrap_or(&ValueObj::Blank);
                    match compare_values(v1, v2, abs_tol, rel_tol) {
                        CompareOutcome::ExactMatch => {}
                        CompareOutcome::TolMatch => had_tol = true,
                        other => return other,
                    }
                }
            }
            if had_tol {
                CompareOutcome::TolMatch
            } else {
                CompareOutcome::ExactMatch
            }
        }
        (a, b) => CompareOutcome::TypeDiff(format!("{}_vs_{}", a.short_tag(), b.short_tag())),
    }
}

/// Deserialize `Vec<T>` treating JSON `null` as empty `Vec`.
pub fn vec_or_null<'de, D, T>(deserializer: D) -> std::result::Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

// ---------------------------------------------------------------- Coordinate helpers

pub fn parse_col_letters(s: &str) -> Result<u32> {
    let t = s.trim().trim_start_matches('$');
    if t.is_empty() || t.len() > 3 || !t.bytes().all(|b| b.is_ascii_alphabetic()) {
        bail!("invalid column letters: {s}");
    }
    let mut col = 0u32;
    for b in t.bytes() {
        col = col * 26 + u32::from(b.to_ascii_uppercase() - b'A' + 1);
    }
    if col == 0 || col > sheetcore::sync::MAX_COLS {
        bail!("column out of range: {s}");
    }
    Ok(col - 1)
}

/// Parse A1 coordinate (with optional `$`) to 0-based `(row, col)`.
pub fn parse_a1(s: &str) -> Result<(u32, u32)> {
    let trimmed = s.trim();
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    if bytes.get(i) == Some(&b'$') {
        i += 1;
    }
    let col_start = i;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i == col_start {
        bail!("invalid A1 cell reference: {s}");
    }
    let col = parse_col_letters(&trimmed[col_start..i])?;
    if bytes.get(i) == Some(&b'$') {
        i += 1;
    }
    let row_str = &trimmed[i..];
    if row_str.is_empty() || !row_str.bytes().all(|b| b.is_ascii_digit()) {
        bail!("invalid A1 row in cell reference: {s}");
    }
    let row_1based: u32 = row_str
        .parse()
        .with_context(|| format!("row number overflow in {s}"))?;
    if row_1based == 0 || row_1based > sheetcore::sync::MAX_ROWS {
        bail!("row out of range in {s}");
    }
    Ok((row_1based - 1, col))
}

/// Parse single cell (`A1`) or range (`A1:C5`) to 0-based `(r1, c1, r2, c2)`.
pub fn parse_range(s: &str) -> Result<(u32, u32, u32, u32)> {
    let trimmed = s.trim();
    if let Some((a, b)) = trimmed.split_once(':') {
        let (r1, c1) = parse_a1(a)?;
        let (r2, c2) = parse_a1(b)?;
        Ok((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
    } else {
        let (r, c) = parse_a1(trimmed)?;
        Ok((r, c, r, c))
    }
}

/// Parse either 1-based column number (`1..=16384`) or column letters (`"A"`..`"XFD"`) to 0-based col.
pub fn parse_col_spec(v: &serde_json::Value) -> Result<u32> {
    if let Some(n) = v.as_u64() {
        if n == 0 || n > u64::from(sheetcore::sync::MAX_COLS) {
            bail!("1-based column index out of range: {n}");
        }
        return Ok((n - 1) as u32);
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.bytes().all(|b| b.is_ascii_digit()) {
            let n: u32 = trimmed
                .parse()
                .with_context(|| format!("invalid column number: {s}"))?;
            if n == 0 || n > sheetcore::sync::MAX_COLS {
                bail!("1-based column index out of range: {n}");
            }
            return Ok(n - 1);
        }
        return parse_col_letters(trimmed);
    }
    bail!("column specifier must be a 1-based integer or column letter, got: {v}")
}

pub fn format_sheet_cell(sheet: &str, row: u32, col: u32) -> String {
    format!("{sheet}!{}", sheetcore::model::cell_name(row, col))
}

pub fn normalize_formula(formula: &str) -> String {
    let trimmed = formula.trim();
    if trimmed.starts_with('=') {
        trimmed.to_string()
    } else {
        format!("={trimmed}")
    }
}

// ---------------------------------------------------------------- cases.jsonl & actual.jsonl

/// Flexible cell setup entry accepting:
/// - `{"sheet": "Eval", "cell": "B1", "value": {"type": "number", "value": 10}}`
/// - `{"sheet": "Eval", "cell": "B1", "type": "number", "value": 10}`
/// - `{"sheet": "Eval", "cell": "B1", "formula": "=1+2"}`
#[derive(Clone, Debug)]
pub struct CellSetup {
    pub sheet: Option<String>,
    pub cell: String,
    pub value: Option<ValueObj>,
    pub formula: Option<String>,
    pub format: Option<String>,
    pub is_array: bool,
}

#[derive(Deserialize)]
struct RawCellSetup {
    #[serde(default)]
    sheet: Option<String>,
    cell: String,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    value: Option<serde_json::Value>,
    #[serde(default)]
    formula: Option<String>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    is_array: bool,
}

impl<'de> Deserialize<'de> for CellSetup {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = RawCellSetup::deserialize(deserializer)?;
        let value = if let Some(kind) = raw.kind {
            let v = serde_json::json!({
                "type": kind,
                "value": raw.value.unwrap_or(serde_json::Value::Null),
            });
            Some(serde_json::from_value::<ValueObj>(v).map_err(de::Error::custom)?)
        } else if let Some(val) = raw.value {
            if val.is_null() {
                None
            } else if val.is_object() && val.get("type").is_some() {
                Some(serde_json::from_value::<ValueObj>(val).map_err(de::Error::custom)?)
            } else if let Some(b) = val.as_bool() {
                Some(ValueObj::Boolean(b))
            } else if let Some(n) = val.as_f64() {
                Some(ValueObj::number(n))
            } else if let Some(s) = val.as_str() {
                if let Some(err) = canonical_error_code(s) {
                    Some(ValueObj::Error {
                        value: err.to_string(),
                        detail: None,
                    })
                } else {
                    Some(ValueObj::String(s.to_string()))
                }
            } else {
                return Err(de::Error::custom(format!(
                    "unsupported setup value shape for cell {}",
                    raw.cell
                )));
            }
        } else {
            None
        };
        Ok(CellSetup {
            sheet: raw.sheet,
            cell: raw.cell,
            value,
            formula: raw.formula,
            format: raw.format,
            is_array: raw.is_array,
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct HiddenRowsSpec {
    #[serde(default)]
    pub sheet: Option<String>,
    #[serde(default)]
    pub rows: Vec<u32>, // 1-based row numbers
    #[serde(default)]
    pub kind: Option<String>, // "user" (default) | "filter"
}

#[derive(Clone, Debug, Deserialize)]
pub struct DefinedNameSpec {
    pub name: String,
    #[serde(default)]
    pub sheet: Option<String>,
    pub formula: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Deserialize)]
pub struct CaseRecord {
    pub id: String,
    pub formula: String,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub function: Option<String>,
    #[serde(default, deserialize_with = "vec_or_null")]
    pub functions: Vec<String>,
    #[serde(default)]
    pub is_array: bool,
    #[serde(default)]
    pub cse_range: Option<String>,
    #[serde(default)]
    pub max_rows: Option<usize>,
    #[serde(default)]
    pub max_cols: Option<usize>,
    #[serde(default)]
    pub sheet: Option<String>,
    #[serde(default)]
    pub cell: Option<String>,
    #[serde(default)]
    pub isolated: bool,
    #[serde(default)]
    pub position_sensitive: bool,
    #[serde(default)]
    pub volatile: bool,
    #[serde(default)]
    pub tol_class: Option<String>,
    #[serde(default, deserialize_with = "vec_or_null")]
    pub tags: Vec<String>,
    #[serde(default, alias = "inputs", deserialize_with = "vec_or_null")]
    pub setup: Vec<CellSetup>,
    #[serde(default, deserialize_with = "vec_or_null")]
    pub hidden_rows: Vec<HiddenRowsSpec>,
    #[serde(default, deserialize_with = "vec_or_null")]
    pub names: Vec<DefinedNameSpec>,
    #[serde(default)]
    pub date_system: Option<String>,
    #[serde(default)]
    pub abs_tol: Option<f64>,
    #[serde(default)]
    pub rel_tol: Option<f64>,
    #[serde(default)]
    pub expected: Option<ValueObj>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActualRecord {
    pub id: String,
    pub engine: String,
    pub engine_version: String,
    pub formula: String,
    pub function: String,
    pub volatile: bool,
    pub status: String,
    pub result: Option<ValueObj>,
    pub display: Option<String>,
    pub formula_written: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_coord: Option<String>,
    pub spill_shape: [usize; 2],
    pub guard_clean: bool,
    pub spill_truncated: bool,
    pub circular: bool,
    pub elapsed_us: u64,
    pub error_msg: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActualMeta {
    pub engine: String,
    pub engine_version: String,
    pub available: bool,
    pub formula2_supported: bool,
    pub has_spill_supported: bool,
    pub date1904: bool,
    pub fixture: Option<String>,
    pub cases_path: String,
    pub output_path: String,
    pub total_cases: usize,
    pub ok_cases: usize,
    pub error_cases: usize,
    pub elapsed_ms: u64,
}

// ---------------------------------------------------------------- stateful plan & snapshots

#[derive(Clone, Debug, Deserialize)]
pub struct StatefulSheetSpec {
    pub name: String,
    #[serde(default, deserialize_with = "vec_or_null")]
    pub cells: Vec<CellSetup>,
    #[serde(default, deserialize_with = "vec_or_null")]
    pub hidden_rows: Vec<u32>, // 1-based user hidden rows
    #[serde(default, deserialize_with = "vec_or_null")]
    pub filter_hidden_rows: Vec<u32>, // 1-based filter hidden rows
}

#[allow(dead_code)]
#[derive(Clone, Debug, Deserialize)]
pub struct StatefulWatchCell {
    pub sheet: String,
    pub cell: String,
    #[serde(default)]
    pub is_array: bool,
    #[serde(default)]
    pub max_rows: Option<usize>,
    #[serde(default)]
    pub max_cols: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct StatefulWatchRange {
    pub sheet: String,
    pub range: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Deserialize)]
pub struct StatefulPlan {
    #[serde(alias = "id")]
    pub plan_id: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub workbook: Option<String>,
    #[serde(default)]
    pub date_system: Option<String>,
    #[serde(default, deserialize_with = "vec_or_null")]
    pub sheets: Vec<StatefulSheetSpec>,
    #[serde(default, deserialize_with = "vec_or_null")]
    pub names: Vec<DefinedNameSpec>,
    #[serde(default, deserialize_with = "vec_or_null")]
    pub watch: Vec<StatefulWatchCell>,
    #[serde(default, alias = "watches", deserialize_with = "vec_or_null")]
    pub watch_ranges: Vec<StatefulWatchRange>,
    #[serde(default, deserialize_with = "vec_or_null")]
    pub steps: Vec<StatefulStep>,
}

#[derive(Clone, Debug)]
pub struct StatefulStep {
    pub step: u32,
    pub name: String,
    pub ops: Vec<StatefulOp>,
    pub watch: Option<Vec<StatefulWatchCell>>,
    pub watch_ranges: Option<Vec<StatefulWatchRange>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "op")]
pub enum StatefulOp {
    #[serde(rename = "set_value")]
    SetValue {
        sheet: String,
        cell: String,
        #[serde(rename = "type", default)]
        kind: Option<String>,
        #[serde(default)]
        value: serde_json::Value,
    },
    #[serde(rename = "set_formula")]
    SetFormula {
        sheet: String,
        cell: String,
        formula: String,
        #[serde(default)]
        is_array: bool,
        #[serde(default)]
        cse_range: Option<String>,
    },
    #[serde(rename = "clear_range", alias = "clear_cell")]
    ClearRange {
        sheet: String,
        #[serde(alias = "cell")]
        range: String,
    },
    #[serde(rename = "insert_rows")]
    InsertRows {
        sheet: String,
        #[serde(alias = "row")]
        at: u32, // 1-based
        #[serde(default = "default_one")]
        count: u32,
    },
    #[serde(rename = "delete_rows")]
    DeleteRows {
        sheet: String,
        #[serde(alias = "row")]
        at: u32, // 1-based
        #[serde(default = "default_one")]
        count: u32,
    },
    #[serde(rename = "insert_cols")]
    InsertCols {
        sheet: String,
        #[serde(alias = "col")]
        at: u32, // 1-based
        #[serde(default = "default_one")]
        count: u32,
    },
    #[serde(rename = "delete_cols")]
    DeleteCols {
        sheet: String,
        #[serde(alias = "col")]
        at: u32, // 1-based
        #[serde(default = "default_one")]
        count: u32,
    },
    #[serde(rename = "sort_range")]
    SortRange {
        sheet: String,
        range: String,
        #[serde(alias = "by_col")]
        key_col: serde_json::Value, // 1-based sheet col number or column letter ("B")
        #[serde(default = "default_true", deserialize_with = "bool_default_true")]
        ascending: bool,
        #[serde(default, deserialize_with = "bool_default_false")]
        has_header: bool,
    },
    #[serde(rename = "copy_paste")]
    CopyPaste {
        src_sheet: String,
        src_range: String,
        dst_sheet: String,
        dst_cell: String,
        #[serde(default = "default_paste_mode")]
        mode: String, // "all" | "formulas" | "values"
    },
    #[serde(rename = "set_row_hidden")]
    SetRowHidden {
        sheet: String,
        #[serde(default, deserialize_with = "vec_or_null")]
        rows: Vec<u32>, // 1-based
        #[serde(default)]
        row: Option<u32>, // 1-based single row convenience
        #[serde(default)]
        count: Option<u32>, // optional count when using `row`
        hidden: bool,
        #[serde(default)]
        kind: Option<String>, // "user" (default) | "filter"
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowHiddenKind {
    User,
    Filter,
}

pub fn parse_row_hidden_kind(kind: Option<&str>) -> Result<RowHiddenKind> {
    let Some(raw) = kind else {
        return Ok(RowHiddenKind::User);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "user" | "manual" => Ok(RowHiddenKind::User),
        "filter" | "autofilter" => Ok(RowHiddenKind::Filter),
        other => bail!("unsupported set_row_hidden kind: '{other}' (expected 'user' or 'filter')"),
    }
}

fn default_one() -> u32 {
    1
}
fn default_true() -> bool {
    true
}
fn bool_default_true<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(true))
}
fn bool_default_false<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(false))
}
fn default_paste_mode() -> String {
    "all".to_string()
}

impl<'de> Deserialize<'de> for StatefulStep {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let obj = serde_json::Value::deserialize(deserializer)?;
        let map = obj
            .as_object()
            .ok_or_else(|| de::Error::custom("stateful step must be a JSON object"))?;
        let step = map
            .get("step")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| de::Error::custom("stateful step missing integer 'step'"))?
            as u32;
        let name = map
            .get("name")
            .or_else(|| map.get("label"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let watch = match map.get("watch") {
            Some(v) if !v.is_null() => {
                Some(serde_json::from_value(v.clone()).map_err(de::Error::custom)?)
            }
            _ => None,
        };
        let watch_ranges = match map
            .get("watch_ranges")
            .filter(|v| !v.is_null())
            .or_else(|| map.get("watches").filter(|v| !v.is_null()))
        {
            Some(v) => Some(serde_json::from_value(v.clone()).map_err(de::Error::custom)?),
            None => None,
        };
        let ops = if let Some(ops_val) = map.get("ops") {
            if ops_val.is_null() {
                Vec::new()
            } else {
                serde_json::from_value::<Vec<StatefulOp>>(ops_val.clone())
                    .map_err(de::Error::custom)?
            }
        } else if map.get("op").is_some() {
            // Flat single-op step format (#8/#12 compatibility)
            let op = serde_json::from_value::<StatefulOp>(obj).map_err(de::Error::custom)?;
            vec![op]
        } else {
            Vec::new()
        };
        Ok(StatefulStep {
            step,
            name,
            ops,
            watch,
            watch_ranges,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SnapshotCell {
    pub formula: Option<String>,
    pub result: ValueObj,
    pub spilled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IncrementalDiff {
    pub sheet: String,
    pub cell: String,
    pub formula: Option<String>,
    pub incremental: ValueObj,
    pub full: ValueObj,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SnapshotRecord {
    pub plan_id: String,
    pub engine: String,
    pub engine_version: String,
    pub step: u32,
    pub name: String,
    pub incremental_matches_full: bool,
    pub incremental_diffs: Vec<IncrementalDiff>,
    pub cells: BTreeMap<String, SnapshotCell>,
}

// ---------------------------------------------------------------- scan-corpus

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScanCellRecord {
    pub workbook: String,
    pub rel_path: String,
    pub sheet: String,
    pub cell: String,
    pub formula: String,
    pub function: String,
    pub functions: Vec<String>,
    pub volatile: bool,
    pub volatile_reason: Option<String>,
    pub has_external_link: bool,
    pub circular: bool,
    pub is_array: bool,
    pub cached: ValueObj,
    pub recalculated: ValueObj,
    pub status: String,
    pub diff_pattern: Option<String>,
    pub cluster_key: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScanWorkbookStats {
    pub workbook: String,
    pub rel_path: String,
    pub sheets: usize,
    pub formula_cells: usize,
    pub compared_cells: usize,
    pub exact_match: usize,
    pub tol_match: usize,
    pub no_cache: usize,
    pub volatile_skip: usize,
    pub circular_skip: usize,
    pub type_diff: usize,
    pub value_diff: usize,
    pub error_diff: usize,
    pub nonfinite: usize,
    pub external_link_diffs: usize,
    pub local_diffs: usize,
    pub load_ms: u64,
    pub recalc_ms: u64,
    pub load_problems: usize,
    pub load_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScanClusterSample {
    pub workbook: String,
    pub sheet: String,
    pub cell: String,
    pub formula: String,
    pub has_external_link: bool,
    pub cached: ValueObj,
    pub recalculated: ValueObj,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScanCluster {
    pub cluster_key: String,
    pub function: String,
    pub status: String,
    pub diff_pattern: String,
    pub count: usize,
    pub local_count: usize,
    pub external_link_count: usize,
    pub workbooks: Vec<String>,
    pub samples: Vec<ScanClusterSample>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScanSummary {
    pub engine: String,
    pub engine_version: String,
    pub input_path: String,
    pub abs_tol: f64,
    pub rel_tol: f64,
    pub workbooks_total: usize,
    pub workbooks_loaded: usize,
    pub workbooks_failed: usize,
    pub formula_cells: usize,
    pub compared_cells: usize,
    pub exact_match: usize,
    pub tol_match: usize,
    pub total_diffs: usize,
    pub local_diffs: usize,
    pub external_link_diffs: usize,
    pub no_cache: usize,
    pub volatile_skip: usize,
    pub circular_skip: usize,
    pub type_diff: usize,
    pub value_diff: usize,
    pub error_diff: usize,
    pub nonfinite: usize,
    pub match_rate_pct: Option<f64>,
    pub local_compared_cells: usize,
    pub local_matched_cells: usize,
    pub local_match_rate_pct: Option<f64>,
    pub workbooks: Vec<ScanWorkbookStats>,
    pub clusters: Vec<ScanCluster>,
}

// ---------------------------------------------------------------- recalc-workbook report

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IncrementalVerifyReport {
    pub seeds_tested: usize,
    pub poison_mismatches: usize,
    pub perturb_seeds_tested: usize,
    pub perturb_mismatches: usize,
    pub restore_mismatches: usize,
    pub passed: bool,
    pub sample_diffs: Vec<IncrementalDiff>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecalcReport {
    pub engine: String,
    pub engine_version: String,
    pub input: String,
    pub output: String,
    pub sheets: usize,
    pub formula_cells: usize,
    pub pre_cached_formulas: usize,
    pub post_cached_formulas: usize,
    pub post_uncalculated_formulas: usize,
    pub cycle_cells: usize,
    pub dynamic_anchors_before: usize,
    pub dynamic_anchors_after: usize,
    pub spill_shapes_after: usize,
    pub load_ms: u64,
    pub recalc_ms: u64,
    pub save_ms: u64,
    pub verify_ms: u64,
    pub load_problems: Vec<String>,
    pub incremental_verify: Option<IncrementalVerifyReport>,
}
