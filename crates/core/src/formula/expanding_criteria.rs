//! One index for a whole column of cumulative conditional formulas such as
//! `=COUNTIFS($A$2:A2,A2,$B$2:B2,B2)` or `=SUMIFS($C$2:C2,$A$2:A2,A2,$B$2:B2,">"&B2)`.
//!
//! Every row of such a column asks about a different range, so caches keyed by the exact range
//! rebuild their index on each row. Here the rows of the longest range are grouped once by the
//! equality criteria, keeping row order; each formula then only looks at the start of its group.

use super::{
    Calc, ErrKind, FValue, RangeKey, SharedCalcCaches,
    conditional_index::{self, CondCrit, CondCritKind, NumericInterval},
    functions::{self, push_group_num, push_group_text_build},
    fxhash::FxHashMap,
    lookup_cache::{SharedCondColumn, lowercase_arc},
    value::parse_excel_criteria_number,
};
use std::sync::{Arc, OnceLock};

/// Shorter columns are answered faster by reading them.
const MIN_ROWS: i64 = 256;
/// Smallest sorted block of an ordered group; shorter remainders are read directly.
const LEAF: usize = 256;
/// Sorted blocks repeat each row once per level.
const MAX_TREE_ROWS: usize = 262_144;
/// Criteria without a groupable value need one index each. Give up when they change on each row.
const MAX_FIXED_VARIANTS: usize = 8;

