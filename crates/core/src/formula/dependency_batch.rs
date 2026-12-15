//! Multi-core topological formula evaluator using a persistent thread pool and
//! barrier-free atomic-indegree DAG ready queue.
//!
//! Key capabilities:
//! - Persistent worker pool (`formula::pool`): zero OS thread creation per pass/level.
//! - Barrier-free atomic-indegree scheduling with thread-local chain continuation:
//!   narrow/deep dependency chains (e.g. 20×2000) stay 100% multi-core with near-zero lock contention
//!   and never fall back to serial after 8 narrow levels.
//! - Parallel `Plan::build` prerequisite extraction with O(1) literal-sheet fast skip and
//!   Virtual Range Nodes (`O(1)` edges for ranges containing `> 64` formulas).
//! - Workload-weighted parallel threshold so heavy range/lookup/criteria batches also scale.

use super::{
    Calc, FValue, NameIndex, SharedCalcCaches, Workbook, compiled,
    deps::{self, CellKey, Rect},
    functions::EvalCtx,
    fxhash::{FxHashMap, FxHashSet, PackedCellKey},
    pool,
    scalar_batch::Batch,
};
use std::{
    cell::UnsafeCell,
    collections::{BTreeMap, HashSet},
    sync::{
        Arc, Condvar, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    },
};

const MIN_FORMULAS_FLOOR: usize = 256;
/// Smallest batch that may run in parallel when the sampled formulas are range/lookup/criteria
/// heavy (e.g. 100 wildcard `VLOOKUP`s or `SUMIFS` over 200k rows); light batches keep the
/// `MIN_FORMULAS_FLOOR` / `MIN_WEIGHTED_WORK` thresholds.
const HEAVY_FORMULAS_FLOOR: usize = 96;
const MIN_WEIGHTED_WORK: usize = 1_024;
const DIRECT_RANGE_FORMULA_CAP: usize = 64;
const WORK_CHUNK: usize = 64;
const BUILD_CHUNK: usize = 512;

type VKey = (usize, u32, u32, u32, u32);

pub(super) struct ParallelSlot(UnsafeCell<Option<FValue>>);

// Safety: each slot is written at most once by the unique worker that claims its DAG node,
// strictly before `states[idx]` transitions to `2` with `Release`. Readers only dereference
// after observing `states[idx].load(Acquire) == 2`.
unsafe impl Sync for ParallelSlot {}

impl ParallelSlot {
    #[inline]
    fn new(v: Option<FValue>) -> Self {
        Self(UnsafeCell::new(v))
    }

    #[inline]
    fn into_inner(self) -> Option<FValue> {
        self.0.into_inner()
    }
}

#[derive(Clone, Copy)]
pub(super) struct ParallelValues<'a> {
    keys: &'a [CellKey],
    states: &'a [AtomicU8],
    slots: &'a [ParallelSlot],
    sheet_ranges: &'a [(usize, usize)],
    sheet_mask: u64,
}

pub(super) struct ParallelColCursor<'a> {
    pv: ParallelValues<'a>,
    si: usize,
    col: u32,
    start: usize,
    pos: usize,
    end: usize,
}

impl<'a> ParallelColCursor<'a> {
    #[inline]
    pub(super) fn get(&mut self, row: u32) -> Option<&'a FValue> {
        if self.start >= self.end {
            return None;
        }
        let target = (self.si, row, self.col);
        let keys = self.pv.keys;
        if self.pos >= self.end {
            if target > keys[self.end - 1] {
                return None;
            }
            // Non-monotonic rewind after reaching end (e.g. incremental patch fallback restarting at page 0)
            self.pos = self.start + keys[self.start..self.end].partition_point(|k| *k < target);
        } else if keys[self.pos] > target {
            // Non-monotonic rewind inside slice: reposition cursor so subsequent ascending reads stay O(1)
            self.pos = self.start + keys[self.start..self.pos].partition_point(|k| *k < target);
        } else if keys[self.pos] < target {
            // Fast galloping advance from `self.pos` (typically 1..20 entries away in row-major order!)
            let mut step = 1usize;
            let mut hi = self.pos + 1;
            while hi < self.end && keys[hi] < target {
                self.pos = hi;
                step <<= 1;
                hi = (self.pos + step).min(self.end);
            }
            let rel = keys[self.pos..hi].partition_point(|k| *k < target);
            self.pos += rel;
        }
        if self.pos < self.end && keys[self.pos] == target {
            let idx = self.pos;
            self.pos += 1;
            self.pv.get_by_slot(idx)
        } else {
            None
        }
    }
}

impl<'a> ParallelValues<'a> {
    fn build_sheet_ranges(keys: &[CellKey], num_sheets: usize) -> Vec<(usize, usize)> {
        let mut ranges = vec![(0usize, 0usize); num_sheets];
        let mut i = 0usize;
        while i < keys.len() {
            let si = keys[i].0;
            let start = i;
            // Keys are sorted by `(si, row, col)`, so each sheet is one contiguous slice.
            let next_start = start + keys[start..].partition_point(|k| k.0 == si);
            if si < num_sheets {
                ranges[si] = (start, next_start);
            }
            i = next_start;
        }
        ranges
    }

    fn new(
        keys: &'a [CellKey],
        states: &'a [AtomicU8],
        slots: &'a [ParallelSlot],
        sheet_ranges: &'a [(usize, usize)],
    ) -> Self {
        let mut sheet_mask = 0u64;
        for (si, &(s, e)) in sheet_ranges.iter().enumerate() {
            if s < e {
                if si < 64 {
                    sheet_mask |= 1u64 << si;
                } else {
                    sheet_mask = u64::MAX;
                    break;
                }
            }
        }
        Self {
            keys,
            states,
            slots,
            sheet_ranges,
            sheet_mask,
        }
    }

    #[inline]
    pub(super) fn col_cursor(&self, si: usize, col: u32, start_row: u32) -> ParallelColCursor<'a> {
        let (s, e) = self.sheet_ranges.get(si).copied().unwrap_or((0, 0));
        let pos = if s < e {
            s + self.keys[s..e].partition_point(|k| *k < (si, start_row, col))
        } else {
            e
        };
        ParallelColCursor {
            pv: *self,
            si,
            col,
            start: s,
            pos,
            end: e,
        }
    }

    #[inline]
    pub(super) fn get(&self, key: CellKey) -> Option<&'a FValue> {
        if key.0 < 64 && (self.sheet_mask & (1u64 << key.0)) == 0 {
            return None;
        }
        let (s, e) = self
            .sheet_ranges
            .get(key.0)
            .copied()
            .unwrap_or((0, self.keys.len()));
        if s >= e {
            return None;
        }
        let rel = self.keys[s..e].binary_search(&key).ok()?;
        let idx = s + rel;
        if self.states[idx].load(Ordering::Acquire) == 2 {
            // Safety: `Release` store of 2 happens-after the sole write to `slots[idx]`.
            unsafe { (*self.slots[idx].0.get()).as_ref() }
        } else {
            None
        }
    }

    #[inline]
    pub(super) fn get_by_slot(&self, idx: usize) -> Option<&'a FValue> {
        if self.states[idx].load(Ordering::Acquire) == 2 {
            unsafe { (*self.slots[idx].0.get()).as_ref() }
        } else {
            None
        }
    }

    #[inline]
    pub(super) fn is_ready(&self, key: CellKey) -> bool {
        self.get(key).is_some()
    }
}

const DENSE_INDEX_COLS: usize = 256;

struct ColRows {
    rows: Vec<(u32, usize)>,
    /// When `Some(r0)`, `rows` is strictly contiguous over `r0..r0 + rows.len()`, enabling
    /// O(1) direct indexing for both point and range dependency lookups.
    dense_start: Option<u32>,
}

impl ColRows {
    fn finalize(rows: Vec<(u32, usize)>) -> Self {
        let dense_start = if let (Some(&(first_r, _)), Some(&(last_r, _))) =
            (rows.first(), rows.last())
            && u64::from(last_r) - u64::from(first_r) + 1 == rows.len() as u64
        {
            Some(first_r)
        } else {
            None
        };
        Self { rows, dense_start }
    }

    #[inline]
    fn get(&self, row: u32) -> Option<usize> {
        if let Some(r0) = self.dense_start {
            let off = row.checked_sub(r0)? as usize;
            return self.rows.get(off).map(|&(_, slot)| slot);
        }
        let first = self.rows.first()?.0;
        let last = self.rows.last()?.0;
        if row < first || row > last {
            return None;
        }
        let pos = self.rows.binary_search_by_key(&row, |&(r, _)| r).ok()?;
        Some(self.rows[pos].1)
    }

    #[inline]
    fn range_slice(&self, top: u32, bottom: u32) -> &[(u32, usize)] {
        if let Some(r0) = self.dense_start {
            let len = self.rows.len();
            let end_row = r0 + (len as u32) - 1;
            if bottom < r0 || top > end_row {
                return &[];
            }
            let start = top.saturating_sub(r0) as usize;
            let end = ((bottom - r0) as usize).saturating_add(1).min(len);
            return &self.rows[start..end];
        }
        if self.rows.is_empty()
            || bottom < self.rows[0].0
            || top > self.rows[self.rows.len() - 1].0
        {
            return &[];
        }
        let start = self.rows.partition_point(|(row, _)| *row < top);
        let end = start + self.rows[start..].partition_point(|(row, _)| *row <= bottom);
        &self.rows[start..end]
    }
}

