//! Pure deterministic read-only join on raw identifiers (`match_keys`).
//! No workbook access or side effects.
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;

const MAX_KEYS: usize = 50_000;

fn identifiers<'a>(arg: &str, input: &'a Value) -> Result<Vec<Cow<'a, str>>, String> {
    let values = input
        .as_array()
        .ok_or_else(|| format!("{arg} 需要一维数组"))?;
    if values.len() > MAX_KEYS {
        return Err(format!(
            "{arg} 最多 {MAX_KEYS} 项，须先按编号分组，确保相同编号在同一组"
        ));
    }
    values
        .iter()
        .enumerate()
        .map(|(i, v)| {
            match v {
                Value::Null => Ok(Cow::Borrowed("")),
                Value::String(s) => {
                    let key = s.trim();
                    // The workbook bridge encodes formula errors as strings.
                    if key.starts_with('#') && sheetcore::formula::ErrKind::from_text(key).is_some()
                    {
                        return Err(format!("{arg}[{i}] 是表格错误值，请先核对"));
                    }
                    Ok(Cow::Borrowed(key))
                }
                Value::Number(n) if n.as_i64().is_some_and(|n| n.unsigned_abs() < 1 << 53) => {
                    Ok(Cow::Owned(n.to_string()))
                }
                _ => Err(format!(
                    "{arg}[{i}] 需要文本、精确整数或 None，长编号请使用原始文本"
                )),
            }
        })
        .collect()
}

// None denotes a duplicate, so neither input order nor hash seed can break ties.
fn index<'a>(values: &'a [Cow<'_, str>]) -> HashMap<&'a str, Option<usize>> {
    let mut by_key = HashMap::with_capacity(values.len());
    for (i, value) in values.iter().enumerate() {
        if !value.is_empty() {
            by_key
                .entry(value.as_ref())
                .and_modify(|pos| *pos = None)
                .or_insert(Some(i));
        }
    }
    by_key
}

/// Zero-based positions, in input order. Reports independently track duplicates
/// on both sides; e.g. a repeated target may also have no matching candidate.
pub(crate) fn match_keys(keys: &Value, candidates: &Value) -> Result<Value, String> {
    let keys = identifiers("keys", keys)?;
    let candidates = identifiers("candidates", candidates)?;
    let targets = index(&keys);
    let sources = index(&candidates);
    let mut indices = Vec::with_capacity(keys.len());
    let mut missing = Vec::new();
    let mut ambiguous = Vec::new();
    let mut duplicate_keys = Vec::new();
    let mut blank = Vec::new();
    let mut duplicate_candidates = Vec::new();
    let mut blank_candidates = Vec::new();
    let mut matched_count = 0;
    for (i, key) in keys.iter().enumerate() {
        if key.is_empty() {
            blank.push(i);
            indices.push(None);
            continue;
        }
        let repeated = targets[key.as_ref()].is_none();
        if repeated {
            duplicate_keys.push(i);
        }
        let mut position = None;
        match sources.get(key.as_ref()) {
            None => missing.push(i),
            Some(None) => ambiguous.push(i),
            Some(Some(j)) if !repeated => {
                position = Some(*j);
                matched_count += 1;
            }
            _ => {}
        }
        indices.push(position);
    }
    for (i, key) in candidates.iter().enumerate() {
        if key.is_empty() {
            blank_candidates.push(i);
        } else if sources[key.as_ref()].is_none() {
            duplicate_candidates.push(i);
        }
    }
    Ok(json!({
        "indices": indices, "matched_count": matched_count,
        "missing": missing, "ambiguous": ambiguous,
        "duplicate_keys": duplicate_keys, "blank": blank,
        "duplicate_candidates": duplicate_candidates, "blank_candidates": blank_candidates,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_index_preserves_order_and_excludes_every_ambiguous_row() {
        let keys = json!([
            "001", 1, " 货号 ", null, " ", "a", "A", "n/a", "01", " 01 ", "missing", "missing"
        ]);
        let sources = json!([
            "A", "001", "货号", "1", "货号 ", null, "01", "extra", " extra "
        ]);
        let r = match_keys(&keys, &sources).unwrap();
        assert_eq!(
            r,
            json!({
                "indices":[1,3,null,null,null,null,0,null,null,null,null,null],
                "matched_count":3, "missing":[5,7,10,11], "ambiguous":[2],
                "duplicate_keys":[8,9,10,11], "blank":[3,4],
                "duplicate_candidates":[2,4,7,8], "blank_candidates":[5]
            })
        );
        assert_eq!(
            match_keys(&json!([]), &json!([])).unwrap()["indices"],
            json!([])
        );
    }

    #[test]
    fn key_index_rejects_unsafe_keys_and_respects_limits() {
        for invalid in [
            json!(true),
            json!(0.5),
            json!(["nested"]),
            json!({}),
            json!(9007199254740992i64),
            json!("#REF!"),
        ] {
            let error = match_keys(&json!([]), &json!(["entry", invalid])).unwrap_err();
            assert!(error.contains("candidates[1]"), "{error}");
        }
        assert!(match_keys(&json!("bad"), &json!([])).is_err());
        for count in [MAX_KEYS - 1, MAX_KEYS, MAX_KEYS + 1] {
            let keys = Value::Array((0..count).map(Value::from).collect());
            let r = match_keys(&keys, &json!([0, MAX_KEYS - 1]));
            if count > MAX_KEYS {
                assert!(r.is_err());
                assert!(match_keys(&json!([]), &keys).is_err());
            } else {
                let output = r.unwrap();
                assert_eq!(output["indices"].as_array().unwrap().len(), count);
                assert_eq!(
                    output["matched_count"],
                    if count == MAX_KEYS { 2 } else { 1 }
                );
            }
        }
    }
}
