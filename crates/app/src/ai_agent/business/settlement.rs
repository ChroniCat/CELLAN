//! Read-only group settlement. Every input row belongs to exactly one group.
//! A group can settle as a whole; no synthetic payment-to-invoice allocation
//! or cross-currency netting is performed.
use super::reconcile::{cents, currency, identifier};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::BTreeMap;

mod partition;

mod report;

#[derive(Clone, Copy)]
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
    gross: [i128; 2],
    party: Option<Cow<'a, str>>,
    bad_party: bool,
    party_mismatch: bool,
    positive: bool,
    negative: bool,
    bad_amount: bool,
}

impl<'a> Group<'a> {
    fn add(&mut self, entry: Entry<'a>, side: usize, export: bool) {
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
            self.gross[side] += i128::from(n).abs();
            self.positive |= n > 0;
            self.negative |= n < 0;
        } else {
            self.bad_amount = true;
        }
        // Even a single key can span every input. A preview needs just
        // the first original coordinate on each side, never every payment.
        if export || self.counts[side] == 1 {
            self.lines.push(Line {
                entry,
                side,
                amount,
            });
        }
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
                for side in 0..2 {
                    self.held[side] += group.gross[side];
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

#[cfg(test)]
pub(super) fn settle<'a>(
    left: Vec<Entry<'a>>,
    right: Vec<Entry<'a>>,
    mode: &str,
    limit: usize,
    export: bool,
) -> Result<(Value, Option<Vec<Value>>), String> {
    settle_with_progress(left, right, mode, limit, export, false, &mut || true)
}

pub(super) fn settle_with_progress<'a>(
    left: Vec<Entry<'a>>,
    right: Vec<Entry<'a>>,
    mode: &str,
    limit: usize,
    export: bool,
    payable: bool,
    keep_going: &mut impl FnMut() -> bool,
) -> Result<(Value, Option<Vec<Value>>), String> {
    if !matches!(mode, "strict" | "one_to_many" | "many_to_one" | "auto") {
        return Err("核销方式应为 strict、one_to_many、many_to_one 或 auto".into());
    }
    let counts = [left.len(), right.len()];
    if counts == [0, 0] {
        return Err("没有可核销的明细".into());
    }
    if export && left.len() + right.len() > crate::ai_sandbox::io_helpers::MAX_XLSX_EXPORT_CELLS / 9
    {
        return Err("核销明细已超过导出格数上限，可先核对全量数据，再按完整业务键分区导出".into());
    }
    let mut reports = export.then(|| report::Report::new(payable));
    let mut examples = vec![];
    let mut combined = partition::Summary::default();
    let mut batch = partition::Summary::default();
    // Segments are sorted independently. Close a partition *only* between
    // complete keys after merging every segment, including unknown currencies.
    let runs = partition::ordered(&left, &right, keep_going)?;
    let mut ordered = partition::merge(&runs).peekable();
    let mut visited = 0;
    while let Some((key, mut index)) = ordered.next() {
        let mut buckets = BTreeMap::<Option<&'static str>, Group<'a>>::new();
        loop {
            let (side, entry) = if index < left.len() {
                (0, left[index])
            } else {
                (1, right[index - left.len()])
            };
            let code = entry.currency.map_or(Some("unspecified"), currency);
            buckets.entry(code).or_default().add(entry, side, export);
            visited += 1;
            if visited % 4096 == 0 {
                partition::check(keep_going)?;
            }
            let Some((_, next)) = ordered.next_if(|(next, _)| *next == key) else {
                break;
            };
            index = next;
        }
        let invalid_currency = buckets.contains_key(&None);
        let present = [0, 1].map(|s| buckets.values().any(|g| g.counts[s] > 0));
        for (code, g) in buckets {
            let status = g.classify(
                mode,
                matches!(key, Key::Invalid(..)),
                invalid_currency,
                present == [true, true],
            );
            batch.record(&g, code, status);
            let outcome = ResultGroup {
                id: combined.groups + batch.groups,
                code,
                status,
                group: &g,
            };
            if status != "matched" && examples.len() < limit.min(20) {
                examples.push(outcome.example()?);
            }
            if let Some(r) = reports.as_mut() {
                r.add(&outcome)?;
            }
        }
        if batch.row_count() >= partition::TARGET_ROWS {
            combined.absorb(std::mem::take(&mut batch));
        }
    }
    combined.absorb(batch);
    partition::check(keep_going)?;
    if combined.rows != counts {
        return Err("核销分区归并行数不一致，未生成汇总".into());
    }
    let mut by_currency = BTreeMap::new();
    for (&code, t) in &combined.totals {
        by_currency.insert(code, t.summary()?);
    }
    let issue_count = combined.groups - combined.matched;
    let outstanding = if payable { "未付清" } else { "未收齐" };
    let summary = json!({"mode":mode, "left_rows":counts[0],"right_rows":counts[1],
        "partitions":combined.partitions,"partitioned_rows":combined.row_count(),
        "group_count":combined.groups, "matched_groups":combined.matched,"blocked_groups":combined.blocked,
        "matched":issue_count==0 && combined.matched>0,"issue_count":issue_count,
        "issue_counts":combined.issues,"examples":examples,"examples_truncated":issue_count>examples.len(),
        "totals_by_currency":by_currency,"totals_complete":!combined.incomplete,
        "scope":format!("按编号和币种分组。净额差为左减右，已核销、{outstanding}、超额、未分配及待核均为绝对金额，单位为分。受阻组不参与分摊。")});
    let sheets = reports
        .map(|r| r.finish(&summary, &combined.totals))
        .transpose()?;
    Ok((summary, sheets))
}

#[cfg(test)]
mod tests;
