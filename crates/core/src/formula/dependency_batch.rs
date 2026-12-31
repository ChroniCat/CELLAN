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
        budget: &BuildBudget<'_>,
        direct_out: &mut Vec<usize>,
        virt_out: &mut Vec<VKey>,
    ) -> bool {
        if budget.is_aborted() {
            return false;
        }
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

        // Count exact matching formula slots in O(cols) BEFORE allocating or sorting.
        let count: usize = sheet
            .range_cols(left, right)
            .iter()
            .map(|(_, col_rows)| col_rows.range_slice(top, bottom).len())
            .sum();

        if count == 0 {
            shared_vcache.insert(vkey, LocalRangeResult::Empty);
            local_vcache.insert(vkey, LocalRangeResult::Empty);
            return true;
        }
        if count <= DIRECT_RANGE_FORMULA_CAP {
            if count <= 8 {
                for (_, col_rows) in sheet.range_cols(left, right) {
                    for &(_, slot) in col_rows.range_slice(top, bottom) {
                        direct_out.push(slot);
                    }
                }
            } else {
                let mut buf = Vec::with_capacity(count);
                for (_, col_rows) in sheet.range_cols(left, right) {
                    for &(_, slot) in col_rows.range_slice(top, bottom) {
                        buf.push(slot);
                    }
                }
                direct_out.extend_from_slice(&buf);
                let res = LocalRangeResult::Direct(Arc::new(buf));
                shared_vcache.insert(vkey, res.clone());
                local_vcache.insert(vkey, res);
            }
            return true;
        }

        // Single-flight claim per large virtual VKey so concurrent workers referencing the
        // same range neither double-build nor double-charge the global virtual-edge budget.
        let cell = match shared_vcache.get_or_claim_virtual(vkey) {
            VirtualClaim::Existing(cached) => {
                match &cached {
                    LocalRangeResult::Empty => {}
                    LocalRangeResult::Direct(slots) => direct_out.extend_from_slice(slots),
                    LocalRangeResult::Virtual(_) => virt_out.push(vkey),
                }
                local_vcache.insert(vkey, cached);
                return true;
            }
            VirtualClaim::Claim(cell) => cell,
        };
        let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.as_ref() {
            let cloned = cached.clone();
            drop(guard);
            match &cloned {
                LocalRangeResult::Empty => {}
                LocalRangeResult::Direct(slots) => direct_out.extend_from_slice(slots),
                LocalRangeResult::Virtual(_) => virt_out.push(vkey),
            }
            local_vcache.insert(vkey, cloned);
            return true;
        }
        if budget.is_aborted() || budget.charge(count) {
            drop(guard);
            shared_vcache.release_inflight(&vkey);
            return false;
        }

        let mut buf = Vec::with_capacity(count);
        for (_, col_rows) in sheet.range_cols(left, right) {
            for &(_, slot) in col_rows.range_slice(top, bottom) {
                buf.push(slot);
            }
        }
        buf.sort_unstable();
        buf.dedup();
        #[cfg(test)]
        budget.virtual_allocs.fetch_add(buf.len(), Ordering::Relaxed);
        let res = LocalRangeResult::Virtual(Arc::new(buf));
        *guard = Some(res.clone());
        drop(guard);
        shared_vcache.finish_virtual(vkey, res.clone());
        local_vcache.insert(vkey, res);
        virt_out.push(vkey);
        true
    }
}

struct BuildBudget<'a> {
    total_edges: &'a AtomicUsize,
    edge_limit: usize,
    aborted: &'a AtomicBool,
    #[cfg(test)]
    virtual_allocs: &'a AtomicUsize,
}

impl BuildBudget<'_> {
    #[inline]
    fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Relaxed)
    }

    #[inline]
    fn charge(&self, added: usize) -> bool {
        if added == 0 {
            return self.is_aborted();
        }
        let prev = self.total_edges.fetch_add(added, Ordering::Relaxed);
        if prev.saturating_add(added) > self.edge_limit {
            self.aborted.store(true, Ordering::Relaxed);
            return true;
        }
        false
    }
}

#[derive(Clone)]
enum LocalRangeResult {
    Empty,
    Direct(Arc<Vec<usize>>),
    Virtual(Arc<Vec<usize>>),
}

enum VirtualClaim {
    Existing(LocalRangeResult),
    Claim(Arc<Mutex<Option<LocalRangeResult>>>),
}

const VCACHE_SHARDS: usize = 16;

#[derive(Default)]
struct SharedVShard {
    map: FxHashMap<VKey, LocalRangeResult>,
    inflight: FxHashMap<VKey, Arc<Mutex<Option<LocalRangeResult>>>>,
}

struct SharedVCache {
    shards: [RwLock<SharedVShard>; VCACHE_SHARDS],
}

impl Default for SharedVCache {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| RwLock::new(SharedVShard::default())),
        }
    }
}

impl SharedVCache {
    #[inline]
    fn shard_of(&self, k: &VKey) -> &RwLock<SharedVShard> {
        &self.shards[(super::fxhash::fx_hash_one(k) as usize) & (VCACHE_SHARDS - 1)]
    }

    #[inline]
    fn get(&self, k: &VKey) -> Option<LocalRangeResult> {
        self.shard_of(k).read().ok()?.map.get(k).cloned()
    }

    #[inline]
    fn insert(&self, k: VKey, v: LocalRangeResult) {
        if let Ok(mut g) = self.shard_of(&k).write() {
            g.map.entry(k).or_insert(v);
        }
    }

    fn get_or_claim_virtual(&self, k: VKey) -> VirtualClaim {
        let mut g = self.shard_of(&k).write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = g.map.get(&k) {
            return VirtualClaim::Existing(existing.clone());
        }
        let cell = g
            .inflight
            .entry(k)
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone();
        VirtualClaim::Claim(cell)
    }

    fn finish_virtual(&self, k: VKey, v: LocalRangeResult) {
        let mut g = self.shard_of(&k).write().unwrap_or_else(|e| e.into_inner());
        g.map.entry(k).or_insert(v);
        g.inflight.remove(&k);
    }