struct SheetColIndex {
    cols: Vec<(u32, ColRows)>,
    dense_pos: Box<[u32; DENSE_INDEX_COLS]>,
}

impl SheetColIndex {
    #[inline]
    fn get_col(&self, col: u32) -> Option<&ColRows> {
        if (col as usize) < DENSE_INDEX_COLS {
            let idx = self.dense_pos[col as usize];
            if idx != u32::MAX {
                return Some(&self.cols[idx as usize].1);
            }
            return None;
        }
        let pos = self.cols.binary_search_by_key(&col, |&(c, _)| c).ok()?;
        Some(&self.cols[pos].1)
    }

    #[inline]
    fn range_cols(&self, left: u32, right: u32) -> &[(u32, ColRows)] {
        if self.cols.is_empty()
            || right < self.cols[0].0
            || left > self.cols[self.cols.len() - 1].0
        {
            return &[];
        }
        let start = self.cols.partition_point(|&(c, _)| c < left);
        let end = start + self.cols[start..].partition_point(|&(c, _)| c <= right);
        &self.cols[start..end]
    }
}

struct ReadOnlyFormulaIndex<'a> {
    keys: &'a [CellKey],
    values: &'a [Option<FValue>],
    /// Present (`Some`) iff sheet `si` has at least one unresolved formula.
    by_sheet: Vec<Option<SheetColIndex>>,
}

impl<'a> ReadOnlyFormulaIndex<'a> {
    fn new(wb: &Workbook, keys: &'a [CellKey], values: &'a [Option<FValue>]) -> Self {
        struct SheetColBuilder {
            dense: Vec<Vec<(u32, usize)>>,
            sparse: BTreeMap<u32, Vec<(u32, usize)>>,
        }
        let num_sheets = wb.sheets.len();
        let mut builders: Vec<Option<SheetColBuilder>> = (0..num_sheets).map(|_| None).collect();
        for (slot, &(si, row, col)) in keys.iter().enumerate() {
            if values[slot].is_none() && si < num_sheets {
                let b = builders[si].get_or_insert_with(|| SheetColBuilder {
                    dense: Vec::new(),
                    sparse: BTreeMap::new(),
                });
                if (col as usize) < DENSE_INDEX_COLS {
                    let c = col as usize;
                    if b.dense.len() <= c {
                        b.dense.resize_with(c + 1, Vec::new);
                    }
                    b.dense[c].push((row, slot));
                } else {
                    b.sparse.entry(col).or_default().push((row, slot));
                }
            }
        }
        // `keys` is sorted by `(si, row, col)`, so each column's Vec<(row, slot)> is already
        // strictly sorted by `row`, and `dense` (0..256) + `sparse` (>= 256) are sorted by `col`.
        let by_sheet = builders
            .into_iter()
            .map(|opt| {
                let b = opt?;
                let mut dense_pos = Box::new([u32::MAX; DENSE_INDEX_COLS]);
                let mut cols = Vec::with_capacity(b.dense.len() + b.sparse.len());
                for (c, rows) in b.dense.into_iter().enumerate() {
                    if !rows.is_empty() {
                        dense_pos[c] = cols.len() as u32;
                        cols.push((c as u32, ColRows::finalize(rows)));
                    }
                }
                for (c, rows) in b.sparse {
                    if !rows.is_empty() {
                        cols.push((c, ColRows::finalize(rows)));
                    }
                }
                Some(SheetColIndex { cols, dense_pos })
            })
            .collect();
        Self {
            keys,
            values,
            by_sheet,
        }
    }

    #[inline]
    fn point_slot(&self, key: CellKey) -> Option<usize> {
        let (si, row, col) = key;
        let sheet = self.by_sheet.get(si)?.as_ref()?;
        sheet.get_col(col)?.get(row)
    }

    #[inline]
    fn point_near(
        &self,
        slot_hint: usize,
        key: CellKey,
        delta_hints: &mut [isize; 2],
        out: &mut Vec<usize>,
    ) {
        if self.by_sheet.get(key.0).is_none_or(Option::is_none) {
            return;
        }
        let d0 = delta_hints[0];
        if d0 != 0 {
            let cand = slot_hint.wrapping_add_signed(d0);
            if cand < self.keys.len() && self.keys[cand] == key {
                if self.values[cand].is_none() {
                    out.push(cand);
                }
                return;
            }
        }
        let d1 = delta_hints[1];
        if d1 != 0 {
            let cand = slot_hint.wrapping_add_signed(d1);
            if cand < self.keys.len() && self.keys[cand] == key {
                delta_hints.swap(0, 1);
                if self.values[cand].is_none() {
                    out.push(cand);
                }
                return;
            }
        }
        if slot_hint > 0 && d0 != -1 && d1 != -1 && self.keys[slot_hint - 1] == key {
            if self.values[slot_hint - 1].is_none() {
                out.push(slot_hint - 1);
            }
            delta_hints[1] = delta_hints[0];
            delta_hints[0] = -1;
            return;
        }
        if slot_hint + 1 < self.keys.len()
            && d0 != 1
            && d1 != 1
            && self.keys[slot_hint + 1] == key
        {
            if self.values[slot_hint + 1].is_none() {
                out.push(slot_hint + 1);
            }
            delta_hints[1] = delta_hints[0];
            delta_hints[0] = 1;
            return;
        }
        if let Some(found) = self.point_slot(key) {
            out.push(found);
            let d = found as isize - slot_hint as isize;
            if d != 0 && d != delta_hints[0] {
                delta_hints[1] = delta_hints[0];
                delta_hints[0] = d;
            }
        }
    }

    #[inline]
    fn point(&self, key: CellKey, out: &mut Vec<usize>) {
        if let Some(slot) = self.point_slot(key) {
            out.push(slot);
        }
    }

    fn collect(
        &self,
        r: Rect,
        local_vcache: &mut FxHashMap<VKey, LocalRangeResult>,
        shared_vcache: &SharedVCache,
        direct_out: &mut Vec<usize>,
        virt_out: &mut Vec<VKey>,
    ) -> bool {
        let Some(sheet) = self.by_sheet.get(r.sheet).and_then(Option::as_ref) else {
            return true;
        };
        if r.r1 == r.r2 && r.c1 == r.c2 {
            if let (Ok(row), Ok(col)) = (u32::try_from(r.r1), u32::try_from(r.c1)) {
                self.point((r.sheet, row, col), direct_out);
            }
            return true;
        }
        let (Ok(top), Ok(bottom), Ok(left), Ok(right)) = (
            u32::try_from(r.r1.max(0)),
            u32::try_from(r.r2.max(0)),
            u32::try_from(r.c1.max(0)),
            u32::try_from(r.c2.max(0)),
        ) else {
            return false;
        };
        if top > bottom || left > right {
            return true;
        }
        let vkey = (r.sheet, top, left, bottom, right);
        if let Some(cached) = local_vcache.get(&vkey) {
            match cached {
                LocalRangeResult::Empty => {}
                LocalRangeResult::Direct(slots) => direct_out.extend_from_slice(slots),
                LocalRangeResult::Virtual(_) => virt_out.push(vkey),
            }
            return true;
        }
        if let Some(cached) = shared_vcache.get(&vkey) {
            match &cached {
                LocalRangeResult::Empty => {}
                LocalRangeResult::Direct(slots) => direct_out.extend_from_slice(slots),
                LocalRangeResult::Virtual(_) => virt_out.push(vkey),
            }
            local_vcache.insert(vkey, cached);
            return true;
        }

        let mut buf: Vec<usize> = Vec::new();
        for (_, col_rows) in sheet.range_cols(left, right) {
            for &(_, slot) in col_rows.range_slice(top, bottom) {
                buf.push(slot);
            }
        }

        if buf.is_empty() {
            shared_vcache.insert(vkey, LocalRangeResult::Empty);
            local_vcache.insert(vkey, LocalRangeResult::Empty);
            return true;
        }
        if buf.len() <= DIRECT_RANGE_FORMULA_CAP {
            direct_out.extend_from_slice(&buf);
            if buf.len() > 8 {
                let res = LocalRangeResult::Direct(Arc::new(buf));
                shared_vcache.insert(vkey, res.clone());
                local_vcache.insert(vkey, res);
            }
            return true;
        }

        buf.sort_unstable();
        buf.dedup();
        let res = LocalRangeResult::Virtual(Arc::new(buf));
        shared_vcache.insert(vkey, res.clone());
        local_vcache.insert(vkey, res);
        virt_out.push(vkey);
        true
    }
}

#[derive(Clone)]
enum LocalRangeResult {
    Empty,
    Direct(Arc<Vec<usize>>),
    Virtual(Arc<Vec<usize>>),
}

const VCACHE_SHARDS: usize = 16;

struct SharedVCache {
    shards: [RwLock<FxHashMap<VKey, LocalRangeResult>>; VCACHE_SHARDS],
}

impl Default for SharedVCache {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| RwLock::new(FxHashMap::default())),
        }
    }
}

