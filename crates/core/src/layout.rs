//! 行列尺寸与隐藏区间索引：
//! - `HiddenIndices` 采用有序合并闭区间 `Vec<(u32, u32)>`（连续隐藏 95 万行仅占 1 条 8 字节区间），
//!   支持 `O(log K)` 包含/区间相交查询、`O(K)` 区间对称差，并保持 `.iter().copied()` 兼容。
//! - `Axis` 采用段合并 `Span` 表（相邻同尺寸/隐藏项合并为单段 `Span`），支持单次二分 `index_at`、
//!   `next_visible` / `prev_visible`、`zero_size_revision()` 独立版本号与 `O(spans)` 快速缩放。

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

fn layout_revision() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

const STATIC_INDEX_CAP: usize = 1_048_577;

/// Lazily initialized read-only index table so legacy `.iter().copied()` / `.entries()`
/// callers can receive `&'a u32` without storing per-row nodes in `HiddenIndices` or `Axis`.
#[inline]
fn static_index_ref(i: u32) -> Option<&'static u32> {
    if (i as usize) >= STATIC_INDEX_CAP {
        return None;
    }
    static TABLE: OnceLock<Box<[u32]>> = OnceLock::new();
    let slice = TABLE.get_or_init(|| (0..STATIC_INDEX_CAP as u32).collect::<Vec<u32>>().into_boxed_slice());
    Some(&slice[i as usize])
}

#[inline]
fn resolve_index_ref(i: u32, overflow: &[u32]) -> &u32 {
    if let Some(r) = static_index_ref(i) {
        r
    } else {
        let pos = overflow.binary_search(&i).expect("overflow index registered");
        &overflow[pos]
    }
}

fn build_overflow_from_intervals(intervals: &[(u32, u32)]) -> Vec<u32> {
    let mut out = Vec::new();
    for &(lo, hi) in intervals {
        if (hi as usize) >= STATIC_INDEX_CAP {
            let start = lo.max(STATIC_INDEX_CAP as u32);
            out.extend(start..=hi);
        }
    }
    out
}

fn coalesce_sorted_intervals(mut raw: Vec<(u32, u32)>) -> (Vec<(u32, u32)>, usize) {
    raw.retain(|&(lo, hi)| lo <= hi);
    if raw.is_empty() {
        return (Vec::new(), 0);
    }
    raw.sort_unstable_by_key(|&(lo, _)| lo);
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(raw.len());
    for (lo, hi) in raw {
        if let Some(last) = merged.last_mut()
            && lo <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(hi);
        } else {
            merged.push((lo, hi));
        }
    }
    let len = merged
        .iter()
        .map(|&(lo, hi)| (hi - lo) as usize + 1)
        .sum();
    (merged, len)
}

fn indices_to_intervals(mut vals: Vec<u32>) -> (Vec<(u32, u32)>, usize) {
    if vals.is_empty() {
        return (Vec::new(), 0);
    }
    vals.sort_unstable();
    vals.dedup();
    let len = vals.len();
    let mut intervals: Vec<(u32, u32)> = Vec::new();
    for v in vals {
        if let Some(last) = intervals.last_mut()
            && v == last.1 + 1
        {
            last.1 = v;
        } else {
            intervals.push((v, v));
        }
    }
    (intervals, len)
}

/// A snapshot shares sorted closed intervals `[start, end]` of hidden row/column indices.
#[derive(Clone, Debug)]
pub struct HiddenIndices {
    intervals: Arc<Vec<(u32, u32)>>,
    overflow: Arc<Vec<u32>>,
    /// Lazily materialized only if legacy code explicitly dereferences `*hidden_rows` as `HashSet<u32>`.
    /// All inherent interval methods leave this uninitialized (`0` bytes).
    lazy_set: Arc<OnceLock<HashSet<u32>>>,
    len: usize,
    revision: u64,
}

impl Default for HiddenIndices {
    fn default() -> Self {
        static EMPTY_INTERVALS: OnceLock<Arc<Vec<(u32, u32)>>> = OnceLock::new();
        static EMPTY_OVERFLOW: OnceLock<Arc<Vec<u32>>> = OnceLock::new();
        static EMPTY_SET: OnceLock<Arc<OnceLock<HashSet<u32>>>> = OnceLock::new();
        Self {
            intervals: EMPTY_INTERVALS.get_or_init(|| Arc::new(Vec::new())).clone(),
            overflow: EMPTY_OVERFLOW.get_or_init(|| Arc::new(Vec::new())).clone(),
            lazy_set: EMPTY_SET
                .get_or_init(|| Arc::new(OnceLock::from(HashSet::new())))
                .clone(),
            len: 0,
            revision: layout_revision(),
        }
    }
}

impl From<HashSet<u32>> for HiddenIndices {
    fn from(indices: HashSet<u32>) -> Self {
        if indices.is_empty() {
            return Self::default();
        }
        let (intervals, len) = indices_to_intervals(indices.into_iter().collect());
        let overflow = build_overflow_from_intervals(&intervals);
        Self {
            intervals: Arc::new(intervals),
            overflow: Arc::new(overflow),
            lazy_set: Arc::new(OnceLock::new()),
            len,
            revision: layout_revision(),
        }
    }
}

impl From<Vec<(u32, u32)>> for HiddenIndices {
    fn from(raw: Vec<(u32, u32)>) -> Self {
        Self::from_intervals(raw)
    }
}

impl FromIterator<u32> for HiddenIndices {
    fn from_iter<T: IntoIterator<Item = u32>>(iter: T) -> Self {
        let vals: Vec<u32> = iter.into_iter().collect();
        if vals.is_empty() {
            return Self::default();
        }
        let (intervals, len) = indices_to_intervals(vals);
        let overflow = build_overflow_from_intervals(&intervals);
        Self {
            intervals: Arc::new(intervals),
            overflow: Arc::new(overflow),
            lazy_set: Arc::new(OnceLock::new()),
            len,
            revision: layout_revision(),
        }
    }
}

impl std::ops::Deref for HiddenIndices {
    type Target = HashSet<u32>;
    fn deref(&self) -> &Self::Target {
        self.lazy_set.get_or_init(|| {
            let mut set = HashSet::with_capacity(self.len);
            for &(lo, hi) in self.intervals.iter() {
                set.extend(lo..=hi);
            }
            set
        })
    }
}

impl PartialEq for HiddenIndices {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision
            || (self.len == other.len && self.intervals == other.intervals)
    }
}

impl Eq for HiddenIndices {}

impl PartialEq<HashSet<u32>> for HiddenIndices {
    fn eq(&self, other: &HashSet<u32>) -> bool {
        self.len == other.len() && self.intervals.iter().all(|&(lo, hi)| (lo..=hi).all(|v| other.contains(&v)))
    }
}

/// Counts each interval allocation just once across undo snapshots, even when
/// several sheets or axes still refer to a single copy-on-write vector.
#[derive(Default)]
pub(crate) struct LayoutBytes(std::collections::HashSet<usize>);

impl LayoutBytes {
    fn allocation<T>(&mut self, values: &Arc<Vec<T>>) -> usize {
        if values.capacity() > 0 && self.0.insert(Arc::as_ptr(values) as usize) {
            values.capacity() * std::mem::size_of::<T>()
        } else {
            0
        }
    }

    pub(crate) fn axis(&mut self, axis: &Axis) -> usize {
        self.allocation(&axis.spans) + self.allocation(&axis.overflow_ids)
    }

    pub(crate) fn indices(&mut self, rows: &HiddenIndices) -> usize {
        self.allocation(&rows.intervals) + self.allocation(&rows.overflow)
    }
}

impl HiddenIndices {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_intervals(raw: impl IntoIterator<Item = (u32, u32)>) -> Self {
        let (intervals, len) = coalesce_sorted_intervals(raw.into_iter().collect());
        if intervals.is_empty() {
            return Self::default();
        }
        let overflow = build_overflow_from_intervals(&intervals);
        Self {
            intervals: Arc::new(intervals),
            overflow: Arc::new(overflow),
            lazy_set: Arc::new(OnceLock::new()),
            len,
            revision: layout_revision(),
        }
    }