    fn release_inflight(&self, k: &VKey) {
        if let Ok(mut g) = self.shard_of(k).write() {
            g.inflight.remove(k);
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

/// Returns true if `node` calls 1-arg / omitted-reference `CELL("contents")` / `CELL("type")`
/// (or a dynamic 1-arg `CELL(expr)`), which reads the evaluating cell itself and forms a self-cycle.
fn has_self_reading_cell_call(node: &super::Node) -> bool {
    use super::{FuncId, Node};
    match node {
        Node::Func(name, args) => {
            if name.id() == FuncId::Cell
                && args.get(1).is_none_or(|a| matches!(a, Node::Empty))
            {
                let safe_static = matches!(
                    args.first(),
                    Some(Node::Text(kind))
                        if !kind.eq_ignore_ascii_case("contents")
                            && !kind.eq_ignore_ascii_case("type")
                );
                if !safe_static {
                    return true;
                }
            }
            args.iter().any(has_self_reading_cell_call)
        }
        Node::Unary(_, inner) | Node::Percent(inner) | Node::Implicit(inner) => {
            has_self_reading_cell_call(inner)
        }
        Node::Binary(_, l, r) | Node::DynRange(l, r) | Node::Intersect(l, r) => {
            has_self_reading_cell_call(l) || has_self_reading_cell_call(r)
        }
        Node::Union(items) => items.iter().any(has_self_reading_cell_call),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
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
    budget: &BuildBudget<'_>,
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
                    if (flags & compiled::TEMPLATE_FLAG_READS_ENV) != 0
                        && has_self_reading_cell_call(node)
                    {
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
                        if !index.collect(
                            area,
                            local_vcache,
                            shared_vcache,
                            budget,
                            direct_slots,
                            virt_keys,
                        ) {
                            return FastPlan::Reject;
                        }
                    }
                    FastPlan::Done
                }
                compiled::TemplateRefSummary::Complex => {
                    if has_self_reading_cell_call(node) {
                        return FastPlan::Reject;
                    }
                    FastPlan::Fallback
                }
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
    } else if compiled::with_shifted_ref(formula_ref, row, col, |node, _, _| {
        (!lambda_names.is_empty() && uses_named_lambda(node, lambda_names))
            || has_self_reading_cell_call(node)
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
        has_tables,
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
                if !index.collect(
                    area,
                    local_vcache,
                    shared_vcache,
                    budget,
                    direct_slots,
                    virt_keys,
                ) {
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
        Self::build_with_budget_stats(wb, keys, values, workers, cancel, None)
    }

    fn build_with_budget_stats(
        wb: &Workbook,
        keys: &[CellKey],
        values: &[Option<FValue>],
        workers: usize,
        cancel: Option<&AtomicBool>,
        stats_out: Option<&mut (usize, bool)>,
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
        let total_edges = AtomicUsize::new(0);
        #[cfg(test)]
        let virtual_allocs = AtomicUsize::new(0);
        let budget = BuildBudget {
            total_edges: &total_edges,
            edge_limit,
            aborted: &aborted,
            #[cfg(test)]
            virtual_allocs: &virtual_allocs,
        };
        struct StatsDrop<'a> {
            out: Option<&'a mut (usize, bool)>,
            aborted: &'a AtomicBool,
            #[cfg(test)]
            virtual_allocs: &'a AtomicUsize,
        }
        impl Drop for StatsDrop<'_> {
            fn drop(&mut self) {
                if let Some(slot) = self.out.as_deref_mut() {
                    #[cfg(test)]
                    let allocs = self.virtual_allocs.load(Ordering::Relaxed);
                    #[cfg(not(test))]
                    let allocs = 0usize;
                    *slot = (allocs, self.aborted.load(Ordering::Relaxed));
                }
            }
        }
        let _stats_guard = StatsDrop {
            out: stats_out,
            aborted: &aborted,
            #[cfg(test)]
            virtual_allocs: &virtual_allocs,
        };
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
                if budget.is_aborted() || (slot % 256 == 0 && cancelled(cancel)) {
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
                    &budget,
                    &mut delta_hints,
                    &mut d_scratch,
                    &mut v_scratch,
                ) {
                    if budget.is_aborted() {
                        return None;
                    }
                    continue;
                }
                if budget.charge(d_scratch.len() + v_scratch.len()) {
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
            let shared_vcache_ref = &shared_vcache;
            let budget_ref = &budget;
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
                            budget_ref,
                            &mut delta_hints,
                            &mut d_scratch,
                            &mut v_scratch,
                        ) {
                            if aborted.load(Ordering::Relaxed) {
                                return;
                            }
                            continue;
                        }
                        eligible[local_i] = true;
                        direct_slots.extend_from_slice(&d_scratch);
                        virt_keys.extend_from_slice(&v_scratch);
                    }
                    direct_offsets.push(direct_slots.len());
                    virt_offsets.push(virt_keys.len());
                    let added = direct_slots.len() + virt_keys.len();
                    if budget_ref.charge(added) {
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

/// Estimate calculation workload across a sample of pending formulas so heavy
/// range/criteria/lookup/dynamic-array batches parallelize without hurting tiny scalar edits.
fn estimate_workload(wb: &Workbook, keys: &[CellKey], pending_slots: Option<&[usize]>) -> usize {
    let pending = pending_slots.map_or(keys.len(), <[usize]>::len);
    if pending < HEAVY_FORMULAS_FLOOR {
        return 0;
    }
    if pending >= MIN_WEIGHTED_WORK {
        return pending;
    }
    let samples = pending.min(16);
    let stride = (pending / samples).max(1);
    let mut weight_sum = 0usize;
    for i in 0..samples {
        let slot = match pending_slots {
            Some(ps) => ps[(i * stride) % ps.len()],
            None => (i * stride) % keys.len(),
        };
        let (si, r, c) = keys[slot];
        let weight = wb
            .sheet(si)
            .formula_ref_of(r, c)
            .map_or(1, |fr| {
                let raw: &str = match fr {
                    crate::store::FormulaRef::Arc(a) => a.as_ref(),
                    crate::store::FormulaRef::Shared { template, .. } => {
                        template.master_arc().as_ref()
                    }
                };
                let b = raw.as_bytes();
                let heavy = b.contains(&b':')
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
                            || w.eq_ignore_ascii_case(b"UNIQU")
                    });
                if heavy {
                    16
                } else if b
                    .windows(5)
                    .any(|w| w.eq_ignore_ascii_case(b"TEXTS") || w.eq_ignore_ascii_case(b"SEQUE"))
                {
                    4
                } else {
                    1
                }
            });
        weight_sum += weight;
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
    // Workers pass a result on to the next formula as calculated. With displayed precision it has
    // to be rounded first, which only the one-by-one evaluation does.
    if wb.precision_as_displayed {
        return None;
    }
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
    aborted: bool,
}

/// RAII guard ensuring a panicking worker always decrements `DagQueue::active`, marks the queue
/// aborted, and wakes all waiting workers so the persistent formula pool can never deadlock.
struct ActiveGuard<'a> {
    queue_mu: &'a Mutex<DagQueue>,
    queue_cv: &'a Condvar,
    aborted_flag: &'a AtomicBool,
    is_active: bool,
}

impl ActiveGuard<'_> {
    #[inline]
    fn deactivate(&mut self, q: &mut DagQueue) {
        if self.is_active {
            q.active -= 1;
            self.is_active = false;
        }
    }

    #[inline]
    fn activate(&mut self, q: &mut DagQueue) {
        if !self.is_active {
            q.active += 1;
            self.is_active = true;
        }
    }
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        if self.is_active || std::thread::panicking() {
            if std::thread::panicking() {
                self.aborted_flag.store(true, Ordering::Release);
            }
            let mut q = self.queue_mu.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_active {
                q.active -= 1;
                self.is_active = false;
            }
            if std::thread::panicking() {
                q.aborted = true;
            }
            self.queue_cv.notify_all();
        }
    }
}