impl SharedVCache {
    #[inline]
    fn shard_of(&self, k: &VKey) -> &RwLock<FxHashMap<VKey, LocalRangeResult>> {
        &self.shards[(super::fxhash::fx_hash_one(k) as usize) & (VCACHE_SHARDS - 1)]
    }

    #[inline]
    fn get(&self, k: &VKey) -> Option<LocalRangeResult> {
        self.shard_of(k).read().ok()?.get(k).cloned()
    }

    #[inline]
    fn insert(&self, k: VKey, v: LocalRangeResult) {
        if let Ok(mut g) = self.shard_of(&k).write() {
            g.entry(k).or_insert(v);
        }
    }
}

fn collect_lambda_names(wb: &Workbook) -> FxHashSet<String> {
    wb.names
        .iter()
        .filter(|(_, _, def)| {
            def.as_bytes()
                .windows(6)
                .any(|w| w.eq_ignore_ascii_case(b"LAMBDA"))
        })
        .map(|(name, _, _)| name.to_ascii_uppercase())
        .collect()
}

fn uses_named_lambda(node: &super::Node, lambda_names: &FxHashSet<String>) -> bool {
    use super::Node;
    match node {
        Node::Name(n) => lambda_names.contains(n),
        Node::ScopedName { name, .. } => lambda_names.contains(&name.to_ascii_uppercase()),
        Node::Func(name, args) => {
            lambda_names.contains(name.as_str())
                || args.iter().any(|v| uses_named_lambda(v, lambda_names))
        }
        Node::Implicit(v) | Node::Percent(v) | Node::Unary(_, v) => {
            uses_named_lambda(v, lambda_names)
        }
        Node::Binary(_, a, b) => {
            uses_named_lambda(a, lambda_names) || uses_named_lambda(b, lambda_names)
        }
        _ => false,
    }
}

#[inline]
fn resolve_sheet_idx(
    wb: &Workbook,
    sheet_index: Option<&super::SheetNameIndex>,
    name: Option<&str>,
    cur: usize,
) -> usize {
    match name {
        Some(n) => {
            if let Some(ix) = sheet_index {
                ix.find(n).unwrap_or(cur)
            } else {
                wb.sheets
                    .iter()
                    .position(|s| s.name.eq_ignore_ascii_case(n))
                    .unwrap_or(cur)
            }
        }
        None => cur,
    }
}

fn collect_slot_prerequisites(
    wb: &Workbook,
    sheet_index: Option<&super::SheetNameIndex>,
    name_index: Option<&NameIndex>,
    has_tables: bool,
    slot_hint: usize,
    key: CellKey,
    index: &ReadOnlyFormulaIndex<'_>,
    lambda_names: &FxHashSet<String>,
    local_vcache: &mut FxHashMap<VKey, LocalRangeResult>,
    shared_vcache: &SharedVCache,
    delta_hints: &mut [isize; 2],
    direct_slots: &mut Vec<usize>,
    virt_keys: &mut Vec<VKey>,
) -> bool {
    let (si, row, col) = key;
    let Some(formula_ref) = wb.sheet(si).formula_ref_of(row, col) else {
        return false;
    };

    // Single-lookup fast path combining projected scalar refs, named-lambda check, and
    // `TemplateRefSummary::Simple` (e.g. VLOOKUP/SUMIFS) without scanning or rendering shared formulas.
    let may_use_table_ref = has_tables && formula_ref.has_bracket();
    if !may_use_table_ref {
        enum FastPlan {
            Done,
            Reject,
            Fallback,
        }
        let fast = compiled::with_plan_ref(formula_ref, row, col, |summary, node, dr, dc, kind| {
            if kind != compiled::ScalarKind::None {
                let mut seen: [CellKey; 4] = [(0, 0, 0); 4];
                let mut seen_len = 0usize;
                compiled::visit_projected_refs(node, dr, dc, &mut |sheet_opt, r, c| {
                    let target_si = resolve_sheet_idx(wb, sheet_index, sheet_opt, si);
                    let target = (target_si, r, c);
                    if seen[..seen_len].contains(&target) {
                        return;
                    }
                    if seen_len < seen.len() {
                        seen[seen_len] = target;
                        seen_len += 1;
                    }
                    index.point_near(slot_hint, target, delta_hints, direct_slots);
                });
                return FastPlan::Done;
            }
            if !lambda_names.is_empty() && uses_named_lambda(node, lambda_names) {
                return FastPlan::Reject;
            }
            match summary {
                compiled::TemplateRefSummary::Simple { flags, spans } => {
                    if (flags & compiled::TEMPLATE_FLAG_NONDET_VOLATILE) != 0 {
                        return FastPlan::Reject;
                    }
                    let mut seen_pts: [CellKey; 4] = [(0, 0, 0); 4];
                    let mut seen_pts_len = 0usize;
                    for span in spans.iter() {
                        let (r1, c1, r2, c2) = span.resolve(dr, dc);
                        let target_si =
                            resolve_sheet_idx(wb, sheet_index, span.sheet.as_deref(), si);
                        if target_si == si
                            && r1 <= i64::from(row)
                            && i64::from(row) <= r2
                            && c1 <= i64::from(col)
                            && i64::from(col) <= c2
                        {
                            return FastPlan::Reject;
                        }
                        if r1 == r2 && c1 == c2 {
                            if let (Ok(r), Ok(c)) = (u32::try_from(r1), u32::try_from(c1)) {
                                let target = (target_si, r, c);
                                if !seen_pts[..seen_pts_len].contains(&target) {
                                    if seen_pts_len < seen_pts.len() {
                                        seen_pts[seen_pts_len] = target;
                                        seen_pts_len += 1;
                                    }
                                    index.point_near(slot_hint, target, delta_hints, direct_slots);
                                }
                            }
                            continue;
                        }
                        let area = Rect {
                            sheet: target_si,
                            r1,
                            c1,
                            r2,
                            c2,
                        };
                        if !index.collect(area, local_vcache, shared_vcache, direct_slots, virt_keys)
                        {
                            return FastPlan::Reject;
                        }
                    }
                    FastPlan::Done
                }
                compiled::TemplateRefSummary::Complex => FastPlan::Fallback,
            }
        });
        match fast {
            Ok(FastPlan::Done) | Err(_) => {
                if direct_slots.len() > 1 {
                    direct_slots.sort_unstable();
                    direct_slots.dedup();
                }
                if virt_keys.len() > 1 {
                    virt_keys.sort_unstable();
                    virt_keys.dedup();
                }
                return true;
            }
            Ok(FastPlan::Reject) => return false,
            Ok(FastPlan::Fallback) => {}
        }
    } else if !lambda_names.is_empty()
        && compiled::with_shifted_ref(formula_ref, row, col, |node, _, _| {
            uses_named_lambda(node, lambda_names)
        })
        .unwrap_or(true)
    {
        return false;
    }

    let mut areas_ok = true;
    let inputs_ok = deps::visit_parallel_inputs_ref(
        wb,
        sheet_index,
        name_index,
        may_use_table_ref,
        key,
        formula_ref,
        |area| {
            if areas_ok {
                if area.sheet == si
                    && area.r1 <= i64::from(row)
                    && i64::from(row) <= area.r2
                    && area.c1 <= i64::from(col)
                    && i64::from(col) <= area.c2
                {
                    areas_ok = false;
                    return;
                }
                if !index.collect(area, local_vcache, shared_vcache, direct_slots, virt_keys) {
                    areas_ok = false;
                }
            }
        },
    );
    if !inputs_ok || !areas_ok {
        return false;
    }
    if direct_slots.len() > 1 {
        direct_slots.sort_unstable();
        direct_slots.dedup();
    }
    if virt_keys.len() > 1 {
        virt_keys.sort_unstable();
        virt_keys.dedup();
    }
    true
}

struct Edges {
    offsets: Vec<usize>,
    slots: Vec<usize>,
}

impl Edges {
    #[inline]
    fn get(&self, slot: usize) -> &[usize] {
        &self.slots[self.offsets[slot]..self.offsets[slot + 1]]
    }
}

struct Plan {
    inputs: Edges,
    consumers: Edges,
    waiting: Vec<AtomicUsize>,
    ready: Vec<usize>,
}

struct ChunkBuildOut {
    start: usize,
    eligible: Vec<bool>,
    direct_offsets: Vec<usize>,
    direct_slots: Vec<usize>,
    virt_offsets: Vec<usize>,
    virt_keys: Vec<VKey>,
}