    #[inline]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn intervals(&self) -> &[(u32, u32)] {
        &self.intervals
    }

    #[inline]
    pub fn contains(&self, value: &u32) -> bool {
        let pos = self.intervals.partition_point(|&(lo, _)| lo <= *value);
        pos > 0 && *value <= self.intervals[pos - 1].1
    }

    /// O(log intervals) range overlap test for `[start, end]`.
    #[inline]
    pub fn intersects_range(&self, start: u32, end: u32) -> bool {
        if start > end || self.intervals.is_empty() {
            return false;
        }
        let pos = self.intervals.partition_point(|&(lo, _)| lo <= end);
        pos > 0 && self.intervals[pos - 1].1 >= start
    }

    /// O(log intervals) full range coverage test: returns `true` if `start > end`
    /// or every index in `start..=end` is hidden.
    #[inline]
    pub fn covers_range(&self, start: u32, end: u32) -> bool {
        if start > end {
            return true;
        }
        if self.intervals.is_empty() {
            return false;
        }
        let pos = self.intervals.partition_point(|&(lo, _)| lo <= start);
        pos > 0 && self.intervals[pos - 1].1 >= end
    }

    pub fn clear(&mut self) {
        if self.len == 0 {
            return;
        }
        *self = Self::default();
    }

    fn invalidate_lazy_set(&mut self) {
        // Another snapshot can still initialize a shared, currently empty OnceLock.
        if let Some(cache) = Arc::get_mut(&mut self.lazy_set) {
            cache.take();
        } else {
            self.lazy_set = Arc::new(OnceLock::new());
        }
    }

    fn refresh_meta(&mut self) {
        self.len = self
            .intervals
            .iter()
            .map(|&(lo, hi)| (hi - lo) as usize + 1)
            .sum();
        let has_overflow = self.intervals.last().is_some_and(|&(_, hi)| (hi as usize) >= STATIC_INDEX_CAP);
        if has_overflow {
            self.overflow = Arc::new(build_overflow_from_intervals(&self.intervals));
        } else if !self.overflow.is_empty() {
            self.overflow = Arc::new(Vec::new());
        }
        self.invalidate_lazy_set();
        self.revision = layout_revision();
    }

    pub fn insert(&mut self, value: u32) -> bool {
        if self.contains(&value) {
            return false;
        }
        self.insert_range(value, value);
        true
    }

    pub fn insert_range(&mut self, start: u32, end: u32) {
        if start > end {
            return;
        }
        let pos = self.intervals.partition_point(|&(lo, _)| lo <= end);
        if pos > 0 {
            let (lo, hi) = self.intervals[pos - 1];
            if lo <= start && end <= hi {
                return;
            }
        }
        // O(1) amortized fast path for strictly ascending / contiguous tail insertions
        // (avoids O(K^2 log K) Vec clone + sort on sequential row-hiding loops).
        if let Some(&(_, last_hi)) = self.intervals.last() {
            if start > last_hi {
                let added = (end - start) as usize + 1;
                let ivs = Arc::make_mut(&mut self.intervals);
                if last_hi.saturating_add(1) == start {
                    ivs.last_mut().unwrap().1 = end;
                } else {
                    ivs.push((start, end));
                }
                self.len += added;
                if (end as usize) >= STATIC_INDEX_CAP {
                    self.overflow = Arc::new(build_overflow_from_intervals(&self.intervals));
                }
                self.invalidate_lazy_set();
                self.revision = layout_revision();
                return;
            }
        } else {
            let ivs = Arc::make_mut(&mut self.intervals);
            ivs.push((start, end));
            self.len = (end - start) as usize + 1;
            if (end as usize) >= STATIC_INDEX_CAP {
                self.overflow = Arc::new(build_overflow_from_intervals(&self.intervals));
            }
            self.invalidate_lazy_set();
            self.revision = layout_revision();
            return;
        }

        // General interior insert: merge only the overlapping/adjacent slice in place.
        let first = self
            .intervals
            .partition_point(|&(_, hi)| hi.saturating_add(1) < start);
        let after = first
            + self.intervals[first..]
                .partition_point(|&(lo, _)| lo <= end.saturating_add(1));
        let mut m_lo = start;
        let mut m_hi = end;
        let mut removed_len = 0usize;
        for &(lo, hi) in &self.intervals[first..after] {
            m_lo = m_lo.min(lo);
            m_hi = m_hi.max(hi);
            removed_len += (hi - lo) as usize + 1;
        }
        let added_len = (m_hi - m_lo) as usize + 1;
        let ivs = Arc::make_mut(&mut self.intervals);
        ivs.splice(first..after, std::iter::once((m_lo, m_hi)));
        self.len = self.len + added_len - removed_len;
        let has_overflow = self
            .intervals
            .last()
            .is_some_and(|&(_, hi)| (hi as usize) >= STATIC_INDEX_CAP);
        if has_overflow {
            self.overflow = Arc::new(build_overflow_from_intervals(&self.intervals));
        } else if !self.overflow.is_empty() {
            self.overflow = Arc::new(Vec::new());
        }
        self.invalidate_lazy_set();
        self.revision = layout_revision();
    }

    pub fn remove(&mut self, value: &u32) -> bool {
        if !self.contains(value) {
            return false;
        }
        self.remove_range(*value, *value);
        true
    }

    pub fn remove_range(&mut self, start: u32, end: u32) {
        if start > end || self.intervals.is_empty() {
            return;
        }
        let first = self.intervals.partition_point(|&(_, hi)| hi < start);
        if first >= self.intervals.len() || self.intervals[first].0 > end {
            return;
        }
        let after = first + self.intervals[first..].partition_point(|&(lo, _)| lo <= end);
        let mut removed_len = 0usize;
        let mut repl = [(0u32, 0u32); 2];
        let mut repl_len = 0usize;
        for &(lo, hi) in &self.intervals[first..after] {
            removed_len += (hi - lo) as usize + 1;
            if lo < start {
                repl[repl_len] = (lo, start - 1);
                repl_len += 1;
            }
            if hi > end {
                repl[repl_len] = (end + 1, hi);
                repl_len += 1;
            }
        }
        let mut kept_len = 0usize;
        for &(lo, hi) in &repl[..repl_len] {
            kept_len += (hi - lo) as usize + 1;
        }
        let ivs = Arc::make_mut(&mut self.intervals);
        ivs.splice(first..after, repl[..repl_len].iter().copied());
        self.len = self.len + kept_len - removed_len;
        let has_overflow = self
            .intervals
            .last()
            .is_some_and(|&(_, hi)| (hi as usize) >= STATIC_INDEX_CAP);
        if has_overflow {
            self.overflow = Arc::new(build_overflow_from_intervals(&self.intervals));
        } else if !self.overflow.is_empty() {
            self.overflow = Arc::new(Vec::new());
        }
        self.invalidate_lazy_set();
        self.revision = layout_revision();
    }

    /// Return sorted disjoint closed intervals in `[start, end]` that are NOT in `self` (`O(intervals)`).
    pub fn complement_in(&self, start: u32, end: u32) -> Vec<(u32, u32)> {
        if start > end {
            return Vec::new();
        }
        if self.intervals.is_empty() {
            return vec![(start, end)];
        }
        let mut out = Vec::new();
        let mut cur = start;
        let idx = self.intervals.partition_point(|&(_, hi)| hi < start);
        for &(lo, hi) in &self.intervals[idx..] {
            if lo > end {
                break;
            }
            if cur < lo {
                out.push((cur, lo - 1));
            }
            let Some(next) = hi.checked_add(1) else {
                return out;
            };
            cur = cur.max(next);
            if cur > end {
                return out;
            }
        }
        if cur <= end {
            out.push((cur, end));
        }
        out
    }

    /// Delete all indices inside sorted disjoint closed `del_intervals` and shift surviving
    /// intervals down in a single `O(self.intervals + del_intervals)` two-pointer pass.
    pub fn shift_delete_intervals(&mut self, del_intervals: &[(u32, u32)]) -> bool {
        if del_intervals.is_empty() || self.intervals.is_empty() {
            return false;
        }
        let first_del = del_intervals[0].0;
        if self.intervals.last().is_some_and(|&(_, hi)| hi < first_del) {
            return false;
        }
        let mut raw: Vec<(u32, u32)> = Vec::with_capacity(self.intervals.len());
        let mut di = 0usize;
        let mut deleted_before = 0u32;

        for &(mut lo, hi) in self.intervals.iter() {
            while di < del_intervals.len() && del_intervals[di].1 < lo {
                let (d_lo, d_hi) = del_intervals[di];
                deleted_before = deleted_before.saturating_add(d_hi - d_lo + 1);
                di += 1;
            }
            let mut cur_del_idx = di;
            let mut cur_shift = deleted_before;
            while cur_del_idx < del_intervals.len() {
                let (d_lo, d_hi) = del_intervals[cur_del_idx];
                if d_lo > hi {
                    break;
                }
                if lo < d_lo {
                    raw.push((lo - cur_shift, (d_lo - 1) - cur_shift));
                }
                cur_shift = cur_shift.saturating_add(d_hi - d_lo + 1);
                cur_del_idx += 1;
                let Some(next_lo) = d_hi.checked_add(1) else {
                    lo = u32::MAX;
                    break;
                };
                lo = next_lo;
                if lo > hi {
                    break;
                }
            }
            if lo <= hi {
                raw.push((lo - cur_shift, hi - cur_shift));
            }
            while di < del_intervals.len() && del_intervals[di].1 <= hi {
                let (d_lo, d_hi) = del_intervals[di];
                deleted_before = deleted_before.saturating_add(d_hi - d_lo + 1);
                di += 1;
            }
        }

        let (merged, _) = coalesce_sorted_intervals(raw);
        if merged == *self.intervals {
            return false;
        }
        self.intervals = Arc::new(merged);
        self.refresh_meta();
        true
    }

    /// Shift all hidden intervals in `O(intervals)` time for a structural insert or delete.
    pub fn shift_axis(&mut self, at: u32, n: u32, delete: bool) -> bool {
        self.shift_axis_bounded(at, n, delete, u32::MAX)
    }

    /// Shift all hidden intervals in `O(intervals)` time, dropping any shifted index `>= limit`.
    pub fn shift_axis_bounded(&mut self, at: u32, n: u32, delete: bool, limit: u32) -> bool {
        if n == 0 || self.intervals.is_empty() {
            return false;
        }
        if self.intervals.last().is_some_and(|&(_, hi)| hi < at) {
            return false;
        }
        let mut raw = Vec::with_capacity(self.intervals.len() + 1);
        if delete {
            let end_del = at.saturating_add(n);
            for &(lo, hi) in self.intervals.iter() {
                if hi < at {
                    if lo < limit {
                        raw.push((lo, hi.min(limit.saturating_sub(1))));
                    }
                } else if lo >= end_del {
                    let nlo = lo - n;
                    let nhi = hi - n;
                    if nlo < limit {
                        raw.push((nlo, nhi.min(limit.saturating_sub(1))));
                    }
                } else {
                    if lo < at && lo < limit {
                        raw.push((lo, (at - 1).min(limit.saturating_sub(1))));
                    }
                    if hi >= end_del && at < limit {
                        raw.push((at, (hi - n).min(limit.saturating_sub(1))));
                    }
                }
            }
        } else {
            for &(lo, hi) in self.intervals.iter() {
                if hi < at {
                    if lo < limit {
                        raw.push((lo, hi.min(limit.saturating_sub(1))));
                    }
                } else if lo >= at {
                    if let Some(nlo) = lo.checked_add(n)
                        && nlo < limit
                    {
                        let nhi = hi.saturating_add(n).min(limit.saturating_sub(1));
                        raw.push((nlo, nhi));
                    }
                } else {
                    if lo < limit {
                        raw.push((lo, (at - 1).min(limit.saturating_sub(1))));
                    }
                    if let Some(nlo) = at.checked_add(n)
                        && nlo < limit
                    {
                        let nhi = hi.saturating_add(n).min(limit.saturating_sub(1));
                        raw.push((nlo, nhi));
                    }
                }
            }
        }
        let (merged, _) = coalesce_sorted_intervals(raw);
        if merged == *self.intervals {
            return false;
        }
        self.intervals = Arc::new(merged);
        self.refresh_meta();
        true
    }

    /// Remap hidden intervals for multi-point non-deleting insertions (e.g. `MappedShift` subtotals)
    /// in `O(intervals + insertions * log(span))` without expanding Million-row intervals.
    pub fn remap_insertions(&mut self, map: impl Fn(u32) -> Option<u32>) -> bool {
        if self.intervals.is_empty() {
            return false;
        }
        fn split_interval(lo: u32, hi: u32, map: &impl Fn(u32) -> Option<u32>, out: &mut Vec<(u32, u32)>) {
            match (map(lo), map(hi)) {
                (None, None) => {}
                (Some(a), Some(b)) if b >= a && b - a == hi - lo => out.push((a, b)),
                _ if lo == hi => {
                    if let Some(a) = map(lo) {
                        out.push((a, a));
                    }
                }
                _ => {
                    let mid = lo + (hi - lo) / 2;
                    split_interval(lo, mid, map, out);
                    split_interval(mid + 1, hi, map, out);
                }
            }
        }
        let mut raw = Vec::with_capacity(self.intervals.len());
        for &(lo, hi) in self.intervals.iter() {
            split_interval(lo, hi, &map, &mut raw);
        }
        let (merged, _) = coalesce_sorted_intervals(raw);
        if merged == *self.intervals {
            return false;
        }
        self.intervals = Arc::new(merged);
        self.refresh_meta();
        true
    }

    pub fn retain(&mut self, mut f: impl FnMut(&u32) -> bool) {
        if self.is_empty() {
            return;
        }
        let mut changed = false;
        let mut next: Vec<(u32, u32)> = Vec::new();
        for &(lo, hi) in self.intervals.iter() {
            for v in lo..=hi {
                if f(&v) {
                    if let Some(last) = next.last_mut()
                        && v == last.1 + 1
                    {
                        last.1 = v;
                    } else {
                        next.push((v, v));
                    }
                } else {
                    changed = true;
                }
            }
        }
        if changed {
            self.intervals = Arc::new(next);
            self.refresh_meta();
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &u32> + '_ {
        let overflow = self.overflow.as_slice();
        self.intervals
            .iter()
            .flat_map(|&(lo, hi)| lo..=hi)
            .map(move |v| resolve_index_ref(v, overflow))
    }

    /// Compute the symmetric difference as merged intervals in `O(intervals_a + intervals_b)` time!
    pub fn symmetric_difference_intervals(&self, other: &Self) -> Vec<(u32, u32)> {
        if self.revision == other.revision {
            return Vec::new();
        }
        let a = self.intervals.as_slice();
        let b = other.intervals.as_slice();
        let mut i = 0usize;
        let mut j = 0usize;
        let mut cur_a: Option<(u32, u32)> = a.first().copied();
        let mut cur_b: Option<(u32, u32)> = b.first().copied();
        let mut out: Vec<(u32, u32)> = Vec::new();
        let mut push_interval = |lo: u32, hi: u32| {
            if lo > hi {
                return;
            }
            if let Some(last) = out.last_mut()
                && lo == last.1.saturating_add(1)
            {
                last.1 = hi;
            } else {
                out.push((lo, hi));
            }
        };

        while cur_a.is_some() || cur_b.is_some() {
            match (cur_a, cur_b) {
                (Some((a1, a2)), None) => {
                    push_interval(a1, a2);
                    i += 1;
                    cur_a = a.get(i).copied();
                }
                (None, Some((b1, b2))) => {
                    push_interval(b1, b2);
                    j += 1;
                    cur_b = b.get(j).copied();
                }
                (Some((a1, a2)), Some((b1, b2))) => {
                    if a2 < b1 {
                        push_interval(a1, a2);
                        i += 1;
                        cur_a = a.get(i).copied();
                    } else if b2 < a1 {
                        push_interval(b1, b2);
                        j += 1;
                        cur_b = b.get(j).copied();
                    } else {
                        if a1 < b1 {
                            push_interval(a1, b1 - 1);
                        } else if b1 < a1 {
                            push_interval(b1, a1 - 1);
                        }
                        let overlap_end = a2.min(b2);
                        if a2 > overlap_end {
                            cur_a = Some((overlap_end + 1, a2));
                        } else {
                            i += 1;
                            cur_a = a.get(i).copied();
                        }
                        if b2 > overlap_end {
                            cur_b = Some((overlap_end + 1, b2));
                        } else {
                            j += 1;
                            cur_b = b.get(j).copied();
                        }
                    }
                }
                (None, None) => break,
            }
        }
        out
    }

    /// Two-pointer interval symmetric difference yielding `&'a u32` (skips identical 1M-row intervals in O(1)!).
    pub fn symmetric_difference<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a u32> + 'a {
        let diff = self.symmetric_difference_intervals(other);
        diff.into_iter().flat_map(|(lo, hi)| lo..=hi).map(move |v| {
            if let Some(r) = static_index_ref(v) {
                r
            } else if let Ok(pos) = self.overflow.binary_search(&v) {
                &self.overflow[pos]
            } else {
                let pos = other.overflow.binary_search(&v).expect("overflow in symmetric_difference");
                &other.overflow[pos]
            }
        })
    }
}

impl Extend<u32> for HiddenIndices {
    fn extend<T: IntoIterator<Item = u32>>(&mut self, iter: T) {
        let vals: Vec<u32> = iter.into_iter().collect();
        if vals.is_empty() {
            return;
        }
        let (mut new_intervals, _) = indices_to_intervals(vals);
        if self.intervals.is_empty() {
            let overflow = build_overflow_from_intervals(&new_intervals);
            let len = new_intervals.iter().map(|&(lo, hi)| (hi - lo) as usize + 1).sum();
            self.intervals = Arc::new(new_intervals);
            self.overflow = Arc::new(overflow);
            self.invalidate_lazy_set();
            self.len = len;
            self.revision = layout_revision();
            return;
        }
        new_intervals.extend_from_slice(&self.intervals);
        let (merged, _) = coalesce_sorted_intervals(new_intervals);
        if merged.as_slice() != self.intervals.as_slice() {
            self.intervals = Arc::new(merged);
            self.refresh_meta();
        }
    }
}

impl<'a> Extend<&'a u32> for HiddenIndices {
    fn extend<T: IntoIterator<Item = &'a u32>>(&mut self, iter: T) {
        self.extend(iter.into_iter().copied());
    }
}

impl IntoIterator for HiddenIndices {
    type Item = u32;
    type IntoIter = Box<dyn Iterator<Item = u32>>;
    fn into_iter(self) -> Self::IntoIter {
        let intervals = Arc::unwrap_or_clone(self.intervals);
        Box::new(intervals.into_iter().flat_map(|(lo, hi)| lo..=hi))
    }
}

impl<'a> IntoIterator for &'a HiddenIndices {
    type Item = &'a u32;
    type IntoIter = Box<dyn Iterator<Item = &'a u32> + 'a>;
    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}

/// Contiguous inclusive axis interval `[start, end]` sharing an identical `style_id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StyleSpan {
    pub start: u32,
    pub end: u32,
    pub style_id: u16,
}

impl StyleSpan {
    #[inline]
    pub const fn new(start: u32, end: u32, style_id: u16) -> Self {
        Self {
            start,
            end,
            style_id,
        }
    }

    #[inline]
    pub const fn len(&self) -> usize {
        (self.end - self.start) as usize + 1
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        false
    }
}

fn empty_style_spans() -> Arc<Vec<StyleSpan>> {
    static EMPTY: OnceLock<Arc<Vec<StyleSpan>>> = OnceLock::new();
    EMPTY.get_or_init(|| Arc::new(Vec::new())).clone()
}

fn empty_style_overflow() -> Arc<Vec<u32>> {
    static EMPTY: OnceLock<Arc<Vec<u32>>> = OnceLock::new();
    EMPTY.get_or_init(|| Arc::new(Vec::new())).clone()
}

fn build_overflow_from_style_spans(spans: &[StyleSpan]) -> Arc<Vec<u32>> {
    if !spans
        .last()
        .is_some_and(|s| (s.end as usize) >= STATIC_INDEX_CAP)
    {
        return empty_style_overflow();
    }
    let mut out = Vec::new();
    for s in spans {
        if (s.end as usize) >= STATIC_INDEX_CAP {
            let start = s.start.max(STATIC_INDEX_CAP as u32);
            out.extend(start..=s.end);
        }
    }
    Arc::new(out)
}