/// How one condition column takes part in the grouping.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Part {
    Number,
    Text,
    Bool,
    Error,
    /// Numeric comparison (`>`, `>=`, `<`, `<=`), answered inside the group.
    Ordered,
    /// Any other criterion, evaluated once per row and written into the key.
    Fixed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Totals {
    Count,
    Sum,
    Min,
    Max,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct ExpandingKey {
    amounts: Option<RangeKey>,
    conditions: Vec<RangeKey>,
    parts: Vec<Part>,
    totals: Totals,
}

impl ExpandingKey {
    pub(super) fn any_range(&self, test: impl Fn(&RangeKey) -> bool) -> bool {
        self.amounts.iter().chain(&self.conditions).any(test)
    }
}

/// Sorted copies of consecutive blocks of `LEAF << level` group positions.
#[derive(Debug, Default)]
struct OrderedBlocks {
    /// `(key, running total of the amounts up to here in this block)`
    levels: Vec<Vec<(f64, f64)>>,
}

#[derive(Debug)]
pub(super) struct ExpandingIndex {
    groups: FxHashMap<Box<[u8]>, u32>,
    /// `rows[starts[g]..starts[g + 1]]` are the row offsets of group `g`, ascending.
    starts: Vec<u32>,
    rows: Vec<u32>,
    /// Running total, minimum or maximum inside each group, or the plain amounts when a
    /// numeric comparison still has to pick rows. Amounts that are no numbers are NaN there.
    amounts: Vec<f64>,
    /// Running count of numeric amounts inside each group.
    numeric: Vec<u32>,
    /// First matching row whose amount is an error.
    errors: FxHashMap<u32, (u32, ErrKind)>,
    /// Every matching error by position in `rows`, kept only next to `ordered`.
    error_positions: FxHashMap<u32, ErrKind>,
    /// Compared numbers, parallel to `rows`.
    ordered: Option<Vec<f64>>,
    /// Totals may be combined in any order without changing a digit.
    exact: bool,
    blocks: Vec<OnceLock<OrderedBlocks>>,
}

fn part_of(crit: &CondCrit) -> Part {
    match &crit.kind {
        CondCritKind::Number { op: "=", val } if val.is_finite() => Part::Number,
        CondCritKind::Number { op: ">" | ">=" | "<" | "<=", val } if val.is_finite() => Part::Ordered,
        CondCritKind::Text { op: "=", lower, wild: false } if !lower.is_empty() => Part::Text,
        CondCritKind::ExactBool { op: "=", .. } => Part::Bool,
        CondCritKind::ExactError { op: "=", .. } => Part::Error,
        kind => Part::Fixed(format!("{kind:?}")),
    }
}

fn push_error(buf: &mut Vec<u8>, err: ErrKind) {
    let text = conditional_index::canonical_criteria_err(err).text();
    buf.push(3);
    buf.push(text.len() as u8);
    buf.extend_from_slice(text.as_bytes());
}

fn matched_number(v: &FValue) -> Option<f64> {
    match v {
        FValue::Number(n) => Some(*n),
        FValue::Text(s) => parse_excel_criteria_number(s),
        _ => None,
    }
    .filter(|n| n.is_finite())
}

impl ExpandingIndex {
    fn build(
        amounts: Option<&SharedCondColumn>,
        columns: &[Arc<SharedCondColumn>],
        crits: &[CondCrit],
        parts: &[Part],
        totals: Totals,
        len: usize,
        abort: &mut dyn FnMut() -> bool,
    ) -> Option<Self> {
        const NO_GROUP: u32 = u32::MAX;
        if columns.iter().map(AsRef::as_ref).chain(amounts).any(|c| c.has_non_finite || c.len < len) {
            return None;
        }
        let ordered_col = parts.iter().position(|p| *p == Part::Ordered);
        let mut groups: FxHashMap<Box<[u8]>, u32> = FxHashMap::default();
        let mut texts: FxHashMap<Arc<str>, Box<[u8]>> = FxHashMap::default();
        let mut row_group = vec![NO_GROUP; len];
        let mut counts: Vec<u32> = Vec::new();
        let mut buf = Vec::with_capacity(columns.len() * 16);
        'row: for row in 0..len {
            if row & 8191 == 0 && abort() {
                return None;
            }
            buf.clear();
            for ((column, part), crit) in columns.iter().zip(parts).zip(crits) {
                let value = column.cond_fvalue_at(row);
                match (part, &value) {
                    (Part::Number, v) => {
                        let Some(n) = matched_number(v) else { continue 'row };
                        push_group_num(&mut buf, n);
                    }
                    (Part::Text, FValue::Text(s)) => {
                        push_group_text_build(&mut buf, &mut texts, lowercase_arc(&Arc::from(&**s)));
                    }
                    (Part::Bool, FValue::Bool(b)) => buf.extend_from_slice(&[2, u8::from(*b)]),
                    (Part::Error, FValue::Error(e)) => push_error(&mut buf, *e),
                    (Part::Ordered, FValue::Number(_)) => {}
                    (Part::Fixed(_), v) if crit.matches(v) => {}
                    _ => continue 'row,
                }
            }
            let group = match groups.get(buf.as_slice()) {
                Some(&g) => g,
                None => {
                    let g = groups.len() as u32;
                    groups.insert(buf.as_slice().into(), g);
                    counts.push(0);
                    g
                }
            };
            row_group[row] = group;
            counts[group as usize] += 1;
        }

        let mut starts = Vec::with_capacity(counts.len() + 1);
        let mut total = 0u32;
        starts.push(0);
        for n in &counts {
            total += n;
            starts.push(total);
        }
        let mut next = starts.clone();
        let mut rows = vec![0u32; total as usize];
        for (row, &g) in row_group.iter().enumerate() {
            if g != NO_GROUP {
                rows[next[g as usize] as usize] = row as u32;
                next[g as usize] += 1;
            }
        }
        if abort() {
            return None;
        }

        let ordered: Option<Vec<f64>> = ordered_col.map(|c| {
            rows.iter()
                .map(|&row| functions::criteria_number(columns[c].strict_number_at(row as usize)))
                .collect()
        });
        let mut index = Self {
            groups,
            starts,
            rows,
            amounts: Vec::new(),
            numeric: Vec::new(),
            errors: FxHashMap::default(),
            error_positions: FxHashMap::default(),
            ordered,
            exact: true,
            blocks: Vec::new(),
        };
        if let Some(column) = amounts {
            index.read_amounts(column, totals);
        }
        if index.ordered.is_some() {
            index.blocks.resize_with(counts.len(), OnceLock::new);
        }
        Some(index)
    }

    fn read_amounts(&mut self, column: &SharedCondColumn, totals: Totals) {
        const EXACT: f64 = (1u64 << 53) as f64;
        let plain = self.ordered.is_some();
        self.amounts.reserve_exact(self.rows.len());
        if !plain {
            self.numeric.reserve_exact(self.rows.len());
        }
        let mut magnitude = 0.0f64;
        for (group, span) in self.starts.windows(2).enumerate() {
            let mut running = match totals {
                Totals::Min => f64::INFINITY,
                Totals::Max => f64::NEG_INFINITY,
                Totals::Count | Totals::Sum => 0.0,
            };
            let mut numeric = 0u32;
            for &row in &self.rows[span[0] as usize..span[1] as usize] {
                let amount = column.strict_number_opt_at(row as usize);
                if let Some(n) = amount {
                    numeric += 1;
                    running = match totals {
                        Totals::Min => running.min(n),
                        Totals::Max => running.max(n),
                        Totals::Count | Totals::Sum => running + n,
                    };
                    magnitude += n.abs();
                    self.exact &= n.fract() == 0.0;
                } else if column.has_error
                    && let FValue::Error(e) = column.cond_fvalue_at(row as usize)
                {
                    self.errors.entry(group as u32).or_insert((row, e));
                    if plain {
                        self.error_positions.insert(self.amounts.len() as u32, e);
                    }
                }
                if plain {
                    self.amounts.push(amount.unwrap_or(f64::NAN));
                } else {
                    self.amounts.push(running);
                    self.numeric.push(numeric);
                }
            }
        }
        self.exact &= magnitude < EXACT;
    }

    /// Answer for the rows `0..=last` of the indexed columns.
    fn answer(&self, function: u8, crits: &[CondCrit], parts: &[Part], last: u32) -> Option<FValue> {
        let mut buf = Vec::with_capacity(crits.len() * 16);
        let mut bounds = Vec::new();
        for (crit, part) in crits.iter().zip(parts) {
            match (&crit.kind, part) {
                (CondCritKind::Number { val, .. }, Part::Number) => push_group_num(&mut buf, *val),
                (CondCritKind::Text { lower, .. }, Part::Text) => {
                    functions::push_group_text_cached_tls(&mut buf, lower);
                }
                (CondCritKind::ExactBool { val, .. }, Part::Bool) => {
                    buf.extend_from_slice(&[2, u8::from(*val)]);
                }
                (CondCritKind::ExactError { err, .. }, Part::Error) => push_error(&mut buf, *err),
                (_, Part::Ordered) => bounds.push(crit.clone()),
                (_, Part::Fixed(_)) => {}
                _ => return None,
            }
        }
        let interval = match bounds.as_slice() {
            [] => None,
            some => Some(conditional_index::fold_numeric_bounds(some)?),
        };
        let Some(&group) = self.groups.get(buf.as_slice()) else {
            return Some(finish(function, 0, 0.0));
        };
        let (from, to) = (self.starts[group as usize] as usize, self.starts[group as usize + 1] as usize);
        let taken = self.rows[from..to].partition_point(|&row| row <= last);
        let error = self.errors.get(&group).filter(|(row, _)| *row <= last);
        if let Some(interval) = interval {
            return Some(self.answer_ordered(function, group, from, taken, &interval, error.is_some()));
        }
        if let Some((_, e)) = error {
            return Some(FValue::Error(*e));
        }
        if taken == 0 {
            return Some(finish(function, 0, 0.0));
        }
        let at = from + taken - 1;
        Some(if self.amounts.is_empty() {
            finish(function, taken as u32, 0.0)
        } else {
            finish(function, self.numeric[at], self.amounts[at])
        })
    }

    fn answer_ordered(
        &self,
        function: u8,
        group: u32,
        from: usize,
        taken: usize,
        interval: &NumericInterval,
        has_error: bool,
    ) -> FValue {
        let keys = &self.ordered.as_deref().unwrap_or_default()[from..from + taken];
        let counting = self.amounts.is_empty();
        // Decimal totals depend on the order of addition, so only whole numbers use the blocks.
        let blocks = (taken >= LEAF
            && self.rows.len() <= MAX_TREE_ROWS
            && !has_error
            && (counting || (function == 0 && self.exact)))
            .then(|| {
                self.blocks[group as usize].get_or_init(|| {
                    let to = self.starts[group as usize + 1] as usize;
                    let keys = &self.ordered.as_deref().unwrap_or_default()[from..to];
                    OrderedBlocks::build(keys, (!counting).then(|| &self.amounts[from..to]))
                })
            });
        let mut count = 0u32;
        let mut value = match function {
            4 => f64::INFINITY,
            5 => f64::NEG_INFINITY,
            _ => 0.0,
        };
        let mut done = 0usize;
        if let Some(blocks) = blocks {
            let (n, sum) = blocks.query(taken, interval);
            count = n;
            value = sum;
            done = taken - taken % LEAF;
        }
        for (i, &key) in keys.iter().enumerate().skip(done) {
            if !interval.contains_num(key) {
                continue;
            }
            if counting {
                count += 1;
                continue;
            }
            let amount = self.amounts[from + i];
            if amount.is_nan() {
                if has_error && let Some(e) = self.error_positions.get(&((from + i) as u32)) {
                    return FValue::Error(*e);
                }
                continue;
            }
            count += 1;
            value = match function {
                4 => value.min(amount),
                5 => value.max(amount),
                _ => value + amount,
            };
        }
        finish(function, count, value)
    }
}

fn finish(function: u8, count: u32, value: f64) -> FValue {
    match function {
        1 => FValue::number(f64::from(count)),
        2 | 3 if count == 0 => FValue::Error(ErrKind::Div0),
        2 | 3 => FValue::number(value / f64::from(count)),
        4 | 5 if count == 0 => FValue::number(0.0),
        _ => FValue::number(value),
    }
}

impl OrderedBlocks {
    fn build(keys: &[f64], amounts: Option<&[f64]>) -> Self {
        let mut pairs: Vec<(f64, f64)> = keys
            .iter()
            .enumerate()
            .map(|(i, &key)| (key, amounts.map_or(0.0, |a| if a[i].is_nan() { 0.0 } else { a[i] })))
            .collect();
        let mut levels = Vec::new();
        let mut size = LEAF;
        while size <= keys.len() {
            let full = keys.len() / size * size;
            let mut level = Vec::with_capacity(full);
            for block in pairs[..full].chunks_exact_mut(size) {
                block.sort_by(|a, b| a.0.total_cmp(&b.0));
                let mut total = 0.0;
                level.extend(block.iter().map(|&(key, amount)| {
                    total += amount;
                    (key, total)
                }));
            }
            levels.push(level);
            size *= 2;
        }
        Self { levels }
    }

    /// Number of matching keys and total of their amounts in the full blocks of the first
    /// `taken` positions; the caller reads the remaining `taken % LEAF` positions.
    fn query(&self, taken: usize, interval: &NumericInterval) -> (u32, f64) {
        if interval.empty {
            return (0, 0.0);
        }
        let mut count = 0u32;
        let mut total = 0.0;
        let mut at = 0usize;
        for (level, entries) in self.levels.iter().enumerate().rev() {
            let size = LEAF << level;
            if taken - at < size {
                continue;
            }
            let block = &entries[at..at + size];
            let lo = interval.lo.map_or(0, |(b, inclusive)| {
                block.partition_point(|&(k, _)| if inclusive { k < b } else { k <= b })
            });
            let hi = interval.hi.map_or(size, |(b, inclusive)| {
                block.partition_point(|&(k, _)| if inclusive { k <= b } else { k < b })
            });
            if hi > lo {
                count += (hi - lo) as u32;
                total += block[hi - 1].1 - if lo > 0 { block[lo - 1].1 } else { 0.0 };
            }
            at += size;
        }
        (count, total)
    }
}

impl Calc<'_> {
    /// Answer one row of a cumulative conditional formula from the index of its whole column.
    /// `ranges` are the amounts (if any) followed by the conditions, single columns of one height.
    pub(super) fn try_eval_expanding_ifs(
        &mut self,
        function: u8,
        amounts: Option<RangeKey>,
        conditions: &[RangeKey],
        crits: &[CondCrit],
    ) -> Option<FValue> {
        let &(sheet, r1, col, r2, _) = conditions.first()?;
        let height = r2 - r1;
        if self.requested.is_some()
            || conditions.len() != crits.len()
            || conditions
                .iter()
                .chain(&amounts)
                .any(|r| r.2 != r.4 || r.1 < 0 || r.2 < 0 || r.3 < r.1 || r.3 - r.1 != height)
        {
            return None;
        }
        if !self.is_expanding_anchor(sheet, r1, col, r2) {
            return None;
        }
        // Rows below the last used cell are blank in every column.
        let mut span = 0i64;
        for r in conditions.iter().chain(&amounts) {
            span = span.max(i64::from(self.col_max_row(r.0, r.2 as u32)) - r.1);
        }
        if span < MIN_ROWS - 1 {
            return None;
        }
        let whole = |r: &RangeKey| (r.0, r.1, r.2, r.1 + span, r.4);
        if conditions.iter().chain(&amounts).any(|r| r.1 + span > 1_048_575) {
            return None;
        }
        let parts: Vec<Part> = crits.iter().map(part_of).collect();
        // Bounds on two different columns need another kind of index.
        let mut compared = conditions.iter().zip(&parts).filter(|(_, p)| **p == Part::Ordered);
        if let Some((first, _)) = compared.next()
            && compared.any(|(r, _)| r != first)
        {
            return None;
        }
        let key = ExpandingKey {
            amounts: amounts.as_ref().map(whole),
            conditions: conditions.iter().map(whole).collect(),
            parts,
            totals: match function {
                1 => Totals::Count,
                4 => Totals::Min,
                5 => Totals::Max,
                _ => Totals::Sum,
            },
        };
        let index = self.expanding_index(&key, crits, span as usize + 1)?;
        let last = height.min(span) as u32;
        let mut value = index.answer(function, crits, &key.parts, last)?;
        if function == 1
            && height > span
            && crits.iter().all(CondCrit::matches_empty)
            && let FValue::Number(n) = &mut value
        {
            *n += (height - span) as f64;
        }
        Some(value)
    }

    fn expanding_index(
        &mut self,
        key: &ExpandingKey,
        crits: &[CondCrit],
        len: usize,
    ) -> Option<Arc<ExpandingIndex>> {
        if let Some(hit) = self.expanding_ifs.get(key) {
            return hit.clone();
        }
        let shared = self.shared;
        if let Some(hit) = shared.and_then(|s| s.get_expanding(key)) {
            self.expanding_ifs.insert(key.clone(), hit.clone());
            return hit;
        }
        let same_question = |other: &&ExpandingKey| {
            other.amounts == key.amounts && other.conditions == key.conditions && other.totals == key.totals
        };
        if key.parts.iter().any(|p| matches!(p, Part::Fixed(_)))
            && self.expanding_ifs.keys().filter(same_question).count() >= MAX_FIXED_VARIANTS
        {
            return None;
        }
        for r in key.conditions.iter().chain(&key.amounts) {
            if !self.col_range_ready_for_expanding_cond(r.0, r.1, r.3, r.2) {
                return None;
            }
        }
        // Resolve the columns first: building them takes other locks.
        let mut columns = Vec::with_capacity(key.conditions.len());
        for &r in &key.conditions {
            columns.push(self.shared_cond_col_internal(r)?);
        }
        let amounts = match key.amounts {
            Some(r) => Some(self.shared_cond_col_internal(r)?),
            None => None,
        };
        let _one_builder = shared.map(|s| {
            s.grouped_build_mu[SharedCalcCaches::shard_idx(key)]
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        });
        let built = match shared.and_then(|s| s.get_expanding(key)) {
            Some(hit) => hit,
            None => {
                let built = ExpandingIndex::build(
                    amounts.as_deref(),
                    &columns,
                    crits,
                    &key.parts,
                    key.totals,
                    len,
                    &mut || self.check_abort(),
                )
                .map(Arc::new);
                if self.aborted {
                    return None;
                }
                if let Some(s) = shared {
                    s.put_expanding(key.clone(), built.clone());
                }
                built
            }
        };
        if self.expanding_ifs.len() >= 128 {
            self.expanding_ifs.clear();
        }
        self.expanding_ifs.insert(key.clone(), built.clone());
        built
    }

    /// True once two different end rows were asked for the same start cell, so a single short
    /// formula such as `=COUNTIFS($A$2:A5,"x")` never reads a whole long column.
    pub(super) fn is_expanding_anchor(&mut self, sheet: usize, r1: i64, col: i64, r2: i64) -> bool {
        // `A:A` is cut to its used rows by some callers; both forms are the same range.
        let r2 = r2.min(i64::from(self.col_max_row(sheet, col as u32)));
        let anchor = (sheet, r1, col);
        match self.expanding_cond_ends.get(&anchor).copied() {
            Some(None) => true,
            Some(Some(previous)) if previous != r2 => {
                self.expanding_cond_ends.insert(anchor, None);
                true
            }
            Some(Some(_)) => false,
            None => {
                if self.expanding_cond_ends.len() >= 1024 {
                    self.expanding_cond_ends.clear();
                }
                self.expanding_cond_ends.insert(anchor, Some(r2));
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, Value, Workbook, formula::{Node, parse}};

    fn put(wb: &mut Workbook, r: u32, c: u32, value: Value) {
        wb.sheet_mut(0).set(r, c, Cell { value, formula: None });
    }

    fn put_formula(wb: &mut Workbook, r: u32, c: u32, formula: String) {
        wb.sheet_mut(0).set(r, c, Cell { value: Value::Empty, formula: Some(formula.into()) });
    }

    /// Mixed types on purpose: the index must agree with reading the cells one by one.
    fn mixed_book(rows: u32) -> Workbook {
        let mut wb = Workbook::new_blank();
        for r in 1..=rows {
            let a = match r % 17 {
                0 => Value::Empty,
                1 => Value::text("ABC"),
                2 => Value::text("abc"),
                3 => Value::text("销售"),
                4 => Value::text("12"),
                5 => Value::Number(12.0),
                6 => Value::Bool(true),
                7 => Value::text("TRUE"),
                8 => Value::text(""),
                9 => Value::text("a*c"),
                n => Value::Number(f64::from(n % 4)),
            };
            put(&mut wb, r, 0, a);
            let b = match r % 11 {
                0 => Value::text("n/a"),
                1 => Value::Empty,
                n => Value::Number(f64::from((r * 7919 + n) % 97) / 4.0),
            };
            put(&mut wb, r, 1, b);
            let c = match r % 13 {
                0 => Value::Empty,
                1 => Value::text("7"),
                _ => Value::Number(f64::from(r) * 0.1),
            };
            put(&mut wb, r, 2, c);
            put(&mut wb, r, 3, Value::Number(f64::from(r % 50)));
        }
        wb
    }

    /// Every formula `{r}` stands for the current 1-based row.
    fn check(wb: &Workbook, rows: u32, formulas: &[&str]) {
        for formula in formulas {
            let mut calc = Calc::new(wb);
            for r in (2..=rows + 6).step_by(7).chain([rows + 1, 3, 40]) {
                let text = formula.replace("{r}", &r.to_string());
                let node = parse(&text).unwrap();
                let Node::Func(name, args) = &node else { unreachable!() };
                let want = Calc::new(wb).call_generic(name.as_str(), args, 0);
                assert_eq!(calc.eval_node(&node, 0), want, "{text}");
            }
            assert!(calc.expanding_ifs.values().any(Option::is_some), "no index was used for {formula}");
        }
    }

    #[test]
    fn cumulative_criteria_match_reading_every_cell() {
        let wb = mixed_book(900);
        check(&wb, 900, &[
            "COUNTIFS($A$2:A{r},A{r})",
            "COUNTIFS($A$2:A{r},A{r},$B$2:B{r},B{r})",
            "COUNTIFS($A$2:A{r},A{r},$B$2:B{r},\">\"&B{r})",
            "COUNTIFS($A$2:A{r},A{r},$B$2:B{r},\"<>\")",
            "COUNTIFS($A$2:A{r},\"\")",
            "COUNTIFS($A$2:A{r},\"=\",$B$2:B{r},\"<>5\")",
            "COUNTIFS($A$2:A{r},\"a*\",$D$2:D{r},D{r})",
            "COUNTIFS($B$2:B{r},\">=\"&D{r},$B$2:B{r},\"<\"&D{r}+5)",
            "COUNTIF($B$2:B{r},\">\"&B{r})",
            "SUMIF($B$2:B{r},\"<=\"&B{r},$C$2:C{r})",
            "SUMIF($B$2:B{r},\"<=\"&B{r},$D$2:D{r})",
            "SUMIFS($C$2:C{r},$A$2:A{r},A{r},$D$2:D{r},\"<\"&D{r})",
            "SUMIFS($D$2:D{r},$B$2:B{r},\">\"&B{r},$B$2:B{r},\"<=20\")",
            "SUMIFS($C$2:C{r},$A$2:A{r},A{r})",
            "AVERAGEIF($A$2:A{r},A{r},$C$2:C{r})",
            "AVERAGEIFS($C$2:C{r},$A$2:A{r},A{r},$B$2:B{r},\">3\")",
            "MINIFS($C$2:C{r},$A$2:A{r},A{r})",
            "MAXIFS($C$2:C{r},$A$2:A{r},A{r},$B$2:B{r},\"<\"&B{r})",
        ]);
    }

    #[test]
    fn cumulative_totals_stop_at_the_first_matching_error() {
        let mut wb = mixed_book(600);
        for (r, e) in [(90, ErrKind::Na), (91, ErrKind::Div0), (300, ErrKind::Ref), (411, ErrKind::Num)] {
            put(&mut wb, r, 2, Value::Error(e));
            put(&mut wb, r + 20, 0, Value::Error(e));
        }
        check(&wb, 600, &[
            "SUMIFS($C$2:C{r},$A$2:A{r},A{r},$D$2:D{r},\"<40\")",
            "SUMIFS($C$2:C{r},$B$2:B{r},\">\"&B{r})",
            "MAXIFS($C$2:C{r},$D$2:D{r},D{r})",
            "COUNTIFS($A$2:A{r},A{r})",
        ]);
    }

    #[test]
    fn one_index_serves_the_whole_cumulative_column() {
        let wb = mixed_book(2_000);
        let shared = SharedCalcCaches::default();
        let mut calc = Calc::new(&wb);
        calc.shared = Some(&shared);
        for r in 2..=2_001 {
            let node = parse(&format!("SUMIFS($C$2:C{r},$A$2:A{r},A{r},$D$2:D{r},D{r})")).unwrap();
            calc.eval_node(&node, 0);
        }
        // One per kind of criterion in column A: number, text, true/false, blank and "a*c".
        assert_eq!(calc.expanding_ifs.len(), 5);
        // Before, the condition columns were read again for every row: about six million cells.
        assert!(calc.range_reads < 20_000, "{} cells were read", calc.range_reads);
    }

    #[test]
    fn varying_criteria_without_a_group_do_not_build_an_index_each() {
        let wb = mixed_book(800);
        let mut calc = Calc::new(&wb);
        for r in 2..=801 {
            let text = format!("COUNTIFS($A$2:A{r},\"<>\"&D{r},$B$2:B{r},\">1\")");
            let node = parse(&text).unwrap();
            let Node::Func(name, args) = &node else { unreachable!() };
            let want = Calc::new(&wb).call_generic(name.as_str(), args, 0);
            assert_eq!(calc.eval_node(&node, 0), want, "{text}");
        }
        assert!(calc.expanding_ifs.len() <= MAX_FIXED_VARIANTS);
    }

    #[test]
    fn cumulative_formulas_over_formula_columns_recalculate_after_an_edit() {
        let rows = 700u32;
        let mut wb = mixed_book(rows);
        for r in 1..=rows {
            let n = r + 1;
            put_formula(&mut wb, r, 4, format!("=C{n}*2"));
            put_formula(&mut wb, r, 5, format!("=COUNTIFS($A$2:A{n},A{n},$D$2:D{n},D{n})"));
            put_formula(&mut wb, r, 6, format!("=SUMIFS($E$2:E{n},$D$2:D{n},D{n},$B$2:B{n},\"<20\")"));
            // Sums its own earlier results, so the whole column can never be indexed up front.
            put_formula(&mut wb, r, 7, format!("=SUMIFS(H$1:H{r},$D$1:D{r},D{n})+1"));
        }
        let verify = |wb: &Workbook| {
            for r in (1..=rows).step_by(23).chain([rows]) {
                for c in 5..=7 {
                    let text = wb.sheet(0).get(r, c).unwrap().formula.as_deref().unwrap()[1..].to_string();
                    let (call, extra) = text.strip_suffix("+1").map_or((&*text, 0.0), |call| (call, 1.0));
                    let Node::Func(name, args) = parse(call).unwrap() else { unreachable!() };
                    let FValue::Number(n) = Calc::new(wb).call_generic(name.as_str(), &args, 0) else {
                        unreachable!()
                    };
                    let Value::Number(got) = wb.sheet(0).value(r, c) else { unreachable!() };
                    // The very first rows may use the ordinary index, which adds in another order.
                    assert!((got - n - extra).abs() <= 1e-12 * got.abs(), "({r}, {c}) {text}: {got}, not {n}");
                }
            }
        };
        crate::formula::recalc_all(&mut wb);
        verify(&wb);
        put(&mut wb, 60, 3, Value::Number(3.0));
        put(&mut wb, 61, 2, Value::Number(1_000.0));
        crate::formula::recalc_all(&mut wb);
        verify(&wb);
    }
}