impl Plan {
    fn build(
        wb: &Workbook,
        keys: &[CellKey],
        values: &[Option<FValue>],
        workers: usize,
        cancel: Option<&AtomicBool>,
    ) -> Option<Self> {
        let index = ReadOnlyFormulaIndex::new(wb, keys, values);
        let lambda_names = collect_lambda_names(wb);
        let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
        let sheet_index = super::SheetNameIndex::build_if_needed(wb);
        let sheet_ix_ref = sheet_index.as_ref();
        let name_index = NameIndex::build_if_needed(wb);
        let name_ix_ref = name_index.as_ref();

        let n_real = keys.len();
        let edge_limit = (n_real.saturating_mul(24)).clamp(16_384, 8_388_608);
        let build_workers = if n_real >= 2_048 {
            workers.min(n_real.div_ceil(BUILD_CHUNK)).min(16)
        } else {
            1
        };

        let num_chunks = n_real.div_ceil(BUILD_CHUNK);
        let aborted = AtomicBool::new(false);
        let shared_vcache = SharedVCache::default();
        let chunk_results: Vec<Mutex<Option<ChunkBuildOut>>> =
            (0..num_chunks).map(|_| Mutex::new(None)).collect();

        if build_workers <= 1 {
            let mut local_vcache: FxHashMap<VKey, LocalRangeResult> = FxHashMap::default();
            let mut eligible = vec![false; n_real];
            let mut direct_offsets = Vec::with_capacity(n_real + 1);
            let mut direct_slots = Vec::new();
            let mut virt_offsets = Vec::with_capacity(n_real + 1);
            let mut virt_keys = Vec::new();
            let mut d_scratch = Vec::new();
            let mut v_scratch = Vec::new();
            let mut delta_hints = [0isize; 2];
            for (slot, &key) in keys.iter().enumerate() {
                if slot % 256 == 0 && cancelled(cancel) {
                    return None;
                }
                direct_offsets.push(direct_slots.len());
                virt_offsets.push(virt_keys.len());
                if values[slot].is_some() {
                    continue;
                }
                d_scratch.clear();
                v_scratch.clear();
                if !collect_slot_prerequisites(
                    wb,
                    sheet_ix_ref,
                    name_ix_ref,
                    has_tables,
                    slot,
                    key,
                    &index,
                    &lambda_names,
                    &mut local_vcache,
                    &shared_vcache,
                    &mut delta_hints,
                    &mut d_scratch,
                    &mut v_scratch,
                ) {
                    continue;
                }
                if direct_slots.len() + d_scratch.len() + virt_keys.len() + v_scratch.len()
                    > edge_limit
                {
                    return None;
                }
                eligible[slot] = true;
                direct_slots.extend_from_slice(&d_scratch);
                virt_keys.extend_from_slice(&v_scratch);
            }
            direct_offsets.push(direct_slots.len());
            virt_offsets.push(virt_keys.len());
            *chunk_results[0].lock().unwrap() = Some(ChunkBuildOut {
                start: 0,
                eligible,
                direct_offsets,
                direct_slots,
                virt_offsets,
                virt_keys,
            });
        } else {
            let next_chunk = AtomicUsize::new(0);
            let total_edges = AtomicUsize::new(0);
            let shared_vcache_ref = &shared_vcache;
            pool::run_parallel(build_workers, |_| {
                let mut local_vcache: FxHashMap<VKey, LocalRangeResult> = FxHashMap::default();
                let mut d_scratch = Vec::new();
                let mut v_scratch = Vec::new();
                let mut delta_hints = [0isize; 2];
                loop {
                    if aborted.load(Ordering::Relaxed) || cancelled(cancel) {
                        aborted.store(true, Ordering::Relaxed);
                        return;
                    }
                    let ci = next_chunk.fetch_add(1, Ordering::Relaxed);
                    if ci >= num_chunks {
                        break;
                    }
                    let start = ci * BUILD_CHUNK;
                    let end = (start + BUILD_CHUNK).min(n_real);
                    let len = end - start;
                    let mut eligible = vec![false; len];
                    let mut direct_offsets = Vec::with_capacity(len + 1);
                    let mut direct_slots = Vec::new();
                    let mut virt_offsets = Vec::with_capacity(len + 1);
                    let mut virt_keys = Vec::new();
                    for local_i in 0..len {
                        let slot = start + local_i;
                        if local_i % 128 == 0 && (aborted.load(Ordering::Relaxed) || cancelled(cancel)) {
                            aborted.store(true, Ordering::Relaxed);
                            return;
                        }
                        direct_offsets.push(direct_slots.len());
                        virt_offsets.push(virt_keys.len());
                        if values[slot].is_some() {
                            continue;
                        }
                        d_scratch.clear();
                        v_scratch.clear();
                        if !collect_slot_prerequisites(
                            wb,
                            sheet_ix_ref,
                            name_ix_ref,
                            has_tables,
                            slot,
                            keys[slot],
                            &index,
                            &lambda_names,
                            &mut local_vcache,
                            shared_vcache_ref,
                            &mut delta_hints,
                            &mut d_scratch,
                            &mut v_scratch,
                        ) {
                            continue;
                        }
                        eligible[local_i] = true;
                        direct_slots.extend_from_slice(&d_scratch);
                        virt_keys.extend_from_slice(&v_scratch);
                    }
                    direct_offsets.push(direct_slots.len());
                    virt_offsets.push(virt_keys.len());
                    let added = direct_slots.len() + virt_keys.len();
                    if total_edges.fetch_add(added, Ordering::Relaxed) + added > edge_limit {
                        aborted.store(true, Ordering::Relaxed);
                        return;
                    }
                    *chunk_results[ci].lock().unwrap() = Some(ChunkBuildOut {
                        start,
                        eligible,
                        direct_offsets,
                        direct_slots,
                        virt_offsets,
                        virt_keys,
                    });
                }
            });
        }

        if aborted.load(Ordering::Relaxed) || cancelled(cancel) {
            return None;
        }

        // Assemble global virtual range map and flat CSR inputs directly from `shared_vcache`
        // (zero per-chunk `Vec<usize>` cloning!) and enforce `edge_limit` on cumulative virtual edges.
        let chunks: Vec<ChunkBuildOut> = chunk_results
            .into_iter()
            .filter_map(|m| m.into_inner().unwrap())
            .collect();

        let mut global_virt_map: FxHashMap<VKey, usize> = FxHashMap::default();
        let mut virtual_defs: Vec<Arc<Vec<usize>>> = Vec::new();
        let mut total_input_slots = 0usize;
        let mut total_virtual_edges = 0usize;
        for ch in &chunks {
            total_input_slots += ch.direct_slots.len() + ch.virt_keys.len();
            if total_input_slots.saturating_add(total_virtual_edges) > edge_limit {
                return None;
            }
            for &vk in &ch.virt_keys {
                if !global_virt_map.contains_key(&vk)
                    && let Some(LocalRangeResult::Virtual(members)) = shared_vcache.get(&vk)
                {
                    total_virtual_edges = total_virtual_edges.saturating_add(members.len());
                    if total_input_slots.saturating_add(total_virtual_edges) > edge_limit {
                        return None;
                    }
                    let v_slot = n_real + virtual_defs.len();
                    global_virt_map.insert(vk, v_slot);
                    virtual_defs.push(members);
                }
            }
        }
        if total_input_slots.saturating_add(total_virtual_edges) > edge_limit {
            return None;
        }

        let mut eligible = vec![false; n_real];
        let mut inputs = Edges {
            offsets: Vec::with_capacity(n_real + 1),
            slots: Vec::with_capacity(total_input_slots),
        };
        for ch in &chunks {
            let len = ch.eligible.len();
            for local_i in 0..len {
                let slot = ch.start + local_i;
                inputs.offsets.push(inputs.slots.len());
                if !ch.eligible[local_i] {
                    continue;
                }
                eligible[slot] = true;
                let ds = &ch.direct_slots[ch.direct_offsets[local_i]..ch.direct_offsets[local_i + 1]];
                let vs = &ch.virt_keys[ch.virt_offsets[local_i]..ch.virt_offsets[local_i + 1]];
                inputs.slots.extend_from_slice(ds);
                for vk in vs {
                    if let Some(&v_slot) = global_virt_map.get(vk) {
                        inputs.slots.push(v_slot);
                    }
                }
            }
        }
        inputs.offsets.push(inputs.slots.len());

        let total_nodes = n_real + virtual_defs.len();
        let mut counts = vec![0usize; total_nodes + 1];
        let mut waiting_raw = vec![0usize; total_nodes];
        let mut ready = Vec::new();

        for slot in 0..n_real {
            if !eligible[slot] {
                continue;
            }
            let deps_slice = inputs.get(slot);
            for &dep in deps_slice {
                counts[dep + 1] += 1;
                waiting_raw[slot] += 1;
            }
            if waiting_raw[slot] == 0 {
                ready.push(slot);
            }
        }
        for (v_idx, members) in virtual_defs.iter().enumerate() {
            let v_node = n_real + v_idx;
            for &real_dep in members.iter() {
                counts[real_dep + 1] += 1;
                waiting_raw[v_node] += 1;
            }
        }

        for i in 1..counts.len() {
            counts[i] += counts[i - 1];
        }
        let mut write = counts[..total_nodes].to_vec();
        let mut consumers = Edges {
            slots: vec![0; counts[total_nodes]],
            offsets: counts,
        };

        for slot in 0..n_real {
            if slot % 1024 == 0 && cancelled(cancel) {
                return None;
            }
            if !eligible[slot] {
                continue;
            }
            for &dep in inputs.get(slot) {
                consumers.slots[write[dep]] = slot;
                write[dep] += 1;
            }
        }
        for (v_idx, members) in virtual_defs.iter().enumerate() {
            let v_node = n_real + v_idx;
            for &real_dep in members.iter() {
                consumers.slots[write[real_dep]] = v_node;
                write[real_dep] += 1;
            }
        }

        let waiting = waiting_raw.into_iter().map(AtomicUsize::new).collect();
        Some(Self {
            inputs,
            consumers,
            waiting,
            ready,
        })
    }
}

