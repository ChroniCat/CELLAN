//! Read-only group settlement. Every input row belongs to exactly one group.
//! A group can settle as a whole; no synthetic payment-to-invoice allocation
//! or cross-currency netting is performed.
use super::reconcile::{cents, currency, identifier};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

mod report;

pub(super) struct Entry<'a> {
    pub(super) source: usize,
    pub(super) row: usize,
    pub(super) key: &'a Value,
    pub(super) amount: &'a Value,
    pub(super) currency: Option<&'a Value>,
    pub(super) party: Option<&'a Value>,
}

#[derive(Ord, PartialOrd, Eq, PartialEq)]
enum Key<'a> {
    Valid(Cow<'a, str>),
    // A missing key must not match another missing key.
    Invalid(usize, usize),
}

struct Line<'a> {
    entry: Entry<'a>,
    side: usize,
    amount: Option<i64>,
}

#[derive(Default)]
struct Group<'a> {
    lines: Vec<Line<'a>>,
    counts: [usize; 2],
    net: [i128; 2],
    party: Option<Cow<'a, str>>,
    bad_party: bool,
    party_mismatch: bool,
    positive: bool,
    negative: bool,
    bad_amount: bool,
}

impl<'a> Group<'a> {
    fn add(&mut self, entry: Entry<'a>, side: usize) {
        if let Some(raw) = entry.party {
            match identifier(raw) {
                None => self.bad_party = true,
                Some(name) if self.party.as_ref().is_some_and(|p| p != &name) => {
                    self.party_mismatch = true
                }
                Some(name) => self.party = Some(name),
            }
        }
        self.counts[side] += 1;
        let amount = cents(entry.amount);
        if let Some(n) = amount {
            self.net[side] += i128::from(n);
            self.positive |= n > 0;
            self.negative |= n < 0;
        } else {
            self.bad_amount = true;
        }
        self.lines.push(Line {
            entry,
            side,
            amount,
        });
    }

    fn classify(
        &self,
        mode: &str,
        invalid_key: bool,
        invalid_currency: bool,
        other_currency: bool,
    ) -> &'static str {
        let [l, r] = self.counts;
        if invalid_key {
            return "invalid_key";
        }
        // A malformed currency on a known key could belong to any bucket of
        // that key. Do not certify a smaller, apparently balanced subset.
        if invalid_currency {
            return "invalid_currency";
        }
        if self.bad_amount {
            return "invalid_amount";
        }
        if self.bad_party {
            return "invalid_party";
        }
        if self.party_mismatch {
            return "party_mismatch";
        }
        if self.positive && self.negative {
            return "mixed_sign";
        }
        if (l > 1 && r > 1)
            || (l > 1 && matches!(mode, "strict" | "one_to_many"))
            || (r > 1 && matches!(mode, "strict" | "many_to_one"))
        {
            return "ambiguous_group";
        }
        if (l == 0 || r == 0) && other_currency {
            return "currency_mismatch";
        }
        if l == 0 {
            return "right_only";
        }
        let [due, paid] = self.net.map(i128::abs);
        if r == 0 {
            return "unpaid";
        }
        if due == paid {
            return "matched";
        }
        if paid == 0 {
            return "unpaid";
        }
        if paid < due { "partial" } else { "overpaid" }
    }
}

#[derive(Default)]
struct Totals {
    net: [i128; 2],
    applied: i128,
    outstanding: i128,
    overpaid: i128,
    unallocated: i128,
    // Gross blocked balances must never disappear into a zero net total.
    held: [i128; 2],
}

fn exact(v: i128) -> Result<i64, String> {
    i64::try_from(v).map_err(|_| "核销汇总或差额超过整数分范围，请按独立业务键分组处理".into())
}

impl Totals {
    fn add(&mut self, group: &Group<'_>, status: &str) {
        for side in 0..2 {
            self.net[side] += group.net[side];
        }
        let [due, paid] = group.net.map(i128::abs);
        match status {
            "matched" | "partial" | "overpaid" | "unpaid" => {
                self.applied += due.min(paid);
                self.outstanding += (due - paid).max(0);
                self.overpaid += (paid - due).max(0);
            }
            "right_only" => self.unallocated += paid,
            _ => {
                for line in &group.lines {
                    if let Some(n) = line.amount {
                        self.held[line.side] += i128::from(n).abs()
                    }
                }
            }
        }
    }

    fn summary(&self) -> Result<Value, String> {
        Ok(json!({
            "left_cents":exact(self.net[0])?, "right_cents":exact(self.net[1])?,
            "delta_cents":exact(self.net[0]-self.net[1])?,
            "applied_cents":exact(self.applied)?, "outstanding_cents":exact(self.outstanding)?,
            "overpaid_cents":exact(self.overpaid)?, "unallocated_cents":exact(self.unallocated)?,
            "held_left_cents":exact(self.held[0])?, "held_right_cents":exact(self.held[1])?,
        }))
    }
}