#[inline]
fn push_coalesced_span(out: &mut Vec<StyleSpan>, start: u32, end: u32, style_id: u16) {
    if start > end {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.style_id == style_id
        && last.end.checked_add(1) == Some(start)
    {
        last.end = end;
    } else {
        out.push(StyleSpan {
            start,
            end,
            style_id,
        });
    }
}

fn coalesce_sorted_style_spans(raw: Vec<StyleSpan>) -> (Vec<StyleSpan>, usize) {
    let mut out = Vec::with_capacity(raw.len());
    for s in raw {
        push_coalesced_span(&mut out, s.start, s.end, s.style_id);
    }
    let len = out.iter().map(StyleSpan::len).sum();
    (out, len)
}

fn merge_style_spans_with_runs(
    base: &[StyleSpan],
    runs: &[(u32, u32, Option<u16>)],
) -> (Vec<StyleSpan>, usize) {
    let mut out = Vec::with_capacity(base.len() + runs.len());
    let mut i = 0usize;
    let mut cur_base = base.first().copied();
    let mut j = 0usize;

    while cur_base.is_some() || j < runs.len() {
        match (cur_base, runs.get(j).copied()) {
            (Some(b), None) => {
                push_coalesced_span(&mut out, b.start, b.end, b.style_id);
                i += 1;
                cur_base = base.get(i).copied();
            }
            (None, Some((r_lo, r_hi, r_val))) => {
                if let Some(sid) = r_val {
                    push_coalesced_span(&mut out, r_lo, r_hi, sid);
                }
                j += 1;
            }
            (Some(b), Some((r_lo, r_hi, r_val))) => {
                if b.end < r_lo {
                    push_coalesced_span(&mut out, b.start, b.end, b.style_id);
                    i += 1;
                    cur_base = base.get(i).copied();
                } else if r_hi < b.start {
                    if let Some(sid) = r_val {
                        push_coalesced_span(&mut out, r_lo, r_hi, sid);
                    }
                    j += 1;
                } else {
                    if b.start < r_lo {
                        push_coalesced_span(&mut out, b.start, r_lo - 1, b.style_id);
                    }
                    if let Some(sid) = r_val {
                        push_coalesced_span(&mut out, r_lo, r_hi, sid);
                    }
                    j += 1;
                    while let Some(bs) = cur_base {
                        if bs.end <= r_hi {
                            i += 1;
                            cur_base = base.get(i).copied();
                        } else if bs.start <= r_hi {
                            cur_base = Some(StyleSpan {
                                start: r_hi + 1,
                                end: bs.end,
                                style_id: bs.style_id,
                            });
                            break;
                        } else {
                            break;
                        }
                    }
                }
            }
            (None, None) => break,
        }
    }

    let len = out.iter().map(StyleSpan::len).sum();
    (out, len)
}

fn collect_entries_to_runs(
    entries: impl IntoIterator<Item = (u32, u16)>,
    zero_removes: bool,
) -> Vec<(u32, u32, Option<u16>)> {
    let mut iter = entries.into_iter();
    let Some((first_idx, first_id)) = iter.next() else {
        return Vec::new();
    };
    let to_opt = |id: u16| {
        if zero_removes && id == 0 {
            None
        } else {
            Some(id)
        }
    };
    let mut runs: Vec<(u32, u32, Option<u16>)> = vec![(first_idx, first_idx, to_opt(first_id))];
    let mut last_idx = first_idx;
    let mut unsorted_head: Option<(u32, u16)> = None;
    for (idx, id) in &mut iter {
        if idx > last_idx {
            let val = to_opt(id);
            let last = runs.last_mut().unwrap();
            if last.2 == val && last.1.checked_add(1) == Some(idx) {
                last.1 = idx;
            } else {
                runs.push((idx, idx, val));
            }
            last_idx = idx;
        } else {
            unsorted_head = Some((idx, id));
            break;
        }
    }
    let Some(head) = unsorted_head else {
        return runs;
    };
    // Slow path for out-of-order / duplicate entries (last write wins).
    let mut flat: Vec<(u32, Option<u16>)> = Vec::new();
    for (lo, hi, val) in runs {
        for idx in lo..=hi {
            flat.push((idx, val));
        }
    }
    flat.push((head.0, to_opt(head.1)));
    for (idx, id) in iter {
        flat.push((idx, to_opt(id)));
    }
    // Stable sort keeps the last entry for duplicate indices at the end of each key group.
    flat.sort_by_key(|&(idx, _)| idx);
    let mut deduped: Vec<(u32, u32, Option<u16>)> = Vec::new();
    let mut k = 0usize;
    while k < flat.len() {
        let idx = flat[k].0;
        let mut val = flat[k].1;
        k += 1;
        while k < flat.len() && flat[k].0 == idx {
            val = flat[k].1;
            k += 1;
        }
        if let Some(last) = deduped.last_mut()
            && last.2 == val
            && last.1.checked_add(1) == Some(idx)
        {
            last.1 = idx;
        } else {
            deduped.push((idx, idx, val));
        }
    }
    deduped
}

/// Copy-on-write interval-compressed axis style map (`Sheet::row_styles` & `Sheet::col_styles`).
///
/// Stores sorted, non-overlapping, maximally coalesced `StyleSpan`s behind an `Arc<Vec<StyleSpan>>`
/// so `Workbook::clone()` is O(1) (`Arc::ptr_eq`) and 500,000 contiguous styled rows occupy
/// a single 12-byte span instead of 500,000 `HashMap` entries.
#[derive(Clone, Debug)]
pub struct AxisStyles {
    spans: Arc<Vec<StyleSpan>>,
    overflow: Arc<Vec<u32>>,
    len: usize,
}

impl Default for AxisStyles {
    fn default() -> Self {
        Self {
            spans: empty_style_spans(),
            overflow: empty_style_overflow(),
            len: 0,
        }
    }
}

impl PartialEq for AxisStyles {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len
            && (Arc::ptr_eq(&self.spans, &other.spans) || self.spans == other.spans)
    }
}

impl Eq for AxisStyles {}

impl PartialEq<std::collections::HashMap<u32, u16>> for AxisStyles {
    fn eq(&self, other: &std::collections::HashMap<u32, u16>) -> bool {
        self.len == other.len()
            && self
                .spans
                .iter()
                .all(|s| (s.start..=s.end).all(|v| other.get(&v) == Some(&s.style_id)))
    }
}

impl From<std::collections::HashMap<u32, u16>> for AxisStyles {
    fn from(map: std::collections::HashMap<u32, u16>) -> Self {
        map.into_iter().collect()
    }
}

impl From<Vec<StyleSpan>> for AxisStyles {
    fn from(raw: Vec<StyleSpan>) -> Self {
        Self::from_spans(raw)
    }
}

impl FromIterator<(u32, u16)> for AxisStyles {
    fn from_iter<T: IntoIterator<Item = (u32, u16)>>(iter: T) -> Self {
        let runs = collect_entries_to_runs(iter, false);
        if runs.is_empty() {
            return Self::default();
        }
        let mut spans = Vec::with_capacity(runs.len());
        for (lo, hi, val) in runs {
            if let Some(sid) = val {
                push_coalesced_span(&mut spans, lo, hi, sid);
            }
        }
        Self::from_coalesced(spans)
    }
}

impl Extend<(u32, u16)> for AxisStyles {
    fn extend<T: IntoIterator<Item = (u32, u16)>>(&mut self, iter: T) {
        let runs = collect_entries_to_runs(iter, false);
        if runs.is_empty() {
            return;
        }
        self.apply_sorted_runs(&runs);
    }
}

impl serde::Serialize for AxisStyles {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.len))?;
        for span in self.spans.iter() {
            for idx in span.start..=span.end {
                map.serialize_entry(&idx, &span.style_id)?;
            }
        }
        map.end()
    }
}

impl<'de> serde::Deserialize<'de> for AxisStyles {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct AxisStylesVisitor;
        impl<'de> serde::de::Visitor<'de> for AxisStylesVisitor {
            type Value = AxisStyles;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of axis index to style id")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut access: A,
            ) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::with_capacity(access.size_hint().unwrap_or(0));
                while let Some((k, v)) = access.next_entry::<u32, u16>()? {
                    entries.push((k, v));
                }
                Ok(entries.into_iter().collect())
            }
        }
        deserializer.deserialize_map(AxisStylesVisitor)
    }
}

impl AxisStyles {
    pub fn new() -> Self {
        Self::default()
    }

    fn from_coalesced(spans: Vec<StyleSpan>) -> Self {
        if spans.is_empty() {
            return Self::default();
        }
        let len = spans.iter().map(StyleSpan::len).sum();
        let overflow = build_overflow_from_style_spans(&spans);
        Self {
            spans: Arc::new(spans),
            overflow,
            len,
        }
    }

    /// Construct from arbitrary `StyleSpan`s (later overlapping spans win if unsorted/overlapping;
    /// sorted non-overlapping spans take a direct O(S) coalescing fast path).
    pub fn from_spans(raw: impl IntoIterator<Item = StyleSpan>) -> Self {
        let mut spans: Vec<StyleSpan> = raw.into_iter().filter(|s| s.start <= s.end).collect();
        if spans.is_empty() {
            return Self::default();
        }
        let strictly_ordered = spans.windows(2).all(|w| w[0].end < w[1].start);
        if strictly_ordered {
            let (merged, len) = coalesce_sorted_style_spans(spans);
            let overflow = build_overflow_from_style_spans(&merged);
            return Self {
                spans: Arc::new(merged),
                overflow,
                len,
            };
        }
        // Check if non-overlapping once sorted.
        let mut out = Self::default();
        let mut sorted_by_start = spans.clone();
        sorted_by_start.sort_unstable_by_key(|s| (s.start, s.end));
        if sorted_by_start.windows(2).all(|w| w[0].end < w[1].start) {
            let (merged, len) = coalesce_sorted_style_spans(sorted_by_start);
            let overflow = build_overflow_from_style_spans(&merged);
            return Self {
                spans: Arc::new(merged),
                overflow,
                len,
            };
        }
        // Overlapping spans: apply in input order so later spans overwrite earlier ones.
        for s in spans.drain(..) {
            out.insert_range_raw(s.start, s.end, s.style_id);
        }
        out
    }