#[inline]
fn cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// Estimate calculation workload across a sample of formulas so heavy range/criteria/lookup
/// batches (e.g. 500 `SUMIFS` on 200k rows) parallelize without hurting tiny scalar edits.
fn estimate_workload(wb: &Workbook, keys: &[CellKey], pending: usize) -> usize {
    if pending < HEAVY_FORMULAS_FLOOR {
        return 0;
    }
    if pending >= MIN_WEIGHTED_WORK {
        return pending;
    }
    let samples = keys.len().min(16);
    let stride = (keys.len() / samples).max(1);
    let mut weight_sum = 0usize;
    for i in 0..samples {
        let (si, r, c) = keys[(i * stride) % keys.len()];
        let heavy = wb
            .sheet(si)
            .formula_ref_of(r, c)
            .is_some_and(|fr| {
                let raw: &str = match fr {
                    crate::store::FormulaRef::Arc(a) => a.as_ref(),
                    crate::store::FormulaRef::Shared { template, .. } => template.master_arc().as_ref(),
                };
                let b = raw.as_bytes();
                b.contains(&b':')
                    || b.windows(5).any(|w| {
                        w.eq_ignore_ascii_case(b"SUMIF")
                            || w.eq_ignore_ascii_case(b"COUNT")
                            || w.eq_ignore_ascii_case(b"LOOKU")
                            || w.eq_ignore_ascii_case(b"MATCH")
                            || w.eq_ignore_ascii_case(b"AVERA")
                            || w.eq_ignore_ascii_case(b"MINIF")
                            || w.eq_ignore_ascii_case(b"MAXIF")
                            || w.eq_ignore_ascii_case(b"FILTE")
                            || w.eq_ignore_ascii_case(b"MMULT")
                    })
            });
        weight_sum += if heavy { 16 } else { 1 };
    }
    if pending < MIN_FORMULAS_FLOOR && weight_sum < samples * 16 {
        // Below the general floor only an all-heavy sample justifies waking the pool.
        return 0;
    }
    pending.saturating_mul(weight_sum) / samples
}

/// Ultra-fast zero-DAG-allocation streaming evaluator for width-1 sequential scalar chains
/// (e.g. `chain 1M` `A2=A1+1` or running balances `B2=B1+A2`). When strided sampling proves
/// `keys[s]` directly depends on `keys[s - 1]` (parallelism width == 1), building a 110 MB
/// multi-core CSR `Plan` + waking 15 idle worker threads is pure overhead.
pub(super) fn try_eval_tight_forward_chain(
    wb: &Workbook,
    keys: &[CellKey],
    is_dirty_subset: bool,
    cancel: Option<&AtomicBool>,
    done: Option<&AtomicUsize>,
) -> Option<Batch> {
    if keys.len() < 256 || cancelled(cancel) {
        return None;
    }
    let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
    const SAMPLES: usize = 16;
    let span = keys.len() - 1;
    let stride = (span / SAMPLES).max(1);
    let mut hits_prev = 0usize;
    for i in 0..SAMPLES {
        let slot = 1 + ((i * stride + i * 13) % span);
        let key = keys[slot];
        let prev = keys[slot - 1];
        if key.0 != prev.0 {
            continue;
        }
        let Some(f_ref) = wb.sheets[key.0].formula_ref_of(key.1, key.2) else {
            return None;
        };
        if has_tables && f_ref.has_bracket() {
            return None;
        }
        let mut saw_prev = false;
        let mut all_backward = true;
        let ok = compiled::with_eval_ref(f_ref, key.1, key.2, |node, dr, dc, kind| {
            if kind != compiled::ScalarKind::SameSheet {
                return false;
            }
            compiled::visit_projected_refs(node, dr, dc, &mut |_, rr, cc| {
                let target = (key.0, rr, cc);
                if target == prev {
                    saw_prev = true;
                }
                if target >= key {
                    all_backward = false;
                }
            });
            true
        })
        .unwrap_or(false);
        if !ok || !all_backward {
            return None;
        }
        if saw_prev {
            hits_prev += 1;
        }
    }
    if hits_prev + 1 < SAMPLES {
        return None;
    }

    let n = keys.len();
    let out = super::functions::with_date_system(wb.date_system, || {
        let mut out: Vec<(usize, u32, u32, FValue)> = Vec::with_capacity(n);
        for slot in 0..n {
            if slot & 4095 == 0 {
                if cancelled(cancel) {
                    return None;
                }
                if let Some(d) = done {
                    d.store(slot, Ordering::Relaxed);
                }
            }
            let (si, r, c) = keys[slot];
            let f_ref = wb.sheets[si].formula_ref_of(r, c)?;
            if has_tables && f_ref.has_bracket() {
                return None;
            }
            let val = compiled::with_eval_ref(f_ref, r, c, |node, dr, dc, kind| match kind {
                compiled::ScalarKind::SameSheet => {
                    compiled::eval_projected_scalar(node, dr, dc, &mut |_, rr, cc| {
                        if slot > 0 {
                            let prev = &out[slot - 1];
                            if (prev.0, prev.1, prev.2) == (si, rr, cc) {
                                return Some(prev.3.clone());
                            }
                        }
                        match wb.sheets[si].get_view(rr, cc) {
                            None => Some(FValue::Empty),
                            Some(crate::store::CellView::Number(num)) => Some(FValue::Number(num)),
                            Some(crate::store::CellView::Value(v)) => Some(super::to_fvalue(v)),
                            Some(crate::store::CellView::Cell(cell)) => {
                                if cell.formula.is_none() {
                                    return Some(super::to_fvalue(&cell.value));
                                }
                                let target = (si, rr, cc);
                                if target < (si, r, c) {
                                    if let Ok(dep_slot) = keys[..slot].binary_search(&target) {
                                        return Some(out[dep_slot].3.clone());
                                    }
                                } else if keys[slot..].binary_search(&target).is_ok() {
                                    return None;
                                }
                                if is_dirty_subset && !super::callable_cache_candidate(&cell.value) {
                                    Some(super::to_fvalue(&cell.value))
                                } else {
                                    None
                                }
                            }
                            Some(crate::store::CellView::Shared { value, .. }) => {
                                let target = (si, rr, cc);
                                if target < (si, r, c) {
                                    if let Ok(dep_slot) = keys[..slot].binary_search(&target) {
                                        return Some(out[dep_slot].3.clone());
                                    }
                                } else if keys[slot..].binary_search(&target).is_ok() {
                                    return None;
                                }
                                if is_dirty_subset {
                                    let v = value.to_cow();
                                    if !super::callable_cache_candidate(v.as_ref()) {
                                        return Some(super::to_fvalue(v.as_ref()));
                                    }
                                }
                                None
                            }
                        }
                    })
                }
                _ => None,
            })
            .ok()
            .flatten()
            .filter(|v| !matches!(v, FValue::Array(_) | FValue::Lambda(_)))?;
            let val = match val {
                // Formula-cell boundary: materialize Empty as 0.0 (DA-9 / P1-2)
                FValue::Empty => FValue::Number(0.0),
                other => other,
            };
            out.push((si, r, c, val));
        }
        Some(out)
    })?;
    if let Some(d) = done {
        d.store(n, Ordering::Relaxed);
    }
    Some(Batch {
        values: out,
        pending: Vec::new(),
    })
}

pub(super) fn evaluate<'a>(
    wb: &'a Workbook,
    keys: &[CellKey],
    initial: Option<Batch>,
    scope: Option<&'a HashSet<CellKey>>,
    shared: &'a SharedCalcCaches,
    ctx: EvalCtx,
    cancel: Option<&AtomicBool>,
    done: Option<&AtomicUsize>,
) -> Option<Batch> {
    if initial.is_none()
        && let Some(chain_batch) =
            try_eval_tight_forward_chain(wb, keys, scope.is_some(), cancel, done)
    {
        return Some(chain_batch);
    }
    let workers = pool::max_workers();
    evaluate_with_workers(wb, keys, initial, scope, Some(shared), ctx, cancel, done, workers)
}

pub(super) fn dirty<'a>(
    wb: &'a Workbook,
    keys: &[CellKey],
    scope: &'a HashSet<CellKey>,
    shared: &'a SharedCalcCaches,
    ctx: EvalCtx,
    cancel: Option<&AtomicBool>,
) -> Option<Batch> {
    let workers = pool::max_workers();
    evaluate_with_workers(wb, keys, None, Some(scope), Some(shared), ctx, cancel, None, workers)
}

struct DagQueue {
    /// Virtual-range-unlocked consumers (e.g. SUMPRODUCT / SUMIFS / VLOOKUP waves):
    /// popped with small chunks (`clamp(1, 8)`) ahead of cheap scalar work so a single
    /// worker draining a large `ready` stack never swallows an entire heavy range wave.
    heavy: Vec<usize>,
    ready: Vec<usize>,
    active: usize,
}

