//! Read-only reconciliation. A row can have several independent defects.
//! Counts cover all detail rows. Only bounded positions and cent differences
//! reach the caller, never the raw identifiers or cell contents.
use crate::ai_agent::verification::expected_cents;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

pub(super) struct Side<'a> {
    pub(super) rows: &'a [Value],
    pub(super) indices: &'a [usize],
    pub(super) start_row: usize,
    pub(super) key: usize,
    pub(super) amount: usize,
    pub(super) currency: Option<usize>,
}

fn blank(v: &Value) -> bool {
    v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty())
}

pub(super) fn identifier(v: &Value) -> Option<Cow<'_, str>> {
    if let Some(s) = v.as_str() {
        let s = s.trim();
        return (!s.is_empty()
            && !(s.starts_with('#') && sheetcore::formula::ErrKind::from_text(s).is_some()))
        .then_some(Cow::Borrowed(s));
    }
    let n = v.as_f64()?;
    (n.fract() == 0.0 && n.abs() < (1_u64 << 53) as f64).then(|| Cow::Owned((n as i64).to_string()))
}

pub(super) fn cents(v: &Value) -> Option<i64> {
    if v.is_number() {
        if let Ok(n) = expected_cents(v) {
            return i64::try_from(n).ok();
        }
        // Numeric formula results can carry a binary rounding tail (0.1 + 0.2).
        // Accept machine noise only. Never round text or a genuine sub-cent.
        let scaled = v.as_f64()? * 100.0;
        let nearest = scaled.round();
        let tolerance = (scaled.abs() * f64::EPSILON * 2.0).min(1e-7);
        return (nearest != 0.0 && nearest.abs() < 1e15 && (scaled - nearest).abs() <= tolerance)
            .then_some(nearest as i64);
    }
    let text = v.as_str()?.trim();
    if text.len() > 48 {
        return None;
    }
    let (negative, value) = if text.starts_with('(') {
        (true, text.strip_prefix('(')?.strip_suffix(')')?)
    } else {
        (
            text.starts_with('-'),
            text.strip_prefix(['+', '-']).unwrap_or(text),
        )
    };
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if !value.starts_with(|c: char| c.is_ascii_digit()) || fraction.contains(',') {
        return None;
    }
    if whole.contains(',') {
        let mut groups = whole.split(',');
        if groups.next()?.len() > 3 || groups.any(|g| g.len() != 3) {
            return None;
        }
    }
    let n = expected_cents(&Value::String(value.replace(',', ""))).ok()?;
    i64::try_from(if negative { -n } else { n }).ok()
}

// Do not assume an ambiguous sign such as ¥ or $ uniquely identifies a currency.
pub(super) fn currency(v: &Value) -> Option<&'static str> {
    let raw = v.as_str()?.trim();
    if raw.len() > 24 {
        return None;
    }
    const CODES: &[&str] = &[
        "CNY", "USD", "EUR", "GBP", "HKD", "JPY", "TWD", "MOP", "KRW", "AUD", "NZD", "CAD", "CHF",
        "SGD", "THB", "MYR", "INR", "PHP", "IDR", "VND", "RUB", "AED", "BRL", "MXN", "SEK", "NOK",
        "DKK", "ZAR", "SAR", "TRY", "PLN",
    ];
    match raw.to_ascii_uppercase().as_str() {
        "人民币" | "人民币元" | "RMB" => Some("CNY"),
        "美元" | "美金" => Some("USD"),
        "欧元" => Some("EUR"),
        "英镑" => Some("GBP"),
        "港币" | "港元" => Some("HKD"),
        "日元" => Some("JPY"),
        "新台币" => Some("TWD"),
        code => CODES.iter().copied().find(|&s| s == code),
    }
}

#[derive(Default)]
struct Audit {
    counts: BTreeMap<&'static str, usize>,
    examples: Vec<Value>,
    limit: usize,
    // Sum all valid detail amounts, including duplicates and unmatched rows.
    totals: BTreeMap<&'static str, [i128; 2]>,
    incomplete: bool,
}