/// RAII guard isolating each worker's thread-local cycle state and merging any newly encountered
/// cycle cells/heads/hits back into the caller thread after `pool::run_parallel` finishes.
struct WorkerCycleGuard<'a> {
    merged: &'a Mutex<(HashSet<CellKey>, HashSet<CellKey>, u64)>,
    prev: Option<(HashSet<CellKey>, HashSet<CellKey>, u64)>,
}

impl<'a> WorkerCycleGuard<'a> {
    #[inline]
    fn enter(merged: &'a Mutex<(HashSet<CellKey>, HashSet<CellKey>, u64)>) -> Self {
        Self {
            merged,
            prev: Some(super::take_worker_cycle_tls()),
        }
    }
}

impl Drop for WorkerCycleGuard<'_> {
    fn drop(&mut self) {
        if let Some(prev) = self.prev.take() {
            let (cells, heads, hits) = super::restore_worker_cycle_tls(prev);
            if hits > 0 || !cells.is_empty() || !heads.is_empty() {
                let mut guard = self.merged.lock().unwrap_or_else(|e| e.into_inner());
                guard.0.extend(cells);
                guard.1.extend(heads);
                guard.2 = guard.2.wrapping_add(hits);
            }
        }
    }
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
            if compiled::with_shifted_ref(formula_ref, row, col, |node, _, _| {
                has_self_reading_cell_call(node)
            })
            .unwrap_or(false)
            {
                sampled += 1;
                idx += step;
                continue;
            }
            let mut self_loop = false;
            let ok = deps::visit_parallel_inputs_ref(
                wb,
                sheet_ix_ref,
                name_ix_ref,
                has_tables,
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

#[inline]
fn publish_progress_value(done: Option<&AtomicUsize>, value: usize) {
    if let Some(d) = done {
        d.fetch_max(value, Ordering::Relaxed);
    }
}

#[inline]
fn publish_progress(completed_total: &AtomicUsize, done: Option<&AtomicUsize>, delta: usize) {
    let next = completed_total.fetch_add(delta, Ordering::Relaxed) + delta;
    publish_progress_value(done, next);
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
    let pending_slots = initial.as_ref().map(|b| b.pending.as_slice());
    let pending = pending_slots.map_or(keys.len(), <[usize]>::len);
    if workers < 2
        || cancelled(cancel)
        || estimate_workload(wb, keys, pending_slots) < MIN_WEIGHTED_WORK
    {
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
    if let Some(d) = done {
        d.store(initial_completed, Ordering::Relaxed);
    }
    let completed_total = AtomicUsize::new(initial_completed);
    let waiting_workers = AtomicUsize::new(0);
    let queue_mu = Mutex::new(DagQueue {
        heavy: Vec::new(),
        ready: plan.ready,
        active: 0,
        aborted: false,
    });
    let queue_cv = Condvar::new();
    let aborted_flag = AtomicBool::new(false);
    let merged_cycles: Mutex<(HashSet<CellKey>, HashSet<CellKey>, u64)> =
        Mutex::new((HashSet::new(), HashSet::new(), 0));

    // Limit thread count sensibly for smaller batches while still allowing full parallelism on chains
    let effective_workers = workers.min(pending.max(1));

    // Pre-build a shared FxHashSet<PackedCellKey> for scope if scope is present
    let fast_scope = scope.map(super::FastScope::from_std);
    let fast_scope_ref = fast_scope.as_ref();
    let has_tables = wb.sheets.iter().any(|s| !s.tables.is_empty());
    let sheet_ix_owned = shared_ref.sheet_index_for(wb);
    let sheet_ix = sheet_ix_owned.as_deref();

    pool::run_parallel(effective_workers, |_| {
        let mut active_guard = ActiveGuard {
            queue_mu: &queue_mu,
            queue_cv: &queue_cv,
            aborted_flag: &aborted_flag,
            is_active: false,
        };
        let _cycle_guard = WorkerCycleGuard::enter(&merged_cycles);
        let _clock = super::TlsCtxGuard::enter(ctx);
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
        let mut local_done = 0usize;

        loop {
            let slot = if let Some(s) = local_work.pop() {
                s
            } else {
                if local_done > 0 {
                    publish_progress(&completed_total, done, local_done);
                    local_done = 0;
                }
                let mut q = queue_mu.lock().unwrap_or_else(|e| e.into_inner());
                active_guard.deactivate(&mut q);
                loop {
                    if cancelled(cancel) || q.aborted || aborted_flag.load(Ordering::Acquire) {
                        queue_cv.notify_all();
                        return;
                    }
                    if !q.heavy.is_empty() {
                        let take = (q.heavy.len() / effective_workers).clamp(1, 8);
                        let split = q.heavy.len() - take;
                        local_work.extend(q.heavy.drain(split..));
                        active_guard.activate(&mut q);
                        break;
                    }
                    if !q.ready.is_empty() {
                        let take = (q.ready.len() / effective_workers).clamp(1, WORK_CHUNK);
                        let split = q.ready.len() - take;
                        local_work.extend(q.ready.drain(split..));
                        active_guard.activate(&mut q);
                        break;
                    }
                    if q.active == 0 {
                        queue_cv.notify_all();
                        return;
                    }
                    waiting_workers.fetch_add(1, Ordering::Relaxed);
                    q = queue_cv.wait(q).unwrap_or_else(|e| e.into_inner());
                    waiting_workers.fetch_sub(1, Ordering::Relaxed);
                }
                local_work.pop().unwrap()
            };

            if cancelled(cancel) || aborted_flag.load(Ordering::Acquire) {
                let mut q = queue_mu.lock().unwrap_or_else(|e| e.into_inner());
                active_guard.deactivate(&mut q);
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
                                    return pvals.get_by_slot(in_slot).map(FValue::scalar);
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
                                        pvals.get((si, rr, cc)).map(FValue::scalar)
                                    }
                                }
                                Some(_) => pvals.get((si, rr, cc)).map(FValue::scalar),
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
                                    return pvals.get_by_slot(in_slot).map(FValue::scalar);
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
                                        pvals.get((target_si, rr, cc)).map(FValue::scalar)
                                    }
                                }
                                Some(_) => pvals.get((target_si, rr, cc)).map(FValue::scalar),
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
                if calc.aborted || calc.requested.is_some() || matches!(v, FValue::Lambda(_)) {
                    calc.reset_partial((si, r, c));
                    continue;
                }
                calc.trim_memo_if_large();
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
                publish_progress(&completed_total, done, local_done);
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
                        let mut q = queue_mu.lock().unwrap_or_else(|e| e.into_inner());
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
                    let mut q = queue_mu.lock().unwrap_or_else(|e| e.into_inner());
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

    let (w_cells, w_heads, w_hits) = merged_cycles
        .into_inner()
        .unwrap_or_else(|e| e.into_inner());
    if w_hits > 0 || !w_cells.is_empty() || !w_heads.is_empty() {
        super::merge_worker_cycle_state(w_cells, w_heads, w_hits);
    }

    let completed = completed_total.load(Ordering::Relaxed);
    publish_progress_value(done, completed);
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
                (0, 1, 3),
                (0, 2, 3),
                (0, 2, 9),
                (0, 3, 3),
                (0, 4, 3),
            ]
        );
        // Dynamic array `=SEQUENCE(1,2,3)` at (0, 0, 3) is preserved directly by workers without serial recomputation.
        let seq_slot = keys.binary_search(&(0, 0, 3)).unwrap();
        assert!(matches!(batch.values[seq_slot].3, FValue::Array(_)));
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

    fn build_dynamic_array_parity_workbook() -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Src".into();
        wb.sheets.push(Sheet::new("Dyn"));
        wb.sheets.push(Sheet::new("Down"));

        // Populate Src:
        // col 0 (A): group key ("G0".."G19", 200 rows -> 10 rows per group)
        // col 1 (B): numeric value (1..=200)
        // col 2 (C): value with intentional blanks on rows % 7 == 0 (tests Empty -> 0.0 inside arrays)
        // col 3 (D): unique lookup key ("K000".."K199")
        // col 4 (E): val1
        // col 5 (F): val2
        // col 6 (G): val3
        // col 7 (H): val4
        // col 8 (I): CSV text ("a,b,c" or single token "solo" on rows % 5 == 0 -> 1x1 TEXTSPLIT)
        {
            let src = wb.sheet_mut(0);
            for r in 0..200u32 {
                src.set(
                    r,
                    0,
                    Cell {
                        value: Value::Text(format!("G{}", r % 20).into()),
                        formula: None,
                    },
                );
                src.set(
                    r,
                    1,
                    Cell {
                        value: Value::Number((r + 1) as f64),
                        formula: None,
                    },
                );
                if r % 7 != 0 {
                    src.set(
                        r,
                        2,
                        Cell {
                            value: Value::Number(((r + 1) * 10) as f64),
                            formula: None,
                        },
                    );
                }
                src.set(
                    r,
                    3,
                    Cell {
                        value: Value::Text(format!("K{r:03}").into()),
                        formula: None,
                    },
                );
                for j in 0..4u32 {
                    src.set(
                        r,
                        4 + j,
                        Cell {
                            value: Value::Number((r * 10 + j + 1) as f64),
                            formula: None,
                        },
                    );
                }
                let csv = if r % 5 == 0 {
                    format!("SOLO_{r}")
                } else {
                    format!("P{r},Q{r},R{r}")
                };
                src.set(
                    r,
                    8,
                    Cell {
                        value: Value::Text(csv.into()),
                        formula: None,
                    },
                );
            }
            // Extra 1x1 FILTER/UNIQUE target row at row 200
            src.set(
                200,
                0,
                Cell {
                    value: Value::Text("ONLY_ONE".into()),
                    formula: None,
                },
            );
            src.set(
                200,
                1,
                Cell {
                    value: Value::Number(777.0),
                    formula: None,
                },
            );
        }

        // Populate Dyn (sheet 1) with 600+ dynamic array formulas spanning FILTER, UNIQUE,
        // TEXTSPLIT, multi-col XLOOKUP, <=16-cell array formulas, CSE, and #SPILL! collisions:
        {
            let dyn_sh = wb.sheet_mut(1);
            // 1) 120x multi-col XLOOKUP (1x4 spills at cols 0..=3, rows 0..120)
            //    + downstream scalar anchor reader at col 5 (`=A{r}*10`)
            //    + downstream spill-ref consumer at col 6 (`=SUM(A{r}#)`)
            for r in 0..120u32 {
                let row1 = r + 1;
                let key = format!("K{:03}", r % 200);
                set_formula(
                    dyn_sh,
                    r,
                    0,
                    &format!("=XLOOKUP(\"{key}\",Src!$D$1:$D$200,Src!$E$1:$H$200)"),
                    FValue::Empty,
                );
                set_formula(dyn_sh, r, 5, &format!("=A{row1}*10"), FValue::Empty);
                set_formula(dyn_sh, r, 6, &format!("=SUM(A{row1}#)"), FValue::Empty);
            }
            // 2) 120x TEXTSPLIT (rows 0..120, cols 8..=10; every 5th row is a 1x1 array!)
            //    + downstream anchor reader at col 12 (`=LEN(I{r})`)
            for r in 0..120u32 {
                let row1 = r + 1;
                set_formula(
                    dyn_sh,
                    r,
                    8,
                    &format!("=TEXTSPLIT(Src!I{row1},\",\")"),
                    FValue::Empty,
                );
                set_formula(dyn_sh, r, 12, &format!("=LEN(I{row1})"), FValue::Empty);
            }
            // 3) 120x <=16-cell array formulas (`=Src!E{r}:H{r}*2`, 1x4 spills at cols 14..=17)
            //    + downstream anchor reader at col 19 (`=O{r}+1`)
            for r in 0..120u32 {
                let row1 = r + 1;
                set_formula(
                    dyn_sh,
                    r,
                    14,
                    &format!("=Src!E{row1}:H{row1}*2"),
                    FValue::Empty,
                );
                set_formula(dyn_sh, r, 19, &format!("=O{row1}+1"), FValue::Empty);
            }
            // 4) 40x FILTER (vertical spills of 10 rows x 2 cols or 1x2 when ONLY_ONE, spaced 12 rows apart at cols 21..=22)
            //    Includes blank column C -> verifies Empty -> 0.0 inside worker-computed arrays!
            for i in 0..40u32 {
                let r = i * 12;
                let row1 = r + 1;
                let formula = if i % 4 == 0 {
                    "=FILTER(Src!$B$1:$C$201,Src!$A$1:$A$201=\"ONLY_ONE\")".to_string()
                } else if i % 4 == 1 {
                    "=FILTER(Src!$B$1:$C$201,Src!$A$1:$A$201=\"MISSING\",\"NONE\")".to_string()
                } else {
                    format!(
                        "=FILTER(Src!$B$1:$C$201,Src!$A$1:$A$201=\"G{}\")",
                        i % 20
                    )
                };
                set_formula(dyn_sh, r, 21, &formula, FValue::Empty);
                // Downstream anchor reader on col 24 and spill-ref SUM on col 25
                set_formula(dyn_sh, r, 24, &format!("=V{row1}"), FValue::Empty);
                set_formula(dyn_sh, r, 25, &format!("=SUM(V{row1}#)"), FValue::Empty);
            }
            // 5) 20x UNIQUE (spaced 25 rows apart at col 27) — includes 1x1 and multi-row UNIQUE
            for i in 0..20u32 {
                let r = i * 25;
                let row1 = r + 1;
                let formula = if i % 2 == 0 {
                    "=UNIQUE(Src!$A$1:$A$20)".to_string()
                } else {
                    "=UNIQUE(Src!$A$201:$A$201)".to_string()
                };
                set_formula(dyn_sh, r, 27, &formula, FValue::Empty);
                set_formula(dyn_sh, r, 29, &format!("=COUNTA(AB{row1}#)"), FValue::Empty);
            }
            // 6) Static #SPILL! obstruction at (600, 0) blocked by literal at (601, 0)
            set_formula(dyn_sh, 600, 0, "=SEQUENCE(3,1,10)", FValue::Empty);
            dyn_sh.set(
                601,
                0,
                Cell {
                    value: Value::Number(999.0),
                    formula: None,
                },
            );
            set_formula(dyn_sh, 600, 2, "=A601", FValue::Empty);
            set_formula(dyn_sh, 600, 3, "=SUM(A601#)", FValue::Empty);

            // 7) Dynamic-vs-dynamic #SPILL! collision:
            //    B611 (row=610, col=1) = SEQUENCE(3,1,100) spills B611:B613
            //    A612 (row=611, col=0) = SEQUENCE(1,3,200) wants A612:C612 -> collides at B612!
            set_formula(dyn_sh, 610, 1, "=SEQUENCE(3,1,100)", FValue::Empty);
            set_formula(dyn_sh, 611, 0, "=SEQUENCE(1,3,200)", FValue::Empty);

            // 8) Legacy CSE fixed array (3x1 at rows 620..=622, col 0) alongside dynamic arrays
            set_formula(dyn_sh, 620, 0, "=SEQUENCE(5,1,50)", FValue::Empty);
            dyn_sh
                .arrays
                .push((crate::CellRef::new(620, 0), (620, 0, 622, 0)));
            set_formula(dyn_sh, 620, 2, "=SUM(A621:A623)", FValue::Empty);
        }

        // Sheet 2 (Down): cross-sheet consumers reading anchors and spill tails
        {
            let down = wb.sheet_mut(2);
            for r in 0..120u32 {
                let row1 = r + 1;
                set_formula(
                    down,
                    r,
                    0,
                    &format!("=Dyn!A{row1}+Dyn!D{row1}+Dyn!O{row1}+Dyn!R{row1}"),
                    FValue::Empty,
                );
            }
        }
        wb
    }

    /// Reference pure-serial recalculation oracle (zero parallel scheduler involvement).
    fn recalc_serial_oracle(wb: &mut Workbook) {
        let mut formulas: Vec<CellKey> = wb
            .sheets
            .iter()
            .enumerate()
            .flat_map(|(si, sh)| sh.formula_cells().map(move |(k, _)| (si, k.row, k.col)))
            .collect();
        formulas.sort_unstable();
        for sh in &mut wb.sheets {
            sh.spill_shapes.clear();
            let old: Vec<_> = sh.spilled.drain().collect();
            for k in old {
                sh.set(k.row, k.col, Cell::default());
            }
        }
        for _ in 0..16 {
            let before: BTreeMap<CellKey, Value> = wb
                .sheets
                .iter()
                .enumerate()
                .flat_map(|(si, sh)| {
                    sh.spilled
                        .iter()
                        .map(move |k| ((si, k.row, k.col), sh.value(k.row, k.col)))
                })
                .collect();
            let results: Vec<(usize, u32, u32, FValue)> = {
                let mut calc = Calc::new(wb);
                formulas
                    .iter()
                    .map(|&(si, r, c)| (si, r, c, calc.cell_value(si, r, c)))
                    .collect()
            };
            for sh in &mut wb.sheets {
                sh.spill_shapes.clear();
                let old: Vec<_> = sh.spilled.drain().collect();
                for k in old {
                    sh.set(k.row, k.col, Cell::default());
                }
            }
            super::super::write_back(wb, results);
            let after: BTreeMap<CellKey, Value> = wb
                .sheets
                .iter()
                .enumerate()
                .flat_map(|(si, sh)| {
                    sh.spilled
                        .iter()
                        .map(move |k| ((si, k.row, k.col), sh.value(k.row, k.col)))
                })
                .collect();
            if before == after {
                break;
            }
        }
    }

    fn assert_workbooks_calc_equal(actual: &Workbook, expected: &Workbook, ctx: &str) {
        assert_eq!(actual.sheets.len(), expected.sheets.len(), "{ctx}");
        for si in 0..actual.sheets.len() {
            assert_eq!(
                actual.sheets[si].spill_shapes, expected.sheets[si].spill_shapes,
                "{ctx} sheet {si} spill_shapes mismatch"
            );
            assert_eq!(
                actual.sheets[si].spilled, expected.sheets[si].spilled,
                "{ctx} sheet {si} spilled set mismatch"
            );
            let mut coords: Vec<(u32, u32)> = actual.sheets[si]
                .iter_views()
                .map(|(k, _)| (k.row, k.col))
                .chain(expected.sheets[si].iter_views().map(|(k, _)| (k.row, k.col)))
                .collect();
            coords.sort_unstable();
            coords.dedup();
            for (r, c) in coords {
                assert_eq!(
                    actual.sheets[si].value(r, c),
                    expected.sheets[si].value(r, c),
                    "{ctx} sheet {si} cell ({r},{c}) mismatch"
                );
            }
        }
    }

    #[test]
    fn parallel_dynamic_arrays_adopt_worker_results_without_serial_recomputation() {
        let mut wb = build_dynamic_array_parity_workbook();
        let mut keys: Vec<CellKey> = wb
            .sheets
            .iter()
            .enumerate()
            .flat_map(|(si, sh)| sh.formula_cells().map(move |(k, _)| (si, k.row, k.col)))
            .collect();
        keys.sort_unstable();

        // 1. Direct `evaluate_with_workers` check: all dynamic array formulas (FILTER, UNIQUE,
        //    TEXTSPLIT, multi-col XLOOKUP, <=16-cell arrays, CSE, statically blocked #SPILL!)
        //    and scalar anchor consumers must complete in workers with ZERO pending array slots.
        let progress = AtomicUsize::new(0);
        let ctx = EvalCtx::from_workbook(&wb);
        let batch =
            evaluate_with_workers(&wb, &keys, None, None, None, ctx, None, Some(&progress), 4)
                .unwrap();
        let pending_set: HashSet<CellKey> = batch.pending.iter().map(|&i| keys[i]).collect();
        assert_eq!(
            progress.load(Ordering::Relaxed),
            keys.len() - batch.pending.len()
        );

        let mut serial = Calc::new_worker(&wb, ctx, None, None);
        let mut parallel_array_count = 0usize;
        for (slot, &(si, r, c)) in keys.iter().enumerate() {
            let src = wb.sheet(si).formula_of(r, c).unwrap();
            if !src.contains('#') {
                assert!(
                    !pending_set.contains(&(si, r, c)),
                    "non-spill-ref formula at ({si},{r},{c}) `{src}` should complete in parallel"
                );
                let expected = serial.cell_value(si, r, c);
                assert_eq!(
                    batch.values[slot].3, expected,
                    "parallel vs serial mismatch at ({si},{r},{c}) `{src}`"
                );
                if matches!(batch.values[slot].3, FValue::Array(_)) {
                    parallel_array_count += 1;
                }
            }
        }
        drop(serial);
        assert!(
            parallel_array_count >= 400,
            "expected >=400 worker-computed FValue::Array results, got {parallel_array_count}"
        );

        // 2. Full `recalc_all_force` parity vs serial oracle + zero serial array recomputation.
        let mut oracle = wb.clone();
        recalc_serial_oracle(&mut oracle);

        super::super::reset_test_sched_array_stats();
        recalc_all_force(&mut wb);
        let (adopted_arrays, _pending_evals, pending_serial_arrays) =
            super::super::test_sched_array_stats();

        assert_workbooks_calc_equal(&wb, &oracle, "full recalc_all_force");
        if pool::max_workers() >= 2 {
            assert!(
                adopted_arrays >= 400,
                "recalc_all_force should adopt worker-computed arrays, got {adopted_arrays}"
            );
            assert_eq!(
                pending_serial_arrays, 0,
                "recalc_all_force must not serially recompute worker-computed arrays"
            );
        }
        // Spot-check Empty -> 0.0 inside FILTER array (Src!C1 was blank since 0 % 7 == 0)
        // Row 24 (i=2) filters G2 -> Src row 2 has C3 = 30; row 36 (i=3) filters G3 -> Src row 63 (63%7==0) is blank -> 0.0!
        assert_eq!(wb.sheet(1).value(600, 0), Value::Error(super::super::ErrKind::Spill));
        assert_eq!(wb.sheet(1).value(600, 2), Value::Error(super::super::ErrKind::Spill));
        assert_eq!(wb.sheet(1).value(600, 3), Value::Error(super::super::ErrKind::Spill));
        assert_eq!(wb.sheet(1).value(610, 1), Value::Number(100.0));
        assert_eq!(wb.sheet(1).value(611, 1), Value::Number(101.0));
        assert_eq!(wb.sheet(1).value(611, 0), Value::Error(super::super::ErrKind::Spill));
        assert_eq!(wb.sheet(1).value(620, 2), Value::Number(153.0));
    }

    #[test]
    fn parallel_dynamic_arrays_incremental_dirty_and_cancel_preserve_semantics() {
        let mut wb = build_dynamic_array_parity_workbook();
        recalc_all_force(&mut wb);
        let deps = Deps::build_after_recalc(&wb);

        // Edit multiple source rows affecting FILTER, UNIQUE, TEXTSPLIT, multi-col XLOOKUP,
        // <=16-cell array formulas, anchor consumers, tail consumers, and A1# spill refs.
        let mut seeds = Vec::new();
        for r in 0..40u32 {
            wb.sheet_mut(0).set(
                r,
                4,
                Cell {
                    value: Value::Number(9000.0 + r as f64),
                    formula: None,
                },
            );
            seeds.push((0, r, 4));
            wb.sheet_mut(0).set(
                r,
                8,
                Cell {
                    value: Value::Text(if r % 2 == 0 {
                        format!("X{r},Y{r}")
                    } else {
                        format!("ONE_{r}")
                    }
                    .into()),
                    formula: None,
                },
            );
            seeds.push((0, r, 8));
        }
        // Change Src!A1 from "G0" to "ONLY_ONE" -> causes FILTER("ONLY_ONE") to grow from 1x2 to 2x2
        // and UNIQUE to reflect updated keys!
        wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("ONLY_ONE".into()),
                formula: None,
            },
        );
        seeds.push((0, 0, 0));

        // 1. Cancellation check before mutation: cancelled dirty recalc leaves snapshot unchanged.
        let mut wb_cancel = wb.clone();
        let cancel_flag = AtomicBool::new(true);
        assert!(!super::super::recalc_dirty_cancelable(
            &mut wb_cancel,
            &deps,
            &seeds,
            &cancel_flag
        ));
        assert_eq!(wb_cancel.sheet(1).value(0, 0), wb.sheet(1).value(0, 0));

        // 2. Full incremental dirty recalc vs fresh serial oracle.
        let mut oracle = wb.clone();
        recalc_all_force(&mut oracle);

        super::super::reset_test_sched_array_stats();
        let evaluated = recalc_dirty(&mut wb, &deps, &seeds);
        let (adopted_arrays, _pending_evals, pending_serial_arrays) =
            super::super::test_sched_array_stats();

        assert!(evaluated > 0);
        assert_workbooks_calc_equal(&wb, &oracle, "incremental recalc_dirty");
        if pool::max_workers() >= 2 {
            assert!(
                adopted_arrays >= 100,
                "recalc_dirty should adopt parallel worker-computed arrays, got {adopted_arrays}"
            );
            assert_eq!(
                pending_serial_arrays, 0,
                "recalc_dirty must not serially recompute worker-computed arrays"
            );
        }
    }

    #[test]
    fn mixed_large_scalar_and_pending_array_handoff_runs_parallel_once() {
        // Exercises the full `scalar_batch` (>=4096 formulas) -> `dependency_batch` handoff:
        // 4,200 independent scalars solved by `scalar_batch`, plus 160 `<=16`-cell array formulas
        // and 160 multi-col `XLOOKUP`s left in `pending` that `estimate_workload` must sample
        // from `initial.pending` (not the already-solved scalars) and evaluate 1x in parallel.
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets.push(Sheet::new("Calc"));
        {
            let data = wb.sheet_mut(0);
            for r in 0..4_200u32 {
                data.set(r, 0, Cell { value: Value::Number((r + 1) as f64), formula: None });
            }
            for r in 0..160u32 {
                data.set(
                    r,
                    1,
                    Cell {
                        value: Value::Text(format!("ID{r:03}").into()),
                        formula: None,
                    },
                );
                for j in 0..4u32 {
                    data.set(
                        r,
                        2 + j,
                        Cell {
                            value: Value::Number((r * 10 + j + 1) as f64),
                            formula: None,
                        },
                    );
                }
            }
        }
        {
            let sh = wb.sheet_mut(1);
            for r in 0..4_200u32 {
                let row1 = r + 1;
                set_formula(sh, r, 0, &format!("=Data!A{row1}*3"), FValue::Empty);
            }
            for r in 0..160u32 {
                let row1 = r + 1;
                // <=16-cell array formula: skipped by scalar_batch, solved once in dependency_batch.
                set_formula(sh, r, 2, &format!("=Data!C{row1}:F{row1}*2"), FValue::Empty);
                // Multi-col XLOOKUP (1x4): skipped by scalar_batch, solved once in dependency_batch.
                set_formula(
                    sh,
                    r,
                    8,
                    &format!("=XLOOKUP(\"ID{r:03}\",Data!$B$1:$B$160,Data!$C$1:$F$160)"),
                    FValue::Empty,
                );
                // Downstream scalar consumer of the XLOOKUP anchor cell.
                set_formula(sh, r, 13, &format!("=I{row1}+C{row1}"), FValue::Empty);
            }
        }
        let mut oracle = wb.clone();
        recalc_serial_oracle(&mut oracle);

        super::super::reset_test_sched_array_stats();
        recalc_all_force(&mut wb);
        let (adopted_arrays, _pending_evals, pending_serial_arrays) =
            super::super::test_sched_array_stats();

        assert_workbooks_calc_equal(&wb, &oracle, "mixed scalar_batch + dependency_batch handoff");
        if pool::max_workers() >= 2 {
            assert_eq!(
                adopted_arrays, 320,
                "all 320 array formulas (160 <=16-cell + 160 XLOOKUP) must be adopted from parallel workers"
            );
            assert_eq!(
                pending_serial_arrays, 0,
                "zero dynamic arrays should fall back to serial evaluation"
            );
        }
    }

    #[test]
    fn pf_track2_plan_build_aborts_before_quadratic_virtual_alloc_and_shares_single_range() {
        // Case A: 8,000 rows of expanding formula-backed ranges `=SUM($A$1:A{r})` where A is a
        // formula column. Without pre-count + atomic budget abort, building virtual members would
        // allocate ~32M entries (O(N^2)). With the budget check, `Plan::build` aborts immediately
        // once `edge_limit = (n_real * 16).max(200_000)` is exceeded, with bounded allocations.
        let n = 8_000u32;
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            for r in 0..n {
                set_formula(sh, r, 0, "=1", FValue::Empty);
                set_formula(sh, r, 1, &format!("=SUM($A$1:A{})", r + 1), FValue::Empty);
            }
        }
        let mut keys: Vec<CellKey> = Vec::with_capacity((n as usize) * 2);
        for r in 0..n {
            keys.push((0, r, 0));
            keys.push((0, r, 1));
        }
        let init = vec![None; keys.len()];
        let mut stats = (0usize, false);
        let plan = Plan::build_with_budget_stats(&wb, &keys, &init, 4, None, Some(&mut stats));
        let (allocs, aborted_early) = stats;
        assert!(plan.is_none(), "expanding formula-backed range must abort Plan::build early");
        assert!(
            aborted_early,
            "Plan::build must record early budget abort before allocating full O(N^2) virtual edges"
        );
        let edge_limit = (keys.len().saturating_mul(24)).clamp(16_384, 8_388_608);
        assert!(
            allocs <= edge_limit + 64_000,
            "virtual member allocations ({allocs}) exceeded bounded budget ({edge_limit})"
        );

        // Full recalculation still computes exact prefix sums via fallback.
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(1.0));
        assert_eq!(wb.sheet(0).value(99, 1), Value::Number(100.0));
        assert_eq!(wb.sheet(0).value(n - 1, 1), Value::Number(n as f64));

        // Case B: 3,000 rows sharing ONE identical large formula-backed range `=SUM($A$1:$A$3000)`
        // must deduplicate via single-flight `SharedVCache` and NOT falsely abort!
        let m = 3_000u32;
        let mut wb_shared = Workbook::new_blank();
        {
            let sh = wb_shared.sheet_mut(0);
            for r in 0..m {
                set_formula(sh, r, 0, &format!("={}", r + 1), FValue::Empty);
                set_formula(sh, r, 1, &format!("=SUM($A$1:$A${m})+{r}"), FValue::Empty);
            }
        }
        let mut keys_b: Vec<CellKey> = Vec::with_capacity((m as usize) * 2);
        for r in 0..m {
            keys_b.push((0, r, 0));
            keys_b.push((0, r, 1));
        }
        let init_b = vec![None; keys_b.len()];
        let plan_b = Plan::build(&wb_shared, &keys_b, &init_b, 4, None);
        assert!(
            plan_b.is_some(),
            "shared identical large range must reuse single virtual node without false abort"
        );
        recalc_all_force(&mut wb_shared);
        let expected_sum = (m as f64) * ((m + 1) as f64) / 2.0;
        assert_eq!(wb_shared.sheet(0).value(0, 1), Value::Number(expected_sum));
        assert_eq!(
            wb_shared.sheet(0).value(m - 1, 1),
            Value::Number(expected_sum + (m - 1) as f64)
        );
    }

    #[test]
    fn ocr_m17_active_guard_panic_does_not_deadlock_pool() {
        let queue_mu = Mutex::new(DagQueue {
            heavy: Vec::new(),
            ready: vec![0, 1],
            active: 0,
            aborted: false,
        });
        let queue_cv = Condvar::new();
        let aborted_flag = AtomicBool::new(false);
        let workers = pool::max_workers().clamp(2, 4);

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pool::run_parallel(workers, |tid| {
                let mut active_guard = ActiveGuard {
                    queue_mu: &queue_mu,
                    queue_cv: &queue_cv,
                    aborted_flag: &aborted_flag,
                    is_active: false,
                };
                let slot = {
                    let mut q = queue_mu.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if q.aborted || aborted_flag.load(Ordering::Acquire) {
                            queue_cv.notify_all();
                            return;
                        }
                        if let Some(s) = q.ready.pop() {
                            active_guard.activate(&mut q);
                            break s;
                        }
                        if q.active == 0 {
                            queue_cv.notify_all();
                            return;
                        }
                        q = queue_cv.wait(q).unwrap_or_else(|e| e.into_inner());
                    }
                };
                if slot == 1 {
                    panic!("simulated worker panic while active (tid={tid})");
                }
                // Wait briefly so sibling panic happens while this worker is parked on queue_cv.
                let mut q = queue_mu.lock().unwrap_or_else(|e| e.into_inner());
                active_guard.deactivate(&mut q);
                while !q.aborted && q.active > 0 {
                    q = queue_cv.wait(q).unwrap_or_else(|e| e.into_inner());
                }
                queue_cv.notify_all();
            });
        }));

        assert!(res.is_err(), "simulated worker panic must propagate cleanly");
        assert!(aborted_flag.load(Ordering::Acquire));
        let q = queue_mu.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(q.active, 0, "ActiveGuard must decrement q.active on unwind");
        assert!(q.aborted, "ActiveGuard must mark queue aborted on unwind");
        drop(q);

        // Verify the persistent pool remains completely healthy after a worker panic.
        let ran = AtomicUsize::new(0);
        pool::run_parallel(workers, |_| {
            ran.fetch_add(1, Ordering::Relaxed);
        });
        assert!(ran.load(Ordering::Relaxed) >= 1);
    }

    #[test]
    fn ocr_now_snapshot_propagates_to_pool_workers() {
        let sentinel = 45678.25f64;
        let mut wb = Workbook::new_blank();
        let n = 1_200u32;
        {
            let sh = wb.sheet_mut(0);
            for r in 0..n {
                sh.set(r, 0, Cell { value: Value::Number((r + 1) as f64), formula: None });
                let expr = if r % 2 == 0 {
                    format!("=IF(A{}>0,NOW(),0)", r + 1)
                } else {
                    format!("=IF(A{}>0,TODAY(),0)", r + 1)
                };
                set_formula(sh, r, 1, &expr, FValue::Empty);
            }
        }
        let keys: Vec<CellKey> = (0..n).map(|r| (0, r, 1)).collect();
        let mut ctx = EvalCtx::for_workbook(wb.date_system);
        ctx.now_snapshot = Some(sentinel);
        let shared = SharedCalcCaches::default();
        let batch = evaluate_with_workers(
            &wb,
            &keys,
            None,
            None,
            Some(&shared),
            ctx,
            None,
            None,
            pool::max_workers().max(2),
        )
        .expect("parallel batch should run on 1200 NOW()/TODAY() cells");
        assert!(batch.pending.is_empty());
        for (_, r, _, v) in &batch.values {
            let expected = if r % 2 == 0 {
                sentinel
            } else {
                sentinel.floor()
            };
            assert_eq!(
                *v,
                FValue::Number(expected),
                "worker must observe propagated ctx.now_snapshot={sentinel} at row {r}"
            );
        }
    }
}