struct ResultGroup<'a, 'b> {
    id: usize,
    code: Option<&'static str>,
    status: &'static str,
    group: &'b Group<'a>,
}

impl ResultGroup<'_, '_> {
    fn example(&self) -> Result<Value, String> {
        let at = |s: usize| {
            self.group
                .lines
                .iter()
                .find(|l| l.side == s)
                .map(|l| &l.entry)
        };
        let (a, b) = (at(0), at(1));
        let mut value = json!({"kind":self.status,"group":self.id,"currency":self.code,
            "left_source":a.map(|e|e.source),"left_row":a.map(|e|e.row),
            "right_source":b.map(|e|e.source),"right_row":b.map(|e|e.row),
            "left_count":self.group.counts[0], "right_count":self.group.counts[1]});
        if matches!(
            self.status,
            "partial" | "unpaid" | "overpaid" | "right_only"
        ) {
            value["delta_cents"] = json!(exact(self.group.net[0] - self.group.net[1])?);
        }
        Ok(value)
    }
}

pub(super) fn settle<'a>(
    left: Vec<Entry<'a>>,
    right: Vec<Entry<'a>>,
    mode: &str,
    limit: usize,
    export: bool,
) -> Result<(Value, Option<Vec<Value>>), String> {
    if !matches!(mode, "strict" | "one_to_many" | "many_to_one" | "auto") {
        return Err("核销方式应为 strict、one_to_many、many_to_one 或 auto".into());
    }
    let counts = [left.len(), right.len()];
    if counts == [0, 0] {
        return Err("没有可核销的明细".into());
    }
    let mut seen = HashSet::new();
    let mut index = BTreeMap::<Key<'a>, BTreeMap<Option<&'static str>, Group<'a>>>::new();
    let uses_currency = left.iter().chain(&right).any(|e| e.currency.is_some());
    for (side, entries) in [left, right].into_iter().enumerate() {
        for e in entries {
            if e.row == 0 || e.source == 0 || !seen.insert((e.source, e.row)) {
                return Err("来源序号或原始行号无效，或同一行重复参与核销".into());
            }
            if e.currency.is_some() != uses_currency {
                return Err("核销须为所有来源指定币种列，或全部按同一币种核对".into());
            }
            let key = identifier(e.key)
                .map(Key::Valid)
                .unwrap_or(Key::Invalid(e.source, e.row));
            let code = e.currency.map_or(Some("unspecified"), currency);
            index
                .entry(key)
                .or_default()
                .entry(code)
                .or_default()
                .add(e, side);
        }
    }

    let mut reports = export.then(report::Report::new);
    let mut totals = BTreeMap::<&str, Totals>::new();
    let mut issues = BTreeMap::<&str, usize>::new();
    let mut examples = vec![];
    let mut group_count = 0;
    let mut matched_groups = 0;
    let mut blocked_groups = 0;
    let mut complete = true;
    for (key, buckets) in index {
        let invalid_currency = buckets.contains_key(&None);
        let present = [0, 1].map(|s| buckets.values().any(|g| g.counts[s] > 0));
        for (code, g) in buckets {
            group_count += 1;
            complete &= code.is_some() && !g.bad_amount;
            let status = g.classify(
                mode,
                matches!(key, Key::Invalid(..)),
                invalid_currency,
                present == [true, true],
            );
            let outcome = ResultGroup {
                id: group_count,
                code,
                status,
                group: &g,
            };
            if status == "matched" {
                matched_groups += 1;
            } else {
                *issues.entry(status).or_default() += 1;
                if !matches!(status, "partial" | "unpaid" | "overpaid" | "right_only") {
                    blocked_groups += 1
                }
                if examples.len() < limit.min(20) {
                    examples.push(outcome.example()?);
                }
            }
            if let Some(code) = code {
                totals.entry(code).or_default().add(&g, status)
            }
            if let Some(r) = reports.as_mut() {
                r.add(&outcome)?;
            }
        }
    }
    let issue_count = group_count - matched_groups;
    let mut by_currency = BTreeMap::new();
    for (&code, t) in &totals {
        by_currency.insert(code, t.summary()?);
    }
    let summary = json!({"mode":mode, "left_rows":counts[0],"right_rows":counts[1],
        "group_count":group_count, "matched_groups":matched_groups,"blocked_groups":blocked_groups,
        "matched":issue_count==0 && matched_groups>0,"issue_count":issue_count,
        "issue_counts":issues,"examples":examples,"examples_truncated":issue_count>examples.len(),
        "totals_by_currency":by_currency,"totals_complete":complete,
        "scope":"按编号和币种分组。净额差为左减右，已核销、未收齐、多收、未分配及待核均为绝对金额，单位为分。受阻组不参与分摊。"});
    let sheets = reports.map(|r| r.finish(&summary, &totals)).transpose()?;
    Ok((summary, sheets))
}

#[cfg(test)]
mod tests;