impl Audit {
    fn issue(&mut self, kind: &'static str, positions: [Option<usize>; 2], delta: Option<i64>) {
        *self.counts.entry(kind).or_default() += 1;
        if self.examples.len() < self.limit {
            let mut example = json!({"kind":kind,"left_row":positions[0],"right_row":positions[1]});
            if let Some(d) = delta {
                example["delta_cents"] = json!(d);
            }
            self.examples.push(example);
        }
    }
}

struct Row<'a> {
    position: usize,
    key: Option<Cow<'a, str>>,
    amount: Option<i64>,
    currency: Option<&'static str>,
}

fn detail<'a>(side: Side<'a>, which: usize, audit: &mut Audit) -> Result<Vec<Row<'a>>, String> {
    if side.key == side.amount
        || side
            .currency
            .is_some_and(|c| c == side.key || c == side.amount)
    {
        return Err("对账的编号、金额、币种必须使用不同的列".into());
    }
    let mut rows = Vec::with_capacity(side.indices.len());
    for &i in side.indices {
        let row = side
            .rows
            .get(i)
            .filter(|r| r.is_array())
            .ok_or("对账明细行无效")?;
        let position = side.start_row.checked_add(i).ok_or("对账行号溢出")?;
        let mut at = [None; 2];
        at[which] = Some(position);
        let key = identifier(&row[side.key]);
        if key.is_none() {
            audit.issue(
                if blank(&row[side.key]) {
                    "blank_key"
                } else {
                    "invalid_key"
                },
                at,
                None,
            );
        }
        let amount = cents(&row[side.amount]);
        if amount.is_none() {
            audit.issue(
                if blank(&row[side.amount]) {
                    "missing_amount"
                } else {
                    "invalid_amount"
                },
                at,
                None,
            );
        }
        let currency = match side.currency {
            None => Some("unspecified"),
            Some(col) => currency(&row[col]),
        };
        if let Some(code) = currency {
            let totals = audit.totals.entry(code).or_default();
            if let Some(n) = amount {
                totals[which] += i128::from(n);
            }
        } else {
            audit.issue("invalid_currency", at, None);
        }
        audit.incomplete |= amount.is_none() || currency.is_none();
        rows.push(Row {
            position,
            key,
            amount,
            currency,
        });
    }
    Ok(rows)
}

// None marks an ambiguous position. An invalid amount still occupies its key.
fn index<'a>(rows: &'a [Row<'_>]) -> HashMap<&'a str, Option<usize>> {
    let mut map = HashMap::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        if let Some(key) = row.key.as_deref() {
            map.entry(key).and_modify(|x| *x = None).or_insert(Some(i));
        }
    }
    map
}