#[cfg(test)]
mod m5p3a_tests {
    use super::*;
    use crate::formula::set_formula;
    use crate::{Cell, Value};

    fn build_parallel_sheet(cols: u32, rows: u32) -> (Workbook, Vec<CellKey>) {
        let mut wb = Workbook::new_blank();
        let mut keys = Vec::with_capacity((cols * rows) as usize);
        {
            let sh = wb.sheet_mut(0);
            for r in 0..rows {
                sh.set(
                    r,
                    0,
                    Cell {
                        value: Value::Number((r + 1) as f64),
                        formula: None,
                    },
                );
            }
            for c in 1..=cols {
                let col_lbl = crate::model::col_label(c);
                for r in 0..rows {
                    let fx = if r == 0 {
                        format!("=A1+{c}")
                    } else {
                        format!("={col_lbl}{r}+A{}", r + 1)
                    };
                    set_formula(sh, r, c, &fx, FValue::Empty);
                    keys.push((0, r, c));
                }
            }
        }
        keys.sort_unstable();
        (wb, keys)
    }

    // #149: parallel recalc progress publication must never overwrite `done` backwards within a stage
    #[test]
    fn m5p3a_149_parallel_progress_publication_never_regresses() {
        // 1. Code-path monotonicity check: workers inside `evaluate_with_workers` must not
        //    publish progress with plain non-monotonic `d.store(...)` / `done.store(...)`.
        let src = include_str!("dependency_batch.rs");
        let prod = src
            .split("mod tests {")
            .next()
            .expect("production source before tests");
        let eval_fn = prod
            .split("fn evaluate_with_workers")
            .nth(1)
            .expect("evaluate_with_workers body");
        let worker_closure = eval_fn
            .split("pool::run_parallel(")
            .nth(1)
            .and_then(|rest| rest.split("let (w_cells, w_heads, w_hits)").next())
            .expect("pool::run_parallel worker closure");
        assert!(
            !worker_closure.contains("d.store(") && !worker_closure.contains("done.store("),
            "parallel workers must publish progress monotonically (e.g. fetch_max / fetch_add), not plain store overwrite"
        );

        // 2. Deterministic 2-thread Barrier reverse-order publication test:
        //    Thread A claims 64 and pauses; Thread B claims and publishes 128; Thread A then
        //    publishes stale 64 and must NOT regress `done` below 128.
        {
            let completed_total = AtomicUsize::new(0);
            let done = AtomicUsize::new(0);
            let claimed_a = std::sync::Barrier::new(2);
            let published_b = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                let t_a = s.spawn(|| {
                    let stale_a = completed_total.fetch_add(64, Ordering::Relaxed) + 64;
                    assert_eq!(stale_a, 64);
                    claimed_a.wait();
                    published_b.wait();
                    assert_eq!(done.load(Ordering::Relaxed), 128);
                    publish_progress_value(Some(&done), stale_a);
                    assert_eq!(
                        done.load(Ordering::Relaxed),
                        128,
                        "stale out-of-order publication must never move progress backwards"
                    );
                });
                let t_b = s.spawn(|| {
                    claimed_a.wait();
                    publish_progress(&completed_total, Some(&done), 64);
                    assert_eq!(done.load(Ordering::Relaxed), 128);
                    published_b.wait();
                });
                t_a.join().expect("thread A");
                t_b.join().expect("thread B");
            });
            assert_eq!(done.load(Ordering::Relaxed), 128);
        }

        // 3. Real multi-worker execution with concurrent observer verifying monotonicity within
        //    a stage, followed by cross-stage reset into a smaller stage.
        let (wb1, keys1) = build_parallel_sheet(8, 400); // 3,200 formulas
        let progress = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let obs_progress = Arc::clone(&progress);
        let obs_stop = Arc::clone(&stop);
        let observer = std::thread::spawn(move || {
            let mut max_seen = 0usize;
            let mut regression = None;
            while !obs_stop.load(Ordering::Relaxed) {
                let cur = obs_progress.load(Ordering::Relaxed);
                if cur < max_seen {
                    regression = Some((max_seen, cur));
                    break;
                }
                max_seen = cur;
            }
            let cur = obs_progress.load(Ordering::Relaxed);
            if cur < max_seen && regression.is_none() {
                regression = Some((max_seen, cur));
            }
            regression
        });

        let ctx1 = EvalCtx::from_workbook(&wb1);
        let batch1 = evaluate_with_workers(
            &wb1,
            &keys1,
            None,
            None,
            None,
            ctx1,
            None,
            Some(&progress),
            4,
        )
        .expect("stage 1 should execute in parallel");
        stop.store(true, Ordering::Relaxed);
        let reg1 = observer.join().expect("observer thread");
        assert_eq!(reg1, None, "stage 1 progress regressed: {reg1:?}");
        assert_eq!(
            progress.load(Ordering::Relaxed),
            keys1.len() - batch1.pending.len()
        );

        // Cross-stage reset into a smaller stage (1,400 formulas < 3,200)
        progress.store(0, Ordering::Relaxed);
        let (wb2, keys2) = build_parallel_sheet(4, 350);
        let stop2 = Arc::new(AtomicBool::new(false));
        let obs_progress2 = Arc::clone(&progress);
        let obs_stop2 = Arc::clone(&stop2);
        let observer2 = std::thread::spawn(move || {
            let mut max_seen = 0usize;
            let mut regression = None;
            while !obs_stop2.load(Ordering::Relaxed) {
                let cur = obs_progress2.load(Ordering::Relaxed);
                if cur < max_seen {
                    regression = Some((max_seen, cur));
                    break;
                }
                max_seen = cur;
            }
            regression
        });

        let ctx2 = EvalCtx::from_workbook(&wb2);
        let batch2 = evaluate_with_workers(
            &wb2,
            &keys2,
            None,
            None,
            None,
            ctx2,
            None,
            Some(&progress),
            4,
        )
        .expect("stage 2 should execute in parallel");
        stop2.store(true, Ordering::Relaxed);
        let reg2 = observer2.join().expect("observer2 thread");
        assert_eq!(reg2, None, "stage 2 progress regressed: {reg2:?}");
        assert_eq!(
            progress.load(Ordering::Relaxed),
            keys2.len() - batch2.pending.len()
        );
        assert!(progress.load(Ordering::Relaxed) < keys1.len());

        // Cross-stage reset even when caller reuses a higher previous-stage count
        progress.store(keys1.len() + 999, Ordering::Relaxed);
        let batch3 = evaluate_with_workers(
            &wb2,
            &keys2,
            None,
            None,
            None,
            EvalCtx::from_workbook(&wb2),
            None,
            Some(&progress),
            4,
        )
        .expect("stage 3 should execute in parallel");
        assert_eq!(
            progress.load(Ordering::Relaxed),
            keys2.len() - batch3.pending.len()
        );
    }
}
