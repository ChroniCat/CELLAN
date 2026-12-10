//! Merge sorted row references before committing any statistics. No source
//! values or business identifiers are written to a scratch file.
use super::{Entry, Group, Key, Totals, identifier};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashSet};

pub(super) const TARGET_ROWS: usize = 16_384;
type Run<'a> = Vec<(Key<'a>, usize)>;

pub(super) fn check(keep_going: &mut impl FnMut() -> bool) -> Result<(), String> {
    if keep_going() {
        Ok(())
    } else {
        Err("已取消分区核销，未生成汇总".into())
    }
}

pub(super) fn ordered<'a>(
    left: &[Entry<'a>],
    right: &[Entry<'a>],
    keep_going: &mut impl FnMut() -> bool,
) -> Result<Vec<Run<'a>>, String> {
    let count = left.len() + right.len();
    let mut seen = HashSet::with_capacity(count);
    let mut runs = Vec::with_capacity(count.div_ceil(TARGET_ROWS));
    let entries = left.iter().chain(right);
    let with_currency = entries.clone().next().is_some_and(|e| e.currency.is_some());
    let mut iter = entries.enumerate();
    for start in (0..count).step_by(TARGET_ROWS) {
        check(keep_going)?;
        let mut run = Vec::with_capacity((count - start).min(TARGET_ROWS));
        for (i, e) in iter.by_ref().take(TARGET_ROWS) {
            if e.row == 0 || e.source == 0 || !seen.insert((e.source, e.row)) {
                return Err("来源序号或原始行号无效，或同一行重复参与核销".into());
            }
            if e.currency.is_some() != with_currency {
                return Err("核销须为所有来源指定币种列，或全部按同一币种核对".into());
            }
            let key = identifier(e.key)
                .map(Key::Valid)
                .unwrap_or(Key::Invalid(e.source, e.row));
            // Original position breaks ties, so diagnostics and Excel rows
            // remain in source order even when a group straddles runs.
            run.push((key, i));
        }
        run.sort_unstable();
        runs.push(run);
    }
    Ok(runs)
}

pub(super) fn merge<'r, 'a>(runs: &'r [Run<'a>]) -> impl Iterator<Item = (&'r Key<'a>, usize)> {
    let mut queue = BinaryHeap::with_capacity(runs.len());
    for (i, run) in runs.iter().enumerate() {
        if let Some(first) = run.first() {
            queue.push(Reverse((first, i, 1usize)));
        }
    }
    std::iter::from_fn(move || {
        let Reverse(((key, index), i, next)) = queue.pop()?;
        if let Some(row) = runs[i].get(next) {
            queue.push(Reverse((row, i, next + 1)));
        }
        Some((key, *index))
    })
}

#[derive(Default)]
pub(super) struct Summary {
    pub(super) rows: [usize; 2],
    pub(super) partitions: usize,
    pub(super) groups: usize,
    pub(super) matched: usize,
    pub(super) blocked: usize,
    pub(super) incomplete: bool,
    pub(super) totals: BTreeMap<&'static str, Totals>,
    pub(super) issues: BTreeMap<&'static str, usize>,
}

impl Summary {
    pub(super) fn row_count(&self) -> usize {
        self.rows.iter().sum()
    }

    pub(super) fn record(
        &mut self,
        g: &Group<'_>,
        code: Option<&'static str>,
        status: &'static str,
    ) {
        for i in 0..2 {
            self.rows[i] += g.counts[i];
        }
        self.groups += 1;
        self.incomplete |= code.is_none() || g.bad_amount;
        match status {
            "matched" => self.matched += 1,
            _ => {
                *self.issues.entry(status).or_default() += 1;
                if !matches!(status, "partial" | "unpaid" | "overpaid" | "right_only") {
                    self.blocked += 1;
                }
            }
        }
        if let Some(code) = code {
            self.totals.entry(code).or_default().add(g, status);
        }
    }

    pub(super) fn absorb(&mut self, batch: Self) {
        if batch.groups == 0 {
            return;
        }
        self.partitions += 1;
        for i in 0..2 {
            self.rows[i] += batch.rows[i];
        }
        self.groups += batch.groups;
        self.matched += batch.matched;
        self.blocked += batch.blocked;
        self.incomplete |= batch.incomplete;
        for (status, n) in batch.issues {
            *self.issues.entry(status).or_default() += n;
        }
        // Keep i128 cents until the final wire conversion. A partition's
        // signed total need not fit the wire if later keys offset it.
        for (code, part) in batch.totals {
            let t = self.totals.entry(code).or_default();
            for i in 0..2 {
                t.net[i] += part.net[i];
                t.held[i] += part.held[i];
            }
            t.applied += part.applied;
            t.outstanding += part.outstanding;
            t.overpaid += part.overpaid;
            t.unallocated += part.unallocated;
        }
    }
}