    #[inline]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.spans, &other.spans)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn span_count(&self) -> usize {
        self.spans.len()
    }

    #[inline]
    pub fn spans(&self) -> &[StyleSpan] {
        &self.spans
    }

    #[inline]
    pub fn heap_bytes(&self) -> usize {
        if self.spans.is_empty() {
            0
        } else {
            self.spans.capacity() * std::mem::size_of::<StyleSpan>()
                + if self.overflow.is_empty() {
                    0
                } else {
                    self.overflow.capacity() * std::mem::size_of::<u32>()
                }
        }
    }

    #[inline]
    pub fn min_index(&self) -> Option<u32> {
        self.spans.first().map(|s| s.start)
    }

    #[inline]
    pub fn max_index(&self) -> Option<u32> {
        self.spans.last().map(|s| s.end)
    }

    #[inline]
    pub fn get(&self, idx: &u32) -> Option<&u16> {
        if self.spans.is_empty() {
            return None;
        }
        let v = *idx;
        let pos = self.spans.partition_point(|s| s.start <= v);
        if pos > 0 {
            let span = &self.spans[pos - 1];
            if v <= span.end {
                return Some(&span.style_id);
            }
        }
        None
    }

    #[inline]
    pub fn get_value(&self, idx: u32) -> Option<u16> {
        self.get(&idx).copied()
    }

    #[inline]
    pub fn contains_key(&self, idx: &u32) -> bool {
        self.get(idx).is_some()
    }

    /// O(log spans) overlap check for `[start, end]`.
    #[inline]
    pub fn intersects_range(&self, start: u32, end: u32) -> bool {
        if start > end || self.spans.is_empty() {
            return false;
        }
        let pos = self.spans.partition_point(|s| s.start <= end);
        pos > 0 && self.spans[pos - 1].end >= start
    }

    /// O(log spans + overlapping) count of styled indices in `[start, end]`.
    #[inline]
    pub fn count_in_range(&self, start: u32, end: u32) -> usize {
        if start > end || self.spans.is_empty() {
            return 0;
        }
        let idx = self.spans.partition_point(|s| s.end < start);
        let mut count = 0usize;
        for s in &self.spans[idx..] {
            if s.start > end {
                break;
            }
            let lo = s.start.max(start);
            let hi = s.end.min(end);
            count += (hi - lo) as usize + 1;
        }
        count
    }

    /// Iterate clipped `StyleSpan`s intersecting `[start, end]` in ascending order.
    pub fn spans_in_range(&self, start: u32, end: u32) -> impl Iterator<Item = StyleSpan> + '_ {
        let slice = if start > end || self.spans.is_empty() {
            &[][..]
        } else {
            let first = self.spans.partition_point(|s| s.end < start);
            let after = first + self.spans[first..].partition_point(|s| s.start <= end);
            &self.spans[first..after]
        };
        slice.iter().map(move |s| StyleSpan {
            start: s.start.max(start),
            end: s.end.min(end),
            style_id: s.style_id,
        })
    }

    /// Iterate `style_id` once per compressed span (O(spans), ideal for style-ID scans).
    #[inline]
    pub fn span_style_ids(&self) -> impl Iterator<Item = u16> + '_ {
        self.spans.iter().map(|s| s.style_id)
    }

    /// Visit `[start, end]` partitioned into contiguous styled (`Some(id)`) and unstyled (`None`)
    /// segments in ascending order, in `O(log spans + overlapping)` time.
    pub fn visit_range_segments(&self, start: u32, end: u32, mut f: impl FnMut(u32, u32, Option<u16>)) {
        if start > end {
            return;
        }
        let mut cur = start;
        let idx = self.spans.partition_point(|s| s.end < start);
        for &s in &self.spans[idx..] {
            if s.start > end {
                break;
            }
            if cur < s.start {
                f(cur, s.start - 1, None);
            }
            let seg_lo = cur.max(s.start);
            let seg_hi = end.min(s.end);
            f(seg_lo, seg_hi, Some(s.style_id));
            let Some(next) = seg_hi.checked_add(1) else {
                return;
            };
            cur = next;
            if cur > end {
                return;
            }
        }
        if cur <= end {
            f(cur, end, None);
        }
    }

    /// Two-pointer span diff between `self` and `other` in `O(spans_a + spans_b)` time.
    /// Invokes `f(lo, hi, a_style, b_style)` only on maximal sub-intervals where `a_style != b_style`.
    pub fn visit_diff_spans(
        &self,
        other: &Self,
        mut f: impl FnMut(u32, u32, Option<u16>, Option<u16>) -> std::ops::ControlFlow<()>,
    ) {
        if self.ptr_eq(other) {
            return;
        }
        let a = self.spans.as_slice();
        let b = other.spans.as_slice();
        let mut i = 0usize;
        let mut j = 0usize;
        let mut cur_a = a.first().copied();
        let mut cur_b = b.first().copied();

        while cur_a.is_some() || cur_b.is_some() {
            match (cur_a, cur_b) {
                (Some(sa), None) => {
                    if f(sa.start, sa.end, Some(sa.style_id), None).is_break() {
                        return;
                    }
                    i += 1;
                    cur_a = a.get(i).copied();
                }
                (None, Some(sb)) => {
                    if f(sb.start, sb.end, None, Some(sb.style_id)).is_break() {
                        return;
                    }
                    j += 1;
                    cur_b = b.get(j).copied();
                }
                (Some(sa), Some(sb)) => {
                    if sa.end < sb.start {
                        if f(sa.start, sa.end, Some(sa.style_id), None).is_break() {
                            return;
                        }
                        i += 1;
                        cur_a = a.get(i).copied();
                    } else if sb.end < sa.start {
                        if f(sb.start, sb.end, None, Some(sb.style_id)).is_break() {
                            return;
                        }
                        j += 1;
                        cur_b = b.get(j).copied();
                    } else {
                        if sa.start < sb.start
                            && f(sa.start, sb.start - 1, Some(sa.style_id), None).is_break()
                        {
                            return;
                        } else if sb.start < sa.start
                            && f(sb.start, sa.start - 1, None, Some(sb.style_id)).is_break()
                        {
                            return;
                        }
                        let ov_start = sa.start.max(sb.start);
                        let ov_end = sa.end.min(sb.end);
                        if sa.style_id != sb.style_id
                            && f(ov_start, ov_end, Some(sa.style_id), Some(sb.style_id)).is_break()
                        {
                            return;
                        }
                        if sa.end > ov_end {
                            cur_a = Some(StyleSpan {
                                start: ov_end + 1,
                                end: sa.end,
                                style_id: sa.style_id,
                            });
                        } else {
                            i += 1;
                            cur_a = a.get(i).copied();
                        }
                        if sb.end > ov_end {
                            cur_b = Some(StyleSpan {
                                start: ov_end + 1,
                                end: sb.end,
                                style_id: sb.style_id,
                            });
                        } else {
                            j += 1;
                            cur_b = b.get(j).copied();
                        }
                    }
                }
                (None, None) => break,
            }
        }
    }

    /// Check whether `self` and `other` have identical styles throughout `[start, end]` in
    /// `O(log spans + overlapping)` time.
    pub fn equal_in_range(&self, other: &Self, start: u32, end: u32) -> bool {
        if start > end || self.ptr_eq(other) {
            return true;
        }
        self.spans_in_range(start, end)
            .eq(other.spans_in_range(start, end))
    }

    pub fn clear(&mut self) {
        if self.len != 0 {
            *self = Self::default();
        }
    }

    fn refresh_overflow(&mut self) {
        let has_overflow = self
            .spans
            .last()
            .is_some_and(|s| (s.end as usize) >= STATIC_INDEX_CAP);
        if has_overflow {
            self.overflow = build_overflow_from_style_spans(&self.spans);
        } else if !self.overflow.is_empty() {
            self.overflow = empty_style_overflow();
        }
    }

    fn insert_range_raw(&mut self, start: u32, end: u32, style_id: u16) -> bool {
        if start > end {
            return false;
        }
        let pos = self.spans.partition_point(|s| s.start <= start);
        if pos > 0 {
            let prev = self.spans[pos - 1];
            if prev.start <= start && end <= prev.end && prev.style_id == style_id {
                return false;
            }
        }
        // O(1) amortized fast path for strictly ascending / contiguous tail writes.
        if let Some(&last) = self.spans.last() {
            if start > last.end {
                let added = (end - start) as usize + 1;
                let spans = Arc::make_mut(&mut self.spans);
                if last.style_id == style_id && last.end.checked_add(1) == Some(start) {
                    spans.last_mut().unwrap().end = end;
                } else {
                    spans.push(StyleSpan {
                        start,
                        end,
                        style_id,
                    });
                }
                self.len += added;
                if (end as usize) >= STATIC_INDEX_CAP {
                    self.refresh_overflow();
                }
                return true;
            }
        } else {
            self.spans = Arc::new(vec![StyleSpan {
                start,
                end,
                style_id,
            }]);
            self.len = (end - start) as usize + 1;
            if (end as usize) >= STATIC_INDEX_CAP {
                self.refresh_overflow();
            }
            return true;
        }

        let first = self.spans.partition_point(|s| s.end < start);
        let after = first + self.spans[first..].partition_point(|s| s.start <= end);

        let mut new_start = start;
        let mut new_end = end;
        let mut left_rem: Option<StyleSpan> = None;
        let mut right_rem: Option<StyleSpan> = None;

        if first < after {
            let s_first = self.spans[first];
            if s_first.start < start {
                if s_first.style_id == style_id {
                    new_start = s_first.start;
                } else {
                    left_rem = Some(StyleSpan {
                        start: s_first.start,
                        end: start - 1,
                        style_id: s_first.style_id,
                    });
                }
            }
            let s_last = self.spans[after - 1];
            if s_last.end > end {
                if s_last.style_id == style_id {
                    new_end = s_last.end;
                } else {
                    right_rem = Some(StyleSpan {
                        start: end + 1,
                        end: s_last.end,
                        style_id: s_last.style_id,
                    });
                }
            }
        }

        let mut splice_start = first;
        if left_rem.is_none() && splice_start > 0 {
            let prev = self.spans[splice_start - 1];
            if prev.style_id == style_id && prev.end.checked_add(1) == Some(new_start) {
                new_start = prev.start;
                splice_start -= 1;
            }
        }
        let mut splice_end = after;
        if right_rem.is_none() && splice_end < self.spans.len() {
            let next = self.spans[splice_end];
            if next.style_id == style_id && new_end.checked_add(1) == Some(next.start) {
                new_end = next.end;
                splice_end += 1;
            }
        }

        let mut repl = [StyleSpan::new(0, 0, 0); 3];
        let mut repl_len = 0usize;
        if let Some(l) = left_rem {
            repl[repl_len] = l;
            repl_len += 1;
        }
        repl[repl_len] = StyleSpan {
            start: new_start,
            end: new_end,
            style_id,
        };
        repl_len += 1;
        if let Some(r) = right_rem {
            repl[repl_len] = r;
            repl_len += 1;
        }

        let removed_len: usize = self.spans[splice_start..splice_end]
            .iter()
            .map(StyleSpan::len)
            .sum();
        let added_len: usize = repl[..repl_len].iter().map(StyleSpan::len).sum();
        let spans = Arc::make_mut(&mut self.spans);
        spans.splice(splice_start..splice_end, repl[..repl_len].iter().copied());
        self.len = self.len + added_len - removed_len;
        self.refresh_overflow();
        true
    }

    /// Set a single index's style (`style_id == 0` removes it). Returns `true` if changed.
    pub fn set(&mut self, idx: u32, style_id: u16) -> bool {
        if style_id == 0 {
            self.clear_range(idx, idx)
        } else {
            self.insert_range_raw(idx, idx, style_id)
        }
    }

    /// Set an inclusive range `[start, end]` to `style_id` (`style_id == 0` clears it).
    /// Returns `true` if changed.
    pub fn set_range(&mut self, start: u32, end: u32, style_id: u16) -> bool {
        if start > end {
            return false;
        }
        if style_id == 0 {
            self.clear_range(start, end)
        } else {
            self.insert_range_raw(start, end, style_id)
        }
    }

    /// Remove all styled entries in `[start, end]`. Returns `true` if any entry was removed.
    pub fn clear_range(&mut self, start: u32, end: u32) -> bool {
        if start > end || self.spans.is_empty() {
            return false;
        }
        let first = self.spans.partition_point(|s| s.end < start);
        if first >= self.spans.len() || self.spans[first].start > end {
            return false;
        }
        let after = first + self.spans[first..].partition_point(|s| s.start <= end);
        let mut repl = [StyleSpan::new(0, 0, 0); 2];
        let mut repl_len = 0usize;
        let s_first = self.spans[first];
        if s_first.start < start {
            repl[repl_len] = StyleSpan {
                start: s_first.start,
                end: start - 1,
                style_id: s_first.style_id,
            };
            repl_len += 1;
        }
        let s_last = self.spans[after - 1];
        if s_last.end > end {
            repl[repl_len] = StyleSpan {
                start: end + 1,
                end: s_last.end,
                style_id: s_last.style_id,
            };
            repl_len += 1;
        }
        if first == 0 && after == self.spans.len() && repl_len == 0 {
            *self = Self::default();
            return true;
        }
        let removed_len: usize = self.spans[first..after].iter().map(StyleSpan::len).sum();
        let kept_len: usize = repl[..repl_len].iter().map(StyleSpan::len).sum();
        let spans = Arc::make_mut(&mut self.spans);
        spans.splice(first..after, repl[..repl_len].iter().copied());
        self.len = self.len + kept_len - removed_len;
        self.refresh_overflow();
        true
    }

    /// Exact `HashMap::insert` drop-in (preserves explicit `0` pin if inserted directly).
    pub fn insert(&mut self, idx: u32, style_id: u16) -> Option<u16> {
        let prev = self.get(&idx).copied();
        if prev != Some(style_id) {
            self.insert_range_raw(idx, idx, style_id);
        }
        prev
    }

    /// Exact `HashMap::remove` drop-in.
    pub fn remove(&mut self, idx: &u32) -> Option<u16> {
        let prev = self.get(idx).copied();
        if prev.is_some() {
            self.clear_range(*idx, *idx);
        }
        prev
    }

    fn apply_sorted_runs(&mut self, runs: &[(u32, u32, Option<u16>)]) -> bool {
        if runs.is_empty() {
            return false;
        }
        if !self.spans.is_empty() && runs.len() <= 8 {
            let mut changed = false;
            for &(lo, hi, val) in runs {
                changed |= match val {
                    Some(sid) => self.insert_range_raw(lo, hi, sid),
                    None => self.clear_range(lo, hi),
                };
            }
            return changed;
        }
        let (merged, len) = merge_style_spans_with_runs(&self.spans, runs);
        if merged == *self.spans {
            return false;
        }
        if merged.is_empty() {
            *self = Self::default();
        } else {
            self.overflow = build_overflow_from_style_spans(&merged);
            self.spans = Arc::new(merged);
            self.len = len;
        }
        true
    }

    /// Batch-update entries (`style_id == 0` removes, non-zero sets) with automatic span coalescing.
    /// Returns `true` if any index changed.
    pub fn set_batch(&mut self, entries: impl IntoIterator<Item = (u32, u16)>) -> bool {
        let runs = collect_entries_to_runs(entries, true);
        self.apply_sorted_runs(&runs)
    }

    /// Batch-update sorted, non-overlapping spans `(start, end, style_id)` (`0` clears).
    /// Returns `true` if any index changed.
    ///
    /// If the input violates strict ascending disjoint ordering, falls back to applying
    /// each range in input order via [`Self::set_range`] so span invariants are always preserved.
    pub fn set_sorted_ranges(
        &mut self,
        ranges: impl IntoIterator<Item = (u32, u32, u16)>,
    ) -> bool {
        let mut iter = ranges.into_iter();
        let mut runs: Vec<(u32, u32, Option<u16>)> = Vec::new();
        while let Some((lo, hi, sid)) = iter.next() {
            if lo > hi {
                continue;
            }
            let val = (sid != 0).then_some(sid);
            if let Some(last) = runs.last_mut() {
                if last.1 < lo {
                    if last.2 == val && last.1.checked_add(1) == Some(lo) {
                        last.1 = hi;
                    } else {
                        runs.push((lo, hi, val));
                    }
                } else {
                    // Unsorted or overlapping input: fall back to ordered set_range writes
                    // so later overlapping ranges win and span invariants cannot break.
                    let before = self.clone();
                    let _ = self.apply_sorted_runs(&runs);
                    let _ = self.set_range(lo, hi, sid);
                    for (r_lo, r_hi, r_sid) in iter {
                        if r_lo <= r_hi {
                            let _ = self.set_range(r_lo, r_hi, r_sid);
                        }
                    }
                    if *self == before {
                        *self = before;
                        return false;
                    }
                    return true;
                }
            } else {
                runs.push((lo, hi, val));
            }
        }
        self.apply_sorted_runs(&runs)
    }

    pub fn retain(&mut self, mut f: impl FnMut(&u32, &mut u16) -> bool) {
        if self.is_empty() {
            return;
        }
        let mut changed = false;
        let mut next: Vec<StyleSpan> = Vec::new();
        for &span in self.spans.iter() {
            for idx in span.start..=span.end {
                let mut sid = span.style_id;
                if f(&idx, &mut sid) {
                    if sid != span.style_id {
                        changed = true;
                    }
                    push_coalesced_span(&mut next, idx, idx, sid);
                } else {
                    changed = true;
                }
            }
        }
        if changed {
            *self = Self::from_coalesced(next);
        }
    }

    /// Shift all style spans in `O(spans)` time for a structural insert or delete,
    /// dropping any index `>= limit`.
    pub fn shift_axis_bounded(&mut self, at: u32, n: u32, delete: bool, limit: u32) -> bool {
        if n == 0 || self.spans.is_empty() {
            return false;
        }
        if limit == 0 {
            self.clear();
            return true;
        }
        if self
            .spans
            .last()
            .is_some_and(|s| s.end < at && s.end < limit)
        {
            return false;
        }
        let max_idx = limit - 1;
        let mut raw = Vec::with_capacity(self.spans.len() + 1);
        if delete {
            let end_del = u64::from(at) + u64::from(n);
            for &s in self.spans.iter() {
                if s.end < at {
                    if s.start <= max_idx {
                        raw.push(StyleSpan::new(s.start, s.end.min(max_idx), s.style_id));
                    }
                } else if u64::from(s.start) >= end_del {
                    let nlo = s.start - n;
                    let nhi = s.end - n;
                    if nlo <= max_idx {
                        raw.push(StyleSpan::new(nlo, nhi.min(max_idx), s.style_id));
                    }
                } else {
                    if s.start < at && s.start <= max_idx {
                        raw.push(StyleSpan::new(s.start, (at - 1).min(max_idx), s.style_id));
                    }
                    if u64::from(s.end) >= end_del && at <= max_idx {
                        raw.push(StyleSpan::new(at, (s.end - n).min(max_idx), s.style_id));
                    }
                }
            }
        } else {
            for &s in self.spans.iter() {
                if s.end < at {
                    if s.start <= max_idx {
                        raw.push(StyleSpan::new(s.start, s.end.min(max_idx), s.style_id));
                    }
                } else if s.start >= at {
                    if let Some(nlo) = s.start.checked_add(n)
                        && nlo <= max_idx
                    {
                        let nhi = s.end.saturating_add(n).min(max_idx);
                        raw.push(StyleSpan::new(nlo, nhi, s.style_id));
                    }
                } else {
                    if s.start <= max_idx {
                        raw.push(StyleSpan::new(s.start, (at - 1).min(max_idx), s.style_id));
                    }
                    if let Some(nlo) = at.checked_add(n)
                        && nlo <= max_idx
                    {
                        let nhi = s.end.saturating_add(n).min(max_idx);
                        raw.push(StyleSpan::new(nlo, nhi, s.style_id));
                    }
                }
            }
        }
        let (merged, len) = coalesce_sorted_style_spans(raw);
        if merged == *self.spans {
            return false;
        }
        if merged.is_empty() {
            *self = Self::default();
        } else {
            self.overflow = build_overflow_from_style_spans(&merged);
            self.spans = Arc::new(merged);
            self.len = len;
        }
        true
    }

    /// Delete all indices inside sorted disjoint closed `del_intervals` and shift surviving
    /// spans down in `O(spans + del_intervals)` time, dropping any index `>= limit`.
    pub fn shift_delete_intervals_bounded(
        &mut self,
        del_intervals: &[(u32, u32)],
        limit: u32,
    ) -> bool {
        if limit == 0 {
            if self.is_empty() {
                return false;
            }
            self.clear();
            return true;
        }
        self.shift_delete_intervals_with_max(del_intervals, limit - 1)
    }

    pub fn shift_delete_intervals(&mut self, del_intervals: &[(u32, u32)]) -> bool {
        self.shift_delete_intervals_with_max(del_intervals, u32::MAX)
    }

    fn shift_delete_intervals_with_max(
        &mut self,
        del_intervals: &[(u32, u32)],
        max_idx: u32,
    ) -> bool {
        if del_intervals.is_empty() || self.spans.is_empty() {
            return false;
        }
        let first_del = del_intervals[0].0;
        if self
            .spans
            .last()
            .is_some_and(|s| s.end < first_del && s.end <= max_idx)
        {
            return false;
        }
        let mut raw: Vec<StyleSpan> = Vec::with_capacity(self.spans.len());
        let mut di = 0usize;
        let mut deleted_before = 0u64;

        for &s in self.spans.iter() {
            let mut lo = s.start;
            let hi = s.end.min(max_idx);
            if lo > hi {
                continue;
            }
            while di < del_intervals.len() && del_intervals[di].1 < lo {
                let (d_lo, d_hi) = del_intervals[di];
                if d_lo <= d_hi {
                    deleted_before += u64::from(d_hi) - u64::from(d_lo) + 1;
                }
                di += 1;
            }
            let mut cur_del_idx = di;
            let mut cur_shift = deleted_before;
            let mut exhausted = false;
            while cur_del_idx < del_intervals.len() {
                let (d_lo, d_hi) = del_intervals[cur_del_idx];
                if d_lo > d_hi {
                    cur_del_idx += 1;
                    continue;
                }
                if d_lo > hi {
                    break;
                }
                if lo < d_lo {
                    let shift = cur_shift as u32;
                    raw.push(StyleSpan::new(
                        lo - shift,
                        (d_lo - 1) - shift,
                        s.style_id,
                    ));
                }
                cur_shift += u64::from(d_hi) - u64::from(d_lo) + 1;
                cur_del_idx += 1;
                let Some(next_lo) = d_hi.checked_add(1) else {
                    exhausted = true;
                    break;
                };
                lo = next_lo;
                if lo > hi {
                    break;
                }
            }
            if !exhausted && lo <= hi {
                let shift = cur_shift as u32;
                raw.push(StyleSpan::new(lo - shift, hi - shift, s.style_id));
            }
            while di < del_intervals.len() && del_intervals[di].1 <= hi {
                let (d_lo, d_hi) = del_intervals[di];
                if d_lo <= d_hi {
                    deleted_before += u64::from(d_hi) - u64::from(d_lo) + 1;
                }
                di += 1;
            }
        }

        let (merged, len) = coalesce_sorted_style_spans(raw);
        if merged == *self.spans {
            return false;
        }
        if merged.is_empty() {
            *self = Self::default();
        } else {
            self.overflow = build_overflow_from_style_spans(&merged);
            self.spans = Arc::new(merged);
            self.len = len;
        }
        true
    }

    /// Remap style spans for multi-point non-deleting insertions (e.g. `MappedShift` subtotals)
    /// in `O(spans + insertions * log(span))` without expanding large spans.
    pub fn remap_insertions(&mut self, map: impl Fn(u32) -> Option<u32>) -> bool {
        if self.spans.is_empty() {
            return false;
        }
        fn split_span(
            lo: u32,
            hi: u32,
            style_id: u16,
            map: &impl Fn(u32) -> Option<u32>,
            out: &mut Vec<StyleSpan>,
        ) {
            match (map(lo), map(hi)) {
                (None, None) => {}
                (Some(a), Some(b)) if b >= a && b - a == hi - lo => {
                    out.push(StyleSpan::new(a, b, style_id));
                }
                _ if lo == hi => {
                    if let Some(a) = map(lo) {
                        out.push(StyleSpan::new(a, a, style_id));
                    }
                }
                _ => {
                    let mid = lo + (hi - lo) / 2;
                    split_span(lo, mid, style_id, map, out);
                    split_span(mid + 1, hi, style_id, map, out);
                }
            }
        }
        let mut raw = Vec::with_capacity(self.spans.len());
        for &s in self.spans.iter() {
            split_span(s.start, s.end, s.style_id, &map, &mut raw);
        }
        let (merged, len) = coalesce_sorted_style_spans(raw);
        if merged == *self.spans {
            return false;
        }
        if merged.is_empty() {
            *self = Self::default();
        } else {
            self.overflow = build_overflow_from_style_spans(&merged);
            self.spans = Arc::new(merged);
            self.len = len;
        }
        true
    }

    /// Permute band `[from, from + n)` moved to `at` in `O(spans log spans)` time.
    pub fn permute_band(&mut self, from: u32, n: u32, at: u32) -> bool {
        if n == 0 || from == at || self.spans.is_empty() {
            return false;
        }
        let lo = from.min(at);
        let hi_excl = (u64::from(from) + u64::from(n)).max(u64::from(at) + u64::from(n));
        let hi_incl = (hi_excl - 1).min(u64::from(u32::MAX)) as u32;
        if !self.intersects_range(lo, hi_incl) {
            return false;
        }
        let mut raw = Vec::with_capacity(self.spans.len() + 2);
        for &s in self.spans.iter() {
            for (pa, pb) in crate::transform::permute_axis_range_split(s.start, s.end, from, n, at)
            {
                raw.push(StyleSpan::new(pa, pb, s.style_id));
            }
        }
        raw.sort_unstable_by_key(|s| s.start);
        let (merged, len) = coalesce_sorted_style_spans(raw);
        if merged == *self.spans {
            return false;
        }
        if merged.is_empty() {
            *self = Self::default();
        } else {
            self.overflow = build_overflow_from_style_spans(&merged);
            self.spans = Arc::new(merged);
            self.len = len;
        }
        true
    }

    pub fn iter(&self) -> AxisStylesIter<'_> {
        AxisStylesIter {
            spans: &self.spans,
            overflow: &self.overflow,
            span_idx: 0,
            cur: self.spans.first().map_or(0, |s| s.start),
            rem: self.len,
        }
    }

    pub fn keys(&self) -> AxisStylesKeys<'_> {
        AxisStylesKeys {
            spans: &self.spans,
            overflow: &self.overflow,
            span_idx: 0,
            cur: self.spans.first().map_or(0, |s| s.start),
            rem: self.len,
        }
    }

    pub fn values(&self) -> AxisStylesValues<'_> {
        AxisStylesValues {
            spans: &self.spans,
            span_idx: 0,
            cur: self.spans.first().map_or(0, |s| s.start),
            rem: self.len,
        }
    }
}

