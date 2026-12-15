#[cfg(test)]
use super::Arg;
use super::fxhash::{FxBuildHasher, FxHashMap};
use super::lookup_cache::{CollatedRows, CondKey, SharedCondColumn, TextDict, TypedTextDict, lowercase_arc, lowercase_str};
use super::{
    CriteriaKey, ErrKind, FValue, MAX_ARRAY_CELLS, RangeKey, checked_array_len,
    functions::{Crit, criteria_number, range_cell_len},
};
use std::collections::VecDeque;
use std::sync::Arc;

/// Excel 16-accurate typed criterion for conditional aggregates (`CA-1`, `CA-2`, `CA-10`, `CA-25`).
///
/// Key semantics:
/// - Trims whitespace AFTER stripping comparison operators (`"> 5"`, `"= 1"`, `" 1 "`), while
///   keeping leading whitespace before an operator (`" >5"`, `" =1"`) or `" "` as literal text.
/// - Parses formatted numeric strings (`"1,000"`, `"12.5%"`, `"(100)"`, `"$1,000"`, `"¥1,000"`,
///   `"￥1,000"`) and Excel date/time strings (`"2024-01-15"`) as numbers.
/// - Requires `n.is_finite()` when parsing numeric criteria (`"INF"`, `"NaN"`, `"1e309"` are text).
/// - Numeric comparisons use 15 significant decimal digits, with no absolute epsilon near zero.
/// - Distinguishes `"="` (`EmptyOnly`), `"<>"` (`NonEmpty`, including `""`), and `""` (`BlankOrEmptyStr`).
/// - Blank cell criterion (`FValue::Empty`) coerces to numeric `= 0.0`.
/// - Typed `Bool` and `Error` criteria match ONLY `Bool`/`Error` cells, never text `"TRUE"`/`"#N/A"`.
/// - Wildcard mode activates ONLY when `*` or `?` is present; when active, `~` escapes any following
///   char and a trailing `~` is dropped (`"a~b"` is literal `"a~b"`, `"a~b*"` matches `"ab*"`).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct CondCrit {
    pub(super) kind: CondCritKind,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum CondCritKind {
    EmptyOnly,
    NonEmpty,
    BlankOrEmptyStr,
    Number { op: &'static str, val: f64 },
    ExactBool { op: &'static str, val: bool },
    ExactError { op: &'static str, err: ErrKind },
    Text { op: &'static str, lower: Arc<str>, wild: bool },
    Never,
    TooLong,
}

fn parse_error_kind(s: &str) -> Option<ErrKind> {
    if !s.starts_with('#') || s != s.trim() {
        return None;
    }
    ErrKind::from_text(s)
}

/// Returns true iff `pat` activates Excel `COUNTIF`/`SUMIF`/`*IFS` wildcard mode (`*` or `?` present).
/// Per Excel 16 (`P1-15`), `COUNTIF("A~B")` is literal `"A~B"`, whereas `COUNTIF("A~B*")` enters
/// wildcard mode where `~` escapes any following char (`"AB*"`).
pub(super) fn cond_is_wildcard(pat: &str) -> bool {
    super::functions::crit_is_wildcard(pat)
}

/// Case-insensitive wildcard matcher delegating to the unified Excel 16 `wildcard_match_ci`
/// (`~` escapes any following char, trailing `~` dropped, Greek final sigma preserved).
pub(super) fn cond_wildcard_match_ci(pat: &str, text: &str) -> bool {
    super::functions::wildcard_match_ci(pat, text)
}

impl CondCrit {
    pub(super) fn from_fvalue(v: &FValue) -> Self {
        match v {
            FValue::Empty => Self {
                kind: CondCritKind::Number { op: "=", val: 0.0 },
            },
            FValue::Number(n) => {
                if n.is_finite() {
                    Self {
                        kind: CondCritKind::Number {
                            op: "=",
                            val: criteria_number(*n),
                        },
                    }
                } else {
                    Self {
                        kind: CondCritKind::Never,
                    }
                }
            }
            FValue::Bool(b) => Self {
                kind: CondCritKind::ExactBool { op: "=", val: *b },
            },
            FValue::Error(e) => Self {
                kind: CondCritKind::ExactError { op: "=", err: *e },
            },
            FValue::Text(s) => Self::parse_str(s),
            FValue::Array(a) => Self::from_fvalue(&a.get(0, 0)),
            FValue::Lambda(_) => Self {
                kind: CondCritKind::Never,
            },
        }
    }

    pub(super) fn too_long(&self) -> bool {
        self.kind == CondCritKind::TooLong
    }

    pub(super) fn parse_str(crit: &str) -> Self {
        if super::functions::legacy_text_too_long(crit) {
            return Self { kind: CondCritKind::TooLong };
        }
        if crit.is_empty() {
            return Self {
                kind: CondCritKind::BlankOrEmptyStr,
            };
        }
        let (op, rest, explicit_op) = if let Some(x) = crit.strip_prefix(">=") {
            (">=", x, true)
        } else if let Some(x) = crit.strip_prefix("<=") {
            ("<=", x, true)
        } else if let Some(x) = crit.strip_prefix("<>") {
            ("<>", x, true)
        } else if let Some(x) = crit.strip_prefix('>') {
            (">", x, true)
        } else if let Some(x) = crit.strip_prefix('<') {
            ("<", x, true)
        } else if let Some(x) = crit.strip_prefix('=') {
            ("=", x, true)
        } else {
            ("=", crit, false)
        };
        if explicit_op && rest.is_empty() {
            if op == "=" {
                return Self {
                    kind: CondCritKind::EmptyOnly,
                };
            }
            if op == "<>" {
                return Self {
                    kind: CondCritKind::NonEmpty,
                };
            }
            return Self { kind: CondCritKind::Never };
        }
        if rest.eq_ignore_ascii_case("true") {
            return Self {
                kind: CondCritKind::ExactBool { op, val: true },
            };
        }
        if rest.eq_ignore_ascii_case("false") {
            return Self {
                kind: CondCritKind::ExactBool { op, val: false },
            };
        }
        if let Some(err) = parse_error_kind(rest) {
            return Self {
                kind: CondCritKind::ExactError { op, err },
            };
        }
        if let Some(n) = super::value::parse_excel_criteria_number(rest) {
            return Self {
                kind: CondCritKind::Number {
                    op,
                    val: criteria_number(n),
                },
            };
        }
        Self {
            kind: CondCritKind::Text {
                op,
                lower: lowercase_str(rest),
                wild: cond_is_wildcard(rest),
            },
        }
    }

    #[inline]
    pub(super) fn numeric_bounds(&self) -> Option<(&'static str, f64)> {
        match self.kind {
            CondCritKind::Number { op, val }
                if val.is_finite() && matches!(op, ">" | "<" | ">=" | "<=" | "<>") =>
            {
                Some((op, val))
            }
            _ => None,
        }
    }

    #[inline]
    pub(super) fn is_exact_indexable(&self) -> bool {
        matches!(
            self.kind,
            CondCritKind::EmptyOnly
                | CondCritKind::BlankOrEmptyStr
                | CondCritKind::Number { op: "=", .. }
                | CondCritKind::ExactBool { op: "=", .. }
                | CondCritKind::ExactError { op: "=", .. }
                | CondCritKind::Text {
                    op: "=",
                    wild: false,
                    ..
                }
                | CondCritKind::Never
        )
    }

    #[inline]
    pub(super) fn needs_number_index(&self) -> bool {
        matches!(self.kind, CondCritKind::Number { .. })
    }

    #[inline]
    pub(super) fn matches_empty(&self) -> bool {
        self.matches(&FValue::Empty)
    }

    #[inline]
    pub(super) fn matches(&self, v: &FValue) -> bool {
        match &self.kind {
            CondCritKind::EmptyOnly => matches!(v, FValue::Empty),
            CondCritKind::NonEmpty => !matches!(v, FValue::Empty),
            CondCritKind::BlankOrEmptyStr => {
                matches!(v, FValue::Empty) || matches!(v, FValue::Text(s) if s.is_empty())
            }
            CondCritKind::Never | CondCritKind::TooLong => false,
            CondCritKind::Number { op, val } => {
                let n = match v {
                    FValue::Number(x) => *x,
                    FValue::Text(s) if *op == "=" => {
                        match super::value::parse_excel_criteria_number(s) {
                            Some(x) => x,
                            None => return false,
                        }
                    }
                    _ => return *op == "<>",
                };
                let n = criteria_number(n);
                match *op {
                    ">=" => n >= *val,
                    "<=" => n <= *val,
                    ">" => n > *val,
                    "<" => n < *val,
                    "<>" => n != *val,
                    _ => n == *val,
                }
            }
            CondCritKind::ExactBool { op, val } => match v {
                FValue::Bool(b) => match *op {
                    "=" => *b == *val,
                    "<>" => *b != *val,
                    ">" => *b > *val,
                    "<" => *b < *val,
                    ">=" => *b >= *val,
                    "<=" => *b <= *val,
                    _ => false,
                },
                _ => *op == "<>",
            },
            CondCritKind::ExactError { op, err } => match v {
                FValue::Error(e) => match *op {
                    "=" => *e == *err,
                    "<>" => *e != *err,
                    _ => false,
                },
                _ => *op == "<>",
            },
            CondCritKind::Text { op, lower, wild } => match v {
                FValue::Text(s) => {
                    if *wild && matches!(*op, "=" | "<>") {
                        let m = cond_wildcard_match_ci(lower, s);
                        return if *op == "<>" { !m } else { m };
                    }
                    let ord = super::value::compare_text(s, lower);
                    match *op {
                        "<>" => !ord.is_eq(),
                        ">" => ord.is_gt(),
                        "<" => ord.is_lt(),
                        ">=" => !ord.is_lt(),
                        "<=" => !ord.is_gt(),
                        _ => ord.is_eq(),
                    }
                }
                _ => *op == "<>",
            },
        }
    }
}

/// Broadcast one or more criterion arguments (`CA-1`) into an output shape `(rows, cols)` and
/// per-cell criterion tuples.
/// - Returns `Ok(None)` when all criterion arguments are scalar (no array lifting needed).
/// - Returns `Ok(Some((rows, cols, tuples)))` when at least one criterion is a multi-cell array.
///   Out-of-bounds broadcast cells (mismatched dimensions per `DA-4`) are represented as `None`
///   and evaluate to `FValue::Error(ErrKind::Na)`.
#[allow(dead_code)]
pub(super) fn broadcast_criteria_tuples(
    criteria_args: &[FValue],
) -> Result<Option<(usize, usize, Vec<Option<Vec<CondCrit>>>)>, ErrKind> {
    let mut has_array = false;
    let mut out_rows = 1usize;
    let mut out_cols = 1usize;
    for arg in criteria_args {
        if let FValue::Array(a) = arg
            && (a.rows > 1 || a.cols > 1)
        {
            has_array = true;
            out_rows = out_rows.max(a.rows);
            out_cols = out_cols.max(a.cols);
        }
    }
    if !has_array {
        return Ok(None);
    }
    let total = checked_array_len(out_rows, out_cols, MAX_ARRAY_CELLS)?;
    let mut tuples = Vec::with_capacity(total);
    for r in 0..out_rows {
        for c in 0..out_cols {
            let mut row_crits = Vec::with_capacity(criteria_args.len());
            let mut oob = false;
            for arg in criteria_args {
                match arg {
                    FValue::Array(a) => {
                        let rr = if a.rows == 1 {
                            0
                        } else if r < a.rows {
                            r
                        } else {
                            oob = true;
                            break;
                        };
                        let cc = if a.cols == 1 {
                            0
                        } else if c < a.cols {
                            c
                        } else {
                            oob = true;
                            break;
                        };
                        row_crits.push(CondCrit::from_fvalue(&a.get(rr, cc)));
                    }
                    scalar => row_crits.push(CondCrit::from_fvalue(scalar)),
                }
            }
            if oob {
                tuples.push(None);
            } else {
                tuples.push(Some(row_crits));
            }
        }
    }
    Ok(Some((out_rows, out_cols, tuples)))
}

const SORTED_BLOCK: usize = 256;
const EXACT_INT_LIMIT: u64 = 1 << 53;

// A single numeric inequality can be answered from two cut points in a sorted column.
// Only exactly summable integer amounts may change summation order.
// Uses 256-entry block prefix sums so value-column delta patching touches O(changed_rows + blocks)
// instead of rewriting an O(N) prefix array!
#[derive(Clone, Debug)]
pub(crate) struct Sorted {
    keys: Arc<Vec<f64>>,
    weights: Option<Arc<Vec<i64>>>,
    present_bits: Option<Arc<Vec<u64>>>,
    block_prefix: Option<Vec<i64>>,
    block_cnt_prefix: Option<Vec<u32>>,
    /// Fast path when every row in `vals` has the identical exact integer `w`:
    /// eliminates 200k random page dereferences and `weights`/`block_prefix` allocations!
    uniform_weight: Option<i64>,
    total: i64,
    total_cnt: u32,
    abs_total: u64,
}

impl Sorted {
    fn compute_block_prefixes(
        weights: &[i64],
        present_bits: &[u64],
        from_block: usize,
        bp: &mut Vec<i64>,
        bc: &mut Vec<u32>,
    ) {
        let m = weights.len();
        let num_blocks = m.div_ceil(SORTED_BLOCK);
        bp.resize(num_blocks + 1, 0);
        bc.resize(num_blocks + 1, 0);
        let start_b = from_block.min(num_blocks);
        let mut run_sum = bp[start_b];
        let mut run_cnt = bc[start_b];
        for b in start_b..num_blocks {
            let s = b * SORTED_BLOCK;
            let e = (s + SORTED_BLOCK).min(m);
            let mut bsum = 0i64;
            for &w in &weights[s..e] {
                bsum += w;
            }
            let sw = b * (SORTED_BLOCK / 64);
            let ew = e / 64;
            let mut bcnt = 0u32;
            for &word in &present_bits[sw..ew] {
                bcnt += word.count_ones();
            }
            let rem = e & 63;
            if rem != 0 {
                bcnt += (present_bits[ew] & ((1u64 << rem) - 1)).count_ones();
            }
            run_sum += bsum;
            run_cnt += bcnt;
            bp[b + 1] = run_sum;
            bc[b + 1] = run_cnt;
        }
    }

    fn build(keys: &[FValue], amounts: Option<&[FValue]>) -> Option<Self> {
        let n = keys.len().min(amounts.map_or(usize::MAX, |v| v.len()));
        let mut rows = Vec::with_capacity(n);
        let mut total = 0i64;
        let mut total_cnt = 0u32;
        let mut absolute = 0u64;
        for (i, key) in keys[..n].iter().enumerate() {
            let (amount, has_num) = match amounts {
                None => (1i64, 1u32),
                Some(v) => match v[i] {
                    FValue::Error(_) => return None,
                    FValue::Number(x) => {
                        if !x.is_finite() || x.fract() != 0.0 || x.abs() > EXACT_INT_LIMIT as f64 {
                            return None;
                        }
                        let weight = x as i64;
                        absolute += weight.unsigned_abs();
                        if absolute > EXACT_INT_LIMIT {
                            return None;
                        }
                        (weight, 1u32)
                    }
                    _ => (0i64, 0u32),
                },
            };
            total += amount;
            total_cnt += has_num;
            match key {
                FValue::Number(value) => {
                    if !value.is_finite() {
                        return None;
                    }
                    rows.push((criteria_number(*value), amount, has_num));
                }
                FValue::Text(s) if super::value::parse_excel_criteria_number(s).is_some() => {
                    // Numeric/date text strings match `=`/`<>` differently from `<`/`<=`/`>`/`>=` in Excel.
                    return None;
                }
                _ => {}
            }
        }
        rows.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let m = rows.len();
        let mut sorted_keys = Vec::with_capacity(m);
        if amounts.is_none() {
            for (value, _, _) in rows {
                sorted_keys.push(value);
            }
            return Some(Self {
                keys: Arc::new(sorted_keys),
                weights: None,
                present_bits: None,
                block_prefix: None,
                block_cnt_prefix: None,
                uniform_weight: None,
                total,
                total_cnt,
                abs_total: absolute,
            });
        }
        let mut weights = Vec::with_capacity(m);
        let mut present_bits = vec![0u64; m.div_ceil(64)];
        for (i, (value, amount, has_num)) in rows.into_iter().enumerate() {
            sorted_keys.push(value);
            weights.push(amount);
            if has_num != 0 {
                present_bits[i >> 6] |= 1u64 << (i & 63);
            }
        }
        let mut bp = Vec::new();
        let mut bc = Vec::new();
        Self::compute_block_prefixes(&weights, &present_bits, 0, &mut bp, &mut bc);
        Some(Self {
            keys: Arc::new(sorted_keys),
            weights: Some(Arc::new(weights)),
            present_bits: Some(Arc::new(present_bits)),
            block_prefix: Some(bp),
            block_cnt_prefix: Some(bc),
            uniform_weight: None,
            total,
            total_cnt,
            abs_total: absolute,
        })
    }

    /// Returns true if `cond` contains non-empty text cells not already in `coerced_ok`
    /// that parse as formatted numbers or Excel date/time strings.
    fn cond_has_extra_coerced_text(cond: &SharedCondColumn) -> bool {
        if !cond.has_non_num || !cond.has_non_coerced_text {
            return false;
        }
        let Some(dict) = cond.typed_dict() else {
            return true;
        };
        dict.keys().any(|k| {
            matches!(k, CondKey::Text(s) if super::value::parse_excel_criteria_number(s).is_some())
        })
    }

    /// Zero-sort, zero-`Vec<FValue>` build directly from incrementally maintained `SharedCondColumn`s.
    fn build_from_cond(
        cond: &SharedCondColumn,
        vals: Option<&SharedCondColumn>,
    ) -> Option<Self> {
        if cond.has_coerced_non_strict
            || vals.is_some_and(|v| v.has_error)
            || Self::cond_has_extra_coerced_text(cond)
        {
            return None;
        }
        let sorted = cond.sorted_nums()?;
        let n = cond.len.min(vals.map_or(usize::MAX, |v| v.len));
        let full_span = vals.is_none_or(|v| v.len == n) && cond.len == n;

        let mut uniform_weight: Option<i64> = None;
        let (total, total_cnt, abs_total) = match vals {
            None => (n as i64, n as u32, n as u64),
            Some(vc) if full_span => {
                let mut tot = 0i64;
                let mut abs_sum = 0u64;
                let mut cnt = 0u32;
                let first_val = vc.pages.first().map(|p| p.min_num);
                let mut all_uniform = first_val.is_some();
                for p in &vc.pages {
                    if !p.all_exact_int {
                        return None;
                    }
                    if all_uniform
                        && (p.num_count != p.rows_in_page
                            || p.min_num != p.max_num
                            || Some(p.min_num) != first_val)
                    {
                        all_uniform = false;
                    }
                    tot = tot.wrapping_add(p.int_sum);
                    abs_sum = abs_sum.saturating_add(p.int_abs_sum);
                    if abs_sum > EXACT_INT_LIMIT {
                        return None;
                    }
                    cnt += p.num_count as u32;
                }
                if all_uniform && let Some(fv) = first_val {
                    uniform_weight = Some(fv as i64);
                }
                (tot, cnt, abs_sum)
            }
            Some(vc) => {
                let mut tot = 0i64;
                let mut abs_sum = 0u64;
                let mut cnt = 0u32;
                for row in 0..n {
                    if let Some(x) = vc.strict_number_opt_at(row) {
                        if !x.is_finite() || x.fract() != 0.0 || x.abs() > EXACT_INT_LIMIT as f64 {
                            return None;
                        }
                        let w = x as i64;
                        abs_sum = abs_sum.saturating_add(w.unsigned_abs());
                        if abs_sum > EXACT_INT_LIMIT {
                            return None;
                        }
                        tot += w;
                        cnt += 1;
                    }
                }
                (tot, cnt, abs_sum)
            }
        };

        let m = if cond.len == n {
            sorted.len()
        } else {
            sorted.iter().filter(|&&(_, r)| (r as usize) < n).count()
        };
        let mut sorted_keys = Vec::with_capacity(m);
        if vals.is_none() || uniform_weight.is_some() {
            if cond.len == n {
                sorted_keys.extend(sorted.iter().map(|&(k, _)| k));
            } else {
                for &(k, r) in sorted.iter() {
                    if (r as usize) < n {
                        sorted_keys.push(k);
                    }
                }
            }
            return Some(Self {
                keys: Arc::new(sorted_keys),
                weights: None,
                present_bits: None,
                block_prefix: None,
                block_cnt_prefix: None,
                uniform_weight,
                total,
                total_cnt,
                abs_total,
            });
        }
        let vc = vals.unwrap();
        let mut weights = Vec::with_capacity(m);
        let mut present_bits = vec![0u64; m.div_ceil(64)];
        let vr1 = vc.r1;
        let v_first_page = vr1 >> 8;
        let v_pages = vc.pages.as_slice();
        let mut pos = 0usize;
        for &(k, r) in sorted.iter() {
            if (r as usize) >= n {
                continue;
            }
            let abs_row = vr1 + r;
            let p_idx = ((abs_row >> 8) - v_first_page) as usize;
            let page = &v_pages[p_idx];
            let local = (abs_row & 255) as usize - page.start_in_slab as usize;
            if (page.strict_num_ok[local >> 6] & (1u64 << (local & 63))) != 0 {
                weights.push(page.coerced_nums[local] as i64);
                present_bits[pos >> 6] |= 1u64 << (pos & 63);
            } else {
                weights.push(0);
            }
            sorted_keys.push(k);
            pos += 1;
        }
        let mut bp = Vec::new();
        let mut bc = Vec::new();
        Self::compute_block_prefixes(&weights, &present_bits, 0, &mut bp, &mut bc);
        Some(Self {
            keys: Arc::new(sorted_keys),
            weights: Some(Arc::new(weights)),
            present_bits: Some(Arc::new(present_bits)),
            block_prefix: Some(bp),
            block_cnt_prefix: Some(bc),
            uniform_weight: None,
            total,
            total_cnt,
            abs_total,
        })
    }

    /// O(changed_rows * log M + blocks) incremental value-column patch when `cond` is unchanged!
    fn try_patch_values_from_cond(
        &self,
        cond: &SharedCondColumn,
        old_vals: &SharedCondColumn,
        new_vals: &SharedCondColumn,
        changed_val_pages: &[usize],
    ) -> Option<Self> {
        let n = cond.len;
        if old_vals.len != n
            || new_vals.len != n
            || old_vals.r1 != new_vals.r1
            || new_vals.has_error
            || cond.has_coerced_non_strict
        {
            return None;
        }
        if self.uniform_weight.is_some() {
            // If previously uniform, check if still uniform with same weight; else rebuild weights once
            return None;
        }
        let sorted = cond.sorted_nums()?;
        if sorted.len() != self.keys.len() {
            return None;
        }
        let mut weights_arc = self.weights.clone()?;
        let mut bits_arc = self.present_bits.clone()?;
        let mut bp = self.block_prefix.clone()?;
        let mut bc = self.block_cnt_prefix.clone()?;
        let mut total = self.total;
        let mut total_cnt = self.total_cnt;
        let mut abs_total = self.abs_total;
        let mut min_dirty_pos = usize::MAX;
        let mut any_row_diff = false;

        for &p_idx in changed_val_pages {
            let new_p = new_vals.pages.get(p_idx)?;
            let old_p = old_vals.pages.get(p_idx)?;
            if !new_p.all_exact_int || new_p.rows_in_page != old_p.rows_in_page {
                return None;
            }
            let base_row = new_vals.page_offsets[p_idx] as usize;
            for local in 0..new_p.rows_in_page as usize {
                let old_has = (old_p.strict_num_ok[local >> 6] & (1u64 << (local & 63))) != 0;
                let new_has = (new_p.strict_num_ok[local >> 6] & (1u64 << (local & 63))) != 0;
                let old_w = if old_has { old_p.coerced_nums[local] as i64 } else { 0 };
                let new_w = if new_has { new_p.coerced_nums[local] as i64 } else { 0 };
                if old_has == new_has && old_w == new_w {
                    continue;
                }
                total = total.wrapping_add(new_w - old_w);
                total_cnt = total_cnt
                    .wrapping_add(u32::from(new_has))
                    .wrapping_sub(u32::from(old_has));
                abs_total = abs_total
                    .saturating_sub(old_w.unsigned_abs())
                    .saturating_add(new_w.unsigned_abs());
                if abs_total > EXACT_INT_LIMIT {
                    return None;
                }
                let row = base_row + local;
                if let Some(k) = cond.strict_number_opt_at(row) {
                    let row_u32 = row as u32;
                    let pos = sorted
                        .binary_search_by(|&(sk, sr)| sk.total_cmp(&k).then_with(|| sr.cmp(&row_u32)))
                        .ok()?;
                    Arc::make_mut(&mut weights_arc)[pos] = new_w;
                    let bits = Arc::make_mut(&mut bits_arc);
                    if new_has {
                        bits[pos >> 6] |= 1u64 << (pos & 63);
                    } else {
                        bits[pos >> 6] &= !(1u64 << (pos & 63));
                    }
                    min_dirty_pos = min_dirty_pos.min(pos);
                    any_row_diff = true;
                }
            }
        }

        if any_row_diff {
            Self::compute_block_prefixes(
                &weights_arc,
                &bits_arc,
                min_dirty_pos / SORTED_BLOCK,
                &mut bp,
                &mut bc,
            );
        }

        Some(Self {
            keys: self.keys.clone(),
            weights: Some(weights_arc),
            present_bits: Some(bits_arc),
            block_prefix: Some(bp),
            block_cnt_prefix: Some(bc),
            uniform_weight: None,
            total,
            total_cnt,
            abs_total,
        })
    }

    #[cfg(test)]
    fn query(&self, op: &str, n: f64) -> FValue {
        self.query_fn(0, op, n)
    }

    #[inline]
    fn sum_at(&self, pos: usize) -> i64 {
        if let Some(w) = self.uniform_weight {
            return pos as i64 * w;
        }
        let (Some(bp), Some(ws)) = (&self.block_prefix, &self.weights) else {
            return pos as i64;
        };
        let blk = pos / SORTED_BLOCK;
        let mut s = bp[blk];
        for &w in &ws[blk * SORTED_BLOCK..pos] {
            s += w;
        }
        s
    }

    #[inline]
    fn cnt_at(&self, pos: usize) -> u32 {
        if self.uniform_weight.is_some() {
            return pos as u32;
        }
        let (Some(bc), Some(pb)) = (&self.block_cnt_prefix, &self.present_bits) else {
            return pos as u32;
        };
        let blk = pos / SORTED_BLOCK;
        let mut c = bc[blk];
        let start_word = blk * (SORTED_BLOCK / 64);
        let end_word = pos >> 6;
        for &word in &pb[start_word..end_word] {
            c += word.count_ones();
        }
        let rem = pos & 63;
        if rem != 0 {
            c += (pb[end_word] & ((1u64 << rem) - 1)).count_ones();
        }
        c
    }

    fn query_fn(&self, function: u8, op: &str, n: f64) -> FValue {
        let m = self.keys.len();
        let numeric_sum = self.sum_at(m);
        let numeric_cnt = self.cnt_at(m);
        let (sum, cnt) = match op {
            "<" => {
                let p = self.keys.partition_point(|x| *x < n);
                (self.sum_at(p), self.cnt_at(p))
            }
            "<=" => {
                let p = self.keys.partition_point(|x| *x <= n);
                (self.sum_at(p), self.cnt_at(p))
            }
            ">" => {
                let p = self.keys.partition_point(|x| *x <= n);
                (numeric_sum - self.sum_at(p), numeric_cnt - self.cnt_at(p))
            }
            ">=" => {
                let p = self.keys.partition_point(|x| *x < n);
                (numeric_sum - self.sum_at(p), numeric_cnt - self.cnt_at(p))
            }
            "<>" => {
                let lo = self.keys.partition_point(|x| *x < n);
                let hi = self.keys.partition_point(|x| *x <= n);
                (
                    self.total - (self.sum_at(hi) - self.sum_at(lo)),
                    self.total_cnt - (self.cnt_at(hi) - self.cnt_at(lo)),
                )
            }
            _ => unreachable!(),
        };
        match function {
            2 | 3 => {
                if cnt == 0 {
                    FValue::Error(ErrKind::Div0)
                } else {
                    FValue::number(sum as f64 / cnt as f64)
                }
            }
            _ => FValue::number(sum as f64),
        }
    }
}

#[derive(Clone, Debug)]
struct MinMaxOrdered {
    keys: Vec<f64>,
    prefix_min: Vec<f64>,
    suffix_min: Vec<f64>,
    prefix_max: Vec<f64>,
    suffix_max: Vec<f64>,
    non_key_min: f64,
    non_key_max: f64,
}

impl MinMaxOrdered {
    fn build(keys: &[FValue], amounts: &[FValue]) -> Option<Self> {
        let n = keys.len().min(amounts.len());
        let mut rows: Vec<(f64, Option<f64>)> = Vec::with_capacity(n);
        let mut non_key_min = f64::INFINITY;
        let mut non_key_max = f64::NEG_INFINITY;
        for i in 0..n {
            let val = match amounts[i] {
                FValue::Error(_) => return None,
                FValue::Number(v) => {
                    if !v.is_finite() {
                        return None;
                    }
                    Some(v)
                }
                _ => None,
            };
            match &keys[i] {
                FValue::Number(k) => {
                    if !k.is_finite() {
                        return None;
                    }
                    rows.push((criteria_number(*k), val));
                }
                FValue::Text(s) if super::value::parse_excel_criteria_number(s).is_some() => {
                    return None
                }
                _ => {
                    if let Some(v) = val {
                        non_key_min = non_key_min.min(v);
                        non_key_max = non_key_max.max(v);
                    }
                }
            }
        }
        rows.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        Some(Self::finish_from_sorted(rows, non_key_min, non_key_max))
    }

    fn build_from_cond(cond: &SharedCondColumn, vals: &SharedCondColumn) -> Option<Self> {
        if vals.has_non_finite
            || vals.has_error
            || cond.has_coerced_non_strict
            || Sorted::cond_has_extra_coerced_text(cond)
        {
            return None;
        }
        let sorted = cond.sorted_nums()?;
        let n = cond.len.min(vals.len);
        let mut non_key_min = f64::INFINITY;
        let mut non_key_max = f64::NEG_INFINITY;
        if cond.has_non_num {
            for (page, &base) in cond.pages.iter().zip(cond.page_offsets.iter()) {
                if !page.has_non_num {
                    continue;
                }
                for local in 0..page.rows_in_page as usize {
                    let row = base as usize + local;
                    if row >= n {
                        break;
                    }
                    if !page.has_coerced_num(local)
                        && let Some(v) = vals.strict_number_opt_at(row)
                    {
                        non_key_min = non_key_min.min(v);
                        non_key_max = non_key_max.max(v);
                    }
                }
            }
        }
        let mut rows: Vec<(f64, Option<f64>)> = Vec::with_capacity(sorted.len().min(n));
        for &(k, r) in sorted.iter() {
            if (r as usize) >= n {
                continue;
            }
            rows.push((k, vals.strict_number_opt_at(r as usize)));
        }
        Some(Self::finish_from_sorted(rows, non_key_min, non_key_max))
    }

    fn finish_from_sorted(
        rows: Vec<(f64, Option<f64>)>,
        non_key_min: f64,
        non_key_max: f64,
    ) -> Self {
        let m = rows.len();
        let mut prefix_min = vec![f64::INFINITY; m + 1];
        let mut prefix_max = vec![f64::NEG_INFINITY; m + 1];
        for (i, &(_, val)) in rows.iter().enumerate() {
            prefix_min[i + 1] = match val {
                Some(v) => prefix_min[i].min(v),
                None => prefix_min[i],
            };
            prefix_max[i + 1] = match val {
                Some(v) => prefix_max[i].max(v),
                None => prefix_max[i],
            };
        }
        let mut suffix_min = vec![f64::INFINITY; m + 1];
        let mut suffix_max = vec![f64::NEG_INFINITY; m + 1];
        for (i, &(_, val)) in rows.iter().enumerate().rev() {
            suffix_min[i] = match val {
                Some(v) => suffix_min[i + 1].min(v),
                None => suffix_min[i + 1],
            };
            suffix_max[i] = match val {
                Some(v) => suffix_max[i + 1].max(v),
                None => suffix_max[i + 1],
            };
        }
        let sorted_keys = rows.into_iter().map(|(k, _)| k).collect();
        Self {
            keys: sorted_keys,
            prefix_min,
            suffix_min,
            prefix_max,
            suffix_max,
            non_key_min,
            non_key_max,
        }
    }

    fn query(&self, is_max: bool, op: &str, n: f64) -> FValue {
        if !is_max {
            let best = match op {
                "<" => self.prefix_min[self.keys.partition_point(|x| *x < n)],
                "<=" => self.prefix_min[self.keys.partition_point(|x| *x <= n)],
                ">" => self.suffix_min[self.keys.partition_point(|x| *x <= n)],
                ">=" => self.suffix_min[self.keys.partition_point(|x| *x < n)],
                "<>" => {
                    let lo = self.keys.partition_point(|x| *x < n);
                    let hi = self.keys.partition_point(|x| *x <= n);
                    self.prefix_min[lo].min(self.suffix_min[hi]).min(self.non_key_min)
                }
                _ => f64::INFINITY,
            };
            FValue::number(if best.is_infinite() { 0.0 } else { best })
        } else {
            let best = match op {
                "<" => self.prefix_max[self.keys.partition_point(|x| *x < n)],
                "<=" => self.prefix_max[self.keys.partition_point(|x| *x <= n)],
                ">" => self.suffix_max[self.keys.partition_point(|x| *x <= n)],
                ">=" => self.suffix_max[self.keys.partition_point(|x| *x < n)],
                "<>" => {
                    let lo = self.keys.partition_point(|x| *x < n);
                    let hi = self.keys.partition_point(|x| *x <= n);
                    self.prefix_max[lo].max(self.suffix_max[hi]).max(self.non_key_max)
                }
                _ => f64::NEG_INFINITY,
            };
            FValue::number(if best.is_infinite() { 0.0 } else { best })
        }
    }
}

const BLOCK_ROWS: usize = 256;
const FLOAT_SORTED_ABS_LIMIT: f64 = 1e13;

/// Error-free Knuth TwoSum (`a + b = s + e` with `|e| <= 0.5 ulp(s)`).
#[inline]
fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    let v = s - a;
    let e = (a - (s - v)) + (b - v);
    (s, e)
}

#[inline]
fn dd_add_f64(hi: f64, lo: f64, x: f64) -> (f64, f64) {
    let (s, e) = two_sum(hi, x);
    two_sum(s, lo + e)
}

#[inline]
fn dd_add(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    let (s, e) = two_sum(a.0, b.0);
    two_sum(s, a.1 + b.1 + e)
}

#[inline]
fn dd_sub(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    dd_add(a, (-b.0, -b.1))
}

/// Compensated double-double (`~106`-bit significand) sorted prefix index for finite fractional /
/// currency `SUMIFS` / `AVERAGEIF` / `AVERAGEIFS` queries, answering numeric inequalities in
/// `O(log N + 256)` with a runtime cancellation guard.
#[derive(Clone, Debug)]
struct SortedFloat {
    keys: Arc<Vec<f64>>,
    weights: Arc<Vec<f64>>,
    present_bits: Arc<Vec<u64>>,
    block_hi: Vec<f64>,
    block_lo: Vec<f64>,
    block_abs: Vec<f64>,
    block_cnt: Vec<u32>,
    total: (f64, f64),
    total_abs: f64,
    total_cnt: u32,
}

impl SortedFloat {
    fn compute_block_prefixes(
        weights: &[f64],
        present_bits: &[u64],
        from_block: usize,
        b_hi: &mut Vec<f64>,
        b_lo: &mut Vec<f64>,
        b_abs: &mut Vec<f64>,
        b_cnt: &mut Vec<u32>,
    ) {
        let m = weights.len();
        let num_blocks = m.div_ceil(SORTED_BLOCK);
        b_hi.resize(num_blocks + 1, 0.0);
        b_lo.resize(num_blocks + 1, 0.0);
        b_abs.resize(num_blocks + 1, 0.0);
        b_cnt.resize(num_blocks + 1, 0);
        let start_b = from_block.min(num_blocks);
        let mut run = (b_hi[start_b], b_lo[start_b]);
        let mut run_abs = b_abs[start_b];
        let mut run_cnt = b_cnt[start_b];
        for b in start_b..num_blocks {
            let s = b * SORTED_BLOCK;
            let e = (s + SORTED_BLOCK).min(m);
            let mut bsum = (0.0f64, 0.0f64);
            let mut babs = 0.0f64;
            for &w in &weights[s..e] {
                if w != 0.0 {
                    bsum = dd_add_f64(bsum.0, bsum.1, w);
                    babs += w.abs();
                }
            }
            let sw = b * (SORTED_BLOCK / 64);
            let ew = e / 64;
            let mut bcnt = 0u32;
            for &word in &present_bits[sw..ew] {
                bcnt += word.count_ones();
            }
            let rem = e & 63;
            if rem != 0 {
                bcnt += (present_bits[ew] & ((1u64 << rem) - 1)).count_ones();
            }
            run = dd_add(run, bsum);
            run_abs += babs;
            run_cnt += bcnt;
            b_hi[b + 1] = run.0;
            b_lo[b + 1] = run.1;
            b_abs[b + 1] = run_abs;
            b_cnt[b + 1] = run_cnt;
        }
    }

    fn build(keys: &[FValue], amounts: &[FValue]) -> Option<Self> {
        let n = keys.len().min(amounts.len());
        let mut rows: Vec<(f64, f64, u8)> = Vec::with_capacity(n);
        let mut total = (0.0f64, 0.0f64);
        let mut total_abs = 0.0f64;
        let mut total_cnt = 0u32;
        for i in 0..n {
            let (amount, has_num) = match amounts[i] {
                FValue::Error(_) => return None,
                FValue::Number(x) => {
                    if !x.is_finite() {
                        return None;
                    }
                    total_abs += x.abs();
                    if total_abs > FLOAT_SORTED_ABS_LIMIT {
                        return None;
                    }
                    (x, 1u8)
                }
                _ => (0.0, 0u8),
            };
            if has_num != 0 {
                total = dd_add_f64(total.0, total.1, amount);
                total_cnt += 1;
            }
            match &keys[i] {
                FValue::Number(value) => {
                    if !value.is_finite() {
                        return None;
                    }
                    rows.push((criteria_number(*value), amount, has_num));
                }
                FValue::Text(s) if super::value::parse_excel_criteria_number(s).is_some() => {
                    return None;
                }
                _ => {}
            }
        }
        rows.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let m = rows.len();
        let mut sorted_keys = Vec::with_capacity(m);
        let mut weights = Vec::with_capacity(m);
        let mut present_bits = vec![0u64; m.div_ceil(64)];
        for (i, (k, w, has_num)) in rows.into_iter().enumerate() {
            sorted_keys.push(k);
            weights.push(w);
            if has_num != 0 {
                present_bits[i >> 6] |= 1u64 << (i & 63);
            }
        }
        let mut b_hi = Vec::new();
        let mut b_lo = Vec::new();
        let mut b_abs = Vec::new();
        let mut b_cnt = Vec::new();
        Self::compute_block_prefixes(&weights, &present_bits, 0, &mut b_hi, &mut b_lo, &mut b_abs, &mut b_cnt);
        Some(Self {
            keys: Arc::new(sorted_keys),
            weights: Arc::new(weights),
            present_bits: Arc::new(present_bits),
            block_hi: b_hi,
            block_lo: b_lo,
            block_abs: b_abs,
            block_cnt: b_cnt,
            total,
            total_abs,
            total_cnt,
        })
    }

    fn build_from_cond(cond: &SharedCondColumn, vals: &SharedCondColumn) -> Option<Self> {
        if cond.has_non_finite
            || vals.has_non_finite
            || vals.has_error
            || cond.has_coerced_non_strict
            || Sorted::cond_has_extra_coerced_text(cond)
        {
            return None;
        }
        let sorted = cond.sorted_nums()?;
        let n = cond.len.min(vals.len);
        let mut total = (0.0f64, 0.0f64);
        let mut total_abs = 0.0f64;
        let mut total_cnt = 0u32;
        for row in 0..n {
            if let Some(x) = vals.strict_number_opt_at(row) {
                total_abs += x.abs();
                if total_abs > FLOAT_SORTED_ABS_LIMIT {
                    return None;
                }
                total = dd_add_f64(total.0, total.1, x);
                total_cnt += 1;
            }
        }
        let m = if cond.len == n {
            sorted.len()
        } else {
            sorted.iter().filter(|&&(_, r)| (r as usize) < n).count()
        };
        let mut sorted_keys = Vec::with_capacity(m);
        let mut weights = Vec::with_capacity(m);
        let mut present_bits = vec![0u64; m.div_ceil(64)];
        let vr1 = vals.r1;
        let v_first_page = vr1 >> 8;
        let v_pages = vals.pages.as_slice();
        let mut pos = 0usize;
        for &(k, r) in sorted.iter() {
            if (r as usize) >= n {
                continue;
            }
            let abs_row = vr1 + r;
            let p_idx = ((abs_row >> 8) - v_first_page) as usize;
            let page = &v_pages[p_idx];
            let local = (abs_row & 255) as usize - page.start_in_slab as usize;
            if (page.strict_num_ok[local >> 6] & (1u64 << (local & 63))) != 0 {
                weights.push(page.coerced_nums[local]);
                present_bits[pos >> 6] |= 1u64 << (pos & 63);
            } else {
                weights.push(0.0);
            }
            sorted_keys.push(k);
            pos += 1;
        }
        let mut b_hi = Vec::new();
        let mut b_lo = Vec::new();
        let mut b_abs = Vec::new();
        let mut b_cnt = Vec::new();
        Self::compute_block_prefixes(&weights, &present_bits, 0, &mut b_hi, &mut b_lo, &mut b_abs, &mut b_cnt);
        Some(Self {
            keys: Arc::new(sorted_keys),
            weights: Arc::new(weights),
            present_bits: Arc::new(present_bits),
            block_hi: b_hi,
            block_lo: b_lo,
            block_abs: b_abs,
            block_cnt: b_cnt,
            total,
            total_abs,
            total_cnt,
        })
    }

    fn try_patch_values_from_cond(
        &self,
        cond: &SharedCondColumn,
        old_vals: &SharedCondColumn,
        new_vals: &SharedCondColumn,
        changed_val_pages: &[usize],
    ) -> Option<Self> {
        let n = cond.len;
        if old_vals.len != n
            || new_vals.len != n
            || old_vals.r1 != new_vals.r1
            || new_vals.has_error
            || new_vals.has_non_finite
            || cond.has_coerced_non_strict
        {
            return None;
        }
        let sorted = cond.sorted_nums()?;
        if sorted.len() != self.keys.len() {
            return None;
        }
        let mut weights_arc = self.weights.clone();
        let mut bits_arc = self.present_bits.clone();
        let mut b_hi = self.block_hi.clone();
        let mut b_lo = self.block_lo.clone();
        let mut b_abs = self.block_abs.clone();
        let mut b_cnt = self.block_cnt.clone();
        let mut total = self.total;
        let mut total_abs = self.total_abs;
        let mut total_cnt = self.total_cnt;
        let mut min_dirty_pos = usize::MAX;
        let mut any_row_diff = false;

        for &p_idx in changed_val_pages {
            let new_p = new_vals.pages.get(p_idx)?;
            let old_p = old_vals.pages.get(p_idx)?;
            if new_p.rows_in_page != old_p.rows_in_page {
                return None;
            }
            let base_row = new_vals.page_offsets[p_idx] as usize;
            for local in 0..new_p.rows_in_page as usize {
                let old_has = (old_p.strict_num_ok[local >> 6] & (1u64 << (local & 63))) != 0;
                let new_has = (new_p.strict_num_ok[local >> 6] & (1u64 << (local & 63))) != 0;
                let old_w = if old_has { old_p.coerced_nums[local] } else { 0.0 };
                let new_w = if new_has { new_p.coerced_nums[local] } else { 0.0 };
                if old_has == new_has && old_w.to_bits() == new_w.to_bits() {
                    continue;
                }
                if !new_w.is_finite() {
                    return None;
                }
                total = dd_add_f64(total.0, total.1, -old_w);
                total = dd_add_f64(total.0, total.1, new_w);
                total_abs = (total_abs - old_w.abs()).max(0.0) + new_w.abs();
                if total_abs > FLOAT_SORTED_ABS_LIMIT {
                    return None;
                }
                total_cnt = total_cnt
                    .wrapping_add(u32::from(new_has))
                    .wrapping_sub(u32::from(old_has));
                let row = base_row + local;
                if let Some(k) = cond.strict_number_opt_at(row) {
                    let row_u32 = row as u32;
                    let pos = sorted
                        .binary_search_by(|&(sk, sr)| sk.total_cmp(&k).then_with(|| sr.cmp(&row_u32)))
                        .ok()?;
                    Arc::make_mut(&mut weights_arc)[pos] = new_w;
                    let bits = Arc::make_mut(&mut bits_arc);
                    if new_has {
                        bits[pos >> 6] |= 1u64 << (pos & 63);
                    } else {
                        bits[pos >> 6] &= !(1u64 << (pos & 63));
                    }
                    min_dirty_pos = min_dirty_pos.min(pos);
                    any_row_diff = true;
                }
            }
        }
        if any_row_diff {
            Self::compute_block_prefixes(
                &weights_arc,
                &bits_arc,
                min_dirty_pos / SORTED_BLOCK,
                &mut b_hi,
                &mut b_lo,
                &mut b_abs,
                &mut b_cnt,
            );
        }
        Some(Self {
            keys: self.keys.clone(),
            weights: weights_arc,
            present_bits: bits_arc,
            block_hi: b_hi,
            block_lo: b_lo,
            block_abs: b_abs,
            block_cnt: b_cnt,
            total,
            total_abs,
            total_cnt,
        })
    }

    #[inline]
    fn sum_and_abs_at(&self, pos: usize) -> ((f64, f64), f64) {
        let blk = pos / SORTED_BLOCK;
        let mut s = (self.block_hi[blk], self.block_lo[blk]);
        let mut a = self.block_abs[blk];
        for &w in &self.weights[blk * SORTED_BLOCK..pos] {
            if w != 0.0 {
                s = dd_add_f64(s.0, s.1, w);
                a += w.abs();
            }
        }
        (s, a)
    }

    #[inline]
    fn cnt_at(&self, pos: usize) -> u32 {
        let blk = pos / SORTED_BLOCK;
        let mut c = self.block_cnt[blk];
        let start_word = blk * (SORTED_BLOCK / 64);
        let end_word = pos >> 6;
        for &word in &self.present_bits[start_word..end_word] {
            c += word.count_ones();
        }
        let rem = pos & 63;
        if rem != 0 {
            c += (self.present_bits[end_word] & ((1u64 << rem) - 1)).count_ones();
        }
        c
    }

    fn query_fn(&self, function: u8, op: &str, n: f64) -> Option<FValue> {
        let m = self.keys.len();
        let (numeric_sum, numeric_abs) = self.sum_and_abs_at(m);
        let numeric_cnt = self.cnt_at(m);
        let (dd_sum, range_abs, cnt) = match op {
            "<" => {
                let p = self.keys.partition_point(|x| *x < n);
                let (s, a) = self.sum_and_abs_at(p);
                (s, a, self.cnt_at(p))
            }
            "<=" => {
                let p = self.keys.partition_point(|x| *x <= n);
                let (s, a) = self.sum_and_abs_at(p);
                (s, a, self.cnt_at(p))
            }
            ">" => {
                let p = self.keys.partition_point(|x| *x <= n);
                let (s, a) = self.sum_and_abs_at(p);
                (dd_sub(numeric_sum, s), (numeric_abs - a).max(0.0), numeric_cnt - self.cnt_at(p))
            }
            ">=" => {
                let p = self.keys.partition_point(|x| *x < n);
                let (s, a) = self.sum_and_abs_at(p);
                (dd_sub(numeric_sum, s), (numeric_abs - a).max(0.0), numeric_cnt - self.cnt_at(p))
            }
            "<>" => {
                let lo = self.keys.partition_point(|x| *x < n);
                let hi = self.keys.partition_point(|x| *x <= n);
                let (s_lo, a_lo) = self.sum_and_abs_at(lo);
                let (s_hi, a_hi) = self.sum_and_abs_at(hi);
                let eq_sum = dd_sub(s_hi, s_lo);
                let eq_abs = (a_hi - a_lo).max(0.0);
                (
                    dd_sub(self.total, eq_sum),
                    (self.total_abs - eq_abs).max(0.0),
                    self.total_cnt - (self.cnt_at(hi) - self.cnt_at(lo)),
                )
            }
            _ => return None,
        };
        let res = dd_sum.0 + dd_sum.1;
        if !res.is_finite() {
            return None;
        }
        // Cancellation guard: double-double has ~1e-24 * total_abs worst-case error; reject only
        // if extreme cancellation could leave less than 15 significant digits of precision.
        if range_abs > 0.0 && self.total_abs > res.abs() * 1e9 && res.abs() > 0.0 {
            return None;
        }
        Some(match function {
            2 | 3 => {
                if cnt == 0 {
                    FValue::Error(ErrKind::Div0)
                } else {
                    FValue::number(res / cnt as f64)
                }
            }
            _ => FValue::number(res),
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct BlockBounds {
    min_key: f64,
    max_key: f64,
    block_sum: f64,
    block_comp: f64,
    block_abs_sum: f64,
    block_cnt: u16,
    any_num_key: bool,
    has_non_num_key: bool,
}

impl BlockBounds {
    #[inline]
    fn summarize_vals(vals: &[f64]) -> (f64, f64, f64, u16) {
        let mut acc = (0.0f64, 0.0f64);
        let mut abs_sum = 0.0f64;
        let mut cnt = 0u16;
        for &v in vals {
            if !v.is_nan() {
                acc = dd_add_f64(acc.0, acc.1, v);
                abs_sum += v.abs();
                cnt += 1;
            }
        }
        (acc.0, acc.1, abs_sum, cnt)
    }

    #[inline]
    fn has_extreme_cancellation(&self) -> bool {
        self.block_abs_sum > 1e14
            && self.block_abs_sum > (self.block_sum + self.block_comp).abs() * 1e6
    }
}

/// Preserves exact IEEE-754 source-order summation for extreme-magnitude fractional
/// SUMIFS/AVERAGEIF/AVERAGEIFS while aggregating all-match 256-row blocks in O(1) via cached
/// compensated `(block_sum, block_comp, block_cnt)` summaries and skipping non-matching blocks in O(1).
#[derive(Clone, Debug)]
struct PagedOrdered {
    key_nums: Arc<Vec<f64>>,
    val_nums: Arc<Vec<f64>>,
    blocks: Arc<Vec<BlockBounds>>,
}

impl PagedOrdered {
    fn build(keys: &[FValue], amounts: &[FValue]) -> Option<Self> {
        let n = keys.len().min(amounts.len());
        let mut key_nums = Vec::with_capacity(n);
        let mut val_nums = Vec::with_capacity(n);
        let mut blocks = Vec::with_capacity(n.div_ceil(BLOCK_ROWS));
        for chunk_start in (0..n).step_by(BLOCK_ROWS) {
            let chunk_end = (chunk_start + BLOCK_ROWS).min(n);
            let mut min_key = f64::INFINITY;
            let mut max_key = f64::NEG_INFINITY;
            let mut any_num_key = false;
            let mut has_non_num_key = false;
            let mut acc = (0.0f64, 0.0f64);
            let mut abs_sum = 0.0f64;
            let mut cnt = 0u16;
            for i in chunk_start..chunk_end {
                match &keys[i] {
                    FValue::Number(k) => {
                        if !k.is_finite() {
                            return None;
                        }
                        let k = criteria_number(*k);
                        min_key = min_key.min(k);
                        max_key = max_key.max(k);
                        any_num_key = true;
                        key_nums.push(k);
                    }
                    FValue::Text(s) if super::value::parse_excel_criteria_number(s).is_some() => {
                        return None;
                    }
                    _ => {
                        has_non_num_key = true;
                        key_nums.push(f64::NAN);
                    }
                }
                match amounts[i] {
                    FValue::Error(_) => return None,
                    FValue::Number(v) => {
                        if !v.is_finite() {
                            return None;
                        }
                        acc = dd_add_f64(acc.0, acc.1, v);
                        abs_sum += v.abs();
                        cnt += 1;
                        val_nums.push(v);
                    }
                    _ => val_nums.push(f64::NAN),
                }
            }
            blocks.push(BlockBounds {
                min_key,
                max_key,
                block_sum: acc.0,
                block_comp: acc.1,
                block_abs_sum: abs_sum,
                block_cnt: cnt,
                any_num_key,
                has_non_num_key,
            });
        }
        Some(Self {
            key_nums: Arc::new(key_nums),
            val_nums: Arc::new(val_nums),
            blocks: Arc::new(blocks),
        })
    }

    fn build_from_cond(cond: &SharedCondColumn, vals: &SharedCondColumn) -> Option<Self> {
        if cond.has_non_finite
            || vals.has_non_finite
            || vals.has_error
            || cond.has_coerced_non_strict
            || Sorted::cond_has_extra_coerced_text(cond)
        {
            return None;
        }
        let n = cond.len.min(vals.len);
        let mut key_nums = Vec::with_capacity(n);
        let mut val_nums = Vec::with_capacity(n);
        let mut blocks = Vec::with_capacity(n.div_ceil(BLOCK_ROWS));
        for chunk_start in (0..n).step_by(BLOCK_ROWS) {
            let chunk_end = (chunk_start + BLOCK_ROWS).min(n);
            let mut min_key = f64::INFINITY;
            let mut max_key = f64::NEG_INFINITY;
            let mut any_num_key = false;
            let mut has_non_num_key = false;
            let mut acc = (0.0f64, 0.0f64);
            let mut abs_sum = 0.0f64;
            let mut cnt = 0u16;
            for row in chunk_start..chunk_end {
                match cond.strict_number_opt_at(row) {
                    Some(k) => {
                        let k = criteria_number(k);
                        min_key = min_key.min(k);
                        max_key = max_key.max(k);
                        any_num_key = true;
                        key_nums.push(k);
                    }
                    None => {
                        has_non_num_key = true;
                        key_nums.push(f64::NAN);
                    }
                }
                match vals.strict_number_opt_at(row) {
                    Some(v) => {
                        acc = dd_add_f64(acc.0, acc.1, v);
                        abs_sum += v.abs();
                        cnt += 1;
                        val_nums.push(v);
                    }
                    None => val_nums.push(f64::NAN),
                }
            }
            blocks.push(BlockBounds {
                min_key,
                max_key,
                block_sum: acc.0,
                block_comp: acc.1,
                block_abs_sum: abs_sum,
                block_cnt: cnt,
                any_num_key,
                has_non_num_key,
            });
        }
        Some(Self {
            key_nums: Arc::new(key_nums),
            val_nums: Arc::new(val_nums),
            blocks: Arc::new(blocks),
        })
    }

    fn try_patch_values_from_cond(
        &self,
        cond: &SharedCondColumn,
        old_vals: &SharedCondColumn,
        new_vals: &SharedCondColumn,
        changed_val_pages: &[usize],
    ) -> Option<Self> {
        if cond.has_non_finite
            || new_vals.has_non_finite
            || new_vals.has_error
            || cond.has_coerced_non_strict
        {
            return None;
        }
        let n = cond.len.min(new_vals.len);
        if n != self.val_nums.len() || old_vals.len.min(cond.len) != n {
            return None;
        }
        let mut val_nums_arc = self.val_nums.clone();
        let vals_mut = Arc::make_mut(&mut val_nums_arc);
        let mut blocks_arc = self.blocks.clone();
        let blocks_mut = Arc::make_mut(&mut blocks_arc);
        let mut touched_blocks: Vec<usize> = Vec::with_capacity(changed_val_pages.len() * 2);
        for &p_idx in changed_val_pages {
            let new_p = new_vals.pages.get(p_idx)?;
            let base_row = new_vals.page_offsets[p_idx] as usize;
            let end_row = (base_row + new_p.rows_in_page as usize).min(n);
            if base_row >= end_row {
                continue;
            }
            for row in base_row..end_row {
                let local = row - base_row;
                vals_mut[row] = if (new_p.strict_num_ok[local >> 6] & (1u64 << (local & 63))) != 0 {
                    new_p.coerced_nums[local]
                } else {
                    f64::NAN
                };
            }
            let b_lo = base_row / BLOCK_ROWS;
            let b_hi = (end_row - 1) / BLOCK_ROWS;
            for bi in b_lo..=b_hi {
                if !touched_blocks.contains(&bi) {
                    touched_blocks.push(bi);
                }
            }
        }
        for bi in touched_blocks {
            let start = bi * BLOCK_ROWS;
            let end = (start + BLOCK_ROWS).min(n);
            let (bsum, bcomp, babs, bcnt) = BlockBounds::summarize_vals(&vals_mut[start..end]);
            blocks_mut[bi].block_sum = bsum;
            blocks_mut[bi].block_comp = bcomp;
            blocks_mut[bi].block_abs_sum = babs;
            blocks_mut[bi].block_cnt = bcnt;
        }
        Some(Self {
            key_nums: self.key_nums.clone(),
            val_nums: val_nums_arc,
            blocks: blocks_arc,
        })
    }

    fn query(&self, function: u8, op: &str, target: f64) -> FValue {
        let n = self.key_nums.len();
        let mut acc = (0.0f64, 0.0f64);
        let mut hits = 0usize;
        for (bi, b) in self.blocks.iter().enumerate() {
            let (none_match, all_match) = match op {
                ">" => (
                    !b.any_num_key || b.max_key <= target,
                    !b.has_non_num_key && b.any_num_key && b.min_key > target,
                ),
                ">=" => (
                    !b.any_num_key || b.max_key < target,
                    !b.has_non_num_key && b.any_num_key && b.min_key >= target,
                ),
                "<" => (
                    !b.any_num_key || b.min_key >= target,
                    !b.has_non_num_key && b.any_num_key && b.max_key < target,
                ),
                "<=" => (
                    !b.any_num_key || b.min_key > target,
                    !b.has_non_num_key && b.any_num_key && b.max_key <= target,
                ),
                "<>" => (
                    !b.has_non_num_key && b.any_num_key && b.min_key == target && b.max_key == target,
                    !b.any_num_key || b.max_key < target || b.min_key > target,
                ),
                _ => (false, false),
            };
            if none_match {
                continue;
            }
            if all_match && !b.has_extreme_cancellation() {
                // O(1) compensated block summary (up to 256x faster on currency/decimal ranges).
                acc = dd_add(acc, (b.block_sum, b.block_comp));
                hits += usize::from(b.block_cnt);
                continue;
            }
            let start = bi * BLOCK_ROWS;
            let end = (start + BLOCK_ROWS).min(n);
            if all_match {
                let mut total = acc.0 + acc.1;
                for &v in &self.val_nums[start..end] {
                    if !v.is_nan() {
                        total += v;
                        hits += 1;
                    }
                }
                acc = (total, 0.0);
            } else {
                for i in start..end {
                    let k = self.key_nums[i];
                    let matched = if k.is_nan() {
                        op == "<>"
                    } else {
                        match op {
                            ">" => k > target,
                            ">=" => k >= target,
                            "<" => k < target,
                            "<=" => k <= target,
                            _ => k != target,
                        }
                    };
                    if matched {
                        let v = self.val_nums[i];
                        if !v.is_nan() {
                            acc = dd_add_f64(acc.0, acc.1, v);
                            hits += 1;
                        }
                    }
                }
            }
        }
        let total = acc.0 + acc.1;
        match function {
            2 | 3 => {
                if hits == 0 {
                    FValue::Error(ErrKind::Div0)
                } else {
                    FValue::number(total / hits as f64)
                }
            }
            _ => FValue::number(total),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct BuiltOrdered {
    len: usize,
    exact: Option<Sorted>,
    float_sorted: Option<SortedFloat>,
    minmax: Option<MinMaxOrdered>,
    paged: Option<PagedOrdered>,
}

impl BuiltOrdered {
    /// Incrementally patch `BuiltOrdered` in O(changed_rows * log M + blocks) when `cond` is
    /// unchanged (`Arc::ptr_eq`) and only `<= 4` pages of `vals` changed!
    pub(crate) fn try_patch_values_from_cond(
        &self,
        cond: &SharedCondColumn,
        old_vals: &SharedCondColumn,
        new_vals: &SharedCondColumn,
        need_minmax: bool,
    ) -> Option<Self> {
        if need_minmax || old_vals.pages.len() != new_vals.pages.len() {
            return None;
        }
        let mut changed_val_pages = Vec::new();
        for (idx, (op, np)) in old_vals.pages.iter().zip(new_vals.pages.iter()).enumerate() {
            if !Arc::ptr_eq(op, np) {
                changed_val_pages.push(idx);
                if changed_val_pages.len() > 4 {
                    return None;
                }
            }
        }
        if changed_val_pages.is_empty() {
            return Some(self.clone());
        }
        if let Some(ref ex) = self.exact
            && let Some(patched_ex) =
                ex.try_patch_values_from_cond(cond, old_vals, new_vals, &changed_val_pages)
        {
            return Some(Self {
                len: self.len,
                exact: Some(patched_ex),
                float_sorted: None,
                minmax: None,
                paged: None,
            });
        }
        if let Some(ref fs) = self.float_sorted
            && let Some(patched_fs) =
                fs.try_patch_values_from_cond(cond, old_vals, new_vals, &changed_val_pages)
        {
            return Some(Self {
                len: self.len,
                exact: None,
                float_sorted: Some(patched_fs),
                minmax: None,
                paged: None,
            });
        }
        if let Some(ref pg) = self.paged
            && let Some(patched_pg) =
                pg.try_patch_values_from_cond(cond, old_vals, new_vals, &changed_val_pages)
        {
            return Some(Self {
                len: self.len,
                exact: None,
                float_sorted: None,
                minmax: None,
                paged: Some(patched_pg),
            });
        }
        None
    }
    fn build(keys: &[FValue], amounts: Option<&[FValue]>, need_minmax: bool) -> Option<Self> {
        let len = keys.len().min(amounts.map_or(usize::MAX, |v| v.len()));
        if amounts.is_none() {
            let exact = Sorted::build(keys, None)?;
            return Some(Self {
                len,
                exact: Some(exact),
                float_sorted: None,
                minmax: None,
                paged: None,
            });
        }
        let amounts_slice = amounts.unwrap();
        let exact = if !need_minmax {
            Sorted::build(keys, Some(amounts_slice))
        } else {
            None
        };
        let minmax = if need_minmax {
            MinMaxOrdered::build(keys, amounts_slice)
        } else {
            None
        };
        let float_sorted = if !need_minmax && exact.is_none() {
            SortedFloat::build(keys, amounts_slice)
        } else {
            None
        };
        let paged = if !need_minmax && exact.is_none() && float_sorted.is_none() {
            PagedOrdered::build(keys, amounts_slice)
        } else {
            None
        };
        if exact.is_none() && float_sorted.is_none() && minmax.is_none() && paged.is_none() {
            return None;
        }
        Some(Self {
            len,
            exact,
            float_sorted,
            minmax,
            paged,
        })
    }

    pub(crate) fn build_from_cond(
        cond: &SharedCondColumn,
        vals: Option<&SharedCondColumn>,
        need_minmax: bool,
    ) -> Option<Self> {
        let len = cond.len.min(vals.map_or(usize::MAX, |v| v.len));
        if vals.is_none() {
            let exact = Sorted::build_from_cond(cond, None)?;
            return Some(Self {
                len,
                exact: Some(exact),
                float_sorted: None,
                minmax: None,
                paged: None,
            });
        }
        let vc = vals.unwrap();
        let exact = if !need_minmax {
            Sorted::build_from_cond(cond, Some(vc))
        } else {
            None
        };
        let minmax = if need_minmax {
            MinMaxOrdered::build_from_cond(cond, vc)
        } else {
            None
        };
        let float_sorted = if !need_minmax && exact.is_none() {
            SortedFloat::build_from_cond(cond, vc)
        } else {
            None
        };
        let paged = if !need_minmax && exact.is_none() && float_sorted.is_none() {
            PagedOrdered::build_from_cond(cond, vc)
        } else {
            None
        };
        if exact.is_none() && float_sorted.is_none() && minmax.is_none() && paged.is_none() {
            return None;
        }
        Some(Self {
            len,
            exact,
            float_sorted,
            minmax,
            paged,
        })
    }

    pub(crate) fn supports(&self, function: u8) -> bool {
        match function {
            1 => self.exact.is_some(),
            4 | 5 => self.minmax.is_some(),
            0 | 2 | 3 => self.exact.is_some() || self.float_sorted.is_some() || self.paged.is_some(),
            _ => false,
        }
    }

    pub(crate) fn query(&self, function: u8, op: &str, n: f64) -> Option<FValue> {
        match function {
            1 => self.exact.as_ref().map(|s| s.query_fn(1, op, n)),
            4 => self.minmax.as_ref().map(|m| m.query(false, op, n)),
            5 => self.minmax.as_ref().map(|m| m.query(true, op, n)),
            0 | 2 | 3 => {
                if let Some(ref s) = self.exact {
                    Some(s.query_fn(function, op, n))
                } else if let Some(ref fs) = self.float_sorted {
                    fs.query_fn(function, op, n)
                } else {
                    self.paged.as_ref().map(|p| p.query(function, op, n))
                }
            }
            _ => None,
        }
    }
}

struct Entry {
    val_range: Option<RangeKey>,
    cond_range: RangeKey,
    need_minmax: bool,
    attempted: bool,
    ordered: Option<Arc<BuiltOrdered>>,
}

#[derive(Default)]
pub(super) struct OrderedCriteria(VecDeque<Entry>);

impl OrderedCriteria {
    pub(super) fn lookup_lazy(
        &mut self,
        key: &CriteriaKey,
        shared_get: &mut dyn FnMut(Option<RangeKey>, RangeKey) -> Option<Arc<BuiltOrdered>>,
        shared_put: &mut dyn FnMut(Option<RangeKey>, RangeKey, Arc<BuiltOrdered>),
        shared_cond_warm: &mut dyn FnMut(RangeKey) -> bool,
        shared_build_from_cond: &mut dyn FnMut(Option<RangeKey>, RangeKey, bool) -> Option<Arc<BuiltOrdered>>,
        load_col: &mut dyn FnMut(RangeKey) -> Option<Arc<Vec<FValue>>>,
    ) -> Option<FValue> {
        if key.criteria.len() != 1 {
            return None;
        }
        let (val_range, cond_ranges) = key.split_ranges()?;
        if cond_ranges.len() != 1 {
            return None;
        }
        let crit = CondCrit::parse_str(&key.criteria[0]);
        self.query_typed_lazy(
            key.function,
            val_range,
            cond_ranges[0],
            &crit,
            false,
            shared_get,
            shared_put,
            shared_cond_warm,
            shared_build_from_cond,
            load_col,
        )
    }

    /// Typed single-column numeric-bounds lookup (`<`, `<=`, `>`, `>=`, `<>`) supporting
    /// `CondCrit` and optional immediate index construction (`build_immediately = true` for
    /// array-lifted criteria batches `CA-1` so all elements share one `BuiltOrdered`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn query_typed_lazy(
        &mut self,
        function: u8,
        val_range: Option<RangeKey>,
        cond_range: RangeKey,
        crit: &CondCrit,
        build_immediately: bool,
        shared_get: &mut dyn FnMut(Option<RangeKey>, RangeKey) -> Option<Arc<BuiltOrdered>>,
        shared_put: &mut dyn FnMut(Option<RangeKey>, RangeKey, Arc<BuiltOrdered>),
        shared_cond_warm: &mut dyn FnMut(RangeKey) -> bool,
        shared_build_from_cond: &mut dyn FnMut(
            Option<RangeKey>,
            RangeKey,
            bool,
        ) -> Option<Arc<BuiltOrdered>>,
        load_col: &mut dyn FnMut(RangeKey) -> Option<Arc<Vec<FValue>>>,
    ) -> Option<FValue> {
        const LIMIT: usize = 1_048_576;
        let min_len = val_range
            .map_or(usize::MAX, range_cell_len)
            .min(range_cell_len(cond_range));
        if !(256..=LIMIT).contains(&min_len) {
            return None;
        }
        let (op, number) = crit.numeric_bounds()?;
        let need_minmax = matches!(function, 4 | 5);

        if let Some(shared) = shared_get(val_range, cond_range)
            && shared.supports(function)
        {
            return shared.query(function, op, number);
        }

        // Fast path: if `SharedCondColumn` is already warm on the sheet (e.g. after a single-cell
        // edit to a 200k table), build `BuiltOrdered` directly on query #0 via single-flight O(N)
        // incremental merge + zero sorting + zero `Vec<FValue>` materialization!
        let pos = self.0.iter().position(|e| {
            e.val_range == val_range
                && e.cond_range == cond_range
                && e.need_minmax == need_minmax
        });

        let mut entry = match pos {
            Some(i) => self.0.remove(i)?,
            None => {
                let warm = build_immediately
                    || (shared_cond_warm(cond_range)
                        && val_range.is_none_or(|vr| shared_cond_warm(vr)));
                if !warm {
                    if self.0.len() == 8 {
                        self.0.pop_front();
                    }
                    self.0.push_back(Entry {
                        val_range,
                        cond_range,
                        need_minmax,
                        attempted: false,
                        ordered: None,
                    });
                    return None;
                }
                Entry {
                    val_range,
                    cond_range,
                    need_minmax,
                    attempted: false,
                    ordered: None,
                }
            }
        };

        if !entry.attempted {
            // Try zero-sort, zero-materialization single-flight build via `SharedCondColumn` first!
            let built = if let Some(b) = shared_build_from_cond(val_range, cond_range, need_minmax)
            {
                Some(b)
            } else {
                let Some(keys_col) = load_col(cond_range) else {
                    self.0.push_back(entry);
                    return None;
                };
                let amounts_col = match val_range {
                    Some(vr) => {
                        let Some(c) = load_col(vr) else {
                            self.0.push_back(entry);
                            return None;
                        };
                        Some(c)
                    }
                    None => None,
                };
                BuiltOrdered::build(
                    &keys_col,
                    amounts_col.as_deref().map(Vec::as_slice),
                    need_minmax,
                )
                .map(Arc::new)
            };

            entry.attempted = true;
            while self
                .0
                .iter()
                .filter_map(|e| e.ordered.as_ref())
                .map(|s| s.len)
                .sum::<usize>()
                + min_len
                > LIMIT * 2
            {
                if self.0.pop_front().is_none() {
                    break;
                }
            }
            if let Some(ref b) = built {
                shared_put(val_range, cond_range, b.clone());
            }
            entry.ordered = built;
        }
        let answer = entry
            .ordered
            .as_ref()
            .and_then(|o| o.query(function, op, number));
        self.0.push_back(entry);
        answer
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum CondCritCacheKey {
    EmptyOnly,
    NonEmpty,
    BlankOrEmptyStr,
    Number { op: &'static str, bits: u64 },
    ExactBool { op: &'static str, val: bool },
    ExactError { op: &'static str, err: ErrKind },
    Text { op: &'static str, lower: Arc<str>, wild: bool },
    Never,
    TooLong,
}

impl CondCritCacheKey {
    #[inline]
    fn from_crit(c: &CondCrit) -> Self {
        match &c.kind {
            CondCritKind::EmptyOnly => Self::EmptyOnly,
            CondCritKind::NonEmpty => Self::NonEmpty,
            CondCritKind::BlankOrEmptyStr => Self::BlankOrEmptyStr,
            CondCritKind::Number { op, val } => {
                let norm = if *val == 0.0 { 0.0 } else { *val };
                Self::Number {
                    op,
                    bits: norm.to_bits(),
                }
            }
            CondCritKind::ExactBool { op, val } => Self::ExactBool { op, val: *val },
            CondCritKind::ExactError { op, err } => Self::ExactError { op, err: *err },
            CondCritKind::Text { op, lower, wild } => Self::Text {
                op,
                lower: lower.clone(),
                wild: *wild,
            },
            CondCritKind::Never => Self::Never,
            CondCritKind::TooLong => Self::TooLong,
        }
    }
}

const MAX_MASK_CACHE_ENTRIES: usize = 512;
const MAX_MASK_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// Predicates on the same input column share row positions across aggregates.
/// Intersections preserve source order, including for non-associative floating sums.
#[derive(Default)]
pub(super) struct MatchIndexes {
    columns: VecDeque<ColumnIndex>,
    masks: FxHashMap<(RangeKey, String), (u64, Arc<[u64]>)>,
    masks_bytes: usize,
    #[allow(dead_code)]
    typed_masks: FxHashMap<(RangeKey, CondCritCacheKey), (u64, Arc<[u64]>)>,
    typed_masks_bytes: usize,
    mask_clock: u64,
}

#[derive(Clone)]
pub(crate) struct ColumnIndex {
    pub(crate) range: RangeKey,
    pub(crate) len: usize,
    pub(crate) numbers: Option<Arc<Vec<(f64, u32)>>>,
    pub(crate) text: Option<Arc<CollatedRows<u32>>>,
    collated_typed_rows: Arc<std::sync::OnceLock<CollatedRows<u32>>>,
    #[allow(dead_code)]
    pub(crate) typed_text: Option<Arc<TypedTextDict>>,
    pub(crate) tried_numbers: bool,
    pub(crate) tried_text: bool,
    #[allow(dead_code)]
    pub(crate) tried_typed_text: bool,
    pub(crate) has_numeric_text: bool,
    pub(crate) shared_col: Option<Arc<SharedCondColumn>>,
}

impl ColumnIndex {
    pub(crate) fn new_empty(range: RangeKey, len: usize) -> Self {
        Self {
            range,
            len,
            numbers: None,
            text: None,
            collated_typed_rows: Default::default(),
            typed_text: None,
            tried_numbers: false,
            tried_text: false,
            tried_typed_text: false,
            has_numeric_text: false,
            shared_col: None,
        }
    }

    pub(crate) fn from_shared(range: RangeKey, sc: Arc<SharedCondColumn>) -> Self {
        let has_numeric_text = sc.has_coerced_non_strict;
        Self {
            range,
            len: sc.len,
            numbers: None,
            text: None,
            collated_typed_rows: Default::default(),
            typed_text: None,
            tried_numbers: false,
            tried_text: false,
            tried_typed_text: false,
            has_numeric_text,
            shared_col: Some(sc),
        }
    }

    fn ensure_numbers_from_shared(&mut self) -> bool {
        if self.tried_numbers {
            return self.numbers.is_some();
        }
        if let Some(sc) = &self.shared_col {
            if !sc.has_non_num || !sc.has_non_coerced_text {
                self.tried_numbers = true;
                self.numbers = sc.sorted_nums();
                return self.numbers.is_some();
            }
            let Some(dict) = sc.typed_dict() else {
                // High-cardinality text column: fall back to full `ensure_numbers(&col_data)`.
                return false;
            };
            let mut extra: Vec<(f64, u32)> = Vec::new();
            for (k, rows) in dict.iter() {
                if let CondKey::Text(s) = k
                    && let Some(val) = super::value::parse_excel_criteria_number(s)
                {
                    for &row in rows.iter() {
                        if sc.coerced_number_at(row as usize).is_none() {
                            extra.push((criteria_number(val), row));
                        }
                    }
                }
            }
            self.tried_numbers = true;
            let Some(base) = sc.sorted_nums() else {
                self.numbers = None;
                return false;
            };
            if extra.is_empty() {
                self.numbers = Some(base);
            } else {
                self.has_numeric_text = true;
                let mut merged = Vec::with_capacity(base.len() + extra.len());
                merged.extend_from_slice(&base);
                merged.extend_from_slice(&extra);
                merged.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                self.numbers = Some(Arc::new(merged));
            }
            return self.numbers.is_some();
        }
        false
    }

    fn ensure_text_from_shared(&mut self) -> bool {
        if self.tried_text {
            return self.text.is_some();
        }
        if let Some(sc) = &self.shared_col {
            self.tried_text = true;
            self.text = sc.text_dict().map(|dict| Arc::new(CollatedRows::new(
                dict.iter().map(|(text, rows)| (text, rows.clone())),
            )));
            return self.text.is_some();
        }
        false
    }

    #[allow(dead_code)]
    fn ensure_typed_text_from_shared(&mut self) -> bool {
        if self.tried_typed_text {
            return self.typed_text.is_some();
        }
        if let Some(sc) = &self.shared_col {
            self.tried_typed_text = true;
            self.typed_text = sc.typed_dict();
            return self.typed_text.is_some();
        }
        false
    }

    fn ensure_numbers(&mut self, input: &[FValue]) {
        if self.tried_numbers {
            return;
        }
        if self.ensure_numbers_from_shared() {
            return;
        }
        self.tried_numbers = true;
        let mut sorted = Vec::with_capacity(input.len());
        let mut finite = true;
        for (i, value) in input.iter().enumerate() {
            match value {
                FValue::Number(v) => {
                    if !v.is_finite() {
                        finite = false;
                        break;
                    }
                    sorted.push((criteria_number(*v), i as u32));
                }
                FValue::Text(s) => {
                    if let Some(v) = super::value::parse_excel_criteria_number(s) {
                        self.has_numeric_text = true;
                        sorted.push((criteria_number(v), i as u32));
                    }
                }
                _ => {}
            }
        }
        if finite {
            sorted.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            self.numbers = Some(Arc::new(sorted));
        }
    }

    #[allow(dead_code)]
    fn ensure_typed_text(&mut self, input: &[FValue]) {
        if self.tried_typed_text {
            return;
        }
        if self.ensure_typed_text_from_shared() {
            return;
        }
        self.tried_typed_text = true;
        let mut raw: FxHashMap<CondKey, Vec<u32>> = FxHashMap::default();
        let mut bytes = 0usize;
        for (i, v) in input.iter().enumerate() {
            let key = match v {
                FValue::Number(_) => continue,
                FValue::Text(t) => CondKey::Text(lowercase_arc(t)),
                FValue::Bool(b) => CondKey::Bool(*b),
                FValue::Error(e) => CondKey::Error(*e),
                FValue::Empty => CondKey::Empty,
                _ => continue,
            };
            if !raw.contains_key(&key)
                && let CondKey::Text(ref s) = key
            {
                bytes += s.len();
            }
            raw.entry(key).or_default().push(i as u32);
            if raw.len() > 65_536 || bytes > 8 * 1024 * 1024 {
                break;
            }
        }
        if raw.len() <= 65_536 && bytes <= 8 * 1024 * 1024 {
            let mut dictionary: TypedTextDict =
                FxHashMap::with_capacity_and_hasher(raw.len(), FxBuildHasher);
            for (k, v) in raw {
                dictionary.insert(k, Arc::new(v));
            }
            self.typed_text = Some(Arc::new(dictionary));
        }
    }

    fn ensure_text(&mut self, input: &[FValue]) {
        if self.tried_text {
            return;
        }
        if self.ensure_text_from_shared() {
            return;
        }
        self.tried_text = true;
        let mut raw: FxHashMap<Arc<str>, Vec<u32>> = FxHashMap::default();
        let mut bytes = 0usize;
        for (i, v) in input.iter().enumerate() {
            let text: Arc<str> = match v {
                FValue::Number(_) => continue,
                FValue::Text(t) => super::lookup_cache::lowercase_arc(t),
                FValue::Bool(true) => "true".into(),
                FValue::Bool(false) => "false".into(),
                FValue::Error(e) => e.text().to_ascii_lowercase().into(),
                FValue::Empty => "".into(),
                _ => continue,
            };
            if !raw.contains_key(&text) {
                bytes += text.len();
            }
            raw.entry(text).or_default().push(i as u32);
            if raw.len() > 65_536 || bytes > 8 * 1024 * 1024 {
                break;
            }
        }
        if raw.len() <= 65_536 && bytes <= 8 * 1024 * 1024 {
            let mut dictionary: TextDict =
                FxHashMap::with_capacity_and_hasher(raw.len(), FxBuildHasher);
            for (k, v) in raw {
                dictionary.insert(k, Arc::new(v));
            }
            self.text = Some(Arc::new(CollatedRows::new(dictionary)));
        }
    }

    fn typed_rows_for_text(&self, text: &str) -> Option<&Vec<u32>> {
        if let Some(shared) = &self.shared_col {
            return shared.collated_text_rows()?.get(text);
        }
        let dictionary = self.typed_text.as_ref()?;
        self.collated_typed_rows.get_or_init(|| CollatedRows::new(
            dictionary.iter().filter_map(|(key, rows)| match key {
                CondKey::Text(s) => Some((s, rows.clone())),
                _ => None,
            })
        )).get(text)
    }

    fn exact_rows_count(&self, crit: &Crit) -> Option<usize> {
        if !crit.indexable() {
            return None;
        }
        if let Some(n) = crit.num {
            if !n.is_finite() {
                return Some(0);
            }
            let sorted = self.numbers.as_ref()?;
            let lo = sorted.partition_point(|x| x.0 < n);
            let hi = sorted.partition_point(|x| x.0 <= n);
            Some(hi - lo)
        } else {
            if matches!(crit.text.as_str(), "true" | "false") || crit.text.starts_with('#') {
                return None;
            }
            let words = self.text.as_ref()?;
            Some(words.get(crit.text.as_str()).map_or(0, |v| v.len()))
        }
    }

    fn collect_exact_rows_sorted(&self, crit: &Crit, max_row: usize) -> Option<Vec<u32>> {
        if !crit.indexable() {
            return None;
        }
        if let Some(n) = crit.num {
            if !n.is_finite() {
                return Some(Vec::new());
            }
            let sorted = self.numbers.as_ref()?;
            let lo = sorted.partition_point(|x| x.0 < n);
            let hi = sorted.partition_point(|x| x.0 <= n);
            let slice = &sorted[lo..hi];
            let mut rows: Vec<u32> = slice
                .iter()
                .map(|&(_, r)| r)
                .filter(|&r| (r as usize) < max_row)
                .collect();
            if slice.first().map(|v| v.0.to_bits()) != slice.last().map(|v| v.0.to_bits()) {
                rows.sort_unstable();
            }
            Some(rows)
        } else {
            if matches!(crit.text.as_str(), "true" | "false") || crit.text.starts_with('#') {
                return None;
            }
            let words = self.text.as_ref()?;
            let Some(list) = words.get(crit.text.as_str()) else {
                return Some(Vec::new());
            };
            let end = list.partition_point(|&r| (r as usize) < max_row);
            Some(list[..end].to_vec())
        }
    }

    #[allow(dead_code)]
    fn exact_rows_count_typed(&self, crit: &CondCrit) -> Option<usize> {
        match &crit.kind {
            CondCritKind::Never => Some(0),
            CondCritKind::Number { op: "=", val } => {
                let n = *val;
                let sorted = self.numbers.as_ref()?;
                let lo = sorted.partition_point(|x| x.0 < n);
                let hi = sorted.partition_point(|x| x.0 <= n);
                Some(hi - lo)
            }
            CondCritKind::EmptyOnly => {
                let dict = self.typed_text.as_ref()?;
                Some(dict.get(&CondKey::Empty).map_or(0, |v| v.len()))
            }
            CondCritKind::BlankOrEmptyStr => {
                let dict = self.typed_text.as_ref()?;
                let empty_cnt = dict.get(&CondKey::Empty).map_or(0, |v| v.len());
                let str_cnt = dict.get(&CondKey::Text("".into())).map_or(0, |v| v.len());
                Some(empty_cnt + str_cnt)
            }
            CondCritKind::ExactBool { op: "=", val } => {
                let dict = self.typed_text.as_ref()?;
                Some(dict.get(&CondKey::Bool(*val)).map_or(0, |v| v.len()))
            }
            CondCritKind::ExactError { op: "=", err } => {
                let dict = self.typed_text.as_ref()?;
                Some(dict.get(&CondKey::Error(*err)).map_or(0, |v| v.len()))
            }
            CondCritKind::Text {
                op: "=",
                lower,
                wild: false,
            } => {
                self.typed_text.as_ref()?;
                Some(self.typed_rows_for_text(lower).map_or(0, |v| v.len()))
            }
            _ => None,
        }
    }

    #[allow(dead_code)]
    fn collect_exact_rows_sorted_typed(&self, crit: &CondCrit, max_row: usize) -> Option<Vec<u32>> {
        match &crit.kind {
            CondCritKind::Never => Some(Vec::new()),
            CondCritKind::Number { op: "=", val } => {
                let n = *val;
                let sorted = self.numbers.as_ref()?;
                let lo = sorted.partition_point(|x| x.0 < n);
                let hi = sorted.partition_point(|x| x.0 <= n);
                let slice = &sorted[lo..hi];
                let mut rows: Vec<u32> = slice
                    .iter()
                    .map(|&(_, r)| r)
                    .filter(|&r| (r as usize) < max_row)
                    .collect();
                if slice.first().map(|v| v.0.to_bits()) != slice.last().map(|v| v.0.to_bits()) {
                    rows.sort_unstable();
                }
                Some(rows)
            }
            CondCritKind::EmptyOnly => {
                let dict = self.typed_text.as_ref()?;
                let Some(list) = dict.get(&CondKey::Empty) else {
                    return Some(Vec::new());
                };
                let end = list.partition_point(|&r| (r as usize) < max_row);
                Some(list[..end].to_vec())
            }
            CondCritKind::BlankOrEmptyStr => {
                let dict = self.typed_text.as_ref()?;
                let a = dict.get(&CondKey::Empty).map(|v| {
                    let end = v.partition_point(|&r| (r as usize) < max_row);
                    &v[..end]
                });
                let b = dict.get(&CondKey::Text("".into())).map(|v| {
                    let end = v.partition_point(|&r| (r as usize) < max_row);
                    &v[..end]
                });
                match (a, b) {
                    (None, None) => Some(Vec::new()),
                    (Some(x), None) | (None, Some(x)) => Some(x.to_vec()),
                    (Some(x), Some(y)) => {
                        let mut out = Vec::with_capacity(x.len() + y.len());
                        let (mut i, mut j) = (0, 0);
                        while i < x.len() && j < y.len() {
                            if x[i] <= y[j] {
                                out.push(x[i]);
                                i += 1;
                            } else {
                                out.push(y[j]);
                                j += 1;
                            }
                        }
                        out.extend_from_slice(&x[i..]);
                        out.extend_from_slice(&y[j..]);
                        Some(out)
                    }
                }
            }
            CondCritKind::ExactBool { op: "=", val } => {
                let dict = self.typed_text.as_ref()?;
                let Some(list) = dict.get(&CondKey::Bool(*val)) else {
                    return Some(Vec::new());
                };
                let end = list.partition_point(|&r| (r as usize) < max_row);
                Some(list[..end].to_vec())
            }
            CondCritKind::ExactError { op: "=", err } => {
                let dict = self.typed_text.as_ref()?;
                let Some(list) = dict.get(&CondKey::Error(*err)) else {
                    return Some(Vec::new());
                };
                let end = list.partition_point(|&r| (r as usize) < max_row);
                Some(list[..end].to_vec())
            }
            CondCritKind::Text {
                op: "=",
                lower,
                wild: false,
            } => {
                self.typed_text.as_ref()?;
                let Some(list) = self.typed_rows_for_text(lower) else {
                    return Some(Vec::new());
                };
                let end = list.partition_point(|&r| (r as usize) < max_row);
                Some(list[..end].to_vec())
            }
            _ => None,
        }
    }

    /// Try marking directly from already-built (or shared-page) indexes without materializing `Vec<FValue>`.
    fn try_mark_indexed(&mut self, criterion: &Crit, bits: &mut [u64]) -> bool {
        let mut set = |row: u32| bits[row as usize / 64] |= 1 << (row % 64);
        if let Some((op, n)) = criterion.numeric_query() {
            self.ensure_numbers_from_shared();
            // Excel 16: only `=` coerces numeric text cells; `<`, `<=`, `>`, `>=`, AND `<>`
            // treat all text cells as non-numeric (strict numbers only).
            let strict_only = op != "=";
            if strict_only && self.has_numeric_text && self.shared_col.is_none() {
                return false;
            }
            if n.is_finite()
                && let Some(sorted) = &self.numbers
            {
                let eq = || {
                    sorted.partition_point(|x| x.0 < n)..sorted.partition_point(|x| x.0 <= n)
                };
                let hits = match op {
                    ">" => sorted.partition_point(|x| x.0 <= n)..sorted.len(),
                    ">=" => sorted.partition_point(|x| x.0 < n)..sorted.len(),
                    "<" => 0..sorted.partition_point(|x| x.0 < n),
                    "<=" => 0..sorted.partition_point(|x| x.0 <= n),
                    _ => eq(),
                };
                if strict_only && self.has_numeric_text {
                    let Some(sc) = &self.shared_col else {
                        return false;
                    };
                    for &(_, row) in &sorted[hits] {
                        if sc.is_strict_num_at(row as usize) {
                            set(row);
                        }
                    }
                } else {
                    for &(_, row) in &sorted[hits] {
                        set(row);
                    }
                }
                if op == "<>" {
                    for word in bits {
                        *word = !*word;
                    }
                }
                return true;
            }
            false
        } else {
            if criterion.wild && matches!(criterion.op, "=" | "<>") {
                // Dictionary-level wildcard pre-filtering on TypedTextDict or per-page DictText slabs.
                self.ensure_typed_text_from_shared();
                if let Some(dict) = &self.typed_text
                    && dict.len() <= 16_384
                {
                    for (key, rows) in dict.iter() {
                        if let CondKey::Text(s) = key
                            && cond_wildcard_match_ci(&criterion.text, s)
                        {
                            for &row in rows.iter() {
                                set(row);
                            }
                        }
                    }
                    if criterion.op == "<>" {
                        for word in bits {
                            *word = !*word;
                        }
                    }
                    return true;
                }
                if let Some(sc) = self.shared_col.as_ref() {
                    Self::mark_text_pred_from_shared_col(
                        sc,
                        criterion.op,
                        &criterion.text,
                        true,
                        bits,
                    );
                    return true;
                }
                return false;
            }
            if matches!(criterion.op, ">" | "<" | ">=" | "<=")
                && !criterion.text.is_empty()
                && !matches!(criterion.text.as_str(), "true" | "false")
                && !criterion.text.starts_with('#')
            {
                self.ensure_typed_text_from_shared();
                if let Some(dict) = &self.typed_text
                    && dict.len() <= 16_384
                {
                    for (key, rows) in dict.iter() {
                        if let CondKey::Text(s) = key
                            && Self::text_rel_matches(criterion.op, s, &criterion.text)
                        {
                            for &row in rows.iter() {
                                set(row);
                            }
                        }
                    }
                    return true;
                }
                if let Some(sc) = self.shared_col.as_ref() {
                    Self::mark_text_pred_from_shared_col(
                        sc,
                        criterion.op,
                        &criterion.text,
                        false,
                        bits,
                    );
                    return true;
                }
                return false;
            }
            if !matches!(criterion.op, "=" | "<>") {
                return false;
            }
            if criterion.op == "=" && !criterion.indexable() {
                return false;
            }
            // Guard against typed Bool/Error/EmptyOnly/NonEmpty criteria colliding with
            // untyped `TextDict` entries (`""`, `"true"`, `"false"`, `"#..."`).
            if matches!(criterion.text.as_str(), "true" | "false")
                || criterion.text.starts_with('#')
                || (criterion.op == "<>" && criterion.text.is_empty())
            {
                return false;
            }
            self.ensure_text_from_shared();
            if let Some(words) = &self.text {
                if criterion.op == "=" {
                    if let Some(rows) = words.get(criterion.text.as_str()) {
                        for &row in rows.iter() {
                            set(row);
                        }
                    }
                    return true;
                }
                if criterion.op == "<>" {
                    if let Some(rows) = words.get(criterion.text.as_str()) {
                        for &row in rows.iter() {
                            set(row);
                        }
                    }
                    for word in bits {
                        *word = !*word;
                    }
                    return true;
                }
            }
            false
        }
    }

    #[inline]
    fn text_rel_matches(op: &str, s: &str, target: &str) -> bool {
        let ord = super::value::compare_text(s, target);
        match op {
            ">" => ord.is_gt(),
            "<" => ord.is_lt(),
            ">=" => !ord.is_lt(),
            "<=" => !ord.is_gt(),
            _ => ord.is_eq(),
        }
    }

    /// Page-level dictionary pre-filtering for text wildcard (`=`/`<>`) and text relational
    /// (`>`/`<`/`>=`/`<=`) predicates on `SharedCondColumn`: skips pure numeric pages in O(1)
    /// and pre-filters `ColSlab::Values(DictText)` page dictionaries once per page.
    fn mark_text_pred_from_shared_col(
        sc: &SharedCondColumn,
        op: &str,
        pattern: &str,
        wild: bool,
        bits: &mut [u64],
    ) {
        let invert = op == "<>";
        let match_str = |s: &str| -> bool {
            if wild {
                cond_wildcard_match_ci(pattern, s)
            } else {
                Self::text_rel_matches(op, s, pattern)
            }
        };
        let mut set = |row: u32| bits[row as usize / 64] |= 1u64 << (row & 63);
        for (page, &base) in sc.pages.iter().zip(sc.page_offsets.iter()) {
            if !page.has_non_num {
                continue;
            }
            let rows = page.rows_in_page as usize;
            if page.overlay_texts.is_none()
                && let Some(crate::store::ColSlab::Values(vs)) = page.slab.as_deref()
                && let Some((codes, dict)) = vs.dict_text()
            {
                let mut table = [false; crate::store::DICT_TEXT_TABLE_LEN];
                let mut any_match = false;
                let dlen = dict.len().min(crate::store::DICT_TEXT_TABLE_LEN);
                for (code, val) in dict.iter().enumerate().take(dlen).skip(1) {
                    if let crate::Value::Text(s) = val
                        && match_str(s)
                    {
                        table[code] = true;
                        any_match = true;
                    }
                }
                if !any_match {
                    continue;
                }
                let start = page.start_in_slab as usize;
                let clen = codes.len();
                for local in 0..rows {
                    let idx = start + local;
                    let code = if idx < clen { codes[idx] as usize } else { 0 };
                    if table[code] {
                        set(base + local as u32);
                    }
                }
                continue;
            }
            for local in 0..rows {
                let row = base as usize + local;
                if let FValue::Text(s) = sc.cond_fvalue_at(row)
                    && match_str(&s)
                {
                    set(row as u32);
                }
            }
        }
        if invert {
            for word in bits {
                *word = !*word;
            }
        }
    }

    /// Try marking directly using typed `CondCrit` + `numbers` / `typed_text` (or `shared_col` scan)
    /// without materializing `Vec<FValue>`.
    #[allow(dead_code)]
    fn try_mark_typed(&mut self, crit: &CondCrit, bits: &mut [u64]) -> bool {
        let mut set = |row: u32| bits[row as usize / 64] |= 1 << (row % 64);
        match &crit.kind {
            CondCritKind::Never => true,
            CondCritKind::Number { op, val } => {
                let n = *val;
                self.ensure_numbers_from_shared();
                // Excel 16: only `=` coerces numeric text cells; `<`, `<=`, `>`, `>=`, AND `<>`
                // treat all text cells as non-numeric (strict numbers only).
                let strict_only = *op != "=";
                if strict_only && self.has_numeric_text && self.shared_col.is_none() {
                    return false;
                }
                if let Some(sorted) = &self.numbers {
                    let hits = match *op {
                        ">" => sorted.partition_point(|x| x.0 <= n)..sorted.len(),
                        ">=" => sorted.partition_point(|x| x.0 < n)..sorted.len(),
                        "<" => 0..sorted.partition_point(|x| x.0 < n),
                        "<=" => 0..sorted.partition_point(|x| x.0 <= n),
                        _ => sorted.partition_point(|x| x.0 < n)
                            ..sorted.partition_point(|x| x.0 <= n),
                    };
                    if strict_only && self.has_numeric_text {
                        let Some(sc) = &self.shared_col else {
                            return false;
                        };
                        for &(_, row) in &sorted[hits] {
                            if sc.is_strict_num_at(row as usize) {
                                set(row);
                            }
                        }
                    } else {
                        for &(_, row) in &sorted[hits] {
                            set(row);
                        }
                    }
                    if *op == "<>" {
                        for word in bits {
                            *word = !*word;
                        }
                    }
                    return true;
                }
                false
            }
            CondCritKind::EmptyOnly => {
                self.ensure_typed_text_from_shared();
                let Some(dict) = &self.typed_text else {
                    return false;
                };
                if let Some(rows) = dict.get(&CondKey::Empty) {
                    for &row in rows.iter() {
                        set(row);
                    }
                }
                true
            }
            CondCritKind::NonEmpty => {
                self.ensure_typed_text_from_shared();
                let Some(dict) = &self.typed_text else {
                    return false;
                };
                if let Some(rows) = dict.get(&CondKey::Empty) {
                    for &row in rows.iter() {
                        set(row);
                    }
                }
                for word in bits {
                    *word = !*word;
                }
                true
            }
            CondCritKind::BlankOrEmptyStr => {
                self.ensure_typed_text_from_shared();
                let Some(dict) = &self.typed_text else {
                    return false;
                };
                if let Some(rows) = dict.get(&CondKey::Empty) {
                    for &row in rows.iter() {
                        set(row);
                    }
                }
                if let Some(rows) = dict.get(&CondKey::Text("".into())) {
                    for &row in rows.iter() {
                        set(row);
                    }
                }
                true
            }
            CondCritKind::ExactBool { op, val } if matches!(*op, "=" | "<>") => {
                self.ensure_typed_text_from_shared();
                let Some(dict) = &self.typed_text else {
                    return false;
                };
                if let Some(rows) = dict.get(&CondKey::Bool(*val)) {
                    for &row in rows.iter() {
                        set(row);
                    }
                }
                if *op == "<>" {
                    for word in bits {
                        *word = !*word;
                    }
                }
                true
            }
            CondCritKind::ExactBool { op, val } if matches!(*op, ">" | "<" | ">=" | "<=") => {
                self.ensure_typed_text_from_shared();
                let Some(dict) = &self.typed_text else {
                    return false;
                };
                for cand in [false, true] {
                    let ok = match *op {
                        ">" => cand > *val,
                        "<" => cand < *val,
                        ">=" => cand >= *val,
                        "<=" => cand <= *val,
                        _ => false,
                    };
                    if ok && let Some(rows) = dict.get(&CondKey::Bool(cand)) {
                        for &row in rows.iter() {
                            set(row);
                        }
                    }
                }
                true
            }
            CondCritKind::ExactError { op, err } if matches!(*op, "=" | "<>") => {
                self.ensure_typed_text_from_shared();
                let Some(dict) = &self.typed_text else {
                    return false;
                };
                if let Some(rows) = dict.get(&CondKey::Error(*err)) {
                    for &row in rows.iter() {
                        set(row);
                    }
                }
                if *op == "<>" {
                    for word in bits {
                        *word = !*word;
                    }
                }
                true
            }
            CondCritKind::Text {
                op,
                lower,
                wild: false,
            } if matches!(*op, "=" | "<>") => {
                self.ensure_typed_text_from_shared();
                if self.typed_text.is_none() { return false; }
                if let Some(rows) = self.typed_rows_for_text(lower) {
                    for &row in rows.iter() {
                        set(row);
                    }
                }
                if *op == "<>" {
                    for word in bits {
                        *word = !*word;
                    }
                }
                true
            }
            CondCritKind::Text {
                op,
                lower,
                wild: true,
            } if matches!(*op, "=" | "<>") => {
                self.ensure_typed_text_from_shared();
                if let Some(dict) = &self.typed_text
                    && dict.len() <= 16_384
                {
                    for (key, rows) in dict.iter() {
                        if let CondKey::Text(s) = key
                            && cond_wildcard_match_ci(lower, s)
                        {
                            for &row in rows.iter() {
                                set(row);
                            }
                        }
                    }
                    if *op == "<>" {
                        for word in bits {
                            *word = !*word;
                        }
                    }
                    return true;
                }
                if let Some(sc) = &self.shared_col {
                    Self::mark_text_pred_from_shared_col(sc, op, lower, true, bits);
                    return true;
                }
                false
            }
            CondCritKind::Text { op, lower, .. } if matches!(*op, ">" | "<" | ">=" | "<=") => {
                self.ensure_typed_text_from_shared();
                if let Some(dict) = &self.typed_text
                    && dict.len() <= 16_384
                {
                    for (key, rows) in dict.iter() {
                        if let CondKey::Text(s) = key {
                            let ord = super::value::compare_text(s, lower);
                            let matched = match *op {
                                ">" => ord.is_gt(),
                                "<" => ord.is_lt(),
                                ">=" => !ord.is_lt(),
                                "<=" => !ord.is_gt(),
                                _ => false,
                            };
                            if matched {
                                for &row in rows.iter() {
                                    set(row);
                                }
                            }
                        }
                    }
                    return true;
                }
                if let Some(sc) = &self.shared_col {
                    Self::mark_text_pred_from_shared_col(sc, op, lower, false, bits);
                    return true;
                }
                false
            }
            _ => {
                // Non-indexed predicate:
                // if backed by `SharedCondColumn`, scan typed cells in-place without materializing `Vec<FValue>`.
                if let Some(sc) = &self.shared_col {
                    for row in 0..sc.len {
                        let fv = sc.cond_fvalue_at(row);
                        if crit.matches(&fv) {
                            set(row as u32);
                        }
                    }
                    return true;
                }
                false
            }
        }
    }

    fn mark(&mut self, input: &[FValue], criterion: &Crit, bits: &mut [u64]) {
        if self.try_mark_indexed(criterion, bits) {
            return;
        }
        if criterion.numeric_query().is_some() {
            self.ensure_numbers(input);
        } else if criterion.wild
            || (matches!(criterion.op, ">" | "<" | ">=" | "<=")
                && !criterion.text.is_empty()
                && !matches!(criterion.text.as_str(), "true" | "false")
                && !criterion.text.starts_with('#'))
        {
            self.ensure_typed_text(input);
        } else {
            self.ensure_text(input);
        }
        if self.try_mark_indexed(criterion, bits) {
            return;
        }
        let mut set = |row: u32| bits[row as usize / 64] |= 1 << (row % 64);
        if let Some((op, val)) = criterion.numeric_query()
            && val.is_finite()
        {
            let exact = CondCrit {
                kind: CondCritKind::Number {
                    op,
                    val: criteria_number(val),
                },
            };
            for (i, v) in input.iter().enumerate() {
                if exact.matches(v) {
                    set(i as u32);
                }
            }
            return;
        }
        for (i, v) in input.iter().enumerate() {
            if criterion.matches(v) {
                set(i as u32);
            }
        }
    }

    #[allow(dead_code)]
    fn mark_typed(&mut self, input: &[FValue], crit: &CondCrit, bits: &mut [u64]) {
        if self.try_mark_typed(crit, bits) {
            return;
        }
        if crit.needs_number_index() {
            self.ensure_numbers(input);
        } else {
            self.ensure_typed_text(input);
        }
        if self.try_mark_typed(crit, bits) {
            return;
        }
        let mut set = |row: u32| bits[row as usize / 64] |= 1 << (row % 64);
        for (i, v) in input.iter().enumerate() {
            if crit.matches(v) {
                set(i as u32);
            }
        }
    }
}

pub(super) trait CriteriaDataSource {
    fn load_col(&mut self, rk: RangeKey) -> Option<Arc<Vec<FValue>>>;
    fn probe_cell(&mut self, rk: RangeKey, row_offset: usize) -> Option<FValue>;
    fn shared_cond_col(&mut self, rk: RangeKey) -> Option<Arc<SharedCondColumn>>;
}

impl MatchIndexes {
    fn put_column(&mut self, column: ColumnIndex) {
        let len = column.len;
        while self.columns.len() >= 16
            || self.columns.iter().map(|c| c.len).sum::<usize>() + len > 4_194_304
        {
            if self.columns.pop_front().is_none() {
                break;
            }
        }
        self.columns.push_back(column);
    }

    #[inline]
    fn next_clock(&mut self) -> u64 {
        self.mask_clock = self.mask_clock.wrapping_add(1);
        self.mask_clock
    }

    fn get_mask(&mut self, range: RangeKey, pattern: &str) -> Option<Arc<[u64]>> {
        let key = (range, pattern.to_owned());
        if let Some(entry) = self.masks.get_mut(&key) {
            self.mask_clock = self.mask_clock.wrapping_add(1);
            entry.0 = self.mask_clock;
            return Some(entry.1.clone());
        }
        None
    }

    fn put_mask(&mut self, range: RangeKey, pattern: String, bits: Arc<[u64]>) {
        let entry_bytes = bits.len() * std::mem::size_of::<u64>();
        let key = (range, pattern);
        if let Some(old) = self.masks.remove(&key) {
            self.masks_bytes = self
                .masks_bytes
                .saturating_sub(old.1.len() * std::mem::size_of::<u64>());
        }
        while !self.masks.is_empty()
            && (self.masks.len() >= MAX_MASK_CACHE_ENTRIES
                || self.masks_bytes + entry_bytes > MAX_MASK_CACHE_BYTES)
        {
            if let Some(evict_key) = self
                .masks
                .iter()
                .min_by_key(|(_, (tick, _))| *tick)
                .map(|(k, _)| k.clone())
                && let Some(evicted) = self.masks.remove(&evict_key)
            {
                self.masks_bytes = self
                    .masks_bytes
                    .saturating_sub(evicted.1.len() * std::mem::size_of::<u64>());
            } else {
                break;
            }
        }
        let tick = self.next_clock();
        self.masks_bytes += entry_bytes;
        self.masks.insert(key, (tick, bits));
    }

    #[allow(dead_code)]
    fn get_typed_mask(&mut self, range: RangeKey, crit: &CondCrit) -> Option<Arc<[u64]>> {
        let key = (range, CondCritCacheKey::from_crit(crit));
        if let Some(entry) = self.typed_masks.get_mut(&key) {
            self.mask_clock = self.mask_clock.wrapping_add(1);
            entry.0 = self.mask_clock;
            return Some(entry.1.clone());
        }
        None
    }

    #[allow(dead_code)]
    fn put_typed_mask(&mut self, range: RangeKey, crit: &CondCrit, bits: Arc<[u64]>) {
        let entry_bytes = bits.len() * std::mem::size_of::<u64>();
        let key = (range, CondCritCacheKey::from_crit(crit));
        if let Some(old) = self.typed_masks.remove(&key) {
            self.typed_masks_bytes = self
                .typed_masks_bytes
                .saturating_sub(old.1.len() * std::mem::size_of::<u64>());
        }
        while !self.typed_masks.is_empty()
            && (self.typed_masks.len() >= MAX_MASK_CACHE_ENTRIES
                || self.typed_masks_bytes + entry_bytes > MAX_MASK_CACHE_BYTES)
        {
            if let Some(evict_key) = self
                .typed_masks
                .iter()
                .min_by_key(|(_, (tick, _))| *tick)
                .map(|(k, _)| k.clone())
                && let Some(evicted) = self.typed_masks.remove(&evict_key)
            {
                self.typed_masks_bytes = self
                    .typed_masks_bytes
                    .saturating_sub(evicted.1.len() * std::mem::size_of::<u64>());
            } else {
                break;
            }
        }
        let tick = self.next_clock();
        self.typed_masks_bytes += entry_bytes;
        self.typed_masks.insert(key, (tick, bits));
    }

    #[cfg(test)]
    fn mask(&mut self, range: RangeKey, pattern: &str, input: &[FValue]) -> Arc<[u64]> {
        if let Some(bits) = self.get_mask(range, pattern) {
            return bits;
        }
        let mut bits = vec![0; input.len().div_ceil(64)];
        if let Some(pos) = self.columns.iter().position(|c| c.range == range) {
            self.columns[pos].mark(input, &Crit::parse(pattern), &mut bits);
        } else {
            let mut column = ColumnIndex::new_empty(range, input.len());
            column.mark(input, &Crit::parse(pattern), &mut bits);
            self.put_column(column);
        }
        let bits: Arc<[u64]> = bits.into();
        self.put_mask(range, pattern.to_owned(), bits.clone());
        bits
    }

    fn mask_lazy(
        &mut self,
        range: RangeKey,
        pattern: &str,
        expected_len: usize,
        data_src: &mut dyn CriteriaDataSource,
    ) -> Option<(Arc<[u64]>, bool)> {
        if let Some(bits) = self.get_mask(range, pattern) {
            return Some((bits, false));
        }
        let crit = Crit::parse(pattern);
        let existing_pos = self.columns.iter().position(|c| c.range == range);
        let col_len = existing_pos
            .map(|p| self.columns[p].len)
            .unwrap_or(expected_len);
        let mut bits = vec![0u64; col_len.div_ceil(64)];
        let col_changed = if let Some(pos) = existing_pos {
            let col = &mut self.columns[pos];
            let state_before = (
                col.numbers.is_some(),
                col.text.is_some(),
                col.tried_numbers,
                col.tried_text,
            );
            if !col.try_mark_indexed(&crit, &mut bits) {
                let col_data = data_src.load_col(range)?;
                if bits.len() != col_data.len().div_ceil(64) {
                    bits.resize(col_data.len().div_ceil(64), 0);
                }
                col.len = col_data.len();
                col.mark(&col_data, &crit, &mut bits);
            }
            let state_after = (
                col.numbers.is_some(),
                col.text.is_some(),
                col.tried_numbers,
                col.tried_text,
            );
            state_after != state_before
        } else {
            let mut column = ColumnIndex::new_empty(range, expected_len);
            if !column.try_mark_indexed(&crit, &mut bits) {
                let col_data = data_src.load_col(range)?;
                if bits.len() != col_data.len().div_ceil(64) {
                    bits.resize(col_data.len().div_ceil(64), 0);
                }
                column.len = col_data.len();
                column.mark(&col_data, &crit, &mut bits);
            }
            self.put_column(column);
            true
        };
        let bits: Arc<[u64]> = bits.into();
        self.put_mask(range, pattern.to_owned(), bits.clone());
        Some((bits, col_changed))
    }

    #[cfg(test)]
    pub(super) fn lookup(&mut self, key: &CriteriaKey, args: &[Arg]) -> Option<FValue> {
        let count = key.function == 1;
        let average_if = key.function == 2;
        let pairs = if average_if {
            args.get(..2)?
        } else {
            args.get(usize::from(!count)..)?
        };
        if pairs.is_empty() || pairs.len() % 2 != 0 || pairs.len() / 2 != key.criteria.len() {
            return None;
        }
        let columns = if average_if {
            key.ranges.get(..1)?
        } else {
            key.ranges.get(usize::from(!count)..)?
        };
        if columns.len() != key.criteria.len() {
            return None;
        }
        let values = if average_if {
            args.get(2).unwrap_or(&args[0])
        } else {
            &args[0]
        }
        .slice();
        let len = pairs
            .chunks_exact(2)
            .map(|p| p[0].slice().len())
            .min()?
            .min(values.len());
        if len < 256 || pairs.chunks_exact(2).any(|p| p[0].slice().len() > 2_097_152) {
            return None;
        }
        let masks: Vec<_> = columns
            .iter()
            .zip(&key.criteria)
            .zip(pairs.chunks_exact(2))
            .map(|((&r, p), args)| self.mask(r, p, args[0].slice()))
            .collect();
        Some(Self::eval_masks(key.function, len, &masks, values))
    }

    fn eval_masks(function: u8, len: usize, masks: &[Arc<[u64]>], values: &[FValue]) -> FValue {
        let count = function == 1;
        let mut hits = 0usize;
        let mut total = 0.0;
        let mut best: Option<f64> = None;
        for i in 0..len.div_ceil(64) {
            let mut word = masks.iter().fold(u64::MAX, |v, m| v & m[i]);
            if i == len / 64 && len % 64 != 0 {
                word &= (1u64 << (len % 64)) - 1;
            }
            if count {
                hits += word.count_ones() as usize;
                continue;
            }
            while word != 0 {
                let row = i * 64 + word.trailing_zeros() as usize;
                word &= word - 1;
                match values[row] {
                    FValue::Error(e) => return FValue::Error(e),
                    FValue::Number(n) => {
                        hits += 1;
                        match function {
                            4 => best = Some(best.map_or(n, |v| v.min(n))),
                            5 => best = Some(best.map_or(n, |v| v.max(n))),
                            _ => total += n,
                        }
                    }
                    _ => {}
                }
            }
        }
        Self::finish_aggregate(function, hits, total, best)
    }

    fn eval_masks_from_cond(
        function: u8,
        len: usize,
        masks: &[Arc<[u64]>],
        vals: &SharedCondColumn,
    ) -> FValue {
        let mut hits = 0usize;
        let mut total = 0.0;
        let mut best: Option<f64> = None;
        for i in 0..len.div_ceil(64) {
            let mut word = masks.iter().fold(u64::MAX, |v, m| v & m[i]);
            if i == len / 64 && len % 64 != 0 {
                word &= (1u64 << (len % 64)) - 1;
            }
            while word != 0 {
                let row = i * 64 + word.trailing_zeros() as usize;
                word &= word - 1;
                if let Some(n) = vals.strict_number_opt_at(row) {
                    hits += 1;
                    match function {
                        4 => best = Some(best.map_or(n, |v| v.min(n))),
                        5 => best = Some(best.map_or(n, |v| v.max(n))),
                        _ => total += n,
                    }
                }
            }
        }
        Self::finish_aggregate(function, hits, total, best)
    }

    #[inline]
    pub(super) fn finish_aggregate(function: u8, hits: usize, total: f64, best: Option<f64>) -> FValue {
        match function {
            1 => FValue::number(hits as f64),
            2 | 3 if hits == 0 => FValue::Error(ErrKind::Div0),
            2 | 3 => FValue::number(total / hits as f64),
            4 | 5 => FValue::number(best.unwrap_or(0.0)),
            _ => FValue::number(total),
        }
    }

    pub(super) fn lookup_lazy(
        &mut self,
        key: &CriteriaKey,
        shared_col_get: &mut dyn FnMut(RangeKey) -> Option<ColumnIndex>,
        shared_col_put: &mut dyn FnMut(&ColumnIndex),
        data_src: &mut dyn CriteriaDataSource,
    ) -> Option<FValue> {
        let (val_range, cond_ranges) = key.split_ranges()?;
        if cond_ranges.len() != key.criteria.len() {
            return None;
        }
        let max_len = cond_ranges.iter().copied().map(range_cell_len).max()?;
        let len = cond_ranges
            .iter()
            .copied()
            .chain(val_range)
            .map(range_cell_len)
            .min()?;
        if len < 256 || max_len > 2_097_152 {
            return None;
        }

        let crits: Vec<Crit> = key.criteria.iter().map(|s| Crit::parse(s)).collect();

        // High-selectivity fast path: probe remaining criteria only at matched rows
        let sparse_limit = (len / 64).max(8).min(4096);
        let mut best_sparse: Option<(usize, usize)> = None;
        for (idx, (&rk, crit)) in cond_ranges.iter().zip(&crits).enumerate() {
            if !crit.indexable() {
                continue;
            }
            if !self.columns.iter().any(|c| c.range == rk)
                && let Some(shared) = shared_col_get(rk)
            {
                self.put_column(shared);
            }
            if let Some(pos) = self.columns.iter().position(|c| c.range == rk) {
                let mut changed = false;
                let ready = {
                    let col_ix = &mut self.columns[pos];
                    if crit.num.is_some() {
                        let had = (col_ix.numbers.is_some(), col_ix.tried_numbers);
                        let ok = col_ix.ensure_numbers_from_shared() || col_ix.tried_numbers;
                        if (col_ix.numbers.is_some(), col_ix.tried_numbers) != had {
                            changed = true;
                        }
                        ok
                    } else {
                        let had = (col_ix.text.is_some(), col_ix.tried_text);
                        let ok = col_ix.ensure_text_from_shared() || col_ix.tried_text;
                        if (col_ix.text.is_some(), col_ix.tried_text) != had {
                            changed = true;
                        }
                        ok
                    }
                };
                if !ready && cond_ranges.len() > 1 {
                    if let Some(col_data) = data_src.load_col(rk) {
                        let col_ix = &mut self.columns[pos];
                        if crit.num.is_some() {
                            col_ix.ensure_numbers(&col_data);
                        } else {
                            col_ix.ensure_text(&col_data);
                        }
                        changed = true;
                    }
                }
                if changed {
                    shared_col_put(&self.columns[pos]);
                }
            } else if cond_ranges.len() > 1 {
                if let Some(col_data) = data_src.load_col(rk) {
                    let mut col_ix = ColumnIndex::new_empty(rk, col_data.len());
                    if crit.num.is_some() {
                        col_ix.ensure_numbers(&col_data);
                    } else {
                        col_ix.ensure_text(&col_data);
                    }
                    shared_col_put(&col_ix);
                    self.put_column(col_ix);
                }
            }
            if let Some(col_ix) = self.columns.iter().find(|c| c.range == rk)
                && let Some(cnt) = col_ix.exact_rows_count(crit)
            {
                if cnt == 0 {
                    return Some(Self::finish_aggregate(key.function, 0, 0.0, None));
                }
                if cnt <= sparse_limit && best_sparse.is_none_or(|(_, prev)| cnt < prev) {
                    best_sparse = Some((idx, cnt));
                }
            }
        }

        if let Some((best_idx, _)) = best_sparse {
            let rk = cond_ranges[best_idx];
            if let Some(rows) = self
                .columns
                .iter()
                .find(|c| c.range == rk)
                .and_then(|c| c.collect_exact_rows_sorted(&crits[best_idx], len))
            {
                let count_only = key.function == 1;
                let mut hits = 0usize;
                let mut total = 0.0;
                let mut best: Option<f64> = None;
                for row_u32 in rows {
                    let row = row_u32 as usize;
                    let mut all_ok = true;
                    for (j, (&other_rk, other_crit)) in cond_ranges.iter().zip(&crits).enumerate() {
                        if j == best_idx {
                            continue;
                        }
                        let v = data_src.probe_cell(other_rk, row)?;
                        if !other_crit.matches(&v) {
                            all_ok = false;
                            break;
                        }
                    }
                    if !all_ok {
                        continue;
                    }
                    if count_only {
                        hits += 1;
                    } else if let Some(vr) = val_range {
                        let v = data_src.probe_cell(vr, row)?;
                        match v {
                            FValue::Error(e) => return Some(FValue::Error(e)),
                            FValue::Number(n) => {
                                hits += 1;
                                match key.function {
                                    4 => best = Some(best.map_or(n, |b| b.min(n))),
                                    5 => best = Some(best.map_or(n, |b| b.max(n))),
                                    _ => total += n,
                                }
                            }
                            _ => {}
                        }
                    }
                }
                return Some(Self::finish_aggregate(key.function, hits, total, best));
            }
        }

        let mut masks = Vec::with_capacity(cond_ranges.len());
        for (&rk, pat) in cond_ranges.iter().zip(&key.criteria) {
            if let Some(bits) = self.get_mask(rk, pat) {
                masks.push(bits);
                continue;
            }
            if !self.columns.iter().any(|c| c.range == rk)
                && let Some(shared) = shared_col_get(rk)
            {
                self.put_column(shared);
            }
            let (mask, col_changed) = self.mask_lazy(rk, pat, range_cell_len(rk), data_src)?;
            if col_changed
                && let Some(col_ix) = self.columns.iter().find(|c| c.range == rk)
            {
                shared_col_put(col_ix);
            }
            masks.push(mask);
        }

        if key.function == 1 {
            return Some(Self::eval_masks(1, len, &masks, &[]));
        }
        let vr = val_range?;
        if let Some(val_sc) = data_src.shared_cond_col(vr)
            && !val_sc.has_error
        {
            return Some(Self::eval_masks_from_cond(key.function, len, &masks, &val_sc));
        }
        let values = data_src.load_col(vr)?;
        Some(Self::eval_masks(key.function, len, &masks, &values))
    }

    #[allow(dead_code)]
    fn mask_typed_lazy(
        &mut self,
        range: RangeKey,
        crit: &CondCrit,
        expected_len: usize,
        data_src: &mut dyn CriteriaDataSource,
    ) -> Option<(Arc<[u64]>, bool)> {
        if let Some(bits) = self.get_typed_mask(range, crit) {
            return Some((bits, false));
        }
        let existing_pos = self.columns.iter().position(|c| c.range == range);
        let col_len = existing_pos
            .map(|p| self.columns[p].len)
            .unwrap_or(expected_len);
        let mut bits = vec![0u64; col_len.div_ceil(64)];
        let col_changed = if let Some(pos) = existing_pos {
            let col = &mut self.columns[pos];
            let state_before = (
                col.numbers.is_some(),
                col.typed_text.is_some(),
                col.tried_numbers,
                col.tried_typed_text,
            );
            if !col.try_mark_typed(crit, &mut bits) {
                let col_data = data_src.load_col(range)?;
                if bits.len() != col_data.len().div_ceil(64) {
                    bits.resize(col_data.len().div_ceil(64), 0);
                }
                col.len = col_data.len();
                col.mark_typed(&col_data, crit, &mut bits);
            }
            let state_after = (
                col.numbers.is_some(),
                col.typed_text.is_some(),
                col.tried_numbers,
                col.tried_typed_text,
            );
            state_after != state_before
        } else {
            let mut column = ColumnIndex::new_empty(range, expected_len);
            if !column.try_mark_typed(crit, &mut bits) {
                let col_data = data_src.load_col(range)?;
                if bits.len() != col_data.len().div_ceil(64) {
                    bits.resize(col_data.len().div_ceil(64), 0);
                }
                column.len = col_data.len();
                column.mark_typed(&col_data, crit, &mut bits);
            }
            self.put_column(column);
            true
        };
        let bits: Arc<[u64]> = bits.into();
        self.put_typed_mask(range, crit, bits.clone());
        Some((bits, col_changed))
    }

    /// Typed multi-criteria lookup (`CA-2`, `CA-10`, `CA-25`) using `CondCrit` + `TypedTextDict`
    /// with O(1) index reuse across calls.
    #[allow(clippy::too_many_arguments, dead_code)]
    pub(super) fn lookup_typed_lazy(
        &mut self,
        function: u8,
        val_range: Option<RangeKey>,
        cond_ranges: &[RangeKey],
        crits: &[CondCrit],
        shared_col_get: &mut dyn FnMut(RangeKey) -> Option<ColumnIndex>,
        shared_col_put: &mut dyn FnMut(&ColumnIndex),
        data_src: &mut dyn CriteriaDataSource,
    ) -> Option<FValue> {
        let mut cached_val_sc: Option<Option<Arc<SharedCondColumn>>> = None;
        let mut cached_val_vec: Option<Arc<Vec<FValue>>> = None;
        self.lookup_typed_lazy_inner(
            function,
            val_range,
            cond_ranges,
            crits,
            shared_col_get,
            shared_col_put,
            data_src,
            &mut cached_val_sc,
            &mut cached_val_vec,
        )
    }

    #[allow(clippy::too_many_arguments, dead_code)]
    fn lookup_typed_lazy_inner(
        &mut self,
        function: u8,
        val_range: Option<RangeKey>,
        cond_ranges: &[RangeKey],
        crits: &[CondCrit],
        shared_col_get: &mut dyn FnMut(RangeKey) -> Option<ColumnIndex>,
        shared_col_put: &mut dyn FnMut(&ColumnIndex),
        data_src: &mut dyn CriteriaDataSource,
        cached_val_sc: &mut Option<Option<Arc<SharedCondColumn>>>,
        cached_val_vec: &mut Option<Arc<Vec<FValue>>>,
    ) -> Option<FValue> {
        if cond_ranges.is_empty() || cond_ranges.len() != crits.len() {
            return None;
        }
        let max_len = cond_ranges.iter().copied().map(range_cell_len).max()?;
        let len = cond_ranges
            .iter()
            .copied()
            .chain(val_range)
            .map(range_cell_len)
            .min()?;
        if len < 256 || max_len > 2_097_152 {
            return None;
        }

        // High-selectivity sparse row probe using typed indexes (`numbers` / `typed_text`)
        let sparse_limit = (len / 64).max(8).min(4096);
        let mut best_sparse: Option<(usize, usize)> = None;
        for (idx, (&rk, crit)) in cond_ranges.iter().zip(crits).enumerate() {
            if !crit.is_exact_indexable() {
                continue;
            }
            if !self.columns.iter().any(|c| c.range == rk)
                && let Some(shared) = shared_col_get(rk)
            {
                self.put_column(shared);
            }
            if let Some(pos) = self.columns.iter().position(|c| c.range == rk) {
                let mut changed = false;
                let ready = {
                    let col_ix = &mut self.columns[pos];
                    if crit.needs_number_index() {
                        let had = (col_ix.numbers.is_some(), col_ix.tried_numbers);
                        let ok = col_ix.ensure_numbers_from_shared() || col_ix.tried_numbers;
                        if (col_ix.numbers.is_some(), col_ix.tried_numbers) != had {
                            changed = true;
                        }
                        ok
                    } else {
                        let had = (col_ix.typed_text.is_some(), col_ix.tried_typed_text);
                        let ok = col_ix.ensure_typed_text_from_shared() || col_ix.tried_typed_text;
                        if (col_ix.typed_text.is_some(), col_ix.tried_typed_text) != had {
                            changed = true;
                        }
                        ok
                    }
                };
                if !ready && cond_ranges.len() > 1 {
                    if let Some(col_data) = data_src.load_col(rk) {
                        let col_ix = &mut self.columns[pos];
                        if crit.needs_number_index() {
                            col_ix.ensure_numbers(&col_data);
                        } else {
                            col_ix.ensure_typed_text(&col_data);
                        }
                        changed = true;
                    }
                }
                if changed {
                    shared_col_put(&self.columns[pos]);
                }
            } else if cond_ranges.len() > 1 {
                if let Some(col_data) = data_src.load_col(rk) {
                    let mut col_ix = ColumnIndex::new_empty(rk, col_data.len());
                    if crit.needs_number_index() {
                        col_ix.ensure_numbers(&col_data);
                    } else {
                        col_ix.ensure_typed_text(&col_data);
                    }
                    shared_col_put(&col_ix);
                    self.put_column(col_ix);
                }
            }
            if let Some(col_ix) = self.columns.iter().find(|c| c.range == rk)
                && let Some(cnt) = col_ix.exact_rows_count_typed(crit)
            {
                if cnt == 0 {
                    return Some(Self::finish_aggregate(function, 0, 0.0, None));
                }
                if cnt <= sparse_limit && best_sparse.is_none_or(|(_, prev)| cnt < prev) {
                    best_sparse = Some((idx, cnt));
                }
            }
        }

        if let Some((best_idx, _)) = best_sparse {
            let rk = cond_ranges[best_idx];
            if let Some(rows) = self
                .columns
                .iter()
                .find(|c| c.range == rk)
                .and_then(|c| c.collect_exact_rows_sorted_typed(&crits[best_idx], len))
            {
                let count_only = function == 1;
                let mut hits = 0usize;
                let mut total = 0.0;
                let mut best: Option<f64> = None;
                for row_u32 in rows {
                    let row = row_u32 as usize;
                    let mut all_ok = true;
                    for (j, (&other_rk, other_crit)) in cond_ranges.iter().zip(crits).enumerate() {
                        if j == best_idx {
                            continue;
                        }
                        let v = data_src.probe_cell(other_rk, row)?;
                        if !other_crit.matches(&v) {
                            all_ok = false;
                            break;
                        }
                    }
                    if !all_ok {
                        continue;
                    }
                    if count_only {
                        hits += 1;
                    } else if let Some(vr) = val_range {
                        let v = data_src.probe_cell(vr, row)?;
                        match v {
                            FValue::Error(e) => return Some(FValue::Error(e)),
                            FValue::Number(n) => {
                                hits += 1;
                                match function {
                                    4 => best = Some(best.map_or(n, |b| b.min(n))),
                                    5 => best = Some(best.map_or(n, |b| b.max(n))),
                                    _ => total += n,
                                }
                            }
                            _ => {}
                        }
                    }
                }
                return Some(Self::finish_aggregate(function, hits, total, best));
            }
        }

        let mut masks = Vec::with_capacity(cond_ranges.len());
        for (&rk, crit) in cond_ranges.iter().zip(crits) {
            if let Some(bits) = self.get_typed_mask(rk, crit) {
                masks.push(bits);
                continue;
            }
            if !self.columns.iter().any(|c| c.range == rk)
                && let Some(shared) = shared_col_get(rk)
            {
                self.put_column(shared);
            }
            let (mask, col_changed) =
                self.mask_typed_lazy(rk, crit, range_cell_len(rk), data_src)?;
            if col_changed
                && let Some(col_ix) = self.columns.iter().find(|c| c.range == rk)
            {
                shared_col_put(col_ix);
            }
            masks.push(mask);
        }

        if function == 1 {
            return Some(Self::eval_masks(1, len, &masks, &[]));
        }
        let vr = val_range?;
        let val_sc = cached_val_sc.get_or_insert_with(|| {
            data_src.shared_cond_col(vr).filter(|sc| !sc.has_error)
        });
        if let Some(sc) = val_sc.as_ref() {
            return Some(Self::eval_masks_from_cond(function, len, &masks, sc));
        }
        if cached_val_vec.is_none() {
            *cached_val_vec = Some(data_src.load_col(vr)?);
        }
        let values = cached_val_vec.as_ref().unwrap();
        Some(Self::eval_masks(function, len, &masks, values))
    }

    /// Batch evaluate array-lifted criteria tuples (`CA-1`) reusing the same built `ColumnIndex`
    /// (`sorted_nums` / `typed_text`), mask cache, and value column across every element in `O(1)` amortized time!
    #[allow(clippy::too_many_arguments, dead_code)]
    pub(super) fn lookup_many_typed_lazy(
        &mut self,
        function: u8,
        val_range: Option<RangeKey>,
        cond_ranges: &[RangeKey],
        crit_tuples: &[Option<Vec<CondCrit>>],
        shared_col_get: &mut dyn FnMut(RangeKey) -> Option<ColumnIndex>,
        shared_col_put: &mut dyn FnMut(&ColumnIndex),
        data_src: &mut dyn CriteriaDataSource,
    ) -> Option<Vec<FValue>> {
        if cond_ranges.is_empty() {
            return None;
        }
        let max_len = cond_ranges.iter().copied().map(range_cell_len).max()?;
        let len = cond_ranges
            .iter()
            .copied()
            .chain(val_range)
            .map(range_cell_len)
            .min()?;
        if len < 256 || max_len > 2_097_152 {
            return None;
        }

        // Pre-warm `ColumnIndex` entries once so every criterion tuple in the batch hits O(1) lookup.
        for &rk in cond_ranges {
            if !self.columns.iter().any(|c| c.range == rk) {
                if let Some(shared) = shared_col_get(rk) {
                    self.put_column(shared);
                } else if let Some(sc) = data_src.shared_cond_col(rk) {
                    let ci = ColumnIndex::from_shared(rk, sc);
                    shared_col_put(&ci);
                    self.put_column(ci);
                }
            }
        }

        let mut cached_val_sc: Option<Option<Arc<SharedCondColumn>>> = None;
        let mut cached_val_vec: Option<Arc<Vec<FValue>>> = None;
        let mut out = Vec::with_capacity(crit_tuples.len());
        for tuple_opt in crit_tuples {
            let Some(crits) = tuple_opt else {
                out.push(FValue::Error(ErrKind::Na));
                continue;
            };
            if crits.iter().any(CondCrit::too_long) {
                out.push(FValue::Error(ErrKind::Value));
                continue;
            }
            let val = self.lookup_typed_lazy_inner(
                function,
                val_range,
                cond_ranges,
                crits,
                shared_col_get,
                shared_col_put,
                data_src,
                &mut cached_val_sc,
                &mut cached_val_vec,
            )?;
            out.push(val);
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_predicates_match_serial_aggregates_across_columns_and_partial_words() {
        fn range(v: Vec<FValue>) -> Arg {
            Arg::Range {
                rows: v.len(),
                cols: 1,
                values: Arc::new(v),
            }
        }
        let n = 329;
        let amounts = range(
            (0..n)
                .map(|i| FValue::Number([1e16, 0.125, -1e16, -0.25][i % 4]))
                .collect(),
        );
        let dates = range((0..n).map(|i| FValue::Number((i % 17) as f64)).collect());
        let names = range(
            (0..n)
                .map(|i| FValue::Text(["Apple", "ape", "other", ""][i % 4].into()))
                .collect(),
        );
        let mut cache = MatchIndexes::default();
        let col = |c| (0, 0, c, n as i64 - 1, c);
        for (id, func) in [
            "SUMIFS",
            "COUNTIFS",
            "AVERAGEIF",
            "AVERAGEIFS",
            "MINIFS",
            "MAXIFS",
        ]
        .into_iter()
        .enumerate()
        {
            for condition in [">=3", "<>5", "<12"] {
                let p = Arg::Val(FValue::Text(condition.into()));
                let w = Arg::Val(FValue::Text("a*".into()));
                let (args, ranges, criteria) = match id {
                    1 => (
                        vec![dates.clone(), p, names.clone(), w],
                        vec![col(1), col(2)],
                        vec![condition.into(), "a*".into()],
                    ),
                    2 => (
                        vec![dates.clone(), p, amounts.clone()],
                        vec![col(1), col(0)],
                        vec![condition.into()],
                    ),
                    _ => (
                        vec![amounts.clone(), dates.clone(), p, names.clone(), w],
                        vec![col(0), col(1), col(2)],
                        vec![condition.into(), "a*".into()],
                    ),
                };
                let key = CriteriaKey {
                    function: id as u8,
                    ranges,
                    criteria,
                };
                assert_eq!(
                    cache.lookup(&key, &args),
                    Some(super::super::functions::call(func, &args)),
                    "{func} {condition}"
                );
            }
        }
        assert_eq!(cache.columns.len(), 2);
        assert_eq!(cache.masks.len(), 4);
    }

    #[test]
    fn predicate_masks_match_mixed_types_epsilon_wildcards_and_eviction() {
        let samples = [
            FValue::Empty,
            FValue::Bool(false),
            FValue::Bool(true),
            FValue::number(1.),
            FValue::number(1. + f64::EPSILON),
            FValue::number(1. + 2. * f64::EPSILON),
            FValue::number(1e-17),
            FValue::number(-0.),
            FValue::Text(" 1 ".into()),
            FValue::Error(super::super::ErrKind::Div0),
            FValue::Text("ΟΣ".into()),
            FValue::Text("a*".into()),
        ];
        let col = |c, len| (0, 0, c, len as i64 - 1, c);
        let mut cache = MatchIndexes::default();
        for (run, len) in [256, 257, 320, 321, 384, 385].into_iter().enumerate() {
            let mut values: Vec<_> = (0..len)
                .map(|i| samples[i % samples.len()].clone())
                .collect();
            if run % 2 == 1 {
                values[len - 1] = FValue::Number(f64::INFINITY);
            }
            let amounts_vec: Vec<_> = (0..len)
                .map(|i| FValue::number([1e16, 0.0625, -1e16, -0.125][i % 4]))
                .collect();
            let data = Arg::Range {
                rows: len,
                cols: 1,
                values: Arc::new(values.clone()),
            };
            let amount = Arg::Range {
                rows: len,
                cols: 1,
                values: Arc::new(amounts_vec.clone()),
            };
            for p in [
                "=1",
                "<>1",
                "=0",
                "<>0",
                ">=0",
                "<1",
                "<=1",
                ">1",
                "*ς",
                "a~*",
                "<>true",
                "=false",
                "<empty",
                "<>#DIV/0!",
                "",
            ] {
                let q = Arg::Val(FValue::Text(p.into()));
                let q2 = Arg::Val(FValue::Text("<>never".into()));
                let c1 = CondCrit::parse_str(p);
                let c2 = CondCrit::parse_str("<>never");
                for (function, name) in [
                    (0, "SUMIFS"),
                    (1, "COUNTIFS"),
                    (3, "AVERAGEIFS"),
                    (4, "MINIFS"),
                    (5, "MAXIFS"),
                ] {
                    let mut args = vec![data.clone(), q.clone(), data.clone(), q2.clone()];
                    let mut ranges = vec![col(0, len), col(0, len)];
                    if function != 1 {
                        args.insert(0, amount.clone());
                        ranges.insert(0, col(1, len));
                    }
                    let key = CriteriaKey {
                        function,
                        ranges,
                        criteria: vec![p.to_owned(), "<>never".into()],
                    };
                    let mut hits = 0usize;
                    let mut total = 0.0;
                    let mut best: Option<f64> = None;
                    for i in 0..len {
                        if c1.matches(&values[i]) && c2.matches(&values[i]) {
                            if function == 1 {
                                hits += 1;
                            } else if let FValue::Number(n) = amounts_vec[i] {
                                hits += 1;
                                match function {
                                    4 => best = Some(best.map_or(n, |b| b.min(n))),
                                    5 => best = Some(best.map_or(n, |b| b.max(n))),
                                    _ => total += n,
                                }
                            }
                        }
                    }
                    let expected = MatchIndexes::finish_aggregate(function, hits, total, best);
                    assert_eq!(
                        cache.lookup(&key, &args),
                        Some(expected),
                        "{name} {p}, {len} rows"
                    );
                }
            }
        }
    }

    #[test]
    fn inequalities_match_scan_coercions_boundaries_and_exact_sum_order() {
        let data = [
            FValue::Empty,
            FValue::Bool(true),
            FValue::Error(super::super::ErrKind::Value),
            FValue::Text("abc".into()),
            FValue::Number(-0.0),
            FValue::Number(1e-17),
            FValue::Number(1.0 + f64::EPSILON),
            FValue::Number(2.5),
        ];
        let amounts: Vec<_> = (0..data.len())
            .map(|i| FValue::Number(i as f64 - 3.))
            .collect();
        for weights in [None, Some(amounts.as_slice())] {
            let sorted = Sorted::build(&data, weights).unwrap();
            for pattern in [">0", "<=0", "<>0", "<>1", "<=1", ">1", "<2.6", ">=1"] {
                let crit = CondCrit::parse_str(pattern);
                let (op, n) = crit.numeric_bounds().unwrap();
                let expected = data
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| crit.matches(v))
                    .map(|(i, _)| {
                        weights.map_or(1.0, |w| match w[i] {
                            FValue::Number(x) => x,
                            _ => 0.0,
                        })
                    })
                    .sum::<f64>();
                assert_eq!(sorted.query(op, n), FValue::number(expected), "{pattern}");
            }
        }
    }

    #[test]
    fn cond_crit_excel16_semantics_ca2_ca10_ca25() {
        // CA-2: non-finite strings stay text
        let inf_c = CondCrit::parse_str("INF");
        assert!(inf_c.matches(&FValue::Text("inf".into())));
        assert!(!inf_c.matches(&FValue::Number(10.0)));
        let ne_nan = CondCrit::parse_str("<>NaN");
        assert!(ne_nan.matches(&FValue::Number(10.0)));
        assert!(ne_nan.matches(&FValue::Text("INF".into())));
        assert!(!ne_nan.matches(&FValue::Text("NaN".into())));
        assert!(CondCrit::parse_str("1e309").matches(&FValue::Text("1e309".into())));

        // CA-2: "=" (EmptyOnly) vs "<>" (NonEmpty incl. "") vs "" (BlankOrEmptyStr)
        let eq_empty = CondCrit::parse_str("=");
        assert!(eq_empty.matches(&FValue::Empty));
        assert!(!eq_empty.matches(&FValue::Text("".into())));
        assert!(!eq_empty.matches(&FValue::Text("x".into())));

        let ne_empty = CondCrit::parse_str("<>");
        assert!(!ne_empty.matches(&FValue::Empty));
        assert!(ne_empty.matches(&FValue::Text("".into())));
        assert!(ne_empty.matches(&FValue::Text("x".into())));

        let blank_or_empty = CondCrit::parse_str("");
        assert!(blank_or_empty.matches(&FValue::Empty));
        assert!(blank_or_empty.matches(&FValue::Text("".into())));
        assert!(!blank_or_empty.matches(&FValue::Number(0.0)));

        // CA-2: blank cell criterion coerces to 0
        let blank_cell_crit = CondCrit::from_fvalue(&FValue::Empty);
        assert!(blank_cell_crit.matches(&FValue::Number(0.0)));
        assert!(blank_cell_crit.matches(&FValue::Number(-0.0)));
        assert!(!blank_cell_crit.matches(&FValue::Empty));
        assert!(!blank_cell_crit.matches(&FValue::Text("".into())));

        // CA-2: no trimming of criterion strings
        let space = CondCrit::parse_str(" ");
        assert!(space.matches(&FValue::Text(" ".into())));
        assert!(!space.matches(&FValue::Empty));
        assert!(!space.matches(&FValue::Text("".into())));
        assert!(CondCrit::parse_str("a ").matches(&FValue::Text("a ".into())));
        assert!(!CondCrit::parse_str("a ").matches(&FValue::Text("a".into())));
        assert!(!CondCrit::parse_str(" >5").matches(&FValue::Number(10.0)));

        // CA-2: typed Bool & Error criteria never match plain text
        let c_true = CondCrit::parse_str("TRUE");
        assert!(c_true.matches(&FValue::Bool(true)));
        assert!(!c_true.matches(&FValue::Text("TRUE".into())));
        let c_na = CondCrit::from_fvalue(&FValue::Error(ErrKind::Na));
        assert!(c_na.matches(&FValue::Error(ErrKind::Na)));
        assert!(!c_na.matches(&FValue::Text("#N/A".into())));

        // CA-10: exact IEEE numeric equality (no absolute f64::EPSILON)
        assert!(!CondCrit::parse_str("0").matches(&FValue::Number(1e-17)));
        assert!(CondCrit::parse_str("<>0").matches(&FValue::Number(1e-17)));
        assert!(CondCrit::parse_str("1").matches(&FValue::Number(1.0 + f64::EPSILON)));
        assert!(!CondCrit::parse_str("<>1").matches(&FValue::Number(1.0 + f64::EPSILON)));
        assert!(CondCrit::parse_str("0").matches(&FValue::Number(-0.0)));

        // P1-15: in COUNTIF/SUMIF/*IFS, wildcard mode activates ONLY when `*` or `?` is present;
        // when active, `~` escapes ANY following char and trailing `~` is dropped.
        let tilde_b = CondCrit::parse_str("a~b");
        assert!(tilde_b.matches(&FValue::Text("a~b".into())));
        assert!(!tilde_b.matches(&FValue::Text("ab".into())));
        let tilde_b_star = CondCrit::parse_str("a~b*");
        assert!(tilde_b_star.matches(&FValue::Text("ab".into())));
        assert!(tilde_b_star.matches(&FValue::Text("abxyz".into())));
        assert!(!tilde_b_star.matches(&FValue::Text("a~b".into())));
        let tilde_star = CondCrit::parse_str("a~*b");
        assert!(tilde_star.matches(&FValue::Text("a*b".into())));
        assert!(!tilde_star.matches(&FValue::Text("axxxb".into())));
        let tilde_tilde_lit = CondCrit::parse_str("a~~b");
        assert!(tilde_tilde_lit.matches(&FValue::Text("a~~b".into())));
        assert!(!tilde_tilde_lit.matches(&FValue::Text("a~b".into())));
        let tilde_tilde_star = CondCrit::parse_str("a~~b*");
        assert!(tilde_tilde_star.matches(&FValue::Text("a~b".into())));
        assert!(tilde_tilde_star.matches(&FValue::Text("a~bxyz".into())));
    }

    #[test]
    fn match_indexes_typed_batch_reuses_index_and_handles_array_broadcast() {
        use super::super::value::Array;
        struct CountingSrc {
            cols: Vec<Arc<Vec<FValue>>>,
            loads: usize,
        }
        impl CriteriaDataSource for CountingSrc {
            fn load_col(&mut self, rk: RangeKey) -> Option<Arc<Vec<FValue>>> {
                self.loads += 1;
                self.cols.get(rk.2 as usize).cloned()
            }
            fn probe_cell(&mut self, rk: RangeKey, row_offset: usize) -> Option<FValue> {
                self.cols.get(rk.2 as usize)?.get(row_offset).cloned()
            }
            fn shared_cond_col(&mut self, _rk: RangeKey) -> Option<Arc<SharedCondColumn>> {
                None
            }
        }

        let n = 300usize;
        let mut keys = Vec::with_capacity(n);
        let mut vals = Vec::with_capacity(n);
        for i in 0..n {
            keys.push(match i % 10 {
                0 => FValue::Empty,
                1 => FValue::Text("".into()),
                2 => FValue::Bool(true),
                3 => FValue::Text("TRUE".into()),
                4 => FValue::Error(ErrKind::Na),
                5 => FValue::Text("#N/A".into()),
                6 => FValue::Number(1e-17),
                7 => FValue::Number(0.0),
                8 => FValue::Text("a~b".into()),
                _ => FValue::Text(" ".into()),
            });
            vals.push(FValue::Number(10.0));
        }
        let mut src = CountingSrc {
            cols: vec![Arc::new(keys), Arc::new(vals)],
            loads: 0,
        };
        let cond_rk = (0, 0, 0, n as i64 - 1, 0);
        let val_rk = (0, 0, 1, n as i64 - 1, 1);

        // Broadcast array criterion across 10 typed values (CA-1 + CA-2 + CA-10 + CA-25)
        let crit_arr = FValue::Array(Arc::new(Array::new(
            10,
            1,
            vec![
                FValue::Text("=".into()),
                FValue::Text("<>".into()),
                FValue::Text("".into()),
                FValue::Empty,
                FValue::Bool(true),
                FValue::Error(ErrKind::Na),
                FValue::Text(" ".into()),
                FValue::Text("a~b".into()),
                FValue::Text("<>0".into()),
                FValue::Text("INF".into()),
            ],
        )));
        let (rows, cols, tuples) = broadcast_criteria_tuples(&[crit_arr]).unwrap().unwrap();
        assert_eq!((rows, cols), (10, 1));

        let mut ix = MatchIndexes::default();
        let results = ix
            .lookup_many_typed_lazy(
                0, // SUMIFS
                Some(val_rk),
                &[cond_rk],
                &tuples,
                &mut |_| None,
                &mut |_| {},
                &mut src,
            )
            .unwrap();
        let expected: [f64; 10] = [
            300.0,  // "=" -> Empty only (30 rows * 10)
            2700.0, // "<>" -> all non-Empty incl. "" (270 * 10)
            600.0,  // "" -> Empty + "" (60 * 10)
            300.0,  // blank cell -> 0.0 (30 rows * 10; excludes 1e-17!)
            300.0,  // TRUE -> Bool(true) only (30 * 10; excludes "TRUE"!)
            300.0,  // #N/A -> Error(Na) only (30 * 10; excludes "#N/A"!)
            300.0,  // " " -> space only (30 * 10)
            300.0,  // "a~b" -> literal "a~b" (30 * 10)
            2700.0, // "<>0" -> everything except 0.0 (270 * 10; includes 1e-17!)
            0.0,    // "INF" -> 0
        ];
        for (i, exp) in expected.iter().enumerate() {
            assert_eq!(results[i], FValue::number(*exp), "tuple {i}");
        }
        // Index reuse: cond column loaded AT MOST twice (once for text, once for numbers), NOT 10 times!
        assert!(src.loads <= 3, "expected O(1) column loads, got {}", src.loads);

        // Verify mismatched 2D broadcast produces #N/A-padded `None` slot (DA-4 + CA-1)
        let a = FValue::Array(Arc::new(Array::new(
            3,
            1,
            vec![FValue::Text("a".into()), FValue::Text("b".into()), FValue::Text("c".into())],
        )));
        let b = FValue::Array(Arc::new(Array::new(
            2,
            1,
            vec![FValue::Number(1.0), FValue::Number(2.0)],
        )));
        let (br, bc, btuples) = broadcast_criteria_tuples(&[a, b]).unwrap().unwrap();
        assert_eq!((br, bc), (3, 1));
        assert!(btuples[0].is_some());
        assert!(btuples[1].is_some());
        assert!(btuples[2].is_none());
    }

    #[test]
    fn typed_text_wildcard_relational_and_no_redundant_shared_put() {
        let len = 300usize;
        let mut cond_vals = Vec::with_capacity(len);
        let mut val_vals = Vec::with_capacity(len);
        for i in 0..len {
            let v = match i % 6 {
                0 => FValue::Text("6602-管理费用".into()),
                1 => FValue::Text("6601-销售费用".into()),
                2 => FValue::Text("αβΟΣ".into()), // Greek final sigma match against "*ς"
                3 => FValue::Bool(true),
                4 => FValue::Bool(false),
                _ => FValue::Text("其他科目".into()),
            };
            cond_vals.push(v);
            val_vals.push(FValue::Number(1.0));
        }

        let cond_rk: RangeKey = (0, 0, 0, (len - 1) as i64, 0);
        let val_rk: RangeKey = (0, 0, 1, (len - 1) as i64, 1);

        struct MapSrc {
            cond: Arc<Vec<FValue>>,
            val: Arc<Vec<FValue>>,
            cond_rk: RangeKey,
            val_rk: RangeKey,
        }
        impl CriteriaDataSource for MapSrc {
            fn load_col(&mut self, rk: RangeKey) -> Option<Arc<Vec<FValue>>> {
                if rk == self.cond_rk {
                    Some(Arc::clone(&self.cond))
                } else if rk == self.val_rk {
                    Some(Arc::clone(&self.val))
                } else {
                    None
                }
            }
            fn probe_cell(&mut self, rk: RangeKey, row_offset: usize) -> Option<FValue> {
                if rk == self.cond_rk {
                    self.cond.get(row_offset).cloned()
                } else if rk == self.val_rk {
                    self.val.get(row_offset).cloned()
                } else {
                    None
                }
            }
            fn shared_cond_col(&mut self, _rk: RangeKey) -> Option<Arc<SharedCondColumn>> {
                None
            }
        }

        let mut src = MapSrc {
            cond: Arc::new(cond_vals),
            val: Arc::new(val_vals),
            cond_rk,
            val_rk,
        };
        let mut ix = MatchIndexes::default();
        let mut put_calls = 0usize;

        let cases = [
            (CondCrit::from_fvalue(&FValue::Text("6602*".into())), 50.0),
            (CondCrit::from_fvalue(&FValue::Text("<>*费用*".into())), 200.0),
            (CondCrit::from_fvalue(&FValue::Text("*ς".into())), 50.0),
            (CondCrit::from_fvalue(&FValue::Text(">6602-".into())), 150.0),
            (CondCrit::from_fvalue(&FValue::Text(">FALSE".into())), 50.0),
            (CondCrit::from_fvalue(&FValue::Text("<>TRUE".into())), 250.0),
        ];

        // First pass warms typed_text; repeated warm hits must NOT call shared_col_put again.
        for (crit, expected) in &cases {
            let got = ix
                .lookup_typed_lazy(
                    0,
                    Some(val_rk),
                    &[cond_rk],
                    std::slice::from_ref(crit),
                    &mut |_| None,
                    &mut |_| put_calls += 1,
                    &mut src,
                )
                .unwrap();
            assert_eq!(got, FValue::number(*expected), "crit={crit:?}");
        }
        let puts_after_warm = put_calls;
        assert!(puts_after_warm <= 2, "expected <= 2 initial puts, got {puts_after_warm}");

        for (crit, expected) in &cases {
            let got = ix
                .lookup_typed_lazy(
                    0,
                    Some(val_rk),
                    &[cond_rk],
                    std::slice::from_ref(crit),
                    &mut |_| None,
                    &mut |_| put_calls += 1,
                    &mut src,
                )
                .unwrap();
            assert_eq!(got, FValue::number(*expected));
        }
        assert_eq!(put_calls, puts_after_warm, "warm cache hits must not re-publish to shared store");
    }

    #[test]
    fn wave3_float_block_sum_incremental_patch_and_dict_wildcard_parity() {
        use crate::{Cell, Value, Workbook};

        let mut wb = Workbook::new_blank();
        let rows = 1500u32;
        let cats = ["Alpha-01", "Beta_02", "Gamma*03", "Delta-04", "alpha-99"];
        let mut ref_sum_ge_500 = 0.0;
        let mut ref_cnt_ge_500 = 0usize;
        let mut ref_sum_range = 0.0;
        let mut ref_sum_wild_alpha = 0.0;
        let mut ref_sum_wild_lit_star = 0.0;
        let mut ref_sum_rel_gt_beta = 0.0;
        let mut ref_cancel = 0.0;

        {
            let sh = wb.sheet_mut(0);
            for r in 0..rows {
                let key = (r as f64) * 1.0;
                let amt = ((r % 97) as f64) * 0.37 + 0.01 - if r % 13 == 0 { 5.25 } else { 0.0 };
                let cat = cats[(r as usize) % cats.len()];
                // Extreme cancellation column
                let cancel_v = match r % 4 {
                    0 => 1e16,
                    1 => 0.125,
                    2 => -1e16,
                    _ => -0.25,
                };
                sh.set(r, 0, Cell { value: Value::Number(key), formula: None });
                sh.set(r, 1, Cell { value: Value::Number(amt), formula: None });
                sh.set(r, 2, Cell { value: Value::Text(cat.into()), formula: None });
                sh.set(r, 3, Cell { value: Value::Number(cancel_v), formula: None });

                if key >= 500.0 {
                    ref_sum_ge_500 += amt;
                    ref_cnt_ge_500 += 1;
                }
                if (300.0..=1199.0).contains(&key) {
                    ref_sum_range += amt;
                }
                if cat.to_ascii_lowercase().starts_with("alpha") {
                    ref_sum_wild_alpha += amt;
                }
                if cat == "Gamma*03" {
                    ref_sum_wild_lit_star += amt;
                }
                if cat.to_ascii_lowercase().as_str() > "beta_99" {
                    ref_sum_rel_gt_beta += amt;
                }
                if (256.0..=1023.0).contains(&key) {
                    ref_cancel += cancel_v;
                }
            }
            // Add multiple SUMIFS/AVERAGEIFS formulas so SharedLookup builds SortedFloat + PagedOrdered + TypedTextDict
            for i in 0..4u32 {
                let off = i;
                sh.set(off, 6, Cell { value: Value::Empty, formula: Some("=SUMIFS(B1:B1500,A1:A1500,\">=500\")".into()) });
                sh.set(off, 7, Cell { value: Value::Empty, formula: Some("=AVERAGEIFS(B1:B1500,A1:A1500,\">=500\")".into()) });
                sh.set(off, 8, Cell { value: Value::Empty, formula: Some("=SUMIFS(B1:B1500,A1:A1500,\">=300\",A1:A1500,\"<=1199\")".into()) });
                sh.set(off, 9, Cell { value: Value::Empty, formula: Some("=SUMIFS(B1:B1500,C1:C1500,\"Alpha*\")".into()) });
                sh.set(off, 10, Cell { value: Value::Empty, formula: Some("=SUMIFS(B1:B1500,C1:C1500,\"Gamma~*03\")".into()) });
                sh.set(off, 11, Cell { value: Value::Empty, formula: Some("=SUMIFS(B1:B1500,C1:C1500,\">Beta_99\")".into()) });
                sh.set(off, 12, Cell { value: Value::Empty, formula: Some("=SUMIFS(D1:D1500,A1:A1500,\">=256\",A1:A1500,\"<=1023\")".into()) });
            }
        }

        let check_num = |got: Value, expected: f64, label: &str| match got {
            Value::Number(n) => assert!(
                (n - expected).abs() <= 1e-6 * expected.abs().max(1.0),
                "{label}: got {n}, expected {expected}"
            ),
            other => panic!("{label}: expected Number({expected}), got {other:?}"),
        };

        crate::formula::recalc_all_force(&mut wb);
        let sh = wb.sheet(0);
        check_num(sh.value(3, 6), ref_sum_ge_500, "SUMIFS >=500");
        check_num(sh.value(3, 7), ref_sum_ge_500 / ref_cnt_ge_500 as f64, "AVERAGEIFS >=500");
        check_num(sh.value(3, 8), ref_sum_range, "SUMIFS 300..=1199");
        check_num(sh.value(3, 9), ref_sum_wild_alpha, "SUMIFS Alpha*");
        check_num(sh.value(3, 10), ref_sum_wild_lit_star, "SUMIFS Gamma~*03");
        check_num(sh.value(3, 11), ref_sum_rel_gt_beta, "SUMIFS >Beta_99");
        check_num(sh.value(3, 12), ref_cancel, "SUMIFS extreme cancellation");

        // Incremental mutation on value column (exercises try_patch_values_from_cond on SortedFloat & PagedOrdered)
        let deps = crate::formula::deps::Deps::build(&wb);
        let old_b600 = match wb.sheet(0).value(600, 1) {
            Value::Number(v) => v,
            other => panic!("unexpected {other:?}"),
        };
        let delta = 1234.56 - old_b600;
        wb.sheet_mut(0).set(600, 1, Cell { value: Value::Number(1234.56), formula: None });
        crate::formula::recalc_dirty(&mut wb, &deps, &[(0, 600, 1)]);
        let sh = wb.sheet(0);
        check_num(sh.value(3, 6), ref_sum_ge_500 + delta, "SUMIFS >=500 after edit");
        check_num(sh.value(3, 8), ref_sum_range + delta, "SUMIFS 300..=1199 after edit");
        // Row 600 has cat = cats[600 % 5] = "Alpha-01"
        check_num(sh.value(3, 9), ref_sum_wild_alpha + delta, "SUMIFS Alpha* after edit");
    }
}