/// Cheap O(1) 32-sample pre-screen for dirty batches: avoids spending 3+ ms building
/// a parallel CSR plan when almost every dirty cell is unschedulable or self-looping
/// (e.g. `VLOOKUP(B16529, B:C, 2, FALSE)` placed inside column `C`).
fn dirty_batch_has_parallel_work(wb: &Workbook, keys: &[CellKey]) -> bool {
    if keys.len() < 64 {
        return true;
    }
    let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
    let sheet_index = super::SheetNameIndex::build_if_needed(wb);
    let sheet_ix_ref = sheet_index.as_ref();
    let name_index = NameIndex::build_if_needed(wb);
    let name_ix_ref = name_index.as_ref();
    let step = (keys.len() / 32).max(1);
    let mut schedulable = 0usize;
    let mut idx = 0usize;
    let mut sampled = 0usize;
    while idx < keys.len() && sampled < 32 {
        let key = keys[idx];
        let (si, row, col) = key;
        if let Some(formula_ref) = wb.sheets.get(si).and_then(|s| s.formula_ref_of(row, col)) {
            let may_use_table_ref = has_tables && formula_ref.has_bracket();
            let mut self_loop = false;
            let ok = deps::visit_parallel_inputs_ref(
                wb,
                sheet_ix_ref,
                name_ix_ref,
                may_use_table_ref,
                key,
                formula_ref,
                |area| {
                    if !self_loop
                        && area.sheet == si
                        && area.r1 <= i64::from(row)
                        && i64::from(row) <= area.r2
                        && area.c1 <= i64::from(col)
                        && i64::from(col) <= area.c2
                    {
                        self_loop = true;
                    }
                },
            );
            if ok && !self_loop {
                schedulable += 1;
                if schedulable >= 2 {
                    return true;
                }
            }
        }
        sampled += 1;
        idx += step;
    }
    false
}

fn evaluate_with_workers<'a>(
    wb: &'a Workbook,
    keys: &[CellKey],
    initial: Option<Batch>,
    scope: Option<&'a HashSet<CellKey>>,
    shared: Option<&'a SharedCalcCaches>,
    ctx: EvalCtx,
    cancel: Option<&AtomicBool>,
    done: Option<&AtomicUsize>,
    workers: usize,
) -> Option<Batch> {
    let pending = initial.as_ref().map_or(keys.len(), |b| b.pending.len());
    if workers < 2 || cancelled(cancel) || estimate_workload(wb, keys, pending) < MIN_WEIGHTED_WORK {
        return initial;
    }
    // The 32-sample pre-screen costs O(1) regardless of batch size, while a large unschedulable
    // batch would otherwise build (and then discard) a CSR plan with millions of edges.
    if initial.is_none() && !dirty_batch_has_parallel_work(wb, keys) {
        return initial;
    }
    let owned_shared;
    let shared_ref = match shared {
        Some(s) => s,
        None => {
            owned_shared = SharedCalcCaches::default();
            &owned_shared
        }
    };

    let n_real = keys.len();
    let mut init_values: Vec<Option<FValue>> = vec![None; n_real];
    if let Some(batch) = &initial {
        let mut unresolved = batch.pending.iter().copied().peekable();
        for (i, (_, _, _, value)) in batch.values.iter().enumerate() {
            if unresolved.next_if_eq(&i).is_none() {
                init_values[i] = Some(match value {
                    FValue::Empty => FValue::Number(0.0),
                    other => other.clone(),
                });
            }
        }
    }

    let Some(plan) = Plan::build(wb, keys, &init_values, workers, cancel) else {
        return initial;
    };
    if plan.ready.is_empty() || cancelled(cancel) {
        return initial;
    }

    let states: Vec<AtomicU8> = init_values
        .iter()
        .map(|v| AtomicU8::new(if v.is_some() { 2 } else { 0 }))
        .collect();
    let slots: Vec<ParallelSlot> = init_values.into_iter().map(ParallelSlot::new).collect();
    let sheet_ranges = ParallelValues::build_sheet_ranges(keys, wb.sheets.len());
    let pvals = ParallelValues::new(keys, &states, &slots, &sheet_ranges);

    let initial_completed = n_real - pending;
    let completed_total = AtomicUsize::new(initial_completed);
    let waiting_workers = AtomicUsize::new(0);
    let queue_mu = Mutex::new(DagQueue {
        heavy: Vec::new(),
        ready: plan.ready,
        active: 0,
    });
    let queue_cv = Condvar::new();

    // Limit thread count sensibly for smaller batches while still allowing full parallelism on chains
    let effective_workers = workers.min(pending.max(1));

    // Pre-build a shared FxHashSet<PackedCellKey> for scope if scope is present
    let fast_scope = scope.map(super::FastScope::from_std);
    let fast_scope_ref = fast_scope.as_ref();
    let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
    let sheet_ix_owned = shared_ref.sheet_index_for(wb);
    let sheet_ix = sheet_ix_owned.as_deref();

    pool::run_parallel(effective_workers, |_| {
        super::functions::with_date_system(ctx.date_system, || {
        let mut calc = Calc::new_worker(wb, ctx, scope, Some(shared_ref));
        calc.fast_scope = fast_scope_ref;
        calc.cancel = cancel;
        calc.scheduling = true;
        calc.parallel_values = Some(pvals);
        let mut text_interner =
            crate::cell_text::LocalTextInterner::new_formula(&shared_ref.text_interner);

        let mut local_work: Vec<usize> = Vec::with_capacity(WORK_CHUNK);
        let mut newly_ready: Vec<usize> = Vec::new();
        let mut newly_heavy: Vec<usize> = Vec::new();
        let mut is_active = false;
        let mut local_done = 0usize;

        loop {
            let slot = if let Some(s) = local_work.pop() {
                s
            } else {
                if local_done > 0 {
                    let prev = completed_total.fetch_add(local_done, Ordering::Relaxed);
                    if let Some(d) = done {
                        d.store(prev + local_done, Ordering::Relaxed);
                    }
                    local_done = 0;
                }
                let mut q = queue_mu.lock().unwrap();
                if is_active {
                    q.active -= 1;
                }
                loop {
                    if cancelled(cancel) {
                        queue_cv.notify_all();
                        return;
                    }
                    if !q.heavy.is_empty() {
                        let take = (q.heavy.len() / effective_workers).clamp(1, 8);
                        let split = q.heavy.len() - take;
                        local_work.extend(q.heavy.drain(split..));
                        q.active += 1;
                        is_active = true;
                        break;
                    }
                    if !q.ready.is_empty() {
                        let take = (q.ready.len() / effective_workers).clamp(1, WORK_CHUNK);
                        let split = q.ready.len() - take;
                        local_work.extend(q.ready.drain(split..));
                        q.active += 1;
                        is_active = true;
                        break;
                    }
                    if q.active == 0 {
                        queue_cv.notify_all();
                        return;
                    }
                    waiting_workers.fetch_add(1, Ordering::Relaxed);
                    q = queue_cv.wait(q).unwrap();
                    waiting_workers.fetch_sub(1, Ordering::Relaxed);
                }
                local_work.pop().unwrap()
            };

            if cancelled(cancel) {
                let mut q = queue_mu.lock().unwrap();
                if is_active {
                    q.active -= 1;
                }
                queue_cv.notify_all();
                return;
            }

            let (si, r, c) = keys[slot];
            let inputs = plan.inputs.get(slot);

            // Fast zero-overhead direct scalar path (arithmetic, IF, IFERROR, IFNA):
            // reads prerequisites directly from `plan.inputs` via `pvals.get_by_slot` without
            // touching `Calc::memo`, `Calc::visiting`, or `pvals.binary_search`.
            let fast_val = if let Some(f_ref) = wb.sheets[si].formula_ref_of(r, c)
                && (!has_tables || !f_ref.has_bracket())
            {
                compiled::try_eval_scalar_ref(f_ref, r, c, |node, dr, dc, kind| match kind {
                    compiled::ScalarKind::SameSheet => {
                        compiled::eval_projected_scalar(node, dr, dc, &mut |_, rr, cc| {
                            for &in_slot in inputs {
                                if in_slot < n_real && keys[in_slot] == (si, rr, cc) {
                                    return pvals.get_by_slot(in_slot).cloned();
                                }
                            }
                            match wb.sheets[si].get_view(rr, cc) {
                                None => Some(FValue::Empty),
                                Some(crate::store::CellView::Number(n)) => Some(FValue::Number(n)),
                                Some(crate::store::CellView::Value(v)) => Some(super::to_fvalue(v)),
                                Some(crate::store::CellView::Cell(c2)) if c2.formula.is_none() => {
                                    Some(super::to_fvalue(&c2.value))
                                }
                                Some(crate::store::CellView::Cell(c2))
                                    if fast_scope_ref.is_some_and(|fs| !fs.contains((si, rr, cc)))
                                        && !super::callable_cache_candidate(&c2.value) =>
                                {
                                    Some(super::to_fvalue(&c2.value))
                                }
                                Some(crate::store::CellView::Shared { value, .. })
                                    if fast_scope_ref.is_some_and(|fs| !fs.contains((si, rr, cc))) =>
                                {
                                    let v = value.to_cow();
                                    if !super::callable_cache_candidate(v.as_ref()) {
                                        Some(super::to_fvalue(v.as_ref()))
                                    } else {
                                        pvals.get((si, rr, cc)).cloned()
                                    }
                                }
                                Some(_) => pvals.get((si, rr, cc)).cloned(),
                            }
                        })
                    }
                    compiled::ScalarKind::CrossSheet => {
                        compiled::eval_projected_scalar(node, dr, dc, &mut |sh_opt, rr, cc| {
                            let target_si = match sh_opt {
                                Some(name) => match sheet_ix {
                                    Some(ix) => ix.find(name)?,
                                    None => wb
                                        .sheets
                                        .iter()
                                        .position(|s| s.name.eq_ignore_ascii_case(name))?,
                                },
                                None => si,
                            };
                            for &in_slot in inputs {
                                if in_slot < n_real && keys[in_slot] == (target_si, rr, cc) {
                                    return pvals.get_by_slot(in_slot).cloned();
                                }
                            }
                            match wb.sheets[target_si].get_view(rr, cc) {
                                None => Some(FValue::Empty),
                                Some(crate::store::CellView::Number(n)) => Some(FValue::Number(n)),
                                Some(crate::store::CellView::Value(v)) => Some(super::to_fvalue(v)),
                                Some(crate::store::CellView::Cell(c2)) if c2.formula.is_none() => {
                                    Some(super::to_fvalue(&c2.value))
                                }
                                Some(crate::store::CellView::Cell(c2))
                                    if fast_scope_ref
                                        .is_some_and(|fs| !fs.contains((target_si, rr, cc)))
                                        && !super::callable_cache_candidate(&c2.value) =>
                                {
                                    Some(super::to_fvalue(&c2.value))
                                }
                                Some(crate::store::CellView::Shared { value, .. })
                                    if fast_scope_ref
                                        .is_some_and(|fs| !fs.contains((target_si, rr, cc))) =>
                                {
                                    let v = value.to_cow();
                                    if !super::callable_cache_candidate(v.as_ref()) {
                                        Some(super::to_fvalue(v.as_ref()))
                                    } else {
                                        pvals.get((target_si, rr, cc)).cloned()
                                    }
                                }
                                Some(_) => pvals.get((target_si, rr, cc)).cloned(),
                            }
                        })
                    }
                    compiled::ScalarKind::None => None,
                })
                .filter(|v| !matches!(v, FValue::Array(_) | FValue::Lambda(_)))
            } else {
                None
            };

            let v = if let Some(v) = fast_val {
                v
            } else {
                // Seed direct inputs into worker's FxHash memo if not already cached locally
                for &input in inputs {
                    if input < n_real {
                        let in_key = keys[input];
                        if !calc.has_memo(in_key)
                            && let Some(fv) = pvals.get_by_slot(input)
                        {
                            calc.insert_memo(in_key, fv.clone());
                        }
                    }
                }
                let v = calc.cell_value_inner(si, r, c, true);
                if calc.requested.is_some() || matches!(v, FValue::Array(_) | FValue::Lambda(_)) {
                    calc.reset_partial((si, r, c));
                    continue;
                }
                v
            };

            let v = match v {
                // Formula-cell boundary: materialize Empty as 0.0 (DA-9 / P1-2)
                FValue::Empty => FValue::Number(0.0),
                FValue::Text(ct) => FValue::Text(text_interner.intern_cell_text(ct)),
                other => other,
            };

            // Publish value with Release ordering before decrementing consumers' atomic indegree
            unsafe {
                *slots[slot].0.get() = Some(v);
            }
            states[slot].store(2, Ordering::Release);
            local_done += 1;
            if local_done >= 64 {
                let prev = completed_total.fetch_add(local_done, Ordering::Relaxed);
                if let Some(d) = done {
                    d.store(prev + local_done, Ordering::Relaxed);
                }
                local_done = 0;
            }

            // Decrement consumers' atomic indegree; collect newly unlocked real nodes.
            // Virtual range node consumers (SUMPRODUCT / SUMIFS / VLOOKUP waves) go into
            // `newly_heavy` so they are dispatched through `q.heavy` with fine-grained chunking.
            newly_ready.clear();
            newly_heavy.clear();
            for &consumer in plan.consumers.get(slot) {
                if plan.waiting[consumer].fetch_sub(1, Ordering::AcqRel) == 1 {
                    if consumer < n_real {
                        newly_ready.push(consumer);
                    } else {
                        for &real_consumer in plan.consumers.get(consumer) {
                            if plan.waiting[real_consumer].fetch_sub(1, Ordering::AcqRel) == 1 {
                                newly_heavy.push(real_consumer);
                            }
                        }
                    }
                }
            }

            if newly_ready.is_empty() && newly_heavy.is_empty() {
                continue;
            }

            if newly_heavy.is_empty() {
                // Fast zero-lock continuation for single-consumer chains and tiny fan-outs (<= 8)
                if newly_ready.len() == 1 && local_work.is_empty() {
                    local_work.push(newly_ready[0]);
                } else if newly_ready.len() <= 8
                    && waiting_workers.load(Ordering::Relaxed) == 0
                    && local_work.len() + newly_ready.len() <= WORK_CHUNK
                {
                    local_work.extend_from_slice(&newly_ready);
                } else {
                    if local_work.is_empty()
                        && let Some(first) = newly_ready.pop()
                    {
                        local_work.push(first);
                    }
                    if !newly_ready.is_empty() {
                        let mut q = queue_mu.lock().unwrap();
                        let pushed = newly_ready.len();
                        q.ready.extend_from_slice(&newly_ready);
                        if pushed == 1 {
                            queue_cv.notify_one();
                        } else {
                            queue_cv.notify_all();
                        }
                    }
                }
            } else if newly_heavy.len() == 1 && newly_ready.is_empty() && local_work.is_empty() {
                local_work.push(newly_heavy[0]);
            } else {
                if local_work.is_empty()
                    && let Some(first) = newly_heavy.pop().or_else(|| newly_ready.pop())
                {
                    local_work.push(first);
                }
                let pushed = newly_heavy.len() + newly_ready.len();
                if pushed > 0 {
                    let mut q = queue_mu.lock().unwrap();
                    q.heavy.extend_from_slice(&newly_heavy);
                    q.ready.extend_from_slice(&newly_ready);
                    if pushed == 1 {
                        queue_cv.notify_one();
                    } else {
                        queue_cv.notify_all();
                    }
                }
            }
        }
        });
    });

    let completed = completed_total.load(Ordering::Relaxed);
    if let Some(d) = done {
        d.store(completed, Ordering::Relaxed);
    }
    if completed == initial_completed || cancelled(cancel) {
        return initial;
    }

    let mut pending_out = Vec::new();
    let out_values = keys
        .iter()
        .zip(slots)
        .enumerate()
        .map(|(slot, (&(si, row, col), cell))| {
            let v = cell.into_inner().unwrap_or_else(|| {
                pending_out.push(slot);
                FValue::Empty
            });
            (si, row, col, v)
        })
        .collect();
    Some(Batch {
        values: out_values,
        pending: pending_out,
    })
}