pub struct AxisStylesIter<'a> {
    spans: &'a [StyleSpan],
    overflow: &'a [u32],
    span_idx: usize,
    cur: u32,
    rem: usize,
}

impl<'a> Iterator for AxisStylesIter<'a> {
    type Item = (&'a u32, &'a u16);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.rem == 0 {
            return None;
        }
        let span = &self.spans[self.span_idx];
        let v = self.cur;
        self.rem -= 1;
        if v == span.end {
            self.span_idx += 1;
            if let Some(next_span) = self.spans.get(self.span_idx) {
                self.cur = next_span.start;
            }
        } else {
            self.cur = v + 1;
        }
        Some((resolve_index_ref(v, self.overflow), &span.style_id))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.rem, Some(self.rem))
    }
}

impl ExactSizeIterator for AxisStylesIter<'_> {}

pub struct AxisStylesKeys<'a> {
    spans: &'a [StyleSpan],
    overflow: &'a [u32],
    span_idx: usize,
    cur: u32,
    rem: usize,
}

impl<'a> Iterator for AxisStylesKeys<'a> {
    type Item = &'a u32;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.rem == 0 {
            return None;
        }
        let span = &self.spans[self.span_idx];
        let v = self.cur;
        self.rem -= 1;
        if v == span.end {
            self.span_idx += 1;
            if let Some(next_span) = self.spans.get(self.span_idx) {
                self.cur = next_span.start;
            }
        } else {
            self.cur = v + 1;
        }
        Some(resolve_index_ref(v, self.overflow))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.rem, Some(self.rem))
    }
}

impl ExactSizeIterator for AxisStylesKeys<'_> {}

pub struct AxisStylesValues<'a> {
    spans: &'a [StyleSpan],
    span_idx: usize,
    cur: u32,
    rem: usize,
}

impl<'a> Iterator for AxisStylesValues<'a> {
    type Item = &'a u16;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.rem == 0 {
            return None;
        }
        let span = &self.spans[self.span_idx];
        let v = self.cur;
        self.rem -= 1;
        if v == span.end {
            self.span_idx += 1;
            if let Some(next_span) = self.spans.get(self.span_idx) {
                self.cur = next_span.start;
            }
        } else {
            self.cur = v + 1;
        }
        Some(&span.style_id)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.rem, Some(self.rem))
    }
}

impl ExactSizeIterator for AxisStylesValues<'_> {}

pub struct AxisStylesIntoIter {
    spans: Vec<StyleSpan>,
    span_idx: usize,
    cur: u32,
    rem: usize,
}

impl Iterator for AxisStylesIntoIter {
    type Item = (u32, u16);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.rem == 0 {
            return None;
        }
        let span = self.spans[self.span_idx];
        let v = self.cur;
        self.rem -= 1;
        if v == span.end {
            self.span_idx += 1;
            if let Some(next_span) = self.spans.get(self.span_idx) {
                self.cur = next_span.start;
            }
        } else {
            self.cur = v + 1;
        }
        Some((v, span.style_id))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.rem, Some(self.rem))
    }
}

impl ExactSizeIterator for AxisStylesIntoIter {}

impl IntoIterator for AxisStyles {
    type Item = (u32, u16);
    type IntoIter = AxisStylesIntoIter;

    fn into_iter(self) -> Self::IntoIter {
        let spans = Arc::unwrap_or_clone(self.spans);
        let cur = spans.first().map_or(0, |s| s.start);
        AxisStylesIntoIter {
            spans,
            span_idx: 0,
            cur,
            rem: self.len,
        }
    }
}

impl<'a> IntoIterator for &'a AxisStyles {
    type Item = (&'a u32, &'a u16);
    type IntoIter = AxisStylesIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl std::ops::Index<&u32> for AxisStyles {
    type Output = u16;

    #[inline]
    fn index(&self, idx: &u32) -> &Self::Output {
        self.get(idx).expect("no entry found for key")
    }
}

/// Excel 96 DPI 的默认列宽（54 pt = 72 px）
pub const DEFAULT_COL_W: f32 = 72.0;
/// Standard spreadsheet grid at 96 DPI (15 pt).
pub(crate) const STANDARD_ROW_H: f32 = 20.0;
/// Native blank tabs and legacy files omitting the height use 13.5 pt.
pub const DEFAULT_ROW_H: f32 = 18.0;

/// Run-length merged custom axis interval `[start, end]` sharing an identical `size`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Span {
    pub start: u32,
    pub end: u32,
    pub size: f32,
    pub start_px: f64,
    pub end_px: f64,
}

#[derive(Clone, Debug)]
pub struct Axis {
    revision: u64,
    zero_size_revision: u64,
    default: f32,
    spans: Arc<Vec<Span>>,
    overflow_ids: Arc<Vec<u32>>,
    custom_len: usize,
}

impl PartialEq for Axis {
    fn eq(&self, other: &Self) -> bool {
        let f32_eq = |a: f32, b: f32| a == b || (a.is_nan() && b.is_nan());
        self.revision == other.revision
            || (f32_eq(self.default, other.default)
                && self.custom_len == other.custom_len
                && self.spans.len() == other.spans.len()
                && self.spans.iter().zip(other.spans.iter()).all(|(a, b)| {
                    a.start == b.start && a.end == b.end && f32_eq(a.size, b.size)
                }))
    }
}

impl Default for Axis {
    fn default() -> Self {
        Self::new(DEFAULT_COL_W)
    }
}

impl Axis {
    pub fn new(default: f32) -> Self {
        let rev = layout_revision();
        Self {
            revision: rev,
            zero_size_revision: rev,
            default,
            spans: Default::default(),
            overflow_ids: Default::default(),
            custom_len: 0,
        }
    }

    pub(crate) fn from_default_and_spans(default: f32, mut raw: Vec<(u32, u32, f32)>) -> Self {
        let mut ax = Self::new(default);
        raw.retain(|&(lo, hi, sz)| lo <= hi && sz.is_finite() && (sz - default).abs() >= 0.01);
        if !raw.is_empty() {
            raw.sort_unstable_by_key(|&(lo, _, _)| lo);
            let prev_def_zero = ax.default <= 0.0;
            ax.install_raw_spans(raw, prev_def_zero);
        }
        ax
    }

    #[inline]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Revision tracking ONLY hidden/zero-size visibility changes (unaffected by dragging a non-zero row height!).
    #[inline]
    pub fn zero_size_revision(&self) -> u64 {
        self.zero_size_revision
    }