pub(super) fn reconcile(left: Side<'_>, right: Side<'_>, limit: usize) -> Result<Value, String> {
    if left.currency.is_some() != right.currency.is_some() {
        return Err("须同时指定两侧的币种列，或明确按同一币种核对".into());
    }
    let mut audit = Audit {
        limit: limit.min(50),
        ..Audit::default()
    };
    let sides = [detail(left, 0, &mut audit)?, detail(right, 1, &mut audit)?];
    let maps = [index(&sides[0]), index(&sides[1])];
    let mut matched_pairs = 0;
    if sides.iter().all(Vec::is_empty) {
        audit.issue("no_detail_rows", [None, None], None);
    }
    for (s, rows) in sides.iter().enumerate() {
        for row in rows {
            let Some(key) = row.key.as_deref() else {
                continue;
            };
            let mut at = [None; 2];
            at[s] = Some(row.position);
            if maps[s][key].is_none() {
                audit.issue("duplicate_key", at, None);
                continue;
            }
            match maps[1 - s].get(key) {
                None => audit.issue(["left_only", "right_only"][s], at, None),
                Some(None) => audit.issue("ambiguous_key", at, None),
                Some(Some(i)) if s == 0 => {
                    let other = &sides[1][*i];
                    at[1] = Some(other.position);
                    if let (Some(l), Some(r)) = (row.currency, other.currency) {
                        if l != r {
                            audit.issue("currency_mismatch", at, None);
                        } else if let (Some(a), Some(b)) = (row.amount, other.amount) {
                            if a == b {
                                matched_pairs += 1;
                            } else {
                                audit.issue("amount_mismatch", at, Some(a - b));
                            }
                        }
                    }
                }
                Some(Some(_)) => {} // Already compared from the left.
            }
        }
    }
    let mut totals = BTreeMap::new();
    let exact = |n: i128| i64::try_from(n).map_err(|_| "对账金额汇总超出整数分范围，请分组核对");
    for (code, [left, right]) in audit.totals {
        totals.insert(code, json!({
            "left_cents":exact(left)?, "right_cents":exact(right)?, "delta_cents":exact(left-right)?
        }));
    }
    let count: usize = audit.counts.values().sum();
    Ok(json!({
        "matched":count==0 && matched_pairs>0, "matched_pairs":matched_pairs,
        "left_rows":sides[0].len(), "right_rows":sides[1].len(),
        "issue_count":count, "issue_counts":audit.counts,
        "examples_truncated":count>audit.examples.len(), "examples":audit.examples,
        "totals_complete":!audit.incomplete, "totals_by_currency":totals,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side<'a>(rows: &'a [Value], indices: &'a [usize], start: usize) -> Side<'a> {
        Side {
            rows,
            indices,
            start_row: start,
            key: 0,
            amount: 1,
            currency: Some(2),
        }
    }

    #[test]
    fn accounting_cents_preserve_precision_and_reject_malformed_or_unsafe_amounts() {
        for (value, expected) in [
            (json!(" (1,024.30) "), -102430),
            (json!("+7,000,003.0100"), 700000301),
            (json!(" -0.1 "), -10),
            (json!("9,999,999,999,999.99"), 999999999999999),
            (json!(0.1_f64 + 0.2), 30),
            (json!(-25), -2500),
            (json!(0.0), 0),
        ] {
            assert_eq!(cents(&value), Some(expected), "{value}");
        }
        for value in [
            json!(null),
            json!(true),
            json!("#VALUE!"),
            json!(1.001),
            json!(1e-10),
            json!(10000000000000_i64),
            json!("10000000000000.00"),
            json!("1.0000000000000001"),
            json!("0.009"),
            json!("(-3)"),
            json!("(-0)"),
            json!("--1"),
            json!("+-1"),
            json!("1."),
            json!("1.2,00"),
            json!("1,23"),
            json!("1000,000"),
            json!("1,,000"),
            json!("(1,000"),
            json!("001,000.011"),
            json!("3e2"),
            json!("$3.00"),
        ] {
            assert_eq!(cents(&value), None, "{value}");
        }
    }

    #[test]
    fn reconciliation_matches_reordered_details_and_separates_currencies() {
        let left = [
            json!(["编号", "金额", "币种"]),
            json!(["01", "1,200.10", "人民币"]),
            json!([1.0, "(1.05)", "USD"]),
            json!(["小计", 0]),
            json!(["B", 0.1_f64 + 0.2, "RMB"]),
        ];
        let right = [
            json!(["1", -1.05, "美元"]),
            json!(["01", 1200.1, "cny"]),
            json!(["B", 0.3, "CNY"]),
        ];
        let report =
            reconcile(side(&left, &[1, 2, 4], 7), side(&right, &[0, 1, 2], 20), 5).unwrap();
        assert_eq!(report["matched"], true);
        assert_eq!(report["matched_pairs"], 3);
        assert_eq!(report["issue_count"], 0);
        assert_eq!(report["totals_complete"], true);
        assert_eq!(report["totals_by_currency"]["CNY"]["left_cents"], 120040);
        assert_eq!(report["totals_by_currency"]["USD"]["right_cents"], -105);
        assert_eq!(report["totals_by_currency"]["USD"]["delta_cents"], 0);
    }

    #[test]
    fn reconciliation_never_guesses_duplicate_keys_or_hides_bad_cells() {
        let left = [
            json!(["repeat", 3, "CNY"]),
            json!(["repeat", "#NUM!", "CNY"]),
            json!(["a", 1, "USD"]),
            json!([" ", null, "USD"]),
            json!(["B", 1, "USD"]),
            json!(["X", 2, "XYZ"]),
            json!(["#REF!", 4, "CNY"]),
            json!(["C", 3, "CNY"]),
            json!([9007199254740992_u64, 1, "CNY"]),
            json!(["A-01", 1, "CNY"]),
        ];
        let right = [
            json!(["repeat", 3, "CNY"]),
            json!(["A", 1, "USD"]),
            json!(["B", 1, "CNY"]),
            json!(["X", 2, "ZYX"]),
            json!(["C", 3, "CNY"]),
            json!(["A-01", 1, "CNY"]),
            json!(["A-01", 1, "CNY"]),
        ];
        let report = reconcile(
            side(&left, &(0..10).collect::<Vec<_>>(), 5),
            side(&right, &(0..7).collect::<Vec<_>>(), 10),
            2,
        )
        .unwrap();
        assert_eq!(report["matched"], false);
        assert_eq!(report["matched_pairs"], 1);
        assert_eq!(
            report["issue_counts"],
            json!({
                "duplicate_key":4,"ambiguous_key":2,"invalid_amount":1,"missing_amount":1,
                "blank_key":1,"invalid_key":2,"left_only":1,"right_only":1,"currency_mismatch":1,
                "invalid_currency":2
            })
        );
        assert_eq!(report["issue_count"], 16);
        assert_eq!(report["totals_complete"], false);
        assert_eq!(report["examples"].as_array().unwrap().len(), 2);
        assert_eq!(report["examples_truncated"], true);
        assert!(!report.to_string().contains("repeat"));
        assert!(report["totals_by_currency"].get("XYZ").is_none());
    }

    #[test]
    fn reconciliation_exposes_offsetting_differences_and_rejects_incomplete_configuration() {
        let a = [json!(["n", 10]), json!(["m", 20])];
        let b = [json!(["m", 21]), json!(["n", 9])];
        let left = || Side {
            currency: None,
            ..side(&a, &[0, 1], 7)
        };
        let right = || Side {
            currency: None,
            ..side(&b, &[0, 1], 80)
        };
        let result = reconcile(left(), right(), 2).unwrap();
        assert_eq!(result["matched"], false);
        assert_eq!(result["issue_counts"]["amount_mismatch"], 2);
        assert_eq!(
            result["totals_by_currency"]["unspecified"]["delta_cents"],
            0
        );
        assert_eq!(
            result["examples"][0],
            json!({
                "kind":"amount_mismatch","left_row":7,"right_row":81,"delta_cents":100
            })
        );
        assert_eq!(result["examples"][1]["delta_cents"], -100);
        assert_eq!(result["examples_truncated"], false);
        assert!(reconcile(left(), side(&b, &[0], 1), 1).is_err());
        assert!(reconcile(Side { key: 1, ..left() }, right(), 1).is_err());
        let empty = reconcile(side(&[], &[], 1), side(&[], &[], 1), 0).unwrap();
        assert_eq!(empty["matched"], false);
        assert_eq!(empty["issue_counts"]["no_detail_rows"], 1);
        assert_eq!(empty["examples"], json!([]));

        // Each side fits i64 cents, but their signed difference does not.
        let idx = (0..5_000).collect::<Vec<_>>();
        let debits = idx
            .iter()
            .map(|k| json!([k, "9999999999999.99", "CNY"]))
            .collect::<Vec<_>>();
        let credits = idx
            .iter()
            .map(|k| json!([k, "(9999999999999.99)", "CNY"]))
            .collect::<Vec<_>>();
        assert!(
            reconcile(side(&debits, &idx, 1), side(&credits, &idx, 1), 2)
                .unwrap_err()
                .contains("超出整数分范围")
        );
    }
}