#[allow(dead_code)]
fn _use_packed_key(_: PackedCellKey) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Value;
    use crate::formula::{deps::Deps, recalc_all_force, recalc_dirty, set_formula};
    use crate::{Cell, Sheet};

    fn fixture() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Report"));
        for row in 0..760 {
            let n = row + 1;
            wb.sheet_mut(0).set(
                row,
                0,
                Cell {
                    value: Value::Number(n as f64),
                    formula: None,
                },
            );
            for (si, col, formula) in [
                (0, 1, format!("=A{n}*3")),
                (0, 2, format!("=SQRT(B{n}^2)+$H$1")),
                (1, 0, format!("=SUM(Sheet1!B{n}:C{n})")),
                (1, 1, format!("=IF(A{n}>0,TEXT(A{n},\"0\"),\"no\")")),
            ] {
                set_formula(
                    wb.sheet_mut(si),
                    row,
                    col,
                    &formula,
                    FValue::Number(-999.0),
                );
            }
        }
        set_formula(wb.sheet_mut(0), 0, 7, "=1+1", FValue::Number(999.));
        wb
    }

    #[test]
    fn evaluated_levels_match_serial_with_ranges_across_sheets_and_stale_inputs() {
        let mut wb = fixture();
        wb.names.push(("Rate".into(), None, "=5".into()));
        wb.names
            .push(("Tripler".into(), None, "=LAMBDA(x,x*3)".into()));
        set_formula(wb.sheet_mut(0), 0, 9, "=Rate+1", FValue::Empty);
        set_formula(wb.sheet_mut(0), 1, 9, "=J1+2", FValue::Empty);
        set_formula(wb.sheet_mut(0), 2, 9, "=Tripler(2)", FValue::Empty);
        for (row, formula) in [
            "=SEQUENCE(1,2,3)",
            "=INDIRECT(\"A1\")",
            "=RAND()",
            "=D4+1",
            "=IF(FALSE,D5,7)",
            "=NOW()",
            "=TODAY()",
            "=SUBTOTAL(9,A1:A5)",
        ]
        .into_iter()
        .enumerate()
        {
            set_formula(wb.sheet_mut(0), row as u32, 3, formula, FValue::Empty);
        }
        let mut keys: Vec<_> = wb
            .sheets
            .iter()
            .enumerate()
            .flat_map(|(i, s)| s.formula_cells().map(move |(k, _)| (i, k.row, k.col)))
            .collect();
        keys.sort_unstable();
        let progress = AtomicUsize::new(0);
        let ctx = EvalCtx::from_workbook(&wb);
        let batch =
            evaluate_with_workers(&wb, &keys, None, None, None, ctx, None, Some(&progress), 4)
                .unwrap();
        let pending: Vec<_> = batch.pending.iter().map(|&i| keys[i]).collect();
        assert_eq!(
            pending,
            [
                (0, 0, 3),
                (0, 1, 3),
                (0, 2, 3),
                (0, 2, 9),
                (0, 3, 3),
                (0, 4, 3),
            ]
        );
        assert_eq!(progress.load(Ordering::Relaxed), keys.len() - pending.len());
        // Both sides of the comparison belong to one calculation, including NOW/TODAY.
        let mut serial = Calc::new_worker(&wb, ctx, None, None);
        for (i, &(s, r, c)) in keys.iter().enumerate() {
            if batch.pending.binary_search(&i).is_err() {
                assert_eq!(
                    batch.values[i].3,
                    serial.cell_value(s, r, c),
                    "at {s}:{r},{c}"
                );
            }
        }
        drop(serial);
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(1).value(759, 0), Value::Number(4562.));
        assert_eq!(
            wb.sheet(0).value(3, 3),
            Value::Error(super::super::ErrKind::Circular)
        );
        assert_eq!(wb.sheet(0).value(4, 3), Value::Number(7.));
        assert_eq!(wb.sheet(0).value(0, 9), Value::Number(6.));
        assert_eq!(wb.sheet(0).value(1, 9), Value::Number(8.));
        assert_eq!(wb.sheet(0).value(2, 9), Value::Number(6.));
    }

    #[test]
    fn dirty_levels_read_unaffected_formula_caches_and_cancel_before_publication() {
        let mut wb = fixture();
        recalc_all_force(&mut wb);
        let deps = Deps::build(&wb);
        let mut seeds = Vec::new();
        for row in 0..760 {
            wb.sheet_mut(0).set(
                row,
                0,
                Cell {
                    value: Value::Number(3.),
                    formula: None,
                },
            );
            seeds.push((0, row, 0));
        }
        wb.sheet_mut(0).set_formula_cache(0, 7, Value::Number(10.));
        let dirty = deps.edit_closure(&seeds);
        let mut keys: Vec<_> = dirty.iter().copied().collect();
        keys.sort_unstable();
        assert!(!dirty.contains(&(0, 0, 7)));
        let ctx = EvalCtx::from_workbook(&wb);
        let batch =
            evaluate_with_workers(&wb, &keys, None, Some(&dirty), None, ctx, None, None, 4)
                .unwrap();
        assert!(batch.pending.is_empty());
        assert_eq!(
            batch.values[keys.binary_search(&(1, 759, 0)).unwrap()].3,
            FValue::Number(28.)
        );
        let flag = AtomicBool::new(true);
        assert!(
            evaluate_with_workers(
                &wb,
                &keys,
                None,
                Some(&dirty),
                None,
                ctx,
                Some(&flag),
                None,
                4
            )
            .is_none()
        );
        assert_eq!(wb.sheet(0).value(759, 1), Value::Number(2280.));
        recalc_dirty(&mut wb, &deps, &seeds);
        assert_eq!(wb.sheet(1).value(759, 0), Value::Number(28.));
    }

    #[test]
    fn narrow_parallel_chains_complete_all_nodes_without_serial_fallback() {
        let mut wb = Workbook::new_blank();
        let chains = 8u32;
        let depth = 300u32;
        {
            let sh = wb.sheet_mut(0);
            for c in 0..chains {
                let col = crate::col_label(c);
                sh.set(0, c, Cell { value: Value::Number(1.0), formula: None });
                for r in 1..depth {
                    set_formula(sh, r, c, &format!("=IF({col}{r}>0,{col}{r}+1,0)"), FValue::Empty);
                }
            }
        }
        let mut keys: Vec<_> = wb
            .sheet(0)
            .formula_cells()
            .map(|(k, _)| (0, k.row, k.col))
            .collect();
        keys.sort_unstable();
        let ctx = EvalCtx::from_workbook(&wb);
        let batch = evaluate_with_workers(&wb, &keys, None, None, None, ctx, None, None, 4).unwrap();
        assert!(batch.pending.is_empty(), "all narrow chain nodes should complete in parallel");
        for c in 0..chains {
            let slot = keys.binary_search(&(0, depth - 1, c)).unwrap();
            assert_eq!(batch.values[slot].3, FValue::Number(depth as f64));
        }
    }

    #[test]
    fn parallel_col_cursor_handles_non_monotonic_rewind_after_reaching_end() {
        // Simulates `get_or_build_vertical` Step 2 advancing the cursor past `end` and
        // falling back to Step 3 restarting at row 0.
        let keys: Vec<CellKey> = vec![
            (0, 1, 0),
            (0, 5, 0),
            (0, 10, 0),
            (0, 10, 1),
            (0, 20, 0),
            (1, 0, 0),
        ];
        let states: Vec<AtomicU8> = (0..keys.len()).map(|_| AtomicU8::new(2)).collect();
        let slots: Vec<ParallelSlot> = (0..keys.len())
            .map(|i| ParallelSlot::new(Some(FValue::Number((i + 1) as f64 * 10.0))))
            .collect();
        let sheet_ranges = ParallelValues::build_sheet_ranges(&keys, 2);
        let pv = ParallelValues::new(&keys, &states, &slots, &sheet_ranges);

        let mut cur = pv.col_cursor(0, 0, 0);
        // Advance monotonically all the way past the end of sheet 0
        assert_eq!(cur.get(1), Some(&FValue::Number(10.0)));
        assert_eq!(cur.get(20), Some(&FValue::Number(50.0)));
        assert_eq!(cur.get(99), None); // pos == end now

        // Rewind to earlier rows (non-monotonic after reaching end)
        assert_eq!(cur.get(1), Some(&FValue::Number(10.0)));
        assert_eq!(cur.get(5), Some(&FValue::Number(20.0)));
        assert_eq!(cur.get(7), None);
        assert_eq!(cur.get(10), Some(&FValue::Number(30.0)));
        assert_eq!(cur.get(20), Some(&FValue::Number(50.0)));

        // Rewind mid-slice as well
        assert_eq!(cur.get(5), Some(&FValue::Number(20.0)));
        assert_eq!(cur.get(10), Some(&FValue::Number(30.0)));

        // Empty sheet slice still returns None cleanly
        let mut empty_cur = pv.col_cursor(2, 0, 0);
        assert_eq!(empty_cur.get(0), None);
    }

    #[test]
    fn vertical_chains_fibonacci_and_high_sparse_columns_match_serial() {
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            // 1) Multi-column upward vertical chains with duplicate point refs (`A{r}` referenced twice)
            for c in 0..6u32 {
                let col = crate::col_label(c);
                sh.set(0, c, Cell { value: Value::Number((c + 1) as f64), formula: None });
                for r in 1..220u32 {
                    set_formula(
                        sh,
                        r,
                        c,
                        &format!("=IF({col}{r}>0,{col}{r}+1,0)"),
                        FValue::Empty,
                    );
                }
            }
            // 2) Fibonacci chain (2 distinct vertical deltas: -stride and -2*stride) in col G (6)
            sh.set(0, 6, Cell { value: Value::Number(1.0), formula: None });
            sh.set(1, 6, Cell { value: Value::Number(1.0), formula: None });
            for r in 2..45u32 {
                set_formula(sh, r, 6, &format!("=G{}+G{}", r - 1, r), FValue::Empty);
            }
            // 3) Forward/downward vertical chain in col H (7): H1 = H2 + 1 ... H199 = H200 + 1
            sh.set(199, 7, Cell { value: Value::Number(5.0), formula: None });
            for r in 0..199u32 {
                set_formula(sh, r, 7, &format!("=IF(H{}>0,H{}+1,0)", r + 2, r + 2), FValue::Empty);
            }
            // 4) Sparse gapped rows in high column >= 256 (col 300 = KO) referencing vertical + range
            let high_col = 300u32;
            let hc = crate::col_label(high_col);
            sh.set(0, high_col, Cell { value: Value::Number(10.0), formula: None });
            for i in 1..60u32 {
                let r = i * 3;
                let prev_r = (i - 1) * 3;
                set_formula(
                    sh,
                    r,
                    high_col,
                    &format!("=IF({hc}{}>0,{hc}{}+A{},0)", prev_r + 1, prev_r + 1, r + 1),
                    FValue::Empty,
                );
            }
        }
        let mut keys: Vec<_> = wb
            .sheet(0)
            .formula_cells()
            .map(|(k, _)| (0, k.row, k.col))
            .collect();
        keys.sort_unstable();
        let ctx = EvalCtx::from_workbook(&wb);
        let batch =
            evaluate_with_workers(&wb, &keys, None, None, None, ctx, None, None, 4).unwrap();
        assert!(batch.pending.is_empty(), "all vertical/high-col formulas should complete");

        let mut serial = Calc::new_worker(&wb, ctx, None, None);
        for (i, &(s, r, c)) in keys.iter().enumerate() {
            assert_eq!(
                batch.values[i].3,
                serial.cell_value(s, r, c),
                "mismatch at ({s},{r},{c})"
            );
        }
    }
}