    #[inline]
    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    fn visibility_overrides(spans: &[Span], default_hidden: bool) -> impl Iterator<Item = (u32, u32)> + '_ {
        let mut spans = spans.iter().filter(move |s| (s.size <= 0.0) != default_hidden).peekable();
        std::iter::from_fn(move || {
            let first = spans.next()?;
            let mut end = first.end;
            while let Some(next) = spans.next_if(|s| end.checked_add(1) == Some(s.start)) {
                end = next.end;
            }
            Some((first.start, end))
        })
    }

    /// Recompute prefix `start_px` / `end_px`, coalesce adjacent identical-size spans,
    /// and update `revision` / `zero_size_revision`.
    fn install_raw_spans(&mut self, raw: Vec<(u32, u32, f32)>, prev_default_zero: bool) {
        let mut merged: Vec<Span> = Vec::with_capacity(raw.len());
        let mut custom_len = 0usize;
        let mut next_idx = 0u64;
        let mut cur_px = 0.0f64;

        for (lo, hi, size) in raw {
            if lo > hi {
                continue;
            }
            if let Some(last) = merged.last_mut()
                && lo == last.end.saturating_add(1)
                && last.size.to_bits() == size.to_bits()
            {
                let added = (hi - lo) as usize + 1;
                custom_len += added;
                last.end = hi;
                last.end_px += added as f64 * f64::from(size);
                cur_px = last.end_px;
                next_idx = u64::from(hi) + 1;
            } else {
                let gap = u64::from(lo) - next_idx;
                let start_px = cur_px + gap as f64 * f64::from(self.default);
                let count = (hi - lo) as usize + 1;
                custom_len += count;
                let end_px = start_px + count as f64 * f64::from(size);
                merged.push(Span {
                    start: lo,
                    end: hi,
                    size,
                    start_px,
                    end_px,
                });
                cur_px = end_px;
                next_idx = u64::from(hi) + 1;
            }
        }

        let zero_changed = (self.default <= 0.0) != prev_default_zero
            || !Self::visibility_overrides(&self.spans, prev_default_zero)
                .eq(Self::visibility_overrides(&merged, prev_default_zero));

        let has_overflow = merged.last().is_some_and(|s| (s.end as usize) >= STATIC_INDEX_CAP);
        if has_overflow {
            let mut ov = Vec::new();
            for s in &merged {
                if (s.end as usize) >= STATIC_INDEX_CAP {
                    ov.extend(s.start.max(STATIC_INDEX_CAP as u32)..=s.end);
                }
            }
            self.overflow_ids = Arc::new(ov);
        } else if !self.overflow_ids.is_empty() {
            self.overflow_ids = Default::default();
        }

        let rev = layout_revision();
        self.revision = rev;
        if zero_changed {
            self.zero_size_revision = rev;
        }
        self.custom_len = custom_len;
        self.spans = Arc::new(merged);
    }

    pub fn set(&mut self, i: u32, size: f32) {
        let is_def = (size - self.default).abs() < 0.01;
        let cur = self.custom_size_at(i);
        if is_def {
            if cur.is_none() {
                return;
            }
            self.apply_patch_runs(&[(i, i, None)]);
            return;
        }
        if cur.is_some_and(|c| c.to_bits() == size.to_bits()) {
            return;
        }
        // O(1) amortized tail-append fast path when setting sizes in ascending index order
        // (for example, row-by-row autofit or OOXML parsing).
        let can_tail_append = self.spans.last().is_none_or(|last| i > last.end);
        if can_tail_append {
            let zero_affected = (size <= 0.0) != (self.default <= 0.0);
            let (prev_end, prev_end_px, same_size) = match self.spans.last() {
                Some(last) => (
                    Some(last.end),
                    last.end_px,
                    i == last.end + 1 && last.size.to_bits() == size.to_bits(),
                ),
                None => (None, 0.0, false),
            };
            let spans = Arc::make_mut(&mut self.spans);
            if same_size {
                let last = spans.last_mut().unwrap();
                last.end = i;
                last.end_px += f64::from(size);
            } else {
                let next_idx = prev_end.map_or(0u64, |e| u64::from(e) + 1);
                let gap = u64::from(i) - next_idx;
                let start_px = prev_end_px + gap as f64 * f64::from(self.default);
                spans.push(Span {
                    start: i,
                    end: i,
                    size,
                    start_px,
                    end_px: start_px + f64::from(size),
                });
            }
            self.custom_len += 1;
            if (i as usize) >= STATIC_INDEX_CAP {
                let ov = Arc::make_mut(&mut self.overflow_ids);
                ov.push(i);
            }
            let rev = layout_revision();
            self.revision = rev;
            if zero_affected {
                self.zero_size_revision = rev;
            }
            return;
        }
        self.apply_patch_runs(&[(i, i, Some(size))]);
    }

    /// Permute custom spans in `O(spans)` time when moving `[from, from+n)` to `at`,
    /// without expanding million-row spans into per-index entries.
    pub fn permute_band(&mut self, from: u32, n: u32, at: u32) -> bool {
        if n == 0 || from == at || self.spans.is_empty() {
            return false;
        }
        let lo = from.min(at);
        let hi = (from + n).max(at + n);
        let any_in_band = self.spans.iter().any(|s| s.end >= lo && s.start < hi);
        if !any_in_band {
            return false;
        }
        let mut raw: Vec<(u32, u32, f32)> = Vec::with_capacity(self.spans.len() + 4);
        for s in self.spans.iter() {
            if s.end < lo || s.start >= hi {
                raw.push((s.start, s.end, s.size));
            } else {
                for (pa, pb) in crate::transform::permute_axis_range_split(s.start, s.end, from, n, at) {
                    raw.push((pa, pb, s.size));
                }
            }
        }
        raw.sort_unstable_by_key(|&(lo, _, _)| lo);
        let prev_def_zero = self.default <= 0.0;
        self.install_raw_spans(raw, prev_def_zero);
        true
    }

    /// Apply absolute sizes in input order, then rebuild the merged span index once.
    pub fn set_many(&mut self, sizes: impl IntoIterator<Item = (u32, f32)>) {
        // Coalesce input edits keeping the last write per index, then merge with existing spans!
        let mut edits: Vec<(u32, usize, f32)> = sizes
            .into_iter()
            .enumerate()
            .map(|(seq, (i, sz))| (i, seq, sz))
            .collect();
        if edits.is_empty() {
            return;
        }
        edits.sort_unstable_by_key(|&(i, seq, _)| (i, seq));
        // Deduplicate keeping the LAST write for each index `i` (preserving input-order semantics!).
        let mut deduped: Vec<(u32, f32)> = Vec::with_capacity(edits.len());
        for (i, _, sz) in edits {
            if let Some(last) = deduped.last_mut()
                && last.0 == i
            {
                last.1 = sz;
            } else {
                deduped.push((i, sz));
            }
        }
        // Check if any edit actually changes the effective stored state.
        let any_change = deduped.iter().any(|&(i, sz)| {
            let is_def = (sz - self.default).abs() < 0.01;
            let cur = self.custom_size_at(i);
            if is_def {
                cur.is_some()
            } else {
                cur != Some(sz)
            }
        });
        if !any_change {
            return;
        }

        // Group `deduped` into contiguous runs `(start, end, Option<f32>)` where `None` means reset to default.
        let mut patch_runs: Vec<(u32, u32, Option<f32>)> = Vec::new();
        for (i, sz) in deduped {
            let val = ((sz - self.default).abs() >= 0.01).then_some(sz);
            if let Some(last) = patch_runs.last_mut()
                && i == last.1 + 1
                && match (last.2, val) {
                    (None, None) => true,
                    (Some(a), Some(b)) => a.to_bits() == b.to_bits(),
                    _ => false,
                }
            {
                last.1 = i;
            } else {
                patch_runs.push((i, i, val));
            }
        }
        self.apply_patch_runs(&patch_runs);
    }

    /// Sizes of consecutive ranges within `lo..=hi`. `None` is the default size.
    pub(crate) fn runs_in(&self, lo: u32, hi: u32) -> Vec<(u32, u32, Option<f32>)> {
        let (mut out, mut next) = (Vec::new(), u64::from(lo));
        let first = self.spans.partition_point(|s| s.end < lo);
        for span in self.spans[first..].iter().take_while(|s| s.start <= hi) {
            let (start, end) = (span.start.max(lo), span.end.min(hi));
            if next < u64::from(start) {
                out.push((next as u32, start - 1, None));
            }
            out.push((start, end, Some(span.size)));
            next = u64::from(end) + 1;
        }
        if next <= u64::from(hi) {
            out.push((next as u32, hi, None));
        }
        out
    }

    /// Ranges up to `last` whose size differs.
    pub(crate) fn changed_ranges(&self, other: &Self, last: u32) -> Vec<(u32, u32)> {
        if self.revision == other.revision {
            return Vec::new();
        }
        let (old, new) = (self.runs_in(0, last), other.runs_in(0, last));
        let (mut i, mut j, mut start, mut out) = (0, 0, 0u32, Vec::new());
        while let (Some(a), Some(b)) = (old.get(i), new.get(j)) {
            let end = a.1.min(b.1);
            if (a.2.unwrap_or(self.default) - b.2.unwrap_or(other.default)).abs() >= 0.01 {
                out.push((start, end));
            }
            i += usize::from(a.1 == end);
            j += usize::from(b.1 == end);
            start = end.saturating_add(1);
        }
        out
    }

    /// Preview one size for selected visible runs. Filtered and manually
    /// hidden positions are zero-size overrides in the view axis.
    pub fn resize_visible_ranges(&mut self, ranges: &HiddenIndices, size: f32) -> usize {
        let mut edits = Vec::new();
        let replacement = ((size - self.default).abs() >= 0.01).then_some(size);
        for &(start, end) in ranges.intervals() {
            for (lo, hi, old) in self.runs_in(start, end) {
                if old.unwrap_or(self.default) > 0.0 {
                    edits.push((lo, hi, replacement));
                }
            }
        }
        self.set_runs(&edits);
        edits.len()
    }

    /// Set sorted, separate ranges at once.
    pub(crate) fn set_runs(&mut self, runs: &[(u32, u32, Option<f32>)]) {
        self.apply_patch_runs(runs);
    }

    fn apply_patch_runs(&mut self, patches: &[(u32, u32, Option<f32>)]) {
        if patches.is_empty() {
            return;
        }
        let old = self.spans.as_slice();
        let mut raw: Vec<(u32, u32, f32)> = Vec::with_capacity(old.len() + patches.len() * 2);
        let mut si = 0usize;
        let mut cur_span: Option<(u32, u32, f32)> = old.first().map(|s| (s.start, s.end, s.size));

        for &(p_lo, p_hi, p_val) in patches {
            while let Some((s_lo, s_hi, s_sz)) = cur_span {
                if s_lo > p_hi {
                    break;
                }
                if s_hi < p_lo {
                    raw.push((s_lo, s_hi, s_sz));
                    si += 1;
                    cur_span = old.get(si).map(|s| (s.start, s.end, s.size));
                } else {
                    if s_lo < p_lo {
                        raw.push((s_lo, p_lo - 1, s_sz));
                    }
                    if s_hi <= p_hi {
                        si += 1;
                        cur_span = old.get(si).map(|s| (s.start, s.end, s.size));
                    } else {
                        cur_span = Some((p_hi + 1, s_hi, s_sz));
                        break;
                    }
                }
            }
            if let Some(sz) = p_val {
                raw.push((p_lo, p_hi, sz));
            }
        }
        while let Some((s_lo, s_hi, s_sz)) = cur_span {
            raw.push((s_lo, s_hi, s_sz));
            si += 1;
            cur_span = old.get(si).map(|s| (s.start, s.end, s.size));
        }

        let prev_def_zero = self.default <= 0.0;
        self.install_raw_spans(raw, prev_def_zero);
    }

    /// 批量将闭区间列表 `[start, end]` 尺寸设为 0（百万隐藏行仅需 O(spans + intervals) 区间归并！）
    pub fn hide_ranges(&mut self, intervals: &[(u32, u32)]) {
        if intervals.is_empty() {
            return;
        }
        let (merged, _) = coalesce_sorted_intervals(intervals.to_vec());
        if merged.is_empty() {
            return;
        }
        let already_hidden = merged.iter().all(|&(lo, hi)| {
            let k = self.spans.partition_point(|s| s.start <= lo);
            k > 0 && hi <= self.spans[k - 1].end && self.spans[k - 1].size == 0.0
        });
        if already_hidden {
            return;
        }
        let is_def_zero = (0.0 - self.default).abs() < 0.01;
        let patches: Vec<(u32, u32, Option<f32>)> = merged
            .into_iter()
            .map(|(lo, hi)| (lo, hi, (!is_def_zero).then_some(0.0)))
            .collect();
        self.apply_patch_runs(&patches);
    }

    pub fn hide_hidden(&mut self, hidden: &HiddenIndices) {
        self.hide_ranges(hidden.intervals());
    }

    /// 批量将指定行/列尺寸设为 0（自动合并连续行号为闭区间段）
    pub fn hide_many(&mut self, indices: impl IntoIterator<Item = u32>) {
        let mut iter = indices.into_iter();
        let Some(first) = iter.next() else { return };
        let mut runs: Vec<(u32, u32)> = vec![(first, first)];
        for idx in iter {
            let last = runs.last_mut().unwrap();
            if idx == last.1 + 1 {
                last.1 = idx;
            } else if idx >= last.0 && idx <= last.1 {
                // duplicate in current run
            } else {
                runs.push((idx, idx));
            }
        }
        self.hide_ranges(&runs);
    }

    /// Shift custom spans in `O(spans)` time for a structural insert or delete,
    /// without expanding million-row hidden/uniform spans into per-row loops.
    pub fn shift_axis(&mut self, at: u32, n: u32, delete: bool) -> bool {
        self.shift_axis_bounded(at, n, delete, u32::MAX)
    }

    /// Shift custom spans in `O(spans)` time, dropping any shifted index `>= limit`.
    pub fn shift_axis_bounded(&mut self, at: u32, n: u32, delete: bool, limit: u32) -> bool {
        if n == 0 || self.spans.is_empty() {
            return false;
        }
        if self.spans.last().is_some_and(|s| s.end < at) {
            return false;
        }
        let mut raw: Vec<(u32, u32, f32)> = Vec::with_capacity(self.spans.len() + 1);
        if delete {
            let end_del = at.saturating_add(n);
            for s in self.spans.iter() {
                if s.end < at {
                    if s.start < limit {
                        raw.push((s.start, s.end.min(limit.saturating_sub(1)), s.size));
                    }
                } else if s.start >= end_del {
                    let nlo = s.start - n;
                    let nhi = s.end - n;
                    if nlo < limit {
                        raw.push((nlo, nhi.min(limit.saturating_sub(1)), s.size));
                    }
                } else {
                    if s.start < at && s.start < limit {
                        raw.push((s.start, (at - 1).min(limit.saturating_sub(1)), s.size));
                    }
                    if s.end >= end_del && at < limit {
                        raw.push((at, (s.end - n).min(limit.saturating_sub(1)), s.size));
                    }
                }
            }
        } else {
            for s in self.spans.iter() {
                if s.end < at {
                    if s.start < limit {
                        raw.push((s.start, s.end.min(limit.saturating_sub(1)), s.size));
                    }
                } else if s.start >= at {
                    if let Some(nlo) = s.start.checked_add(n)
                        && nlo < limit
                    {
                        let nhi = s.end.saturating_add(n).min(limit.saturating_sub(1));
                        raw.push((nlo, nhi, s.size));
                    }
                } else {
                    if s.start < limit {
                        raw.push((s.start, (at - 1).min(limit.saturating_sub(1)), s.size));
                    }
                    if let Some(nlo) = at.checked_add(n)
                        && nlo < limit
                    {
                        let nhi = s.end.saturating_add(n).min(limit.saturating_sub(1));
                        raw.push((nlo, nhi, s.size));
                    }
                }
            }
        }
        let prev_def_zero = self.default <= 0.0;
        self.install_raw_spans(raw, prev_def_zero);
        true
    }

    /// Delete sorted disjoint closed intervals from custom spans in a single `O(spans + intervals)` pass.
    pub fn shift_delete_intervals(&mut self, del_intervals: &[(u32, u32)]) -> bool {
        if del_intervals.is_empty() || self.spans.is_empty() {
            return false;
        }
        let first_del = del_intervals[0].0;
        if self.spans.last().is_some_and(|s| s.end < first_del) {
            return false;
        }
        let mut raw: Vec<(u32, u32, f32)> = Vec::with_capacity(self.spans.len());
        let mut di = 0usize;
        let mut deleted_before = 0u32;

        for s in self.spans.iter() {
            let mut lo = s.start;
            let hi = s.end;
            while di < del_intervals.len() && del_intervals[di].1 < lo {
                let (d_lo, d_hi) = del_intervals[di];
                deleted_before = deleted_before.saturating_add(d_hi - d_lo + 1);
                di += 1;
            }
            let mut cur_di = di;
            let mut cur_shift = deleted_before;
            while cur_di < del_intervals.len() {
                let (d_lo, d_hi) = del_intervals[cur_di];
                if d_lo > hi {
                    break;
                }
                if lo < d_lo {
                    raw.push((lo - cur_shift, (d_lo - 1) - cur_shift, s.size));
                }
                cur_shift = cur_shift.saturating_add(d_hi - d_lo + 1);
                cur_di += 1;
                let Some(next_lo) = d_hi.checked_add(1) else {
                    lo = u32::MAX;
                    break;
                };
                lo = next_lo;
                if lo > hi {
                    break;
                }
            }
            if lo <= hi {
                raw.push((lo - cur_shift, hi - cur_shift, s.size));
            }
            while di < del_intervals.len() && del_intervals[di].1 <= hi {
                let (d_lo, d_hi) = del_intervals[di];
                deleted_before = deleted_before.saturating_add(d_hi - d_lo + 1);
                di += 1;
            }
        }

        let prev_def_zero = self.default <= 0.0;
        self.install_raw_spans(raw, prev_def_zero);
        true
    }

    pub(crate) fn remap_indices(&mut self, map: impl Fn(u32) -> Option<u32>) -> bool {
        if self.spans.is_empty() {
            return false;
        }
        let any_changed = self.spans.iter().any(|s| {
            map(s.start) != Some(s.start)
                || map(s.end) != Some(s.end)
                || map(s.end) != map(s.start).map(|lo| lo + (s.end - s.start))
        });
        if !any_changed {
            return false;
        }
        fn split_span(
            lo: u32,
            hi: u32,
            size: f32,
            map: &impl Fn(u32) -> Option<u32>,
            out: &mut Vec<(u32, u32, f32)>,
        ) {
            match (map(lo), map(hi)) {
                (None, None) => {}
                (Some(a), Some(b)) if b >= a && b - a == hi - lo => out.push((a, b, size)),
                _ if lo == hi => {
                    if let Some(a) = map(lo) {
                        out.push((a, a, size));
                    }
                }
                _ => {
                    let mid = lo + (hi - lo) / 2;
                    split_span(lo, mid, size, map, out);
                    split_span(mid + 1, hi, size, map, out);
                }
            }
        }
        let mut raw: Vec<(u32, u32, f32)> = Vec::with_capacity(self.spans.len());
        for s in self.spans.iter() {
            split_span(s.start, s.end, s.size, &map, &mut raw);
        }
        raw.sort_unstable_by_key(|&(lo, _, _)| lo);
        let prev_def_zero = self.default <= 0.0;
        self.install_raw_spans(raw, prev_def_zero);
        true
    }

    #[inline]
    pub fn custom_size_at(&self, i: u32) -> Option<f32> {
        let k = self.spans.partition_point(|s| s.start <= i);
        (k > 0 && i <= self.spans[k - 1].end).then(|| self.spans[k - 1].size)
    }

    /// 第 i 项的起点（相对内容原点）
    #[inline]
    pub fn pos(&self, i: u32) -> f32 {
        self.start_position(i) as f32
    }

    /// 按缩放因子直接计算起点，零克隆 `Axis`！
    #[inline]
    pub fn pos_zoomed(&self, i: u32, z: f32) -> f32 {
        (self.start_position(i) * f64::from(z)) as f32
    }

    #[inline]
    pub fn start_position(&self, i: u32) -> f64 {
        let k = self.spans.partition_point(|s| s.start <= i);
        if k == 0 {
            return f64::from(i) * f64::from(self.default);
        }
        let s = &self.spans[k - 1];
        if i <= s.end {
            s.start_px + f64::from(i - s.start) * f64::from(s.size)
        } else {
            s.end_px + f64::from(i - s.end - 1) * f64::from(self.default)
        }
    }

    /// 从 i（含）直达第一个有尺寸的行/列。跨越百万隐藏行只需 O(log spans) 二分。
    pub fn next_visible(&self, i: u32) -> Option<u32> {
        if self.default > 0.0 {
            let mut k = self.spans.partition_point(|s| s.start <= i);
            if k == 0 || i > self.spans[k - 1].end {
                return Some(i);
            }
            if self.spans[k - 1].size > 0.0 {
                return Some(i);
            }
            let mut cand = self.spans[k - 1].end.checked_add(1)?;
            while let Some(s) = self.spans.get(k) {
                if s.start == cand && s.size <= 0.0 {
                    cand = s.end.checked_add(1)?;
                    k += 1;
                } else {
                    break;
                }
            }
            Some(cand)
        } else {
            let k = self.spans.partition_point(|s| s.end < i);
            for s in &self.spans[k..] {
                if s.size > 0.0 {
                    return Some(i.max(s.start));
                }
            }
            None
        }
    }

    /// 从 i（含）向前直达最近一个有尺寸的行/列。跨越百万隐藏行只需 O(log spans) 二分。
    pub fn prev_visible(&self, i: u32) -> Option<u32> {
        if self.default > 0.0 {
            let mut k = self.spans.partition_point(|s| s.start <= i);
            if k == 0 || i > self.spans[k - 1].end {
                return Some(i);
            }
            if self.spans[k - 1].size > 0.0 {
                return Some(i);
            }
            let mut cand = self.spans[k - 1].start.checked_sub(1)?;
            k -= 1;
            while k > 0 {
                let s = &self.spans[k - 1];
                if s.end == cand && s.size <= 0.0 {
                    cand = s.start.checked_sub(1)?;
                    k -= 1;
                } else {
                    break;
                }
            }
            Some(cand)
        } else {
            let k = self.spans.partition_point(|s| s.start <= i);
            for s in self.spans[..k].iter().rev() {
                if s.size > 0.0 {
                    return Some(i.min(s.end));
                }
            }
            None
        }
    }

    pub fn visible_indices(&self, range: std::ops::Range<u32>) -> impl Iterator<Item = u32> + '_ {
        let mut next = range.start;
        std::iter::from_fn(move || {
            if next >= range.end {
                return None;
            }
            let i = self.next_visible(next)?;
            if i >= range.end {
                return None;
            }
            next = i + 1;
            Some(i)
        })
    }

    #[inline]
    pub fn size(&self, i: u32) -> f32 {
        self.custom_size_at(i).unwrap_or(self.default)
    }

    /// 像素位置落在哪一项（单次 `O(log spans)` 二分 + 区间内算术除法，消除双重嵌套二分！）
    pub fn index_at(&self, px: f32) -> u32 {
        if px <= 0.0 {
            return self.next_visible(0).unwrap_or(0);
        }
        let target = f64::from(px);
        // Find the first span whose `end_px as f32 > px`. All earlier spans (including
        // contiguous hidden 0.0 spans sitting right at `px`) satisfy `pos(end + 1) <= px`.
        let k = self.spans.partition_point(|s| (s.end_px as f32) <= px);
        if let Some(s) = self.spans.get(k)
            && (s.start_px as f32) <= px
        {
            // Inside span `s` (`s.size > 0.0` is guaranteed because `end_px as f32 > px >= start_px as f32`).
            let max_off = s.end - s.start;
            let mut off = if s.size > 0.0 {
                ((target - s.start_px) / f64::from(s.size)).floor().max(0.0) as u32
            } else {
                max_off
            }
            .min(max_off);
            while off < max_off
                && ((s.start_px + f64::from(off + 1) * f64::from(s.size)) as f32) <= px
            {
                off += 1;
            }
            while off > 0 && ((s.start_px + f64::from(off) * f64::from(s.size)) as f32) > px {
                off -= 1;
            }
            return s.start + off;
        }

        // Inside the default-sized gap after `spans[k - 1]` (and before `spans[k]` if any).
        let (base_idx, base_px) = if k > 0 {
            let prev = &self.spans[k - 1];
            (prev.end.saturating_add(1), prev.end_px)
        } else {
            (0u32, 0.0f64)
        };
        if self.default <= 0.0 {
            return if let Some(s) = self.spans.get(k) {
                s.start.saturating_sub(1)
            } else {
                self.spans.last().map_or(0, |s| s.end)
            };
        }
        let max_off = self
            .spans
            .get(k)
            .map_or(u32::MAX - base_idx, |s| s.start.saturating_sub(base_idx + 1));
        let mut off = ((target - base_px) / f64::from(self.default))
            .floor()
            .max(0.0) as u32;
        off = off.min(max_off);
        while off < max_off
            && ((base_px + f64::from(off + 1) * f64::from(self.default)) as f32) <= px
        {
            off += 1;
        }
        while off > 0 && ((base_px + f64::from(off) * f64::from(self.default)) as f32) > px {
            off -= 1;
        }
        base_idx + off
    }

    #[inline]
    pub fn index_at_zoomed(&self, px: f32, z: f32) -> u32 {
        if z <= 0.0 {
            return 0;
        }
        self.index_at(px / z)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.custom_len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.custom_len == 0
    }

    /// 所有自定义尺寸（(索引, 大小)）
    pub fn custom_pairs(&self) -> Vec<(u32, f32)> {
        let mut out = Vec::with_capacity(self.custom_len);
        for s in self.spans.iter() {
            for i in s.start..=s.end {
                out.push((i, s.size));
            }
        }
        out
    }

    /// 清掉所有自定义尺寸
    pub fn clear_custom(&mut self) {
        if self.spans.is_empty() {
            return;
        }
        let visibility_changed = self.spans.iter().any(|s| (s.size <= 0.0) != (self.default <= 0.0));
        let rev = layout_revision();
        self.revision = rev;
        if visibility_changed {
            self.zero_size_revision = rev;
        }
        self.spans = Default::default();
        self.overflow_ids = Default::default();
        self.custom_len = 0;
    }

    /// 按缩放倍数复制一份轴：`O(spans)` 直接缩放段表，百万隐藏行仅复制 1 条 `Span`！
    pub fn scaled(&self, z: f32) -> Self {
        let z64 = f64::from(z);
        let spans: Vec<Span> = self
            .spans
            .iter()
            .map(|s| Span {
                start: s.start,
                end: s.end,
                size: s.size * z,
                start_px: s.start_px * z64,
                end_px: s.end_px * z64,
            })
            .collect();
        let rev = layout_revision();
        Self {
            revision: rev,
            zero_size_revision: rev,
            default: self.default * z,
            spans: Arc::new(spans),
            overflow_ids: self.overflow_ids.clone(),
            custom_len: self.custom_len,
        }
    }

    pub fn entries(&self) -> impl Iterator<Item = (&u32, &f32)> + '_ {
        let overflow = self.overflow_ids.as_slice();
        self.spans.iter().flat_map(move |s| {
            let sz_ref = &s.size;
            (s.start..=s.end).map(move |i| (resolve_index_ref(i, overflow), sz_ref))
        })
    }

    pub fn default_size(&self) -> f32 {
        self.default
    }

    /// 改默认尺寸（Excel 的 `<col min="1" max="16384">` 就是改整表默认列宽）。
    /// 已记下的绝对尺寸不受影响。
    pub fn set_default(&mut self, size: f32) {
        if (size - self.default).abs() > 0.01 {
            let prev_def_zero = self.default <= 0.0;
            self.default = size;
            let raw: Vec<(u32, u32, f32)> = self
                .spans
                .iter()
                .map(|s| (s.start, s.end, s.size))
                .collect();
            self.install_raw_spans(raw, prev_def_zero);
        }
    }
}

/// Excel 列宽单位（字符数）→ 像素。
pub fn excel_width_to_px(w: f32) -> f32 {
    (w * 8.0 + 5.0).round().max(8.0)
}

/// `<col width="21.25">` → 175px（21.25×8+5）。默认宽度 8.38 走同一公式。
pub fn col_width_to_px(w: f32) -> f32 {
    if w <= 0.0 {
        return 0.0;
    }
    (w * 8.0 + 5.0).round()
}

/// 行高单位是磅（pt）→ 像素（96 DPI）
pub fn pt_to_px(pt: f32) -> f32 {
    (pt * 96.0 / 72.0).round().max(4.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_size_edits_leave_shared_axis_snapshot_unchanged() {
        let mut axis = Axis::new(18.0);
        axis.set_many([(2, 24.0), (4, 0.0)]);
        let snapshot = axis.clone();
        axis.set_many([(2, 24.0), (3, 18.0)]);
        assert_eq!(snapshot.revision(), axis.revision());
        assert!(Arc::ptr_eq(&snapshot.spans, &axis.spans));
        let zrev_before = axis.zero_size_revision();
        axis.set_many([(2, 18.0), (3, 12.0), (3, 15.0)]);
        assert_eq!(
            axis.zero_size_revision(),
            zrev_before,
            "仅修改非零行高不应改变 zero_size_revision"
        );
        assert_eq!(axis.pos(5), 69.0);
        assert_eq!(snapshot.pos(5), 78.0);
        assert_eq!(snapshot.size(2), 24.0);
    }

    #[test]
    fn million_hidden_rows_collapse_to_single_span_and_prev_next_jump() {
        let mut hidden = HiddenIndices::default();
        hidden.insert_range(10, 950_009);
        assert_eq!(hidden.intervals(), &[(10, 950_009)]);
        assert_eq!(hidden.len(), 950_000);
        assert!(hidden.contains(&500_000));
        assert!(!hidden.contains(&9));
        assert!(hidden.intersects_range(950_009, 950_100));
        assert!(!hidden.intersects_range(0, 9));

        let mut other = hidden.clone();
        other.insert(950_010);
        assert_eq!(
            other.symmetric_difference(&hidden).copied().collect::<Vec<_>>(),
            vec![950_010]
        );

        let mut axis = Axis::new(18.0);
        axis.hide_hidden(&hidden);
        assert_eq!(axis.spans().len(), 1, "95 万连续隐藏行必须合并为 1 条 Span");
        assert_eq!(axis.next_visible(10), Some(950_010));
        assert_eq!(axis.prev_visible(950_009), Some(9));
        assert_eq!(axis.prev_visible(500_000), Some(9));
        let scaled = axis.scaled(1.25);
        assert_eq!(scaled.spans().len(), 1);
    }

    #[test]
    fn uniform_when_empty() {
        let a = Axis::new(100.0);
        assert_eq!(a.pos(0), 0.0);
        assert_eq!(a.pos(3), 300.0);
        assert_eq!(a.size(5), 100.0);
        assert_eq!(a.index_at(250.0), 2);
        assert_eq!(a.index_at(300.0), 3);
    }

    #[test]
    fn shifted_by_custom_width() {
        let mut a = Axis::new(100.0);
        a.set(0, 200.0);
        assert_eq!(a.pos(0), 0.0);
        assert_eq!(a.pos(1), 200.0);
        assert_eq!(a.pos(2), 300.0);
        assert_eq!(a.size(0), 200.0);
        assert_eq!(a.index_at(150.0), 0);
        assert_eq!(a.index_at(250.0), 1);
        assert_eq!(a.index_at(350.0), 2);
    }

    #[test]
    fn many_custom_widths() {
        let mut a = Axis::new(64.0);
        for i in 0..50 {
            a.set(i, 64.0 + (i as f32) * 3.0);
        }
        let expect: f32 = (0..50).map(|i| 64.0 + i as f32 * 3.0).sum();
        assert!((a.pos(50) - expect).abs() < 0.5, "{} vs {}", a.pos(50), expect);
        assert_eq!(a.index_at(expect + 5.0), 50);
        for i in 0..50 {
            assert_eq!(a.index_at(a.pos(i) + 1.0), i);
        }
    }

    #[test]
    fn reset_to_default_removes_entry() {
        let mut a = Axis::new(100.0);
        a.set(2, 300.0);
        assert_eq!(a.len(), 1);
        a.set(2, 100.0);
        assert_eq!(a.len(), 0);
        assert_eq!(a.pos(3), 300.0);
    }

    #[test]
    fn viewport_skips_twenty_thousand_hidden_rows_at_fractional_zoom() {
        let mut axis = Axis::new(18.0);
        axis.hide_many(2..20_002);
        axis.set(20_003, 30.0);
        let axis = axis.scaled(0.73);
        let edge = axis.pos(2);
        assert_eq!(axis.pos(20_002), edge);
        assert_eq!(axis.index_at(edge), 20_002);
        assert_eq!(axis.index_at(edge - 0.05), 1);
        assert_eq!(axis.next_visible(2), Some(20_002));
        assert_eq!(axis.next_visible(19_999), Some(20_002));
        assert_eq!(axis.prev_visible(19_999), Some(1));
        assert_eq!(
            axis.visible_indices(1..20_005).collect::<Vec<_>>(),
            [1, 20_002, 20_003, 20_004]
        );
        assert_eq!(axis.visible_indices(2..19_999).next(), None);
    }

    #[test]
    fn visible_indices_on_hidden_default_axis_find_only_sized_entries() {
        let mut axis = Axis::new(0.0);
        axis.set(20_000, 18.0);
        axis.set(20_004, 18.0);
        assert_eq!(axis.index_at(0.0), 20_000);
        assert_eq!(axis.prev_visible(25_000), Some(20_004));
        assert_eq!(axis.prev_visible(20_002), Some(20_000));
        assert_eq!(axis.prev_visible(19_999), None);
        assert_eq!(
            axis.visible_indices(0..30_000).collect::<Vec<_>>(),
            [20_000, 20_004]
        );
    }

    #[test]
    fn excel_units() {
        assert_eq!(excel_width_to_px(8.43), 72.0);
        assert_eq!(col_width_to_px(21.25), 175.0);
        assert_eq!(col_width_to_px(9.0), 77.0);
        assert_eq!(pt_to_px(15.0), 20.0);
        assert_eq!(pt_to_px(30.0), 40.0);
    }

    #[test]
    fn scaled_axis_scales_default_and_custom_but_not_hidden() {
        let mut a = Axis::new(100.0);
        a.set(2, 150.0);
        a.set(3, 0.0);
        let b = a.scaled(2.0);
        assert_eq!(b.size(0), 200.0);
        assert_eq!(b.size(2), 300.0);
        assert_eq!(b.size(3), 0.0, "隐藏行/列缩放后仍是 0");
        assert_eq!(b.pos(2), 400.0);
        assert_eq!(a.size(0), 100.0, "原轴不能被改");
    }

    #[test]
    fn permute_band_sorts_and_coalesces_spans_both_directions() {
        let mut a = Axis::new(18.0);
        a.set(1, 30.0);
        a.set(2, 30.0);
        a.set(4, 42.0);
        a.set(6, 55.0);
        let orig = a.clone();

        // Move [1, 3) forward to index 4 -> rows 1..3 shift after 3..5.
        assert!(a.permute_band(1, 2, 4));
        assert_eq!(a.size(1), 18.0); // was 3
        assert_eq!(a.size(2), 42.0); // was 4
        assert_eq!(a.size(3), 18.0); // was 5
        assert_eq!(a.size(4), 30.0); // was 1
        assert_eq!(a.size(5), 30.0); // was 2
        assert_eq!(a.size(6), 55.0); // untouched
        let mut acc = 0.0f32;
        for i in 0..8 {
            assert!((a.pos(i) - acc).abs() < 1e-4);
            acc += a.size(i);
        }

        // Move [4, 6) back to index 1 -> must restore exact original axis.
        assert!(a.permute_band(4, 2, 1));
        assert_eq!(a, orig);
        for i in 0..8 {
            assert_eq!(a.size(i), orig.size(i));
            assert!((a.pos(i) - orig.pos(i)).abs() < 1e-4);
        }
    }

    #[test]
    fn hidden_indices_covers_range_edge_cases() {
        let empty = HiddenIndices::new();
        assert!(empty.covers_range(5, 4), "empty range start > end is vacuously covered");
        assert!(empty.covers_range(1, 0));
        assert!(!empty.covers_range(0, 0));
        assert!(!empty.covers_range(0, 100));

        let mut h = HiddenIndices::from_intervals([(2, 5), (7, 10), (20, 20), (100, 1_048_575)]);
        assert!(h.covers_range(10, 5), "inverted range always covered");
        assert!(h.covers_range(2, 5));
        assert!(h.covers_range(3, 4));
        assert!(h.covers_range(2, 2));
        assert!(h.covers_range(5, 5));
        assert!(!h.covers_range(1, 5));
        assert!(!h.covers_range(2, 6));
        assert!(!h.covers_range(2, 10), "gap at 6 breaks coverage");
        assert!(!h.covers_range(6, 6));
        assert!(h.covers_range(7, 10));
        assert!(h.covers_range(20, 20));
        assert!(!h.covers_range(19, 20));
        assert!(!h.covers_range(20, 21));
        assert!(h.covers_range(100, 1_048_575));
        assert!(h.covers_range(500_000, 900_000));
        assert!(!h.covers_range(99, 1_048_575));

        // Inserting the bridge index coalesces [2, 5] and [7, 10] into [2, 10].
        assert!(h.insert(6));
        assert!(h.covers_range(2, 10));
        assert!(h.covers_range(5, 7));

        // Removing an interior index splits coverage immediately.
        assert!(h.remove(&8));
        assert!(!h.covers_range(2, 10));
        assert!(h.covers_range(2, 7));
        assert!(h.covers_range(9, 10));

        // u32::MAX boundary without overflow.
        let hi_max = HiddenIndices::from_intervals([(u32::MAX - 2, u32::MAX)]);
        assert!(hi_max.covers_range(u32::MAX - 2, u32::MAX));
        assert!(hi_max.covers_range(u32::MAX, u32::MAX));
        assert!(!hi_max.covers_range(u32::MAX - 3, u32::MAX));
    }

    #[test]
    fn axis_styles_500k_compression_coalesce_split_and_cow() {
        // 1) Range set compresses 500,000 contiguous styled rows into 1 span.
        let mut s = AxisStyles::new();
        assert!(s.set_range(0, 499_999, 7));
        assert_eq!(s.span_count(), 1);
        assert_eq!(s.len(), 500_000);
        assert_eq!(s.spans(), &[StyleSpan::new(0, 499_999, 7)]);
        assert!(s.heap_bytes() <= 64, "1 span should stay tiny, got {} B", s.heap_bytes());
        assert_eq!(s.get(&0), Some(&7));
        assert_eq!(s.get(&250_000), Some(&7));
        assert_eq!(s.get(&499_999), Some(&7));
        assert_eq!(s.get(&500_000), None);

        // 2) Sequential per-row set AND set_batch ALSO compress 500,000 rows to 1 span.
        let mut seq = AxisStyles::new();
        for r in 0..500_000u32 {
            assert!(seq.set(r, 7));
        }
        assert_eq!(seq.span_count(), 1);
        assert_eq!(seq, s);

        let mut batched = AxisStyles::new();
        assert!(batched.set_batch((0..500_000u32).map(|r| (r, 7))));
        assert_eq!(batched.span_count(), 1);
        assert_eq!(batched, s);

        // 3) O(1) CoW clone & no-op mutation preserves Arc pointer sharing.
        let snap = s.clone();
        assert!(s.ptr_eq(&snap));
        assert!(!s.set(250_000, 7));
        assert!(!s.set_range(100, 200, 7));
        assert!(s.ptr_eq(&snap));

        // 4) Interior edit splits 1 span into 3 and isolates CoW snapshot.
        assert!(s.set(250_000, 9));
        assert!(!s.ptr_eq(&snap));
        assert_eq!(snap.span_count(), 1);
        assert_eq!(snap.get(&250_000), Some(&7));
        assert_eq!(
            s.spans(),
            &[
                StyleSpan::new(0, 249_999, 7),
                StyleSpan::new(250_000, 250_000, 9),
                StyleSpan::new(250_001, 499_999, 7),
            ]
        );
        assert_eq!(s.len(), 500_000);

        // 5) Restoring interior index re-coalesces back into 1 span.
        assert!(s.set(250_000, 7));
        assert_eq!(s.span_count(), 1);
        assert_eq!(s.spans(), &[StyleSpan::new(0, 499_999, 7)]);

        // 6) Interior remove / clear_range splits into 2 spans; filling gap re-coalesces.
        assert_eq!(s.remove(&100_000), Some(7));
        assert_eq!(s.len(), 499_999);
        assert_eq!(
            s.spans(),
            &[
                StyleSpan::new(0, 99_999, 7),
                StyleSpan::new(100_001, 499_999, 7),
            ]
        );
        assert!(s.clear_range(100_000, 100_010));
        assert_eq!(
            s.spans(),
            &[
                StyleSpan::new(0, 99_999, 7),
                StyleSpan::new(100_011, 499_999, 7),
            ]
        );
        assert!(s.set_range(100_000, 100_010, 7));
        assert_eq!(s.span_count(), 1);
        assert_eq!(s.len(), 500_000);

        // 7) Explicit 0 pin via insert vs removal via set(idx, 0).
        let mut pin = AxisStyles::new();
        assert_eq!(pin.insert(4, 0), None);
        assert_eq!(pin.get(&4), Some(&0));
        assert!(pin.contains_key(&4));
        assert!(pin.set(4, 0));
        assert_eq!(pin.get(&4), None);
        assert!(pin.is_empty());

        // 8) Unsorted + duplicate set_batch preserves last-write-wins & coalesces.
        let mut uns = AxisStyles::new();
        assert!(uns.set_batch([(5, 1), (3, 1), (4, 2), (4, 1), (6, 3), (6, 0)]));
        assert_eq!(uns.spans(), &[StyleSpan::new(3, 5, 1)]);
        assert_eq!(uns.len(), 3);

        // 9) u32::MAX boundary without overflow.
        let mut hi = AxisStyles::new();
        assert!(hi.set_range(u32::MAX - 2, u32::MAX, 5));
        assert_eq!(hi.len(), 3);
        assert_eq!(hi.get(&u32::MAX), Some(&5));
        assert_eq!(
            hi.iter().map(|(&k, &v)| (k, v)).collect::<Vec<_>>(),
            vec![(u32::MAX - 2, 5), (u32::MAX - 1, 5), (u32::MAX, 5)]
        );
        assert!(hi.clear_range(u32::MAX - 1, u32::MAX - 1));
        assert_eq!(
            hi.spans(),
            &[
                StyleSpan::new(u32::MAX - 2, u32::MAX - 2, 5),
                StyleSpan::new(u32::MAX, u32::MAX, 5),
            ]
        );
    }

    #[test]
    fn axis_styles_structural_shift_delete_remap_and_permute() {
        let mut s = AxisStyles::new();
        s.set_range(0, 99, 1);
        s.set_range(100, 199, 2);

        // Insert 5 rows inside span 1 at row 50 -> splits [0..99] into [0..49] and [55..104].
        assert!(s.shift_axis_bounded(50, 5, false, 1_048_576));
        assert_eq!(
            s.spans(),
            &[
                StyleSpan::new(0, 49, 1),
                StyleSpan::new(55, 104, 1),
                StyleSpan::new(105, 204, 2),
            ]
        );

        // Delete the 5 inserted blank rows -> re-coalesces [0..49] and [50..99] into [0..99].
        assert!(s.shift_axis_bounded(50, 5, true, 1_048_576));
        assert_eq!(
            s.spans(),
            &[StyleSpan::new(0, 99, 1), StyleSpan::new(100, 199, 2)]
        );

        // Delete rows across boundary [90..=109] -> trims both spans cleanly.
        assert!(s.shift_delete_intervals_bounded(&[(10, 19), (90, 109)], 1_048_576));
        assert_eq!(
            s.spans(),
            &[StyleSpan::new(0, 79, 1), StyleSpan::new(80, 169, 2)]
        );

        // Permute band forward and back restores original spans.
        let before_perm = s.clone();
        assert!(s.permute_band(75, 10, 10));
        assert_ne!(s, before_perm);
        assert!(s.permute_band(10, 10, 75));
        assert_eq!(s, before_perm);

        // Multi-point remap_insertions splits a large span accurately.
        let mut sub = AxisStyles::new();
        sub.set_range(0, 9_999, 4);
        let ins = [100u32, 5_000u32];
        assert!(sub.remap_insertions(|r| {
            let delta = ins.partition_point(|&p| p <= r) as u32;
            Some(r + delta)
        }));
        assert_eq!(
            sub.spans(),
            &[
                StyleSpan::new(0, 99, 4),
                StyleSpan::new(101, 5_000, 4),
                StyleSpan::new(5_002, 10_001, 4),
            ]
        );
    }

    #[test]
    fn axis_styles_and_cell_metadata_serde_wire_compat() {
        let mut styles = AxisStyles::new();
        styles.set_range(2, 4, 9);
        styles.set(10, 3);
        let json = serde_json::to_string(&styles).unwrap();
        let as_map: std::collections::HashMap<u32, u16> = serde_json::from_str(&json).unwrap();
        assert_eq!(styles, as_map);
        let roundtrip: AxisStyles = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, styles);
        assert_eq!(
            roundtrip.spans(),
            &[StyleSpan::new(2, 4, 9), StyleSpan::new(10, 10, 3)]
        );

        let mut levels: crate::model::CellMetadata<u32, u8> = Default::default();
        levels.insert(1, 2);
        levels.insert(5, 3);
        let ljson = serde_json::to_string(&levels).unwrap();
        let lmap: std::collections::HashMap<u32, u8> = serde_json::from_str(&ljson).unwrap();
        assert_eq!(levels, lmap);
        let lround: crate::model::CellMetadata<u32, u8> = serde_json::from_str(&ljson).unwrap();
        assert_eq!(lround, levels);
    }

    #[test]
    fn axis_styles_edge_cases_unsorted_u32_max_and_remap_none() {
        // 1) set_sorted_ranges preserves span invariants even on unsorted or overlapping input.
        let mut s = AxisStyles::new();
        assert!(s.set_sorted_ranges([(10, 20, 1), (0, 5, 2)]));
        assert_eq!(
            s.spans(),
            &[StyleSpan::new(0, 5, 2), StyleSpan::new(10, 20, 1)]
        );
        assert_eq!(s.get(&3), Some(&2));
        assert_eq!(s.get(&15), Some(&1));

        let mut ov = AxisStyles::new();
        assert!(ov.set_sorted_ranges([(0, 10, 1), (5, 15, 2), (12, 13, 0)]));
        assert_eq!(
            ov.spans(),
            &[
                StyleSpan::new(0, 4, 1),
                StyleSpan::new(5, 11, 2),
                StyleSpan::new(14, 15, 2),
            ]
        );
        assert_eq!(ov.len(), 14);
        assert_eq!(ov.get(&4), Some(&1));
        assert_eq!(ov.get(&5), Some(&2));
        assert_eq!(ov.get(&12), None);

        // Logical no-op overlapping input restores original Arc sharing and returns false.
        let snap = ov.clone();
        assert!(!ov.set_sorted_ranges([(100, 110, 9), (100, 110, 0)]));
        assert!(ov.ptr_eq(&snap));

        // 2) shift_axis_bounded delete at/past u32::MAX distinguishes exact boundary vs overflow.
        let mut exact_edge = AxisStyles::new();
        exact_edge.set_range(u32::MAX - 2, u32::MAX, 3);
        // Deleting [u32::MAX - 1, u32::MAX) removes only u32::MAX - 1; u32::MAX shifts to u32::MAX - 1.
        assert!(exact_edge.shift_axis_bounded(u32::MAX - 1, 1, true, u32::MAX));
        assert_eq!(
            exact_edge.spans(),
            &[StyleSpan::new(u32::MAX - 2, u32::MAX - 1, 3)]
        );

        let mut top = AxisStyles::new();
        top.set_range(u32::MAX - 5, u32::MAX, 3);
        assert!(top.shift_axis_bounded(u32::MAX - 2, 10, true, u32::MAX));
        assert_eq!(top.spans(), &[StyleSpan::new(u32::MAX - 5, u32::MAX - 3, 3)]);
        assert_eq!(top.get(&u32::MAX), None);

        let mut at_max = AxisStyles::new();
        at_max.set(u32::MAX, 4);
        assert!(at_max.shift_axis_bounded(u32::MAX - 1, 5, true, u32::MAX));
        assert!(at_max.is_empty());

        // 3) shift_delete_intervals handles (0, u32::MAX) and d_hi == u32::MAX without overflow
        //    or bogus retained u32::MAX entry.
        let mut full_del = AxisStyles::new();
        full_del.set_range(u32::MAX - 3, u32::MAX, 6);
        assert!(full_del.shift_delete_intervals(&[(0, u32::MAX)]));
        assert!(full_del.is_empty());

        let mut tail_del = AxisStyles::new();
        tail_del.set_range(u32::MAX - 5, u32::MAX, 7);
        assert!(tail_del.shift_delete_intervals(&[(u32::MAX - 2, u32::MAX)]));
        assert_eq!(
            tail_del.spans(),
            &[StyleSpan::new(u32::MAX - 5, u32::MAX - 3, 7)]
        );
        assert_eq!(tail_del.get(&u32::MAX), None);

        let mut split_del = AxisStyles::new();
        split_del.set_range(10, 12, 8);
        split_del.set_range(u32::MAX - 1, u32::MAX, 9);
        assert!(split_del.shift_delete_intervals(&[(0, 5), (u32::MAX, u32::MAX)]));
        assert_eq!(
            split_del.spans(),
            &[
                StyleSpan::new(4, 6, 8),
                StyleSpan::new(u32::MAX - 7, u32::MAX - 7, 9),
            ]
        );
        assert_eq!(split_del.get(&u32::MAX), None);

        // 4) remap_insertions short-circuits (None, None) in O(1) and straddling cutoff in O(log N).
        let calls = std::cell::Cell::new(0usize);
        let mut all_oob = AxisStyles::new();
        all_oob.set_range(0, 499_999, 5);
        assert!(all_oob.remap_insertions(|_| {
            calls.set(calls.get() + 1);
            None
        }));
        assert!(all_oob.is_empty());
        assert_eq!(calls.get(), 2);

        calls.set(0);
        let mut half_oob = AxisStyles::new();
        half_oob.set_range(0, 499_999, 5);
        assert!(half_oob.remap_insertions(|r| {
            calls.set(calls.get() + 1);
            (r < 123_456).then_some(r + 10)
        }));
        assert_eq!(half_oob.spans(), &[StyleSpan::new(10, 123_465, 5)]);
        assert!(
            calls.get() < 128,
            "expected O(log N) calls, got {}",
            calls.get()
        );

        // 5) permute_band near u32::MAX does not overflow.
        let mut near_max = AxisStyles::new();
        near_max.set_range(u32::MAX - 4, u32::MAX - 3, 2);
        assert!(near_max.permute_band(u32::MAX - 4, 2, u32::MAX - 6));
        assert_eq!(
            near_max.spans(),
            &[StyleSpan::new(u32::MAX - 6, u32::MAX - 5, 2)]
        );
        // Band extending past u32::MAX with no overflow when spans are disjoint.
        let mut low = AxisStyles::new();
        low.set_range(0, 3, 1);
        assert!(!low.permute_band(u32::MAX - 2, 10, u32::MAX - 5));
    }
}
